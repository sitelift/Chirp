//! What happens to the recognizer's words before they are sent as `final`.
use crate::cleanup;
use crate::protocol::Context;

pub struct Finished {
    pub text: String,
    /// Time spent in the language-model cleanup step; 0 while there is none.
    pub cleanup_ms: u64,
}

/// The steps after recognition, in the app's order. Today only spoken
/// commands ("comma", "new line", ...), the app's deterministic pass. A
/// language-model cleanup step belongs after it: it gets the deterministic
/// text and `context`, is timed into `cleanup_ms`, and falls back to the
/// deterministic text on any error.
pub fn finish(raw: &str, _context: &Context) -> Finished {
    Finished { text: cleanup::spoken_text(&[raw.to_string()]), cleanup_ms: 0 }
}

/// Compile the spoken-command patterns before the first dictation.
pub fn warm_up() {
    cleanup::warm_up();
}
