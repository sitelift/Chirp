//! One dictation over one WebSocket connection (docs/v2/PROTOCOL.md).
//!
//! Audio is decoded while it arrives: every `partial_interval` the audio so
//! far is decoded again on a blocking thread, never on the network task, and
//! the words two decodes agree on are sent as `stable`. A decode that took
//! longer than half the interval delays the next one, so the recognizer is
//! busy at most half the time. Parakeet is an
//! offline recognizer, so each decode starts from the beginning of the
//! unsettled audio. At `stop` the remaining audio is decoded once more (or
//! the last decode is reused when it already covered every sample), then
//! the app's post-processing and the cleanup step (when configured) run and
//! `final` is sent.
//!
//! Long dictations are cut exactly where the app's final-transcript path
//! cuts them (`asr::recording_chunks`: near a pause within each 90 s window,
//! with a second of overlap). A chunk is decoded once when the audio passes
//! the window and its text is kept; later decodes cover only the tail, and
//! the texts are joined with the app's `asr::merge_transcriptions`. The
//! final text is therefore the same as the app's for the whole recording,
//! and no decode ever covers more than about 90 seconds.
use crate::asr;
use crate::engine::Recognizer;
use crate::memory::{Current, Renew};
use crate::normalizer::Cleaner;
use crate::partial::{words, Partials};
use crate::pipeline;
use crate::protocol::{check_format, pcm_to_f32, ClientMessage, ServerMessage, SAMPLE_RATE};
use axum::extract::ws::{close_code, CloseFrame, Message, WebSocket};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinHandle;
use tokio::time::{sleep_until, timeout};

#[derive(Clone, Debug)]
pub struct Config {
    /// Decode while audio arrives and send `partial` messages. Off: nothing
    /// is decoded before `stop`, except the whole chunks of a long dictation
    /// (those never change, and settling them early keeps `stop` quick).
    pub live: bool,
    /// Time between the starts of two live decodes.
    pub partial_interval: Duration,
    /// How long a new dictation waits for the one before it to finish.
    pub busy_wait: Duration,
    /// Time allowed between connecting and the start message.
    pub start_timeout: Duration,
    /// Longest silence from the client during a dictation.
    pub idle_timeout: Duration,
    /// Longest dictation, in samples.
    pub max_samples: usize,
    /// Largest audio message, in bytes.
    pub max_message_bytes: usize,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            live: true,
            partial_interval: Duration::from_millis(DEFAULT_PARTIAL_INTERVAL_MS),
            busy_wait: Duration::from_secs(3),
            start_timeout: Duration::from_secs(10),
            idle_timeout: Duration::from_secs(30),
            max_samples: 5 * 60 * SAMPLE_RATE as usize,
            // One second of audio; clients send 20 to 60 ms.
            max_message_bytes: 2 * SAMPLE_RATE as usize,
        }
    }
}

/// Measured on an RTX 4080 SUPER (docs/v2/SERVER.md): `stable` compares
/// consecutive decodes, and decodes 150 ms apart agreed on wrong words
/// about three times as often as decodes 300 ms apart, while stop-to-final
/// did not change with the interval.
pub const DEFAULT_PARTIAL_INTERVAL_MS: u64 = 300;

/// What every session shares: the loaded recognizer and the one slot on
/// it, the cleanup step when there is one, and when to rebuild the
/// recognizer to give card memory back (`memory.rs`).
pub struct Shared {
    pub recognizer: Arc<Current>,
    pub slot: Arc<Semaphore>,
    pub config: Config,
    pub cleaner: Option<Arc<Cleaner>>,
    pub renew: Option<Arc<Renew>>,
}

impl Shared {
    pub fn new(recognizer: Arc<dyn Recognizer>, config: Config) -> Self {
        Self::with(Current::new(recognizer), config)
    }

    /// Without a recognizer yet: dictations are accepted at once, and `stop`
    /// waits for the recognizer that `recognizer.set` brings.
    pub fn loading(config: Config) -> Self {
        Self::with(Current::empty(), config)
    }

    fn with(current: Current, config: Config) -> Self {
        Shared {
            recognizer: Arc::new(current),
            slot: Arc::new(Semaphore::new(1)),
            config,
            cleaner: None,
            renew: None,
        }
    }

