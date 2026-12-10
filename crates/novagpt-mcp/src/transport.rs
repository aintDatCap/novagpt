//! MCP transport composition, authentication and graceful shutdown.
use crate::{AuditTrail, NovaExtras, NovaMcp};
use axum::{
    Router,
    extract::{Request, State},
    http::{StatusCode, header::AUTHORIZATION},
    middleware::{self, Next},
    response::{IntoResponse, Response},
};
use novagpt_core::WorkspaceRegistry;
use rmcp::{
    ServiceExt,
    transport::{
        stdio,
        streamable_http_server::{
            StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
        },
    },
};
use std::{future::Future, net::SocketAddr, sync::Arc};
use subtle::ConstantTimeEq;

pub async fn run_stdio(workspaces: WorkspaceRegistry) -> Result<(), Box<dyn std::error::Error>> {
    run_stdio_with(workspaces, NovaExtras::default()).await
}

pub async fn run_stdio_with(
    workspaces: WorkspaceRegistry,
    extras: NovaExtras,
) -> Result<(), Box<dyn std::error::Error>> {
    let audit = extras.audit.clone();
    let service = NovaMcp::with_extras(workspaces, extras)
        .serve(stdio())
        .await?;
    let outcome = service.waiting().await;
    audit.flush().await;
    outcome?;
    Ok(())
}

/// HTTP audit records only bounded static classifiers, never request URI,
/// headers, identities, secrets, session IDs, bodies or remote IP addresses.
#[derive(Clone)]
struct HttpAuthState {
    token: Arc<String>,
    audit: AuditTrail,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AuthResult {
    Query,
    Bearer,
    Missing,
    InvalidQuery,
    InvalidBearer,
    DuplicateQuery,
    Conflicting,
    QueryTooLong,
}

impl AuthResult {
    fn event(self) -> &'static str {
        match self {
            Self::Query => "http_auth_query_ok",
            Self::Bearer => "http_auth_bearer_ok",
            Self::Missing => "http_auth_missing",
            Self::InvalidQuery => "http_auth_query_invalid",
            Self::InvalidBearer => "http_auth_bearer_invalid",
            Self::DuplicateQuery => "http_auth_query_duplicate",
            Self::Conflicting => "http_auth_conflicting",
            Self::QueryTooLong => "http_auth_query_too_long",
        }
    }
    fn accepted(self) -> bool {
        matches!(self, Self::Query | Self::Bearer)
    }
}

fn authorize_reason(token: &str, request: &Request) -> AuthResult {
    let supplied_header = request.headers().get(AUTHORIZATION);
    let expected = format!("Bearer {token}");
    let header_ok = supplied_header
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.as_bytes().ct_eq(expected.as_bytes()).unwrap_u8() == 1);
    let query = request.uri().query().unwrap_or("");
    if query.len() > 2048 {
        return AuthResult::QueryTooLong;
    }
    let mut query_present = false;
    let mut query_valid = false;
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        if key == "novagpt_token" {
            if query_present {
                return AuthResult::DuplicateQuery;
            }
            query_present = true;
            query_valid = value.as_bytes().ct_eq(token.as_bytes()).unwrap_u8() == 1;
        }
    }
    match (
        supplied_header.is_some(),
        query_present,
        header_ok,
        query_valid,
    ) {
        (true, true, true, true) => AuthResult::Query,
        (true, true, _, _) => AuthResult::Conflicting,
        (false, true, _, true) => AuthResult::Query,
        (false, true, _, false) => AuthResult::InvalidQuery,
        (true, false, true, _) => AuthResult::Bearer,
        (true, false, false, _) => AuthResult::InvalidBearer,
        (false, false, _, _) => AuthResult::Missing,
    }
}

fn response_audit_event(status: StatusCode) -> &'static str {
    match status.as_u16() {
        200 => "http_status_200",
        202 => "http_status_202",
        204 => "http_status_204",
        400 => "http_status_400",
        401 => "http_status_401",
        403 => "http_status_403",
        404 => "http_status_404",
        405 => "http_status_405",
        406 => "http_status_406",
        409 => "http_status_409",
        415 => "http_status_415",
        422 => "http_status_422",
        500 => "http_status_500",
        502 => "http_status_502",
        503 => "http_status_503",
        _ if status.is_success() => "http_status_other_success",
        _ if status.is_client_error() => "http_status_other_client_error",
        _ => "http_status_other_server_error",
    }
}

