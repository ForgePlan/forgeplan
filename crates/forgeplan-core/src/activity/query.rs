//! Query layer on top of the append-only JSONL log.
//!
//! Streams through daily log files, filters by time/tool/status, and
//! returns parsed entries. Corrupted lines are skipped with a warning
//! so a malformed single entry never breaks the query.
//!
//! All reads are sequential — the log is small relative to LanceDB
//! (10k lines = ~5 MB) and we'd rather keep the format grep-friendly
//! than build an index.

use super::{ActivityEntry, LogHome, LogScope, ensure_scope, log_file_in};
use chrono::{DateTime, Duration, Utc};
#[cfg(test)]
use std::path::Path;
use tokio::io::AsyncBufReadExt;

/// Filters applied to an activity query.
#[derive(Debug, Clone, Default)]
pub struct QueryFilter {
    /// Only return entries with `ts` within this window from now.
    pub since: Option<Duration>,

    /// Only entries whose `tool` field exactly matches any of these names.
    /// Empty = no filter.
    pub tools: Vec<String>,

    /// Only entries whose `status` matches any of these. Empty = no filter.
    pub statuses: Vec<String>,

    /// Max number of entries to return (from the end — most recent).
    /// None = no cap.
    pub limit: Option<usize>,
}

/// Result of a query: parsed entries plus warnings about corrupted lines.
#[derive(Debug)]
pub struct QueryResult {
    pub entries: Vec<ActivityEntry>,
    pub total_scanned: usize,
    pub warnings: Vec<String>,
}

/// Run a query against the activity log. Reads today's file plus prior
/// days' files if `since` extends into them.
pub async fn query(
    home: &LogHome,
    scope: LogScope<'_>,
    filter: &QueryFilter,
) -> anyhow::Result<QueryResult> {
    // Same guard `append` uses, from the same captured home: a global
    // Project scope is refused before any legacy or new bucket is opened.
    ensure_scope(home, scope)?;
    let global = &home.global;
    let now = Utc::now();
    let threshold: Option<DateTime<Utc>> = filter.since.map(|d| now - d);

    // Determine which date-bucket files to scan. If `since` is 1 hour,
    // only today. If 48 hours, today + yesterday. Etc.
    let days_back: i64 = match filter.since {
        Some(d) => (d.num_seconds() / 86_400) + 1,
        None => 0, // only today's file if no since
    };

    let mut entries: Vec<ActivityEntry> = Vec::new();
    let mut total_scanned = 0usize;
    let mut warnings: Vec<String> = Vec::new();
    let mut seen_files = Vec::new();

    // Scan from oldest to newest so output is naturally chronological.
    let start_day = days_back.max(0);
    for days_ago in (0..=start_day).rev() {
        let ts = now - Duration::days(days_ago);
        let mut paths = vec![log_file_in(global, scope, ts)?];
        let legacy_dir = match scope {
            LogScope::Project(workspace) => Some(workspace.join("logs")),
            LogScope::Server => Some(global.join("logs")),
            LogScope::Constellation { .. } => None,
        };
        if let Some(dir) = legacy_dir {
            let legacy = dir.join(format!("tools-{}.jsonl", ts.format("%Y-%m-%d")));
            paths.push(legacy);
        }
        for path in paths {
            let opened = if let Ok(relative) = path.strip_prefix(global) {
                match home.root_for_read()? {
                    Some(root) => {
                        crate::constellation::source_root::open_activity_read(&root, relative)
                    }
                    None => Err(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        "global activity root absent",
                    )),
                }
            } else {
                std::fs::File::open(&path)
            };
            let file = match opened {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            let identity = crate::constellation::source_root::opened_file_identity(&file)?;
            if seen_files.iter().any(|(seen, _)| *seen == identity) {
                continue;
            }
            seen_files.push((identity, file.try_clone()?));
            let file = tokio::fs::File::from_std(file);
            let reader = tokio::io::BufReader::new(file);
            let mut lines = reader.lines();
            let mut line_no = 0usize;
            while let Some(line) = lines.next_line().await? {
                line_no += 1;
                total_scanned += 1;
                if line.trim().is_empty() {
                    continue;
                }
                match serde_json::from_str::<ActivityEntry>(&line) {
                    Ok(entry) => {
                        if matches(&entry, filter, threshold) {
                            entries.push(entry);
                        }
                    }
                    Err(e) => {
                        warnings.push(format!(
                            "parse error in {}:{}: {}",
                            path.display(),
                            line_no,
                            e
                        ));
                    }
                }
            }
        }
    }

    entries.sort_by(|a, b| a.ts.cmp(&b.ts));
    // Apply limit — keep most recent.
    if let Some(limit) = filter.limit
        && entries.len() > limit
    {
        let drop = entries.len() - limit;
        entries.drain(..drop);
    }

    Ok(QueryResult {
        entries,
        total_scanned,
        warnings,
    })
}

