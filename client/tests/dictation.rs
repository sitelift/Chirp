//! End-to-end tests of the `run` loop against the mock server: no
//! microphone (a synthetic tone stands in for it), no network beyond
//! 127.0.0.1, and a fake desktop that records what would be pasted.
mod support;

use chirp_client::audio::Source;
use chirp_client::context::{Kind, Window};
use chirp_client::controller::{self, Command};
use chirp_client::desktop::Desktop;
use chirp_client::events::{Event, State};
use chirp_client::session::{self, Config};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use support::mock::{self, Behavior};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

#[derive(Default)]
struct FakeDesktop {
    pasted: Mutex<Vec<(String, Kind)>>,
    prepared: AtomicUsize,
}

impl Desktop for FakeDesktop {
    async fn focused_window(&self) -> Option<Window> {
        Some(Window { address: Some("0xabc".into()), class: "kitty".into(), title: "~/notes".into() })
    }
    fn prepare_paste(&self) {
        self.prepared.fetch_add(1, Ordering::Relaxed);
    }
    async fn paste(&self, text: &str, _window: Option<&Window>, kind: Kind) -> bool {
        self.pasted.lock().unwrap().push((text.to_string(), kind));
        true
    }
    async fn settle(&self) {}
}

/// `seconds` of a quiet 440 Hz tone as 16 kHz s16le.
fn tone(seconds: f32) -> Arc<Vec<u8>> {
    let n = (16_000.0 * seconds) as usize;
    Arc::new(
        (0..n)
            .flat_map(|i| {
                let v = (i as f32 * 440.0 * std::f32::consts::TAU / 16_000.0).sin() * 0.1;
                ((v * i16::MAX as f32) as i16).to_le_bytes()
            })
            .collect(),
    )
}

struct Harness {
    commands: mpsc::Sender<Command>,
    events: mpsc::UnboundedReceiver<Event>,
    desktop: Arc<FakeDesktop>,
    task: JoinHandle<()>,
}

fn harness(config: Config) -> Harness {
    let (commands, rx) = mpsc::channel(8);
    let (tx, events) = mpsc::unbounded_channel();
    let desktop = Arc::new(FakeDesktop::default());
    let task = tokio::spawn(controller::run(Arc::new(config), desktop.clone(), Arc::new(tx), rx));
    Harness { commands, events, desktop, task }
}

fn config(url: &str, seconds: f32) -> Config {
    Config::new(url.to_string(), Source::File(tone(seconds)))
}

impl Harness {
    async fn send(&self, c: Command) {
        self.commands.send(c).await.unwrap();
    }
    async fn next(&mut self) -> Event {
        tokio::time::timeout(Duration::from_secs(15), self.events.recv())
            .await
            .expect("an event in time")
            .expect("events open")
    }
    /// Events up to and including the next `state` event; returns them all.
    async fn until_state(&mut self) -> (Vec<Event>, State, Option<String>) {
        let mut seen = Vec::new();
        loop {
            let e = self.next().await;
            seen.push(e.clone());
            if let Event::State { state, message } = e {
                return (seen, state, message);
            }
        }
    }
    async fn expect_state(&mut self, want: State) -> Vec<Event> {
        let (events, state, message) = self.until_state().await;
        assert_eq!(state, want, "message: {message:?}; events: {events:?}");
        events
    }
    async fn expect_error(&mut self, want: &str) {
        let (events, state, message) = self.until_state().await;
        assert_eq!((state, message.as_deref()), (State::Error, Some(want)), "{events:?}");
    }
    fn assert_quiet(&mut self) {
        assert!(self.events.try_recv().is_err(), "unexpected event");
    }
}

