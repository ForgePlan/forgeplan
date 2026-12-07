//! `forgeplan ingest` CLI surface (PRD-066 / SPEC-004).
//!
//! Wave 3 implementation by agent **w3b-cli-ingest-plugins**.
//!
//! Pipeline:
//!
//! 1. Validate `mapping` + `source` paths.
//! 2. Parse the mapping YAML into a `Mapping`.
//! 3. Walk the source directory (or read the single file) and parse every
//!    file matching one of the mapping's `sources[*].pattern` entries using
//!    the declared parser.
//! 4. Run `IngestEngine::apply` to assemble drafts.
//! 5. In dry-run mode, print the report and exit. Otherwise idempotently
//!    write each draft to LanceDB + markdown projection (PRD-066 AC-3,
//!    AC-5) and add the auto-links declared by the rule.
//! 6. Emit a single `Next:` / `Done.` line per PRD-071.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use console::style;
use serde_json::json;

// =====================================================================
// Resource limits (HIGH-S2 — Audit Round 1 finding)
// =====================================================================
//
// Mapping YAML and source files are read in full before parsing. Without
// bounds an attacker (or accidental commit) can crash the process with a
// multi-GB input or stack-bomb the YAML parser via deep nesting.

/// Maximum size of a mapping YAML file (1 MiB).
const MAX_MAPPING_SIZE: u64 = 1024 * 1024;

/// Maximum size of a single source file (10 MiB). Sources are markdown / YAML
/// snapshots produced by other tools — generous but bounded.
const MAX_SOURCE_SIZE: u64 = 10 * 1024 * 1024;

/// Maximum opener depth we tolerate in mapping YAML.
///
/// `serde_yaml` < 0.9 does not expose a recursion-limit knob, so we count
/// `{`/`[` characters as a cheap heuristic and reject before the parser
/// ever sees the input.
const MAX_MAPPING_NESTING: usize = 256;

/// Maximum opener depth we tolerate in source content (NEW-S-H1, Audit
/// Round 2). Mirrors [`MAX_MAPPING_NESTING`] for source YAML / JSON / front-
/// matter so a 10 MiB source with 5M `[` tokens cannot stack-overflow the
/// parser despite passing the size cap.
const MAX_SOURCE_NESTING: usize = 256;

#[derive(Debug)]
struct MappingReadFailure {
    code: &'static str,
    source: anyhow::Error,
}

impl std::fmt::Display for MappingReadFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:#}", self.source)
    }
}

/// Read a mapping YAML file with [`MAX_MAPPING_SIZE`] / [`MAX_MAPPING_NESTING`]
/// guards. Surfaces a structured `Err` rather than reading multi-GB into
/// the heap or letting `serde_yaml` blow the stack.
fn read_mapping_with_limits(path: &Path) -> std::result::Result<String, MappingReadFailure> {
    let meta = std::fs::metadata(path)
        .with_context(|| format!("failed to stat mapping {}", path.display()))
        .map_err(|source| MappingReadFailure {
            code: "ingest_mapping_read_failed",
            source,
        })?;
    let len = meta.len();
    if len > MAX_MAPPING_SIZE {
        return Err(MappingReadFailure {
            code: "ingest_mapping_size_exceeded",
            source: anyhow::anyhow!(
                "mapping {} too large: {} bytes (limit {} bytes)",
                path.display(),
                len,
                MAX_MAPPING_SIZE
            ),
        });
    }
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read mapping {}", path.display()))
        .map_err(|source| MappingReadFailure {
            code: "ingest_mapping_read_failed",
            source,
        })?;
    let depth = content.bytes().filter(|b| *b == b'{' || *b == b'[').count();
    if depth > MAX_MAPPING_NESTING {
        return Err(MappingReadFailure {
            code: "ingest_mapping_depth_exceeded",
            source: anyhow::anyhow!(
                "mapping {} too deeply nested: {} bracket tokens (limit {})",
                path.display(),
                depth,
                MAX_MAPPING_NESTING
            ),
        });
    }
    Ok(content)
}

/// Read a source file with [`MAX_SOURCE_SIZE`] + [`MAX_SOURCE_NESTING`]
/// guards (NEW-S-H1, Audit Round 2). Returns an `Err` so the per-file
/// parser can downgrade to a soft warning if it chooses.
///
/// The nesting heuristic uses a string-literal-aware running balance of
/// `{`/`[` minus `}`/`]` opens — adversarial 10 MiB sources with 5M
/// unmatched opens are rejected before `serde_yaml::from_str` is invoked.
fn read_source_with_limits(path: &Path) -> Result<String> {
    let meta = std::fs::metadata(path)
        .with_context(|| format!("failed to stat source {}", path.display()))?;
    let len = meta.len();
    if len > MAX_SOURCE_SIZE {
        anyhow::bail!(
            "source {} too large: {} bytes (limit {} bytes)",
            path.display(),
            len,
            MAX_SOURCE_SIZE
        );
    }
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read source {}", path.display()))?;
    if exceeds_nesting_depth(&content, MAX_SOURCE_NESTING) {
        anyhow::bail!(
            "source {} too deeply nested (peak depth exceeds {} open-bracket tokens; \
             stack-overflow defence)",
            path.display(),
            MAX_SOURCE_NESTING
        );
    }
    Ok(content)
}

use forgeplan_core::artifact::types::ArtifactKind;
use forgeplan_core::db::store::{LanceStore, NewArtifact};
use forgeplan_core::hints::{self, Hint};
use forgeplan_core::ingest::idempotency::{
    PlannedAction, PlannedDraft, draft_artifact_kind, plan_drafts,
};
use forgeplan_core::ingest::{
    ArtifactTargetKind, IngestArtifactDraft, IngestEngine, IngestOptions, IngestReport, Mapping,
    ParsedSource, SourceSpec, exceeds_nesting_depth, parser_for,
};
use forgeplan_core::projection;

