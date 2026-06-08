pub mod audit;
pub mod credentials;
pub mod openai_credentials;
pub mod server;

use std::net::SocketAddr;
use std::sync::Arc;

use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;

use audit::AuditLog;
use credentials::CredentialCache;
use openai_credentials::OpenAiCredentialCache;

/// Configuration for the credential proxy server.
pub struct ProxyConfig {
    /// Address to bind to (e.g. "192.168.64.1")
    pub bind: String,
    /// Port to listen on (e.g. 19280)
    pub port: u16,
    /// Credential cache TTL in seconds
    pub ttl_secs: u64,
    /// Optional shell command to resolve OAuth token
    pub credential_command: Option<String>,
    /// Optional shell command to resolve API key
    pub api_key_command: Option<String>,
    /// Optional shell command to resolve OpenAI API key
    pub openai_api_key_command: Option<String>,
}

/// Start the credential proxy, accepting connections indefinitely.
///
/// Binds to `config.bind:config.port` and forwards `/v1/*` requests to
/// `api.anthropic.com` with fresh credentials resolved from the host waterfall.
pub async fn start_proxy(config: ProxyConfig) -> crate::Result<()> {
    let cache = Arc::new(CredentialCache::new(
        config.credential_command,
        config.api_key_command,
        std::time::Duration::from_secs(config.ttl_secs),
    ));

    let openai_cache = Arc::new(OpenAiCredentialCache::new(
        config.openai_api_key_command,
        std::time::Duration::from_secs(config.ttl_secs),
    ));

    let client = Arc::new(server::build_client());
    let audit = AuditLog::spawn();

    let addr: SocketAddr = format!("{}:{}", config.bind, config.port)
        .parse()
        .map_err(|e| {
            crate::TachikomaError::Proxy(format!(
                "Invalid proxy bind address '{}:{}': {e}",
                config.bind, config.port
            ))
        })?;

    let listener = tokio::net::TcpListener::bind(addr).await.map_err(|e| {
        crate::TachikomaError::Proxy(format!("Failed to bind credential proxy to {addr}: {e}"))
    })?;

    tracing::info!("Credential proxy listening on http://{addr}");
    println!("Credential proxy listening on http://{addr}");

    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(conn) => conn,
            Err(e) => {
                // Transient errors (EMFILE, ENFILE, etc.) should not kill the server.
                tracing::warn!("Credential proxy: failed to accept connection: {e}");
                continue;
            }
        };
        tracing::debug!("Proxy: connection from {peer}");

        let cache = Arc::clone(&cache);
        let openai_cache = Arc::clone(&openai_cache);
        let client = Arc::clone(&client);

        let audit = audit.clone();
        tokio::spawn(async move {
            let io = TokioIo::new(stream);
            let svc = service_fn(move |req| {
                let cache = Arc::clone(&cache);
                let openai_cache = Arc::clone(&openai_cache);
                let client = Arc::clone(&client);
                let audit = audit.clone();
                server::handle_request(req, cache, openai_cache, client, audit)
            });

            let conn = http1::Builder::new()
                .preserve_header_case(true)
                .serve_connection(io, svc)
                .with_upgrades();

            if let Err(e) = conn.await {
                tracing::debug!("Proxy connection closed: {e}");
            }
        });
    }
}

/// TCP-probe whether the proxy is reachable at the given address and port.
/// Returns `true` if a connection can be established.
pub async fn is_proxy_reachable(bind: &str, port: u16) -> bool {
    tokio::net::TcpStream::connect(format!("{bind}:{port}"))
        .await
        .is_ok()
}

/// Ensure the credential proxy is running, starting it as a background daemon if needed.
///
/// - If the proxy is already reachable: return immediately.
/// - Otherwise: spawn `tachikoma proxy start` as a detached process (setsid) and wait
///   up to 2 s for it to become reachable.
/// - Non-fatal if the proxy doesn't become reachable within the timeout window —
///   the VM may still be booting and the proxy may come up in time.
pub async fn ensure_proxy_running(bind: &str, port: u16) -> crate::Result<()> {
    if is_proxy_reachable(bind, port).await {
        tracing::debug!("Credential proxy already reachable at {bind}:{port}");
        return Ok(());
    }

    tracing::info!("Starting credential proxy at {bind}:{port}");

    let exe = std::env::current_exe().map_err(|e| {
        crate::TachikomaError::Proxy(format!("Cannot resolve own executable path: {e}"))
    })?;

    #[cfg(unix)]
    {
        let mut cmd = tokio::process::Command::new(&exe);
        cmd.arg("proxy")
            .arg("start")
            .arg("--port")
            .arg(port.to_string())
            .arg("--bind")
            .arg(bind)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        // Safety: setsid() is async-signal-safe and safe to call in pre_exec.
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        cmd.spawn().map_err(|e| {
            crate::TachikomaError::Proxy(format!("Failed to spawn credential proxy: {e}"))
        })?;
    }
    #[cfg(not(unix))]
    tokio::process::Command::new(&exe)
        .arg("proxy")
        .arg("start")
        .arg("--port")
        .arg(port.to_string())
        .arg("--bind")
        .arg(bind)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| {
            crate::TachikomaError::Proxy(format!("Failed to spawn credential proxy: {e}"))
        })?;

    // Wait up to 2 s for the proxy to become reachable
    let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(2);
    loop {
        if is_proxy_reachable(bind, port).await {
            tracing::info!("Credential proxy is up at {bind}:{port}");
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            tracing::warn!(
                "Credential proxy did not become reachable within 2 s at {bind}:{port}"
            );
            // Non-fatal: the proxy may come up before the VM finishes provisioning.
            return Ok(());
        }
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
    }
}
