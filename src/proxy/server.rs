use std::convert::Infallible;
use std::sync::Arc;

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::{Method, Request, Response, StatusCode};
use hyper_tls::HttpsConnector;
use hyper_util::client::legacy::{Client, connect::HttpConnector};
use hyper_util::rt::TokioExecutor;
use hyper_util::rt::TokioIo;

use super::audit::{AuditEvent, AuditLog, AuditTimer, now_rfc3339};
use super::credentials::CredentialCache;
use super::openai_credentials::{OpenAiCredentialCache, OpenAiCredentialSource};
use crate::provision::credentials::CredentialSource;

pub type BoxBody = http_body_util::combinators::BoxBody<Bytes, hyper::Error>;
pub type HttpsClient = Client<HttpsConnector<HttpConnector>, Full<Bytes>>;

pub fn build_client() -> HttpsClient {
    let connector = HttpsConnector::new();
    Client::builder(TokioExecutor::new()).build(connector)
}

fn static_body(s: &'static str) -> BoxBody {
    Full::new(Bytes::from(s))
        .map_err(|e: Infallible| match e {})
        .boxed()
}

fn empty_body() -> BoxBody {
    Full::new(Bytes::new())
        .map_err(|e: Infallible| match e {})
        .boxed()
}

fn error_response(status: StatusCode, msg: &'static str) -> Response<BoxBody> {
    Response::builder()
        .status(status)
        .header("content-type", "text/plain")
        .body(static_body(msg))
        .unwrap()
}

