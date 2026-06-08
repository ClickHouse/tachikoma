use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine;
use tokio::sync::RwLock;

/// OpenAI credential source, resolved from auth.json or environment.
#[derive(Debug, Clone, PartialEq)]
pub enum OpenAiCredentialSource {
    ChatGptOAuth {
        access_token: String,
        refresh_token: String,
        account_id: String,
    },
    ApiKey(String),
    None,
}

impl OpenAiCredentialSource {
    pub fn is_none(&self) -> bool {
        matches!(self, OpenAiCredentialSource::None)
    }

    pub fn label(&self) -> &'static str {
        match self {
            OpenAiCredentialSource::ChatGptOAuth { .. } => "ChatGPT OAuth",
            OpenAiCredentialSource::ApiKey(_) => "OPENAI_API_KEY",
            OpenAiCredentialSource::None => "none",
        }
    }
}

/// Top-level structure of `~/.codex/auth.json`.
#[derive(Debug, serde::Deserialize, serde::Serialize)]
pub struct CodexAuthFile {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokens: Option<CodexTokens>,
    /// Direct API key field (used when auth_mode is not "chatgpt")
    #[serde(rename = "OPENAI_API_KEY", skip_serializing_if = "Option::is_none")]
    pub openai_api_key: Option<String>,
    /// Allow round-tripping unknown fields
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// Token block inside `~/.codex/auth.json`.
#[derive(Debug, serde::Deserialize, serde::Serialize)]
pub struct CodexTokens {
    pub access_token: Option<String>,
    pub refresh_token: Option<String>,
    pub account_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_refresh: Option<String>,
}

/// Parse the contents of `~/.codex/auth.json` and return the best available
/// credential source.
///
/// Returns:
/// - `ChatGptOAuth` if `auth_mode == "chatgpt"` and all three token fields are present
/// - `ApiKey` if the `OPENAI_API_KEY` field is set and non-empty
/// - `None` on parse failure or missing data
pub fn parse_codex_auth_file(contents: &str) -> Option<OpenAiCredentialSource> {
    let auth: CodexAuthFile = serde_json::from_str(contents).ok()?;

    if auth.auth_mode.as_deref() == Some("chatgpt") {
        if let Some(tokens) = &auth.tokens {
            let access = tokens.access_token.as_deref().unwrap_or("").to_string();
            let refresh = tokens.refresh_token.as_deref().unwrap_or("").to_string();
            let account = tokens.account_id.as_deref().unwrap_or("").to_string();
            if !access.is_empty() && !refresh.is_empty() {
                return Some(OpenAiCredentialSource::ChatGptOAuth {
                    access_token: access,
                    refresh_token: refresh,
                    account_id: account,
                });
            }
        }
        return Option::None;
    }

    if let Some(key) = auth.openai_api_key
        && !key.is_empty()
    {
        return Some(OpenAiCredentialSource::ApiKey(key));
    }

    Option::None
}

/// Resolve OpenAI credentials using the following waterfall (first match wins):
///
/// 1. `~/.codex/auth.json`
/// 2. `OPENAI_API_KEY` environment variable
/// 3. `openai_api_key_command` shell command
pub async fn resolve_openai_credentials(
    openai_api_key_command: Option<&str>,
) -> OpenAiCredentialSource {
    // 1. ~/.codex/auth.json
    if let Some(home) = dirs::home_dir() {
        let auth_path = home.join(".codex").join("auth.json");
        if let Ok(contents) = tokio::fs::read_to_string(&auth_path).await
            && let Some(cred) = parse_codex_auth_file(&contents)
        {
            return cred;
        }
    }

    // 2. OPENAI_API_KEY env var
    if let Ok(key) = std::env::var("OPENAI_API_KEY")
        && !key.is_empty()
    {
        return OpenAiCredentialSource::ApiKey(key);
    }

    // 3. Configured command
    if let Some(cmd) = openai_api_key_command
        && let Ok(output) = tokio::process::Command::new("sh")
            .args(["-c", cmd])
            .output()
            .await
        && output.status.success()
    {
        let key = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if !key.is_empty() {
            return OpenAiCredentialSource::ApiKey(key);
        }
    }

    OpenAiCredentialSource::None
}

// ─── JWT helpers ─────────────────────────────────────────────────────────────

/// Extract the `exp` claim from a JWT token (without signature verification).
///
/// Tries URL_SAFE_NO_PAD first, then URL_SAFE as a fallback.
pub fn jwt_exp(token: &str) -> Option<i64> {
    let parts: Vec<&str> = token.splitn(3, '.').collect();
    if parts.len() < 2 {
        return Option::None;
    }
    let payload_b64 = parts[1];

    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload_b64)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(payload_b64))
        .ok()?;

    let payload: serde_json::Value = serde_json::from_slice(&decoded).ok()?;
    payload.get("exp")?.as_i64()
}

