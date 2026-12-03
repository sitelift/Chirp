//! Measure a running chirp-server: stream WAV files over the WebSocket at
//! real-time speed, as a microphone would, and report the timings.
//!
//!   cargo run --release --example dictate -- [--url ws://127.0.0.1:8765/dictate]
//!       [--token-file PATH] [--frame-ms 20] [--json] [--trace] [--timings MODEL_DIR]
//!       [--kind terminal|chat|email|code|other] [--app CLASS] clip.wav [clip2.wav ...]
//!
//! `--kind` and `--app` are the start message's `context` (default `other`,
//! `dictate`): they decide the server's cleanup step, when it has one.
//!
//! `--trace` prints every partial with its arrival time. `--tail-ms N` sends
//! a random 0 to N ms of silence after the clip before `stop`, as a key
//! released a moment after speaking would, so `stop` lands at a random
//! point of the server's decode cycle.
//!
//! For `clip.wav`, a `clip.txt` beside it is taken as the reference text and
//! the word errors against it are counted (case and punctuation ignored).
//!
//! Word delays: the time from sending the audio that ends word i of the
//! final transcript to the word first appearing at place i in a partial
//! (`tentative`, or `stable`). Where each word ends in the audio comes from
//! the recognizer's token timestamps when `--timings <model dir>` names a
//! Parakeet model on this machine; otherwise the clip's duration is spread
//! evenly over the words, which is cruder.
use futures_util::{SinkExt, StreamExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;

#[tokio::main]
async fn main() {
    if let Err(e) = run().await {
        eprintln!("dictate: {e}");
        std::process::exit(1);
    }
}

struct Options {
    url: String,
    token: Option<String>,
    frame_ms: u64,
    json: bool,
    trace: bool,
    tail_ms: u64,
    timings: Option<sherpa_onnx::OfflineRecognizer>,
    kind: String,
    app: String,
    files: Vec<PathBuf>,
}

fn options() -> Result<Options, String> {
    let mut o = Options { url: "ws://127.0.0.1:8765/dictate".into(), token: None, frame_ms: 20, json: false, trace: false, tail_ms: 0, timings: None, kind: "other".into(), app: "dictate".into(), files: vec![] };
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--url" => o.url = args.next().ok_or("--url needs a value")?,
            "--token-file" => {
                let path = args.next().ok_or("--token-file needs a value")?;
                o.token = Some(std::fs::read_to_string(&path).map_err(|e| format!("{path}: {e}"))?.trim().to_string());
            }
            "--frame-ms" => o.frame_ms = args.next().and_then(|v| v.parse().ok()).ok_or("--frame-ms needs a number")?,
            "--json" => o.json = true,
            "--trace" => o.trace = true,
            "--tail-ms" => o.tail_ms = args.next().and_then(|v| v.parse().ok()).ok_or("--tail-ms needs a number")?,
            "--timings" => o.timings = Some(timing_recognizer(&args.next().ok_or("--timings needs a model directory")?)?),
            "--kind" => o.kind = args.next().ok_or("--kind needs a value")?,
            "--app" => o.app = args.next().ok_or("--app needs a value")?,
            _ => o.files.push(PathBuf::from(a)),
        }
    }
    if o.files.is_empty() {
        return Err("give one or more 16 kHz WAV files".into());
    }
    Ok(o)
}

async fn run() -> Result<(), String> {
    let o = options()?;
    for file in &o.files {
        let report = dictate(&o, file).await?;
        if o.json {
            println!("{}", report.json);
        } else {
            println!("{}", report.text);
        }
    }
    Ok(())
}

struct Report {
    text: String,
    json: serde_json::Value,
}

enum Event {
    Partial { at: Duration, stable: Vec<String>, tentative: Vec<String> },
    Final { at: Duration, value: serde_json::Value },
    Error(String),
}