/// Try to extract an OAuth access token from a Claude credentials JSON file.
///
/// Handles the standard format:
/// `{"claudeAiOauth": {"accessToken": "<token>", ...}}`
fn extract_file_token(json: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    if let Some(t) = v
        .pointer("/claudeAiOauth/accessToken")
        .and_then(|v| v.as_str())
    {
        return Some(t.to_string());
    }
    // Fallback: direct accessToken field
    v.get("accessToken")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

/// Main request handler for the credential proxy.
///
/// - `CONNECT host:port` → TCP tunnel (for HTTPS through proxy)
/// - `GET /health` → 200 JSON status
/// - `* /openai/v1/*` → forwarded to `api.openai.com` with OpenAI credentials
/// - `* /v1/*` → forwarded to `api.anthropic.com` with fresh credentials
/// - `* http://...` → general-purpose forward HTTP proxy
/// - everything else → 403
pub async fn handle_request(
    req: Request<Incoming>,
    cache: Arc<CredentialCache>,
    openai_cache: Arc<OpenAiCredentialCache>,
    client: Arc<HttpsClient>,
    audit: AuditLog,
) -> Result<Response<BoxBody>, Infallible> {
    // HTTP CONNECT — used by HTTPS clients (curl, apt, npm) going through the proxy.
    // We establish a TCP connection to the target, send back 200, then upgrade the
    // connection to bidirectionally copy bytes (transparent tunnel).
    if req.method() == Method::CONNECT {
        let authority = req
            .uri()
            .authority()
            .map(|a| a.as_str().to_string())
            .unwrap_or_default();

        tracing::debug!("CONNECT tunnel to {authority}");

        let timer = AuditTimer::start();

        // Pre-connect to the target before responding 200
        let upstream = match tokio::net::TcpStream::connect(&authority).await {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("CONNECT tunnel to {authority} failed: {e}");
                audit.emit(AuditEvent {
                    timestamp: now_rfc3339(),
                    method: "CONNECT".to_string(),
                    route: "connect".to_string(),
                    path: authority,
                    upstream_status: None,
                    duration_ms: timer.elapsed_ms(),
                    bytes_in: None,
                    bytes_out: None,
                    credential_source: None,
                });
                return Ok(error_response(
                    StatusCode::BAD_GATEWAY,
                    "Tunnel connect failed",
                ));
            }
        };

        audit.emit(AuditEvent {
            timestamp: now_rfc3339(),
            method: "CONNECT".to_string(),
            route: "connect".to_string(),
            path: authority,
            upstream_status: Some(200),
            duration_ms: timer.elapsed_ms(),
            bytes_in: None,
            bytes_out: None,
            credential_source: None,
        });

        // Spawn the tunnel task — it runs after hyper upgrades the connection
        tokio::spawn(async move {
            match hyper::upgrade::on(req).await {
                Ok(upgraded) => {
                    let mut client_io = TokioIo::new(upgraded);
                    let mut upstream_io = upstream;
                    let _ = tokio::io::copy_bidirectional(&mut client_io, &mut upstream_io).await;
                }
                Err(e) => tracing::warn!("CONNECT upgrade failed: {e}"),
            }
        });

        return Ok(Response::builder()
            .status(StatusCode::OK)
            .body(empty_body())
            .unwrap());
    }

    let path = req.uri().path().to_string();

    // Health check endpoint (no auth required)
    if req.method() == Method::GET && path == "/health" {
        let timer = AuditTimer::start();
        audit.emit(AuditEvent {
            timestamp: now_rfc3339(),
            method: "GET".to_string(),
            route: "health".to_string(),
            path: "/health".to_string(),
            upstream_status: Some(200),
            duration_ms: timer.elapsed_ms(),
            bytes_in: Some(0),
            bytes_out: None,
            credential_source: None,
        });
        return Ok(Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/json")
            .body(static_body(r#"{"status":"ok","proxy":"tachikoma"}"#))
            .unwrap());
    }

    // /openai/v1/* → OpenAI credential proxy (strip /openai prefix)
    if path.starts_with("/openai/") && !path.contains("..") {
        return forward_openai(req, &openai_cache, &client, &audit).await;
    }

    // Absolute-form URI (e.g. http://example.com/path) → general forward proxy
    if req.uri().scheme().is_some() && !path.starts_with("/v1/") {
        return forward_general(req, &client, &audit).await;
    }

    // /v1/* → Anthropic credential proxy (original behavior)
    if !path.starts_with("/v1/") || path.contains("..") {
        let timer = AuditTimer::start();
        let method = req.method().to_string();
        audit.emit(AuditEvent {
            timestamp: now_rfc3339(),
            method,
            route: "rejected".to_string(),
            path,
            upstream_status: None,
            duration_ms: timer.elapsed_ms(),
            bytes_in: None,
            bytes_out: None,
            credential_source: None,
        });
        return Ok(error_response(
            StatusCode::FORBIDDEN,
            "Only /v1/* and /openai/v1/* paths are forwarded by this proxy",
        ));
    }

    forward_anthropic(req, &cache, &client, &audit).await
}

/// Forward a request to api.anthropic.com with injected credentials.
async fn forward_anthropic(
    req: Request<Incoming>,
    cache: &CredentialCache,
    client: &HttpsClient,
    audit: &AuditLog,
) -> Result<Response<BoxBody>, Infallible> {
    let timer = AuditTimer::start();
    let method = req.method().to_string();
    let path = req.uri().path().to_string();

    // Resolve fresh credentials from the cache
    let creds = cache.get().await;
    if creds.is_none() {
        tracing::warn!("Credential proxy: no credentials available");
        return Ok(error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "No credentials available on host",
        ));
    }

    let credential_source = Some(creds.label().to_string());

    // Build the upstream URL
    let path_and_query = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or(&path);
    let upstream_url = format!("https://api.anthropic.com{path_and_query}");

    // Consume and buffer the incoming request body (10 MB limit)
    const MAX_BODY_BYTES: usize = 10 * 1024 * 1024;
    let (parts, body) = req.into_parts();
    let body_bytes = match http_body_util::Limited::new(body, MAX_BODY_BYTES)
        .collect()
        .await
    {
        Ok(collected) => collected.to_bytes(),
        Err(_) => {
            return Ok(error_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                "Request body exceeds 10 MB limit",
            ));
        }
    };

    let bytes_in = body_bytes.len() as u64;

    // Start building the upstream request
    let mut upstream_builder = Request::builder().method(parts.method).uri(upstream_url);

    // Forward all original headers except Host (set by hyper) and Authorization/x-api-key
    // (which we inject below based on the resolved credential source)
    for (name, value) in &parts.headers {
        let lname = name.as_str();
        if lname != "host" && lname != "authorization" && lname != "x-api-key" {
            upstream_builder = upstream_builder.header(name, value);
        }
    }

    // Inject the auth header appropriate for the credential source
    upstream_builder = match &creds {
        CredentialSource::Keychain(key)
        | CredentialSource::ApiKey(key)
        | CredentialSource::ApiKeyCommand(key) => {
            upstream_builder.header("x-api-key", key.as_str())
        }

        CredentialSource::EnvVar(token) | CredentialSource::Command(token) => {
            upstream_builder.header("authorization", format!("Bearer {token}"))
        }

        CredentialSource::File(json_data) => match extract_file_token(json_data) {
            Some(token) => upstream_builder.header("authorization", format!("Bearer {token}")),
            None => {
                tracing::warn!(
                    "Credential proxy: cannot extract access token from credentials file"
                );
                return Ok(error_response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Cannot extract OAuth token from credentials file",
                ));
            }
        },

        CredentialSource::ProxyEnv { .. } => {
            // ProxyEnv delegates to a different backend (Bedrock/Vertex);
            // proxying to api.anthropic.com is not applicable.
            return Ok(error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "ProxyEnv credentials are not compatible with the credential proxy",
            ));
        }

        CredentialSource::None => {
            return Ok(error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "No credentials available on host",
            ));
        }
    };

    let upstream_req = match upstream_builder.body(Full::new(body_bytes)) {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("Failed to build upstream request: {e}");
            return Ok(error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to build upstream request",
            ));
        }
    };

    // Forward to api.anthropic.com and stream the response back
    match client.request(upstream_req).await {
        Ok(response) => {
            let status = response.status();
            tracing::debug!("Upstream response: {status}");
            let (resp_parts, resp_body) = response.into_parts();
            // Collect response body to count bytes, then box it back
            let resp_bytes = match resp_body.collect().await {
                Ok(collected) => collected.to_bytes(),
                Err(e) => {
                    tracing::error!("Failed to collect upstream response body: {e}");
                    audit.emit(AuditEvent {
                        timestamp: now_rfc3339(),
                        method,
                        route: "anthropic".to_string(),
                        path,
                        upstream_status: Some(status.as_u16()),
                        duration_ms: timer.elapsed_ms(),
                        bytes_in: Some(bytes_in),
                        bytes_out: None,
                        credential_source,
                    });
                    return Ok(error_response(
                        StatusCode::BAD_GATEWAY,
                        "Failed to read upstream response",
                    ));
                }
            };
            let bytes_out = resp_bytes.len() as u64;
            audit.emit(AuditEvent {
                timestamp: now_rfc3339(),
                method,
                route: "anthropic".to_string(),
                path,
                upstream_status: Some(status.as_u16()),
                duration_ms: timer.elapsed_ms(),
                bytes_in: Some(bytes_in),
                bytes_out: Some(bytes_out),
                credential_source,
            });
            let boxed_body = Full::new(resp_bytes)
                .map_err(|e: Infallible| match e {})
                .boxed();
            Ok(Response::from_parts(resp_parts, boxed_body))
        }
        Err(e) => {
            tracing::error!("Upstream request to api.anthropic.com failed: {e}");
            audit.emit(AuditEvent {
                timestamp: now_rfc3339(),
                method,
                route: "anthropic".to_string(),
                path,
                upstream_status: None,
                duration_ms: timer.elapsed_ms(),
                bytes_in: Some(bytes_in),
                bytes_out: None,
                credential_source,
            });
            Ok(error_response(
                StatusCode::BAD_GATEWAY,
                "Upstream request to api.anthropic.com failed",
            ))
        }
    }
}

