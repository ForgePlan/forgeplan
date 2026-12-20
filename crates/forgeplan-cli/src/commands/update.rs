use anyhow::Context;
use forgeplan_core::artifact::sanitize::sanitize_for_hint;
use forgeplan_core::hints::{self, Hint};
use forgeplan_core::projection;
use forgeplan_core::workspace::lock::WorkspaceLock;

use crate::commands::common;

pub async fn run(
    id: &str,
    status: Option<&str>,
    title: Option<&str>,
    depth: Option<&str>,
    body: Option<&str>,
) -> anyhow::Result<()> {
    let mut status = status;
    // Wave 9 SEC-C1: validate new title BEFORE acquiring lock / touching DB.
    // Mirrors `forgeplan new` — rejects empty/whitespace, oversize, control
    // chars (incl. ANSI ESC), and bidi overrides (Trojan Source CWE-1007).
    // Pre-fix, `--title` accepted any bytes and only failed downstream when
    // YAML frontmatter rendering corrupted, leaving a half-mutated row.
    if let Some(t) = title {
        forgeplan_core::artifact::validate_title(t)?;
    }

    let (ws, _lock) = common::open_workspace_locked().await?;
    if common::index_migrated(&ws) {
        return run_file_first(
            ws,
            _lock,
            id,
            status,
            title,
            depth,
            FileFirstBody::Input(body),
        )
        .await;
    }

    let resolution = common::resolve_against_workspace(&ws, id).await?;
    let (canonical_key, display_id) = common::require_found_identity(id, &resolution)?;
    let id = canonical_key.as_str();

    // The file-first path has always refused an empty update; the legacy
    // store path accepted it and rewrote the document for nothing. One
    // answer on both layouts: say what to pass instead.
    if status.is_none() && title.is_none() && depth.is_none() && body.is_none() {
        anyhow::bail!(
            "Nothing to update. Use --status, --title, --depth, or --body.\nFix: forgeplan get {}",
            id
        );
    }

    // Block direct status change to "active" — must go through lifecycle gates.
    // PRD-071 contract: pair `Error:` with a structured `Fix:` line that the
    // agent can copy verbatim. anyhow renders the bail message after a literal
    // "Error: " prefix, so the embedded `\nFix: ...` appears on its own line.
    if let Some(s) = status
        && s.eq_ignore_ascii_case("active")
    {
        anyhow::bail!(
            "Direct status change to 'active' is not allowed.\nFix: forgeplan activate {}",
            id
        );
    }

    // Terminal statuses are score-relevant displacement, so their existing
    // lifecycle-only errors above remain the actionable path.
    if let Some(s) = status
        && (s.eq_ignore_ascii_case("superseded") || s.eq_ignore_ascii_case("deprecated"))
    {
        anyhow::bail!(
            "Direct status change to '{}' is not allowed — displacement goes through the lifecycle.\nFix: forgeplan supersede {} --by <NEW-ID>\nOr: forgeplan deprecate {} --reason \"...\"",
            s.to_lowercase(),
            id,
            id
        );
    }

    if let Some(s) = status {
        let canonical_source = common::read_source_for_selector(&ws, &_lock, id).await?;
        let common::ReadSource::Captured(canonical_read) = canonical_source;
        let canonical_status = canonical_read
            .get_record_by_key(id)
            .map(|record| record.status.clone())
            .ok_or_else(|| anyhow::anyhow!("Artifact '{id}' not found in canonical source"))?;
        status = Some(validate_status_update(&canonical_status, s)?);
    }

    // Validate depth string up-front so the inner helper doesn't see invalid input.
    if let Some(d) = depth {
        let _: forgeplan_core::artifact::types::Mode = d.parse().map_err(|_| {
            // PRD-071: pair Error with a concrete Fix command (default to
            // `standard` — the most-common reset value).
            anyhow::anyhow!(
                "Invalid depth '{}'. Valid: tactical, standard, deep, critical\nFix: forgeplan update {} --depth standard",
                d,
                id,
            )
        })?;
    }

    let prepared_body = if let Some(body) = body {
        let path = forgeplan_core::artifact::documents::resolve_in_workspace(&ws, id)
            .await?
            .map(|document| ws.join(document.relative_path))
            .ok_or_else(|| anyhow::anyhow!("Artifact '{id}' not found\nFix: forgeplan list"))?;
        let current_document = tokio::fs::read_to_string(path).await?;
        let prepared = prepare_body_update(Some(body), id, &current_document).await?;
        let prepared = prepared.expect("body input produces a prepared update");
        projection::validate_body_assignment(&current_document, &prepared.raw_content)?;
        Some(prepared)
    } else {
        None
    };
    let Some(store) = common::prepare_store_locked_checked(&ws, &_lock, &[(id, true)]).await?
    else {
        return run_file_first(
            ws,
            _lock,
            id,
            status,
            title,
            depth,
            FileFirstBody::Prepared(prepared_body),
        )
        .await;
    };
    let body_content = prepared_body.as_ref().map(PreparedBodyUpdate::content);
    // Keep the original row for old projection cleanup and audit history.
    let original = store
        .get_record(&_lock, id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("Artifact '{id}' not found\nFix: forgeplan list"))?;
    let ctx = projection::MutationContext::new(&ws, &_lock, Some(&store));
    // Update metadata (status, title) FIRST so subsequent renders see the new title.
    if status.is_some() || title.is_some() {
        projection::update_metadata_with_projection(&ctx, id, status, title)
            .await
            .context("update failed; canonical files may be partially committed, semantic backlog may be pending")?;
    }

    // Depth update — renders against the (possibly new) title from DB.
    if let Some(d) = depth {
        projection::update_depth_with_projection(&ctx, id, d)
            .await
            .context("update failed; canonical files may be partially committed, semantic backlog may be pending")?;
    }

    // Update body
    if let Some(body_content) = body_content {
        // Safety check: warn if new body is significantly shorter than existing.
        // Re-read after the metadata mutation above may have synced file→DB.
        let current = store
            .get_record(&_lock, id)
            .await?
            .unwrap_or(original.clone());
        let old_len = current.body.len();
        let new_len = body_content.len();
        if old_len > 100 && new_len < old_len / 3 {
            eprintln!(
                "  ⚠ Warning: new body ({} chars) is much shorter than existing ({} chars).",
                new_len, old_len
            );
            eprintln!(
                "  Tip: use --body @file.md for safe multi-line updates (avoids shell escaping issues)."
            );
        }

        projection::update_body_with_projection(&ctx, id, body_content)
            .await
            .context("update failed; canonical files may be partially committed, semantic backlog may be pending")?;
    }

    // Log changes
    if let Some(s) = status {
        common::log_change_field(
            &ws,
            &_lock,
            Some(&store),
            (&canonical_key, &display_id),
            "update",
            ("status", Some(&original.status), Some(s)),
            "cli",
        )
        .await;
    }
    if let Some(t) = title {
        common::log_change_field(
            &ws,
            &_lock,
            Some(&store),
            (&canonical_key, &display_id),
            "update",
            ("title", Some(&original.title), Some(t)),
            "cli",
        )
        .await;
    }
    if body.is_some() {
        common::log_change_field(
            &ws,
            &_lock,
            Some(&store),
            (&canonical_key, &display_id),
            "update",
            ("body", None, None),
            "cli",
        )
        .await;
    }

    drop(store);
    drop(_lock);
    common::drain_legacy_semantic_after_mutation(&ws).await?;

    println!("  Updated: {}", display_id);
    if let Some(s) = status {
        println!("  Status:  {}", s);
    }
    if let Some(t) = title {
        // LOG-001 defence (Wave 9 audit): even though `validate_title` above
        // rejects control chars + bidi overrides, sanitise on the way out as
        // belt-and-braces — keeps the rendered line safe even if a future
        // refactor weakens the validator or the title travels through this
        // print path from a different (non-validated) source. Sanitiser
        // strips zero-width chars, ANSI, shell metas, and bidi.
        println!("  Title:   {}", sanitize_for_hint(t));
    }
    if body.is_some() {
        println!("  Body:    updated");
    }

    // PRD-071: any update — re-validate to make sure the artifact still
    // satisfies its kind+depth rules.
    let ref_form = canonical_key;
    let next_hints: Vec<Hint> = vec![
        Hint::info("Updated — re-run validator")
            .with_action(format!("forgeplan validate {}", ref_form)),
    ];
    print!("{}", hints::render_next_action_line(&next_hints));

    Ok(())
}

