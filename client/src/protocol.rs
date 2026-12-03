//! The messages of the dictation protocol (docs/v2/PROTOCOL.md): one
//! WebSocket connection per dictation, JSON text frames for control, binary
//! frames of 16 kHz mono s16le audio.
use crate::context::Context;
use serde::{Deserialize, Serialize};

pub const SAMPLE_RATE: u32 = 16_000;
/// Audio frames carry 20 to 60 ms: 640 to 1920 bytes.
pub const MIN_CHUNK_BYTES: usize = SAMPLE_RATE as usize * 2 / 50;
pub const MAX_CHUNK_BYTES: usize = SAMPLE_RATE as usize * 2 * 60 / 1000;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ClientMessage {
    Start { sample_rate: u32, format: String, channels: u32, context: Context },
    Stop,
    Cancel,
}

impl ClientMessage {
    pub fn start(context: Context) -> Self {
        ClientMessage::Start { sample_rate: SAMPLE_RATE, format: "s16le".into(), channels: 1, context }
    }
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("protocol messages serialize")
    }
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ServerMessage {
    Ready,
    Partial {
        #[serde(default)]
        stable: String,
        #[serde(default)]
        tentative: String,
    },
    Final {
        text: String,
        #[serde(default)]
        audio_seconds: f64,
        #[serde(default)]
        recognition_ms: u64,
        #[serde(default)]
        cleanup_ms: u64,
    },
    Error {
        #[serde(default)]
        message: String,
    },
    /// Anything newer than this client; ignored.
    #[serde(other)]
    Unknown,
}

impl ServerMessage {
    pub fn parse(text: &str) -> Option<Self> {
        serde_json::from_str(text).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::Kind;

    #[test]
    fn start_message_matches_the_protocol() {
        let ctx = Context { app: "kitty".into(), title: "~".into(), kind: Kind::Terminal };
        assert_eq!(
            ClientMessage::start(ctx).to_json(),
            r#"{"type":"start","sample_rate":16000,"format":"s16le","channels":1,"context":{"app":"kitty","title":"~","kind":"terminal"}}"#
        );
        assert_eq!(ClientMessage::Stop.to_json(), r#"{"type":"stop"}"#);
        assert_eq!(ClientMessage::Cancel.to_json(), r#"{"type":"cancel"}"#);
    }

    #[test]
    fn parses_server_messages_and_ignores_unknown_ones() {
        assert_eq!(ServerMessage::parse(r#"{"type":"ready"}"#), Some(ServerMessage::Ready));
        assert_eq!(
            ServerMessage::parse(r#"{"type":"final","text":"Hi.","audio_seconds":1.5,"recognition_ms":80,"cleanup_ms":0}"#),
            Some(ServerMessage::Final { text: "Hi.".into(), audio_seconds: 1.5, recognition_ms: 80, cleanup_ms: 0 })
        );
        assert_eq!(
            ServerMessage::parse(r#"{"type":"partial","stable":"a"}"#),
            Some(ServerMessage::Partial { stable: "a".into(), tentative: String::new() })
        );
        assert_eq!(ServerMessage::parse(r#"{"type":"stats","x":1}"#), Some(ServerMessage::Unknown));
        assert_eq!(ServerMessage::parse("not json"), None);
    }

    #[test]
    fn chunk_bounds_are_20_and_60_ms() {
        assert_eq!(MIN_CHUNK_BYTES, 640);
        assert_eq!(MAX_CHUNK_BYTES, 1920);
    }
}