/// Forward a request to api.openai.com with injected OpenAI credentials.
///
/// Strips the `/openai` prefix from the path before forwarding.
async fn forward_openai(
    req: Request<Incoming>,
    openai_cache: &OpenAiCredentialCache,
    client: &HttpsClient,
    audit: &AuditLog,
) -> Result<Response<BoxBody>, Infallible> {
    let timer = AuditTimer::start();
    let method = req.method().to_string();
    let path = req.uri().path().to_string();

    // Resolve credentials from the cache
    let creds = openai_cache.get().await;
    if creds.is_none() {
        tracing::warn!("OpenAI credential proxy: no credentials available");
        return Ok(error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "No OpenAI credentials available on host",
        ));
    }

    let credential_source = Some(creds.label().to_string());

    // Strip the /openai prefix to get the actual API path
    let stripped_path = path.strip_prefix("/openai").unwrap_or(&path);

    // Build the upstream URL
    let path_and_query = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or(&path);
    let stripped_path_and_query = path_and_query
        .strip_prefix("/openai")
        .unwrap_or(path_and_query);
    let upstream_url = format!("https://api.openai.com{stripped_path_and_query}");
    let _ = stripped_path; // used above via path_and_query

    // Consume and buffer the incoming request body (10 MB limit)
    const MAX_BODY_BYTES: usize = 10 * 1024 * 1024;
    let (parts, body) = req.into_parts();
    let body_bytes = match http_body_util::Limited::new(body, MAX_BODY_BYTES)
        .collect()
        .await
    {
        Ok(collected) => collected.to_bytes(),
        Err(_) => {
            return Ok(error_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                "Request body exceeds 10 MB limit",
            ));
        }
    };

    let bytes_in = body_bytes.len() as u64;

    // Start building the upstream request
    let mut upstream_builder = Request::builder().method(parts.method).uri(upstream_url);

    // Forward all original headers except Host (set by hyper), Authorization, and
    // ChatGPT-Account-ID (which we inject below based on the resolved credential source)
    for (name, value) in &parts.headers {
        let lname = name.as_str();
        if lname != "host" && lname != "authorization" && lname != "chatgpt-account-id" {
            upstream_builder = upstream_builder.header(name, value);
        }
    }

    // Inject the auth header appropriate for the credential source
    upstream_builder = match &creds {
        OpenAiCredentialSource::ChatGptOAuth {
            access_token,
            account_id,
            ..
        } => {
            let builder =
                upstream_builder.header("authorization", format!("Bearer {access_token}"));
            if !account_id.is_empty() {
                builder.header("chatgpt-account-id", account_id.as_str())
            } else {
                builder
            }
        }

        OpenAiCredentialSource::ApiKey(key) => {
            upstream_builder.header("authorization", format!("Bearer {key}"))
        }

        OpenAiCredentialSource::None => {
            return Ok(error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "No OpenAI credentials available on host",
            ));
        }
    };

    let upstream_req = match upstream_builder.body(Full::new(body_bytes)) {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("Failed to build OpenAI upstream request: {e}");
            return Ok(error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to build upstream request",
            ));
        }
    };

    // Forward to api.openai.com and stream the response back
    match client.request(upstream_req).await {
        Ok(response) => {
            let status = response.status();
            tracing::debug!("OpenAI upstream response: {status}");
            let (resp_parts, resp_body) = response.into_parts();
            // Collect response body to count bytes, then box it back
            let resp_bytes = match resp_body.collect().await {
                Ok(collected) => collected.to_bytes(),
                Err(e) => {
                    tracing::error!("Failed to collect OpenAI upstream response body: {e}");
                    audit.emit(AuditEvent {
                        timestamp: now_rfc3339(),
                        method,
                        route: "openai".to_string(),
                        path,
                        upstream_status: Some(status.as_u16()),
                        duration_ms: timer.elapsed_ms(),
                        bytes_in: Some(bytes_in),
                        bytes_out: None,
                        credential_source,
                    });
                    return Ok(error_response(
                        StatusCode::BAD_GATEWAY,
                        "Failed to read upstream response",
                    ));
                }
            };
            let bytes_out = resp_bytes.len() as u64;
            audit.emit(AuditEvent {
                timestamp: now_rfc3339(),
                method,
                route: "openai".to_string(),
                path,
                upstream_status: Some(status.as_u16()),
                duration_ms: timer.elapsed_ms(),
                bytes_in: Some(bytes_in),
                bytes_out: Some(bytes_out),
                credential_source,
            });
            let boxed_body = Full::new(resp_bytes)
                .map_err(|e: Infallible| match e {})
                .boxed();
            Ok(Response::from_parts(resp_parts, boxed_body))
        }
        Err(e) => {
            tracing::error!("Upstream request to api.openai.com failed: {e}");
            audit.emit(AuditEvent {
                timestamp: now_rfc3339(),
                method,
                route: "openai".to_string(),
                path,
                upstream_status: None,
                duration_ms: timer.elapsed_ms(),
                bytes_in: Some(bytes_in),
                bytes_out: None,
                credential_source,
            });
            Ok(error_response(
                StatusCode::BAD_GATEWAY,
                "Upstream request to api.openai.com failed",
            ))
        }
    }
}

