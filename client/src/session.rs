//! One dictation, from `start` to the final text pasted: record at once and
//! buffer, connect and send `start`, wait for `ready` (5 s), stream the
//! buffered then live audio, send `stop` on release, wait for `final`
//! (10 s), paste. Every way it can end prints a state the shell can show,
//! and it always ends in `idle`.
use crate::audio::{self, Source};
use crate::context::{self, Context};
use crate::desktop::Desktop;
use crate::events::{Event, Sink, State, Timings};
use crate::levels::Meter;
use crate::protocol::{ClientMessage, ServerMessage, MAX_CHUNK_BYTES};
use futures_util::{SinkExt, StreamExt};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::{sleep_until, timeout};
use tokio_tungstenite::tungstenite::{self, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

/// A running server answers within milliseconds. One that is started for the
/// connection (systemd socket activation) answers once its process is up,
/// which took 0.15 s when measured; 5 s leaves room for a busy machine.
pub const READY_TIMEOUT: Duration = Duration::from_secs(5);
pub const FINAL_TIMEOUT: Duration = Duration::from_secs(10);
/// After release, how long pw-record may take to flush its last audio.
const DRAIN_TIMEOUT: Duration = Duration::from_millis(300);
/// Reading the focused window must not hold up the dictation.
const WINDOW_TIMEOUT: Duration = Duration::from_millis(300);
const SEND_TIMEOUT: Duration = Duration::from_secs(2);

pub const MIC_FAILED: &str = "The microphone couldn't be started.";
pub const MIC_STOPPED: &str = "The microphone stopped working.";
pub const UNREACHABLE: &str = "Can't reach the server.";
pub const NO_ANSWER: &str = "The server doesn't answer.";
pub const REFUSED: &str = "The server refused the connection.";
pub const INSECURE: &str = "Couldn't make a secure connection to the server.";
pub const LOST: &str = "Lost the connection to the server.";
pub const TOO_SLOW: &str = "The server took too long to answer.";
pub const SERVER_FAILED: &str = "The server couldn't transcribe that.";

pub struct Config {
    pub server: String,
    pub source: Source,
    pub ready_timeout: Duration,
    pub final_timeout: Duration,
}

impl Config {
    pub fn new(server: String, source: Source) -> Self {
        Config { server, source, ready_timeout: READY_TIMEOUT, final_timeout: FINAL_TIMEOUT }
    }
}

/// What the controller tells a running dictation.
#[derive(Debug)]
pub enum Control {
    /// Released; the instant the `stop` command arrived.
    Stop(Instant),
    Cancel,
}

enum Failure {
    Cancelled,
    Plain(String),
}

fn fail(message: &str) -> Failure {
    Failure::Plain(message.to_string())
}

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Run one dictation to its end. Prints `idle` last, whatever happened.
pub async fn run<D: Desktop, S: Sink>(
    config: Arc<Config>,
    desktop: Arc<D>,
    sink: Arc<S>,
    control: mpsc::UnboundedReceiver<Control>,
) {
    match dictate(&config, &*desktop, &*sink, control).await {
        Ok(()) | Err(Failure::Cancelled) => {}
        Err(Failure::Plain(message)) => sink.emit(Event::error(message)),
    }
    sink.emit(Event::state(State::Idle));
}

/// Book-keeping shared by both phases.
struct Take<'a, S: Sink> {
    sink: &'a S,
    source: &'a Source,
    meter: Meter,
    /// When the key was released (or the file ran out).
    released: Option<Instant>,
    recording: bool,
}

impl<S: Sink> Take<'_, S> {
    fn release(&mut self, at: Instant, rec: &mut audio::Recording) {
        if self.released.is_none() {
            self.released = Some(at);
            rec.stop();
            self.sink.emit(Event::state(State::Processing));
        }
    }

    fn levels(&mut self, chunk: &[u8]) {
        for (rms, peak) in self.meter.push(chunk) {
            if self.released.is_none() {
                self.sink.emit(Event::Level { rms, peak });
            }
        }
    }

    /// The source ran out: the end of a file is a release, the microphone
    /// going away before release is a failure.
    fn ended(&mut self, rec: &mut audio::Recording) -> Result<(), Failure> {
        self.recording = false;
        if self.released.is_some() {
            Ok(())
        } else if self.source.ends_as_release() {
            self.release(Instant::now(), rec);
            Ok(())
        } else {
            Err(fail(MIC_STOPPED))
        }
    }

    /// Past the drain deadline: stop waiting for the recorder's last audio.
    fn drained(&mut self, rec: &mut audio::Recording) {
        self.recording = false;
        rec.kill();
    }
}

