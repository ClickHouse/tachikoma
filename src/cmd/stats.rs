use std::collections::HashMap;
use std::path::PathBuf;

use chrono::{Duration, Utc};
use serde_json::json;

use crate::Result;
use crate::cli::output::{OutputMode, print_table};
use crate::state::{FileStateStore, StateStore};

/// Minimal audit event struct — only fields we need for aggregation.
/// Serde ignores unknown fields by default, so this works with the full JSONL schema.
#[derive(Debug, serde::Deserialize)]
pub(crate) struct AuditEventLite {
    pub(crate) route: String,
    pub(crate) path: String,
    pub(crate) credential_source: Option<String>,
    #[allow(dead_code)]
    pub(crate) upstream_status: Option<u16>,
    #[allow(dead_code)]
    pub(crate) timestamp: String,
}

/// Aggregated proxy statistics over a time window.
#[derive(Debug, Default)]
pub struct ProxyStats {
    pub total: u64,
    /// route → count
    pub by_route: HashMap<String, u64>,
    /// credential_source → count
    pub by_credential: HashMap<String, u64>,
    /// path → count
    pub by_path: HashMap<String, u64>,
}

/// Parse all audit events from the JSONL files covering the last `days` days.
/// Files that don't exist are silently skipped. Malformed lines are skipped with a warning.
pub(crate) fn read_audit_events(base: &std::path::Path, days: u64) -> Vec<AuditEventLite> {
    let logs_dir = base.join("logs");
    let now = Utc::now();
    let mut events = Vec::new();

    for day_offset in 0..days {
        let date = now - Duration::days(day_offset as i64);
        let filename = format!("proxy-audit-{}.jsonl", date.format("%Y-%m-%d"));
        let path = logs_dir.join(&filename);

        let contents = match std::fs::read_to_string(&path) {
            Ok(c) => c,
            Err(_) => continue, // file doesn't exist or isn't readable — skip silently
        };

        for line in contents.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            match serde_json::from_str::<AuditEventLite>(trimmed) {
                Ok(ev) => events.push(ev),
                Err(e) => {
                    tracing::warn!("stats: skipping malformed audit line: {e}");
                }
            }
        }
    }

    events
}

/// Aggregate a slice of events into `ProxyStats`.
pub(crate) fn aggregate_events(events: &[AuditEventLite]) -> ProxyStats {
    let mut stats = ProxyStats::default();

    for ev in events {
        stats.total += 1;
        *stats.by_route.entry(ev.route.clone()).or_insert(0) += 1;
        *stats.by_path.entry(ev.path.clone()).or_insert(0) += 1;
        if let Some(src) = &ev.credential_source {
            *stats.by_credential.entry(src.clone()).or_insert(0) += 1;
        }
    }

    stats
}

/// Format a `std::time::Duration`-like span (in whole seconds) as a human string.
/// Examples: "45m", "3h 12m", "1d", "2d 4h"
pub fn humanize_duration(total_secs: i64) -> String {
    if total_secs < 0 {
        return "0m".to_string();
    }
    let days = total_secs / 86400;
    let hours = (total_secs % 86400) / 3600;
    let mins = (total_secs % 3600) / 60;

    match (days, hours, mins) {
        (0, 0, m) => format!("{m}m"),
        (0, h, 0) => format!("{h}h"),
        (0, h, m) => format!("{h}h {m}m"),
        (d, 0, _) => format!("{d}d"),
        (d, h, _) => format!("{d}d {h}h"),
    }
}

/// Sort a HashMap by value descending, return top-N (key, count) pairs.
fn top_n(map: &HashMap<String, u64>, n: usize) -> Vec<(String, u64)> {
    let mut pairs: Vec<(String, u64)> = map.iter().map(|(k, v)| (k.clone(), *v)).collect();
    pairs.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    pairs.truncate(n);
    pairs
}