    pub fn with_cleaner(mut self, cleaner: Option<Arc<Cleaner>>) -> Self {
        self.cleaner = cleaner;
        self
    }

    pub fn with_renew(mut self, renew: Option<Renew>) -> Self {
        self.renew = renew.map(Arc::new);
        self
    }
}

/// How long `stop` waits for a recognizer that is being loaded or rebuilt
/// (it takes about 2 s; longer only when loading fails and is retried).
const RECOGNIZER_WAIT: Duration = Duration::from_secs(30);

/// How a dictation ended without an error.
enum End {
    Final(ServerMessage),
    /// `cancel`: send nothing more.
    Cancelled,
    /// The client went away.
    Gone,
}

/// Run one dictation on an upgraded connection.
pub async fn run(mut socket: WebSocket, shared: Arc<Shared>, peer: String, accepted: Instant) {
    let mut session = Session {
        shared: shared.clone(),
        permit: None,
        job: None,
        transcript: Transcript::default(),
        timing: Timing::new(accepted),
    };
    let end = session.dictate(&mut socket).await;
    let reply = match end {
        Ok(End::Final(message)) => Some(message),
        Ok(End::Cancelled) => None,
        Ok(End::Gone) => None,
        Err(message) => {
            log::info!("dictation error: {message}");
            Some(ServerMessage::error(message))
        }
    };
    let is_final = matches!(reply, Some(ServerMessage::Final { .. }));
    if let Some(reply) = reply {
        let _ = socket.send(Message::Text(reply.to_json().into())).await;
    }
    if is_final {
        session.timing.sent = Some(Instant::now());
        log::info!("timing: {}", session.timing.line(&peer, &session.transcript));
    }
    let _ = socket.send(Message::Close(Some(CloseFrame { code: close_code::NORMAL, reason: "".into() }))).await;
    drop(socket);
    // Free the card only when no decode of this dictation is still running.
    if let Some(job) = session.job.take() {
        let _ = job.await;
    }
    // Still holding the slot, so no other dictation holds the recognizer.
    if let (Some(renew), Some(_)) = (&shared.renew, &session.permit) {
        shared.recognizer.renew_if_needed(renew);
    }
    drop(session.permit.take());
}

struct Session {
    shared: Arc<Shared>,
    permit: Option<OwnedSemaphorePermit>,
    job: Option<JoinHandle<Done>>,
    transcript: Transcript,
    timing: Timing,
}

/// When each step of one dictation happened, for the `timing:` log line.
/// The server's side only: the network adds the client's connection time
/// before `start` and one trip each way for `stop` and `final`.
struct Timing {
    accepted: Instant,
    start: Option<Instant>,
    ready: Option<Instant>,
    first_audio: Option<Instant>,
    last_audio: Option<Instant>,
    stop: Option<Instant>,
    recognized: Option<Instant>,
    cleaned: Option<Instant>,
    sent: Option<Instant>,
}

impl Timing {
    fn new(accepted: Instant) -> Self {
        Timing {
            accepted,
            start: None,
            ready: None,
            first_audio: None,
            last_audio: None,
            stop: None,
            recognized: None,
            cleaned: None,
            sent: None,
        }
    }

    fn line(&self, peer: &str, t: &Transcript) -> String {
        let ms = |a: Option<Instant>, b: Option<Instant>| match (a, b) {
            (Some(a), Some(b)) => format!("{:.0}", b.saturating_duration_since(a).as_secs_f64() * 1000.0),
            _ => "-".into(),
        };
        let at = Some(self.accepted);
        format!(
            "from {peer}, {:.2} s audio | connect→start {} ms, start→ready {} ms, ready→first audio {} ms, \
             audio streamed {} ms, last audio→stop {} ms | stop→recognized {} ms, recognized→cleaned {} ms, \
             cleaned→sent {} ms | stop→sent {} ms",
            t.audio.len() as f64 / SAMPLE_RATE as f64,
            ms(at, self.start),
            ms(self.start, self.ready),
            ms(self.ready, self.first_audio),
            ms(self.first_audio, self.last_audio),
            ms(self.last_audio, self.stop),
            ms(self.stop, self.recognized),
            ms(self.recognized, self.cleaned),
            ms(self.cleaned, self.sent),
            ms(self.stop, self.sent),
        )
    }
}