#[cfg(test)]
async fn query_in(
    global: &Path,
    scope: LogScope<'_>,
    filter: &QueryFilter,
) -> anyhow::Result<QueryResult> {
    query(&LogHome::for_test_global(global)?, scope, filter).await
}

fn matches(entry: &ActivityEntry, filter: &QueryFilter, threshold: Option<DateTime<Utc>>) -> bool {
    if let Some(threshold) = threshold {
        match DateTime::parse_from_rfc3339(&entry.ts) {
            Ok(ts) => {
                if ts.with_timezone(&Utc) < threshold {
                    return false;
                }
            }
            Err(_) => return false, // unparseable ts => skip
        }
    }
    if !filter.tools.is_empty() && !filter.tools.iter().any(|t| t == &entry.tool) {
        return false;
    }
    if !filter.statuses.is_empty() && !filter.statuses.iter().any(|s| s == &entry.status) {
        return false;
    }
    true
}

/// Per-tool statistics across the filtered entry set.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ToolStats {
    pub tool: String,
    pub count: usize,
    pub err_count: usize,
    pub p50_ms: u64,
    pub p95_ms: u64,
    pub total_ms: u64,
}

/// Compute aggregated per-tool statistics.
pub fn compute_stats(entries: &[ActivityEntry]) -> Vec<ToolStats> {
    use std::collections::BTreeMap;
    let mut by_tool: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    let mut errors_by_tool: BTreeMap<String, usize> = BTreeMap::new();

    for e in entries {
        by_tool
            .entry(e.tool.clone())
            .or_default()
            .push(e.duration_ms);
        if e.status != super::status::OK {
            *errors_by_tool.entry(e.tool.clone()).or_default() += 1;
        }
    }

    let mut out: Vec<ToolStats> = Vec::with_capacity(by_tool.len());
    for (tool, mut durations) in by_tool {
        durations.sort_unstable();
        let count = durations.len();
        let total_ms: u64 = durations.iter().sum();
        let p50 = percentile(&durations, 50.0);
        let p95 = percentile(&durations, 95.0);
        out.push(ToolStats {
            tool: tool.clone(),
            count,
            err_count: *errors_by_tool.get(&tool).unwrap_or(&0),
            p50_ms: p50,
            p95_ms: p95,
            total_ms,
        });
    }
    // Sort by total time descending — puts costliest tools first.
    // Use `sort_by_key` with `Reverse` per clippy 1.95 `unnecessary_sort_by`.
    out.sort_by_key(|s| std::cmp::Reverse(s.total_ms));
    out
}

fn percentile(sorted: &[u64], p: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let rank = (p / 100.0 * sorted.len() as f64).ceil() as usize;
    let idx = rank.saturating_sub(1).min(sorted.len() - 1);
    sorted[idx]
}

#[cfg(test)]
mod tests {
    use super::super::{append_in, make_entry, status};
    use super::*;
    use tempfile::TempDir;

