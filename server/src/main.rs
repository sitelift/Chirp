//! chirp-server: Chirp's speech recognizer without the desktop app.
//!
//! The recognizer and the spoken-commands pass are the app's own files,
//! compiled here by path; this file only adds WAV input, timing and a small
//! loopback HTTP endpoint. See docs/v2/SERVER.md.
// Some helpers in these files are used only by the app.
#[allow(dead_code)]
#[path = "../../src-tauri/src/asr.rs"]
mod asr;
#[allow(dead_code)]
#[path = "../../src-tauri/src/cleanup.rs"]
mod cleanup;

use std::io::Read;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Instant;

const SAMPLE_RATE: u32 = 16_000;
/// The app's CPU model; the same directory name it installs under.
const MODEL_DIR_NAME: &str = "sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8";
/// Ten minutes of 16 kHz stereo float audio, the app's recording limit, with room to spare.
const MAX_BODY_BYTES: usize = 160 * 1024 * 1024;

const USAGE: &str = "usage:
  chirp-server transcribe <file.wav> [--model-dir DIR]
  chirp-server serve --listen 127.0.0.1:PORT [--model-dir DIR]

Audio must be a 16 kHz WAV (any channel count, 16/24/32-bit integer or 32-bit float).
The model directory defaults to $CHIRP_ASR_MODEL_DIR, then
<config dir>/com.chirp.app/models/sherpa/sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8
(the app's own location; $CHIRP_MODELS_DIR replaces <config dir>/com.chirp.app/models).";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("transcribe") => cmd_transcribe(&args[1..]),
        Some("serve") => cmd_serve(&args[1..]),
        _ => Err(USAGE.to_string()),
    };
    if let Err(e) = result {
        eprintln!("{e}");
        std::process::exit(2);
    }
}

/// `--name value` from the arguments, removing both.
fn take_option(args: &mut Vec<String>, name: &str) -> Result<Option<String>, String> {
    let Some(i) = args.iter().position(|a| a == name) else { return Ok(None) };
    if i + 1 >= args.len() {
        return Err(format!("{name} needs a value\n\n{USAGE}"));
    }
    let value = args.remove(i + 1);
    args.remove(i);
    Ok(Some(value))
}

fn model_dir(option: Option<String>) -> PathBuf {
    if let Some(dir) = option.or_else(|| std::env::var("CHIRP_ASR_MODEL_DIR").ok()) {
        return PathBuf::from(dir);
    }
    let models = std::env::var_os("CHIRP_MODELS_DIR").map(PathBuf::from).unwrap_or_else(|| {
        let config = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
            .unwrap_or_else(|| PathBuf::from("."));
        config.join("com.chirp.app").join("models")
    });
    models.join("sherpa").join(MODEL_DIR_NAME)
}

/// Load the CPU recognizer the way the app does: default thread count, greedy
/// decoding, then one second of silence to warm it up.
fn load(dir: &Path) -> Result<asr::SherpaRecognizer, String> {
    if !asr::model_files_exist(dir) {
        return Err(format!("No Parakeet model in {}\n\n{USAGE}", dir.display()));
    }
    let threads = asr::default_cpu_threads();
    let start = Instant::now();
    let rec = asr::create_recognizer(dir, false, "cpu", threads, false)?;
    let load_ms = ms(start);
    let start = Instant::now();
    asr::transcribe(&rec, &vec![0.0; SAMPLE_RATE as usize])?;
    eprintln!(
        "model: {} (cpu, {threads} threads), load {load_ms:.0} ms, warmup {:.0} ms",
        dir.display(),
        ms(start)
    );
    Ok(rec)
}

struct Transcript {
    text: String,
    audio_seconds: f64,
    recognition_ms: f64,
}

/// The app's final-transcript path: the complete recording through the
/// recognizer, then spoken commands ("comma", "new line", ...).
fn recognize(rec: &asr::SherpaRecognizer, wav: impl Read) -> Result<Transcript, String> {
    let samples = read_wav(wav)?;
    let start = Instant::now();
    let raw = asr::transcribe_recording(rec, &samples)?;
    let recognition_ms = ms(start);
    Ok(Transcript {
        text: cleanup::spoken_text(&[raw]),
        audio_seconds: samples.len() as f64 / SAMPLE_RATE as f64,
        recognition_ms,
    })
}