/// General-purpose HTTP forward proxy for absolute-form requests
/// (e.g. `GET http://example.com/path`). Used by VM tools like curl, apt, npm.
async fn forward_general(
    req: Request<Incoming>,
    client: &HttpsClient,
    audit: &AuditLog,
) -> Result<Response<BoxBody>, Infallible> {
    let timer = AuditTimer::start();
    let method = req.method().to_string();
    let uri = req.uri().clone();
    let path = uri.path().to_string();
    tracing::debug!("Forward proxy: {} {}", req.method(), uri);

    const MAX_BODY_BYTES: usize = 50 * 1024 * 1024;
    let (parts, body) = req.into_parts();
    let body_bytes = match http_body_util::Limited::new(body, MAX_BODY_BYTES)
        .collect()
        .await
    {
        Ok(collected) => collected.to_bytes(),
        Err(_) => {
            return Ok(error_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                "Request body exceeds 50 MB limit",
            ));
        }
    };

    let bytes_in = body_bytes.len() as u64;

    let mut upstream_builder = Request::builder().method(parts.method).uri(uri);
    for (name, value) in &parts.headers {
        let lname = name.as_str();
        if lname != "host" && lname != "proxy-connection" {
            upstream_builder = upstream_builder.header(name, value);
        }
    }

    let upstream_req = match upstream_builder.body(Full::new(body_bytes)) {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("Forward proxy: failed to build request: {e}");
            return Ok(error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to build upstream request",
            ));
        }
    };

    match client.request(upstream_req).await {
        Ok(response) => {
            let status = response.status();
            let (resp_parts, resp_body) = response.into_parts();
            // Collect response body to count bytes, then box it back
            let resp_bytes = match resp_body.collect().await {
                Ok(collected) => collected.to_bytes(),
                Err(e) => {
                    tracing::error!("Forward proxy: failed to collect response body: {e}");
                    audit.emit(AuditEvent {
                        timestamp: now_rfc3339(),
                        method,
                        route: "forward".to_string(),
                        path,
                        upstream_status: Some(status.as_u16()),
                        duration_ms: timer.elapsed_ms(),
                        bytes_in: Some(bytes_in),
                        bytes_out: None,
                        credential_source: None,
                    });
                    return Ok(error_response(
                        StatusCode::BAD_GATEWAY,
                        "Failed to read upstream response",
                    ));
                }
            };
            let bytes_out = resp_bytes.len() as u64;
            audit.emit(AuditEvent {
                timestamp: now_rfc3339(),
                method,
                route: "forward".to_string(),
                path,
                upstream_status: Some(status.as_u16()),
                duration_ms: timer.elapsed_ms(),
                bytes_in: Some(bytes_in),
                bytes_out: Some(bytes_out),
                credential_source: None,
            });
            let boxed_body = Full::new(resp_bytes)
                .map_err(|e: Infallible| match e {})
                .boxed();
            Ok(Response::from_parts(resp_parts, boxed_body))
        }
        Err(e) => {
            tracing::error!("Forward proxy: upstream request failed: {e}");
            audit.emit(AuditEvent {
                timestamp: now_rfc3339(),
                method,
                route: "forward".to_string(),
                path,
                upstream_status: None,
                duration_ms: timer.elapsed_ms(),
                bytes_in: Some(bytes_in),
                bytes_out: None,
                credential_source: None,
            });
            Ok(error_response(
                StatusCode::BAD_GATEWAY,
                "Upstream request failed",
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_path_allowlist_logic() {
        let allowed = ["/v1/messages", "/v1/complete", "/v1/models"];
        let blocked = ["/health", "/admin", "/", "/v2/messages", "v1/messages"];
        for p in &allowed {
            assert!(
                p.starts_with("/v1/") && !p.contains(".."),
                "{p} should be allowed"
            );
        }
        for p in &blocked {
            assert!(
                !p.starts_with("/v1/") || p.contains(".."),
                "{p} should be blocked"
            );
        }
    }

    #[test]
    fn test_path_traversal_blocked() {
        let traversal_paths = ["/v1/../admin", "/v1/../../etc/passwd"];
        for p in &traversal_paths {
            assert!(p.contains(".."), "{p} should be blocked by traversal check");
        }
    }

    #[test]
    fn test_extract_file_token_standard_format() {
        let json = r#"{"claudeAiOauth":{"accessToken":"sk-ant-oau01-test","expiresAt":"2099-01-01","refreshToken":"rt-test"}}"#;
        assert_eq!(
            extract_file_token(json),
            Some("sk-ant-oau01-test".to_string())
        );
    }

    #[test]
    fn test_extract_file_token_fallback_format() {
        let json = r#"{"accessToken":"direct-token"}"#;
        assert_eq!(extract_file_token(json), Some("direct-token".to_string()));
    }

    #[test]
    fn test_extract_file_token_invalid_json() {
        assert_eq!(extract_file_token("not json"), None);
    }

    #[test]
    fn test_extract_file_token_missing_field() {
        let json = r#"{"claudeAiOauth":{"refreshToken":"rt-only"}}"#;
        assert_eq!(extract_file_token(json), None);
    }

    #[test]
    fn test_openai_path_routing() {
        let openai_paths = [
            "/openai/v1/responses",
            "/openai/v1/models",
            "/openai/v1/chat/completions",
        ];
        for p in &openai_paths {
            assert!(
                p.starts_with("/openai/") && !p.contains(".."),
                "{p} should match"
            );
        }
        let non_openai = ["/v1/messages", "/health", "/openai-bad"];
        for p in &non_openai {
            assert!(!p.starts_with("/openai/"), "{p} should not match");
        }
    }
}
