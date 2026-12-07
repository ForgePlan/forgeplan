use forgeplan_core::hints::{self, Hint};
use forgeplan_core::lifecycle;
use forgeplan_core::projection;
use forgeplan_core::scoring::provenance::{self, GateDecision, GateMode};
use forgeplan_core::workspace;

use crate::commands::common;

pub async fn run(id: &str, force: bool) -> anyhow::Result<()> {
    // The activation gates need the artifact's relation graph. On a migrated
    // workspace that graph lives in the canonical Markdown (each artifact's
    // `links:` block), captured by `WorkspaceRead` — so the gates run over
    // exactly the bytes that are the source of truth, and the status flip is
    // a file-first write. Nothing here opens a retired table; `open_store_locked_tolerating_constellation`
    // decides the index owner BEFORE any store open, from the filesystem.
    let (ws, _lock, store) = common::open_store_locked_checked(&[(id, true)]).await?;

    let Some(store) = store else {
        return run_file_first(ws, _lock, id, force).await;
    };

    let resolution = common::resolve_against_workspace(&ws, id).await?;
    let (id, display_id) = common::require_found_identity(id, &resolution)?;
    let id = id.as_str();

    // Capture old status before transition
    let old_status = store
        .get_record(&_lock, id)
        .await?
        .map(|r| r.status)
        .unwrap_or_else(|| "draft".to_string());

    // Sync file→LanceDB before lifecycle call (preserve user edits)
    common::ensure_ordinary_mutation_allowed(&ws)?;
    if let Some(record) = store.get_record(&_lock, id).await? {
        projection::sync_file_to_store(&_lock, &store, &ws, &record).await?;

        // #360 / PRD-082: activate-time git-delta provenance gate. `--force`
        // bypasses it (same escape hatch as the methodology gates below). Cheap
        // unless the pack actually carries base_sha/result_sha/changed_paths.
        //
        // Re-fetch AFTER the sync above: the first `get_record` returned the
        // pre-sync store body, and `sync_file_to_store` may have just pulled a
        // newer markdown edit (a teammate's fix to a bad base/result_sha). The
        // gate must see the source of truth, not the stale copy — mirrors the
        // MCP handler's post-sync fetch.
        if !force && let Some(synced) = store.get_record(&_lock, id).await? {
            let mode = workspace::load_config(&ws)
                .map(|c| GateMode::from_config(&c.integrity.evidence_provenance_gate))
                .unwrap_or(GateMode::Warn);
            match provenance::evaluate_provenance_gate(&synced.body, &ws, mode) {
                GateDecision::Pass => {}
                GateDecision::Warn(msg) => eprintln!("  ⚠ {msg}"),
                GateDecision::Block(msg) => {
                    return Err(anyhow::anyhow!(
                        "{msg}\nFix: correct the claim (base_sha/result_sha/changed_paths) \
                         or activate with --force to override the provenance gate"
                    ));
                }
            }
        }
    }

    let result = lifecycle::activate(&_lock, &store, id, force)
        .await
        .map_err(|e| {
            common::describe_possible_legacy_partial_commit(
                true,
                anyhow::anyhow!("{}\nFix: forgeplan validate {}", e, id),
            )
        })?;

    // PRD-075 FR-003 (Round 8 audit MED-3): recompute the cached R_eff BEFORE
    // re-rendering the markdown so that if the process crashes between the
    // status flip and the file write, the on-disk source-of-truth still
    // reflects the freshly recomputed score (ADR-003 — markdown is the source
    // of truth and `scan-import` later re-imports it). Doing it AFTER render
    // would leave a stale-r_eff "active" markdown on disk on crash, which is
    // exactly the leak PROB-057 closes.
    common::sync_score_target_or_warn(&store, &_lock, id).await;

    // Re-render projection with updated status (now picks up fresh R_eff via
    // the record reload).
    if let Some(record) = store
        .get_record(&_lock, id)
        .await
        .map_err(|e| common::describe_possible_legacy_partial_commit(true, e))?
    {
        let links = store
            .get_relations(&_lock, &record.canonical_key)
            .await
            .map_err(|e| common::describe_possible_legacy_partial_commit(true, e))?;
        projection::render_projection_record(&ws, &record, &links)
            .await
            .map_err(|e| common::describe_possible_legacy_partial_commit(true, e))?;
    }

    common::log_change_field(
        &ws,
        &_lock,
        Some(&store),
        (id, &display_id),
        "update",
        ("status", Some(&old_status), Some("active")),
        "cli",
    )
    .await;

    // Hints: suggest evidence if not linked, then reconcile parents.
    // PROB-060 / SPEC-005 / ADR-012 (W1.B, CD-5) — pass the canonical
    // reference form (slug pre-merge / display id post-merge) so emitted
    // hints stay consistent with commit `Refs:` conventions.
    let mut emitted: Vec<Hint> = Vec::new();
    if let Some(record) = store
        .get_record(&_lock, id)
        .await
        .map_err(|e| common::describe_possible_legacy_partial_commit(true, e))?
    {
        let rels = store
            .get_relations(&_lock, &record.canonical_key)
            .await
            .map_err(|e| common::describe_possible_legacy_partial_commit(true, e))?;
        let incoming = store
            .get_incoming_relations(&_lock, &record.canonical_key)
            .await
            .map_err(|e| common::describe_possible_legacy_partial_commit(true, e))?;
        // The endpoint is a canonical key for a minted document and a display
        // id for a legacy one: the key spells the kind out (`evidence-…`),
        // the display id abbreviates it (`EVID-…`).
        let has_evidence = rels.iter().chain(incoming.iter()).any(|(t, _)| {
            let upper = t.to_uppercase();
            upper.starts_with("EVID-") || upper.starts_with("EVIDENCE-")
        });
        let kind: forgeplan_core::artifact::types::ArtifactKind = record
            .kind
            .parse()
            .unwrap_or(forgeplan_core::artifact::types::ArtifactKind::Note);
        let ref_form =
            forgeplan_core::artifact::frontmatter::refs_form_from_body(&record.body, &record.id);
        emitted = forgeplan_core::hints::activate_hints(&ref_form, true, has_evidence, &kind);
    }
    drop(store);
    drop(_lock);
    common::drain_legacy_semantic_after_mutation(&ws).await?;

    if result.forced {
        println!("  Activated {display_id} ({old_status} → active)");
        println!(
            "  Warning: Activated with {} validation error{}",
            result.must_errors.len(),
            if result.must_errors.len() == 1 {
                ""
            } else {
                "s"
            }
        );
    } else {
        println!("  Activated {display_id} ({old_status} → active)");
    }
    if !emitted.is_empty() {
        print!("{}", forgeplan_core::hints::format_hints(&emitted));
    }

    // PRD-075 FR-009: per-target rescore is already done; the next sensible
    // action is parent reconciliation (or whatever activate_hints surfaced
    // as more specific).
    let mut next_hints: Vec<Hint> = Vec::new();
    if let Some(action) = hints::primary_action(&emitted) {
        next_hints.push(Hint::info("activation hint").with_action(action));
    } else {
        next_hints.push(hints::reconcile_parents_hint());
    }
    print!("{}", hints::render_next_action_line(&next_hints));

    // Session: reset to Idle after successful activation
    common::advance_session(forgeplan_core::session::Phase::Idle, None);

    Ok(())
}