/// Returns `true` if the JWT token is expired (or will expire within 60 seconds),
/// or if the expiry cannot be decoded.
pub fn is_token_expired(token: &str) -> bool {
    match jwt_exp(token) {
        Some(exp) => {
            let now = chrono::Utc::now().timestamp();
            exp <= now + 60
        }
        Option::None => true,
    }
}

// ─── Token refresh ───────────────────────────────────────────────────────────

pub const OPENAI_REFRESH_URL: &str = "https://auth.openai.com/oauth/token";
pub const OPENAI_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";

/// Refresh a ChatGPT OAuth access token using the provided refresh token.
///
/// POSTs to `OPENAI_REFRESH_URL` using hyper + hyper-tls (no reqwest).
/// Returns `(new_access_token, new_refresh_token)` on success.
pub async fn refresh_chatgpt_token(refresh_token: &str) -> Result<(String, String), String> {
    use bytes::Bytes;
    use http_body_util::{BodyExt, Full};
    use hyper::Request;
    use hyper_tls::HttpsConnector;
    use hyper_util::client::legacy::Client;
    use hyper_util::rt::TokioExecutor;

    let connector = HttpsConnector::new();
    let client: Client<
        HttpsConnector<hyper_util::client::legacy::connect::HttpConnector>,
        Full<Bytes>,
    > = Client::builder(TokioExecutor::new()).build(connector);

    let body = serde_json::json!({
        "grant_type": "refresh_token",
        "refresh_token": refresh_token,
        "client_id": OPENAI_CLIENT_ID,
    });
    let body_bytes = serde_json::to_vec(&body)
        .map_err(|e| format!("Failed to serialize refresh request: {e}"))?;

    let req = Request::builder()
        .method("POST")
        .uri(OPENAI_REFRESH_URL)
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(body_bytes)))
        .map_err(|e| format!("Failed to build refresh request: {e}"))?;

    let response = client
        .request(req)
        .await
        .map_err(|e| format!("Token refresh request failed: {e}"))?;

    let status = response.status();
    let body_bytes = response
        .into_body()
        .collect()
        .await
        .map_err(|e| format!("Failed to read refresh response body: {e}"))?
        .to_bytes();

    let json: serde_json::Value = serde_json::from_slice(&body_bytes)
        .map_err(|e| format!("Failed to parse refresh response JSON: {e}"))?;

    if !status.is_success() {
        let err = json
            .get("error_description")
            .or_else(|| json.get("error"))
            .and_then(|v| v.as_str())
            .unwrap_or("unknown error");
        return Err(format!("Token refresh failed ({status}): {err}"));
    }

    let new_access = json
        .get("access_token")
        .and_then(|v| v.as_str())
        .ok_or("Missing access_token in refresh response")?
        .to_string();

    let new_refresh = json
        .get("refresh_token")
        .and_then(|v| v.as_str())
        .ok_or("Missing refresh_token in refresh response")?
        .to_string();

    Ok((new_access, new_refresh))
}