impl Session {
    async fn dictate(&mut self, socket: &mut WebSocket) -> Result<End, String> {
        let config = self.shared.config.clone();

        // 1. The start message.
        let first = match timeout(config.start_timeout, socket.recv()).await {
            Err(_) => return Err("No start message arrived.".into()),
            Ok(None | Some(Err(_))) => return Ok(End::Gone),
            Ok(Some(Ok(message))) => message,
        };
        self.timing.start = Some(Instant::now());
        let context = match first {
            Message::Text(text) => match serde_json::from_str::<ClientMessage>(&text) {
                Ok(ClientMessage::Start { sample_rate, format, channels, context }) => {
                    check_format(sample_rate, &format, channels)?;
                    context
                }
                _ => return Err("The first message must be a start message.".into()),
            },
            Message::Close(_) => return Ok(End::Gone),
            _ => return Err("Send a start message before any audio.".into()),
        };

        // 2. One dictation at a time on the recognizer.
        match timeout(config.busy_wait, self.shared.slot.clone().acquire_owned()).await {
            Ok(Ok(permit)) => self.permit = Some(permit),
            _ => return Err("Another dictation is in progress.".into()),
        }
        send(socket, &ServerMessage::Ready).await?;
        let began = Instant::now();
        self.timing.ready = Some(began);

        // 3. Audio, with live decodes, until stop or cancel.
        let mut partials = Partials::default();
        let mut next_decode = Instant::now() + config.partial_interval;
        loop {
            let want_decode = self.job.is_none()
                && self.transcript.next_job().is_some_and(|job| config.live || job.settle_next.is_some());
            tokio::select! {
                received = timeout(config.idle_timeout, socket.recv()) => {
                    let message = match received {
                        Err(_) => return Err("No audio or stop arrived for too long.".into()),
                        Ok(None | Some(Err(_))) => return Ok(End::Gone),
                        Ok(Some(Ok(message))) => message,
                    };
                    match message {
                        Message::Binary(bytes) => {
                            let now = Instant::now();
                            self.timing.first_audio.get_or_insert(now);
                            self.timing.last_audio = Some(now);
                            self.transcript.append(&bytes, &config)?
                        }
                        Message::Text(text) => match serde_json::from_str::<ClientMessage>(&text) {
                            Ok(ClientMessage::Stop) => break,
                            Ok(ClientMessage::Cancel) => return Ok(End::Cancelled),
                            Ok(ClientMessage::Start { .. }) => return Err("This dictation has already started.".into()),
                            Err(_) => return Err("Expected audio, stop or cancel.".into()),
                        },
                        Message::Close(_) => return Ok(End::Gone),
                        Message::Ping(_) | Message::Pong(_) => {}
                    }
                }
                done = async { self.job.as_mut().expect("guarded").await }, if self.job.is_some() => {
                    self.job = None;
                    self.transcript.apply(done)?;
                    // Leave the recognizer idle at least as long as it just
                    // worked. Long dictations otherwise decode back to back
                    // (on the processor, past ~10 s of audio), and `stop`
                    // then nearly always waits for a decode in progress.
                    next_decode = next_decode.max(Instant::now() + Duration::from_secs_f64(self.transcript.last_ms / 1000.0));
                    if config.live {
                        if let Some((stable, tentative)) = partials.update(words(&self.transcript.text())) {
                            send(socket, &ServerMessage::Partial { stable, tentative }).await?;
                        }
                    }
                }
                _ = sleep_until(next_decode.into()), if want_decode => {
                    next_decode = Instant::now() + config.partial_interval;
                    // No recognizer while it is being loaded or rebuilt: try again next time.
                    if let (Some(job), Some(recognizer)) = (self.transcript.next_job(), self.shared.recognizer.now()) {
                        self.job = Some(self.spawn(recognizer, job));
                    }
                }
            }
        }

        // 4. Stop: finish decoding everything, then post-process.
        let stopped = Instant::now();
        self.timing.stop = Some(stopped);
        let mut waited_ms = 0.0;
        if let Some(job) = self.job.take() {
            let t = Instant::now();
            self.transcript.apply(job.await)?;
            waited_ms = crate::engine::ms(t);
        }
        let mut final_decodes = 0;
        while let Some(job) = self.transcript.next_job() {
            let recognizer = self.shared.recognizer.wait(RECOGNIZER_WAIT).await?;
            let handle = self.spawn(recognizer, job);
            self.transcript.apply(handle.await)?;
            final_decodes += 1;
        }
        let raw = self.transcript.text();
        let recognition_ms = crate::engine::ms(stopped);
        self.timing.recognized = Some(Instant::now());
        let finished = pipeline::finish(&raw, &context, self.shared.cleaner.as_ref()).await;
        self.timing.cleaned = Some(Instant::now());
        let t = &self.transcript;
        let audio_seconds = t.audio.len() as f64 / SAMPLE_RATE as f64;
        log::info!(
            "dictation: {audio_seconds:.2} s audio over {:.2} s, {} decodes (mean {:.0} ms, longest {:.0} ms); \
             stop to text {recognition_ms:.0} ms (waited {waited_ms:.0} ms for a running decode, {final_decodes} more decodes)",
            began.elapsed().as_secs_f64(),
            t.decodes,
            t.decode_ms / t.decodes.max(1) as f64,
            t.longest_ms,
        );
        Ok(End::Final(ServerMessage::Final {
            text: finished.text,
            audio_seconds: (audio_seconds * 1000.0).round() / 1000.0,
            recognition_ms: recognition_ms.round() as u64,
            cleanup_ms: finished.cleanup_ms,
        }))
    }

