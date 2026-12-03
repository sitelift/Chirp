//! `chirp-server download-model`: fetch the app's pinned model files
//! (src-tauri/downloads.json) and check their SHA-256 hashes.
//!
//! Installed in the app's layout under the models root, so the same
//! directory works for the app and the server:
//! `fp32` → `sherpa/sherpa-onnx-nemo-parakeet-tdt-0.6b-v3/` (the CUDA model),
//! `cpu`  → `sherpa/sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8/`.
//! Large files are fetched as parallel byte ranges: a single connection is
//! often slow to these hosts.
use crate::asr;
use crate::engine::{FP32_DIR, INT8_DIR};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::io::Read;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

#[derive(Clone, Deserialize)]
struct Artifact {
    name: String,
    url: String,
    size: u64,
    sha256: String,
    group: String,
}

#[derive(Deserialize)]
struct Manifest {
    files: Vec<Artifact>,
}

fn artifacts(group: &str) -> Vec<Artifact> {
    serde_json::from_str::<Manifest>(include_str!("../../src-tauri/downloads.json"))
        .expect("embedded download manifest")
        .files
        .into_iter()
        .filter(|a| a.group == group)
        .collect()
}

const PART: u64 = 32 * 1024 * 1024;
const CONNECTIONS: usize = 8;
const MARKER: &str = ".verified";

/// Install one model group under `models`. Files already present with the
/// right hash are kept; an installed group is left alone.
pub fn download_model(models: &Path, group: &str) -> Result<PathBuf, String> {
    let dir_name = match group {
        "fp32" => FP32_DIR,
        "cpu" => INT8_DIR,
        _ => return Err(format!("unknown model group {group}; use fp32 (graphics card) or cpu")),
    };
    let dest = models.join("sherpa").join(dir_name);
    if dest.join(MARKER).is_file() && asr::model_files_exist(&dest) {
        eprintln!("{group} model already installed in {}", dest.display());
        return Ok(dest);
    }
    if dest.exists() {
        return Err(format!("{} exists but is not a verified install; move it away first", dest.display()));
    }
    let stage = models.join(format!(".staging-{group}"));
    std::fs::create_dir_all(&stage).map_err(|e| format!("{}: {e}", stage.display()))?;
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(30))
        .timeout_read(Duration::from_secs(60))
        .user_agent("chirp-server")
        .build();
    let files = artifacts(group);
    for a in &files {
        fetch(&agent, a, &stage.join(&a.name))?;
    }
    let source = if group == "cpu" {
        let archive = stage.join(&files[0].name);
        eprintln!("extracting {}", files[0].name);
        let tar = bzip2::read::BzDecoder::new(std::fs::File::open(&archive).map_err(|e| e.to_string())?);
        tar::Archive::new(tar).unpack(&stage).map_err(|e| format!("extract {}: {e}", files[0].name))?;
        std::fs::remove_file(&archive).map_err(|e| e.to_string())?;
        stage.join(dir_name)
    } else {
        stage.clone()
    };
    if !asr::model_files_exist(&source) {
        return Err(format!("the {group} download did not contain a complete model"));
    }
    std::fs::write(source.join(MARKER), "downloads-v1").map_err(|e| e.to_string())?;
    std::fs::create_dir_all(dest.parent().unwrap()).map_err(|e| e.to_string())?;
    std::fs::rename(&source, &dest).map_err(|e| format!("move into {}: {e}", dest.display()))?;
    let _ = std::fs::remove_dir_all(&stage);
    eprintln!("{group} model installed in {}", dest.display());
    Ok(dest)
}

/// Download `a` to `path` unless it is already there, then check its hash.
fn fetch(agent: &ureq::Agent, a: &Artifact, path: &Path) -> Result<(), String> {
    if path.is_file() && std::fs::metadata(path).is_ok_and(|m| m.len() == a.size) && sha256(path)? == a.sha256 {
        eprintln!("{}: present, hash checked", a.name);
        return Ok(());
    }
    let part = path.with_file_name(format!("{}.part", a.name));
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&part)
        .map_err(|e| format!("{}: {e}", part.display()))?;
    file.set_len(a.size).map_err(|e| e.to_string())?;
    eprintln!("{}: downloading {:.0} MB", a.name, a.size as f64 / 1e6);
    // Popped from the end, so reversed to fetch the file front to back.
    let mut parts: Vec<(u64, u64)> = (0..a.size).step_by(PART as usize).map(|s| (s, (s + PART).min(a.size))).collect();
    parts.reverse();
    let ranges = Mutex::new(parts);
    let done = AtomicU64::new(0);
    let failure: Mutex<Option<String>> = Mutex::new(None);
    std::thread::scope(|scope| {
        for _ in 0..CONNECTIONS {
            scope.spawn(|| loop {
                if failure.lock().unwrap().is_some() {
                    return;
                }
                let Some((from, to)) = ranges.lock().unwrap().pop() else { return };
                match fetch_range(agent, &a.url, from, to, &file) {
                    Ok(()) => {
                        let before = done.fetch_add(to - from, Ordering::Relaxed);
                        let tenth = |n: u64| n * 10 / a.size;
                        if a.size > PART && tenth(before + to - from) > tenth(before) {
                            eprintln!("{}: {}%", a.name, tenth(before + to - from) * 10);
                        }
                    }
                    Err(e) => *failure.lock().unwrap() = Some(e),
                }
            });
        }
    });
    if let Some(e) = failure.into_inner().unwrap() {
        return Err(format!("{}: {e}", a.name));
    }
    drop(file);
    let hash = sha256(&part)?;
    if hash != a.sha256 {
        return Err(format!("{}: wrong SHA-256 {hash}, expected {}", a.name, a.sha256));
    }
    std::fs::rename(&part, path).map_err(|e| e.to_string())?;
    eprintln!("{}: hash checked", a.name);
    Ok(())
}

/// Bytes `from..to` of `url` into the same place in `file`, with retries.
fn fetch_range(agent: &ureq::Agent, url: &str, from: u64, to: u64, file: &std::fs::File) -> Result<(), String> {
    let mut last = String::new();
    for attempt in 0..5 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_secs(1 << attempt));
        }
        let response = match agent.get(url).set("Range", &format!("bytes={from}-{}", to - 1)).call() {
            Ok(r) if r.status() == 206 => r,
            Ok(r) => return Err(format!("the server does not send byte ranges (HTTP {})", r.status())),
            Err(e) => {
                last = e.to_string();
                continue;
            }
        };
        let mut buf = Vec::with_capacity((to - from) as usize);
        match response.into_reader().take(to - from + 1).read_to_end(&mut buf) {
            Ok(n) if n as u64 == to - from => {}
            Ok(n) => {
                last = format!("short read ({n} of {} bytes)", to - from);
                continue;
            }
            Err(e) => {
                last = e.to_string();
                continue;
            }
        }
        return file.write_all_at(&buf, from).map_err(|e| e.to_string());
    }
    Err(last)
}

fn sha256(path: &Path) -> Result<String, String> {
    let mut file = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut digest = Sha256::new();
    let mut buf = vec![0; 1 << 20];
    loop {
        let n = file.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        digest.update(&buf[..n]);
    }
    Ok(digest.finalize().iter().map(|b| format!("{b:02x}")).collect())
}