/// Write refreshed tokens back to `~/.codex/auth.json`.
///
/// Reads the existing file, updates `tokens.access_token`, `tokens.refresh_token`,
/// and `tokens.last_refresh`, then writes back atomically with fd-lock.
pub fn write_refreshed_tokens(access_token: &str, refresh_token: &str) -> Result<(), String> {
    let home = dirs::home_dir().ok_or("Cannot determine home directory")?;
    let auth_path = home.join(".codex").join("auth.json");

    let contents = std::fs::read_to_string(&auth_path)
        .map_err(|e| format!("Failed to read {}: {e}", auth_path.display()))?;

    let mut auth: CodexAuthFile =
        serde_json::from_str(&contents).map_err(|e| format!("Failed to parse auth.json: {e}"))?;

    let now = chrono::Utc::now().to_rfc3339();

    match &mut auth.tokens {
        Some(tokens) => {
            tokens.access_token = Some(access_token.to_string());
            tokens.refresh_token = Some(refresh_token.to_string());
            tokens.last_refresh = Some(now);
        }
        None => {
            auth.tokens = Some(CodexTokens {
                access_token: Some(access_token.to_string()),
                refresh_token: Some(refresh_token.to_string()),
                account_id: Option::None,
                last_refresh: Some(now),
            });
        }
    }

    let updated = serde_json::to_string_pretty(&auth)
        .map_err(|e| format!("Failed to serialize updated auth.json: {e}"))?;

    // Write with fd-lock for safety
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&auth_path)
        .map_err(|e| format!("Failed to open {}: {e}", auth_path.display()))?;

    {
        use std::io::Write;
        let mut locked = fd_lock::RwLock::new(&mut file);
        let mut guard = locked
            .write()
            .map_err(|e| format!("Failed to acquire lock on auth.json: {e}"))?;
        guard
            .set_len(0)
            .map_err(|e| format!("Failed to truncate auth.json: {e}"))?;
        guard
            .write_all(updated.as_bytes())
            .map_err(|e| format!("Failed to write auth.json: {e}"))?;
    }

    Ok(())
}

// ─── Credential cache ────────────────────────────────────────────────────────

struct OpenAiCacheEntry {
    credentials: OpenAiCredentialSource,
    fetched_at: Instant,
}

/// Thread-safe, TTL-aware cache for OpenAI credentials.
///
/// On the fast path (read lock), returns cached credentials if:
/// - The TTL has not expired, AND
/// - For `ChatGptOAuth`, the access_token JWT is not expired.
///
/// On the slow path (write lock), performs a double-check, then:
/// - For `ChatGptOAuth`: attempts token refresh; falls back to full waterfall on failure.
/// - Otherwise: runs the full waterfall.
pub struct OpenAiCredentialCache {
    openai_api_key_command: Option<String>,
    ttl: Duration,
    inner: Arc<RwLock<Option<OpenAiCacheEntry>>>,
}

impl OpenAiCredentialCache {
    pub fn new(openai_api_key_command: Option<String>, ttl: Duration) -> Self {
        Self {
            openai_api_key_command,
            ttl,
            inner: Arc::new(RwLock::new(None)),
        }
    }

    /// Returns `true` if `creds` is a `ChatGptOAuth` whose access_token is expired.
    fn is_jwt_expired(creds: &OpenAiCredentialSource) -> bool {
        match creds {
            OpenAiCredentialSource::ChatGptOAuth { access_token, .. } => {
                is_token_expired(access_token)
            }
            _ => false,
        }
    }