fn fmt_count(n: u64) -> String {
    // Simple thousands-separator formatting
    let s = n.to_string();
    let chars: Vec<char> = s.chars().collect();
    let mut result = String::new();
    for (i, ch) in chars.iter().enumerate() {
        if i > 0 && (chars.len() - i).is_multiple_of(3) {
            result.push(',');
        }
        result.push(*ch);
    }
    result
}

fn pct(part: u64, total: u64) -> String {
    if total == 0 {
        return "0.0%".to_string();
    }
    format!("{:.1}%", part as f64 / total as f64 * 100.0)
}

/// Resolve the audit log base directory using `FileStateStore::default_path()`.
fn default_audit_base() -> PathBuf {
    FileStateStore::default_path()
}

pub async fn run(
    vm_filter: Option<&str>,
    days: u64,
    state_store: &dyn StateStore,
    mode: OutputMode,
) -> Result<()> {
    let state = state_store.load().await?;

    let vms: Vec<_> = if let Some(filter) = vm_filter {
        state.vms.iter().filter(|v| v.name == filter).collect()
    } else {
        state.vms.iter().collect()
    };

    let now = Utc::now();

    // Read + aggregate audit events
    let base = default_audit_base();
    let events = read_audit_events(&base, days);
    let proxy_stats = aggregate_events(&events);

    match mode {
        OutputMode::Json => {
            // Build VM array
            let vm_array: Vec<serde_json::Value> = vms
                .iter()
                .map(|vm| {
                    let uptime_secs = (now - vm.created_at).num_seconds();
                    let idle_secs = (now - vm.last_used).num_seconds();
                    json!({
                        "name": vm.name,
                        "branch": vm.branch,
                        "status": format!("{:?}", vm.status).to_lowercase(),
                        "uptime": humanize_duration(uptime_secs),
                        "idle": humanize_duration(idle_secs),
                    })
                })
                .collect();

            // Build route breakdown
            let mut route_breakdown: Vec<serde_json::Value> = proxy_stats
                .by_route
                .iter()
                .map(|(route, count)| {
                    json!({
                        "route": route,
                        "count": count,
                        "pct": pct(*count, proxy_stats.total),
                    })
                })
                .collect();
            route_breakdown.sort_by(|a, b| {
                b["count"]
                    .as_u64()
                    .unwrap_or(0)
                    .cmp(&a["count"].as_u64().unwrap_or(0))
            });

            let top_creds: Vec<serde_json::Value> = top_n(&proxy_stats.by_credential, 5)
                .iter()
                .map(|(src, count)| json!({ "source": src, "count": count, "pct": pct(*count, proxy_stats.total) }))
                .collect();

            let top_paths: Vec<serde_json::Value> = top_n(&proxy_stats.by_path, 5)
                .iter()
                .map(|(p, count)| json!({ "path": p, "count": count }))
                .collect();

            let output = json!({
                "vms": vm_array,
                "proxy": {
                    "days": days,
                    "total_requests": proxy_stats.total,
                    "by_route": route_breakdown,
                    "top_credential_sources": top_creds,
                    "top_paths": top_paths,
                }
            });
            println!(
                "{}",
                serde_json::to_string_pretty(&output).unwrap_or_default()
            );
        }

        OutputMode::Human | OutputMode::Verbose => {
            // ── VMs section ──────────────────────────────────────────────
            println!("VMs ({} total)", vms.len());
            if vms.is_empty() {
                println!("  No VMs found.");
            } else {
                let headers = &["NAME", "STATUS", "UPTIME", "IDLE", "BRANCH"];
                let rows: Vec<Vec<String>> = vms
                    .iter()
                    .map(|vm| {
                        let uptime_secs = (now - vm.created_at).num_seconds();
                        let idle_secs = (now - vm.last_used).num_seconds();
                        vec![
                            vm.name.clone(),
                            format!("{:?}", vm.status).to_lowercase(),
                            humanize_duration(uptime_secs),
                            humanize_duration(idle_secs),
                            vm.branch.clone(),
                        ]
                    })
                    .collect();

                // Indent table by printing manually with 2-space prefix
                // Capture the table output by printing to indented rows
                let mut widths: Vec<usize> = headers.iter().map(|h| h.len()).collect();
                for row in &rows {
                    for (i, cell) in row.iter().enumerate() {
                        if i < widths.len() {
                            widths[i] = widths[i].max(cell.len());
                        }
                    }
                }
                let header_line: Vec<String> = headers
                    .iter()
                    .enumerate()
                    .map(|(i, h)| format!("{:<width$}", h, width = widths[i]))
                    .collect();
                println!("  {}", header_line.join("  "));
                let separator: Vec<String> = widths.iter().map(|w| "-".repeat(*w)).collect();
                println!("  {}", separator.join("  "));
                for row in &rows {
                    let line: Vec<String> = row
                        .iter()
                        .enumerate()
                        .map(|(i, cell)| {
                            let w = widths.get(i).copied().unwrap_or(0);
                            format!("{:<width$}", cell, width = w)
                        })
                        .collect();
                    println!("  {}", line.join("  "));
                }
            }

            // ── Proxy activity section ───────────────────────────────────
            println!();
            println!(
                "Proxy activity (last {} days, {} requests)",
                days,
                fmt_count(proxy_stats.total)
            );

            if proxy_stats.total == 0 {
                println!("  No proxy activity recorded.");
            } else {
                // Route breakdown
                let mut route_pairs = top_n(&proxy_stats.by_route, usize::MAX);
                route_pairs.sort_by_key(|p| std::cmp::Reverse(p.1));

                let route_headers = &["ROUTE", "COUNT", "%"];
                let route_rows: Vec<Vec<String>> = route_pairs
                    .iter()
                    .map(|(route, count)| {
                        vec![
                            route.clone(),
                            fmt_count(*count),
                            pct(*count, proxy_stats.total),
                        ]
                    })
                    .collect();
                print_table(mode, route_headers, &route_rows);

                // Top credential sources
                if !proxy_stats.by_credential.is_empty() {
                    println!();
                    println!("Top credential sources");
                    let cred_rows: Vec<Vec<String>> = top_n(&proxy_stats.by_credential, 5)
                        .iter()
                        .map(|(src, count)| {
                            vec![
                                src.clone(),
                                fmt_count(*count),
                                pct(*count, proxy_stats.total),
                            ]
                        })
                        .collect();
                    print_table(mode, &["SOURCE", "COUNT", "%"], &cred_rows);
                }

                // Top paths
                if !proxy_stats.by_path.is_empty() {
                    println!();
                    println!("Top paths");
                    let path_rows: Vec<Vec<String>> = top_n(&proxy_stats.by_path, 5)
                        .iter()
                        .map(|(p, count)| vec![p.clone(), fmt_count(*count)])
                        .collect();
                    print_table(mode, &["PATH", "COUNT"], &path_rows);
                }
            }

            // Note about --vm filter scope
            if vm_filter.is_some() {
                println!();
                println!(
                    "Note: proxy activity is global — the audit log does not tie requests to specific VMs."
                );
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── AuditEventLite parsing ──────────────────────────────────────────

    #[test]
    fn test_parse_audit_event() {
        let json = r#"{"timestamp":"2026-06-08T12:00:00.000Z","method":"POST","route":"anthropic","path":"/v1/messages","upstream_status":200,"duration_ms":142,"bytes_in":1234,"bytes_out":5678,"credential_source":"macOS Keychain"}"#;
        let ev: AuditEventLite = serde_json::from_str(json).unwrap();
        assert_eq!(ev.route, "anthropic");
        assert_eq!(ev.path, "/v1/messages");
        assert_eq!(ev.credential_source.as_deref(), Some("macOS Keychain"));
        assert_eq!(ev.upstream_status, Some(200));
    }

    #[test]
    fn test_parse_audit_event_ignores_extra_fields() {
        // Extra fields (e.g. future schema additions) must not cause parse failures
        let json = r#"{"timestamp":"2026-06-08T12:00:00.000Z","method":"GET","route":"health","path":"/health","upstream_status":200,"duration_ms":1,"bytes_in":null,"bytes_out":null,"credential_source":null,"extra_future_field":"ignored","another":42}"#;
        let ev: AuditEventLite = serde_json::from_str(json).unwrap();
        assert_eq!(ev.route, "health");
        assert!(ev.credential_source.is_none());
    }

    // ── Route aggregation ───────────────────────────────────────────────

    fn make_events(spec: &[(&str, &str, Option<&str>)]) -> Vec<AuditEventLite> {
        spec.iter()
            .map(|(route, path, cred)| AuditEventLite {
                route: route.to_string(),
                path: path.to_string(),
                credential_source: cred.map(|s| s.to_string()),
                upstream_status: Some(200),
                timestamp: "2026-06-08T00:00:00.000Z".to_string(),
            })
            .collect()
    }

    #[test]
    fn test_aggregate_routes() {
        let events = make_events(&[
            ("anthropic", "/v1/messages", Some("macOS Keychain")),
            ("anthropic", "/v1/messages", Some("macOS Keychain")),
            ("openai", "/openai/v1/responses", Some("~/.codex/auth.json")),
            ("health", "/health", None),
        ]);

        let stats = aggregate_events(&events);
        assert_eq!(stats.total, 4);
        assert_eq!(*stats.by_route.get("anthropic").unwrap(), 2);
        assert_eq!(*stats.by_route.get("openai").unwrap(), 1);
        assert_eq!(*stats.by_route.get("health").unwrap(), 1);
    }

    #[test]
    fn test_aggregate_credential_sources() {
        let events = make_events(&[
            ("anthropic", "/v1/messages", Some("macOS Keychain")),
            ("anthropic", "/v1/messages", Some("macOS Keychain")),
            ("anthropic", "/v1/messages", Some("macOS Keychain")),
            ("openai", "/openai/v1/responses", Some("~/.codex/auth.json")),
            ("health", "/health", None), // no credential source — should not appear
        ]);

        let stats = aggregate_events(&events);
        let top = top_n(&stats.by_credential, 5);
        assert_eq!(top.len(), 2);
        // Top entry should be macOS Keychain with count 3
        assert_eq!(top[0].0, "macOS Keychain");
        assert_eq!(top[0].1, 3);
        assert_eq!(top[1].0, "~/.codex/auth.json");
        assert_eq!(top[1].1, 1);
    }

    // ── Duration humanization ───────────────────────────────────────────

    #[test]
    fn test_format_duration_human() {
        assert_eq!(humanize_duration(0), "0m");
        assert_eq!(humanize_duration(30), "0m");
        assert_eq!(humanize_duration(60), "1m");
        assert_eq!(humanize_duration(3600), "1h");
        assert_eq!(humanize_duration(3660), "1h 1m");
        assert_eq!(humanize_duration(3 * 3600 + 12 * 60), "3h 12m");
        assert_eq!(humanize_duration(86400), "1d");
        assert_eq!(humanize_duration(86400 + 3600 * 4), "1d 4h");
        assert_eq!(humanize_duration(-10), "0m");
    }

    // ── fmt_count ───────────────────────────────────────────────────────

    #[test]
    fn test_fmt_count() {
        assert_eq!(fmt_count(0), "0");
        assert_eq!(fmt_count(999), "999");
        assert_eq!(fmt_count(1000), "1,000");
        assert_eq!(fmt_count(1234), "1,234");
        assert_eq!(fmt_count(1_000_000), "1,000,000");
    }

    // ── pct ─────────────────────────────────────────────────────────────

    #[test]
    fn test_pct() {
        assert_eq!(pct(0, 0), "0.0%");
        assert_eq!(pct(1, 1), "100.0%");
        assert_eq!(pct(1, 4), "25.0%");
        assert_eq!(pct(1100, 1234), "89.1%");
    }
}
