//! The language-model cleanup step: the dictation's text, after spoken
//! commands, rewritten by S1-mini by Superwhisper (a 0.6B text normalizer:
//! fillers and self-corrections out, punctuation, numbers and lists in)
//! through an OpenAI-compatible chat-completions endpoint, normally
//! llama.cpp's `llama-server` on the same machine. See docs/v2/SERVER.md.
//!
//! The step is never slower than its deadline and never worse than no
//! cleanup: a skipped dictation, an unreachable or slow endpoint and an
//! unusable reply all leave the deterministic text as it was. Dictated text
//! is never logged; only the decision, the reason and the time.
//!
//! S1-mini is not a chat model. It takes one exact system prompt and a
//! control line before the transcript, English only, and was trained with
//! thinking off and greedy decoding (its model card). Anything else in the
//! request can make it produce garbled text.
use crate::protocol::{Context, Kind};
use crate::router;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tokio::task::JoinHandle;

/// The system prompt S1-mini was trained with, word for word.
pub const SYSTEM_PROMPT: &str = "You are a text normalizer for speech-to-text transcripts. The input begins with a control line specifying the styling, structure, and context settings; clean the transcript to match those settings and output only the cleaned text.";

pub const DEFAULT_DEADLINE_MS: u64 = 400;

/// S1-mini's three settings (the control line). Only the trained values
/// exist; anything else makes the model unreliable.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Style {
    pub styling: &'static str,
    pub structure: &'static str,
    pub context: &'static str,
}

impl Style {
    pub fn control_line(&self) -> String {
        format!("[Styling: {}] [Structure: {}] [Context: {}]", self.styling, self.structure, self.context)
    }
}

/// Where the text is going decides the control line, or that there is no
/// cleanup at all. The app's prompt (src-tauri/src/prompts/cleanup_system.md,
/// "Destinations") is the model for each kind, mapped to what S1-mini can do:
///
/// - `semi-formal` everywhere text is cleaned. It is standard written
///   English: capitals, punctuation, contractions kept. `casual` and
///   `semi-casual` write sentence starts in lowercase, drop apostrophes and
///   keep "um" (measured), which is worse than the recognizer's own text.
///   `formal` expands every contraction ("I am", "cannot"), which changes
///   the speaker's voice; the app's prompt keeps the voice even in email.
/// - Email: `Context: email` lays out a greeting, the body and a sign-off
///   on their own lines, as the app does when they were spoken; it never
///   adds one. Lists allowed.
/// - Chat: prose. A chat message rarely wants bullets, and the app keeps
///   short enumerations inline there.
/// - Everything else (documents, notes, browsers, AI prompts, unknown):
///   lists allowed. S1-mini makes a list only from three or more clear items.
/// - Terminals and code editors: off. The app writes raw code and flags
///   there; S1-mini knows neither and would turn a command into a sentence
///   ("cargo build dash dash release" into "Cargo build --release."), so the
///   deterministic text is better.
pub fn style_for(kind: Kind) -> Option<Style> {
    const fn style(structure: &'static str, context: &'static str) -> Option<Style> {
        Some(Style { styling: "semi-formal", structure, context })
    }
    match kind {
        Kind::Email => style("lists", "email"),
        Kind::Chat => style("prose", "general"),
        Kind::Other => style("lists", "general"),
        Kind::Terminal | Kind::Code => None,
    }
}

/// What the step does with a dictation.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Decision {
    /// Terminal or code: no cleanup there.
    Off,
    /// One or two words: nothing worth rewriting, and a rewrite can only hurt.
    TooShort,
    /// Short and plain (the app's router): the recognizer's text is already
    /// what was meant.
    Plain,
    Clean(Style),
}

/// Whether to send the text to the model, as the app's router decides
/// (`router::needs_llm`): text over ten words, or shorter text with a
/// filler, a self-correction, a formatting cue, a spoken number, a repeated
/// word or a line break, or going to an email client or another structured
/// app. Email always goes (its layout is the point). On top of the app's
/// rules: one or two words are never touched; the app's limit exists for a
/// cloud round trip, this one because S1-mini rewrites "Yes" into "Yes." at
/// best and the recognizer already punctuates.
pub fn decide(text: &str, context: &Context) -> Decision {
    let Some(style) = style_for(context.kind) else { return Decision::Off };
    if words(text) <= 2 {
        return Decision::TooShort;
    }
    if context.kind == Kind::Email || router::needs_llm(text, &context.app) {
        Decision::Clean(style)
    } else {
        Decision::Plain
    }
}