/// File-first `update` for constellation-migrated workspaces: no
/// `LanceStore` exists, so the mutation edits the markdown directly
/// (`update_metadata_file_first` / `update_body_file_first`) and one
/// reconcile pass publishes it. Audit events use auxiliary history; old
/// projection cleanup bookkeeping beyond the rename itself is skipped.
///
/// Same gates, ordering and output shape as the store path: resolve →
/// nothing-to-update → status guards → metadata → body → prints.
async fn run_file_first(
    ws: std::path::PathBuf,
    lock: WorkspaceLock,
    id: &str,
    status: Option<&str>,
    title: Option<&str>,
    depth: Option<&str>,
    body: FileFirstBody<'_>,
) -> anyhow::Result<()> {
    let mut status = status;
    let body_was_supplied = body.is_some();
    let resolution = common::resolve_against_workspace(&ws, id).await?;
    let (canonical_key, _) = common::require_found_identity(id, &resolution)?;
    let artifact_path =
        forgeplan_core::artifact::documents::resolve_in_workspace(&ws, &canonical_key)
            .await?
            .map(|document| ws.join(document.relative_path))
            .ok_or_else(|| anyhow::anyhow!("Artifact '{id}' not found\nFix: forgeplan list"))?;
    let content = tokio::fs::read_to_string(&artifact_path).await?;
    let (fm, old_body) = forgeplan_core::artifact::frontmatter::parse_frontmatter(&content)?;
    // Canonical id from the file's own `id:` field — every downstream
    // message and the rename use it, regardless of input form (slug or
    // display id, same as `store.resolve_id` produced).
    let id_owned = fm
        .get("id")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| id.to_string());
    let id = id_owned.as_str();
    let current_key =
        forgeplan_core::artifact::canonical_key::canonical_key_from_document(id, &content);

    if status.is_none() && title.is_none() && depth.is_none() && !body_was_supplied {
        anyhow::bail!(
            "Nothing to update. Use --status, --title, --depth, or --body.\nFix: forgeplan get {}",
            canonical_key
        );
    }

    if let Some(s) = status
        && s.eq_ignore_ascii_case("active")
    {
        anyhow::bail!(
            "Direct status change to 'active' is not allowed.\nFix: forgeplan activate {}",
            id
        );
    }
    if let Some(s) = status
        && (s.eq_ignore_ascii_case("superseded") || s.eq_ignore_ascii_case("deprecated"))
    {
        anyhow::bail!(
            "Direct status change to '{}' is not allowed — displacement goes through the lifecycle.\nFix: forgeplan supersede {} --by <NEW-ID>\nOr: forgeplan deprecate {} --reason \"...\"",
            s.to_lowercase(),
            id,
            id
        );
    }

    // Match the legacy path: use the status from the same canonical document
    // capture that will be mutated below.
    if let Some(s) = status {
        let current_status = fm
            .get("status")
            .and_then(|value| value.as_str())
            .ok_or_else(|| anyhow::anyhow!("Artifact '{id}' has no lifecycle status"))?;
        status = Some(validate_status_update(current_status, s)?);
    }

    if let Some(d) = depth {
        let _: forgeplan_core::artifact::types::Mode = d.parse().map_err(|_| {
            anyhow::anyhow!(
                "Invalid depth '{}'. Valid: tactical, standard, deep, critical\nFix: forgeplan update {} --depth standard",
                d,
                id,
            )
        })?;
    }

    let prepared = match body {
        FileFirstBody::Input(body) => prepare_body_update(body, &current_key, &content).await?,
        FileFirstBody::Prepared(prepared) => prepared,
    };
    if let Some(prepared) = &prepared {
        projection::validate_body_assignment(&content, &prepared.raw_content)?;
    }
    let body_content = prepared.as_ref().map(PreparedBodyUpdate::content);

    // Metadata first (renames the file on --title), then body against the
    // possibly-renamed path — mirrors the store path's ordering.
    common::ensure_ordinary_mutation_allowed(&ws)?;
    let mut final_path = artifact_path.clone();
    if status.is_some() || title.is_some() || depth.is_some() {
        final_path = projection::update_metadata_file_first(&artifact_path, status, title, depth)
            .await
            .context(
                "canonical metadata update may be partially committed; semantic reconciliation and drain did not run",
            )?;
    }

    if let Some(body_content) = body_content {
        // Same short-body warning as the store path, measured on the file's
        // own body portion.
        let old_len = old_body.len();
        let new_len = body_content.len();
        if old_len > 100 && new_len < old_len / 3 {
            eprintln!(
                "  ⚠ Warning: new body ({} chars) is much shorter than existing ({} chars).",
                new_len, old_len
            );
            eprintln!(
                "  Tip: use --body @file.md for safe multi-line updates (avoids shell escaping issues)."
            );
        }

        projection::update_body_file_first(&final_path, body_content)
            .await
            .context(if status.is_some() || title.is_some() || depth.is_some() {
                "canonical metadata was committed before the body update failed; semantic reconciliation and drain did not run"
            } else {
                "canonical body update may be partially committed; semantic reconciliation and drain did not run"
            })?;
    }

    if let Some(s) = status {
        common::log_change_field(
            &ws,
            &lock,
            None,
            (&current_key, id),
            "update",
            ("status", fm.get("status").and_then(|v| v.as_str()), Some(s)),
            "cli",
        )
        .await;
    }
    if let Some(t) = title {
        common::log_change_field(
            &ws,
            &lock,
            None,
            (&current_key, id),
            "update",
            ("title", fm.get("title").and_then(|v| v.as_str()), Some(t)),
            "cli",
        )
        .await;
    }
    if body_was_supplied {
        common::log_change_field(
            &ws,
            &lock,
            None,
            (&current_key, id),
            "update",
            ("body", None, None),
            "cli",
        )
        .await;
    }

    println!("  Updated: {}", id);
    if let Some(s) = status {
        println!("  Status:  {}", s);
    }
    if let Some(t) = title {
        println!("  Title:   {}", sanitize_for_hint(t));
    }
    if body_was_supplied {
        println!("  Body:    updated");
    }

    let ref_form = canonical_key;

    common::note_constellation_owns_index();
    // Lock must drop before reconcile — see `common::reconcile_after_file_mutation`.
    drop(lock);
    common::reconcile_after_file_mutation(&ws)
        .await
        .map_err(|error| anyhow::Error::new(error).context("canonical update committed"))?;

    let next_hints: Vec<Hint> = vec![
        Hint::info("Updated — re-run validator")
            .with_action(format!("forgeplan validate {}", ref_form)),
    ];
    print!("{}", hints::render_next_action_line(&next_hints));

    Ok(())
}
fn validate_status_update(current: &str, target: &str) -> anyhow::Result<&'static str> {
    let target = if target.eq_ignore_ascii_case("draft") {
        "draft"
    } else if target.eq_ignore_ascii_case("active") {
        "active"
    } else if target.eq_ignore_ascii_case("superseded") {
        "superseded"
    } else if target.eq_ignore_ascii_case("deprecated") {
        "deprecated"
    } else if target.eq_ignore_ascii_case("stale") {
        "stale"
    } else {
        anyhow::bail!(
            "Invalid status '{}'. Valid: draft, active, superseded, deprecated, stale",
            target
        );
    };

    let current = current.to_ascii_lowercase();
    if current != target {
        forgeplan_core::lifecycle::transitions::validate_transition(&current, target)?;
    }
    Ok(target)
}