    /// Get credentials, using the cache when possible.
    pub async fn get(&self) -> OpenAiCredentialSource {
        // Fast path: read lock
        {
            let guard = self.inner.read().await;
            if let Some(entry) = guard.as_ref() {
                let ttl_valid = entry.fetched_at.elapsed() < self.ttl;
                let jwt_ok = !Self::is_jwt_expired(&entry.credentials);
                if ttl_valid && jwt_ok {
                    return entry.credentials.clone();
                }
            }
        }

        // Slow path: write lock with double-check
        let mut guard = self.inner.write().await;

        // Double-check after acquiring write lock
        if let Some(entry) = guard.as_ref() {
            let ttl_valid = entry.fetched_at.elapsed() < self.ttl;
            let jwt_ok = !Self::is_jwt_expired(&entry.credentials);
            if ttl_valid && jwt_ok {
                return entry.credentials.clone();
            }
        }

        // Attempt token refresh for ChatGptOAuth if we have a stale entry
        if let Some(entry) = guard.as_ref()
            && let OpenAiCredentialSource::ChatGptOAuth {
                refresh_token,
                account_id,
                ..
            } = &entry.credentials
        {
            let refresh_token = refresh_token.clone();
            let account_id = account_id.clone();
            match refresh_chatgpt_token(&refresh_token).await {
                Ok((new_access, new_refresh)) => {
                    // Best-effort write back to disk; ignore errors
                    let _ = write_refreshed_tokens(&new_access, &new_refresh);
                    let refreshed = OpenAiCredentialSource::ChatGptOAuth {
                        access_token: new_access,
                        refresh_token: new_refresh,
                        account_id,
                    };
                    *guard = Some(OpenAiCacheEntry {
                        credentials: refreshed.clone(),
                        fetched_at: Instant::now(),
                    });
                    return refreshed;
                }
                Err(e) => {
                    tracing::warn!("OpenAI token refresh failed, falling back to waterfall: {e}");
                }
            }
        }

        // Full waterfall
        let creds = resolve_openai_credentials(self.openai_api_key_command.as_deref()).await;
        *guard = Some(OpenAiCacheEntry {
            credentials: creds.clone(),
            fetched_at: Instant::now(),
        });
        creds
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ─── Labels / is_none ────────────────────────────────────────────────────

    #[test]
    fn test_credential_source_labels() {
        assert_eq!(
            OpenAiCredentialSource::ChatGptOAuth {
                access_token: "at".into(),
                refresh_token: "rt".into(),
                account_id: "aid".into()
            }
            .label(),
            "ChatGPT OAuth"
        );
        assert_eq!(
            OpenAiCredentialSource::ApiKey("sk-openai".into()).label(),
            "OPENAI_API_KEY"
        );
        assert_eq!(OpenAiCredentialSource::None.label(), "none");
    }

    #[test]
    fn test_is_none() {
        assert!(OpenAiCredentialSource::None.is_none());
        assert!(!OpenAiCredentialSource::ApiKey("k".into()).is_none());
        assert!(
            !OpenAiCredentialSource::ChatGptOAuth {
                access_token: "a".into(),
                refresh_token: "r".into(),
                account_id: "id".into()
            }
            .is_none()
        );
    }

    // ─── auth.json parsing ───────────────────────────────────────────────────

    #[test]
    fn test_parse_chatgpt_oauth() {
        let json = r#"{
            "auth_mode": "chatgpt",
            "tokens": {
                "access_token": "eyJhbGciOiJSUzI1NiJ9.test.sig",
                "refresh_token": "rt-abc123",
                "account_id": "user-xyz"
            }
        }"#;
        let result = parse_codex_auth_file(json);
        assert_eq!(
            result,
            Some(OpenAiCredentialSource::ChatGptOAuth {
                access_token: "eyJhbGciOiJSUzI1NiJ9.test.sig".into(),
                refresh_token: "rt-abc123".into(),
                account_id: "user-xyz".into(),
            })
        );
    }