async fn authorize(
    State(state): State<HttpAuthState>,
    mut request: Request,
    next: Next,
) -> Response {
    let method_event = match *request.method() {
        axum::http::Method::POST => "http_request_post",
        axum::http::Method::GET => "http_request_get",
        axum::http::Method::DELETE => "http_request_delete",
        axum::http::Method::OPTIONS => "http_request_options",
        _ => "http_request_other",
    };
    state.audit.record(method_event, false);
    let decision = authorize_reason(&state.token, &request);
    state.audit.record(decision.event(), !decision.accepted());
    if !decision.accepted() {
        state.audit.record("http_status_401", true);
        return (StatusCode::UNAUTHORIZED, "Unauthorized").into_response();
    }
    // Strip query credentials before passing the request to the MCP SDK.
    if request.uri().query().is_some() {
        let Ok(safe_uri) = request.uri().path().parse() else {
            state.audit.record("http_status_400", true);
            return (StatusCode::BAD_REQUEST, "Invalid request path").into_response();
        };
        *request.uri_mut() = safe_uri;
    }
    let response = next.run(request).await;
    let status = response.status();
    state
        .audit
        .record(response_audit_event(status), !status.is_success());
    response
}

/// Stop on an interactive interrupt or a supervisor's termination request.
/// A supervisor can now ask the HTTP server to finish active requests and
/// flush its audit before the owning CLI tears down a managed tunnel.
async fn http_shutdown_signal() {
    #[cfg(unix)]
    {
        if let Ok(mut term) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {},
                _ = term.recv() => {},
            }
        } else {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
    #[cfg(windows)]
    {
        if let Ok(mut break_event) = tokio::signal::windows::ctrl_break() {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {},
                _ = break_event.recv() => {},
            }
        } else {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

pub async fn run_http(
    workspaces: WorkspaceRegistry,
    address: SocketAddr,
    token: String,
) -> Result<(), Box<dyn std::error::Error>> {
    run_http_with(workspaces, address, token, NovaExtras::default()).await
}

pub async fn run_http_with(
    workspaces: WorkspaceRegistry,
    address: SocketAddr,
    token: String,
    extras: NovaExtras,
) -> Result<(), Box<dyn std::error::Error>> {
    if token.len() < 24 {
        return Err("NOVAGPT_HTTP_TOKEN must contain at least 24 characters".into());
    }
    if !address.ip().is_loopback() {
        return Err(
            "HTTP must bind to a loopback address until external security parity is verified"
                .into(),
        );
    }
    let listener = match tokio::net::TcpListener::bind(address).await {
        Ok(listener) => listener,
        Err(error) => {
            extras.audit.record("http_bind_failed", true);
            extras.audit.flush().await;
            return Err(error.into());
        }
    };
    run_http_on_listener_with(workspaces, listener, token, extras).await
}

/// Keep the rmcp DNS-rebinding host checks enabled, extending their strict
/// loopback allowlist only for the tunnel hostname explicitly approved locally.
fn http_server_config(
    public_hostname: Option<&str>,
) -> Result<StreamableHttpServerConfig, &'static str> {
    let mut config = StreamableHttpServerConfig::default();
    if let Some(host) = public_hostname {
        let labels: Vec<&str> = host.split('.').collect();
        if host.len() > 253
            || labels.len() < 2
            || labels.iter().any(|label| {
                label.is_empty()
                    || label.len() > 63
                    || label.starts_with('-')
                    || label.ends_with('-')
                    || !label
                        .bytes()
                        .all(|ch| ch.is_ascii_alphanumeric() || ch == b'-')
            })
        {
            return Err("Unsafe public MCP hostname");
        }
        config.allowed_hosts.push(host.to_string());
    }
    Ok(config)
}

/// For managed tunnels, bind *before* starting ngrok: never advertise an
/// endpoint pointed at another process already occupying the configured port.
pub async fn run_http_on_listener_with(
    workspaces: WorkspaceRegistry,
    listener: tokio::net::TcpListener,
    token: String,
    extras: NovaExtras,
) -> Result<(), Box<dyn std::error::Error>> {
    run_http_on_listener_with_shutdown(workspaces, listener, token, extras, http_shutdown_signal())
        .await
}

/// A caller owning startup resources (such as an ngrok child) can register its
/// shutdown signal before spawning them, then hand the same signal to HTTP.
pub async fn run_http_on_listener_with_shutdown<S>(
    workspaces: WorkspaceRegistry,
    listener: tokio::net::TcpListener,
    token: String,
    extras: NovaExtras,
    shutdown: S,
) -> Result<(), Box<dyn std::error::Error>>
where
    S: Future<Output = ()> + Send + 'static,
{
    if token.len() < 24 || !listener.local_addr()?.ip().is_loopback() {
        return Err("MCP HTTP requires a loopback listener and a strong workspace token".into());
    }
    let config = http_server_config(extras.http_public_hostname.as_deref())?;
    let audit = extras.audit.clone();
    let cleanup = extras.clone();
    if extras.http_public_hostname.is_some() {
        audit.record("http_public_host_allowed", false);
    }
    let service = StreamableHttpService::new(
        move || Ok(NovaMcp::with_extras(workspaces.clone(), extras.clone())),
        LocalSessionManager::default().into(),
        config,
    );
    let router = Router::new()
        .nest_service("/mcp", service)
        .layer(middleware::from_fn_with_state(
            HttpAuthState {
                token: Arc::new(token),
                audit: audit.clone(),
            },
            authorize,
        ));
    audit.record("http_server_listening", false);
    let address = listener.local_addr()?;
    tracing::info!(%address, "NovaGPT MCP HTTP listening");
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
    let server = async {
        axum::serve(listener, router)
            .with_graceful_shutdown(async {
                let _ = stop_rx.await;
            })
            .await
    };
    tokio::pin!(server);
    tokio::pin!(shutdown);
    let result = tokio::select! {
        result = &mut server => result,
        () = &mut shutdown => {
            audit.record("http_shutdown_requested", false);
            if let Some(manager) = &cleanup.agents { manager.begin_shutdown(); }
            let _ = stop_tx.send(());
            match tokio::time::timeout(std::time::Duration::from_secs(5), &mut server).await {
                Ok(result) => result,
                Err(_) => {
                    audit.record("http_shutdown_drain_timeout", true);
                    Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "HTTP drain timed out"))
                }
            }
        }
    };
    if let Some(manager) = cleanup.agents
        && tokio::time::timeout(std::time::Duration::from_secs(12), manager.shutdown())
            .await
            .is_err()
    {
        audit.record("agent_shutdown_timeout", true);
    }
    if let Some(browser) = cleanup.browser
        && tokio::time::timeout(std::time::Duration::from_secs(5), browser.shutdown())
            .await
            .is_err()
    {
        audit.record("browser_shutdown_timeout", true);
    }
    audit.record("http_server_stopped", result.is_err());
    audit.flush().await;
    result?;
    Ok(())
}

#[cfg(test)]
mod auth_tests {
    use super::*;

    #[test]
    fn only_current_query_key_authenticates_and_conflicts_fail_closed() {
        for (uri, header, expected) in [
            ("/mcp?codexpro_token=fixture", None, AuthResult::Missing),
            ("/mcp?novagpt_token=fixture", None, AuthResult::Query),
            (
                "/mcp?novagpt_token=fixture&novagpt_token=fixture",
                None,
                AuthResult::DuplicateQuery,
            ),
            (
                "/mcp?novagpt_token=fixture",
                Some("Bearer wrong"),
                AuthResult::Conflicting,
            ),
            ("/mcp", Some("Bearer fixture"), AuthResult::Bearer),
        ] {
            let mut builder = Request::builder().uri(uri);
            if let Some(header) = header {
                builder = builder.header(AUTHORIZATION, header);
            }
            let request = builder.body(axum::body::Body::empty()).unwrap();
            assert_eq!(authorize_reason("fixture", &request), expected);
        }
    }
}
