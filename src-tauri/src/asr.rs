//! The portable recognizer: build a sherpa-onnx Parakeet TDT recognizer from a
//! model directory and turn 16 kHz mono audio into text.
//!
//! No Tauri, Windows or app-state imports live here, so the headless
//! `chirp-server` (`server/`) compiles this same file. App concerns stay in
//! `transcribe.rs`: model paths, CUDA runtime selection and download, and the
//! VAD segment retry. The app's per-dictation tracing attaches through
//! [`observe_decodes`].
use sherpa_onnx::{
    OfflineModelConfig, OfflineRecognizer, OfflineRecognizerConfig,
    OfflineTransducerModelConfig,
};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Instant;

/// Thread-safe wrapper for sherpa-onnx OfflineRecognizer.
/// SAFETY: sherpa-onnx's C API is internally thread-safe (all state is behind
/// mutexes in the C++ implementation). We additionally wrap in Arc and only
/// call from spawn_blocking tasks. See: k2-fsa/sherpa-onnx c-api.h
pub struct SherpaRecognizer(pub OfflineRecognizer);
unsafe impl Send for SherpaRecognizer {}
unsafe impl Sync for SherpaRecognizer {}

/// Called after every decode with its start time, the exact input and the
/// text (None when sherpa returned no result).
pub type DecodeObserver = fn(Instant, &[f32], Option<&str>);
static OBSERVER: OnceLock<DecodeObserver> = OnceLock::new();

/// Register the decode observer. The first registration wins.
pub fn observe_decodes(observer: DecodeObserver) {
    let _ = OBSERVER.set(observer);
}

/// CPU threads for recognition: available cores clamped to 1..=6, or
/// `CHIRP_ASR_THREADS` when set to a positive number.
pub fn default_cpu_threads() -> i32 {
    let cpu_threads = std::thread::available_parallelism().map(|n| n.get().clamp(1,6) as i32).unwrap_or(4);
    std::env::var("CHIRP_ASR_THREADS").ok().and_then(|s| s.parse::<i32>().ok()).filter(|n| *n > 0).unwrap_or(cpu_threads)
}

/// Create the recognizer for an already chosen provider ("cpu" or "cuda").
/// With `fallback`, a CUDA session that fails to construct is retried on CPU.
pub fn create_recognizer(dir: &Path, beam_search: bool, provider: &str, n_threads: i32, fallback: bool) -> Result<SherpaRecognizer, String> {
    if !dir.exists() {
        return Err(format!("Model directory not found: {}", dir.display()));
    }

    let tokens = dir.join("tokens.txt");
    if !tokens.exists() {
        return Err("tokens.txt not found".to_string());
    }


    // Parakeet TDT uses transducer (encoder/decoder/joiner)
    let encoder = find_model_file(&dir, "encoder")
        .ok_or_else(|| "Encoder model file not found".to_string())?;
    let decoder = find_model_file(&dir, "decoder")
        .ok_or_else(|| "Decoder model file not found".to_string())?;
    let joiner = find_model_file(&dir, "joiner")
        .ok_or_else(|| "Joiner model file not found".to_string())?;

    // Older versions wrote a hotwords file next to the model.
    let _ = std::fs::remove_file(dir.join("hotwords.txt"));

    let decoding_method = if beam_search { "modified_beam_search" } else { "greedy_search" };
    log::info!(
        "Loading Parakeet TDT model from {} with {} threads, decoding={}",
        dir.display(),
        n_threads,
        decoding_method,
    );

    let mc = OfflineModelConfig {
        transducer: OfflineTransducerModelConfig {
            encoder: Some(encoder.to_string_lossy().into_owned()),
            decoder: Some(decoder.to_string_lossy().into_owned()),
            joiner: Some(joiner.to_string_lossy().into_owned()),
        },
        tokens: Some(tokens.to_string_lossy().into_owned()),
        num_threads: n_threads,
        provider: Some(provider.to_string()),
        debug: false,
        ..Default::default()
    };

    let mut config = OfflineRecognizerConfig {
        model_config: mc,
        decoding_method: Some(decoding_method.to_string()),
        max_active_paths: if beam_search { 8 } else { 4 },
        ..Default::default()
    };
    let rec = OfflineRecognizer::create(&config);
    let rec = if rec.is_none() && provider == "cuda" && fallback {
        log::warn!("CUDA failed; retrying CPU");
        config.model_config.provider = Some("cpu".into());
        OfflineRecognizer::create(&config)
    } else { rec };
    rec.map(SherpaRecognizer)
        .ok_or_else(|| "Failed to create sherpa-onnx recognizer — check model files".to_string())
}

