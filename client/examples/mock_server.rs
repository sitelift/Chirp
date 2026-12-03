//! A stand-in Chirp server for trying the client without a GPU machine:
//! speaks the protocol, recognises nothing, answers with a fixed text.
//!
//!   cargo run --example mock_server -- [--listen 127.0.0.1:8765] [--text "..."] [--delay-ms N]
#[path = "../tests/support/mock.rs"]
mod mock;

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let mut behavior = mock::Behavior { text: "This is a test from the mock server.".into(), ..Default::default() };
    let mut listen = "127.0.0.1:8765".to_string();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let value = args.next().unwrap_or_else(|| panic!("{arg} needs a value"));
        match arg.as_str() {
            "--listen" => listen = value,
            "--text" => behavior.text = value,
            "--delay-ms" => behavior.final_delay = std::time::Duration::from_millis(value.parse().expect("--delay-ms")),
            other => panic!("unknown option {other}"),
        }
    }
    behavior.partial = true;
    let server = mock::spawn(&listen, behavior).await;
    eprintln!("mock server: {}", server.url);
    std::future::pending::<()>().await;
}