use crate::commands::common;

/// `forgeplan ingest --mapping <f> --source <p> [--dry-run] [--update] [--json]`
pub async fn run(
    mapping_path: &Path,
    source_path: &Path,
    dry_run: bool,
    update: bool,
    json: bool,
) -> Result<()> {
    // ── 1. Validate paths ──────────────────────────────────────────────────
    if !mapping_path.exists() {
        emit_error(
            json,
            "ingest_missing_input",
            "mapping file not found",
            Some("forgeplan plugins list"),
            format_args!("mapping file not found: {}", mapping_path.display()),
            Some(format_args!("forgeplan plugins list")),
        )?;
        std::process::exit(2);
    }
    if !source_path.exists() {
        emit_error(
            json,
            "ingest_missing_input",
            "source path not found",
            None,
            format_args!("source path not found: {}", source_path.display()),
            None,
        )?;
        std::process::exit(2);
    }

    // ── 2. Load mapping YAML (HIGH-S2: bound size + depth) ─────────────────
    let mapping_yaml = match read_mapping_with_limits(mapping_path) {
        Ok(s) => s,
        Err(e) => {
            emit_error(
                json,
                e.code,
                "could not load mapping file",
                Some("check mapping file accessibility, size and nesting"),
                format_args!("{e}"),
                Some(format_args!(
                    "trim mapping {} below {} bytes",
                    mapping_path.display(),
                    MAX_MAPPING_SIZE
                )),
            )?;
            std::process::exit(2);
        }
    };
    let mapping: Mapping = match serde_yaml::from_str(&mapping_yaml) {
        Ok(m) => m,
        Err(e) => {
            emit_error(
                json,
                "ingest_mapping_invalid",
                "invalid mapping YAML",
                Some("edit mapping to match SPEC-004 schema"),
                format_args!("invalid mapping YAML: {e}"),
                Some(format_args!(
                    "edit {} to match SPEC-004 schema",
                    mapping_path.display()
                )),
            )?;
            std::process::exit(2);
        }
    };

    // ── 3. Enumerate + parse sources ───────────────────────────────────────
    let parsed_sources = match collect_parsed_sources(&mapping, source_path) {
        Ok(srcs) => srcs,
        Err(e) => {
            emit_error(
                json,
                "ingest_source_collection_failed",
                "source ingest failed",
                None,
                format_args!("source ingest failed: {e}"),
                None,
            )?;
            std::process::exit(2);
        }
    };

    if parsed_sources.is_empty() {
        if json {
            print_result(json!({
                "drafts": [],
                "skipped": [],
                "errors": [],
                "written": [],
                "_next_action": null,
            }))?;
        } else {
            println!(
                "  {} no files matched mapping patterns under {}",
                style("⊘").dim(),
                source_path.display()
            );
            println!("\nDone.");
        }
        return Ok(());
    }

    // ── 4. Apply mapping ───────────────────────────────────────────────────
    let engine = IngestEngine::new().context("failed to construct ingest engine")?;
    let report = match engine.apply(&mapping, parsed_sources, IngestOptions { dry_run }) {
        Ok(r) => r,
        Err(e) => {
            emit_error(
                json,
                "ingest_engine_apply_failed",
                "ingest engine error",
                None,
                format_args!("ingest engine error: {e}"),
                None,
            )?;
            std::process::exit(2);
        }
    };

    // ── 5. Dry-run: report only ────────────────────────────────────────────
    if dry_run {
        return print_dry_run(&report, json);
    }

    // Plan the entire batch while holding both locks. The first plan reads the
    // pre-migration index; a changed second plan is refused before any document
    // is written.
    let ws = common::find_workspace_path()?;
    let lock = forgeplan_core::workspace::lock::acquire_workspace_lock(&ws).await?;
    let kinds: Vec<_> = report
        .drafts
        .iter()
        .map(|draft| draft_artifact_kind(&draft.kind))
        .collect();
    let allocation =
        forgeplan_core::artifact::id_alloc::acquire_allocation_guard(&ws, &lock, &kinds).await?;
    let before_store = if common::index_migrated(&ws) {
        None
    } else {
        Some(LanceStore::open(&ws).await?)
    };
    let before = plan_drafts(
        &ws,
        &lock,
        &allocation,
        before_store.as_ref(),
        &report.drafts,
        update,
        None,
    )
    .await?;
    drop(before_store);
    let all_skipped = before
        .iter()
        .all(|planned| matches!(&planned.action, PlannedAction::Skip { .. }));
    if !all_skipped {
        common::ensure_ordinary_mutation_allowed(&ws)?;
    }
    let store = if common::index_migrated(&ws) || all_skipped {
        None
    } else {
        Some(LanceStore::open_for_write(&ws, &lock).await?)
    };
    let migrated = common::index_migrated(&ws);
    let plan = if all_skipped {
        before
    } else {
        plan_drafts(
            &ws,
            &lock,
            &allocation,
            store.as_ref(),
            &report.drafts,
            update,
            Some(&before),
        )
        .await?
    };
    let ctx = projection::MutationContext::new(&ws, &lock, store.as_ref());
    let mut written: Vec<WrittenArtifact> = Vec::new();
    let mut skipped_existing: Vec<String> = Vec::new();
    let mut write_errors: Vec<String> = Vec::new();
    let machine_v2 = json
        && crate::json_envelope::selected_version() == Some(crate::json_envelope::JsonVersion::V2);
    let mut completed_links: Vec<CompletedLink<'_>> = Vec::new();
    let mut failed_operation: Option<FailedOperation<'_>> = None;
    let mut legacy_drain_failed = false;
    let mut attempted = false;
    // All documents exist before any link is written, including forward links
    // to another draft in this batch.
    for (draft, planned) in report.drafts.iter().zip(&plan) {
        if let PlannedAction::Skip { id, .. } = &planned.action {
            skipped_existing.push(format!("{id} skipped by ingest plan"));
            continue;
        }
        if let Err(error) = common::ensure_ordinary_mutation_allowed(&ws) {
            if machine_v2 {
                let key = match &planned.action {
                    PlannedAction::Create { key, .. } | PlannedAction::Update { key, .. } => {
                        key.as_str()
                    }
                    PlannedAction::Skip { .. } => unreachable!(),
                };
                failed_operation = Some(FailedOperation {
                    stage: "mutation_admission",
                    source_key: Some(key),
                    requested_target: None,
                    relation: None,
                    state: "not_attempted",
                });
            }
            write_errors.push(format!("mutation refused: {error:#}"));
            break;
        }
        attempted = true;
        match write_planned_draft(&ctx, &allocation, draft, planned).await {
            Ok(id) => written.push(WrittenArtifact {
                id,
                kind: kind_label(&draft.kind),
                title: draft.title.clone(),
                rule_id: draft.rule_id.clone(),
                source_path: draft.source_path.clone(),
            }),
            Err(error) => {
                if machine_v2 {
                    let key = match &planned.action {
                        PlannedAction::Create { key, .. } | PlannedAction::Update { key, .. } => {
                            key.as_str()
                        }
                        PlannedAction::Skip { .. } => unreachable!(),
                    };
                    failed_operation = Some(FailedOperation {
                        stage: "draft_write",
                        source_key: Some(key),
                        requested_target: None,
                        relation: None,
                        state: "unknown",
                    });
                }
                write_errors.push(format!("{}: {error:#}; canonical mutation may have committed, semantic backlog may be pending", draft.title));
                break;
            }
        }
    }
    if write_errors.is_empty() {
        'links: for (draft, planned) in report.drafts.iter().zip(&plan) {
            let source = match &planned.action {
                PlannedAction::Skip { .. } => continue,
                PlannedAction::Create { key, .. } | PlannedAction::Update { key, .. } => key,
            };
            for link in &planned.links {
                if let Err(error) = common::ensure_ordinary_mutation_allowed(&ws) {
                    if machine_v2 {
                        failed_operation = Some(FailedOperation {
                            stage: "mutation_admission",
                            source_key: Some(source),
                            requested_target: Some(&link.target),
                            relation: Some(&link.relation),
                            state: "not_attempted",
                        });
                    }
                    write_errors.push(format!("mutation refused: {error:#}"));
                    break 'links;
                }
                attempted = true;
                match projection::add_link_with_projection(
                    &ctx,
                    source,
                    &link.target,
                    &link.relation,
                )
                .await
                {
                    Ok(()) => {
                        if machine_v2 {
                            completed_links.push(CompletedLink { source });
                        }
                    }
                    Err(error) => {
                        if machine_v2 {
                            failed_operation = Some(FailedOperation {
                                stage: "link_write",
                                source_key: Some(source),
                                requested_target: Some(&link.target),
                                relation: Some(&link.relation),
                                state: "unknown",
                            });
                        }
                        write_errors.push(format!("{}: {error:#}; canonical mutation may have committed, semantic backlog may be pending", draft.title));
                        break 'links;
                    }
                }
            }
        }
    }
    drop(store);
    drop(allocation);
    drop(lock);
    if attempted && migrated {
        common::note_constellation_owns_index();
        if let Err(error) = common::reconcile_after_file_mutation(&ws).await {
            let (state, generation) = match &error {
                common::PostCommitReconcileError::Busy(_) => ("busy", None),
                common::PostCommitReconcileError::DiagnosticBlocked { generation_id } => {
                    ("diagnostic_blocked", Some(generation_id.as_str()))
                }
                common::PostCommitReconcileError::Failed(_) => ("failed", None),
            };
            if machine_v2 {
                let message =
                    "index reconciliation was not confirmed after ingest mutation attempts";
                let legacy = json!({"ok": false, "error": message});
                let details = post_commit_details(
                    &written,
                    &completed_links,
                    failed_operation.as_ref(),
                    state,
                    generation,
                );
                crate::json_envelope::emit_failure(&legacy, "internal", message, &details)?;
                eprintln!("Error: {message} ({state})");
                std::process::exit(1);
            }
            write_errors.push(format!(
                "index reconciliation was not confirmed ({state}; generation {generation:?})"
            ));
        }
    } else if attempted && let Err(error) = common::drain_legacy_semantic_after_mutation(&ws).await
    {
        legacy_drain_failed = true;
        if machine_v2 && failed_operation.is_none() {
            failed_operation = Some(FailedOperation {
                stage: "legacy_semantic_drain",
                source_key: None,
                requested_target: None,
                relation: None,
                state: "failed",
            });
        }
        write_errors.push(format!("{error:#}"));
    }

    // ── 7. Emit report ─────────────────────────────────────────────────────
    let next_action = primary_next_action(&written);

    // BUG-4 (Phase 6 real-world testing): the previous code happily emitted
    // a "Done." line and returned `Ok(())` even when some drafts could not
    // be written (LanceDB conflicts, projection failures) or the engine
    // produced rule-application errors. Capture those before the exit
    // decision so the JSON / text report is still complete.
    let had_write_errors = !write_errors.is_empty();
    let had_apply_errors = !report.errors.is_empty();

    if json {
        let failure_safe_v2 = machine_v2 && (had_write_errors || had_apply_errors);
        let mut payload = json!({
            "drafts": if failure_safe_v2 {
                json!(written.iter().map(|item| json!({"id": item.id})).collect::<Vec<_>>())
            } else {
                json!(report.drafts.iter().map(draft_to_json).collect::<Vec<_>>())
            },
            "skipped": if failure_safe_v2 {
                safe_skips(&report)
            } else {
                serde_json::to_value(&report.skipped)?
            },
            "errors": rule_errors_for_output(&report)?,
            "written": written.iter().map(|item| {
                if failure_safe_v2 { item.to_safe_json() } else { item.to_json() }
            }).collect::<Vec<_>>(),
            "skipped_existing": skipped_existing,
            "write_errors": if machine_v2 {
                vec!["ingest write or reconciliation failed"; write_errors.len()]
            } else {
                write_errors.iter().map(String::as_str).collect::<Vec<_>>()
            },
            "_next_action": next_action.as_deref(),
        });
        if failure_safe_v2 {
            let object = payload.as_object_mut().expect("report object");
            object.insert("draft_count".into(), json!(report.drafts.len()));
            object.insert("committed_count".into(), json!(written.len()));
            object.insert(
                "committed_ids".into(),
                json!(
                    written
                        .iter()
                        .map(|item| item.id.as_str())
                        .collect::<Vec<_>>()
                ),
            );
            object.insert("rule_error_count".into(), json!(report.errors.len()));
            object.insert(
                "completed_links".into(),
                safe_completed_links(&completed_links),
            );
            object.insert(
                "failed_operation".into(),
                safe_failed_operation(failed_operation.as_ref()),
            );
            if legacy_drain_failed {
                object.insert("legacy_drain_state".into(), json!("failed"));
            }
        }
        print_result(payload)?;
    } else {
        print_text_report(&report, &written, &skipped_existing, &write_errors);
        match (had_write_errors || had_apply_errors, next_action) {
            (false, Some(cmd)) => {
                let h: Vec<Hint> = vec![Hint::info("Validate the new artifact").with_action(cmd)];
                print!("{}", hints::render_next_action_line(&h));
            }
            (false, None) => println!("\nDone."),
            (true, _) => {}
        }
    }

    // Exit non-zero when the run produced visible errors. Idempotent skips
    // (`skipped_existing`) and engine-side `report.skipped` are *not*
    // failures — they're routine outcomes for a re-run.
    if had_write_errors || had_apply_errors {
        std::process::exit(1);
    }
    Ok(())
}

