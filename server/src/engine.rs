//! Loading the recognizer: which model, which provider (graphics card or
//! processor), and the decode the sessions call.
use crate::asr;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// One decode of 16 kHz mono audio to text. The server uses the app's
/// recognizer; tests use a fake.
pub trait Recognizer: Send + Sync + 'static {
    fn decode(&self, audio: &[f32]) -> Result<String, String>;
}

/// The app's recognizer and its decode (`asr::transcribe`: one pass, plus the
/// dropped-segment recovery).
pub struct Sherpa(asr::SherpaRecognizer);

impl Recognizer for Sherpa {
    fn decode(&self, audio: &[f32]) -> Result<String, String> {
        asr::transcribe(&self.0, audio)
    }
}

/// The app's directory names under `<models>/sherpa/` (downloads.rs).
pub const FP32_DIR: &str = "sherpa-onnx-nemo-parakeet-tdt-0.6b-v3";
pub const INT8_DIR: &str = "sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8";

/// Threads for the CUDA provider, as in the app (transcribe.rs).
const CUDA_THREADS: i32 = 4;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Requested {
    Auto,
    Cuda,
    Cpu,
}

impl std::str::FromStr for Requested {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "auto" => Ok(Requested::Auto),
            "cuda" => Ok(Requested::Cuda),
            "cpu" => Ok(Requested::Cpu),
            _ => Err(format!("--provider must be cuda, cpu or auto, not {s}")),
        }
    }
}

pub struct LoadOptions {
    pub provider: Requested,
    /// Root holding `sherpa/<model dir>`, laid out as the app's models directory.
    pub models: PathBuf,
    /// One model directory to use instead of the one under `models`.
    pub model_dir: Option<PathBuf>,
}

pub struct Loaded {
    pub recognizer: Sherpa,
    pub provider: &'static str,
    pub dir: PathBuf,
    pub threads: i32,
    pub load_ms: f64,
    pub warmup_ms: f64,
}

impl Loaded {
    pub fn describe(&self) -> String {
        format!(
            "recognizer: {} ({} threads), model {}, load {:.0} ms, warmup {:.0} ms",
            if self.provider == "cuda" { "graphics card (CUDA)" } else { "processor (CPU)" },
            self.threads,
            self.dir.display(),
            self.load_ms,
            self.warmup_ms
        )
    }
}

/// Load the recognizer as the app does: CUDA with the FP32 model and four
/// threads, or CPU with the int8 model; greedy decoding; warmed up on one
/// second of silence. `auto` uses CUDA when it loads and says why not otherwise.
pub fn load(opts: &LoadOptions) -> Result<Loaded, String> {
    match opts.provider {
        Requested::Cuda => {
            cuda_available().map_err(|why| format!("CUDA is not available: {why}"))?;
            log::info!("CUDA is available; loading on the graphics card");
            load_with(opts, "cuda")
        }
        Requested::Cpu => load_with(opts, "cpu"),
        Requested::Auto => match cuda_available() {
            Ok(()) => {
                log::info!("CUDA is available; loading on the graphics card");
                load_with(opts, "cuda").or_else(|e| {
                    log::warn!("CUDA did not load ({e}); using the processor");
                    load_with(opts, "cpu")
                })
            }
            Err(why) => {
                log::info!("CUDA not used: {why}");
                load_with(opts, "cpu")
            }
        },
    }
}

fn load_with(opts: &LoadOptions, provider: &'static str) -> Result<Loaded, String> {
    let dir = model_dir(opts, provider)?;
    let threads = if provider == "cuda" { CUDA_THREADS } else { asr::default_cpu_threads() };
    let start = Instant::now();
    let rec = asr::create_recognizer(&dir, false, provider, threads, false)?;
    let load_ms = ms(start);
    let start = Instant::now();
    asr::transcribe(&rec, &vec![0.0; 16_000])?;
    let warmup_ms = ms(start);
    Ok(Loaded { recognizer: Sherpa(rec), provider, dir, threads, load_ms, warmup_ms })
}

/// The FP32 model for CUDA (as the app). For the CPU, the int8 model (as the
/// app), or the FP32 model when only that one is installed.
fn model_dir(opts: &LoadOptions, provider: &str) -> Result<PathBuf, String> {
    if let Some(dir) = &opts.model_dir {
        return if asr::model_files_exist(dir) {
            Ok(dir.clone())
        } else {
            Err(format!("No Parakeet model in {}", dir.display()))
        };
    }
    let sherpa = opts.models.join("sherpa");
    let candidates: &[&str] = if provider == "cuda" { &[FP32_DIR] } else { &[INT8_DIR, FP32_DIR] };
    candidates
        .iter()
        .map(|name| sherpa.join(name))
        .find(|dir| asr::model_files_exist(dir))
        .ok_or_else(|| {
            let group = if provider == "cuda" { "fp32" } else { "cpu" };
            format!(
                "No {provider} model under {}; run `chirp-server download-model --models {} {group}`",
                sherpa.display(),
                opts.models.display()
            )
        })
}

