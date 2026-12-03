//! The dictation protocol end to end over a real WebSocket, with a fake
//! recognizer (no model or graphics card needed), plus one test with the
//! real CPU model when it is installed.
use chirp_server::engine::{self, Recognizer};
use chirp_server::protocol::ServerMessage;
use chirp_server::server::{router, AppState};
use chirp_server::session::{Config, Shared};
use futures_util::{SinkExt, StreamExt};
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// One word per half second of audio ("w0 w1 ..."), or scripted texts in
/// order while any are left. Optionally slow, to overlap decodes with audio.
#[derive(Default)]
struct Fake {
    script: Mutex<VecDeque<String>>,
    delay: Duration,
    calls: Mutex<Vec<usize>>,
}

impl Recognizer for Fake {
    fn decode(&self, audio: &[f32]) -> Result<String, String> {
        self.calls.lock().unwrap().push(audio.len());
        std::thread::sleep(self.delay);
        if let Some(text) = self.script.lock().unwrap().pop_front() {
            return Ok(text);
        }
        Ok((0..audio.len() / 8000).map(|i| format!("w{i}")).collect::<Vec<_>>().join(" "))
    }
}

fn fast_config() -> Config {
    Config { partial_interval: Duration::from_millis(20), busy_wait: Duration::from_millis(200), ..Config::default() }
}

async fn start_server(recognizer: Arc<dyn Recognizer>, config: Config, token: Option<&str>) -> SocketAddr {
    let state = Arc::new(AppState {
        shared: Arc::new(Shared::new(recognizer, config)),
        token: token.map(str::to_string),
        activity: Default::default(),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router(state)).await.unwrap() });
    addr
}

async fn connect(addr: SocketAddr, token: Option<&str>) -> Result<Ws, WsError> {
    let mut request = format!("ws://{addr}/dictate").into_client_request().unwrap();
    if let Some(token) = token {
        request.headers_mut().insert("Authorization", format!("Bearer {token}").parse().unwrap());
    }
    tokio_tungstenite::connect_async(request).await.map(|(ws, _)| ws)
}

const START: &str = r#"{"type":"start","sample_rate":16000,"format":"s16le","channels":1,"context":{"app":"test","title":"t","kind":"chat"}}"#;

async fn send_text(ws: &mut Ws, text: &str) {
    ws.send(Message::Text(text.into())).await.unwrap();
}

/// The next server message; None when the server closed.
async fn next(ws: &mut Ws) -> Option<ServerMessage> {
    loop {
        match tokio::time::timeout(Duration::from_secs(10), ws.next()).await.expect("server answered") {
            Some(Ok(Message::Text(t))) => return Some(serde_json::from_str(&t).expect("valid server message")),
            Some(Ok(Message::Close(_))) | None | Some(Err(_)) => return None,
            Some(Ok(_)) => continue,
        }
    }
}

async fn ready(addr: SocketAddr) -> Ws {
    let mut ws = connect(addr, None).await.unwrap();
    send_text(&mut ws, START).await;
    assert_eq!(next(&mut ws).await, Some(ServerMessage::Ready));
    ws
}

/// `seconds` of a quiet tone in 20 ms messages, `pace` apart.
async fn send_audio(ws: &mut Ws, seconds: f64, pace: Duration) {
    let frames = (seconds * 50.0).round() as usize;
    for f in 0..frames {
        let pcm: Vec<u8> = (0..320)
            .flat_map(|i| ((((f * 320 + i) as f32 * 0.05).sin() * 3000.0) as i16).to_le_bytes())
            .collect();
        ws.send(Message::Binary(pcm.into())).await.unwrap();
        if !pace.is_zero() {
            tokio::time::sleep(pace).await;
        }
    }
}

/// Everything after `stop` up to the close.
async fn rest(ws: &mut Ws) -> Vec<ServerMessage> {
    let mut out = Vec::new();
    while let Some(m) = next(ws).await {
        out.push(m);
    }
    out
}

fn expect_error(messages: &[ServerMessage], needle: &str) {
    match messages {
        [ServerMessage::Error { message }] => assert!(message.contains(needle), "{message}"),
        other => panic!("expected one error containing {needle:?}, got {other:?}"),
    }
}

