//! chirp-server: the command line. See docs/v2/SERVER.md.
use chirp_server::engine::{self, LoadOptions, Requested};
use chirp_server::memory::{self, Renew};
use chirp_server::normalizer::{self, Cleaner};
use chirp_server::protocol::{Context, Kind};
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
                     [--rebuild-above-mb N]  (default 4096; 0: never)
                     [CLEANUP OPTIONS]
  chirp-server transcribe <file.wav> [MODEL OPTIONS]
  chirp-server download-model [--models DIR] fp32|cpu
  chirp-server clean --cleanup-url URL [--kind KIND] [--app CLASS] [CLEANUP OPTIONS]

serve       Dictation over WebSocket at ws://ADDR:PORT/dictate (docs/v2/PROTOCOL.md).
            Listens on 127.0.0.1:8765 by default. Any address other than a
            loopback one needs --token-file: clients then send the file's token
            as `Authorization: Bearer <token>`. No TLS: put a reverse proxy in front.
            On the graphics card, a dictation that leaves the recognizer holding more
            than --rebuild-above-mb of card memory makes the server rebuild it in the
            background, which gives the memory back (docs/v2/SERVER.md).
transcribe  Print the text of a 16 kHz WAV file, as `final` would have it.
download-model
            Fetch and hash-check a model: fp32 (graphics card) or cpu (int8).
clean       Run the cleanup step on each line of standard input, as `final`
            would for a dictation into KIND (terminal, chat, email, code, other;
            default other), and print the decision, the time and the text.

MODEL OPTIONS
  --provider auto|cuda|cpu  auto (default): the graphics card if CUDA loads, else the processor
  --models DIR              models root, laid out like the app's (default: $CHIRP_MODELS_DIR,
                            else $XDG_CONFIG_HOME/com.chirp.app/models)
  --model-dir DIR           one model directory instead of the one under --models

CLEANUP OPTIONS (English only; without --cleanup-url there is no cleanup)
  --cleanup-url URL         an OpenAI-compatible server running S1-mini by Superwhisper,
                            such as llama.cpp's llama-server: http://127.0.0.1:8770
  --cleanup-deadline-ms N   send the uncleaned text when cleanup takes longer (default 400)
  --cleanup-model NAME      the model name sent in requests (default s1-mini;
                            llama-server ignores it)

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
        Some("clean") => cmd_clean(args[1..].to_vec()),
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

fn cleaner(args: &mut Vec<String>) -> Result<Option<Arc<Cleaner>>, String> {
    let deadline = take_option(args, "--cleanup-deadline-ms")?
        .map(|v| v.parse::<u64>().map_err(|_| format!("--cleanup-deadline-ms {v}: not a number")))
        .transpose()?
        .unwrap_or(normalizer::DEFAULT_DEADLINE_MS);
    let model = take_option(args, "--cleanup-model")?.unwrap_or_else(|| "s1-mini".into());
    let Some(url) = take_option(args, "--cleanup-url")? else { return Ok(None) };
    Ok(Some(Arc::new(Cleaner::new(&url, &model, Duration::from_millis(deadline))?)))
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
    let rebuild_above = take_option(&mut args, "--rebuild-above-mb")?
        .map(|v| v.parse::<u64>().map_err(|_| format!("--rebuild-above-mb {v}: not a number")))
        .transpose()?
        .unwrap_or(memory::DEFAULT_REBUILD_ABOVE_MB);
    let opts = load_options(&mut args)?;
    let cleaner = cleaner(&mut args)?;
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
    if let Some(cleaner) = &cleaner {
        cleaner.warm_up();
    }
    let renew = (loaded.provider == "cuda" && rebuild_above > 0).then(|| {
        let opts = LoadOptions { provider: Requested::Cuda, models: opts.models.clone(), model_dir: Some(loaded.dir.clone()) };
        if let Some(used) = memory::card_memory() {
            log::info!("card memory: {} MB; the recognizer is rebuilt after a dictation that leaves more than {rebuild_above} MB", used >> 20);
        }
        Renew {
            above_bytes: rebuild_above << 20,
            build: Box::new(move || {
                let loaded = engine::load(&opts)?;
                log::info!("{}", loaded.describe());
                Ok(Arc::new(loaded.recognizer) as Arc<dyn engine::Recognizer>)
            }),
            probe: Box::new(memory::card_memory),
        }
    });
    let state = Arc::new(AppState {
        shared: Arc::new(Shared::new(Arc::new(loaded.recognizer), config).with_cleaner(cleaner).with_renew(renew)),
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

fn cmd_clean(mut args: Vec<String>) -> Result<(), String> {
    let kind = take_option(&mut args, "--kind")?.unwrap_or_else(|| "other".into());
    let kind: Kind = serde_json::from_value(serde_json::Value::String(kind)).map_err(|e| e.to_string())?;
    let app = take_option(&mut args, "--app")?.unwrap_or_default();
    let cleaner = cleaner(&mut args)?.ok_or("clean needs --cleanup-url")?;
    no_more(&args)?;
    let context = Context { app, title: String::new(), kind };
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().map_err(|e| e.to_string())?;
    for line in std::io::stdin().lines() {
        let raw = line.map_err(|e| e.to_string())?;
        if raw.trim().is_empty() {
            continue;
        }
        let text = chirp_server::pipeline::spoken(&raw);
        let decision = normalizer::decide(&text, &context);
        let outcome = runtime.block_on(cleaner.finish(&text, &context));
        println!("in:  {text}\nout: {}\n     {decision:?}, {} ms\n", outcome.text, outcome.cleanup_ms);
    }
    Ok(())
}