/// Find a model file matching a prefix (e.g. "encoder") with .onnx extension
fn find_model_file(dir: &std::path::Path, prefix: &str) -> Option<PathBuf> {
    let mut matches = std::fs::read_dir(dir).ok()?.flatten().map(|entry| entry.path()).filter(|path| {
        let name = path.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
        name.contains(prefix) && name.ends_with(".onnx")
    });
    let first = matches.next()?;
    if matches.next().is_some() { return None; } // Never choose precision by directory iteration order.
    Some(first)
}

pub fn model_files_exist(dir: &std::path::Path) -> bool {
    dir.join("tokens.txt").is_file() && ["encoder", "decoder", "joiner"].iter().all(|p| find_model_file(dir,p).is_some_and(|f| std::fs::metadata(f).is_ok_and(|m|m.len()>0)))
}

/// Segments shorter than this are never re-split (each half must stay >= 2s).
const DROPOUT_MIN_SAMPLES: usize = 4 * 16000;
/// Dense VAD speech runs ~2-3 words/s; far below this means words were lost.
const DROPOUT_WORDS_PER_SEC: f32 = 0.5;

/// Run transcription on audio samples using sherpa-onnx.
///
/// Parakeet TDT occasionally decodes a long, clearly voiced segment to
/// nothing (both int8 and fp32; observed on a 17.3s VAD segment whose halves
/// transcribe cleanly). When the output is implausibly sparse for the audio
/// length, split at the quietest point near the middle and decode the halves.
pub fn transcribe(
    recognizer: &SherpaRecognizer,
    audio: &[f32],
) -> Result<String, String> {
    let text = decode(recognizer, audio)?;
    if audio.len() < DROPOUT_MIN_SAMPLES {
        return Ok(text);
    }
    let words = text.split_whitespace().count();
    let secs = audio.len() as f32 / 16000.0;
    if words as f32 >= secs * DROPOUT_WORDS_PER_SEC {
        return Ok(text);
    }
    let mid = quietest_split(audio);
    let (Ok(left), Ok(right)) = (transcribe(recognizer, &audio[..mid]), transcribe(recognizer, &audio[mid..])) else {
        return Ok(text);
    };
    let recovered = format!("{left} {right}").trim().to_string();
    let recovered_words = recovered.split_whitespace().count();
    if recovered_words >= 3 && recovered_words > words {
        log::warn!("ASR dropout on {secs:.1}s segment ({words} words); split decode recovered {recovered_words} words");
        Ok(recovered)
    } else {
        Ok(text)
    }
}

/// Index of the lowest-energy 20ms window within the middle half of `audio`,
/// so a re-split lands in a pause rather than mid-word where possible.
fn quietest_split(audio: &[f32]) -> usize {
    const WIN: usize = 320;
    let (lo, hi) = (audio.len() / 4, audio.len() * 3 / 4);
    (lo..hi.saturating_sub(WIN))
        .step_by(WIN / 2)
        .min_by(|&a, &b| {
            let e = |i: usize| audio[i..i + WIN].iter().map(|s| s * s).sum::<f32>();
            e(a).total_cmp(&e(b))
        })
        .map_or(audio.len() / 2, |i| i + WIN / 2)
}

