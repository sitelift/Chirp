//! What happens to the recognizer's words before they are sent as `final`.
use crate::cleanup;
use crate::normalizer::{Cleaner, Outcome};
use crate::protocol::Context;
use std::sync::Arc;

/// The deterministic steps after recognition, in the app's order: spoken
/// commands ("comma", "new line", ...), the app's own pass.
pub fn spoken(raw: &str) -> String {
    cleanup::spoken_text(&[raw.to_string()])
}

/// All steps after recognition: spoken commands, then the language-model
/// cleanup when one is configured (`normalizer.rs`). The cleanup gets the
/// deterministic text and `context`, is timed into `cleanup_ms`, and falls
/// back to the deterministic text when it is skipped, late or unusable.
pub async fn finish(raw: &str, context: &Context, cleaner: Option<&Arc<Cleaner>>) -> Outcome {
    let text = spoken(raw);
    match cleaner {
        Some(cleaner) => cleaner.finish(&text, context).await,
        None => Outcome { text, cleanup_ms: 0 },
    }
}

/// Compile the spoken-command patterns before the first dictation.
pub fn warm_up() {
    cleanup::warm_up();
}
