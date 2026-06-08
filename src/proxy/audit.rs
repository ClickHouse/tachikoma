use std::path::{Path, PathBuf};
use std::time::Instant;

use chrono::Utc;
use serde::Serialize;
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;

/// One audit-log event. Serialized as JSONL.
#[derive(Debug, Clone, Serialize)]
pub struct AuditEvent {
    pub timestamp: String,
    pub method: String,
    pub route: String,
    pub path: String,
    pub upstream_status: Option<u16>,
    pub duration_ms: u64,
    pub bytes_in: Option<u64>,
    pub bytes_out: Option<u64>,
    pub credential_source: Option<String>,
}

/// Sender side of the audit log. Cheap to clone (Arc inside).
#[derive(Clone)]
pub struct AuditLog {
    tx: Option<std::sync::Arc<mpsc::UnboundedSender<AuditEvent>>>,
}

impl AuditLog {
    /// Disabled instance (no writes happen).
    pub fn disabled() -> Self {
        Self { tx: None }
    }

    /// Create and spawn the writer task using the default state path as base dir.
    /// Returns the cloneable handle.
    pub fn spawn() -> Self {
        let base = crate::state::FileStateStore::default_path();
        Self::spawn_with_base(base)
    }

    /// Create and spawn the writer task with an explicit base directory.
    /// Used in tests to avoid touching the real config directory.
    pub fn spawn_with_base(base: PathBuf) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(writer_task(rx, base));
        Self {
            tx: Some(std::sync::Arc::new(tx)),
        }
    }

    pub fn emit(&self, event: AuditEvent) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(event); // silent failure if receiver gone
        }
    }
}

fn audit_dir_for_base(base: &Path) -> PathBuf {
    base.join("logs")
}

fn current_path_for_base(base: &Path) -> PathBuf {
    let date = Utc::now().format("%Y-%m-%d").to_string();
    audit_dir_for_base(base).join(format!("proxy-audit-{date}.jsonl"))
}

async fn writer_task(mut rx: mpsc::UnboundedReceiver<AuditEvent>, base: PathBuf) {
    let dir = audit_dir_for_base(&base);
    let _ = tokio::fs::create_dir_all(&dir).await;
    let mut current_file: Option<(PathBuf, tokio::fs::File)> = None;

    while let Some(event) = rx.recv().await {
        let path = current_path_for_base(&base);
        if current_file.as_ref().map(|(p, _)| p) != Some(&path) {
            // Open / re-open for the new date.
            let f = tokio::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .await;
            match f {
                Ok(f) => current_file = Some((path.clone(), f)),
                Err(e) => {
                    tracing::warn!("audit log: failed to open {}: {e}", path.display());
                    continue;
                }
            }
        }
        if let Some((_, file)) = current_file.as_mut() {
            let mut line = match serde_json::to_string(&event) {
                Ok(s) => s,
                Err(e) => {
                    tracing::warn!("audit log: serialize failed: {e}");
                    continue;
                }
            };
            line.push('\n');
            if let Err(e) = file.write_all(line.as_bytes()).await {
                tracing::warn!("audit log: write failed: {e}");
            }
        }
    }
}

/// Helper used by handlers to build an event with a fresh timestamp + duration.
pub struct AuditTimer {
    started: Instant,
}

impl AuditTimer {
    pub fn start() -> Self {
        Self {
            started: Instant::now(),
        }
    }

    pub fn elapsed_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }
}

pub fn now_rfc3339() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_audit_event_serializes_to_jsonl() {
        let event = AuditEvent {
            timestamp: "2026-06-08T20:13:45.123Z".to_string(),
            method: "POST".to_string(),
            route: "anthropic".to_string(),
            path: "/v1/messages".to_string(),
            upstream_status: Some(200),
            duration_ms: 142,
            bytes_in: Some(1234),
            bytes_out: Some(5678),
            credential_source: Some("macOS Keychain".to_string()),
        };

        let json = serde_json::to_string(&event).unwrap();

        // Verify it's a single line (no newlines in JSON itself)
        assert!(!json.contains('\n'), "JSON must be a single line");

        // Verify key fields are present
        assert!(json.contains("\"timestamp\""), "missing timestamp");
        assert!(json.contains("\"method\""), "missing method");
        assert!(json.contains("\"route\""), "missing route");
        assert!(json.contains("\"path\""), "missing path");
        assert!(
            json.contains("\"upstream_status\""),
            "missing upstream_status"
        );
        assert!(json.contains("\"duration_ms\""), "missing duration_ms");
        assert!(json.contains("\"bytes_in\""), "missing bytes_in");
        assert!(json.contains("\"bytes_out\""), "missing bytes_out");
        assert!(
            json.contains("\"credential_source\""),
            "missing credential_source"
        );

        // Verify values
        assert!(json.contains("\"POST\""));
        assert!(json.contains("\"anthropic\""));
        assert!(json.contains("\"macOS Keychain\""));
        assert!(json.contains("200"));
        assert!(json.contains("142"));
    }

    #[test]
    fn test_audit_log_disabled_emits_nothing() {
        let log = AuditLog::disabled();

        // Should not panic when emitting events
        for _ in 0..10 {
            log.emit(AuditEvent {
                timestamp: now_rfc3339(),
                method: "GET".to_string(),
                route: "health".to_string(),
                path: "/health".to_string(),
                upstream_status: Some(200),
                duration_ms: 0,
                bytes_in: None,
                bytes_out: None,
                credential_source: None,
            });
        }

        // No tx means nothing was written — verified by absence of any file system side-effect
        assert!(log.tx.is_none());
    }

    #[tokio::test]
    async fn test_writer_task_creates_file() {
        let tmp = TempDir::new().unwrap();
        let base = tmp.path().to_path_buf();

        let log = AuditLog::spawn_with_base(base.clone());

        log.emit(AuditEvent {
            timestamp: now_rfc3339(),
            method: "GET".to_string(),
            route: "health".to_string(),
            path: "/health".to_string(),
            upstream_status: Some(200),
            duration_ms: 1,
            bytes_in: None,
            bytes_out: None,
            credential_source: None,
        });

        // Give the writer task time to consume the event and flush
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        let expected_path = current_path_for_base(&base);
        assert!(
            expected_path.exists(),
            "expected audit log file at {}",
            expected_path.display()
        );

        let contents = tokio::fs::read_to_string(&expected_path).await.unwrap();
        let lines: Vec<&str> = contents.lines().collect();
        assert_eq!(
            lines.len(),
            1,
            "expected exactly one line, got: {contents:?}"
        );

        // Verify it parses as valid JSON
        let parsed: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(parsed["route"], "health");
        assert_eq!(parsed["method"], "GET");
    }
}