// ────────────────────────────────────────────────────────────────────────────
// Source enumeration + parsing
// ────────────────────────────────────────────────────────────────────────────

/// Walk `source_path` (file or directory) and parse every file matching one
/// of the mapping's `sources[*].pattern` globs using the declared parser.
fn collect_parsed_sources(mapping: &Mapping, source_path: &Path) -> Result<Vec<ParsedSource>> {
    let mut out: Vec<ParsedSource> = Vec::new();

    if source_path.is_file() {
        // Single-file mode: pick the first matching SourceSpec by glob; if
        // none match, fall back to the first declared spec (caller picked
        // this file deliberately).
        let spec = pick_spec_for_path(&mapping.sources, source_path).unwrap_or(&mapping.sources[0]);
        if let Some(parsed) = parse_one(spec, source_path)? {
            out.push(parsed);
        }
        return Ok(out);
    }

    // Directory mode: enumerate every file and match against every spec.
    // A file may be paired with at most one spec (first match wins) so we
    // don't double-emit ParsedSources on overlapping patterns.
    let files = walk_files(source_path)?;
    for file in files {
        let rel = file.strip_prefix(source_path).unwrap_or(&file);
        let mut matched_spec: Option<&SourceSpec> = None;
        for spec in &mapping.sources {
            if simple_glob_match(&spec.pattern, rel) || simple_glob_match(&spec.pattern, &file) {
                matched_spec = Some(spec);
                break;
            }
        }
        if let Some(spec) = matched_spec
            && let Some(parsed) = parse_one(spec, &file)?
        {
            out.push(parsed);
        }
    }

    Ok(out)
}

