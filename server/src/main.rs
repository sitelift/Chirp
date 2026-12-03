//! chirp-server: the command line. See docs/v2/SERVER.md.
use chirp_server::engine::{self, LoadOptions};
use chirp_server::server::{self, AppState};
use chirp_server::session::{self, Shared};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

const DEFAULT_LISTEN: &str = "127.0.0.1:8765";

const USAGE: &str = "usage:
  chirp-server serve [--listen ADDR:PORT] [--token-file PATH] [MODEL OPTIONS]
                     [--partial-interval-ms N]  (default 300; shorter makes
                     more stable words wrong, see docs/v2/SERVER.md)
  chirp-server transcribe <file.wav> [MODEL OPTIONS]
  chirp-server download-model [--models DIR] fp32|cpu

serve       Dictation over WebSocket at ws://ADDR:PORT/dictate (docs/v2/PROTOCOL.md).
            Listens on 127.0.0.1:8765 by default. Any address other than a
            loopback one needs --token-file: clients then send the file's token
            as `Authorization: Bearer <token>`. No TLS: put a reverse proxy in front.
transcribe  Print the text of a 16 kHz WAV file, as `final` would have it.
download-model
            Fetch and hash-check a model: fp32 (graphics card) or cpu (int8).

MODEL OPTIONS
  --provider auto|cuda|cpu  auto (default): the graphics card if CUDA loads, else the processor
  --models DIR              models root, laid out like the app's (default: $CHIRP_MODELS_DIR,
                            else $XDG_CONFIG_HOME/com.chirp.app/models)
  --model-dir DIR           one model directory instead of the one under --models

Log detail: RUST_LOG=chirp_server=debug shows every decode.";

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info,chirp_server::asr=warn"))
        .format_target(false)
        .init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("serve") => cmd_serve(args[1..].to_vec()),
        Some("transcribe") => cmd_transcribe(args[1..].to_vec()),
        Some("download-model") => cmd_download(args[1..].to_vec()),
        Some("-h" | "--help" | "help") => {
            println!("{USAGE}");
            Ok(())
        }
        _ => Err(USAGE.to_string()),
    };
    if let Err(e) = result {
        eprintln!("chirp-server: {e}");
        std::process::exit(2);
    }
}

/// `--name value` from the arguments, removing both.
fn take_option(args: &mut Vec<String>, name: &str) -> Result<Option<String>, String> {
    let Some(i) = args.iter().position(|a| a == name) else { return Ok(None) };
    if i + 1 >= args.len() {
        return Err(format!("{name} needs a value\n\n{USAGE}"));
    }
    let value = args.remove(i + 1);
    args.remove(i);
    Ok(Some(value))
}

fn models_root(args: &mut Vec<String>) -> Result<PathBuf, String> {
    Ok(take_option(args, "--models")?.map(PathBuf::from).unwrap_or_else(engine::default_models))
}

fn load_options(args: &mut Vec<String>) -> Result<LoadOptions, String> {
    Ok(LoadOptions {
        provider: take_option(args, "--provider")?.as_deref().unwrap_or("auto").parse()?,
        models: models_root(args)?,
        model_dir: take_option(args, "--model-dir")?.map(PathBuf::from),
    })
}

fn no_more(args: &[String]) -> Result<(), String> {
    match args.first() {
        Some(extra) => Err(format!("unexpected argument {extra}\n\n{USAGE}")),
        None => Ok(()),
    }
}

fn cmd_serve(mut args: Vec<String>) -> Result<(), String> {
    let listen = take_option(&mut args, "--listen")?.unwrap_or_else(|| DEFAULT_LISTEN.into());
    let token_file = take_option(&mut args, "--token-file")?.map(PathBuf::from);
    let interval = take_option(&mut args, "--partial-interval-ms")?
        .map(|v| v.parse::<u64>().map_err(|_| format!("--partial-interval-ms {v}: not a number")))
        .transpose()?;
    let opts = load_options(&mut args)?;
    no_more(&args)?;

    let addr: SocketAddr = listen.parse().map_err(|e| format!("--listen {listen}: {e}"))?;
    let token = server::check_listen(&addr, token_file.as_deref())?;
    // Bind before loading so a taken port fails at once.
    let listener = std::net::TcpListener::bind(addr).map_err(|e| format!("listen on {addr}: {e}"))?;
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;

    let loaded = engine::load(&opts)?;
    log::info!("{}", loaded.describe());
    chirp_server::pipeline::warm_up();
    let mut config = session::Config::default();
    if let Some(ms) = interval {
        config.partial_interval = Duration::from_millis(ms.max(50));
    }
    log::info!(
        "listening on ws://{addr}/dictate ({}), live decode every {} ms",
        if token.is_some() { "token required" } else { "loopback, no token" },
        config.partial_interval.as_millis()
    );
    let state = Arc::new(AppState {
        shared: Arc::new(Shared::new(Arc::new(loaded.recognizer), config)),
        token,
    });

    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().map_err(|e| e.to_string())?;
    runtime.block_on(async move {
        use axum::serve::ListenerExt;
        // Send each message at once: partials and final are small, and Nagle's
        // algorithm can hold one back until the previous one is acknowledged.
        let listener = tokio::net::TcpListener::from_std(listener)
            .map_err(|e| e.to_string())?
            .tap_io(|tcp| {
                let _ = tcp.set_nodelay(true);
            });
        axum::serve(listener, server::router(state))
            .with_graceful_shutdown(shutdown())
            .await
            .map_err(|e| e.to_string())
    })?;
    log::info!("stopped");
    Ok(())
}

/// Ctrl-C or SIGTERM (`podman stop`, systemd).
async fn shutdown() {
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("SIGTERM handler");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
}

fn cmd_transcribe(mut args: Vec<String>) -> Result<(), String> {
    let opts = load_options(&mut args)?;
    let [file] = args.as_slice() else { return Err(USAGE.to_string()) };
    let loaded = engine::load(&opts)?;
    eprintln!("{}", loaded.describe());
    let audio = engine::read_wav(file.as_ref())?;
    let start = Instant::now();
    let text = chirp_server::transcribe_recording(&loaded.recognizer, &audio)?;
    println!("{text}");
    eprintln!("audio {:.2} s, recognition {:.0} ms", audio.len() as f64 / 16000.0, engine::ms(start));
    Ok(())
}

fn cmd_download(mut args: Vec<String>) -> Result<(), String> {
    let models = models_root(&mut args)?;
    let [group] = args.as_slice() else { return Err(USAGE.to_string()) };
    chirp_server::download::download_model(&models, group).map(|_| ())
}
