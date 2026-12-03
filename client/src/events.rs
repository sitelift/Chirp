//! The events chirp-client prints for the shell: one JSON object per line on
//! standard output, flushed after every line.
use serde::Serialize;
use std::io::Write;

#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Idle,
    Connecting,
    Recording,
    Processing,
    Done,
    Error,
}

#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timings {
    /// Release (the `stop` command, or the end of a `--file`) to the final text.
    pub release_to_text: u64,
    /// Release to the paste shortcut sent; `null` when nothing was pasted.
    pub release_to_pasted: Option<u64>,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
#[serde(tag = "event", rename_all = "lowercase")]
pub enum Event {
    State {
        state: State,
        #[serde(skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
    Level {
        rms: f32,
        peak: f32,
    },
    Partial {
        stable: String,
        tentative: String,
    },
    Final {
        text: String,
        pasted: bool,
        ms: Timings,
    },
}

impl Event {
    pub fn state(state: State) -> Self {
        Event::State { state, message: None }
    }
    pub fn error(message: impl Into<String>) -> Self {
        Event::State { state: State::Error, message: Some(message.into()) }
    }
}

/// Where events go: standard output in the product, a channel in tests.
pub trait Sink: Send + Sync + 'static {
    fn emit(&self, event: Event);
}

/// Writes each event as one line and flushes, so the reader sees it at once.
pub struct Stdout;

impl Sink for Stdout {
    fn emit(&self, event: Event) {
        let Ok(mut line) = serde_json::to_vec(&event) else { return };
        line.push(b'\n');
        let mut out = std::io::stdout().lock();
        // A closed stdout means the shell is gone; stdin EOF ends the process.
        let _ = out.write_all(&line).and_then(|_| out.flush());
    }
}

impl Sink for tokio::sync::mpsc::UnboundedSender<Event> {
    fn emit(&self, event: Event) {
        let _ = self.send(event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serializes_the_documented_shapes() {
        let j = |e: &Event| serde_json::to_string(e).unwrap();
        assert_eq!(j(&Event::state(State::Idle)), r#"{"event":"state","state":"idle"}"#);
        assert_eq!(
            j(&Event::error("The server doesn't answer.")),
            r#"{"event":"state","state":"error","message":"The server doesn't answer."}"#
        );
        assert_eq!(j(&Event::Level { rms: 0.25, peak: 0.5 }), r#"{"event":"level","rms":0.25,"peak":0.5}"#);
        assert_eq!(
            j(&Event::Final {
                text: "Hi.".into(),
                pasted: false,
                ms: Timings { release_to_text: 120, release_to_pasted: None }
            }),
            r#"{"event":"final","text":"Hi.","pasted":false,"ms":{"release_to_text":120,"release_to_pasted":null}}"#
        );
    }
}
