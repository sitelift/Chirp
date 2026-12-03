//! chirp-server: Chirp's speech recognizer as a dictation server.
//!
//! The recognizer, the spoken-commands pass and the router that decides
//! when text goes to a cleanup model are the app's own files, compiled here
//! by path, so there is one of each, not two. See
//! docs/v2/SERVER.md and docs/v2/PROTOCOL.md.

// Some helpers in these files are used only by the app.
#[allow(dead_code)]
#[path = "../../src-tauri/src/asr.rs"]
mod asr;
#[allow(dead_code)]
#[path = "../../src-tauri/src/cleanup.rs"]
mod cleanup;
#[path = "../../src-tauri/src/router.rs"]
mod router;

pub mod download;
pub mod engine;
pub mod memory;
pub mod normalizer;
pub mod partial;
pub mod pipeline;
pub mod protocol;
pub mod server;
pub mod session;

/// The app's final-transcript path for a complete recording: chunked
/// recognition, then the post-processing a dictation gets.
pub fn transcribe_recording(recognizer: &engine::Sherpa, audio: &[f32]) -> Result<String, String> {
    let raw = engine::recognize_recording(recognizer, audio)?;
    Ok(pipeline::spoken(&raw))
}
