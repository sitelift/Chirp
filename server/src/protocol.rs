//! The dictation protocol's messages (docs/v2/PROTOCOL.md).
use serde::{Deserialize, Serialize};

pub const SAMPLE_RATE: u32 = 16_000;

/// A text message from the client.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ClientMessage {
    Start {
        sample_rate: u32,
        format: String,
        channels: u32,
        #[serde(default)]
        context: Context,
    },
    Stop,
    Cancel,
}

/// Where the text will go. Not used by recognition; kept for the cleanup
/// step that will follow recognition (see `pipeline.rs`).
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Context {
    pub app: String,
    pub title: String,
    pub kind: Kind,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Terminal,
    Chat,
    Email,
    Code,
    /// Also any kind this server does not know yet.
    #[default]
    #[serde(other)]
    Other,
}

/// A text message from the server.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ServerMessage {
    Ready,
    Partial { stable: String, tentative: String },
    Final { text: String, audio_seconds: f64, recognition_ms: u64, cleanup_ms: u64 },
    Error { message: String },
}

impl ServerMessage {
    pub fn error(message: impl Into<String>) -> Self {
        ServerMessage::Error { message: message.into() }
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("server messages serialize")
    }
}

/// Check a start message's audio format; the error is the sentence sent to the client.
pub fn check_format(sample_rate: u32, format: &str, channels: u32) -> Result<(), String> {
    if sample_rate != SAMPLE_RATE {
        return Err(format!("The sample rate must be 16000 Hz, not {sample_rate}."));
    }
    if format != "s16le" {
        return Err(format!("The audio format must be s16le, not {format}."));
    }
    if channels != 1 {
        return Err(format!("The audio must have one channel, not {channels}."));
    }
    Ok(())
}

/// Signed 16-bit little-endian PCM to samples in [-1, 1).
pub fn pcm_to_f32(bytes: &[u8], out: &mut Vec<f32>) {
    out.extend(bytes.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_start_message() {
        let m: ClientMessage = serde_json::from_str(
            r#"{"type":"start","sample_rate":16000,"format":"s16le","channels":1,
                "context":{"app":"kitty","title":"~","kind":"terminal"}}"#,
        )
        .unwrap();
        let ClientMessage::Start { sample_rate, format, channels, context } = m else { panic!() };
        assert_eq!((sample_rate, format.as_str(), channels), (16000, "s16le", 1));
        assert_eq!(context.kind, Kind::Terminal);
        assert_eq!(context.app, "kitty");
    }

    #[test]
    fn unknown_kind_is_other_and_context_is_optional() {
        let m: ClientMessage =
            serde_json::from_str(r#"{"type":"start","sample_rate":16000,"format":"s16le","channels":1,"context":{"kind":"spreadsheet"}}"#)
                .unwrap();
        assert!(matches!(m, ClientMessage::Start { context: Context { kind: Kind::Other, .. }, .. }));
        let m: ClientMessage =
            serde_json::from_str(r#"{"type":"start","sample_rate":16000,"format":"s16le","channels":1}"#).unwrap();
        assert!(matches!(m, ClientMessage::Start { .. }));
    }

    #[test]
    fn server_messages_use_the_protocol_names() {
        assert_eq!(ServerMessage::Ready.to_json(), r#"{"type":"ready"}"#);
        assert_eq!(
            ServerMessage::Partial { stable: "a".into(), tentative: "b".into() }.to_json(),
            r#"{"type":"partial","stable":"a","tentative":"b"}"#
        );
        assert_eq!(
            ServerMessage::Final { text: "Hi.".into(), audio_seconds: 1.5, recognition_ms: 12, cleanup_ms: 0 }.to_json(),
            r#"{"type":"final","text":"Hi.","audio_seconds":1.5,"recognition_ms":12,"cleanup_ms":0}"#
        );
        assert_eq!(ServerMessage::error("No.").to_json(), r#"{"type":"error","message":"No."}"#);
    }

    #[test]
    fn pcm_is_little_endian_signed() {
        let mut out = Vec::new();
        pcm_to_f32(&[0x00, 0x80, 0xff, 0x7f, 0x00, 0x00], &mut out);
        assert_eq!(out, vec![-1.0, 32767.0 / 32768.0, 0.0]);
    }
}