    /// Decode on a blocking thread so the connection keeps reading audio.
    fn spawn(&self, recognizer: Arc<dyn Recognizer>, job: Job) -> JoinHandle<Done> {
        let audio = self.transcript.audio[job.start..job.end].to_vec();
        tokio::task::spawn_blocking(move || {
            let start = Instant::now();
            let text = recognizer.decode(&audio);
            Done { job, text, ms: crate::engine::ms(start) }
        })
    }
}

async fn send(socket: &mut WebSocket, message: &ServerMessage) -> Result<(), String> {
    socket.send(Message::Text(message.to_json().into())).await.map_err(|_| "The connection closed.".to_string())
}

/// A decode to run: samples `start..end`. A settling decode covers a whole
/// chunk of a long dictation; after it, the tail starts at `next`.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Job {
    start: usize,
    end: usize,
    settle_next: Option<usize>,
}

struct Done {
    job: Job,
    text: Result<String, String>,
    ms: f64,
}

/// The audio so far and what is known about its text.
#[derive(Default)]
struct Transcript {
    audio: Vec<f32>,
    /// First sample of the audio not yet settled into `settled`.
    start: usize,
    /// Texts of the settled chunks of a long dictation, in order.
    settled: Vec<String>,
    /// The latest decode of the tail: the samples it covered and its text.
    tail: Option<(usize, usize, String)>,
    decodes: usize,
    decode_ms: f64,
    longest_ms: f64,
    last_ms: f64,
}

impl Transcript {
    fn append(&mut self, bytes: &[u8], config: &Config) -> Result<(), String> {
        if bytes.len() % 2 != 0 {
            return Err("Audio messages must hold whole 16-bit samples.".into());
        }
        if bytes.len() > config.max_message_bytes {
            return Err("Audio messages must be at most one second long.".into());
        }
        if self.audio.len() + bytes.len() / 2 > config.max_samples {
            return Err(format!(
                "Dictations are limited to {} minutes of audio.",
                config.max_samples / SAMPLE_RATE as usize / 60
            ));
        }
        pcm_to_f32(bytes, &mut self.audio);
        Ok(())
    }

