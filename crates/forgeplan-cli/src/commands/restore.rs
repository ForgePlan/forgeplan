//! `forgeplan restore <ID>` — recover a soft-deleted artifact (PRD-055).
//!
//! CLI parity for the `forgeplan_restore` MCP tool. Reads the most
//! recent non-consumed receipt for the given ID from
//! `.forgeplan/trash/`, and reverses the destructive op (delete /
//! supersede / deprecate). Refuses if the ID is now occupied by a
//! different artifact (manual resolution required).

use console::style;
use forgeplan_core::hints::{self, Hint};
use forgeplan_core::undo;

use crate::commands::common;

/// Run restore for a specific artifact ID.
pub async fn run(id: &str, json: bool) -> anyhow::Result<()> {
    let (ws, lock, store) = common::open_store_locked_tolerating_constellation().await?;

    // PROB-060 Phase 2.5: resolve receipt by display id OR slug. The
    // artifact is no longer in the main store (soft-deleted), so we
    // cannot use `store.resolve_id` here — receipts carry their own
    // identity (snapshot.id is canonical display id; snapshot.slug is
    // optional canonical slug captured at delete time).
    let receipt = match undo::find_latest_for(&ws, id).await? {
        Some(r) => Some(r),
        None => undo::find_latest_for_slug(&ws, id).await?,
    };
    let receipt = match receipt {
        Some(r) => r,
        None => {
            // PRD-071 contract: error path — direct user to widest activity
            // window so they can inspect what destructive ops exist.
            let fix_hints: Vec<Hint> = vec![
                Hint::warning(format!("No non-consumed receipt for {id}")).with_action(
                    "forgeplan activity --tool forgeplan_delete,\
                         forgeplan_supersede,forgeplan_deprecate --since-hours 720"
                        .to_string(),
                ),
            ];

            if json {
                let payload = serde_json::json!({
                    "ok": false,
                    "error": format!("No non-consumed receipt found for {id}"),
                    "_next_action": hints::primary_action(&fix_hints),
                });
                let details = serde_json::Map::from_iter([(
                    "_next_action".into(),
                    serde_json::json!(hints::primary_action(&fix_hints)),
                )]);
                crate::json_envelope::emit_failure(
                    &payload,
                    "receipt_not_found",
                    "No non-consumed receipt found",
                    &details,
                )?;
                eprintln!("Error: No non-consumed receipt found for {id}");
            } else {
                eprintln!(
                    "{} No non-consumed receipt found for `{}`.",
                    style("Error:").red().bold(),
                    id
                );
                if let Some(fix) = hints::primary_action(&fix_hints) {
                    eprintln!("Fix: {}", fix);
                }
            }
            std::process::exit(1);
        }
    };
    undo::restore::preflight_restore_with_target(&ws, &lock, &receipt, None).await?;
    drop(store);
    let store = common::prepare_store_locked_checked(&ws, &lock, &[]).await?;
    undo::restore::preflight_restore_with_target(&ws, &lock, &receipt, None).await?;

    // The restore itself is the store-free sibling on a migrated workspace:
    // the artifact comes back as canonical markdown, and the derived row is
    // published by the reconcile pass below. Receipts are written by `delete`
    // on BOTH layouts, so refusing here would make the recovery path `delete`
    // prints a lie.
    common::ensure_ordinary_mutation_allowed(&ws)?;
    // Lazy TTL purge — best-effort, never fails the command. Mirrors
    // the MCP tool's defense against unbounded receipt accumulation.
    let ws_clone = ws.clone();
    tokio::spawn(async move {
        let _ = undo::purge_expired(&ws_clone, undo::DEFAULT_TTL_DAYS).await;
    });
    let attempt = match &store {
        Some(store) => undo::restore::apply_restore(&ws, &lock, store, &receipt)
            .await
            .map_err(|e| common::describe_possible_legacy_partial_commit(true, e)),
        None => undo::restore::apply_restore_file_first(&ws, &lock, &receipt).await,
    };
    let report = match attempt {
        Ok(report) => report,
        Err(_error)
            if json
                && crate::json_envelope::selected_version()
                    == Some(crate::json_envelope::JsonVersion::V2) =>
        {
            let message = "restore outcome is unknown; inspect the receipt and canonical artifact before retrying";
            let legacy = serde_json::json!({"ok": false, "error": message});
            let details = serde_json::Map::from_iter([
                ("restore_state".into(), serde_json::json!("unknown")),
                ("artifact_id".into(), serde_json::json!(receipt.snapshot.id)),
            ]);
            crate::json_envelope::emit_failure(&legacy, "restore_failed", message, &details)?;
            eprintln!("Error: {message}");
            std::process::exit(1);
        }
        Err(error) => return Err(error),
    };
    let op_str = match report.op {
        undo::DestructiveOp::Delete => "delete",
        undo::DestructiveOp::Supersede => "supersede",
        undo::DestructiveOp::Deprecate => "deprecate",
    };

    // PRD-071: post-restore the artifact is in its previous state — show
    // it so the agent can verify and decide what to do next.
    let next_hints: Vec<Hint> = vec![
        Hint::info("Restored — verify state")
            .with_action(format!("forgeplan get {}", report.artifact_id)),
    ];

    let migrated = store.is_none();
    drop(store);
    drop(lock);
    let mut reconcile_failed = false;
    let index_pending = if migrated {
        common::note_constellation_owns_index();
        match common::reconcile_after_file_mutation(&ws).await {
            Ok(_) => false,
            Err(error) => {
                let (state, generation) = match &error {
                    common::PostCommitReconcileError::Busy(_) => ("busy", None),
                    common::PostCommitReconcileError::DiagnosticBlocked { generation_id } => {
                        ("diagnostic_blocked", Some(generation_id.as_str()))
                    }
                    common::PostCommitReconcileError::Failed(_) => ("failed", None),
                };
                let message = "restore committed, but index reconciliation was not confirmed";
                if json
                    && crate::json_envelope::selected_version()
                        == Some(crate::json_envelope::JsonVersion::V2)
                {
                    let legacy = serde_json::json!({"ok": false, "error": message});
                    let serde_json::Value::Object(details) = serde_json::json!({
                        "restore_state": "committed", "artifact_id": report.artifact_id,
                        "reconcile_state": state, "generation_id": generation,
                    }) else {
                        unreachable!()
                    };
                    crate::json_envelope::emit_failure(
                        &legacy,
                        "restore_failed",
                        message,
                        &details,
                    )?;
                    eprintln!("Error: {message} ({state})");
                    std::process::exit(1);
                }
                eprintln!("Error: {message} ({state})");
                if let Some(generation) = generation {
                    eprintln!("Diagnostic generation: {generation}");
                }
                reconcile_failed = true;
                true
            }
        }
    } else {
        if let Err(error) = common::drain_legacy_semantic_after_mutation(&ws).await {
            if json
                && crate::json_envelope::selected_version()
                    == Some(crate::json_envelope::JsonVersion::V2)
            {
                let message = "restore committed, but semantic drain failed";
                let legacy = serde_json::json!({"ok": false, "error": message});
                let details = serde_json::Map::from_iter([
                    ("restore_state".into(), serde_json::json!("committed")),
                    ("artifact_id".into(), serde_json::json!(report.artifact_id)),
                    ("drain_state".into(), serde_json::json!("failed")),
                ]);
                crate::json_envelope::emit_failure(&legacy, "restore_failed", message, &details)?;
                eprintln!("Error: {message}");
                std::process::exit(1);
            }
            return Err(error);
        }
        false
    };

    if json {
        // Reconciliation diagnostics use stderr; stdout remains one JSON value
        // carrying whether the derived index now agrees with the restore.
        // A failed publication is a nonzero result, not a claim of rollback.
        let index_pending_reason =
            index_pending.then(|| "derived index not yet updated".to_string());

        let payload = serde_json::json!({
            "ok": true,
            "restored": report.artifact_id,
            "op_reversed": op_str,
            "relations_restored": report.relations_restored,
            "relations_skipped": report.relations_skipped,
            "projection_restored": report.projection_restored,
            "warnings": report.warnings,
            "index_pending": index_pending,
            "index_pending_reason": index_pending_reason,
            "_next_action": hints::primary_action(&next_hints),
        });
        crate::json_envelope::emit_result(&payload)?;
        if reconcile_failed {
            std::process::exit(1);
        }
        return Ok(());
    }

    println!(
        "{} Restored `{}` (reversed {}).",
        style("OK").green().bold(),
        report.artifact_id,
        op_str
    );
    println!("  Relations restored: {}", report.relations_restored);
    if !report.relations_skipped.is_empty() {
        println!(
            "  Relations skipped (target missing): {}",
            report.relations_skipped.join(", ")
        );
    }
    if report.projection_restored {
        println!("  Markdown projection: restored on disk");
    }
    if !report.warnings.is_empty() {
        println!();
        println!("{}", style("Warnings:").yellow().bold());
        for w in &report.warnings {
            println!("  - {w}");
        }
    }

    print!("{}", hints::render_next_action_line(&next_hints));
    if reconcile_failed {
        std::process::exit(1);
    }

    Ok(())
}