#[tokio::test]
async fn ready_partials_final_then_close() {
    let addr = start_server(Arc::new(Fake::default()), fast_config(), None).await;
    let mut ws = ready(addr).await;
    send_audio(&mut ws, 3.0, Duration::from_millis(2)).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    send_text(&mut ws, r#"{"type":"stop"}"#).await;
    let messages = rest(&mut ws).await;
    let (last, partials) = messages.split_last().expect("a final message");
    assert!(!partials.is_empty(), "partials arrive while audio is sent");
    assert!(partials.iter().all(|m| matches!(m, ServerMessage::Partial { .. })), "{partials:?}");
    let ServerMessage::Final { text, audio_seconds, cleanup_ms, .. } = last else { panic!("{last:?}") };
    assert_eq!(text, "w0 w1 w2 w3 w4 w5");
    assert_eq!(*audio_seconds, 3.0);
    assert_eq!(*cleanup_ms, 0);
}

#[tokio::test]
async fn without_live_decoding_only_final_is_sent_and_decoded_once() {
    let fake = Arc::new(Fake::default());
    let addr = start_server(fake.clone(), Config { live: false, ..fast_config() }, None).await;
    let mut ws = ready(addr).await;
    send_audio(&mut ws, 2.0, Duration::from_millis(5)).await;
    send_text(&mut ws, r#"{"type":"stop"}"#).await;
    let messages = rest(&mut ws).await;
    assert_eq!(messages.len(), 1, "{messages:?}");
    let Some(ServerMessage::Final { text, .. }) = messages.last() else { panic!("{messages:?}") };
    assert_eq!(text, "w0 w1 w2 w3");
    assert_eq!(*fake.calls.lock().unwrap(), vec![32_000], "one decode, of everything, at stop");
}

#[tokio::test]
async fn a_dictation_is_accepted_while_the_recognizer_loads() {
    let shared = Arc::new(Shared::loading(fast_config()));
    let state = Arc::new(AppState { shared: shared.clone(), token: None, activity: Default::default() });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router(state.clone())).await.unwrap() });
    let mut ws = ready(addr).await;
    send_audio(&mut ws, 1.0, Duration::from_millis(5)).await;
    send_text(&mut ws, r#"{"type":"stop"}"#).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    shared.recognizer.set(Arc::new(Fake::default()));
    let messages = rest(&mut ws).await;
    let Some(ServerMessage::Final { text, .. }) = messages.last() else { panic!("{messages:?}") };
    assert_eq!(text, "w0 w1");
}

#[tokio::test]
async fn activity_is_busy_during_a_dictation_and_idle_after() {
    let activity = Arc::new(chirp_server::server::Activity::default());
    let state = Arc::new(AppState {
        shared: Arc::new(Shared::new(Arc::new(Fake::default()), fast_config())),
        token: None,
        activity: activity.clone(),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router(state)).await.unwrap() });
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert!(activity.idle_for() >= Duration::from_millis(50), "idle counts from the start");
    let mut ws = ready(addr).await;
    assert!(activity.busy());
    assert_eq!(activity.idle_for(), Duration::ZERO);
    send_text(&mut ws, r#"{"type":"stop"}"#).await;
    rest(&mut ws).await;
    for _ in 0..100 {
        if !activity.busy() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!activity.busy());
    assert!(activity.idle_for() < Duration::from_secs(1), "idle counts again from the end of the dictation");
}

