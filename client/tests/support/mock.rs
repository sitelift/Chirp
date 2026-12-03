//! A stand-in Chirp server for tests and local trials: it speaks the
//! dictation protocol (docs/v2/PROTOCOL.md) but recognises nothing; it
//! answers with a fixed text. Not a product, a test double.
#![allow(dead_code)]
use futures_util::{SinkExt, StreamExt};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message;

#[derive(Clone, Debug)]
pub struct Behavior {
    /// The final text.
    pub text: String,
    pub ready_delay: Duration,
    /// Never send `ready`.
    pub never_ready: bool,
    /// Send one `partial` after the first audio.
    pub partial: bool,
    /// Answer `stop` with this error instead of a final.
    pub error_on_stop: Option<String>,
    /// Drop the connection once this much audio has arrived.
    pub drop_after_bytes: Option<usize>,
    /// Never send `final`.
    pub never_final: bool,
    /// Time between `stop` and `final`, standing in for recognition.
    pub final_delay: Duration,
}

impl Default for Behavior {
    fn default() -> Self {
        Behavior {
            text: "Hello there.".into(),
            ready_delay: Duration::ZERO,
            never_ready: false,
            partial: false,
            error_on_stop: None,
            drop_after_bytes: None,
            never_final: false,
            final_delay: Duration::ZERO,
        }
    }
}

/// What the server saw, for the tests to check.
#[derive(Clone, Debug, Default)]
pub struct Seen {
    pub connections: usize,
    pub start: Option<serde_json::Value>,
    pub audio_bytes: usize,
    pub frames: Vec<usize>,
    pub stopped: bool,
    pub cancelled: bool,
}

pub struct Mock {
    pub url: String,
    pub seen: Arc<Mutex<Seen>>,
}

impl Mock {
    pub fn seen(&self) -> Seen {
        self.seen.lock().unwrap().clone()
    }
}

/// Listen on `addr` (port 0 for any) and serve every connection.
pub async fn spawn(addr: &str, behavior: Behavior) -> Mock {
    let listener = TcpListener::bind(addr).await.expect("bind mock server");
    let url = format!("ws://{}/dictate", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Seen::default()));
    let s = seen.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(serve(stream, behavior.clone(), s.clone()));
        }
    });
    Mock { url, seen }
}

async fn serve(stream: TcpStream, b: Behavior, seen: Arc<Mutex<Seen>>) {
    let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else { return };
    seen.lock().unwrap().connections += 1;
    // 1. start
    let start = loop {
        match ws.next().await {
            Some(Ok(Message::Text(t))) => break serde_json::from_str::<serde_json::Value>(&t).unwrap_or_default(),
            Some(Ok(_)) => continue,
            _ => return,
        }
    };
    seen.lock().unwrap().start = Some(start);
    // 2. ready
    if b.never_ready {
        while let Some(Ok(_)) = ws.next().await {}
        return;
    }
    tokio::time::sleep(b.ready_delay).await;
    if ws.send(Message::text(r#"{"type":"ready"}"#)).await.is_err() {
        return;
    }
    // 3-6. audio, partials, stop or cancel, final
    let mut bytes = 0usize;
    let mut sent_partial = false;
    while let Some(Ok(msg)) = ws.next().await {
        match msg {
            Message::Binary(data) => {
                bytes += data.len();
                {
                    let mut s = seen.lock().unwrap();
                    s.audio_bytes += data.len();
                    s.frames.push(data.len());
                }
                if b.drop_after_bytes.is_some_and(|n| bytes >= n) {
                    return; // Dropped without a close frame.
                }
                if b.partial && !sent_partial {
                    sent_partial = true;
                    let _ = ws.send(Message::text(r#"{"type":"partial","stable":"Hello","tentative":" the"}"#)).await;
                }
            }
            Message::Text(t) => {
                let v: serde_json::Value = serde_json::from_str(&t).unwrap_or_default();
                match v["type"].as_str() {
                    Some("stop") => {
                        seen.lock().unwrap().stopped = true;
                        if b.never_final {
                            continue;
                        }
                        let reply = match &b.error_on_stop {
                            Some(message) => serde_json::json!({"type":"error","message":message}),
                            None => {
                                tokio::time::sleep(b.final_delay).await;
                                serde_json::json!({"type":"final","text":b.text,
                                    "audio_seconds": bytes as f64 / 32000.0,
                                    "recognition_ms": b.final_delay.as_millis() as u64,"cleanup_ms":0})
                            }
                        };
                        let _ = ws.send(Message::text(reply.to_string())).await;
                        let _ = ws.close(None).await;
                        return;
                    }
                    Some("cancel") => {
                        seen.lock().unwrap().cancelled = true;
                        let _ = ws.close(None).await;
                        return;
                    }
                    _ => {}
                }
            }
            Message::Close(_) => return,
            _ => {}
        }
    }
}
