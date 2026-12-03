//! Rebuilding the recognizer to give card memory back, with fake
//! recognizers and a fake memory probe: when it happens, and that a
//! dictation that starts during the rebuild still works.
use chirp_server::engine::Recognizer;
use chirp_server::memory::Renew;
use chirp_server::protocol::ServerMessage;
use chirp_server::server::{router, AppState};
use chirp_server::session::{Config, Shared};
use futures_util::{SinkExt, StreamExt};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_tungstenite::tungstenite::Message;

/// Says which build it is.
struct Named(&'static str);
impl Recognizer for Named {
    fn decode(&self, audio: &[f32]) -> Result<String, String> {
        Ok(if audio.is_empty() { String::new() } else { self.0.to_string() })
    }
}

struct Setup {
    addr: SocketAddr,
    builds: Arc<AtomicUsize>,
    memory: Arc<AtomicU64>,
}

async fn server(above_mb: u64, build_time: Duration) -> Setup {
    let builds = Arc::new(AtomicUsize::new(0));
    let memory = Arc::new(AtomicU64::new(0));
    let renew = Renew {
        above_bytes: above_mb << 20,
        build: {
            let builds = builds.clone();
            let memory = memory.clone();
            Box::new(move || {
                std::thread::sleep(build_time);
                builds.fetch_add(1, Ordering::SeqCst);
                memory.store(3500 << 20, Ordering::SeqCst);
                Ok(Arc::new(Named("rebuilt")) as Arc<dyn Recognizer>)
            })
        },
        probe: {
            let memory = memory.clone();
            Box::new(move || Some(memory.load(Ordering::SeqCst)))
        },
    };
    let config = Config { partial_interval: Duration::from_millis(20), ..Config::default() };
    let state = Arc::new(AppState {
        shared: Arc::new(Shared::new(Arc::new(Named("first")), config).with_renew(Some(renew))),
        token: None,
        activity: Default::default(),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router(state)).await.unwrap() });
    Setup { addr, builds, memory }
}

/// One dictation of `audio_ms`; the final text and the time from connecting to `ready`.
async fn dictate(addr: SocketAddr, audio_ms: usize) -> (String, Duration) {
    let started = Instant::now();
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/dictate")).await.unwrap();
    ws.send(Message::Text(r#"{"type":"start","sample_rate":16000,"format":"s16le","channels":1}"#.into())).await.unwrap();
    let ready_after = loop {
        match ws.next().await {
            Some(Ok(Message::Text(t))) if t.contains("ready") => break started.elapsed(),
            Some(Ok(Message::Text(t))) => panic!("expected ready, got {t}"),
            _ => continue,
        }
    };
    for _ in 0..audio_ms / 20 {
        ws.send(Message::Binary(vec![0u8; 640].into())).await.unwrap();
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    ws.send(Message::Text(r#"{"type":"stop"}"#.into())).await.unwrap();
    while let Some(Ok(m)) = ws.next().await {
        if let Message::Text(t) = m {
            match serde_json::from_str::<ServerMessage>(&t).unwrap() {
                ServerMessage::Final { text, .. } => return (text, ready_after),
                ServerMessage::Error { message } => panic!("error: {message}"),
                _ => {}
            }
        }
    }
    panic!("no final");
}

#[tokio::test]
async fn no_rebuild_below_the_threshold() {
    let s = server(4608, Duration::ZERO).await;
    s.memory.store(4000 << 20, Ordering::SeqCst);
    assert_eq!(dictate(s.addr, 200).await.0, "first");
    assert_eq!(dictate(s.addr, 200).await.0, "first");
    assert_eq!(s.builds.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn above_the_threshold_the_recognizer_is_rebuilt_once() {
    let s = server(4608, Duration::ZERO).await;
    s.memory.store(7000 << 20, Ordering::SeqCst);
    assert_eq!(dictate(s.addr, 200).await.0, "first");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(s.builds.load(Ordering::SeqCst), 1);
    // The rebuilt recognizer is under the threshold: no second rebuild.
    assert_eq!(dictate(s.addr, 200).await.0, "rebuilt");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(s.builds.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_dictation_during_the_rebuild_is_ready_at_once_and_waits_only_at_stop() {
    let s = server(4608, Duration::from_millis(600)).await;
    s.memory.store(7000 << 20, Ordering::SeqCst);
    assert_eq!(dictate(s.addr, 100).await.0, "first");
    // Starts while the rebuild (600 ms) runs: `ready` comes at once and the
    // audio is taken; the final decode waits for the new recognizer.
    let started = Instant::now();
    let (text, ready_after) = dictate(s.addr, 100).await;
    assert_eq!(text, "rebuilt");
    assert!(ready_after < Duration::from_millis(100), "ready after {ready_after:?}");
    assert!(started.elapsed() >= Duration::from_millis(400), "final waited for the rebuild");
    assert_eq!(s.builds.load(Ordering::SeqCst), 1);
}
