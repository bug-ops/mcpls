//! Request validation in front of `rmcp`'s HTTP service, covering what it
//! does not check (#1010).
//!
//! `rmcp` reads the first `Host` and `Origin` field and ignores the authority
//! of an absolute-form target, and answers `202` to a `DELETE` of a session
//! that does not exist.

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{HeaderName, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse as _, Response};
use rmcp::transport::streamable_http_server::session::{SessionId, SessionManager as _};

use super::allowlist::AllowedHost;
use super::session_manager::CappedSessionManager;

const SESSION_ID_HEADER: HeaderName = HeaderName::from_static("mcp-session-id");

/// What [`filter_request`] checks requests against.
#[derive(Clone)]
pub(super) struct RequestFilter {
    pub(super) allowed_hosts: Arc<[AllowedHost]>,
    pub(super) sessions: Arc<CappedSessionManager>,
}

/// Rejects a request with a repeated `Host` or `Origin` (RFC 9112 §3.2) with
/// `400`, one whose absolute-form target names a host outside the allowlist
/// with `403`, and answers `404` to a `DELETE` of an unknown session.
///
/// An absolute-form authority replaces `Host` (RFC 9112 §3.2.2), so it passes
/// the same allowlist; `rmcp` still checks `Host` itself.
pub(super) async fn filter_request(
    State(filter): State<RequestFilter>,
    request: Request,
    next: Next,
) -> Response {
    let headers = request.headers();
    if [header::HOST, header::ORIGIN]
        .iter()
        .any(|name| headers.get_all(name).iter().nth(1).is_some())
    {
        tracing::warn!("rejected request with a repeated Host or Origin header");
        return (
            StatusCode::BAD_REQUEST,
            "Bad Request: repeated Host or Origin header",
        )
            .into_response();
    }
    if let Some(authority) = request.uri().authority()
        && !filter
            .allowed_hosts
            .iter()
            .any(|host| host.admits(authority))
    {
        tracing::warn!(%authority, "rejected request with a disallowed target authority");
        return (
            StatusCode::FORBIDDEN,
            "Forbidden: target authority is not allowed",
        )
            .into_response();
    }
    let unknown_delete = match deleted_session(&request) {
        Some(id) => matches!(filter.sessions.has_session(&id).await, Ok(false)),
        None => false,
    };
    let response = next.run(request).await;
    // Only a success is replaced, so `rmcp`'s own rejections keep their status.
    if unknown_delete && response.status().is_success() {
        return (StatusCode::NOT_FOUND, "Not Found: Session not found").into_response();
    }
    response
}

/// The session a `DELETE` names.
fn deleted_session(request: &Request) -> Option<SessionId> {
    if request.method() != Method::DELETE {
        return None;
    }
    let id = request.headers().get(SESSION_ID_HEADER)?.to_str().ok()?;
    Some(SessionId::from(id))
}