    /// The decode that would bring the text up to date, if any.
    fn next_job(&self) -> Option<Job> {
        let tail = &self.audio[self.start..];
        if tail.is_empty() {
            return None;
        }
        let chunks = asr::recording_chunks(tail);
        if chunks.len() > 1 {
            // The tail passed the app's chunk window: settle its first chunk
            // exactly where the app's final path would cut it.
            let next = (chunks[1].as_ptr() as usize - tail.as_ptr() as usize) / std::mem::size_of::<f32>();
            return Some(Job { start: self.start, end: self.start + chunks[0].len(), settle_next: Some(self.start + next) });
        }
        let covered = matches!(&self.tail, Some((s, e, _)) if *s == self.start && *e == self.audio.len());
        (!covered).then_some(Job { start: self.start, end: self.audio.len(), settle_next: None })
    }

    fn apply(&mut self, done: Result<Done, tokio::task::JoinError>) -> Result<(), String> {
        let done = done.map_err(|_| "The recognizer stopped unexpectedly.".to_string())?;
        let text = done.text.map_err(|e| {
            log::warn!("decode failed: {e}");
            "Recognition failed.".to_string()
        })?;
        self.decodes += 1;
        self.decode_ms += done.ms;
        self.longest_ms = self.longest_ms.max(done.ms);
        self.last_ms = done.ms;
        let Job { start, end, settle_next } = done.job;
        log::debug!(
            "decode {} {:.2} s ({:.2}..{:.2} s) in {:.0} ms",
            if settle_next.is_some() { "chunk" } else { "tail" },
            (end - start) as f64 / SAMPLE_RATE as f64,
            start as f64 / SAMPLE_RATE as f64,
            end as f64 / SAMPLE_RATE as f64,
            done.ms
        );
        if start != self.start {
            return Ok(()); // Superseded by a settled chunk; cannot happen with one job at a time.
        }
        match settle_next {
            Some(next) => {
                self.settled.push(text);
                self.start = next;
                self.tail = None;
            }
            None => self.tail = Some((start, end, text)),
        }
        Ok(())
    }

    /// The recognizer's words for the audio decoded so far.
    fn text(&self) -> String {
        let mut parts = self.settled.clone();
        if let Some((_, _, text)) = &self.tail {
            parts.push(text.clone());
        }
        asr::merge_transcriptions(parts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn transcript(seconds: usize) -> Transcript {
        let mut t = Transcript::default();
        t.audio = (0..seconds * 16000).map(|i| ((i % 400) as f32 / 400.0) - 0.5).collect();
        t
    }

    fn done(job: Job, text: &str) -> Result<Done, tokio::task::JoinError> {
        Ok(Done { job, text: Ok(text.into()), ms: 1.0 })
    }

    #[test]
    fn short_audio_is_one_tail_decode_and_is_reused_when_current() {
        let mut t = transcript(10);
        let job = t.next_job().unwrap();
        assert_eq!(job, Job { start: 0, end: 160_000, settle_next: None });
        t.apply(done(job, "hello there")).unwrap();
        assert_eq!(t.next_job(), None, "the last decode covers every sample");
        t.audio.extend([0.0; 320]);
        assert_eq!(t.next_job(), Some(Job { start: 0, end: 160_320, settle_next: None }));
    }

    #[test]
    fn long_audio_settles_chunks_where_the_app_cuts_them() {
        let mut t = transcript(200);
        let app_chunks: Vec<(usize, usize)> = asr::recording_chunks(&t.audio)
            .iter()
            .map(|c| ((c.as_ptr() as usize - t.audio.as_ptr() as usize) / 4, c.len()))
            .collect();
        assert!(app_chunks.len() >= 3);
        let mut texts = Vec::new();
        for (i, &(start, len)) in app_chunks.iter().enumerate() {
            let job = t.next_job().unwrap();
            assert_eq!((job.start, job.end), (start, start + len));
            let text = format!("chunk{i} end{i}");
            t.apply(done(job, &text)).unwrap();
            texts.push(text);
        }
        assert_eq!(t.next_job(), None);
        assert_eq!(t.text(), asr::merge_transcriptions(texts));
    }

    #[test]
    fn bad_audio_messages_are_refused() {
        let config = Config { max_samples: 16000, ..Config::default() };
        let mut t = Transcript::default();
        assert!(t.append(&[0; 3], &config).is_err());
        assert!(t.append(&vec![0; 32002], &config).is_err());
        t.append(&vec![0; 32000], &config).unwrap();
        assert!(t.append(&[0; 2], &config).unwrap_err().contains("limited"));
    }
}
