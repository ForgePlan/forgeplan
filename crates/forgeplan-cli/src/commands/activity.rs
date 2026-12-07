//! `forgeplan activity` — query the activity log (PRD-054).
//!
//! CLI parity for the `forgeplan_activity` MCP tool. Streams the
//! append-only JSONL records at `.forgeplan/logs/tools-YYYY-MM-DD.jsonl`,
//! applies time / tool / status filters, and prints either pretty JSON
//! or a compact human-readable table.

use chrono::Duration;
use console::style;
use forgeplan_core::activity::query::{QueryFilter, query};
use forgeplan_core::activity::{FederationIdentity, LogScope};
use forgeplan_core::constellation::registry;
use forgeplan_core::hints::{self, Hint};
use forgeplan_core::workspace;

/// Run the activity query. Mirrors `ActivityQueryParams` in the MCP server:
/// - `since_hours` clamped 1..=720 (default 24)
/// - `tool` is comma-separated; empty list = no filter
/// - `status` is one of `ok` / `tool_err` / `rpc_err`; empty = all
/// - `limit` clamped 1..=5000 (default 500)
pub async fn run(
    since_hours: u32,
    tool: Option<&str>,
    status: Option<&str>,
    limit: u32,
    json: bool,
    constellation: Option<&str>,
    server: bool,
) -> anyhow::Result<()> {
    let ws =
        if constellation.is_none() && !server {
            let cwd = std::env::current_dir()?;
            Some(workspace::find_workspace(&cwd).ok_or_else(|| {
                anyhow::anyhow!("No .forgeplan/ found. Run `forgeplan init` first.")
            })?)
        } else {
            None
        };
    if server && constellation.is_some() {
        anyhow::bail!("--server and --constellation are mutually exclusive");
    }
    let registry_identity = if constellation.is_some() {
        Some(FederationIdentity::new(&registry::default_registry_path()?)?)
    } else {
        None
    };
    let scope = match (ws.as_deref(), registry_identity.as_ref(), constellation) {
        (Some(ws), _, _) => LogScope::Project(ws),
        (_, Some(identity), Some(name)) => LogScope::Constellation {
            registry: identity.as_path(),
            name,
        },
        _ => LogScope::Server,
    };
    if let Some(ws) = ws.as_deref() {
        workspace::ensure_project_workspace_dir(ws)?;
        workspace::load_config(ws)?;
    }

    let since = since_hours.clamp(1, 720);
    let limit = limit.clamp(1, 5000) as usize;

    let tools: Vec<String> = tool
        .map(|s| {
            s.split(',')
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty())
                .collect()
        })
        .unwrap_or_default();

    let statuses: Vec<String> = status
        .filter(|s| !s.is_empty())
        .map(|s| vec![s.to_string()])
        .unwrap_or_default();

    let filter = QueryFilter {
        since: Some(Duration::hours(since as i64)),
        tools,
        statuses,
        limit: Some(limit),
    };

    let home = forgeplan_core::activity::LogHome::for_current_user()?;
    let result = query(&home, scope, &filter).await?;

    // Build hints — actionable next step depending on whether results are present.
    //
    // Dogfood v0.32.1 fix: don't tell the caller to "try a wider window:
    // --since-hours 720" when they're ALREADY at (or above) the 720h ceiling.
    // After the clamp above, `since == 720` means the caller requested >= 720,
    // so the widen-window hint would be self-referential. Emit a terminal
    // `Done.` instead.
    let at_max_window = since >= 720;
    let mut hint_list: Vec<Hint> = Vec::new();
    if result.entries.is_empty() {
        if !at_max_window {
            hint_list.push(
                Hint::info("Try a wider window")
                    .with_action("forgeplan activity --since-hours 720".to_string()),
            );
        }
    } else {
        hint_list.push(
            Hint::info("See aggregated stats")
                .with_action(format!("forgeplan activity-stats --since-hours {since}")),
        );
    }

    if json {
        let payload = serde_json::json!({
            "entries": result.entries,
            "total_scanned": result.total_scanned,
            "returned": result.entries.len(),
            "warnings": result.warnings,
            "since_hours": since,
            "_next_action": hints::primary_action(&hint_list),
            "hints": hint_list,
        });
        crate::json_envelope::emit_result(&payload)?;
        return Ok(());
    }

    // Human-readable table — Forge tone, no emoji.
    if result.entries.is_empty() {
        if at_max_window {
            // Already at the 720h ceiling — no wider window to suggest.
            println!(
                "No tool calls in the last {since} hour(s) — that's the maximum \
                 window (30 days)."
            );
        } else {
            println!(
                "No tool calls in the last {since} hour(s). Try a wider window: \
                 `--since-hours 720` for the last 30 days."
            );
        }
        if !result.warnings.is_empty() {
            println!();
            println!("{}", style("Warnings:").yellow().bold());
            for w in &result.warnings {
                println!("  - {w}");
            }
        }
        if at_max_window {
            println!();
            println!("Done.");
        } else {
            print!("{}", hints::render_next_action_line(&hint_list));
        }
        return Ok(());
    }

    println!(
        "{}",
        style(format!(
            "Activity log — last {since}h, {} entries (scanned {})",
            result.entries.len(),
            result.total_scanned
        ))
        .bold()
    );
    println!("{}", style("─".repeat(80)).dim());
    println!(
        "{:<24}  {:<32}  {:<10}  {:>8}",
        style("TIMESTAMP").dim(),
        style("TOOL").dim(),
        style("STATUS").dim(),
        style("MS").dim(),
    );
    for e in &result.entries {
        let status_styled = match e.status.as_str() {
            "ok" => style(&e.status).green().to_string(),
            "tool_err" | "rpc_err" => style(&e.status).red().to_string(),
            _ => e.status.clone(),
        };
        // Trim ts to seconds for compactness.
        let ts_short = e.ts.split('.').next().unwrap_or(&e.ts).to_string();
        println!(
            "{:<24}  {:<32}  {:<10}  {:>8}",
            ts_short, e.tool, status_styled, e.duration_ms
        );
    }

    if !result.warnings.is_empty() {
        println!();
        println!("{}", style("Warnings:").yellow().bold());
        for w in &result.warnings {
            println!("  - {w}");
        }
    }

    print!("{}", hints::render_next_action_line(&hint_list));

    Ok(())
}