/// Recursively walk `root`, returning every regular file. Symlinks are not
/// followed (avoid surprise blow-ups). Hidden directories starting with `.`
/// are descended into so that `.local/spike-*.md` etc. are reachable.
fn walk_files(root: &Path) -> Result<Vec<PathBuf>> {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut stack: Vec<PathBuf> = vec![root.to_path_buf()];
    let mut seen: HashSet<PathBuf> = HashSet::new();
    while let Some(dir) = stack.pop() {
        let canon = std::fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
        if !seen.insert(canon) {
            continue;
        }
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let ft = match entry.file_type() {
                Ok(t) => t,
                Err(_) => continue,
            };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                stack.push(path);
            } else if ft.is_file() {
                out.push(path);
            }
        }
    }
    Ok(out)
}

/// First [`SourceSpec`] whose glob matches `path`.
fn pick_spec_for_path<'a>(specs: &'a [SourceSpec], path: &Path) -> Option<&'a SourceSpec> {
    specs.iter().find(|s| simple_glob_match(&s.pattern, path))
}

/// Read + parse a single source file. Returns `Ok(None)` on parse error or
/// over-size so we can surface a soft warning instead of aborting the whole
/// ingest run on a single misbehaving file (HIGH-S2).
fn parse_one(spec: &SourceSpec, path: &Path) -> Result<Option<ParsedSource>> {
    let content = match read_source_with_limits(path) {
        Ok(s) => s,
        Err(e) => {
            // Soft warning + continue — one oversized file should not blow
            // up the whole ingest. The user gets visibility without DoS risk.
            if crate::json_envelope::selected_version()
                == Some(crate::json_envelope::JsonVersion::V2)
            {
                eprintln!("Warning: source could not be read");
            } else {
                eprintln!(
                    "  {} skipping {} (size guard): {}",
                    style("⚠").yellow(),
                    path.display(),
                    e
                );
            }
            return Ok(None);
        }
    };
    let parser = parser_for(&spec.parser);
    match parser.parse(path, &content) {
        Ok(p) => Ok(Some(p)),
        Err(e) => {
            if crate::json_envelope::selected_version()
                == Some(crate::json_envelope::JsonVersion::V2)
            {
                eprintln!("Warning: source parse failed");
            } else {
                eprintln!(
                    "  {} parse failed for {}: {}",
                    style("⚠").yellow(),
                    path.display(),
                    e
                );
            }
            Ok(None)
        }
    }
}

