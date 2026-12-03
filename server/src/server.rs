//! The HTTP side: one route, `/dictate`, upgraded to a WebSocket after the
//! token check.
use crate::session::{self, Shared};
use axum::extract::{State, WebSocketUpgrade};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub struct AppState {
    pub shared: Arc<Shared>,
    /// When set, every connection must send `Authorization: Bearer <token>`.
    pub token: Option<String>,
    pub activity: Arc<Activity>,
}

/// The connections open now and when the last one closed, for
/// `--exit-idle-s`.
pub struct Activity {
    open: AtomicUsize,
    last: Mutex<Instant>,
}

impl Default for Activity {
    fn default() -> Self {
        Activity { open: AtomicUsize::new(0), last: Mutex::new(Instant::now()) }
    }
}

impl Activity {
    /// Count a connection until the returned guard is dropped.
    pub fn enter(self: &Arc<Self>) -> Open {
        self.open.fetch_add(1, Ordering::SeqCst);
        Open(self.clone())
    }

    pub fn busy(&self) -> bool {
        self.open.load(Ordering::SeqCst) > 0
    }

    /// How long no connection has been open (since the start, before the
    /// first one); zero while one is.
    pub fn idle_for(&self) -> Duration {
        if self.busy() {
            return Duration::ZERO;
        }
        self.last.lock().unwrap_or_else(|e| e.into_inner()).elapsed()
    }
}

/// One open connection.
pub struct Open(Arc<Activity>);

impl Drop for Open {
    fn drop(&mut self) {
        *self.0.last.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
        self.0.open.fetch_sub(1, Ordering::SeqCst);
    }
}

pub fn router(state: Arc<AppState>) -> Router {
    Router::new().route("/dictate", get(dictate)).with_state(state)
}

async fn dictate(State(state): State<Arc<AppState>>, headers: HeaderMap, upgrade: WebSocketUpgrade) -> Response {
    let accepted = Instant::now();
    let open = state.activity.enter();
    // Who is dictating, for the timing log: the proxy in front names the client.
    let peer = headers
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.split(',').next().unwrap_or(v).trim().to_string())
        .unwrap_or_else(|| "direct".into());
    if let Some(token) = &state.token {
        if !authorized(&headers, token) {
            return (StatusCode::UNAUTHORIZED, "Missing or wrong token.\n").into_response();
        }
    }
    let shared = state.shared.clone();
    // Frames up to twice the largest accepted audio message, so an oversized
    // one gets the protocol's error rather than a dropped connection.
    let max = shared.config.max_message_bytes * 2;
    upgrade.max_message_size(max).max_frame_size(max).on_upgrade(move |socket| async move {
        let _open = open;
        session::run(socket, shared, peer, accepted).await
    })
}

fn authorized(headers: &HeaderMap, token: &str) -> bool {
    let Some(value) = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) else { return false };
    let Some(given) = value.strip_prefix("Bearer ") else { return false };
    constant_time_eq(given.trim().as_bytes(), token.as_bytes())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// The listening socket systemd passed in, if this process was started by
/// socket activation: `LISTEN_PID` names this process and `LISTEN_FDS` is 1.
/// systemd then keeps the port open while the server is not running and
/// starts it for the first connection, which waits in the socket.
pub fn inherited_listener() -> Result<Option<std::net::TcpListener>, String> {
    let var = |name: &str| std::env::var(name).ok().and_then(|v| v.parse::<u32>().ok());
    if var("LISTEN_PID") != Some(std::process::id()) {
        return Ok(None);
    }
    match var("LISTEN_FDS") {
        None | Some(0) => return Ok(None),
        Some(1) => {}
        Some(n) => return Err(format!("systemd passed {n} sockets; chirp-server takes one")),
    }
    use std::os::fd::FromRawFd;
    // SAFETY: systemd's protocol (sd_listen_fds): with LISTEN_PID ours, the
    // passed sockets start at file descriptor 3, are open, and are ours.
    let listener = unsafe { std::net::TcpListener::from_raw_fd(3) };
    listener.local_addr().map_err(|e| format!("the socket systemd passed is not a TCP socket: {e}"))?;
    Ok(Some(listener))
}

/// The listen rule: loopback needs nothing; any other address needs a token.
pub fn check_listen(addr: &SocketAddr, token_file: Option<&Path>) -> Result<Option<String>, String> {
    let token = token_file.map(read_token).transpose()?;
    if token.is_none() && !addr.ip().is_loopback() {
        return Err(format!(
            "--listen {addr} is reachable from other machines; give --token-file <path> so that only clients with the token can connect"
        ));
    }
    Ok(token)
}

/// The token: the file's contents without surrounding whitespace, at least 16 characters.
pub fn read_token(path: &Path) -> Result<String, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("--token-file {}: {e}", path.display()))?;
    let token = text.trim().to_string();
    if token.len() < 16 || token.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(format!(
            "--token-file {}: the token must be one line of at least 16 characters without spaces",
            path.display()
        ));
    }
    Ok(token)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_needs_no_token_but_other_addresses_do() {
        assert_eq!(check_listen(&"127.0.0.1:1".parse().unwrap(), None), Ok(None));
        assert_eq!(check_listen(&"[::1]:1".parse().unwrap(), None), Ok(None));
        assert!(check_listen(&"0.0.0.0:1".parse().unwrap(), None).is_err());
        assert!(check_listen(&"192.0.2.1:1".parse().unwrap(), None).is_err());
    }

    #[test]
    fn bearer_header_must_match_exactly() {
        let mut h = HeaderMap::new();
        assert!(!authorized(&h, "secret-secret-secret"));
        h.insert(header::AUTHORIZATION, "Bearer secret-secret-secret".parse().unwrap());
        assert!(authorized(&h, "secret-secret-secret"));
        assert!(!authorized(&h, "secret-secret-secreT"));
        assert!(!authorized(&h, "secret-secret-secret-"));
        h.insert(header::AUTHORIZATION, "Basic secret-secret-secret".parse().unwrap());
        assert!(!authorized(&h, "secret-secret-secret"));
    }
}
