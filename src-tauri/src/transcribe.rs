use std::path::PathBuf;
use tauri::AppHandle;

use crate::settings::models_dir;
use crate::state::SherpaRecognizer;

// The recognizer itself lives in `asr.rs`, shared with `chirp-server`.
pub use crate::asr::{chunk_audio, merge_transcriptions, model_files_exist, transcribe, transcribe_recording};

/// Model metadata: (archive name, download url, extracted dir name, size in bytes)
fn model_info(model: &str) -> (&'static str, &'static str, &'static str, u64) {
    match model {
        "parakeet-tdt-0.6b" => (
            "sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8.tar.bz2",
            "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8.tar.bz2",
            "sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8",
            487_000_000,
        ),
        _ => model_info("parakeet-tdt-0.6b"),
    }
}

/// Model file sizes for status reporting
pub fn model_size_bytes(model: &str) -> u64 {
    model_info(model).3
}

/// Get the expected path for the model directory
pub fn model_dir(model: &str) -> PathBuf {
    let (_, _, dir_name, _) = model_info(model);
    models_dir().join("sherpa").join(dir_name)
}

/// Check if a model exists on disk
pub fn model_exists(model: &str) -> bool {
    model_files_exist(&model_dir(model))
}

/// Load a sherpa-onnx offline recognizer from disk.
///
/// Parakeet is speech recognition only: there is no contextual biasing, so
/// editing Words never rebuilds the recognizer. Spellings reach the cleanup
/// model as its dictionary instead.
pub fn load_model(model: &str, beam_search: bool) -> Result<SherpaRecognizer, String> {
    let requested = std::env::var("CHIRP_ASR_PROVIDER").unwrap_or_else(|_| "auto".into());
    if !matches!(requested.as_str(), "auto" | "cpu" | "cuda") { return Err("CHIRP_ASR_PROVIDER must be auto, cpu or cuda".into()); }
    let cpu_threads = crate::asr::default_cpu_threads();
    let load = |dir: &std::path::Path, provider, threads| {
        let start = std::time::Instant::now();
        let rec = load_model_config(dir, beam_search, provider, threads, false)?;
        log::info!("ASR {provider} load: {:.1}ms", start.elapsed().as_secs_f64()*1000.0);
        let start = std::time::Instant::now();
        transcribe(&rec, &vec![0.0; 16000])?;
        log::info!("ASR {provider} warmup: {:.1}ms", start.elapsed().as_secs_f64()*1000.0);
        Ok::<_,String>(rec)
    };
    if requested != "cpu" && crate::engine::gpu_runtime() {
        crate::engine::remember_failure("CUDA model load/warmup did not finish")?;
        match load(&crate::downloads::fp32_dir(), "cuda", 4) {
            Ok(rec) => { crate::engine::warmed_gpu(); crate::cleanup::warm_up(); return Ok(rec); }
            Err(e) => { crate::engine::disable_gpu(&e); log::warn!("CUDA failed: {e}; using CPU int8"); }
        }
    }
    let dir = std::env::var_os("CHIRP_ASR_MODEL_DIR").map(PathBuf::from).unwrap_or_else(|| model_dir(model));
    let rec = load(&dir, "cpu", cpu_threads)?;
    crate::engine::set_active("cpu");
    crate::cleanup::warm_up();
    Ok(rec)
}

/// Explicit configuration for reproducible benchmarks; fallback may be disabled.
pub fn load_model_config(dir: &std::path::Path, beam_search: bool, provider: &str, n_threads: i32, fallback: bool) -> Result<SherpaRecognizer, String> {
    if !matches!(provider, "cpu" | "cuda") || n_threads < 1 { return Err("Expected cpu/cuda and positive thread count".into()); }
    let provider = if provider == "cuda" && !cuda_runtime_available() {
        if !fallback { return Err("CUDA provider/driver dependencies cannot be loaded; use bench/run.ps1 -Provider cuda".into()); }
        log::warn!("CUDA runtime unavailable; using CPU");
        "cpu"
    } else { provider };
    crate::asr::observe_decodes(trace_decode);
    crate::asr::create_recognizer(dir, beam_search, provider, n_threads, fallback)
}

/// Per-dictation timing and opt-in capture of every recognizer call.
fn trace_decode(total_start: std::time::Instant, audio: &[f32], text: Option<&str>) {
    if let Some(trace) = crate::performance::Trace::current() {
        trace.asr(total_start);
        if let Some(capture) = trace.capture() {
            let t = std::time::Instant::now();
            capture.asr_input(audio, text, if text.is_none() {Some("No recognition result")} else {None});
            trace.stage("capture_copy", t);
        }
    }
}

/// Catch absent driver/runtime DLLs before constructing ONNX sessions. A native
/// inference crash cannot be caught by Rust; incompatible models remain opt-in.
pub fn cuda_runtime_available() -> bool {
    if crate::engine::gpu_runtime() { return true; }
    // Benchmarks use isolated DLLs beside their executable.
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_DEFAULT_DIRS};
    let name: Vec<u16> = "onnxruntime.dll".encode_utf16().chain(Some(0)).collect();
    let mut ort = unsafe { GetModuleHandleW(name.as_ptr()) };
    if ort.is_null() {
        if let Ok(exe) = std::env::current_exe() {
            use std::os::windows::ffi::OsStrExt;
            let path: Vec<u16> = exe.parent().unwrap().join("onnxruntime.dll").as_os_str().encode_wide().chain(Some(0)).collect();
            ort = unsafe { LoadLibraryExW(path.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS) };
        }
    }
    !ort.is_null() && unsafe { GetProcAddress(ort, b"OrtSessionOptionsAppendExecutionProvider_CUDA\0".as_ptr()) }.is_some() && crate::engine::nvidia_available()
}

pub async fn download_model(_model: &str, app_handle: AppHandle) -> Result<(), String> {
    crate::downloads::cpu(Some(&app_handle)).await
}

/// Transcribe a VAD segment with the preferred lead-in. Parakeet sometimes
/// returns nothing depending on where audio starts, so an empty result is
/// retried with no lead-in, then with all of it.
pub fn transcribe_segment(
    recognizer: &SherpaRecognizer,
    segment: &crate::audio::Segment,
) -> Result<String, String> {
    let lead = segment.lead;
    let starts = [lead - lead.min(crate::audio::VAD_LEAD_IN_SAMPLES), lead, 0];
    let mut text = String::new();
    for (i, &from) in starts.iter().enumerate() {
        if starts[..i].contains(&from) { continue; }
        if i > 0 { log::info!("Empty segment transcript; retrying with {from} of {lead} lead-in samples skipped"); }
        text = transcribe(recognizer, &segment.audio[from..])?;
        if !text.is_empty() { break; }
    }
    Ok(text)
}