// ────────────────────────────────────────────────────────────────────────────
// Minimal-feature glob matcher
// ────────────────────────────────────────────────────────────────────────────

/// Matches a path against a shell-style glob: supports `*`, `**`, and `?`.
///
/// Comparison is done on the path's textual form with forward-slash
/// separators (Windows normalised). Sufficient for SPEC-004 patterns like
/// `docs/**/*.md` or `.local/spike-1-c4-*.md`. We avoid pulling `globset` as
/// a CLI-crate dep.
fn simple_glob_match(pattern: &str, path: &Path) -> bool {
    let path_str = path.to_string_lossy().replace('\\', "/");
    glob_match_str(pattern, &path_str)
}

fn glob_match_str(pattern: &str, text: &str) -> bool {
    // Convert pattern to regex-equivalent vec-of-tokens then walk via
    // recursive descent. Small patterns; cost is negligible.
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    matcher(&p, 0, &t, 0)
}

fn matcher(p: &[char], pi: usize, t: &[char], ti: usize) -> bool {
    if pi == p.len() {
        return ti == t.len();
    }
    match p[pi] {
        '*' => {
            // Detect `**` (matches across path separators) vs `*` (no `/`).
            let is_double = pi + 1 < p.len() && p[pi + 1] == '*';
            if is_double {
                // Skip the `**` and any following `/`.
                let mut rest_start = pi + 2;
                if rest_start < p.len() && p[rest_start] == '/' {
                    rest_start += 1;
                }
                // Try matching at every position in t (including end).
                if matcher(p, rest_start, t, ti) {
                    return true;
                }
                let mut k = ti;
                while k < t.len() {
                    k += 1;
                    if matcher(p, rest_start, t, k) {
                        return true;
                    }
                }
                false
            } else {
                // `*` consumes any chars except `/`.
                if matcher(p, pi + 1, t, ti) {
                    return true;
                }
                let mut k = ti;
                while k < t.len() && t[k] != '/' {
                    k += 1;
                    if matcher(p, pi + 1, t, k) {
                        return true;
                    }
                }
                false
            }
        }
        '?' => {
            if ti < t.len() && t[ti] != '/' {
                matcher(p, pi + 1, t, ti + 1)
            } else {
                false
            }
        }
        c => {
            if ti < t.len() && t[ti] == c {
                matcher(p, pi + 1, t, ti + 1)
            } else {
                false
            }
        }
    }
}

// ────────────────────────────────────────────────────────────────────────────
// Draft writes (artifact + links)
// ────────────────────────────────────────────────────────────────────────────

async fn write_planned_draft(
    ctx: &projection::MutationContext<'_>,
    allocation: &forgeplan_core::artifact::id_alloc::AllocationGuard,
    draft: &IngestArtifactDraft,
    planned: &PlannedDraft,
) -> Result<String> {
    let (id, key) = match &planned.action {
        PlannedAction::Skip { .. } => anyhow::bail!("cannot write a skipped draft"),
        PlannedAction::Update { id, key } => {
            projection::update_body_with_projection(ctx, key, &draft.body).await?;
            common::log_change(
                ctx.workspace,
                ctx.guard,
                ctx.legacy_sink,
                key,
                id,
                "ingest_update",
                "cli",
            )
            .await;
            return Ok(id.clone());
        }
        PlannedAction::Create { id, key } => (id, key),
    };
    let kind = draft_artifact_kind(&draft.kind);
    let build = |id: &str, _number: u32, canonical_key: &str| -> anyhow::Result<NewArtifact> {
        Ok(NewArtifact {
            canonical_key: canonical_key.to_string(),
            id: id.to_string(),
            kind: kind.template_key().to_string(),
            status: "draft".to_string(),
            title: draft.title.clone(),
            body: draft.body.clone(),
            depth: default_depth_for(&kind).to_string(),
            author: None,
            parent_epic: None,
            valid_until: None,
            tags: vec![format!("source=ingest:{}", draft.rule_id)],
        })
    };
    let created = forgeplan_core::artifact::id_alloc::create_artifact_with_prepared_key(
        forgeplan_core::artifact::id_alloc::PreparedKeyRequest {
            workspace: ctx.workspace,
            guard: ctx.guard,
            allocation,
            store: ctx.legacy_sink,
            kind: &kind,
            digits: 3,
            canonical_key: key.clone(),
            expected_id: id,
            build: &build,
        },
    )
    .await?;
    common::log_change(
        ctx.workspace,
        ctx.guard,
        ctx.legacy_sink,
        key,
        &created.id,
        "ingest_create",
        "cli",
    )
    .await;
    Ok(created.id)
}

// ────────────────────────────────────────────────────────────────────────────
// Output helpers
// ────────────────────────────────────────────────────────────────────────────