/// Whether the CUDA provider can run here: this build links the GPU
/// sherpa-onnx, the NVIDIA driver is present with at least one card, and the
/// CUDA provider library loads with all its CUDA and cuDNN dependencies.
/// Checked before creating a session because a missing library otherwise
/// surfaces later, inside a decode.
pub fn cuda_available() -> Result<(), String> {
    if cfg!(feature = "static") {
        return Err("this build is CPU only (built with the static sherpa-onnx)".into());
    }
    // SAFETY: loading the NVIDIA driver library and calling its documented
    // entry points cuInit and cuDeviceGetCount with valid arguments.
    unsafe {
        let driver = libloading::Library::new("libcuda.so.1")
            .map_err(|e| format!("no NVIDIA driver library (libcuda.so.1): {e}"))?;
        let init: libloading::Symbol<unsafe extern "C" fn(u32) -> i32> =
            driver.get(b"cuInit\0").map_err(|e| e.to_string())?;
        let code = init(0);
        if code != 0 {
            return Err(format!("the NVIDIA driver did not start (cuInit error {code}); is a card passed to this container?"));
        }
        let count: libloading::Symbol<unsafe extern "C" fn(*mut i32) -> i32> =
            driver.get(b"cuDeviceGetCount\0").map_err(|e| e.to_string())?;
        let mut n = 0;
        if count(&mut n) != 0 || n < 1 {
            return Err("no NVIDIA graphics card is visible".into());
        }
        // The libraries onnxruntime's CUDA provider needs (its DT_NEEDED
        // entries in the sherpa-onnx CUDA 12 / cuDNN 9 build). The provider
        // itself must be loaded by onnxruntime only: its initializers expect
        // onnxruntime's provider host to be set up first.
        for name in CUDA_PROVIDER_NEEDS {
            let lib = libloading::os::unix::Library::open(
                Some(name),
                libloading::os::unix::RTLD_NOW | libloading::os::unix::RTLD_LOCAL,
            )
            .map_err(|e| format!("a CUDA library the provider needs does not load: {e}"))?;
            std::mem::forget(lib); // onnxruntime loads it next anyway.
        }
    }
    let provider = onnxruntime_dir()?.join("libonnxruntime_providers_cuda.so");
    if !provider.is_file() {
        return Err(format!("{} is missing", provider.display()));
    }
    Ok(())
}

const CUDA_PROVIDER_NEEDS: [&str; 6] =
    ["libcudart.so.12", "libcublasLt.so.12", "libcublas.so.12", "libcurand.so.10", "libcufft.so.11", "libcudnn.so.9"];

/// The directory of the loaded onnxruntime library, where it looks for its providers.
fn onnxruntime_dir() -> Result<PathBuf, String> {
    let maps = std::fs::read_to_string("/proc/self/maps").map_err(|e| e.to_string())?;
    maps.lines()
        .filter_map(|line| line.split_whitespace().nth(5))
        .map(Path::new)
        .find(|path| path.file_name().is_some_and(|n| n.to_string_lossy().starts_with("libonnxruntime.so")))
        .and_then(|path| path.parent().map(Path::to_path_buf))
        .ok_or_else(|| "onnxruntime is not loaded as a shared library".to_string())
}

/// The default models root: `$CHIRP_MODELS_DIR`, else the app's location
/// (`$XDG_CONFIG_HOME/com.chirp.app/models`).
pub fn default_models() -> PathBuf {
    std::env::var_os("CHIRP_MODELS_DIR").map(PathBuf::from).unwrap_or_else(|| {
        let config = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
            .unwrap_or_else(|| PathBuf::from("."));
        config.join("com.chirp.app").join("models")
    })
}

pub fn ms(start: Instant) -> f64 {
    start.elapsed().as_secs_f64() * 1000.0
}

/// 16 kHz mono f32 samples in [-1, 1]; multi-channel audio is averaged.
pub fn read_wav(path: &Path) -> Result<Vec<f32>, String> {
    let reader = hound::WavReader::open(path).map_err(|e| format!("{}: not a WAV file: {e}", path.display()))?;
    let spec = reader.spec();
    if spec.sample_rate != 16_000 {
        return Err(format!("Audio must be 16 kHz, got {} Hz", spec.sample_rate));
    }
    let interleaved: Vec<f32> = match spec.sample_format {
        hound::SampleFormat::Float => reader.into_samples::<f32>().collect::<Result<_, _>>(),
        hound::SampleFormat::Int => {
            let scale = 1.0 / (1u64 << (spec.bits_per_sample - 1)) as f32;
            reader.into_samples::<i32>().map(|s| s.map(|s| s as f32 * scale)).collect::<Result<_, _>>()
        }
    }
    .map_err(|e| format!("Bad WAV data: {e}"))?;
    let channels = spec.channels.max(1) as usize;
    Ok(interleaved.chunks(channels).map(|frame| frame.iter().sum::<f32>() / frame.len() as f32).collect())
}

/// The app's complete-recording path (`asr::transcribe_recording`).
pub fn recognize_recording(recognizer: &Sherpa, audio: &[f32]) -> Result<String, String> {
    asr::transcribe_recording(&recognizer.0, audio)
}