async fn dictate<D: Desktop, S: Sink>(
    config: &Config,
    desktop: &D,
    sink: &S,
    mut control: mpsc::UnboundedReceiver<Control>,
) -> Result<(), Failure> {
    let started = Instant::now();
    sink.emit(Event::state(State::Connecting));
    let mut rec = audio::start(&config.source).map_err(|e| {
        eprintln!("chirp-client: {e}");
        fail(MIC_FAILED)
    })?;
    let window = timeout(WINDOW_TIMEOUT, desktop.focused_window()).await.ok().flatten();
    let context = context::describe(window.as_ref());
    let kind = context.kind;
    let mut take = Take { sink, source: &config.source, meter: Meter::default(), released: None, recording: true };

    // Phase 1: connecting. Everything recorded meanwhile is kept.
    let mut buffered: Vec<u8> = Vec::new();
    let connecting = connect(&config.server, context);
    tokio::pin!(connecting);
    let ready_by = sleep_until((started + config.ready_timeout).into());
    tokio::pin!(ready_by);
    let mut ws = loop {
        let drain_by = take.released.filter(|_| take.recording).map(|r| r + DRAIN_TIMEOUT);
        tokio::select! {
            biased;
            c = control.recv() => match c {
                Some(Control::Stop(at)) => take.release(at, &mut rec),
                Some(Control::Cancel) | None => return Err(Failure::Cancelled),
            },
            r = &mut connecting => break r?,
            chunk = rec.next(), if take.recording => match chunk {
                Some(chunk) => {
                    take.levels(&chunk);
                    buffered.extend_from_slice(&chunk);
                }
                None => take.ended(&mut rec)?,
            },
            _ = sleep_until(drain_by.unwrap_or(started).into()), if drain_by.is_some() => take.drained(&mut rec),
            _ = &mut ready_by => return Err(fail(NO_ANSWER)),
        }
    };

    // Phase 2: streaming. The buffer first, then live audio.
    if take.released.is_none() {
        sink.emit(Event::state(State::Recording));
    }
    for chunk in buffered.chunks(MAX_CHUNK_BYTES) {
        send(&mut ws, Message::binary(chunk.to_vec())).await?;
    }
    drop(buffered);
    let mut stop_sent = false;
    loop {
        if let (Some(_), false, false) = (take.released, take.recording, stop_sent) {
            send(&mut ws, Message::text(ClientMessage::Stop.to_json())).await?;
            stop_sent = true;
            desktop.prepare_paste();
        }
        let deadline = take.released.map(|r| if stop_sent { r + config.final_timeout } else { r + DRAIN_TIMEOUT });
        tokio::select! {
            biased;
            c = control.recv() => match c {
                Some(Control::Stop(at)) => take.release(at, &mut rec),
                Some(Control::Cancel) | None => {
                    let _ = timeout(Duration::from_millis(200), async {
                        ws.send(Message::text(ClientMessage::Cancel.to_json())).await?;
                        ws.close(None).await
                    }).await;
                    return Err(Failure::Cancelled);
                }
            },
            chunk = rec.next(), if take.recording => match chunk {
                Some(chunk) => {
                    take.levels(&chunk);
                    send(&mut ws, Message::binary(chunk)).await?;
                }
                None => take.ended(&mut rec)?,
            },
            msg = ws.next() => match msg {
                Some(Ok(Message::Text(text))) => match ServerMessage::parse(&text) {
                    Some(ServerMessage::Partial { stable, tentative }) => sink.emit(Event::Partial { stable, tentative }),
                    Some(ServerMessage::Final { text, .. }) => {
                        let release = take.released.unwrap_or_else(Instant::now);
                        drop(rec);
                        return finish(ws, desktop, sink, text, release, window.as_ref(), kind).await;
                    }
                    Some(ServerMessage::Error { message }) => return Err(server_error(message)),
                    Some(ServerMessage::Ready | ServerMessage::Unknown) | None => {}
                },
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return Err(fail(LOST)),
                Some(Ok(_)) => {}
            },
            _ = sleep_until(deadline.unwrap_or(started).into()), if deadline.is_some() => {
                if stop_sent {
                    return Err(fail(TOO_SLOW));
                }
                take.drained(&mut rec);
            }
        }
    }
}

/// The final text is in: close, paste, report.
async fn finish<D: Desktop, S: Sink>(
    mut ws: Ws,
    desktop: &D,
    sink: &S,
    text: String,
    release: Instant,
    window: Option<&context::Window>,
    kind: context::Kind,
) -> Result<(), Failure> {
    let release_to_text = release.elapsed().as_millis() as u64;
    tokio::spawn(async move {
        let _ = timeout(Duration::from_secs(1), ws.close(None)).await;
    });
    let pasted = !text.trim().is_empty() && desktop.paste(&text, window, kind).await;
    let release_to_pasted = pasted.then(|| release.elapsed().as_millis() as u64);
    sink.emit(Event::Final { text, pasted, ms: Timings { release_to_text, release_to_pasted } });
    sink.emit(Event::state(State::Done));
    Ok(())
}

/// Open the connection, send `start`, and wait for `ready`.
async fn connect(url: &str, context: Context) -> Result<Ws, Failure> {
    let (mut ws, _) = tokio_tungstenite::connect_async(url).await.map_err(|e| {
        eprintln!("chirp-client: connecting to the server: {e}");
        match e {
            tungstenite::Error::Http(_) => fail(REFUSED),
            tungstenite::Error::Tls(_) => fail(INSECURE),
            _ => fail(UNREACHABLE),
        }
    })?;
    send(&mut ws, Message::text(ClientMessage::start(context).to_json())).await?;
    loop {
        match ws.next().await {
            Some(Ok(Message::Text(text))) => match ServerMessage::parse(&text) {
                Some(ServerMessage::Ready) => return Ok(ws),
                Some(ServerMessage::Error { message }) => return Err(server_error(message)),
                _ => {}
            },
            Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return Err(fail(LOST)),
            Some(Ok(_)) => {}
        }
    }
}

async fn send(ws: &mut Ws, message: Message) -> Result<(), Failure> {
    match timeout(SEND_TIMEOUT, ws.send(message)).await {
        Ok(Ok(())) => Ok(()),
        _ => Err(fail(LOST)),
    }
}

fn server_error(message: String) -> Failure {
    let message = message.trim();
    eprintln!("chirp-client: server error: {message}");
    if message.is_empty() { fail(SERVER_FAILED) } else { Failure::Plain(message.to_string()) }
}