fn words(text: &str) -> usize {
    text.split_whitespace().filter(|w| w.chars().any(char::is_alphanumeric)).count()
}

/// Why a cleanup was not used. Logged; the client gets the uncleaned text.
#[derive(Clone, Debug, PartialEq)]
pub enum Fail {
    /// Connection refused, reset, or the reply did not arrive in time.
    Unreachable(String),
    Deadline,
    Status(u16),
    /// Not a chat-completions reply.
    BadReply,
    /// The reply hit `max_tokens`.
    Truncated,
    /// Nothing came back for text that was not only filler.
    Empty,
    TooLong,
    TooShort,
}

impl std::fmt::Display for Fail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Fail::Unreachable(e) => write!(f, "endpoint unreachable ({e})"),
            Fail::Deadline => write!(f, "deadline passed"),
            Fail::Status(s) => write!(f, "endpoint answered HTTP {s}"),
            Fail::BadReply => write!(f, "reply was not a chat completion"),
            Fail::Truncated => write!(f, "reply was cut off at max_tokens"),
            Fail::Empty => write!(f, "reply was empty"),
            Fail::TooLong => write!(f, "reply was far longer than the input"),
            Fail::TooShort => write!(f, "reply was far shorter than the input"),
        }
    }
}

/// Input per request, in characters. S1-mini is made for up to about 1,000
/// tokens a pass; the endpoint's context must also hold the prompt and the
/// reply (about 1.3 times the input). 2,400 characters is about 600 tokens
/// of English, so a request stays within a 2,048-token context
/// (`llama-server -c 2048`). Longer text is cut at sentence ends.
const MAX_CHUNK_CHARS: usize = 2400;

/// Words S1-mini may remove as a whole: an input of nothing but these may
/// come back empty (the model card: "the correct output is an empty string").
const FILLERS: &[&str] = &["um", "umm", "uh", "uhh", "uhm", "erm", "er", "ah", "hmm", "mm", "mhm", "oh"];

pub struct Cleaner {
    endpoint: String,
    model: String,
    agent: ureq::Agent,
    pub deadline: Duration,
    /// False from `warm_up` until the endpoint has answered or the wait for
    /// it is over.
    settled: watch::Sender<bool>,
}

/// How long `warm_up` keeps trying an endpoint that does not answer yet.
const START_WAIT: Duration = Duration::from_secs(20);

/// What the cleanup step did, for `final` and the log.
pub struct Outcome {
    pub text: String,
    pub cleanup_ms: u64,
}