#[tokio::test]
async fn full_session() {
    let server = mock::spawn("127.0.0.1:0", Behavior { partial: true, ..Default::default() }).await;
    let mut h = harness(config(&server.url, 5.0));
    h.expect_state(State::Idle).await;
    h.send(Command::Start).await;
    h.expect_state(State::Connecting).await;
    h.expect_state(State::Recording).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    h.send(Command::Stop).await;
    let stopped = Instant::now();
    let during = h.expect_state(State::Processing).await;
    let levels: Vec<_> = during.iter().filter_map(|e| match e { Event::Level { rms, peak } => Some((*rms, *peak)), _ => None }).collect();
    assert!(levels.len() >= 10, "about 30 a second: {}", levels.len());
    assert!(levels.iter().all(|&(r, p)| r > 0.3 && r <= 1.0 && p >= r && p <= 1.0), "{levels:?}");
    assert!(during.contains(&Event::Partial { stable: "Hello".into(), tentative: " the".into() }), "{during:?}");

    let after = h.expect_state(State::Done).await;
    let Some(Event::Final { text, pasted, ms }) = after.iter().find(|e| matches!(e, Event::Final { .. })).cloned() else {
        panic!("no final: {after:?}")
    };
    assert_eq!((text.as_str(), pasted), ("Hello there.", true));
    assert!(ms.release_to_text <= stopped.elapsed().as_millis() as u64, "{ms:?}");
    assert!(ms.release_to_text < 1000, "{ms:?}");
    assert!(ms.release_to_pasted.unwrap() >= ms.release_to_text, "{ms:?}");
    assert!(!after.iter().any(|e| matches!(e, Event::Level { .. })), "no levels after release");
    h.expect_state(State::Idle).await;

    assert_eq!(*h.desktop.pasted.lock().unwrap(), vec![("Hello there.".to_string(), Kind::Terminal)]);
    assert_eq!(h.desktop.prepared.load(Ordering::Relaxed), 1);
    let seen = server.seen();
    let start = seen.start.unwrap();
    assert_eq!(start["type"], "start");
    assert_eq!(start["sample_rate"], 16000);
    assert_eq!(start["format"], "s16le");
    assert_eq!(start["channels"], 1);
    assert_eq!(start["context"], serde_json::json!({"app":"kitty","title":"~/notes","kind":"terminal"}));
    assert!(seen.stopped);
    assert!(seen.audio_bytes > 16_000 && seen.audio_bytes % 2 == 0, "{}", seen.audio_bytes);
    assert!(seen.frames.iter().all(|&f| f % 2 == 0 && f <= 1920), "{:?}", seen.frames);
}

#[tokio::test]
async fn audio_recorded_while_connecting_is_kept() {
    let server = mock::spawn("127.0.0.1:0", Behavior { ready_delay: Duration::from_millis(600), ..Default::default() }).await;
    // The file (0.8 s) is mostly over before the server is ready, and its end is the release.
    let mut h = harness(config(&server.url, 0.8));
    h.expect_state(State::Idle).await;
    h.send(Command::Start).await;
    h.expect_state(State::Connecting).await;
    h.expect_state(State::Recording).await;
    h.expect_state(State::Processing).await;
    h.expect_state(State::Done).await;
    h.expect_state(State::Idle).await;
    assert_eq!(server.seen().audio_bytes, 16_000 * 2 * 8 / 10, "every sample arrives");
}

#[tokio::test]
async fn release_while_connecting_still_delivers() {
    let server = mock::spawn("127.0.0.1:0", Behavior { ready_delay: Duration::from_millis(400), ..Default::default() }).await;
    let mut h = harness(config(&server.url, 5.0));
    h.expect_state(State::Idle).await;
    h.send(Command::Start).await;
    h.expect_state(State::Connecting).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    h.send(Command::Stop).await;
    h.expect_state(State::Processing).await;
    let events = h.expect_state(State::Done).await;
    assert!(events.iter().any(|e| matches!(e, Event::Final { pasted: true, .. })), "{events:?}");
    h.expect_state(State::Idle).await;
    let seen = server.seen();
    assert!(seen.stopped);
    assert!((5_000..10_000).contains(&seen.audio_bytes), "about 0.2 s of audio: {}", seen.audio_bytes);
}