struct CompletedLink<'a> {
    source: &'a str,
}

struct FailedOperation<'a> {
    stage: &'static str,
    source_key: Option<&'a str>,
    requested_target: Option<&'a str>,
    relation: Option<&'a str>,
    state: &'static str,
}

fn safe_completed_links(links: &[CompletedLink<'_>]) -> serde_json::Value {
    json!(
        links
            .iter()
            .map(|link| json!({
                "source": link.source,
                "input_withheld": true,
            }))
            .collect::<Vec<_>>()
    )
}

fn safe_failed_operation(failed: Option<&FailedOperation<'_>>) -> serde_json::Value {
    match failed {
        Some(failed) => json!({
            "stage": failed.stage,
            "state": failed.state,
            "input_withheld": failed.source_key.is_some()
                || failed.requested_target.is_some() || failed.relation.is_some(),
        }),
        None => serde_json::Value::Null,
    }
}

fn rule_errors_for_output(report: &IngestReport) -> Result<serde_json::Value> {
    if crate::json_envelope::selected_version() == Some(crate::json_envelope::JsonVersion::V2) {
        Ok(json!(
            (0..report.errors.len())
                .map(|error_index| json!({
                    "code": "rule_failed",
                    "error_index": error_index,
                }))
                .collect::<Vec<_>>()
        ))
    } else {
        Ok(serde_json::to_value(&report.errors)?)
    }
}

fn post_commit_details(
    written: &[WrittenArtifact],
    links: &[CompletedLink<'_>],
    failed: Option<&FailedOperation<'_>>,
    state: &str,
    generation: Option<&str>,
) -> serde_json::Map<String, serde_json::Value> {
    let serde_json::Value::Object(details) = json!({
        "stage": "post_commit_reconcile",
        "committed_ids": written.iter().map(|item| item.id.as_str()).collect::<Vec<_>>(),
        "completed_links": safe_completed_links(links),
        "failed_operation": safe_failed_operation(failed),
        "reconcile_state": state,
        "generation_id": generation,
    }) else {
        unreachable!()
    };
    details
}

#[derive(Debug, Clone)]
struct WrittenArtifact {
    id: String,
    kind: String,
    title: String,
    rule_id: String,
    source_path: String,
}

impl WrittenArtifact {
    fn to_safe_json(&self) -> serde_json::Value {
        json!({
            "id": self.id,
            "kind": self.kind,
        })
    }

    fn to_json(&self) -> serde_json::Value {
        json!({
            "id": self.id,
            "kind": self.kind,
            "title": self.title,
            "rule_id": self.rule_id,
            "source_path": self.source_path,
        })
    }
}

fn safe_skips(report: &IngestReport) -> serde_json::Value {
    json!(
        report
            .skipped
            .iter()
            .map(|skip| match skip {
                forgeplan_core::ingest::SkipReason::SelectorMismatch { .. } => {
                    json!({"code": "selector_mismatch"})
                }
                forgeplan_core::ingest::SkipReason::MissingRequiredSection { .. } => {
                    json!({"code": "missing_required_section"})
                }
                _ => json!({"code": "other"}),
            })
            .collect::<Vec<_>>()
    )
}

fn print_text_report(
    report: &IngestReport,
    written: &[WrittenArtifact],
    skipped_existing: &[String],
    write_errors: &[String],
) {
    println!(
        "  {} {} draft(s) produced ({} skipped by engine, {} errors)",
        style("✓").green(),
        report.drafts.len(),
        report.skipped.len(),
        report.errors.len()
    );

    if !written.is_empty() {
        println!("\n  Written:");
        for w in written {
            println!(
                "    {} {} {:8} \"{}\"  ({})",
                style("+").green(),
                w.id,
                w.kind,
                w.title,
                style(&w.rule_id).dim()
            );
        }
    }

    if !skipped_existing.is_empty() {
        println!("\n  Idempotent skips:");
        for s in skipped_existing {
            println!("    {} {}", style("~").yellow(), s);
        }
    }

    if !write_errors.is_empty() {
        println!("\n  Write errors:");
        for e in write_errors {
            println!("    {} {}", style("✗").red(), e);
        }
    }
}

fn print_dry_run(report: &IngestReport, json: bool) -> Result<()> {
    if json {
        let failure_safe_v2 = crate::json_envelope::selected_version()
            == Some(crate::json_envelope::JsonVersion::V2)
            && !report.errors.is_empty();
        let mut payload = json!({
            "drafts": if failure_safe_v2 {
                json!([])
            } else {
                json!(report.drafts.iter().map(draft_to_json).collect::<Vec<_>>())
            },
            "skipped": if failure_safe_v2 {
                safe_skips(report)
            } else {
                serde_json::to_value(&report.skipped)?
            },
            "errors": rule_errors_for_output(report)?,
            "_next_action": null,
        });
        if failure_safe_v2 {
            let object = payload.as_object_mut().expect("report object");
            object.insert("draft_count".into(), json!(report.drafts.len()));
            object.insert("committed_count".into(), json!(0));
            object.insert("committed_ids".into(), json!([]));
            object.insert("rule_error_count".into(), json!(report.errors.len()));
        }
        print_result(payload)?;
        return Ok(());
    }

    println!(
        "  {} dry-run: {} draft(s) would be written",
        style("⊘").dim(),
        report.drafts.len()
    );
    for d in &report.drafts {
        println!(
            "    {} {:8} \"{}\"  ({})",
            style("+").green(),
            kind_label(&d.kind),
            d.title,
            style(&d.rule_id).dim()
        );
    }
    if !report.errors.is_empty() {
        println!("\n  Errors during apply:");
        for e in &report.errors {
            println!(
                "    {} [{}] {}: {}",
                style("✗").red(),
                e.rule_id,
                e.source_path,
                e.message
            );
        }
    }
    println!("\nDone.");
    Ok(())
}

fn primary_next_action(written: &[WrittenArtifact]) -> Option<String> {
    written
        .first()
        .map(|w| format!("forgeplan validate {}", w.id))
}

fn draft_to_json(d: &IngestArtifactDraft) -> serde_json::Value {
    json!({
        "kind": kind_label(&d.kind),
        "title": d.title,
        "rule_id": d.rule_id,
        "source_path": d.source_path,
        "source_hash": d.source_hash,
        "links": d.links.iter().map(|l| json!({
            "target": l.target,
            "relation": l.relation,
            "if_exists": format!("{:?}", l.if_exists).to_lowercase(),
        })).collect::<Vec<_>>(),
    })
}

fn print_result(value: serde_json::Value) -> Result<()> {
    crate::json_envelope::emit_result(&value)?;
    Ok(())
}

fn emit_error(
    json: bool,
    code: &str,
    safe_error: &str,
    safe_fix: Option<&str>,
    legacy_error: std::fmt::Arguments<'_>,
    legacy_fix: Option<std::fmt::Arguments<'_>>,
) -> Result<()> {
    if json
        && crate::json_envelope::selected_version() == Some(crate::json_envelope::JsonVersion::V2)
    {
        let details = serde_json::Map::from_iter([
            ("error".into(), json!(safe_error)),
            ("fix".into(), json!(safe_fix)),
            ("_next_action".into(), serde_json::Value::Null),
        ]);
        let message = "ingest input or processing failed";
        crate::json_envelope::emit_failure(&(), code, message, &details)?;
        eprintln!("Error: {message}");
        return Ok(());
    }
    if json {
        let legacy = json!({
            "error": legacy_error.to_string(),
            "fix": legacy_fix.map(|fix| fix.to_string()),
            "_next_action": null,
        });
        crate::json_envelope::emit_failure(
            &legacy,
            code,
            "ingest input or processing failed",
            &serde_json::Map::new(),
        )?;
    }
    eprintln!("Error: {legacy_error}");
    if let Some(fix) = legacy_fix {
        eprintln!("Fix: {fix}");
    }
    Ok(())
}

fn kind_label(k: &ArtifactTargetKind) -> String {
    match k {
        ArtifactTargetKind::Prd => "prd",
        ArtifactTargetKind::Adr => "adr",
        ArtifactTargetKind::Epic => "epic",
        ArtifactTargetKind::Note => "note",
        ArtifactTargetKind::Spec => "spec",
        ArtifactTargetKind::Problem => "problem",
        // `ArtifactTargetKind` is `#[non_exhaustive]` (Audit Round 2):
        // unknown variants render as `unknown` so the CLI doesn't crash on
        // a stale binary against a newer mapping.
        _ => "unknown",
    }
    .to_string()
}

fn default_depth_for(kind: &ArtifactKind) -> &'static str {
    match kind {
        ArtifactKind::Note
        | ArtifactKind::EvidencePack
        | ArtifactKind::ProblemCard
        | ArtifactKind::SolutionPortfolio
        | ArtifactKind::RefreshReport => "tactical",
        _ => "standard",
    }
}

// ────────────────────────────────────────────────────────────────────────────
// Tests
// ────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn post_commit_failure_retains_ids_and_link_stages_without_source_payload() {
        let written = vec![WrittenArtifact {
            id: "note-committed".into(),
            kind: "note".into(),
            title: "sentinel-source-secret".into(),
            rule_id: "rule".into(),
            source_path: "sentinel-source-secret.md".into(),
        }];
        let links = vec![CompletedLink {
            source: "note-committed",
        }];
        let failed = FailedOperation {
            stage: "link_write",
            source_key: Some("note-committed"),
            requested_target: Some("ADR-002"),
            relation: Some("informs"),
            state: "unknown",
        };
        let details = post_commit_details(
            &written,
            &links,
            Some(&failed),
            "diagnostic_blocked",
            Some("gen-123"),
        );
        assert_eq!(details["committed_ids"], json!(["note-committed"]));
        assert_eq!(
            details["completed_links"],
            json!([{"source":"note-committed","input_withheld":true}])
        );
        assert_eq!(
            details["failed_operation"],
            json!({"stage":"link_write","state":"unknown","input_withheld":true})
        );
        let serialized_details = serde_json::to_string(&details).unwrap();
        assert!(!serialized_details.contains("ADR-001"));
        assert!(!serialized_details.contains("ADR-002"));
        assert!(!serialized_details.contains("informs"));
        assert_eq!(details["reconcile_state"], "diagnostic_blocked");
        assert_eq!(details["generation_id"], "gen-123");
        assert!(!serialized_details.contains("sentinel-source-secret"));
    }

    #[test]
    fn glob_simple_star_in_segment() {
        assert!(glob_match_str("docs/*.md", "docs/foo.md"));
        assert!(!glob_match_str("docs/*.md", "docs/sub/foo.md"));
    }

    #[test]
    fn glob_double_star_crosses_segments() {
        assert!(glob_match_str("docs/**/*.md", "docs/sub/foo.md"));
        assert!(glob_match_str("docs/**/*.md", "docs/foo.md"));
        assert!(glob_match_str("**/foo.md", "a/b/foo.md"));
    }

    #[test]
    fn glob_question_mark_one_char() {
        assert!(glob_match_str("a?.md", "ab.md"));
        assert!(!glob_match_str("a?.md", "abc.md"));
        assert!(!glob_match_str("a?.md", "a/.md"));
    }

    #[test]
    fn glob_literal_segment_match() {
        assert!(glob_match_str(
            ".local/spike-1-c4-*.md",
            ".local/spike-1-c4-scoring.md"
        ));
        assert!(!glob_match_str(
            ".local/spike-1-c4-*.md",
            ".local/spike-2-c4-scoring.md"
        ));
    }

    #[test]
    fn simple_glob_match_path_uses_forward_slashes() {
        let p = PathBuf::from("docs").join("foo.md");
        assert!(simple_glob_match("docs/foo.md", &p));
    }

    #[test]
    fn kind_label_covers_all_target_kinds() {
        assert_eq!(kind_label(&ArtifactTargetKind::Prd), "prd");
        assert_eq!(kind_label(&ArtifactTargetKind::Adr), "adr");
        assert_eq!(kind_label(&ArtifactTargetKind::Epic), "epic");
        assert_eq!(kind_label(&ArtifactTargetKind::Note), "note");
        assert_eq!(kind_label(&ArtifactTargetKind::Spec), "spec");
        assert_eq!(kind_label(&ArtifactTargetKind::Problem), "problem");
    }

    #[test]
    fn artifact_kind_from_draft_maps_each_variant() {
        assert!(matches!(
            draft_artifact_kind(&ArtifactTargetKind::Prd),
            ArtifactKind::Prd
        ));
        assert!(matches!(
            draft_artifact_kind(&ArtifactTargetKind::Problem),
            ArtifactKind::ProblemCard
        ));
        assert!(matches!(
            draft_artifact_kind(&ArtifactTargetKind::Note),
            ArtifactKind::Note
        ));
    }

    #[test]
    fn default_depth_selection() {
        assert_eq!(default_depth_for(&ArtifactKind::Prd), "standard");
        assert_eq!(default_depth_for(&ArtifactKind::Note), "tactical");
        assert_eq!(default_depth_for(&ArtifactKind::EvidencePack), "tactical");
        assert_eq!(default_depth_for(&ArtifactKind::Epic), "standard");
    }

    // ── HIGH-S2: size + nesting limits ──────────────────────────────

    #[test]
    fn read_mapping_with_limits_rejects_oversized_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("big.yaml");
        let big = "a: ".to_string() + &"x".repeat((MAX_MAPPING_SIZE as usize) + 4096);
        std::fs::write(&p, big).unwrap();
        let err = read_mapping_with_limits(&p).expect_err("should reject");
        assert_eq!(err.code, "ingest_mapping_size_exceeded");
        assert!(format!("{err}").contains("too large"));
    }

    #[test]
    fn read_mapping_with_limits_rejects_too_deep_yaml() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("deep.yaml");
        let mut s = String::new();
        for _ in 0..(MAX_MAPPING_NESTING + 50) {
            s.push('[');
        }
        std::fs::write(&p, s).unwrap();
        let err = read_mapping_with_limits(&p).expect_err("should reject");
        assert_eq!(err.code, "ingest_mapping_depth_exceeded");
        assert!(format!("{err}").contains("too deeply nested"));
    }

    #[test]
    fn read_source_with_limits_rejects_oversized_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("big.md");
        // Slightly over MAX_SOURCE_SIZE with literal bytes.
        let len = (MAX_SOURCE_SIZE as usize) + 4096;
        let big = "x".repeat(len);
        std::fs::write(&p, big).unwrap();
        let err = read_source_with_limits(&p).expect_err("should reject");
        assert!(format!("{err}").contains("too large"));
    }

    #[test]
    fn read_source_with_limits_accepts_normal_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("ok.md");
        std::fs::write(&p, "# heading\nbody\n").unwrap();
        let content = read_source_with_limits(&p).expect("ok");
        assert!(content.contains("heading"));
    }

    // ── NEW-S-H1 (Audit Round 2): source nesting guard ──────────────────

    #[test]
    fn read_source_with_limits_rejects_deep_nesting() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("bomb.yaml");
        // 1000 unmatched `[` opens — well over MAX_SOURCE_NESTING (256).
        let mut content = String::new();
        for _ in 0..1000 {
            content.push('[');
        }
        std::fs::write(&p, content).unwrap();
        let err = read_source_with_limits(&p).expect_err("should reject");
        let msg = format!("{err}");
        assert!(
            msg.contains("too deeply nested") || msg.contains("stack-overflow"),
            "unexpected error: {msg}"
        );
    }

    #[test]
    fn read_source_with_limits_string_literals_do_not_count() {
        // A realistic source containing 1000 literal `[` bytes inside a
        // double-quoted YAML scalar must NOT trip the nesting guard.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("literal.yaml");
        let mut content = String::from("key: \"");
        for _ in 0..1000 {
            content.push('[');
        }
        content.push('"');
        content.push('\n');
        std::fs::write(&p, content).unwrap();
        let _ = read_source_with_limits(&p).expect("string-literal `[` must not count");
    }
    #[test]
    fn failed_operation_withholds_uncommitted_input() {
        let failed = FailedOperation {
            stage: "link_write",
            state: "unknown",
            source_key: Some("secret-source"),
            requested_target: Some("secret-target"),
            relation: Some("secret-relation"),
        };
        let value = safe_failed_operation(Some(&failed));
        assert_eq!(
            value,
            json!({"stage":"link_write","state":"unknown","input_withheld":true})
        );
        assert!(!value.to_string().contains("secret-"));
        assert!(safe_failed_operation(None).is_null());
        let links = [CompletedLink {
            source: "note-committed",
        }];
        let links = safe_completed_links(&links);
        assert_eq!(
            links,
            json!([{"source":"note-committed","input_withheld":true}])
        );
        assert!(!links.to_string().contains("secret-"));
    }
}