    #[test]
    fn test_parse_api_key_mode() {
        let json = r#"{
            "auth_mode": "apiKey",
            "OPENAI_API_KEY": "sk-proj-testkey123"
        }"#;
        let result = parse_codex_auth_file(json);
        assert_eq!(
            result,
            Some(OpenAiCredentialSource::ApiKey("sk-proj-testkey123".into()))
        );
    }

    #[test]
    fn test_parse_invalid_json() {
        let result = parse_codex_auth_file("not valid json at all!!");
        assert_eq!(result, None);
    }

    #[test]
    fn test_parse_missing_tokens() {
        // chatgpt mode but no tokens block → None
        let json = r#"{"auth_mode": "chatgpt"}"#;
        let result = parse_codex_auth_file(json);
        assert_eq!(result, None);
    }

    // ─── JWT helpers ─────────────────────────────────────────────────────────

    fn make_jwt(exp: i64) -> String {
        let header = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(r#"{"alg":"HS256","typ":"JWT"}"#);
        let payload_json = format!(r#"{{"sub":"test","exp":{exp}}}"#);
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&payload_json);
        // Fake signature segment
        format!("{header}.{payload}.fakesig")
    }

    #[test]
    fn test_jwt_exp_extraction() {
        let exp = 9_999_999_999i64;
        let token = make_jwt(exp);
        assert_eq!(jwt_exp(&token), Some(exp));
    }

    #[test]
    fn test_jwt_exp_invalid() {
        assert_eq!(jwt_exp("not.a.jwt"), None);
        assert_eq!(jwt_exp(""), None);
    }

    #[test]
    fn test_is_token_expired_future() {
        let token = make_jwt(9_999_999_999);
        assert!(!is_token_expired(&token));
    }

    #[test]
    fn test_is_token_expired_past() {
        let token = make_jwt(1_000_000_000);
        assert!(is_token_expired(&token));
    }

    // ─── Token roundtrip ─────────────────────────────────────────────────────

    #[test]
    fn test_write_refreshed_tokens_roundtrip() {
        use std::io::Write;
        // Use a temp directory so we don't touch ~/.codex/auth.json
        let tmp = tempfile::tempdir().unwrap();
        let codex_dir = tmp.path().join(".codex");
        std::fs::create_dir_all(&codex_dir).unwrap();
        let auth_path = codex_dir.join("auth.json");

        // Write an initial auth.json
        let initial = r#"{
            "auth_mode": "chatgpt",
            "tokens": {
                "access_token": "old_access",
                "refresh_token": "old_refresh",
                "account_id": "user-123"
            }
        }"#;
        {
            let mut f = std::fs::File::create(&auth_path).unwrap();
            f.write_all(initial.as_bytes()).unwrap();
        }

        // Directly call the file-update logic (same logic as write_refreshed_tokens
        // but with a custom path for testing)
        let contents = std::fs::read_to_string(&auth_path).unwrap();
        let mut auth: CodexAuthFile = serde_json::from_str(&contents).unwrap();
        let now = "2026-01-01T00:00:00+00:00";
        if let Some(tokens) = &mut auth.tokens {
            tokens.access_token = Some("new_access".to_string());
            tokens.refresh_token = Some("new_refresh".to_string());
            tokens.last_refresh = Some(now.to_string());
        }
        let updated = serde_json::to_string_pretty(&auth).unwrap();
        std::fs::write(&auth_path, &updated).unwrap();

        // Re-read and verify
        let result_contents = std::fs::read_to_string(&auth_path).unwrap();
        let result: CodexAuthFile = serde_json::from_str(&result_contents).unwrap();
        let tokens = result.tokens.as_ref().unwrap();
        assert_eq!(tokens.access_token.as_deref(), Some("new_access"));
        assert_eq!(tokens.refresh_token.as_deref(), Some("new_refresh"));
        assert_eq!(tokens.last_refresh.as_deref(), Some(now));
    }

    // ─── OpenAiCredentialCache ────────────────────────────────────────────────

    #[tokio::test]
    async fn test_openai_cache_returns_consistent() {
        let cache = OpenAiCredentialCache::new(None, Duration::from_secs(300));
        let first = cache.get().await;
        let second = cache.get().await;
        assert_eq!(first.label(), second.label());
    }
}