#[tokio::test]
async fn stop_without_audio_gives_an_empty_final() {
    let addr = start_server(Arc::new(Fake::default()), fast_config(), None).await;
    let mut ws = ready(addr).await;
    send_text(&mut ws, r#"{"type":"stop"}"#).await;
    let messages = rest(&mut ws).await;
    assert!(matches!(&messages[..], [ServerMessage::Final { text, audio_seconds, .. }] if text.is_empty() && *audio_seconds == 0.0));
}

#[tokio::test]
async fn final_gets_the_spoken_commands() {
    let fake = Fake { script: Mutex::new(VecDeque::from(vec!["hello comma world new line bye".to_string(); 100])), ..Fake::default() };
    let addr = start_server(Arc::new(fake), fast_config(), None).await;
    let mut ws = ready(addr).await;
    send_audio(&mut ws, 1.0, Duration::ZERO).await;
    send_text(&mut ws, r#"{"type":"stop"}"#).await;
    let messages = rest(&mut ws).await;
    let Some(ServerMessage::Final { text, .. }) = messages.last() else { panic!("{messages:?}") };
    assert_eq!(text, "hello, world\nBye");
}

#[tokio::test]
async fn stable_words_are_never_taken_back() {
    // Decodes that revise themselves, including inside words already stable.
    let script = [
        "I", "I think", "I think the", "I think that we", "I think that we should", "I thing that we should go",
        "I think that we should go now", "I think that we should go now", "Hi", "I think that we should go now.",
    ];
    let fake = Fake {
        script: Mutex::new(script.iter().map(|s| s.to_string()).collect()),
        delay: Duration::from_millis(5),
        ..Fake::default()
    };
    let addr = start_server(Arc::new(fake), fast_config(), None).await;
    let mut ws = ready(addr).await;
    send_audio(&mut ws, 4.0, Duration::from_millis(5)).await;
    send_text(&mut ws, r#"{"type":"stop"}"#).await;
    let messages = rest(&mut ws).await;
    let mut stable: Vec<String> = Vec::new();
    let mut partials = 0;
    for m in &messages {
        if let ServerMessage::Partial { stable: s, .. } = m {
            partials += 1;
            let now: Vec<String> = s.split_whitespace().map(String::from).collect();
            assert!(now.len() >= stable.len() && now[..stable.len()] == stable[..], "{stable:?} became {now:?}");
            stable = now;
        }
    }
    assert!(partials >= 5, "{messages:?}");
    assert!(stable.len() >= 4, "{stable:?}");
}

#[tokio::test]
async fn cancel_closes_without_a_message() {
    let addr = start_server(Arc::new(Fake::default()), fast_config(), None).await;
    let mut ws = ready(addr).await;
    send_audio(&mut ws, 0.5, Duration::ZERO).await;
    send_text(&mut ws, r#"{"type":"cancel"}"#).await;
    let after: Vec<_> = rest(&mut ws).await.into_iter().filter(|m| !matches!(m, ServerMessage::Partial { .. })).collect();
    assert!(after.is_empty(), "{after:?}");
}

#[tokio::test]
async fn wrong_audio_format_is_refused() {
    let addr = start_server(Arc::new(Fake::default()), fast_config(), None).await;
    for (start, needle) in [
        (r#"{"type":"start","sample_rate":48000,"format":"s16le","channels":1}"#, "16000 Hz"),
        (r#"{"type":"start","sample_rate":16000,"format":"f32le","channels":1}"#, "s16le"),
        (r#"{"type":"start","sample_rate":16000,"format":"s16le","channels":2}"#, "one channel"),
        (r#"{"type":"stop"}"#, "start message"),
        ("hello", "start message"),
    ] {
        let mut ws = connect(addr, None).await.unwrap();
        send_text(&mut ws, start).await;
        expect_error(&rest(&mut ws).await, needle);
    }
}

#[tokio::test]
async fn audio_before_start_is_refused() {
    let addr = start_server(Arc::new(Fake::default()), fast_config(), None).await;
    let mut ws = connect(addr, None).await.unwrap();
    ws.send(Message::Binary(vec![0u8; 640].into())).await.unwrap();
    expect_error(&rest(&mut ws).await, "start message");
}

#[tokio::test]
async fn bad_messages_during_a_dictation_are_refused() {
    let addr = start_server(Arc::new(Fake::default()), fast_config(), None).await;
    let cases: [(Message, &str); 4] = [
        (Message::Text("hello".into()), "Expected audio"),
        (Message::Text(START.into()), "already started"),
        (Message::Binary(vec![0u8; 641].into()), "16-bit"),
        (Message::Binary(vec![0u8; 40_000].into()), "one second"),
    ];
    for (message, needle) in cases {
        let mut ws = ready(addr).await;
        ws.send(message).await.unwrap();
        let errors: Vec<_> = rest(&mut ws).await.into_iter().filter(|m| !matches!(m, ServerMessage::Partial { .. })).collect();
        expect_error(&errors, needle);
    }
}

#[tokio::test]
async fn too_much_audio_is_refused() {
    let config = Config { max_samples: 16_000, ..fast_config() };
    let addr = start_server(Arc::new(Fake::default()), config, None).await;
    let mut ws = ready(addr).await;
    send_audio(&mut ws, 1.2, Duration::ZERO).await;
    let errors: Vec<_> = rest(&mut ws).await.into_iter().filter(|m| !matches!(m, ServerMessage::Partial { .. })).collect();
    expect_error(&errors, "limited");
}

#[tokio::test]
async fn token_is_required_when_configured() {
    let token = "a-long-enough-test-token";
    let addr = start_server(Arc::new(Fake::default()), fast_config(), Some(token)).await;
    for wrong in [None, Some("a-long-enough-test-tokeN"), Some("nope")] {
        match connect(addr, wrong).await {
            Err(WsError::Http(response)) => assert_eq!(response.status(), 401),
            other => panic!("expected 401 for {wrong:?}, got {:?}", other.map(|_| ())),
        }
    }
    let mut ws = connect(addr, Some(token)).await.unwrap();
    send_text(&mut ws, START).await;
    assert_eq!(next(&mut ws).await, Some(ServerMessage::Ready));
}

#[tokio::test]
async fn second_dictation_waits_briefly_then_gets_an_error() {
    let addr = start_server(Arc::new(Fake::default()), fast_config(), None).await;
    let mut first = ready(addr).await;
    let mut second = connect(addr, None).await.unwrap();
    send_text(&mut second, START).await;
    expect_error(&rest(&mut second).await, "in progress");
    // Once the first one ends, the next one starts.
    send_text(&mut first, r#"{"type":"stop"}"#).await;
    assert!(matches!(rest(&mut first).await.last(), Some(ServerMessage::Final { .. })));
    let mut third = ready(addr).await;
    send_text(&mut third, r#"{"type":"cancel"}"#).await;
}

#[tokio::test]
async fn a_waiting_dictation_starts_when_the_one_before_finishes() {
    let config = Config { busy_wait: Duration::from_secs(5), ..fast_config() };
    let addr = start_server(Arc::new(Fake::default()), config, None).await;
    let mut first = ready(addr).await;
    let mut second = connect(addr, None).await.unwrap();
    send_text(&mut second, START).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    send_text(&mut first, r#"{"type":"stop"}"#).await;
    assert!(matches!(rest(&mut first).await.last(), Some(ServerMessage::Final { .. })));
    assert_eq!(next(&mut second).await, Some(ServerMessage::Ready));
}

/// With the real CPU model: the text over the WebSocket equals the app's
/// final-transcript path for the same audio. Uses `$CHIRP_TEST_WAV` (16 kHz)
/// when set, else two seconds of silence. Skipped when no model is installed
/// (`$CHIRP_TEST_MODEL_DIR`, else the int8 model under the default models root).
#[tokio::test]
async fn real_model_matches_the_app_path() {
    let dir = std::env::var_os("CHIRP_TEST_MODEL_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| engine::default_models().join("sherpa").join(engine::INT8_DIR));
    if !dir.join("tokens.txt").is_file() {
        eprintln!("skipped: no model in {} (set CHIRP_TEST_MODEL_DIR)", dir.display());
        return;
    }
    let opts = engine::LoadOptions { provider: engine::Requested::Cpu, models: dir.clone(), model_dir: Some(dir) };
    let loaded = tokio::task::spawn_blocking(move || engine::load(&opts)).await.unwrap().unwrap();
    let audio = match std::env::var_os("CHIRP_TEST_WAV") {
        Some(wav) => engine::read_wav(wav.as_ref()).unwrap(),
        None => vec![0.0; 32_000],
    };
    let samples: Vec<i16> = audio.iter().map(|s| (s * 32768.0).clamp(-32768.0, 32767.0) as i16).collect();
    let quantized: Vec<f32> = samples.iter().map(|&s| s as f32 / 32768.0).collect();
    let recognizer = Arc::new(loaded.recognizer);
    let expected = {
        let r = recognizer.clone();
        tokio::task::spawn_blocking(move || chirp_server::transcribe_recording(&r, &quantized)).await.unwrap().unwrap()
    };
    let config = Config { partial_interval: Duration::from_millis(300), ..Config::default() };
    let addr = start_server(recognizer, config, None).await;
    let mut ws = ready(addr).await;
    for frame in samples.chunks(320) {
        let pcm: Vec<u8> = frame.iter().flat_map(|s| s.to_le_bytes()).collect();
        ws.send(Message::Binary(pcm.into())).await.unwrap();
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    send_text(&mut ws, r#"{"type":"stop"}"#).await;
    let messages = rest(&mut ws).await;
    let Some(ServerMessage::Final { text, .. }) = messages.last() else { panic!("{messages:?}") };
    assert_eq!(text, &expected);
    eprintln!("real model: {text:?}");
}