enum FileFirstBody<'a> {
    Input(Option<&'a str>),
    Prepared(Option<PreparedBodyUpdate>),
}

impl FileFirstBody<'_> {
    fn is_some(&self) -> bool {
        match self {
            Self::Input(body) => body.is_some(),
            Self::Prepared(body) => body.is_some(),
        }
    }
}

struct PreparedBodyUpdate {
    raw_content: String,
    forwarded_content: Option<String>,
}

impl PreparedBodyUpdate {
    fn content(&self) -> &str {
        self.forwarded_content
            .as_deref()
            .unwrap_or(&self.raw_content)
    }
}

async fn prepare_body_update(
    body: Option<&str>,
    current_key: &str,
    current_document: &str,
) -> anyhow::Result<Option<PreparedBodyUpdate>> {
    let Some(body) = body else {
        return Ok(None);
    };
    let raw_content = if let Some(path) = body.strip_prefix('@') {
        tokio::fs::read_to_string(path)
            .await
            .map_err(|error| anyhow::anyhow!("Cannot read '{}': {}", path, error))?
    } else {
        body.to_string()
    };
    forgeplan_core::artifact::frontmatter::refuse_canonical_key_change(current_key, &raw_content)?;
    let forwarded_content =
        if projection::is_matching_full_document_copy(current_document, &raw_content) {
            None
        } else if raw_content.starts_with("---") {
            match forgeplan_core::artifact::frontmatter::parse_frontmatter(&raw_content) {
                Ok((frontmatter, body)) => {
                    let mut forwarded = forgeplan_core::artifact::frontmatter::Frontmatter::new();
                    for key in ["context", "assigned_number", "predicted_number"] {
                        if let Some(value) = frontmatter.get(key) {
                            forwarded.insert(key.to_string(), value.clone());
                        }
                    }
                    if forwarded.is_empty() {
                        Some(body)
                    } else {
                        let leading_whitespace = &body[..body.len() - body.trim_start().len()];
                        let remaining = body.trim_start();
                        match forgeplan_core::artifact::frontmatter::parse_frontmatter(remaining) {
                            Ok((mut inner, inner_body)) => {
                                for (key, value) in forwarded {
                                    inner.insert(key, value);
                                }
                                let merged =
                                    forgeplan_core::artifact::frontmatter::render_frontmatter(
                                        &inner,
                                        &inner_body,
                                    )?;
                                Some(format!("{leading_whitespace}{merged}"))
                            }
                            Err(_) => {
                                Some(forgeplan_core::artifact::frontmatter::render_frontmatter(
                                    &forwarded, &body,
                                )?)
                            }
                        }
                    }
                }
                Err(_) => None,
            }
        } else {
            None
        };
    Ok(Some(PreparedBodyUpdate {
        raw_content,
        forwarded_content,
    }))
}