#[tokio::test]
async fn cancel_while_recording() {
    let server = mock::spawn("127.0.0.1:0", Behavior::default()).await;
    let mut h = harness(config(&server.url, 5.0));
    h.expect_state(State::Idle).await;
    h.send(Command::Start).await;
    h.expect_state(State::Connecting).await;
    h.expect_state(State::Recording).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    h.send(Command::Cancel).await;
    let events = h.expect_state(State::Idle).await;
    assert!(events.iter().all(|e| matches!(e, Event::Level { .. } | Event::Partial { .. } | Event::State { .. })));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(server.seen().cancelled);
    assert!(!server.seen().stopped);
    assert!(h.desktop.pasted.lock().unwrap().is_empty());
    h.assert_quiet();
}

#[tokio::test]
async fn cancel_while_connecting_and_processing() {
    let server = mock::spawn("127.0.0.1:0", Behavior { never_ready: true, ..Default::default() }).await;
    let mut h = harness(config(&server.url, 5.0));
    h.expect_state(State::Idle).await;
    h.send(Command::Start).await;
    h.expect_state(State::Connecting).await;
    let t = Instant::now();
    h.send(Command::Cancel).await;
    h.expect_state(State::Idle).await;
    assert!(t.elapsed() < Duration::from_millis(400));

    let server = mock::spawn("127.0.0.1:0", Behavior { final_delay: Duration::from_secs(3), ..Default::default() }).await;
    let mut h = harness(config(&server.url, 5.0));
    h.expect_state(State::Idle).await;
    h.send(Command::Start).await;
    h.expect_state(State::Connecting).await;
    h.expect_state(State::Recording).await;
    h.send(Command::Stop).await;
    h.expect_state(State::Processing).await;
    h.send(Command::Cancel).await;
    h.expect_state(State::Idle).await;
    assert!(h.desktop.pasted.lock().unwrap().is_empty());
}

#[tokio::test]
async fn server_error_is_reported_and_the_client_carries_on() {
    let server =
        mock::spawn("127.0.0.1:0", Behavior { error_on_stop: Some("The speech model isn't loaded.".into()), ..Default::default() }).await;
    let mut h = harness(config(&server.url, 5.0));
    h.expect_state(State::Idle).await;
    for _ in 0..2 {
        h.send(Command::Start).await;
        h.expect_state(State::Connecting).await;
        h.expect_state(State::Recording).await;
        h.send(Command::Stop).await;
        h.expect_state(State::Processing).await;
        h.expect_error("The speech model isn't loaded.").await;
        h.expect_state(State::Idle).await;
    }
    assert!(!h.task.is_finished());
    assert!(h.desktop.pasted.lock().unwrap().is_empty());
}

#[tokio::test]
async fn server_unreachable() {
    // A port that was just free: nothing listens there.
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let mut h = harness(config(&format!("ws://127.0.0.1:{port}/dictate"), 5.0));
    h.expect_state(State::Idle).await;
    let t = Instant::now();
    h.send(Command::Start).await;
    h.expect_state(State::Connecting).await;
    h.expect_error(session::UNREACHABLE).await;
    h.expect_state(State::Idle).await;
    assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
    assert!(!h.task.is_finished());
}

#[tokio::test]
async fn slow_ready_times_out_after_five_seconds() {
    let server = mock::spawn("127.0.0.1:0", Behavior { ready_delay: Duration::from_secs(9), ..Default::default() }).await;
    let mut h = harness(config(&server.url, 9.0));
    h.expect_state(State::Idle).await;
    let t = Instant::now();
    h.send(Command::Start).await;
    h.expect_state(State::Connecting).await;
    h.expect_error(session::NO_ANSWER).await;
    let waited = t.elapsed();
    assert!(waited >= Duration::from_millis(4950) && waited < Duration::from_millis(5500), "{waited:?}");
    h.expect_state(State::Idle).await;
}