fn decode(
    recognizer: &SherpaRecognizer,
    audio: &[f32],
) -> Result<String, String> {
    let total_start = std::time::Instant::now();
    let stream = recognizer.0.create_stream();
    stream.accept_waveform(16000, audio);

    let start = std::time::Instant::now();
    recognizer.0.decode(&stream);
    let elapsed = start.elapsed();
    log::info!("Sherpa-onnx inference took {:.0}ms", elapsed.as_millis());

    let result = stream.get_result();
    if let Some(observe) = OBSERVER.get() {
        observe(total_start, audio, result.as_ref().map(|r| r.text.trim()));
    }
    let result = result.ok_or_else(|| "No recognition result".to_string())?;
    Ok(result.text.trim().to_string())
}

/// Recognize all recorded audio, including quiet words before VAD would mark
/// speech. VAD boundaries are useful for speculative prefixes, but can omit a
/// negation or split a word even with a short lead-in. Bound inference size for
/// long recordings with overlapping chunks; never discard the gaps as silence.
pub fn transcribe_recording(
    recognizer: &SherpaRecognizer,
    audio: &[f32],
) -> Result<String, String> {
    if audio.is_empty() {
        return Ok(String::new());
    }
    // Real dictations up to 69s decode more faithfully as one utterance than
    // at the old 30s boundaries. Keep that context, with a finite upper bound
    // for the app's ten-minute recording limit.
    let texts = recording_chunks(audio)
        .into_iter()
        .map(|chunk| transcribe(recognizer, chunk))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(merge_transcriptions(texts))
}

/// Keep ordinary dictations together. For longer recordings, cut near a quiet
/// point within the middle half of a 90s window, retaining a second of overlap.
/// No samples are classified as dispensable silence: every gap is decoded.
pub(crate) fn recording_chunks(audio: &[f32]) -> Vec<&[f32]> {
    const MAX: usize = 90 * 16000;
    const OVERLAP: usize = 16000;
    let mut chunks = Vec::new();
    let mut start = 0;
    while audio.len() - start > MAX {
        let end = start + recording_split(&audio[start..start + MAX]);
        chunks.push(&audio[start..end]);
        start = end - OVERLAP;
    }
    chunks.push(&audio[start..]);
    chunks
}

fn recording_split(audio: &[f32]) -> usize {
    const WIN: usize = 1600; // Prefer a sustained 100ms pause to a single quiet phoneme.
    let (lo, hi) = (audio.len() / 4, audio.len() * 3 / 4);
    (lo..hi - WIN)
        .step_by(160)
        .min_by(|&a, &b| {
            let energy = |i: usize| audio[i..i + WIN].iter().map(|s| s * s).sum::<f32>();
            // At equal energy use the end of the pause. Starting the overlap
            // at its beginning can re-decode the last syllable as a new word.
            energy(a).total_cmp(&energy(b)).then_with(|| b.cmp(&a))
        })
        .map_or(audio.len() / 2, |i| i + WIN)
}

/// Split audio into overlapping chunks for transcription
pub fn chunk_audio(samples: &[f32], sample_rate: u32, chunk_secs: f32, overlap_secs: f32) -> Vec<&[f32]> {
    let chunk_samples = (chunk_secs * sample_rate as f32) as usize;
    let overlap_samples = (overlap_secs * sample_rate as f32) as usize;
    let step = chunk_samples - overlap_samples;

    if samples.len() <= chunk_samples {
        return vec![samples];
    }

    let mut chunks = Vec::new();
    let mut pos = 0;

    while pos < samples.len() {
        let end = (pos + chunk_samples).min(samples.len());
        chunks.push(&samples[pos..end]);
        if end >= samples.len() {
            break;
        }
        pos += step;
    }

    chunks
}