impl Cleaner {
    /// `url` is the server's base address, `http://host:port`.
    pub fn new(url: &str, model: &str, deadline: Duration) -> Result<Self, String> {
        let base = url.trim_end_matches('/');
        if !base.starts_with("http://") && !base.starts_with("https://") {
            return Err(format!("--cleanup-url {url}: give the server's address, such as http://127.0.0.1:8770"));
        }
        let base = base.strip_suffix("/v1/chat/completions").or_else(|| base.strip_suffix("/v1")).unwrap_or(base);
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_millis(250))
            .max_idle_connections_per_host(4)
            .build();
        Ok(Cleaner {
            endpoint: format!("{base}/v1/chat/completions"),
            model: model.to_string(),
            agent,
            deadline,
            settled: watch::Sender::new(true),
        })
    }

    /// One request, blocking, for one chunk of text.
    fn request(&self, text: &str, style: Style, timeout: Duration) -> Result<String, Fail> {
        // Output tracks input; the model card's ceiling is 1.3 x input
        // tokens + 32. Tokens are estimated generously (3 characters each).
        let input_tokens = text.chars().count().div_ceil(3);
        let body = serde_json::json!({
            "model": self.model,
            "messages": [
                {"role": "system", "content": SYSTEM_PROMPT},
                {"role": "user", "content": format!("{}\n{}", style.control_line(), text)},
            ],
            "temperature": 0,
            "max_tokens": input_tokens * 13 / 10 + 32,
            "stream": false,
            // Thinking off, also when the server was started without
            // --chat-template-kwargs (llama.cpp, vLLM and SGLang read this).
            "chat_template_kwargs": {"enable_thinking": false},
        });
        let reply = match self.agent.post(&self.endpoint).timeout(timeout).send_json(body) {
            Ok(r) => r,
            Err(ureq::Error::Status(code, _)) => return Err(Fail::Status(code)),
            Err(ureq::Error::Transport(t)) => {
                let timed_out = matches!(t.kind(), ureq::ErrorKind::Io)
                    && t.to_string().to_ascii_lowercase().contains("timed out");
                return Err(if timed_out { Fail::Deadline } else { Fail::Unreachable(t.kind().to_string()) });
            }
        };
        let value: serde_json::Value = reply.into_json().map_err(|_| Fail::BadReply)?;
        let choice = &value["choices"][0];
        let content = choice["message"]["content"].as_str().ok_or(Fail::BadReply)?;
        if choice["finish_reason"].as_str() == Some("length") {
            return Err(Fail::Truncated);
        }
        check_reply(text, content)
    }

    /// Clean one stretch of text, in chunks at sentence ends, all by
    /// `deadline`. Chunks go out together; a server with one slot answers
    /// them in turn.
    async fn clean_text(self: &Arc<Self>, text: &str, style: Style, deadline: Instant) -> Result<String, Fail> {
        let handles: Vec<JoinHandle<Result<String, Fail>>> = chunks(text, MAX_CHUNK_CHARS)
            .into_iter()
            .map(|chunk| self.spawn(chunk, style, deadline))
            .collect();
        let mut parts = Vec::with_capacity(handles.len());
        for handle in handles {
            let left = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(left, handle).await {
                Ok(Ok(result)) => parts.push(result?),
                Ok(Err(_)) => return Err(Fail::BadReply),
                Err(_) => return Err(Fail::Deadline),
            }
        }
        Ok(join(&parts))
    }

    fn spawn(self: &Arc<Self>, text: String, style: Style, deadline: Instant) -> JoinHandle<Result<String, Fail>> {
        let cleaner = self.clone();
        tokio::task::spawn_blocking(move || {
            // The request's own timeout ends the connection when the caller
            // has given up, which also cancels the work on llama-server.
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(Fail::Deadline);
            }
            cleaner.request(&text, style, left)
        })
    }

    /// The cleanup step at `stop`: decide, clean, and fall back to `text`
    /// on any failure.
    ///
    /// All of the text is cleaned at `stop`, none of it while the person is
    /// still talking. Cleaning settled sentences early saved 30 to 50 ms but
    /// broke what spans sentences: "Friday? I mean Saturday." kept both days,
    /// "Tuesday. Actually no, Wednesday." kept the correction, and lists said
    /// over several sentences stayed prose (docs/v2/SERVER.md).
    pub async fn finish(self: &Arc<Self>, text: &str, context: &Context) -> Outcome {
        let style = match decide(text, context) {
            Decision::Clean(style) => style,
            other => {
                log::info!("cleanup: skipped ({})", match other {
                    Decision::Off => "off for this kind of app",
                    Decision::TooShort => "one or two words",
                    _ => "short and plain",
                });
                return Outcome { text: text.to_string(), cleanup_ms: 0 };
            }
        };
        // A dictation that ends while the endpoint is still starting waits
        // for it, as it waits for the recognizer, and is cleaned like any other.
        let _ = self.settled.subscribe().wait_for(|settled| *settled).await;
        let start = Instant::now();
        let result = self.clean_text(text, style, start + self.deadline).await;
        let cleanup_ms = crate::engine::ms(start).round() as u64;
        match result {
            Ok(cleaned) => {
                log::info!(
                    "cleanup: {} in {cleanup_ms} ms ({} words in, {} out)",
                    style.control_line(),
                    words(text),
                    words(&cleaned)
                );
                Outcome { text: cleaned, cleanup_ms }
            }
            Err(fail) => {
                log::warn!("cleanup: not used, {fail} after {cleanup_ms} ms; sending the uncleaned text");
                Outcome { text: text.to_string(), cleanup_ms }
            }
        }
    }

    /// At start, in the background: one small request, so the first
    /// dictation does not pay for the connection and the model's first run.
    /// The endpoint may be starting too (loading its model), so the request
    /// is tried again until it answers or `START_WAIT` has passed; dictations
    /// that end meanwhile wait for that. A failure is only logged: the
    /// endpoint may start later.
    pub fn warm_up(self: &Arc<Self>) {
        self.settled.send_replace(false);
        let cleaner = self.clone();
        std::thread::spawn(move || {
            let start = Instant::now();
            let style = style_for(Kind::Other).expect("other is cleaned");
            let result = loop {
                match cleaner.request("so um this is a test", style, Duration::from_secs(10)) {
                    Ok(_) => break Ok(()),
                    Err(e) if start.elapsed() >= START_WAIT => break Err(e),
                    Err(_) => std::thread::sleep(Duration::from_millis(100)),
                }
            };
            match result {
                Ok(()) => log::info!("cleanup: {} answers, {:.0} ms after start", cleaner.endpoint, crate::engine::ms(start)),
                Err(e) => log::warn!(
                    "cleanup: {} did not answer at start: {e}; dictations go uncleaned until it does",
                    cleaner.endpoint
                ),
            }
            cleaner.settled.send_replace(true);
        });
    }
}

