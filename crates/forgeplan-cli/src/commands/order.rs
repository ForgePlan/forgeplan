use std::collections::HashSet;

use forgeplan_core::graph::topological;
use forgeplan_core::hints::{self, Hint};

use crate::commands::common;

/// `forgeplan order` — show artifacts in topological order (dependency order).
pub async fn run(json: bool) -> anyhow::Result<()> {
    let (_, source, _read_guard) = common::open_read_source(&[]).await?;
    let common::ReadSource::Captured(read) = &source;
    let all_relations = read.get_all_relations();
    let all_records = read.records();
    // For display: which are active
    let active_ids: HashSet<String> = all_records
        .iter()
        .filter(|r| r.status == "active")
        .map(|r| r.canonical_key.clone())
        .collect();
    // For blocking logic: resolved = active + deprecated + superseded
    let resolved_ids: HashSet<String> = all_records
        .iter()
        .filter(|r| matches!(r.status.as_str(), "active" | "deprecated" | "superseded"))
        .map(|r| r.canonical_key.clone())
        .collect();

    // Dogfood v0.32.1 MED bug: the per-line label hardcoded "draft" for every
    // non-active artifact, so a `deprecated`/`superseded`/`stale` artifact
    // printed as `(draft, ready)`. Map each id to its REAL status so the
    // label reflects the actual lifecycle state. Ids present in the relation
    // graph but absent from the store (cross-PR forward refs) fall back to
    // "unknown".
    let status_by_id: std::collections::HashMap<&str, &str> = all_records
        .iter()
        .map(|r| (r.canonical_key.as_str(), r.status.as_str()))
        .collect();
    let real_status = |id: &str| -> &str { status_by_id.get(id).copied().unwrap_or("unknown") };

    let result = topological::kahn_sort(&all_relations, &resolved_ids);
    let display_by_key: std::collections::HashMap<&str, &str> = all_records
        .iter()
        .map(|r| (r.canonical_key.as_str(), r.id.as_str()))
        .collect();
    let display = |key: &str| display_by_key.get(key).copied().unwrap_or(key).to_string();
    let display_list = |keys: &[String]| keys.iter().map(|key| display(key)).collect::<Vec<_>>();

    // PRD-071 contract: priority — fix cycles first, then activate ready
    // artifacts, else inspect order.
    let mut hints_vec: Vec<Hint> = Vec::new();
    if let Some(cycle) = result.cycles.first() {
        if let Some(first_id) = cycle.first() {
            hints_vec.push(
                Hint::warning(format!(
                    "Cycle includes {}; inspect the dependency",
                    display(first_id)
                ))
                .with_action(format!("forgeplan get {}", first_id)),
            );
        }
    } else if let Some(ready_id) = result
        .ready
        .iter()
        .find(|id| real_status(id) == "draft")
        .cloned()
    {
        hints_vec.push(
            Hint::suggestion(format!("Activate ready artifact {}", display(&ready_id)))
                .with_action(format!("forgeplan activate {}", ready_id)),
        );
    } else if let Some(id) = result.order.first() {
        hints_vec.push(
            Hint::info(format!(
                "Inspect first in topological order ({})",
                display(id)
            ))
            .with_action(format!("forgeplan get {}", id)),
        );
    }

    if json {
        let data = serde_json::json!({
            "order": display_list(&result.order),
            "canonical_order": result.order,
            "cycles": result.cycles.iter().map(|cycle| display_list(cycle)).collect::<Vec<_>>(),
            "canonical_cycles": result.cycles,
            "blocked": result.blocked.iter().map(|(id, deps)| serde_json::json!({"id": display(id), "canonical_key": id, "blocked_by": display_list(deps), "canonical_blocked_by": deps})).collect::<Vec<_>>(),
            "ready": display_list(&result.ready),
            "canonical_ready": result.ready,
            "_next_action": hints::primary_action(&hints_vec),
        });
        crate::json_envelope::emit_result(&data)?;
        return Ok(());
    }

    if !result.cycles.is_empty() {
        println!("  Warning: Cycles detected:");
        for cycle in &result.cycles {
            println!("    {}", display_list(cycle).join(" -> "));
        }
        println!();
    }

    if result.order.is_empty() {
        if result.cycles.is_empty() {
            println!("  No linked artifacts found. Use `forgeplan link` to create dependencies.");
            println!("Done.");
        } else {
            println!(
                "  No artifacts could be emitted because the dependency graph contains cycles."
            );
            let emitted: HashSet<&str> = result.order.iter().map(String::as_str).collect();
            let omitted = all_relations
                .iter()
                .filter(|(_, _, relation)| topological::is_structural_relation(relation))
                .flat_map(|(from, to, _)| [from.as_str(), to.as_str()])
                .filter(|id| !emitted.contains(id))
                .collect::<HashSet<_>>()
                .len();
            println!("  Omitted from order: {} artifact(s)", omitted);
            print!("{}", hints::render_next_action_line(&hints_vec));
        }
        return Ok(());
    }

    // Build lookup maps for O(1) display (avoids O(n²) scan)
    let blocked_map: std::collections::HashMap<&str, &Vec<String>> = result
        .blocked
        .iter()
        .map(|(id, deps)| (id.as_str(), deps))
        .collect();

    println!("  Artifacts in dependency order:");
    println!();
    for id in &result.order {
        let marker = if blocked_map.contains_key(id.as_str()) {
            "x"
        } else if active_ids.contains(id) {
            "v"
        } else {
            "o"
        };

        // Use the artifact's REAL lifecycle status (draft / active / deprecated
        // / superseded / stale / unknown) instead of assuming "draft" for every
        // non-active row. Active artifacts keep the bare "active" label; for
        // everything else we pair the real status with the readiness signal
        // (blocked-by vs ready).
        let lifecycle = real_status(id);
        let status: String = if let Some(blockers) = blocked_map.get(id.as_str()) {
            let names = display_list(blockers);
            format!("{}, blocked by {}", lifecycle, names.join(", "))
        } else if lifecycle == "active" {
            "active".to_string()
        } else {
            format!("{}, ready", lifecycle)
        };

        println!("    {} {} ({})", marker, display(id), status);
    }

    println!();
    let total = result.order.len();
    let active_count = result
        .order
        .iter()
        .filter(|id| active_ids.contains(*id) && !blocked_map.contains_key(id.as_str()))
        .count();
    let ready_count = result
        .ready
        .iter()
        .filter(|id| !active_ids.contains(*id))
        .count();
    let blocked_count = result
        .blocked
        .iter()
        .filter(|(id, _)| result.order.contains(id))
        .count();
    println!(
        "  Total: {}  Active: {}  Ready: {}  Blocked: {}",
        total, active_count, ready_count, blocked_count
    );
    let emitted: HashSet<&str> = result.order.iter().map(String::as_str).collect();
    let omitted = all_relations
        .iter()
        .filter(|(_, _, relation)| topological::is_structural_relation(relation))
        .flat_map(|(from, to, _)| [from.as_str(), to.as_str()])
        .filter(|id| !emitted.contains(id))
        .collect::<HashSet<_>>()
        .len();
    if omitted > 0 {
        let direct_unresolved = result
            .blocked
            .iter()
            .filter(|(id, _)| !emitted.contains(id.as_str()))
            .count();
        println!(
            "  Omitted from order: {} structural endpoint(s), including {} with unresolved direct prerequisites",
            omitted, direct_unresolved
        );
    }

    print!("{}", hints::render_next_action_line(&hints_vec));
    Ok(())
}
