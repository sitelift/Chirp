//! The `chirp-client` command: argument parsing and the stdin/stdout loop.
use chirp_client::audio::{self, Source};
use chirp_client::controller::{self, Command};
use chirp_client::desktop::Hyprland;
use chirp_client::events::Stdout;
use chirp_client::session::Config;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc;

const USAGE: &str = "\
chirp-client: dictation client for a Chirp server.

Usage:
  chirp-client run --server <ws://host:port/path> [--file <wav>] [--no-paste]

Reads commands on standard input, one per line: start, stop, cancel, quit.
Prints one JSON event per line on standard output.

Options:
  --server <url>   The server's dictation endpoint (ws:// or wss://).
  --file <wav>     Play this WAV at real-time speed instead of recording the
                   microphone. Its end counts as the stop.
  --no-paste       Don't touch the clipboard or paste; the text is only
                   printed in the final event.
  -h, --help       Show this help.
  -V, --version    Show the version.
";

struct Args {
    server: String,
    file: Option<PathBuf>,
    paste: bool,
}

fn parse_args() -> Result<Args, String> {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("run") => {}
        Some("-h" | "--help") => {
            print!("{USAGE}");
            std::process::exit(0);
        }
        Some("-V" | "--version") => {
            println!("chirp-client {}", env!("CARGO_PKG_VERSION"));
            std::process::exit(0);
        }
        Some(other) => return Err(format!("unknown command '{other}'")),
        None => return Err("missing command".into()),
    }
    let (mut server, mut file, mut paste) = (None, None, true);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--server" => server = Some(args.next().ok_or("--server needs a URL")?),
            "--file" => file = Some(PathBuf::from(args.next().ok_or("--file needs a path")?)),
            "--no-paste" => paste = false,
            "-h" | "--help" => {
                print!("{USAGE}");
                std::process::exit(0);
            }
            other => return Err(format!("unknown option '{other}'")),
        }
    }
    let server = server.ok_or("--server is required")?;
    if !(server.starts_with("ws://") || server.starts_with("wss://")) {
        return Err(format!("--server must be a ws:// or wss:// URL, not '{server}'"));
    }
    Ok(Args { server, file, paste })
}

fn main() {
    let args = parse_args().unwrap_or_else(|e| {
        eprintln!("chirp-client: {e}\n\n{USAGE}");
        std::process::exit(2);
    });
    let source = match &args.file {
        Some(path) => Source::File(Arc::new(audio::load_wav(path).unwrap_or_else(|e| {
            eprintln!("chirp-client: {e}");
            std::process::exit(2);
        }))),
        None => Source::Microphone,
    };
    let _ = rustls::crypto::ring::default_provider().install_default();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    runtime.block_on(async {
        let (tx, rx) = mpsc::channel(32);
        tokio::spawn(async move {
            let mut lines = BufReader::new(tokio::io::stdin()).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                match Command::parse(&line) {
                    Some(command) => {
                        if tx.send(command).await.is_err() {
                            return;
                        }
                    }
                    None if line.trim().is_empty() => {}
                    None => eprintln!("chirp-client: unknown command '{}'", line.trim()),
                }
            }
            // End of input: same as quit.
            let _ = tx.send(Command::Quit).await;
        });
        let config = Arc::new(Config::new(args.server, source));
        controller::run(config, Arc::new(Hyprland::new(args.paste)), Arc::new(Stdout), rx).await;
    });
    // The stdin reader may still be blocked in a read; don't wait for it.
    runtime.shutdown_background();
}