/// File-first `activate` for a constellation-migrated workspace.
///
/// Same transition, same gates, same `--force` escape as the store path —
/// `lifecycle::canonical::activate_captured` runs the shared rule set over the
/// captured graph and commits the status flip through the canonical Markdown.
/// Audit events use auxiliary history; cached-R_eff recomputation remains
/// store-backed.
async fn run_file_first(
    ws: std::path::PathBuf,
    lock: forgeplan_core::workspace::lock::WorkspaceLock,
    id: &str,
    force: bool,
) -> anyhow::Result<()> {
    let read =
        forgeplan_core::constellation::facade::open_workspace_read_with_permit(&ws, &lock).await?;
    let resolution = common::resolve_against_capture(&read, id);
    let (canonical, display_id) = common::require_found_identity(id, &resolution)?;

    // Capture the pre-transition status from the same view the gates read, so
    // the reported `draft → active` cannot disagree with what was validated.
    let old_status = read
        .get_record(&canonical)
        .map(|r| r.status.clone())
        .unwrap_or_else(|| "draft".to_string());

    // #360 / PRD-082: the provenance gate is a pure body+workspace check —
    // no store involved — so it runs identically on both layouts. `force`
    // bypasses it, exactly as the store path does.
    if !force && let Some(record) = read.get_record(&canonical) {
        let mode = workspace::load_config(&ws)
            .map(|c| GateMode::from_config(&c.integrity.evidence_provenance_gate))
            .unwrap_or(GateMode::Warn);
        match provenance::evaluate_provenance_gate(&record.body, &ws, mode) {
            GateDecision::Pass => {}
            GateDecision::Warn(msg) => eprintln!("  ⚠ {msg}"),
            GateDecision::Block(msg) => {
                return Err(anyhow::anyhow!(
                    "{msg}\nFix: correct the claim (base_sha/result_sha/changed_paths) \
                     or activate with --force to override the provenance gate"
                ));
            }
        }
    }

    // Scoped so the context's borrow of the lock guard ends before the
    // reconcile pass below — that pass re-acquires the same lock.
    common::ensure_ordinary_mutation_allowed(&ws)?;
    let result = {
        let ctx = projection::MutationContext::new(&ws, &lock, None);
        forgeplan_core::lifecycle::canonical::activate_captured(&ctx, &read, &canonical, force)
            .await
            .map_err(|e| anyhow::anyhow!("{}\nFix: forgeplan validate {}", e, canonical))?
    };

    common::log_change_field(
        &ws,
        &lock,
        None,
        (&canonical, &display_id),
        "update",
        ("status", Some(&old_status), Some("active")),
        "cli",
    )
    .await;

    let ref_form = forgeplan_core::lifecycle::canonical::refs_form(&read, &canonical);
    // The endpoint is a canonical key for a minted document and a display id
    // for a legacy one: the key spells the kind out (`evidence-…`), the
    // display id abbreviates it (`EVID-…`).
    let has_evidence = read
        .get_relations(&canonical)
        .iter()
        .chain(read.get_incoming_relations(&canonical).iter())
        .any(|(t, _)| {
            let upper = t.to_uppercase();
            upper.starts_with("EVID-") || upper.starts_with("EVIDENCE-")
        });
    let kind: forgeplan_core::artifact::types::ArtifactKind = read
        .get_record(&canonical)
        .and_then(|r| r.kind.parse().ok())
        .unwrap_or(forgeplan_core::artifact::types::ArtifactKind::Note);

    common::note_constellation_owns_index();
    // Lock released before reconcile — see `common::reconcile_after_file_mutation`.
    drop(lock);
    common::reconcile_after_file_mutation(&ws)
        .await
        .map_err(|error| {
            anyhow::Error::new(error).context(format!(
                "activation of {display_id} ({canonical}) committed"
            ))
        })?;

    println!("  Activated {display_id} ({old_status} → active)");
    if result.forced {
        println!(
            "  Warning: Activated with {} validation error{}",
            result.must_errors.len(),
            if result.must_errors.len() == 1 {
                ""
            } else {
                "s"
            }
        );
    }

    let emitted = forgeplan_core::hints::activate_hints(&ref_form, true, has_evidence, &kind);
    if !emitted.is_empty() {
        print!("{}", forgeplan_core::hints::format_hints(&emitted));
    }
    let next_hints: Vec<Hint> = match hints::primary_action(&emitted) {
        Some(action) => vec![Hint::info("activation hint").with_action(action)],
        None => vec![hints::reconcile_parents_hint()],
    };
    print!("{}", hints::render_next_action_line(&next_hints));

    common::advance_session(forgeplan_core::session::Phase::Idle, None);
    Ok(())
}
