//! The cleanup step against a fake chat-completions endpoint: the request
//! S1-mini needs, the deadline, every fallback, skipping, `cleanup_ms`, and
//! the step inside a dictation.
use axum::extract::State;
use axum::routing::post;
use axum::{Json, Router};
use chirp_server::normalizer::{Cleaner, SYSTEM_PROMPT};
use chirp_server::protocol::{Context, Kind, ServerMessage};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// What the fake endpoint answers to one request.
#[derive(Clone)]
enum Reply {
    /// The text as the cleaned reply, after a delay.
    Text(&'static str, Duration),
    /// Upper-case the transcript (the line after the control line).
    Upper,
    Status(u16),
    Raw(&'static str),
    Truncated(&'static str),
}

#[derive(Default)]
struct Fake {
    replies: Mutex<VecDeque<Reply>>,
    requests: Mutex<Vec<Value>>,
}

async fn completions(State(fake): State<Arc<Fake>>, Json(body): Json<Value>) -> axum::response::Response {
    use axum::response::IntoResponse;
    fake.requests.lock().unwrap().push(body.clone());
    let reply = fake.replies.lock().unwrap().pop_front().unwrap_or(Reply::Upper);
    let message = |text: &str, finish: &str| {
        Json(json!({"choices": [{"index": 0, "finish_reason": finish, "message": {"role": "assistant", "content": text}}]}))
            .into_response()
    };
    match reply {
        Reply::Text(text, delay) => {
            tokio::time::sleep(delay).await;
            message(text, "stop")
        }
        Reply::Upper => {
            let user = body["messages"][1]["content"].as_str().unwrap();
            let transcript = user.split_once('\n').unwrap().1;
            message(&transcript.to_uppercase(), "stop")
        }
        Reply::Status(code) => axum::http::StatusCode::from_u16(code).unwrap().into_response(),
        Reply::Raw(body) => body.into_response(),
        Reply::Truncated(text) => message(text, "length"),
    }
}

async fn fake_endpoint(replies: Vec<Reply>) -> (Arc<Fake>, String) {
    let fake = Arc::new(Fake { replies: Mutex::new(replies.into()), ..Fake::default() });
    let app = Router::new().route("/v1/chat/completions", post(completions)).with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (fake, format!("http://{addr}"))
}

fn cleaner(url: &str, deadline_ms: u64) -> Arc<Cleaner> {
    Arc::new(Cleaner::new(url, "s1-mini", Duration::from_millis(deadline_ms)).unwrap())
}

fn ctx(kind: Kind) -> Context {
    Context { app: String::new(), title: String::new(), kind }
}

const RAW: &str = "So, um, I need to send the, the report by Friday. No wait, Thursday.";
const CLEAN: &str = "I need to send the report by Thursday.";

#[tokio::test]
async fn sends_what_s1_mini_needs_and_uses_the_reply() {
    let (fake, url) = fake_endpoint(vec![Reply::Text(CLEAN, Duration::ZERO)]).await;
    let out = cleaner(&url, 400).finish(RAW, &ctx(Kind::Email)).await;
    assert_eq!(out.text, CLEAN);
    assert!(out.cleanup_ms < 400);
    let requests = fake.requests.lock().unwrap();
    let body = &requests[0];
    assert_eq!(body["messages"][0], json!({"role": "system", "content": SYSTEM_PROMPT}));
    assert_eq!(
        body["messages"][1]["content"],
        format!("[Styling: semi-formal] [Structure: lists] [Context: email]\n{RAW}")
    );
    assert_eq!(body["temperature"], 0);
    assert_eq!(body["chat_template_kwargs"], json!({"enable_thinking": false}));
    // 1.3 x the input's tokens (estimated as 3 characters each) + 32.
    let tokens = RAW.chars().count().div_ceil(3) as u64;
    assert_eq!(body["max_tokens"].as_u64().unwrap(), tokens * 13 / 10 + 32);
}

#[tokio::test]
async fn control_line_follows_the_kind_of_app() {
    let (fake, url) = fake_endpoint(vec![]).await;
    let c = cleaner(&url, 400);
    for kind in [Kind::Chat, Kind::Other] {
        c.finish(RAW, &ctx(kind)).await;
    }
    let requests = fake.requests.lock().unwrap();
    let lines: Vec<&str> = requests.iter().map(|r| r["messages"][1]["content"].as_str().unwrap().lines().next().unwrap()).collect();
    assert_eq!(
        lines,
        [
            "[Styling: semi-formal] [Structure: prose] [Context: general]",
            "[Styling: semi-formal] [Structure: lists] [Context: general]"
        ]
    );
}

#[tokio::test]
async fn skipped_dictations_never_reach_the_endpoint() {
    let (fake, url) = fake_endpoint(vec![]).await;
    let c = cleaner(&url, 400);
    for (text, kind) in [
        (RAW, Kind::Terminal),
        (RAW, Kind::Code),
        ("Sounds good.", Kind::Chat),
        ("Um, yes.", Kind::Email),
        ("I'll be five minutes late.", Kind::Chat),
        ("", Kind::Other),
    ] {
        let out = c.finish(text, &ctx(kind)).await;
        assert_eq!((out.text.as_str(), out.cleanup_ms), (text, 0), "{text:?} in {kind:?}");
    }
    assert!(fake.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn the_deadline_holds_when_the_endpoint_is_slow() {
    let (_fake, url) = fake_endpoint(vec![Reply::Text(CLEAN, Duration::from_millis(600))]).await;
    let start = Instant::now();
    let out = cleaner(&url, 150).finish(RAW, &ctx(Kind::Chat)).await;
    let took = start.elapsed();
    assert_eq!(out.text, RAW);
    assert!(took < Duration::from_millis(250), "took {took:?}");
    assert!((150..250).contains(&out.cleanup_ms), "cleanup_ms {}", out.cleanup_ms);
}

#[tokio::test]
async fn every_unusable_reply_falls_back_to_the_uncleaned_text() {
    let replies = vec![
        Reply::Status(500),
        Reply::Status(404),
        Reply::Raw("not json"),
        Reply::Raw(r#"{"choices":[]}"#),
        Reply::Truncated("I need to send"),
        Reply::Text("", Duration::ZERO),
        Reply::Text("<think>\n\n</think>", Duration::ZERO),
        Reply::Text("Sure! Here is a draft of the report for Thursday, with an introduction, the figures you asked for and a summary at the end.", Duration::ZERO),
        Reply::Text("Thursday.", Duration::ZERO),
    ];
    let n = replies.len();
    let (fake, url) = fake_endpoint(replies).await;
    let c = cleaner(&url, 400);
    for i in 0..n {
        let out = c.finish(RAW, &ctx(Kind::Chat)).await;
        assert_eq!(out.text, RAW, "reply {i}");
    }
    assert_eq!(fake.requests.lock().unwrap().len(), n);
}

#[tokio::test]
async fn an_endpoint_that_is_down_costs_almost_nothing() {
    // A port with nothing listening.
    let addr: SocketAddr = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap()
    };
    let start = Instant::now();
    let out = cleaner(&format!("http://{addr}"), 400).finish(RAW, &ctx(Kind::Chat)).await;
    assert_eq!(out.text, RAW);
    assert!(start.elapsed() < Duration::from_millis(100), "took {:?}", start.elapsed());
}

#[tokio::test]
async fn only_filler_may_come_back_empty() {
    let (_fake, url) = fake_endpoint(vec![Reply::Text("", Duration::ZERO)]).await;
    let out = cleaner(&url, 400).finish("Um, uh, hmm.", &ctx(Kind::Email)).await;
    assert_eq!(out.text, "");
}

#[test]
fn the_url_must_be_http() {
    assert!(Cleaner::new("127.0.0.1:8770", "m", Duration::from_millis(1)).is_err());
    assert!(Cleaner::new("http://127.0.0.1:8770/", "m", Duration::from_millis(1)).is_ok());
}

mod dictation {
    //! The step inside a real dictation over the WebSocket.
    use super::*;
    use chirp_server::engine::Recognizer;
    use chirp_server::server::{router, AppState};
    use chirp_server::session::{Config, Shared};
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    struct Words;
    impl Recognizer for Words {
        fn decode(&self, audio: &[f32]) -> Result<String, String> {
            Ok(if audio.is_empty() { String::new() } else { "So um this is what I said".into() })
        }
    }

    async fn dictate(cleaner: Option<Arc<Cleaner>>, kind: &str) -> ServerMessage {
        let config = Config { partial_interval: Duration::from_millis(20), ..Config::default() };
        let state = Arc::new(AppState {
            shared: Arc::new(Shared::new(Arc::new(Words), config).with_cleaner(cleaner)),
            token: None,
            activity: Default::default(),
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router(state)).await.unwrap() });
        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/dictate")).await.unwrap();
        let start = format!(r#"{{"type":"start","sample_rate":16000,"format":"s16le","channels":1,"context":{{"app":"x","title":"","kind":"{kind}"}}}}"#);
        ws.send(Message::Text(start.into())).await.unwrap();
        ws.send(Message::Binary(vec![0u8; 3200].into())).await.unwrap();
        ws.send(Message::Text(r#"{"type":"stop"}"#.into())).await.unwrap();
        while let Some(Ok(m)) = ws.next().await {
            if let Message::Text(t) = m {
                let m: ServerMessage = serde_json::from_str(&t).unwrap();
                if matches!(m, ServerMessage::Final { .. } | ServerMessage::Error { .. }) {
                    return m;
                }
            }
        }
        panic!("no final");
    }

    #[tokio::test]
    async fn final_carries_the_cleaned_text_and_its_time() {
        let (_fake, url) = fake_endpoint(vec![Reply::Text("This is what I said.", Duration::from_millis(30))]).await;
        let ServerMessage::Final { text, cleanup_ms, .. } = dictate(Some(cleaner(&url, 400)), "chat").await else {
            panic!()
        };
        assert_eq!(text, "This is what I said.");
        assert!((30..400).contains(&cleanup_ms), "cleanup_ms {cleanup_ms}");
    }

    #[tokio::test]
    async fn without_a_cleaner_or_in_a_terminal_final_is_the_recognizer_text() {
        let (fake, url) = fake_endpoint(vec![]).await;
        for (cleaner, kind) in [(None, "chat"), (Some(cleaner(&url, 400)), "terminal")] {
            let ServerMessage::Final { text, cleanup_ms, .. } = dictate(cleaner, kind).await else { panic!() };
            assert_eq!((text.as_str(), cleanup_ms), ("So um this is what I said", 0));
        }
        assert!(fake.requests.lock().unwrap().is_empty());
    }
}