#[tokio::test]
async fn no_final_times_out() {
    let server = mock::spawn("127.0.0.1:0", Behavior { never_final: true, ..Default::default() }).await;
    let mut cfg = config(&server.url, 5.0);
    cfg.final_timeout = Duration::from_millis(500);
    let mut h = harness(cfg);
    h.expect_state(State::Idle).await;
    h.send(Command::Start).await;
    h.expect_state(State::Connecting).await;
    h.expect_state(State::Recording).await;
    h.send(Command::Stop).await;
    let t = Instant::now();
    h.expect_state(State::Processing).await;
    h.expect_error(session::TOO_SLOW).await;
    assert!(t.elapsed() >= Duration::from_millis(450) && t.elapsed() < Duration::from_millis(900), "{:?}", t.elapsed());
    h.expect_state(State::Idle).await;
    assert_eq!(session::FINAL_TIMEOUT, Duration::from_secs(10));
    assert_eq!(session::READY_TIMEOUT, Duration::from_secs(5));
}

#[tokio::test]
async fn connection_dropped_mid_audio() {
    let server = mock::spawn("127.0.0.1:0", Behavior { drop_after_bytes: Some(6400), ..Default::default() }).await;
    let mut h = harness(config(&server.url, 5.0));
    h.expect_state(State::Idle).await;
    h.send(Command::Start).await;
    h.expect_state(State::Connecting).await;
    h.expect_state(State::Recording).await;
    h.expect_error(session::LOST).await;
    h.expect_state(State::Idle).await;
    assert!(!h.task.is_finished());
}

#[tokio::test]
async fn empty_final_pastes_nothing() {
    let server = mock::spawn("127.0.0.1:0", Behavior { text: "  ".into(), ..Default::default() }).await;
    let mut h = harness(config(&server.url, 5.0));
    h.expect_state(State::Idle).await;
    h.send(Command::Start).await;
    h.expect_state(State::Connecting).await;
    h.expect_state(State::Recording).await;
    h.send(Command::Stop).await;
    h.expect_state(State::Processing).await;
    let events = h.expect_state(State::Done).await;
    let fin = events.iter().find_map(|e| match e { Event::Final { pasted, ms, .. } => Some((*pasted, ms.release_to_pasted)), _ => None });
    assert_eq!(fin, Some((false, None)), "{events:?}");
    h.expect_state(State::Idle).await;
    assert!(h.desktop.pasted.lock().unwrap().is_empty());
}

#[tokio::test]
async fn start_while_busy_is_ignored() {
    let server = mock::spawn("127.0.0.1:0", Behavior::default()).await;
    let mut h = harness(config(&server.url, 5.0));
    h.expect_state(State::Idle).await;
    h.send(Command::Start).await;
    h.send(Command::Start).await;
    h.expect_state(State::Connecting).await;
    h.expect_state(State::Recording).await;
    h.send(Command::Start).await;
    h.send(Command::Stop).await;
    h.expect_state(State::Processing).await;
    h.send(Command::Start).await; // Still busy while processing.
    h.expect_state(State::Done).await;
    h.expect_state(State::Idle).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let rest: Vec<_> = std::iter::from_fn(|| h.events.try_recv().ok()).collect();
    assert!(rest.is_empty(), "nothing more: {rest:?}");
    assert_eq!(server.seen().connections, 1);
    assert_eq!(h.desktop.pasted.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn stop_and_cancel_while_idle_do_nothing_and_quit_ends() {
    let server = mock::spawn("127.0.0.1:0", Behavior::default()).await;
    let mut h = harness(config(&server.url, 5.0));
    h.expect_state(State::Idle).await;
    h.send(Command::Stop).await;
    h.send(Command::Cancel).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    h.assert_quiet();
    h.send(Command::Start).await;
    h.expect_state(State::Connecting).await;
    h.send(Command::Quit).await;
    tokio::time::timeout(Duration::from_secs(1), &mut h.task).await.expect("quit ends the loop").unwrap();
    assert!(server.seen().connections <= 1);
}