    #[tokio::test]
    async fn query_deduplicates_physical_files_across_dates_not_equal_events() {
        let tmp = TempDir::new().unwrap();
        let global = tmp.path().join("home/.forgeplan");
        let project = tmp.path().join("project/.forgeplan");
        let scope = LogScope::Project(&project);
        let now = Utc::now();
        let today = log_file_in(&global, scope, now).unwrap();
        let yesterday = log_file_in(&global, scope, now - Duration::days(1)).unwrap();
        let legacy = project.join("logs");
        std::fs::create_dir_all(today.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&legacy).unwrap();
        let entry = make_entry(
            "same-event",
            &serde_json::json!({}),
            17,
            status::OK,
            &project,
            None,
            false,
        );
        let line = format!("{}\n", serde_json::to_string(&entry).unwrap());
        std::fs::write(&today, &line).unwrap();
        let old_today = legacy.join(format!("tools-{}.jsonl", now.format("%Y-%m-%d")));
        let old_yesterday = legacy.join(format!(
            "tools-{}.jsonl",
            (now - Duration::days(1)).format("%Y-%m-%d")
        ));
        std::fs::hard_link(&today, &old_today).unwrap();
        std::fs::hard_link(&today, &yesterday).unwrap();
        std::fs::write(&old_yesterday, &line).unwrap();
        let result = query_in(
            &global,
            scope,
            &QueryFilter {
                since: Some(Duration::hours(48)),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(result.total_scanned, 2);
        assert_eq!(
            result
                .entries
                .iter()
                .map(|entry| entry.tool.as_str())
                .collect::<Vec<_>>(),
            vec!["same-event", "same-event"]
        );
        assert_eq!(compute_stats(&result.entries)[0].total_ms, 34);
        assert_eq!(std::fs::read(&old_today).unwrap(), line.as_bytes());
        assert_eq!(std::fs::read(&old_yesterday).unwrap(), line.as_bytes());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn global_root_and_alias_are_refused_as_project_logs() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let global = tmp.path().join("home/.forgeplan");
        let logs = global.join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        let entry = make_entry(
            "server-history",
            &serde_json::json!({}),
            1,
            status::OK,
            &global,
            None,
            false,
        );
        let legacy = logs.join(format!("tools-{}.jsonl", Utc::now().format("%Y-%m-%d")));
        let bytes = format!("{}\n", serde_json::to_string(&entry).unwrap());
        std::fs::write(&legacy, &bytes).unwrap();
        let alias = tmp.path().join("alias");
        symlink(&global, &alias).unwrap();
        for path in [&global, &alias] {
            assert!(
                query_in(&global, LogScope::Project(path), &QueryFilter::default())
                    .await
                    .is_err()
            );
            assert!(
                append_in(&global, LogScope::Project(path), &entry)
                    .await
                    .is_err()
            );
        }
        let server = query_in(&global, LogScope::Server, &QueryFilter::default())
            .await
            .unwrap();
        assert_eq!(server.entries[0].tool, "server-history");
        assert_eq!(std::fs::read(&legacy).unwrap(), bytes.as_bytes());
        assert!(!logs.join("projects").exists());
    }

    #[tokio::test]
    async fn scoped_logs_merge_legacy_without_mutating_it() {
        let tmp = TempDir::new().unwrap();
        let global = tmp.path().join("home/.forgeplan");
        tokio::fs::create_dir_all(global.parent().unwrap())
            .await
            .unwrap();
        let project = tmp.path().join("project/.forgeplan");
        let other = tmp.path().join("other/.forgeplan");
        let registry = global.join("constellations.yaml");
        let legacy = project
            .join("logs")
            .join(format!("tools-{}.jsonl", Utc::now().format("%Y-%m-%d")));
        tokio::fs::create_dir_all(legacy.parent().unwrap())
            .await
            .unwrap();
        let mut old = make_entry(
            "old",
            &serde_json::json!({"secret":"hidden"}),
            7,
            status::OK,
            &project,
            None,
            false,
        );
        old.ts = (Utc::now() - Duration::minutes(2)).to_rfc3339();
        let prefix = format!("{}\nnot-json\n", serde_json::to_string(&old).unwrap());
        tokio::fs::write(&legacy, &prefix).await.unwrap();
        let entry = make_entry(
            "new",
            &serde_json::json!({"secret":"hidden"}),
            11,
            status::TOOL_ERR,
            &project,
            None,
            false,
        );
        let scopes = [
            LogScope::Project(&project),
            LogScope::Project(&other),
            LogScope::Constellation {
                registry: &registry,
                name: "../../escape",
            },
            LogScope::Constellation {
                registry: &registry,
                name: "other",
            },
            LogScope::Server,
        ];
        let mut paths = Vec::new();
        for scope in scopes {
            append_in(&global, scope, &entry).await.unwrap();
            let path = log_file_in(&global, scope, Utc::now()).unwrap();
            assert!(path.starts_with(global.join("logs")));
            assert!(!paths.contains(&path));
            let bytes = tokio::fs::read(&path).await.unwrap();
            assert!(!String::from_utf8_lossy(&bytes).contains("hidden"));
            let parsed: ActivityEntry = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(parsed.tool, "new");
            paths.push(path);
        }
        let result = query_in(&global, scopes[0], &QueryFilter::default())
            .await
            .unwrap();
        assert_eq!(
            result
                .entries
                .iter()
                .map(|e| e.tool.as_str())
                .collect::<Vec<_>>(),
            vec!["old", "new"]
        );
        assert_eq!(result.total_scanned, 3);
        assert_eq!(result.warnings.len(), 1);
        assert_eq!(tokio::fs::read(&legacy).await.unwrap(), prefix.as_bytes());
        let filtered = query_in(
            &global,
            scopes[0],
            &QueryFilter {
                statuses: vec![status::TOOL_ERR.into()],
                limit: Some(1),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(filtered.entries[0].tool, "new");
        let stats = compute_stats(&filtered.entries);
        assert_eq!(
            (stats[0].count, stats[0].err_count, stats[0].total_ms),
            (1, 1, 11)
        );
        for scope in &scopes[1..] {
            let result = query_in(&global, *scope, &QueryFilter::default())
                .await
                .unwrap();
            assert_eq!(
                result
                    .entries
                    .iter()
                    .map(|e| e.tool.as_str())
                    .collect::<Vec<_>>(),
                vec!["new"]
            );
        }
    }

    fn global(ws: &Path) -> std::path::PathBuf {
        ws.parent().unwrap().join(".global-for-test")
    }

    async fn append(ws: &Path, entry: &ActivityEntry) -> anyhow::Result<()> {
        append_in(&global(ws), LogScope::Project(ws), entry).await
    }

    async fn query(ws: &Path, filter: &QueryFilter) -> anyhow::Result<QueryResult> {
        query_in(&global(ws), LogScope::Project(ws), filter).await
    }

    fn log_file_for(ws: &Path, at: DateTime<Utc>) -> std::path::PathBuf {
        log_file_in(&global(ws), LogScope::Project(ws), at).unwrap()
    }

    async fn seed(ws: &Path, n: usize, tool: &str, status_str: &str, duration: u64) {
        for _ in 0..n {
            let entry = make_entry(
                tool,
                &serde_json::json!({}),
                duration,
                status_str,
                ws,
                None,
                false,
            );
            append(ws, &entry).await.unwrap();
        }
    }

    #[tokio::test]
    async fn empty_workspace_returns_empty_result() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join(".forgeplan");
        let r = query(&ws, &QueryFilter::default()).await.unwrap();
        assert_eq!(r.entries.len(), 0);
        assert_eq!(r.total_scanned, 0);
    }

    #[tokio::test]
    async fn since_filter_scopes_time_window() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join(".forgeplan");
        seed(&ws, 3, "forgeplan_health", status::OK, 10).await;

        let r = query(
            &ws,
            &QueryFilter {
                since: Some(Duration::hours(1)),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(r.entries.len(), 3);
    }

    #[tokio::test]
    async fn tool_filter_matches_exact_name() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join(".forgeplan");
        seed(&ws, 2, "forgeplan_health", status::OK, 10).await;
        seed(&ws, 3, "forgeplan_score", status::OK, 20).await;

        let r = query(
            &ws,
            &QueryFilter {
                tools: vec!["forgeplan_score".into()],
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(r.entries.len(), 3);
        assert!(r.entries.iter().all(|e| e.tool == "forgeplan_score"));
    }

    #[tokio::test]
    async fn status_filter_selects_errors() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join(".forgeplan");
        seed(&ws, 2, "forgeplan_health", status::OK, 10).await;
        seed(&ws, 1, "forgeplan_reason", status::TOOL_ERR, 5000).await;

        let r = query(
            &ws,
            &QueryFilter {
                statuses: vec![status::TOOL_ERR.into()],
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(r.entries.len(), 1);
        assert_eq!(r.entries[0].status, "tool_err");
    }

    #[tokio::test]
    async fn limit_keeps_most_recent() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join(".forgeplan");
        for i in 0..5u64 {
            let entry = make_entry(
                "forgeplan_health",
                &serde_json::json!({"n": i}),
                i,
                status::OK,
                &ws,
                None,
                false,
            );
            append(&ws, &entry).await.unwrap();
        }
        let r = query(
            &ws,
            &QueryFilter {
                limit: Some(2),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(r.entries.len(), 2);
        // Two most recent = durations 3 and 4.
        assert_eq!(r.entries[0].duration_ms, 3);
        assert_eq!(r.entries[1].duration_ms, 4);
    }

    #[tokio::test]
    async fn corrupted_line_is_reported_in_warnings() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join(".forgeplan");
        // Write one good + one corrupt + one good line directly.
        let path = log_file_for(&ws, Utc::now());
        tokio::fs::create_dir_all(path.parent().unwrap())
            .await
            .unwrap();
        let good = make_entry(
            "forgeplan_health",
            &serde_json::json!({}),
            1,
            status::OK,
            &ws,
            None,
            false,
        );
        let good_line = serde_json::to_string(&good).unwrap();
        let mixed = format!("{good_line}\n{{truncated json without closing\n{good_line}\n");
        tokio::fs::write(&path, mixed).await.unwrap();

        let r = query(&ws, &QueryFilter::default()).await.unwrap();
        assert_eq!(r.entries.len(), 2, "two good lines recovered");
        assert_eq!(r.warnings.len(), 1);
        assert!(r.warnings[0].contains("parse error"));
    }

    #[test]
    fn stats_computes_percentiles() {
        let entries: Vec<ActivityEntry> = (1..=100)
            .map(|i| ActivityEntry {
                ts: "2026-04-18T00:00:00.000Z".into(),
                tool: "forgeplan_health".into(),
                args_hash: "x".repeat(12),
                duration_ms: i as u64,
                status: "ok".into(),
                workspace: "/tmp".into(),
                client_info: None,
                args: None,
            })
            .collect();
        let s = compute_stats(&entries);
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].count, 100);
        assert_eq!(s[0].p50_ms, 50);
        assert_eq!(s[0].p95_ms, 95);
    }

    #[test]
    fn stats_counts_errors_separately() {
        let entries = vec![
            ActivityEntry {
                ts: "2026-04-18T00:00:00.000Z".into(),
                tool: "forgeplan_reason".into(),
                args_hash: "x".repeat(12),
                duration_ms: 5000,
                status: "ok".into(),
                workspace: "/tmp".into(),
                client_info: None,
                args: None,
            },
            ActivityEntry {
                ts: "2026-04-18T00:00:01.000Z".into(),
                tool: "forgeplan_reason".into(),
                args_hash: "x".repeat(12),
                duration_ms: 100,
                status: "tool_err".into(),
                workspace: "/tmp".into(),
                client_info: None,
                args: None,
            },
        ];
        let s = compute_stats(&entries);
        assert_eq!(s[0].count, 2);
        assert_eq!(s[0].err_count, 1);
    }
}
