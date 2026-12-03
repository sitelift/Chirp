//! The long-running `run` loop: reads `start` / `stop` / `cancel` / `quit`
//! lines from the shell and runs at most one dictation at a time. A failed
//! dictation never ends the process; `quit` or the end of input does.
use crate::desktop::Desktop;
use crate::events::{Event, Sink, State};
use crate::session::{self, Config, Control};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

/// How long a cancelled dictation gets to tell the server before it is cut off.
const CANCEL_GRACE: Duration = Duration::from_millis(300);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Start,
    Stop,
    Cancel,
    Quit,
}

impl Command {
    pub fn parse(line: &str) -> Option<Self> {
        match line.trim() {
            "start" => Some(Command::Start),
            "stop" => Some(Command::Stop),
            "cancel" => Some(Command::Cancel),
            "quit" => Some(Command::Quit),
            _ => None,
        }
    }
}

struct Running {
    control: mpsc::UnboundedSender<Control>,
    task: JoinHandle<()>,
}

/// Prints `idle`, then serves commands until `quit` or the channel closes.
pub async fn run<D: Desktop, S: Sink>(
    config: Arc<Config>,
    desktop: Arc<D>,
    sink: Arc<S>,
    mut commands: mpsc::Receiver<Command>,
) {
    sink.emit(Event::state(State::Idle));
    let mut current: Option<Running> = None;
    while let Some(command) = commands.recv().await {
        if current.as_ref().is_some_and(|r| r.task.is_finished()) {
            current = None;
        }
        match command {
            Command::Start => {
                if current.is_none() {
                    let (control, rx) = mpsc::unbounded_channel();
                    let task = tokio::spawn(session::run(config.clone(), desktop.clone(), sink.clone(), rx));
                    current = Some(Running { control, task });
                }
            }
            Command::Stop => {
                if let Some(r) = &current {
                    let _ = r.control.send(Control::Stop(Instant::now()));
                }
            }
            Command::Cancel => {
                if let Some(r) = current.take() {
                    cancel(r, &*sink).await;
                }
            }
            Command::Quit => break,
        }
    }
    if let Some(r) = current.take() {
        cancel(r, &*sink).await;
    }
    desktop.settle().await;
}

async fn cancel<S: Sink>(mut running: Running, sink: &S) {
    let _ = running.control.send(Control::Cancel);
    if tokio::time::timeout(CANCEL_GRACE, &mut running.task).await.is_err() {
        // Stuck on the network: cut it off and say so ourselves.
        running.task.abort();
        sink.emit(Event::state(State::Idle));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_commands() {
        assert_eq!(Command::parse("start\n"), Some(Command::Start));
        assert_eq!(Command::parse(" stop "), Some(Command::Stop));
        assert_eq!(Command::parse("cancel"), Some(Command::Cancel));
        assert_eq!(Command::parse("quit"), Some(Command::Quit));
        assert_eq!(Command::parse("START"), None);
        assert_eq!(Command::parse(""), None);
    }
}