/// The reply as text, or why it cannot replace the input.
fn check_reply(input: &str, reply: &str) -> Result<String, Fail> {
    // A thinking block means the server ignored enable_thinking.
    let reply = match reply.rfind("</think>") {
        Some(i) => &reply[i + "</think>".len()..],
        None => reply,
    };
    let reply = reply.trim().to_string();
    let (n_in, n_out) = (input.chars().count(), reply.chars().count());
    if reply.is_empty() {
        let only_filler = input
            .split_whitespace()
            .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase())
            .all(|w| w.is_empty() || FILLERS.contains(&w.as_str()));
        return if only_filler { Ok(reply) } else { Err(Fail::Empty) };
    }
    // Lists and email layout add a few characters a line; nothing else may
    // grow the text. A reply far longer is the model writing something new.
    if n_out > n_in * 3 / 2 + 20 {
        return Err(Fail::TooLong);
    }
    // Fillers, restarts and corrections come out, and numbers shrink
    // ("forty three" to "43"), but three quarters of the text gone means
    // content was dropped.
    if n_in >= 40 && n_out * 4 < n_in {
        return Err(Fail::TooShort);
    }
    Ok(reply)
}

/// Byte offsets just after each sentence end: `.`, `?` or `!` (with closing
/// quotes or brackets) before whitespace, or a line break.
fn sentence_ends(text: &str) -> Vec<usize> {
    let mut ends = Vec::new();
    let mut chars = text.char_indices().peekable();
    let mut after_mark = false;
    while let Some((i, c)) = chars.next() {
        let next_is_space = chars.peek().is_none_or(|(_, n)| n.is_whitespace());
        match c {
            '\n' => {
                ends.push(i + 1);
                after_mark = false;
            }
            '.' | '?' | '!' => {
                after_mark = true;
                if next_is_space {
                    ends.push(i + 1);
                    after_mark = false;
                }
            }
            '"' | '\'' | ')' | ']' if after_mark => {
                if next_is_space {
                    ends.push(i + c.len_utf8());
                    after_mark = false;
                }
            }
            _ => after_mark = false,
        }
    }
    ends.dedup();
    ends
}

