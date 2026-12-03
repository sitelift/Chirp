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
use std::sync::Arc;

pub struct AppState {
    pub shared: Arc<Shared>,
    /// When set, every connection must send `Authorization: Bearer <token>`.
    pub token: Option<String>,
}

pub fn router(state: Arc<AppState>) -> Router {
    Router::new().route("/dictate", get(dictate)).with_state(state)
}

async fn dictate(State(state): State<Arc<AppState>>, headers: HeaderMap, upgrade: WebSocketUpgrade) -> Response {
    if let Some(token) = &state.token {
        if !authorized(&headers, token) {
            return (StatusCode::UNAUTHORIZED, "Missing or wrong token.\n").into_response();
        }
    }
    let shared = state.shared.clone();
    // Frames up to twice the largest accepted audio message, so an oversized
    // one gets the protocol's error rather than a dropped connection.
    let max = shared.config.max_message_bytes * 2;
    upgrade.max_message_size(max).max_frame_size(max).on_upgrade(move |socket| session::run(socket, shared))
}

fn authorized(headers: &HeaderMap, token: &str) -> bool {
    let Some(value) = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) else { return false };
    let Some(given) = value.strip_prefix("Bearer ") else { return false };
    constant_time_eq(given.trim().as_bytes(), token.as_bytes())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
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