async fn dictate(o: &Options, file: &Path) -> Result<Report, String> {
    let audio = chirp_server::engine::read_wav(file)?;
    let mut pcm: Vec<i16> = audio.iter().map(|s| (s * 32768.0).clamp(-32768.0, 32767.0) as i16).collect();
    if o.tail_ms > 0 {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().subsec_nanos() as u64;
        pcm.resize(pcm.len() + (nanos % (o.tail_ms + 1)) as usize * 16, 0);
    }
    let seconds = pcm.len() as f64 / 16000.0;
    let reference = std::fs::read_to_string(file.with_extension("txt")).ok();

    let connect_at = Instant::now();
    let mut request = o.url.as_str().into_client_request().map_err(|e| e.to_string())?;
    if let Some(token) = &o.token {
        request.headers_mut().insert("Authorization", format!("Bearer {token}").parse().unwrap());
    }
    // No Nagle delay on the small messages (true = TCP_NODELAY).
    let (ws, _) = tokio_tungstenite::connect_async_with_config(request, None, true)
        .await
        .map_err(|e| format!("connect {}: {e}", o.url))?;
    let (mut tx, mut rx) = ws.split();
    let start = serde_json::json!({"type": "start", "sample_rate": 16000, "format": "s16le", "channels": 1,
        "context": {"app": o.app, "title": "measurement", "kind": o.kind}})
    .to_string();
    tx.send(Message::Text(start.into())).await.map_err(|e| e.to_string())?;
    match rx.next().await {
        Some(Ok(Message::Text(t))) if t.contains(r#""ready""#) => {}
        other => return Err(format!("expected ready, got {other:?}")),
    }
    let ready_ms = connect_at.elapsed().as_secs_f64() * 1000.0;

    // Audio time zero: the moment the first frame could have been captured.
    let t0 = Instant::now();
    let reader = tokio::spawn(async move {
        let mut events = Vec::new();
        while let Some(Ok(message)) = rx.next().await {
            let Message::Text(t) = message else { continue };
            let at = t0.elapsed();
            let v: serde_json::Value = serde_json::from_str(&t).unwrap_or_default();
            let words = |k: &str| v[k].as_str().unwrap_or("").split_whitespace().map(String::from).collect();
            match v["type"].as_str() {
                Some("partial") => events.push(Event::Partial { at, stable: words("stable"), tentative: words("tentative") }),
                Some("final") => events.push(Event::Final { at, value: v.clone() }),
                Some("error") => events.push(Event::Error(v["message"].as_str().unwrap_or("").into())),
                _ => {}
            }
        }
        events
    });

    // Real time: frame k holds audio up to (k+1) frames and is sent then.
    let frame = (16 * o.frame_ms) as usize;
    for (k, chunk) in pcm.chunks(frame).enumerate() {
        tokio::time::sleep_until((t0 + Duration::from_millis(o.frame_ms * (k as u64 + 1))).into()).await;
        let bytes: Vec<u8> = chunk.iter().flat_map(|s| s.to_le_bytes()).collect();
        tx.send(Message::Binary(bytes.into())).await.map_err(|e| e.to_string())?;
    }
    let stop_at = t0.elapsed();
    tx.send(Message::Text(r#"{"type":"stop"}"#.into())).await.map_err(|e| e.to_string())?;
    let events = reader.await.map_err(|e| e.to_string())?;

    if let Some(Event::Error(e)) = events.iter().find(|e| matches!(e, Event::Error(_))) {
        return Err(format!("{}: server error: {e}", file.display()));
    }
    let Some((final_at, value)) = events.iter().find_map(|e| match e {
        Event::Final { at, value } => Some((*at, value.clone())),
        _ => None,
    }) else {
        return Err(format!("{}: no final message", file.display()));
    };
    let text = value["text"].as_str().unwrap_or("").to_string();
    let stop_to_final_ms = (final_at - stop_at).as_secs_f64() * 1000.0;

    // Word delays.
    let final_words: Vec<String> = text.split_whitespace().map(norm).collect();
    let n = final_words.len().max(1);
    let ends = o.timings.as_ref().map(|r| word_ends(r, &audio)).filter(|e| e.len() == final_words.len());
    let timing = if ends.is_some() { "timestamps" } else { "even spread" };
    let (mut tentative_delays, mut stable_delays) = (Vec::new(), Vec::new());
    for (i, word) in final_words.iter().enumerate() {
        let spoken = ends.as_ref().map_or(seconds * (i + 1) as f64 / n as f64, |e| e[i]);
        let first = |stable_only: bool| {
            events.iter().find_map(|e| match e {
                Event::Partial { at, stable, tentative } => {
                    let all: Vec<&String> =
                        if stable_only { stable.iter().collect() } else { stable.iter().chain(tentative).collect() };
                    all.get(i).filter(|w| norm(w) == *word).map(|_| at.as_secs_f64())
                }
                _ => None,
            })
        };
        // Words that never showed in a partial count as arriving with the final.
        let fin = final_at.as_secs_f64();
        tentative_delays.push((first(false).unwrap_or(fin) - spoken) * 1000.0);
        stable_delays.push((first(true).unwrap_or(fin) - spoken) * 1000.0);
    }
    if o.trace {
        for e in &events {
            if let Event::Partial { at, stable, tentative } = e {
                eprintln!("{:7.2} s  [{}] {}", at.as_secs_f64(), stable.join(" "), tentative.join(" "));
            }
        }
    }
    let partials = events.iter().filter(|e| matches!(e, Event::Partial { .. })).count();
    let errors = reference.as_deref().map(|r| word_errors(r, &text));
    let reference_words = reference.as_deref().map(|r| r.split_whitespace().count());

    let name = file.file_name().unwrap().to_string_lossy().to_string();
    let json = serde_json::json!({
        "file": name,
        "audio_seconds": seconds,
        "ready_ms": ready_ms.round(),
        "stop_to_final_ms": stop_to_final_ms.round(),
        "recognition_ms": value["recognition_ms"],
        "cleanup_ms": value["cleanup_ms"],
        "partials": partials,
        "tentative_delay_ms": { "median": pct(&tentative_delays, 0.5), "p90": pct(&tentative_delays, 0.9) },
        "stable_delay_ms": { "median": pct(&stable_delays, 0.5), "p90": pct(&stable_delays, 0.9) },
        "word_timing": timing,
        "word_errors": errors,
        "reference_words": reference_words,
        "text": text,
    });
    let text = format!(
        "{name}: {seconds:.1} s audio | ready {ready_ms:.0} ms | stop->final {stop_to_final_ms:.0} ms (server: recognition {} ms, cleanup {} ms) | \
         {partials} partials | word delay tentative {:.0}/{:.0} ms, stable {:.0}/{:.0} ms (median/p90, {timing}) | \
         errors {}\n  {text}",
        value["recognition_ms"],
        value["cleanup_ms"],
        pct(&tentative_delays, 0.5),
        pct(&tentative_delays, 0.9),
        pct(&stable_delays, 0.5),
        pct(&stable_delays, 0.9),
        match (errors, reference_words) {
            (Some(e), Some(n)) => format!("{e}/{n} words"),
            _ => "n/a (no reference)".into(),
        },
    );
    Ok(Report { text, json })
}

/// A CPU recognizer used only to find where words end in the clip.
fn timing_recognizer(dir: &str) -> Result<sherpa_onnx::OfflineRecognizer, String> {
    let file = |prefix: &str| {
        std::fs::read_dir(dir).ok()?.flatten().map(|e| e.path()).find(|p| {
            let name = p.file_name().unwrap().to_string_lossy().to_string();
            name.starts_with(prefix) && name.ends_with(".onnx")
        })
    };
    let path = |prefix: &str| file(prefix).map(|p| p.to_string_lossy().into_owned()).ok_or(format!("no {prefix} model in {dir}"));
    let mut config = sherpa_onnx::OfflineRecognizerConfig::default();
    config.model_config.transducer = sherpa_onnx::OfflineTransducerModelConfig {
        encoder: Some(path("encoder")?),
        decoder: Some(path("decoder")?),
        joiner: Some(path("joiner")?),
    };
    config.model_config.tokens = Some(format!("{dir}/tokens.txt"));
    config.model_config.num_threads = 4;
    sherpa_onnx::OfflineRecognizer::create(&config).ok_or_else(|| format!("cannot load the model in {dir}"))
}

/// End time in seconds of each word, from the token timestamps: a token that
/// starts with a space or "▁" starts a word.
fn word_ends(recognizer: &sherpa_onnx::OfflineRecognizer, audio: &[f32]) -> Vec<f64> {
    let stream = recognizer.create_stream();
    stream.accept_waveform(16000, audio);
    recognizer.decode(&stream);
    let Some(result) = stream.get_result() else { return vec![] };
    let (Some(starts), durations) = (result.timestamps, result.durations) else { return vec![] };
    let mut ends: Vec<f64> = Vec::new();
    for (i, token) in result.tokens.iter().enumerate() {
        let end = starts[i] as f64 + durations.as_ref().and_then(|d| d.get(i)).copied().unwrap_or(0.08) as f64;
        if token.starts_with(' ') || token.starts_with('\u{2581}') || ends.is_empty() {
            ends.push(end);
        } else if let Some(last) = ends.last_mut() {
            *last = end;
        }
    }
    ends
}

fn norm(w: &str) -> String {
    w.chars().filter(|c| c.is_alphanumeric() || *c == '\'').collect::<String>().to_lowercase()
}

/// Word-level edit distance between the reference and the text.
fn word_errors(reference: &str, text: &str) -> usize {
    let r: Vec<String> = reference.split_whitespace().map(norm).filter(|w| !w.is_empty()).collect();
    let t: Vec<String> = text.split_whitespace().map(norm).filter(|w| !w.is_empty()).collect();
    let mut row: Vec<usize> = (0..=t.len()).collect();
    for i in 1..=r.len() {
        let mut prev = row[0];
        row[0] = i;
        for j in 1..=t.len() {
            let cur = row[j];
            row[j] = (prev + usize::from(r[i - 1] != t[j - 1])).min(row[j] + 1).min(row[j - 1] + 1);
            prev = cur;
        }
    }
    row[t.len()]
}

fn pct(values: &[f64], q: f64) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut v = values.to_vec();
    v.sort_by(f64::total_cmp);
    v[((v.len() - 1) as f64 * q).round() as usize].round()
}
