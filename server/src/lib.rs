//! chirp-server: Chirp's speech recognizer as a dictation server.
//!
//! The recognizer and the spoken-commands pass are the app's own files,
//! compiled here by path, so there is one recognizer, not two. See
//! docs/v2/SERVER.md and docs/v2/PROTOCOL.md.

// Some helpers in these files are used only by the app.
#[allow(dead_code)]
#[path = "../../src-tauri/src/asr.rs"]
mod asr;
#[allow(dead_code)]
#[path = "../../src-tauri/src/cleanup.rs"]
mod cleanup;

pub mod download;
pub mod engine;
pub mod partial;
pub mod pipeline;
pub mod protocol;
pub mod server;
pub mod session;

/// The app's final-transcript path for a complete recording: chunked
/// recognition, then the post-processing a dictation gets.
pub fn transcribe_recording(recognizer: &engine::Sherpa, audio: &[f32]) -> Result<String, String> {
    let raw = engine::recognize_recording(recognizer, audio)?;
    Ok(pipeline::finish(&raw, &protocol::Context::default()).text)
}