/// Merge transcriptions from overlapping chunks, deduplicating words at boundaries.
/// Finds the longest suffix of chunk N that matches a prefix of chunk N+1 and removes it.
pub fn merge_transcriptions(segments: Vec<String>) -> String {
    let segments: Vec<&str> = segments.iter().map(|s| s.trim()).filter(|s| !s.is_empty()).collect();
    if segments.is_empty() {
        return String::new();
    }

    let mut merged = segments[0].to_string();

    for next in &segments[1..] {
        let prev_words: Vec<&str> = merged.split_whitespace().collect();
        let next_words: Vec<&str> = next.split_whitespace().collect();

        // Look for the longest suffix of prev that matches a prefix of next.
        // Only check up to 8 words (overlap region is small).
        let max_check = prev_words.len().min(next_words.len()).min(8);
        let mut best_overlap = 0;

        for len in 1..=max_check {
            let suffix = &prev_words[prev_words.len() - len..];
            let prefix = &next_words[..len];
            if suffix.iter().zip(prefix.iter()).all(|(a, b)| {
                a.to_lowercase().trim_matches(|c: char| c.is_ascii_punctuation())
                    == b.to_lowercase().trim_matches(|c: char| c.is_ascii_punctuation())
            }) {
                best_overlap = len;
            }
        }

        if best_overlap > 0 {
            let remainder = next_words[best_overlap..].join(" ");
            if !remainder.is_empty() {
                merged.push(' ');
                merged.push_str(&remainder);
            }
        } else {
            merged.push(' ');
            merged.push_str(next);
        }
    }

    merged
}

#[cfg(test)]
mod tests {
    use super::{merge_transcriptions, quietest_split, recording_chunks};

    #[test]
    fn recording_chunks_retain_quiet_gaps_and_the_last_sample() {
        let mut audio: Vec<f32> = (0..(16000 * 180 + 17)).map(|i| i as f32).collect();
        audio[16000 * 88..16000 * 92].fill(0.0);
        let chunks = recording_chunks(&audio);
        assert!(chunks.iter().all(|chunk| chunk.len() <= 16000 * 90));
        let mut reconstructed = chunks[0].to_vec();
        for chunk in &chunks[1..] {
            assert_eq!(&reconstructed[reconstructed.len() - 16000..], &chunk[..16000]);
            reconstructed.extend_from_slice(&chunk[16000..]);
        }
        assert_eq!(reconstructed, audio);
    }

    #[test]
    fn long_recording_boundary_uses_a_pause_without_discarding_it() {
        let mut audio = vec![0.2; 16000 * 120];
        audio[16000 * 48..16000 * 49].fill(0.0);
        let chunks = recording_chunks(&audio);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].len(), 16000 * 49);
        assert_eq!(chunks[1].len(), audio.len() - chunks[0].len() + 16000);
        assert!(chunks[1].len() <= 90 * 16000);
    }

    #[test]
    fn overlapping_chunks_preserve_the_negation_after_the_boundary() {
        let text = merge_transcriptions(vec![
            "We need to change the system prompt.".into(),
            "the system prompt. I don't think we need to validate responses.".into(),
        ]);
        assert_eq!(text, "We need to change the system prompt. I don't think we need to validate responses.");
    }

    #[test]
    fn overlap_removal_keeps_repetition_inside_the_message() {
        let text = merge_transcriptions(vec![
            "I really really want this.".into(),
            "want this. Keep both words.".into(),
        ]);
        assert_eq!(text, "I really really want this. Keep both words.");
    }

    #[test]
    fn split_lands_in_the_pause_near_the_middle() {
        let mut audio = vec![0.3f32; 16000 * 10];
        audio[16000 * 6..16000 * 6 + 1600].fill(0.0);
        let at = quietest_split(&audio);
        assert!((16000 * 6..16000 * 6 + 1600).contains(&at), "{at}");
    }

    #[test]
    fn split_stays_in_the_middle_half_when_the_pause_is_at_the_edge() {
        let mut audio = vec![0.3f32; 16000 * 10];
        audio[..16000].fill(0.0);
        let at = quietest_split(&audio);
        assert!((audio.len() / 4..audio.len() * 3 / 4).contains(&at), "{at}");
    }
}