/// 16 kHz mono f32 samples in [-1, 1]; multi-channel audio is averaged.
fn read_wav(input: impl Read) -> Result<Vec<f32>, String> {
    let reader = hound::WavReader::new(input).map_err(|e| format!("Not a WAV file: {e}"))?;
    let spec = reader.spec();
    if spec.sample_rate != SAMPLE_RATE {
        return Err(format!("Audio must be 16 kHz, got {} Hz", spec.sample_rate));
    }
    let interleaved: Vec<f32> = match spec.sample_format {
        hound::SampleFormat::Float => reader.into_samples::<f32>().collect::<Result<_, _>>(),
        hound::SampleFormat::Int => {
            let scale = 1.0 / (1u64 << (spec.bits_per_sample - 1)) as f32;
            reader
                .into_samples::<i32>()
                .map(|s| s.map(|s| s as f32 * scale))
                .collect::<Result<_, _>>()
        }
    }
    .map_err(|e| format!("Bad WAV data: {e}"))?;
    let channels = spec.channels.max(1) as usize;
    Ok(interleaved
        .chunks(channels)
        .map(|frame| frame.iter().sum::<f32>() / frame.len() as f32)
        .collect())
}

fn ms(start: Instant) -> f64 {
    start.elapsed().as_secs_f64() * 1000.0
}

fn cmd_transcribe(args: &[String]) -> Result<(), String> {
    let mut args = args.to_vec();
    let dir = model_dir(take_option(&mut args, "--model-dir")?);
    let [file] = args.as_slice() else { return Err(USAGE.to_string()) };
    let rec = load(&dir)?;
    let input = std::fs::File::open(file).map_err(|e| format!("{file}: {e}"))?;
    let t = recognize(&rec, std::io::BufReader::new(input))?;
    println!("{}", t.text);
    eprintln!("audio {:.2} s, recognition {:.0} ms", t.audio_seconds, t.recognition_ms);
    Ok(())
}

fn cmd_serve(args: &[String]) -> Result<(), String> {
    let mut args = args.to_vec();
    let dir = model_dir(take_option(&mut args, "--model-dir")?);
    let listen = take_option(&mut args, "--listen")?.ok_or_else(|| USAGE.to_string())?;
    if !args.is_empty() {
        return Err(USAGE.to_string());
    }
    let addr: SocketAddr = listen.parse().map_err(|e| format!("--listen {listen}: {e}"))?;
    // No TLS and no authentication yet, so never listen beyond this machine.
    if !addr.ip().is_loopback() {
        return Err(format!("--listen must be a loopback address, got {}", addr.ip()));
    }
    let rec = load(&dir)?;
    let server = tiny_http::Server::http(addr).map_err(|e| format!("listen {addr}: {e}"))?;
    eprintln!("listening on http://{addr} (POST /transcribe with a WAV body)");
    // One request at a time: the recognizer is shared and requests are short.
    for mut request in server.incoming_requests() {
        let (status, body) = handle(&rec, &mut request);
        let response = tiny_http::Response::from_string(body.to_string())
            .with_status_code(status)
            .with_header(tiny_http::Header::from_bytes("Content-Type", "application/json").unwrap());
        if let Err(e) = request.respond(response) {
            eprintln!("respond: {e}");
        }
    }
    Ok(())
}

fn handle(rec: &asr::SherpaRecognizer, request: &mut tiny_http::Request) -> (u16, serde_json::Value) {
    let error = |status, message: String| (status, serde_json::json!({ "error": message }));
    if request.url() != "/transcribe" {
        return error(404, "not found".into());
    }
    if *request.method() != tiny_http::Method::Post {
        return error(405, "use POST".into());
    }
    if request.body_length().is_some_and(|n| n > MAX_BODY_BYTES) {
        return error(413, "body too large".into());
    }
    let mut body = Vec::new();
    if let Err(e) = request.as_reader().take(MAX_BODY_BYTES as u64 + 1).read_to_end(&mut body) {
        return error(400, format!("read body: {e}"));
    }
    if body.len() > MAX_BODY_BYTES {
        return error(413, "body too large".into());
    }
    match recognize(rec, std::io::Cursor::new(body)) {
        Ok(t) => {
            eprintln!("transcribed {:.2} s in {:.0} ms", t.audio_seconds, t.recognition_ms);
            (
                200,
                serde_json::json!({
                    "text": t.text,
                    "audio_seconds": t.audio_seconds,
                    "recognition_ms": t.recognition_ms.round() as u64,
                }),
            )
        }
        Err(e) => error(400, e),
    }
}