/// The text in pieces of at most `max` characters, cut at sentence ends
/// (or, for one very long sentence, between words).
fn chunks(text: &str, max: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut start = 0;
    let mut ends = sentence_ends(text);
    if ends.last() != Some(&text.len()) {
        ends.push(text.len());
    }
    for end in ends {
        let sentence = text[start..end].trim();
        start = end;
        if sentence.is_empty() {
            continue;
        }
        if !current.is_empty() && current.chars().count() + 1 + sentence.chars().count() > max {
            out.push(std::mem::take(&mut current));
        }
        if sentence.chars().count() > max {
            for word in sentence.split_whitespace() {
                if !current.is_empty() && current.chars().count() + 1 + word.chars().count() > max {
                    out.push(std::mem::take(&mut current));
                }
                push_word(&mut current, word);
            }
        } else {
            push_word(&mut current, sentence);
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

fn push_word(s: &mut String, word: &str) {
    if !s.is_empty() {
        s.push(' ');
    }
    s.push_str(word);
}

/// Cleaned pieces back into one text: a space between them, or nothing
/// where a piece already ends or starts a line.
fn join(parts: &[String]) -> String {
    let mut out = String::new();
    for part in parts.iter().filter(|p| !p.is_empty()) {
        if !out.is_empty() && !out.ends_with('\n') && !part.starts_with('\n') {
            out.push(' ');
        }
        out.push_str(part);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(kind: Kind) -> Context {
        Context { kind, ..Context::default() }
    }

    #[test]
    fn control_lines_per_kind() {
        let line = |k| style_for(k).map(|s| s.control_line());
        assert_eq!(line(Kind::Email).as_deref(), Some("[Styling: semi-formal] [Structure: lists] [Context: email]"));
        assert_eq!(line(Kind::Chat).as_deref(), Some("[Styling: semi-formal] [Structure: prose] [Context: general]"));
        assert_eq!(line(Kind::Other).as_deref(), Some("[Styling: semi-formal] [Structure: lists] [Context: general]"));
        assert_eq!(line(Kind::Terminal), None);
        assert_eq!(line(Kind::Code), None);
    }

    #[test]
    fn decisions() {
        let long = "so um I was thinking we could move the meeting to Friday instead of Thursday";
        assert_eq!(decide(long, &ctx(Kind::Terminal)), Decision::Off);
        assert_eq!(decide(long, &ctx(Kind::Code)), Decision::Off);
        assert!(matches!(decide(long, &ctx(Kind::Chat)), Decision::Clean(_)));
        assert_eq!(decide("Sounds good.", &ctx(Kind::Chat)), Decision::TooShort);
        assert_eq!(decide("Um, yes.", &ctx(Kind::Email)), Decision::TooShort);
        assert_eq!(decide("", &ctx(Kind::Other)), Decision::TooShort);
        assert_eq!(decide("I'll be five minutes late.", &ctx(Kind::Chat)), Decision::Plain);
        assert!(matches!(decide("Um, I'll be late.", &ctx(Kind::Chat)), Decision::Clean(_)));
        assert!(matches!(decide("Tuesday, no wait, Wednesday.", &ctx(Kind::Other)), Decision::Clean(_)));
        // Email always goes: its layout is the point.
        assert!(matches!(decide("Thanks for the update.", &ctx(Kind::Email)), Decision::Clean(_)));
        // The app's structured apps count by window class too.
        let mut c = ctx(Kind::Other);
        c.app = "obsidian".into();
        assert!(matches!(decide("Meeting notes for today", &c), Decision::Clean(_)));
    }

    #[test]
    fn replies_that_cannot_replace_the_input() {
        let input = "so um I need to send the the report by uh Friday no wait Thursday";
        assert_eq!(check_reply(input, " I need to send the report by Thursday.\n"), Ok("I need to send the report by Thursday.".into()));
        assert_eq!(check_reply(input, "<think>\n\n</think>\n\nI need to send it Thursday."), Ok("I need to send it Thursday.".into()));
        assert_eq!(check_reply(input, ""), Err(Fail::Empty));
        assert_eq!(check_reply(input, "<think>hmm</think>"), Err(Fail::Empty));
        assert_eq!(check_reply("Um, uh.", ""), Ok(String::new()), "only filler may come back empty");
        assert_eq!(check_reply(input, &"Sure! Here is the report you asked for. ".repeat(3)), Err(Fail::TooLong));
        assert_eq!(check_reply(input, "Thursday."), Err(Fail::TooShort));
        // A list adds a few characters per line and is fine.
        let list = "we need eggs milk bread and coffee beans";
        assert!(check_reply(list, "We need:\n- Eggs\n- Milk\n- Bread\n- Coffee beans").is_ok());
    }

    #[test]
    fn sentences_and_chunks() {
        let text = "One two. Three? \"Four!\" Five\nsix. 3.5 stays";
        let ends = sentence_ends(text);
        let pieces: Vec<&str> = std::iter::once(0).chain(ends.iter().copied()).zip(ends.iter().copied()).map(|(a, b)| text[a..b].trim()).collect();
        assert_eq!(pieces, ["One two.", "Three?", "\"Four!\"", "Five", "six."]);

        let sentence = "This is one sentence of some length.";
        let text = [sentence; 10].join(" ");
        let parts = chunks(&text, 80);
        assert!(parts.iter().all(|p| p.chars().count() <= 80));
        assert_eq!(parts.join(" "), text);
        assert!(parts.iter().all(|p| p.ends_with('.')), "cut at sentence ends: {parts:?}");
        // One sentence longer than the limit is cut between words.
        let long = "word ".repeat(50);
        let parts = chunks(long.trim(), 40);
        assert!(parts.len() > 1 && parts.iter().all(|p| p.chars().count() <= 40));
        assert_eq!(parts.join(" "), long.trim());
    }

    #[test]
    fn joining_keeps_layout() {
        let parts = ["Hi Sarah,\n\nThe numbers are in.".to_string(), "Thanks,\nJohn".to_string(), String::new()];
        assert_eq!(join(&parts), "Hi Sarah,\n\nThe numbers are in. Thanks,\nJohn");
        assert_eq!(join(&["A list:\n- one\n".to_string(), "Next.".to_string()]), "A list:\n- one\nNext.");
    }
}
