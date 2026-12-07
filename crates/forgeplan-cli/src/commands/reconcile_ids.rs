//! `forgeplan reconcile-ids` — manual cleanup tool for post-merge identity
//! coherence issues per PROB-060 / RFC-009 §Phase 2.4.
//!
//! ## What this command does
//!
//! Walks `.forgeplan/<kind_dir>/*.md`, inspects frontmatter + filename, and
//! detects four categories of drift introduced when artifacts are touched
//! without going through the canonical MCP/CLI path (red-line #11) or when
//! Phase 1.x → Phase 2 migration left a partial state:
//!
//! 1. **`filename_mismatch`** — artifact has `assigned_number: N` but the
//!    on-disk filename does not match `<KIND>-<NNN>-<slug-suffix>.md` shape.
//!    Apply mode renames to canonical pattern (using `git mv` when the file
//!    is tracked, `fs::rename` otherwise).
//! 2. **`missing_predicted`** — artifact has a `slug` but no
//!    `predicted_number` field (legacy migration didn't carry it). Apply
//!    mode auto-fills `predicted_number = assigned_number` when set, else
//!    `1` as the fallback (the field is purely informational outside CI).
//! 3. **`body_links_drift`** — the body's `## Related` / `## Related
//!    Artifacts` table mentions IDs that are NOT present in frontmatter
//!    `links:`. Reported only — never auto-modified, because cross-artifact
//!    `links:` mutations belong to `forgeplan_link` (red-line #11).
//! 4. **`duplicate_assigned`** — two or more artifacts of the same kind
//!    share the same `assigned_number`. Always **flagged for manual
//!    resolution** — auto-fixing would risk silent data loss.
//!
//! ## Boundaries (red-line #11)
//!
//! The ordinary drift repair writes artifact content through the frontmatter
//! helpers and atomic file operations. Identity repair additionally invokes
//! the owning index reconciler after canonical publication. A complete
//! canonical snapshot can be read while legacy index reconciliation is
//! pending, but ordinary mutation stays fenced until explicit recovery.
//!
//! ## Exit codes
//!
//! - `0` — workspace coherent (no actions reported, or apply mode applied
//!   all proposed fixes successfully)
//! - `1` — drift detected in `--check-only` mode, or unfixable categories
//!   were reported (`duplicate_assigned`, `body_links_drift`), or the
//!   identity-repair plan still holds an unresolved reference
//! - `2` — workspace error (no `.forgeplan/`, scan failure, stale plan,
//!   refused repair)
//!
//! ## The identity repair (SPEC-009)
//!
//! Three modes extend the command. They are mutually exclusive — a plan,
//! an apply and a recovery are three different operations:
//!
//! - `--plan-out <file>` writes the version-1 repair plan of the
//!   workspace. Planning is read-only: the workspace is not changed, and
//!   only the plan file is written. A reference that no review has
//!   attributed stays unresolved, and the command exits 1.
//! - `--apply-plan <file>` applies the plan. The plan is re-checked
//!   against the workspace under the workspace lock — the workspace, the
//!   Git identity, the whole inventory, the group membership, every
//!   source and reference hash and every target path. A stale plan is
//!   refused. The repair is preserve-all: nothing is deleted, nothing is
//!   merged, and no historical display number is rewritten.
//! - `--recover <transaction-id> [--rollback]` reports a repair
//!   transaction, or restores the preimages of the files it published.
//!   The rollback accepts only the expected post-images and pre-images;
//!   an unrelated edit is never overwritten, and the journal keeps the
//!   exact conflict.
//!
//! The recovery journal of a transaction lives in
//! `.forgeplan/identity-repair/<transaction-id>/`: the manifest, the
//! preimages of every file the transaction touches, the planned
//! post-image hashes and the per-operation state. The preimages and the
//! manifest are fsynced before the first mutation.
//!
//! ## --report-cross-pr (deferred Phase 4 work)
//!
//! The flag is accepted for forward-compat with RFC-009 §Phase 2.4 — full
//! cross-PR `Refs:` drift detection requires walking commit messages on
//! sibling branches and is out of scope for the in-workspace pass. When
//! the flag is supplied we emit a single informational entry into the
//! report so JSON consumers can detect the no-op explicitly.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result};
use chrono::Utc;
use clap::Args;
use forgeplan_core::artifact::frontmatter::{
    Frontmatter, assigned_number_from_frontmatter, parse_frontmatter,
    predicted_number_from_frontmatter, render_frontmatter, slug_from_frontmatter,
};
use forgeplan_core::artifact::identity_repair::{
    JournalStatus, OperationState, PILOT_REFERENCE_DECISIONS, PlannedReference, ReferenceDecision,
    RepairPlan, apply_repair_plan, build_repair_plan, census_workspace, inspect_repair_journal,
    merge_decisions, read_decision_file, read_plan_json, repair_journal_dir, repair_journal_root,
    rollback_repair, write_plan_json,
};
use forgeplan_core::artifact::types::{ArtifactKind, is_canonical_key};
use forgeplan_core::constellation::facade::RepairReconcileOutcome;
use serde::Serialize;

/// CLI arguments for `forgeplan reconcile-ids`.
#[derive(Debug, Clone, Args, Default)]
pub struct ReconcileIdsArgs {
    /// Workspace root containing `.forgeplan/`. Default: walk-up search
    /// from cwd. May also be a `.forgeplan/` directory directly.
    #[arg(long)]
    pub workspace: Option<PathBuf>,

    /// Report inconsistencies without modifying files. Default is apply
    /// mode (auto-rename + auto-fill `predicted_number`).
    #[arg(long)]
    pub check_only: bool,

    /// Forward-compat flag for RFC-009 §Phase 2.4 cross-PR ref-drift
    /// detection. The current implementation surfaces a no-op marker in
    /// the JSON output; cross-PR walking is deferred (see module docs).
    #[arg(long)]
    pub report_cross_pr: bool,

    /// Emit JSON report to stdout (schema_version 1). Default is a
    /// scannable human-readable summary.
    #[arg(long)]
    pub json: bool,

    /// Write a version-1 identity-repair plan to this file. Planning does
    /// not change the workspace. Publication is refused on non-Unix
    /// platforms until its durable, pinned destination can be verified.
    #[arg(long, value_name = "FILE")]
    pub plan_out: Option<PathBuf>,

    /// Apply a version-1 identity-repair plan. The plan is re-checked
    /// against the workspace under the workspace lock; a stale plan is
    /// refused.
    #[arg(long, value_name = "FILE")]
    pub apply_plan: Option<PathBuf>,

    /// Link a new plan or an explicit rollback recovery to a blocked transaction.
    #[arg(long, value_name = "TXN")]
    pub after_blocked: Option<String>,

    /// Recover an identity-repair transaction by its identifier. With
    /// `--rollback` the transaction's preimages are restored.
    #[arg(long, value_name = "TXN")]
    pub recover: Option<String>,

    /// Publish a fully prepared staged journal before explicit recovery.
    #[arg(long)]
    pub publish_prepared: bool,

    /// Roll the recovered transaction back to its preimages.
    #[arg(long)]
    pub rollback: bool,

    /// Retry owner-specific index reconciliation for a pending repair.
    #[arg(long)]
    pub reconcile_index: bool,
}

/// Same kind list as `migrate-dry-run` — `Memory` is excluded from
/// lifecycle/identity tracking.
const SCAN_KINDS: &[ArtifactKind] = &[
    ArtifactKind::Prd,
    ArtifactKind::Rfc,
    ArtifactKind::Adr,
    ArtifactKind::Epic,
    ArtifactKind::Spec,
    ArtifactKind::ProblemCard,
    ArtifactKind::SolutionPortfolio,
    ArtifactKind::EvidencePack,
    ArtifactKind::Note,
    ArtifactKind::RefreshReport,
];

/// Stable lexicographic key for `ArtifactKind` (matches `migrate_dry_run`).
fn kind_sort_key(k: &ArtifactKind) -> String {
    k.prefix().trim_end_matches('-').to_string()
}

/// Lowercase one-shot kind name (e.g. "prd", "rfc").
fn kind_key(k: &ArtifactKind) -> &'static str {
    k.prefix().trim_end_matches('-')
}

/// Uppercase prefix used in canonical filename pattern (`PRD-074-slug.md`).
/// Prefer this over hard-coding `"PRD"` so all kinds stay supported.
fn kind_uppercase_prefix(k: &ArtifactKind) -> String {
    k.prefix().trim_end_matches('-').to_uppercase()
}

/// PROB-060 Phase 0b Round 2 [SEC-5 CWE-200]: redact filesystem paths in
/// error messages so absolute filesystem paths don't leak CI layout.
/// Workspace-relative paths are safe to surface; outside-workspace paths
/// are stripped to basename. Mirrors the helper in `ci_assign_id.rs`.
fn redact_path(workspace: &Path, path: &Path) -> String {
    if let Ok(rel) = path.strip_prefix(workspace) {
        return rel.display().to_string();
    }
    path.file_name()
        .and_then(|n| n.to_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| "<unknown>".to_string())
}

/// One drift category surfaced in the report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Category {
    FilenameMismatch,
    MissingPredicted,
    BodyLinksDrift,
    DuplicateAssigned,
    /// Forward-compat marker — emitted only when `--report-cross-pr` is
    /// supplied to make the no-op explicit to JSON consumers.
    CrossPrDeferred,
}

impl Category {
    fn as_str(self) -> &'static str {
        match self {
            Self::FilenameMismatch => "filename_mismatch",
            Self::MissingPredicted => "missing_predicted",
            Self::BodyLinksDrift => "body_links_drift",
            Self::DuplicateAssigned => "duplicate_assigned",
            Self::CrossPrDeferred => "cross_pr_deferred",
        }
    }
}

/// Single discovered artifact (intermediate scan record).
#[derive(Debug, Clone)]
struct ArtifactRecord {
    path: PathBuf,
    kind: ArtifactKind,
    fm: Frontmatter,
    body: String,
    slug: Option<String>,
    predicted: Option<u32>,
    assigned: Option<u32>,
}

/// One reported drift action.
#[derive(Debug, Clone)]
pub struct ReconcileAction {
    pub category: Category,
    /// Display-form id when known (e.g. "PRD-074", "PRD-74?", or the slug
    /// for legacy artifacts). Best-effort — never the source of truth.
    pub artifact_id: String,
    pub artifact_path: PathBuf,
    /// Human-readable JSON map of the current state relevant to the
    /// finding (filename, frontmatter snippet, etc.).
    pub current_state: serde_json::Value,
    /// JSON description of what we propose to do.
    pub suggested_fix: serde_json::Value,
    /// `Some(true)` after a successful apply, `Some(false)` after a
    /// reported-only category that we never auto-fix, `None` for
    /// `--check-only` runs that didn't attempt to apply at all.
    pub applied: Option<bool>,
}

/// Aggregated reconcile report.
#[derive(Debug, Clone)]
pub struct ReconcileReport {
    pub workspace: PathBuf,
    pub check_only: bool,
    pub actions: Vec<ReconcileAction>,
    pub scan_errors: Vec<(PathBuf, String)>,
    pub per_kind_count: BTreeMap<String, usize>,
}

impl ReconcileReport {
    pub fn has_unresolved(&self) -> bool {
        // Anything not successfully applied counts as unresolved.
        // CrossPrDeferred is informational only and does NOT count.
        self.actions
            .iter()
            .any(|a| a.category != Category::CrossPrDeferred && a.applied != Some(true))
    }
}

/// Resolve workspace `.forgeplan/` directory. Mirrors `migrate_dry_run`
/// resolver — accepts either project root containing `.forgeplan/` or
/// the directory itself.
fn resolve_forgeplan_dir(arg: Option<&Path>) -> Result<PathBuf> {
    if let Some(p) = arg {
        let candidate = p.to_path_buf();
        if !candidate.is_dir() {
            anyhow::bail!("workspace path does not exist: {}", candidate.display());
        }
        let nested = candidate.join(".forgeplan");
        if nested.is_dir() {
            return Ok(nested);
        }
        if candidate
            .file_name()
            .and_then(|s| s.to_str())
            .map(|s| s == ".forgeplan")
            .unwrap_or(false)
        {
            return Ok(candidate);
        }
        anyhow::bail!(
            "reconcile-ids: no .forgeplan/ directory found at {}",
            candidate.display()
        );
    }
    let cwd = std::env::current_dir()?;
    forgeplan_core::workspace::find_workspace(&cwd)
        .ok_or_else(|| anyhow::anyhow!("No .forgeplan/ workspace found from {}", cwd.display()))
}

/// Result of walking every artifact `.md` under known kind subdirectories.
/// Returned as `(records, scan_errors)` где scan_errors carries `(path, message)`
/// pairs для files that failed to parse — non-fatal continuation.
type DiscoverResult = (Vec<ArtifactRecord>, Vec<(PathBuf, String)>);

/// Walk every artifact `.md` under known kind subdirectories.
fn discover_artifacts(forgeplan_dir: &Path) -> Result<DiscoverResult> {
    if !forgeplan_dir.is_dir() {
        anyhow::bail!(
            "workspace not found: {} is not a directory",
            forgeplan_dir.display()
        );
    }
    let mut records = Vec::new();
    let mut scan_errors: Vec<(PathBuf, String)> = Vec::new();

    for kind in SCAN_KINDS {
        let kind_dir = forgeplan_dir.join(kind.dir_name());
        if !kind_dir.is_dir() {
            continue;
        }
        let entries = match fs::read_dir(&kind_dir) {
            Ok(e) => e,
            Err(e) => {
                scan_errors.push((kind_dir.clone(), format!("read_dir failed: {e}")));
                continue;
            }
        };
        // [LOW-1 fix] Don't `.flatten()` here — silently dropping per-entry
        // IO errors masks transient FS issues (permission, broken inode,
        // unreadable symlink). Surface them as scan errors so downstream
        // tooling can react. Mirrors the loud-but-non-fatal posture
        // ci_assign_id.rs uses for parse failures.
        for entry_res in entries {
            let entry = match entry_res {
                Ok(e) => e,
                Err(e) => {
                    scan_errors.push((kind_dir.clone(), format!("read_dir entry failed: {e}")));
                    continue;
                }
            };
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(ext) = path.extension().and_then(|s| s.to_str()) else {
                continue;
            };
            if ext != "md" {
                continue;
            }
            match read_record(&path, kind) {
                Ok(r) => records.push(r),
                Err(e) => scan_errors.push((path.clone(), e.to_string())),
            }
        }
    }
    Ok((records, scan_errors))
}

fn read_record(path: &Path, kind: &ArtifactKind) -> Result<ArtifactRecord> {
    let content = fs::read_to_string(path).map_err(|e| anyhow::anyhow!("read file: {e}"))?;
    let (fm, body) =
        parse_frontmatter(&content).map_err(|e| anyhow::anyhow!("parse frontmatter: {e}"))?;
    let slug = slug_from_frontmatter(&fm).map(|s| s.to_string());
    // [HIGH-1 fix mirror of ci_assign_id.rs:418-431] When the frontmatter
    // does carry a slug, re-validate it against the SPEC-005 shape. Slugs
    // flow into filenames, hint suggestions, JSON output, and (downstream)
    // git command arguments — a malformed slug here means the artifact
    // was edited outside the canonical CLI/MCP path (red-line #11) or
    // PR-tampered. Fail the scan loudly rather than letting bogus content
    // reach apply-mode rename and downstream consumers. Legacy artifacts
    // that pre-date the slug field have `slug: None` — those are skipped.
    if let Some(s) = slug.as_deref()
        && !is_canonical_key(s)
    {
        anyhow::bail!("malformed slug {s:?}: not a canonical key");
    }
    let predicted = predicted_number_from_frontmatter(&fm);
    let assigned = assigned_number_from_frontmatter(&fm);
    Ok(ArtifactRecord {
        path: path.to_path_buf(),
        kind: kind.clone(),
        fm,
        body,
        slug,
        predicted,
        assigned,
    })
}

/// Best-effort display form for an artifact (used purely for human / JSON
/// reporting — never as a key).
fn record_display_id(r: &ArtifactRecord) -> String {
    let prefix = kind_uppercase_prefix(&r.kind);
    match (r.assigned, r.predicted) {
        (Some(n), _) => format!("{prefix}-{n:03}"),
        (None, Some(n)) => format!("{prefix}-{n}?"),
        (None, None) => r.slug.clone().unwrap_or_else(|| {
            r.path
                .file_stem()
                .and_then(|s| s.to_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| "<unknown>".to_string())
        }),
    }
}

/// Compute the canonical filename for an artifact when `assigned_number`
/// is set. Pattern: `<KIND>-<NNN>-<slug-suffix>.md`. The slug-suffix is
/// the `slug` field with the kind prefix stripped (slugs are kind-prefixed
/// per ADR-012 invariant I-1).
///
/// Returns `None` when the prerequisite fields aren't present (caller
/// already validated this is the `filename_mismatch` category candidate).
fn canonical_filename(r: &ArtifactRecord) -> Option<String> {
    let n = r.assigned?;
    let slug = r.slug.as_deref()?;
    let kind_prefix_lower = kind_key(&r.kind);
    // slug shape per ADR-012 is `<kind>-<suffix>` — strip the prefix to
    // avoid double-prefixing. If the slug somehow lacks the expected
    // prefix we fall back to the full slug as suffix.
    let suffix = slug
        .strip_prefix(&format!("{kind_prefix_lower}-"))
        .unwrap_or(slug);
    let prefix_upper = kind_uppercase_prefix(&r.kind);
    Some(format!("{prefix_upper}-{n:03}-{suffix}.md"))
}

/// Whether the on-disk filename already matches the canonical pattern.
fn filename_matches_canonical(r: &ArtifactRecord) -> bool {
    // A document minted under its canonical key is filed as `<key>.md`; the
    // display-number name is the historical form. Both are canonical, and
    // only the historical one is a mismatch worth reporting.
    if let Some(slug) = r.slug.as_deref().filter(|slug| !slug.is_empty())
        && r.path.file_name().and_then(|name| name.to_str()) == Some(format!("{slug}.md").as_str())
    {
        return true;
    }
    let Some(expected) = canonical_filename(r) else {
        return true; // not eligible; treat as match to skip
    };
    r.path
        .file_name()
        .and_then(|s| s.to_str())
        .map(|fname| fname == expected)
        .unwrap_or(false)
}

/// Extract artifact ID tokens (e.g. `PRD-074`, `PROB-060`) from a markdown
/// body. We scan for tokens of the form `<UPPER>+-<digits>+` and validate
/// the prefix maps to a known kind. Used for body-links-drift detection.
fn body_artifact_refs(body: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    // Hand-rolled scanner to avoid pulling regex in for one site. We accept
    // tokens shaped `<UPPER+>-<DIGIT+>` with an optional trailing `?`.
    let bytes = body.as_bytes();
    let n = bytes.len();
    let mut i = 0;
    while i < n {
        // start of a candidate token must be ASCII uppercase
        if !bytes[i].is_ascii_uppercase() {
            i += 1;
            continue;
        }
        // walk uppercase letters
        let prefix_start = i;
        while i < n && bytes[i].is_ascii_uppercase() {
            i += 1;
        }
        let prefix_end = i;
        // require literal '-' next
        if i >= n || bytes[i] != b'-' {
            continue;
        }
        i += 1;
        // walk digits
        let digits_start = i;
        while i < n && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == digits_start {
            // No digits after the dash — not a valid token.
            continue;
        }
        let digits_end = i;
        // optional trailing '?' (predicted-id marker pre-merge)
        let mut tok_end = digits_end;
        if tok_end < n && bytes[tok_end] == b'?' {
            tok_end += 1;
        }
        // Boundary check: token must not be glued to another alphanumeric
        if tok_end < n && (bytes[tok_end].is_ascii_alphanumeric() || bytes[tok_end] == b'_') {
            // not a clean token boundary; skip
            continue;
        }
        let prefix = &body[prefix_start..prefix_end];
        // Accept only known artifact-kind prefixes. References like
        // `WIDGET-12` whose prefix maps to no kind are filtered here.
        let lower = prefix.to_ascii_lowercase();
        if ArtifactKind::from_slug_prefix(&lower).is_none() {
            continue;
        }
        // Strip `?` for canonical form. The empty-digits case is already
        // rejected at the `i == digits_start` guard above, so the slice
        // here is always non-empty.
        let tok = &body[prefix_start..digits_end];
        out.insert(tok.to_string());
    }
    out
}

/// Frontmatter `links:` is a sequence of `{target: <id>, relation: <rel>}`
/// entries. Returns the set of `target` values lowercased for
/// case-insensitive comparison against body-extracted IDs.
fn frontmatter_link_targets(fm: &Frontmatter) -> HashSet<String> {
    let mut out = HashSet::new();
    let Some(serde_yaml::Value::Sequence(seq)) = fm.get("links") else {
        return out;
    };
    for entry in seq {
        if let Some(target) = entry.get("target").and_then(|v| v.as_str()) {
            out.insert(target.trim().to_ascii_uppercase());
        }
    }
    out
}

// =====================================================================
// Detection
// =====================================================================

fn detect_filename_mismatch(r: &ArtifactRecord) -> Option<(String, String)> {
    if r.assigned.is_none() || r.slug.is_none() {
        return None;
    }
    if filename_matches_canonical(r) {
        return None;
    }
    let current = r
        .path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("<unknown>")
        .to_string();
    let expected = canonical_filename(r)?;
    Some((current, expected))
}

fn detect_missing_predicted(r: &ArtifactRecord) -> Option<u32> {
    r.slug.as_ref()?;
    if r.predicted.is_some() {
        return None;
    }
    // Auto-fill: prefer assigned, else fall back to 1 (synthetic placeholder)
    Some(r.assigned.unwrap_or(1))
}

fn detect_body_links_drift(r: &ArtifactRecord) -> Option<Vec<String>> {
    let body_refs = body_artifact_refs(&r.body);
    if body_refs.is_empty() {
        return None;
    }
    let frontmatter_targets = frontmatter_link_targets(&r.fm);
    // Figure out artifact's own canonical id (uppercase) to exclude self-refs.
    let prefix_upper = kind_uppercase_prefix(&r.kind);
    let self_id_assigned = r
        .assigned
        .map(|n| format!("{prefix_upper}-{n:03}"))
        .unwrap_or_default();
    let self_id_predicted = r
        .predicted
        .map(|n| format!("{prefix_upper}-{n}"))
        .unwrap_or_default();
    // LOW-2 (w4-security-audit): fall back to the `id` field from the outer
    // frontmatter when `assigned_number` / `predicted_number` are absent —
    // common for fresh-init artifacts whose outer wrapper carries only the
    // canonical `id: PRD-001` form. Without this, the artifact's own heading
    // (`# PRD-001: …`) and inner-frontmatter `id:` line are misreported as
    // body_links_drift on a clean workspace.
    let self_id_from_fm =
        r.fm.get("id")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_ascii_uppercase())
            .unwrap_or_default();

    let drifted: Vec<String> = body_refs
        .into_iter()
        .filter(|tok| {
            let upper = tok.to_ascii_uppercase();
            if upper == self_id_assigned
                || upper == self_id_predicted
                || (!self_id_from_fm.is_empty() && upper == self_id_from_fm)
            {
                return false;
            }
            !frontmatter_targets.contains(&upper)
        })
        .collect();
    if drifted.is_empty() {
        None
    } else {
        let mut sorted = drifted;
        sorted.sort();
        Some(sorted)
    }
}

fn detect_duplicate_assigned(records: &[ArtifactRecord]) -> Vec<Vec<usize>> {
    let mut groups: HashMap<(String, u32), Vec<usize>> = HashMap::new();
    for (idx, r) in records.iter().enumerate() {
        if let Some(n) = r.assigned {
            groups
                .entry((kind_sort_key(&r.kind), n))
                .or_default()
                .push(idx);
        }
    }
    groups
        .into_values()
        .filter(|v| v.len() >= 2)
        .map(|mut v| {
            v.sort();
            v
        })
        .collect()
}

// =====================================================================
// Apply
// =====================================================================

/// Whether `path` is currently tracked by git in its parent worktree.
/// Returns `false` on any git error (not a repo, command not found, etc.)
/// — caller falls back to `fs::rename`.
fn is_git_tracked(path: &Path) -> bool {
    let parent = match path.parent() {
        Some(p) => p,
        None => return false,
    };
    let output = Command::new("git")
        .arg("ls-files")
        .arg("--error-unmatch")
        .arg("--")
        .arg(path)
        .current_dir(parent)
        .output();
    match output {
        Ok(o) => o.status.success(),
        Err(_) => false,
    }
}

/// Rename `from` → `to`. Uses `git mv` if the file is tracked (preserves
/// history), `fs::rename` otherwise. Returns the new path on success.
///
/// [HIGH-1 fix mirror of ci_assign_id.rs:752-782 / 658-683 SEC-6 block]
/// Hardening:
/// 1. **Symlink check** — `symlink_metadata` (does NOT traverse) + reject
///    any source that is a symlink. A PR-tampered `.forgeplan/prds/x.md`
///    pointing at `/etc/passwd` would otherwise be moved.
/// 2. **Workspace boundary** — if `canonical_workspace` is supplied,
///    assert that the canonicalized source AND the canonicalized parent
///    of the target both stay under the workspace root. Defends against
///    relative-`..` slugs that escape `.forgeplan/`.
/// 3. **`--` separator** on `git mv` — explicit `mv -- <from> <to>`
///    prevents future flag-injection regressions if `from`/`to` ever
///    accept untrusted prefixes.
fn rename_with_git_fallback(
    from: &Path,
    to: &Path,
    canonical_workspace: Option<&Path>,
) -> Result<PathBuf> {
    if to.exists() {
        anyhow::bail!("destination already exists: {}", to.display());
    }

    // [SEC-6 CWE-367] symlink check: refuse to follow symlinks. Use
    // `symlink_metadata` which never traverses, unlike `metadata()`.
    let lmeta = fs::symlink_metadata(from)
        .map_err(|e| anyhow::anyhow!("stat {} (symlink check): {e}", from.display()))?;
    if lmeta.file_type().is_symlink() {
        anyhow::bail!(
            "reconcile-ids: refusing to follow symlink artifact {} [SEC-6]",
            from.display()
        );
    }

    // [SEC-6 CWE-22] path traversal: canonicalize source and assert it
    // stays under workspace; canonicalize target's parent (which must
    // already exist) and assert the same. We never canonicalize the
    // target itself before it exists.
    if let Some(ws_canon) = canonical_workspace {
        let from_canon = fs::canonicalize(from)
            .map_err(|e| anyhow::anyhow!("canonicalize {}: {e}", from.display()))?;
        if !from_canon.starts_with(ws_canon) {
            anyhow::bail!(
                "reconcile-ids: source {} escapes workspace [SEC-6 invariant violation]",
                from.display()
            );
        }
        let target_parent = to
            .parent()
            .ok_or_else(|| anyhow::anyhow!("rename target has no parent: {}", to.display()))?;
        let target_parent_canon = fs::canonicalize(target_parent).map_err(|e| {
            anyhow::anyhow!(
                "canonicalize target parent {}: {e}",
                target_parent.display()
            )
        })?;
        if !target_parent_canon.starts_with(ws_canon) {
            anyhow::bail!(
                "reconcile-ids: target parent {} escapes workspace [SEC-6]",
                target_parent.display()
            );
        }
    }

    if is_git_tracked(from) {
        let parent = from.parent().unwrap_or_else(|| Path::new("."));
        // [HIGH-1 fix] `["mv", "--"]` separator mirrors ci_assign_id.rs:606.
        // Prevents argument-injection if `from`/`to` ever start with a
        // dash; harmless on well-formed inputs.
        let status = Command::new("git")
            .args(["mv", "--"])
            .arg(from)
            .arg(to)
            .current_dir(parent)
            .status();
        if matches!(status, Ok(s) if s.success()) {
            return Ok(to.to_path_buf());
        }
        // fall through to fs::rename
    }
    fs::rename(from, to).map_err(|e| anyhow::anyhow!("fs::rename failed: {e}"))?;
    Ok(to.to_path_buf())
}

/// Insert `predicted_number` field at the canonical position. Body bytes
/// are preserved.
///
/// [HIGH-4 fix mirror of ci_assign_id.rs:854-867] Atomic publish: write
/// to `<path>.tmp` then `fs::rename` it into place. POSIX `rename(2)` is
/// atomic on a single filesystem — a crash mid-write therefore leaves
/// either the previous file intact or the new file fully written, never
/// a half-written truncation. Direct `fs::write(path, …)` truncates the
/// destination first, which means a crash mid-write would leave an
/// empty/partial file on disk.
///
/// [Round 2 Sec FINDING-5 fix] Defense-in-depth: this function now also
/// gets the SEC-6 hardening block (symlink-reject + workspace-boundary
/// canonicalize) that the rename path picked up in Round 1. Without it
/// a tampered artifact `path` could be a symlink (e.g. pointing at
/// `/etc/passwd`) and the predicted-number rewrite would clobber the
/// link target. Mirrors `ci_assign_id.rs:806-837` exactly.
///
/// [Round 3 Sec FINDING-4 fix] `canonical_workspace` is now a required
/// `&Path` (not `Option`). Previously [`apply_actions`] best-efforted
/// `fs::canonicalize` and passed `None` on failure, silently demoting
/// the SEC-6 boundary check to a no-op. The new contract is: callers
/// MUST supply an already-canonicalized workspace; if their canonicalize
/// step fails they should bail rather than enter `apply_actions`. The
/// symlink check (which is local to `path` and workspace-independent)
/// runs unconditionally either way.
///
/// [Round 3 Sec FINDING-12 fix] The atomic-publish dance now uses
/// [`tempfile::NamedTempFile::new_in(parent)`] so concurrent invocations
/// on the same artifact get distinct tmp paths instead of colliding on
/// the deterministic `<path>.md.tmp` sibling. The file is auto-removed
/// on any error path before the final `persist`.
fn write_predicted_number(
    path: &Path,
    fm: &Frontmatter,
    body: &str,
    n: u32,
    canonical_workspace: &Path,
) -> Result<()> {
    // [SEC-6 CWE-367] symlink check: refuse to follow symlinks. Use
    // `symlink_metadata` which never traverses, unlike `metadata()`.
    let lmeta = fs::symlink_metadata(path)
        .map_err(|e| anyhow::anyhow!("stat {} (symlink check): {e}", path.display()))?;
    if lmeta.file_type().is_symlink() {
        anyhow::bail!(
            "reconcile-ids: refusing to follow symlink artifact {} [SEC-6]",
            path.display()
        );
    }

    // [SEC-6 CWE-22] path traversal: canonicalize `path` and assert it
    // stays under the supplied canonical workspace. Defends against a
    // relative-`..` path or symlink-shaped tamper that escaped the
    // boundary checks earlier in the pipeline (defense-in-depth).
    let path_canon = fs::canonicalize(path)
        .map_err(|e| anyhow::anyhow!("canonicalize {}: {e}", path.display()))?;
    if !path_canon.starts_with(canonical_workspace) {
        anyhow::bail!(
            "reconcile-ids: path {} escapes workspace [SEC-6 invariant violation]",
            path.display()
        );
    }

    let mut new_fm = fm.clone();
    new_fm.insert(
        "predicted_number".to_string(),
        serde_yaml::Value::Number(serde_yaml::Number::from(n)),
    );
    let rendered = render_frontmatter(&new_fm, body)?;

    // [Round 3 Sec FINDING-12] Sibling tmp file — same parent ⇒ same
    // filesystem ⇒ atomic rename. `NamedTempFile::new_in(parent)` mints
    // a unique random suffix so two concurrent runs don't trample each
    // other's `<path>.md.tmp`. We then write the rendered bytes and
    // `persist` (rename) over the destination atomically.
    let parent = path.parent().ok_or_else(|| {
        anyhow::anyhow!(
            "reconcile-ids: artifact path has no parent dir: {}",
            path.display()
        )
    })?;
    let tmp = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("create tmp file in {}", parent.display()))?;
    fs::write(tmp.path(), rendered)
        .with_context(|| format!("write tmp {}", tmp.path().display()))?;
    tmp.persist(path).map_err(|e| {
        // `PersistError` carries the underlying io::Error; surface both
        // the source path (for debugging) and the rename target.
        anyhow::anyhow!(
            "atomic rename {} -> {} failed: {}",
            e.file.path().display(),
            path.display(),
            e.error
        )
    })?;
    Ok(())
}

// =====================================================================
// Report assembly
// =====================================================================

/// Build the action list. Order:
///   1. duplicate_assigned (per group)
///   2. filename_mismatch (per record)
///   3. missing_predicted (per record)
///   4. body_links_drift (per record)
///   5. cross_pr_deferred (one entry, when flag supplied)
fn build_actions(
    records: &[ArtifactRecord],
    cross_pr_requested: bool,
    workspace: &Path,
) -> Vec<ReconcileAction> {
    let mut actions = Vec::new();

    // 1. duplicate_assigned (flag only, never fix)
    for group in detect_duplicate_assigned(records) {
        let members: Vec<&ArtifactRecord> = group.iter().map(|i| &records[*i]).collect();
        let kind = members[0].kind.clone();
        let assigned = members[0].assigned.unwrap_or(0);
        let kind_upper = kind_uppercase_prefix(&kind);
        let display = format!("{kind_upper}-{assigned:03}");
        let paths: Vec<String> = members
            .iter()
            .map(|m| redact_path(workspace, &m.path))
            .collect();
        actions.push(ReconcileAction {
            category: Category::DuplicateAssigned,
            artifact_id: display.clone(),
            artifact_path: members[0].path.clone(),
            current_state: serde_json::json!({
                "kind": kind_key(&kind),
                "assigned_number": assigned,
                "members": paths,
            }),
            suggested_fix: serde_json::json!({
                "action": "manual_review_required",
                "note": "Auto-fix is disabled for duplicate_assigned — human must \
                         decide which artifact retains the number and which one is \
                         renumbered or deprecated.",
            }),
            applied: Some(false),
        });
    }

    // 2. filename_mismatch
    for r in records {
        if let Some((current, expected)) = detect_filename_mismatch(r) {
            actions.push(ReconcileAction {
                category: Category::FilenameMismatch,
                artifact_id: record_display_id(r),
                artifact_path: r.path.clone(),
                current_state: serde_json::json!({
                    "filename": current,
                    "assigned_number": r.assigned,
                    "slug": r.slug,
                }),
                suggested_fix: serde_json::json!({
                    "action": "rename",
                    "new_filename": expected,
                }),
                applied: None,
            });
        }
    }

    // 3. missing_predicted
    for r in records {
        if let Some(value) = detect_missing_predicted(r) {
            actions.push(ReconcileAction {
                category: Category::MissingPredicted,
                artifact_id: record_display_id(r),
                artifact_path: r.path.clone(),
                current_state: serde_json::json!({
                    "slug": r.slug,
                    "predicted_number": null,
                    "assigned_number": r.assigned,
                }),
                suggested_fix: serde_json::json!({
                    "action": "set_predicted_number",
                    "value": value,
                }),
                applied: None,
            });
        }
    }

    // 4. body_links_drift
    for r in records {
        if let Some(missing) = detect_body_links_drift(r) {
            actions.push(ReconcileAction {
                category: Category::BodyLinksDrift,
                artifact_id: record_display_id(r),
                artifact_path: r.path.clone(),
                current_state: serde_json::json!({
                    "body_refs_not_in_links": missing,
                }),
                suggested_fix: serde_json::json!({
                    "action": "report_only",
                    "note": "Use `forgeplan link <source> <target> --relation <r>` \
                             to update frontmatter links — direct edits violate \
                             red-line #11.",
                }),
                applied: Some(false),
            });
        }
    }

    // 5. cross_pr_deferred (forward-compat marker)
    if cross_pr_requested {
        actions.push(ReconcileAction {
            category: Category::CrossPrDeferred,
            artifact_id: "<workspace>".to_string(),
            artifact_path: workspace.to_path_buf(),
            current_state: serde_json::json!({
                "flag": "--report-cross-pr",
            }),
            suggested_fix: serde_json::json!({
                "action": "deferred",
                "note": "Cross-PR Refs: drift detection is deferred — see \
                         RFC-009 §Phase 2.4. Workspace-only categories are \
                         covered above.",
            }),
            applied: Some(true),
        });
    }

    actions
}

/// Apply auto-fixable actions (filename_mismatch + missing_predicted) in
/// place. Returns the same action list with `applied = Some(true|false)`
/// filled in for the in-scope categories.
///
/// Apply order: filename renames first (so subsequent reads use new
/// paths), then predicted-number writes. We always re-read the file
/// content immediately before mutation to defend against TOCTOU drift.
///
/// [HIGH-1 fix] `workspace` is canonicalized once at entry and passed
/// down into [`rename_with_git_fallback`] for SEC-6 boundary checks. We
/// canonicalize once because canonicalize is a syscall — repeating it
/// per-action would be wasteful and (worse) racy if the workspace dir
/// were swapped mid-loop.
///
/// [Round 3 Sec FINDING-4 fix] Previously the `fs::canonicalize` here
/// was best-effort: a failure (e.g. workspace mid-removal, EACCES,
/// dangling symlink) yielded `None` и downstream SEC-6 boundary checks
/// silently degraded to no-ops. Now we bail with an explicit error
/// instead of fail-open so callers get a loud failure mode whenever
/// the workspace can't be resolved. The symlink check inside
/// [`write_predicted_number`] still runs because it's local to `path`,
/// but we never enter that path until canonicalize succeeds.
fn apply_actions(actions: &mut [ReconcileAction], workspace: &Path) -> Result<()> {
    // [Round 3 Sec FINDING-4] Canonicalize workspace once. Bail if
    // canonicalize fails — writing under a workspace we cannot resolve
    // would silently bypass the SEC-6 boundary check inside
    // `write_predicted_number` and `rename_with_git_fallback`.
    let canonical_workspace = fs::canonicalize(workspace).with_context(|| {
        format!(
            "workspace canonicalize required for apply_actions [SEC-6]: {}",
            workspace.display()
        )
    })?;

    // Phase 1: renames. We update `artifact_path` in-place so any
    // subsequent operation on the same record (e.g. predicted-number
    // write that landed on the same file) sees the new path.
    let mut renamed: HashMap<PathBuf, PathBuf> = HashMap::new();
    for action in actions.iter_mut() {
        if action.category != Category::FilenameMismatch {
            continue;
        }
        let new_filename = match action
            .suggested_fix
            .get("new_filename")
            .and_then(|v| v.as_str())
        {
            Some(s) => s.to_string(),
            None => {
                action.applied = Some(false);
                continue;
            }
        };
        let from = action.artifact_path.clone();
        let parent = match from.parent() {
            Some(p) => p.to_path_buf(),
            None => {
                action.applied = Some(false);
                continue;
            }
        };
        let to = parent.join(&new_filename);
        match rename_with_git_fallback(&from, &to, Some(&canonical_workspace)) {
            Ok(new_path) => {
                renamed.insert(from, new_path.clone());
                action.artifact_path = new_path;
                action.applied = Some(true);
            }
            Err(_) => action.applied = Some(false),
        }
    }

    // Phase 2: predicted-number fills.
    for action in actions.iter_mut() {
        if action.category != Category::MissingPredicted {
            continue;
        }
        let value = match action.suggested_fix.get("value").and_then(|v| v.as_u64()) {
            Some(n) => match u32::try_from(n) {
                Ok(n) => n,
                Err(_) => {
                    action.applied = Some(false);
                    continue;
                }
            },
            None => {
                action.applied = Some(false);
                continue;
            }
        };
        // Resolve renamed paths.
        let path = renamed
            .get(&action.artifact_path)
            .cloned()
            .unwrap_or_else(|| action.artifact_path.clone());
        // Re-read the file (TOCTOU-safe: parses current frontmatter).
        let content = match fs::read_to_string(&path) {
            Ok(c) => c,
            Err(_) => {
                action.applied = Some(false);
                continue;
            }
        };
        let (fm, body) = match parse_frontmatter(&content) {
            Ok(v) => v,
            Err(_) => {
                action.applied = Some(false);
                continue;
            }
        };
        // Idempotency: someone else may have set it between scan and apply.
        if predicted_number_from_frontmatter(&fm).is_some() {
            action.applied = Some(true);
            action.artifact_path = path;
            continue;
        }
        match write_predicted_number(&path, &fm, &body, value, &canonical_workspace) {
            Ok(()) => {
                action.applied = Some(true);
                action.artifact_path = path;
            }
            Err(_) => action.applied = Some(false),
        }
    }
    Ok(())
}

// =====================================================================
// Render
// =====================================================================

pub fn render_json(report: &ReconcileReport) -> serde_json::Value {
    let timestamp = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let actions: Vec<serde_json::Value> = report
        .actions
        .iter()
        .map(|a| {
            serde_json::json!({
                "category": a.category.as_str(),
                "artifact_id": a.artifact_id,
                "artifact_path": redact_path(&report.workspace, &a.artifact_path),
                "current_state": a.current_state,
                "suggested_fix": a.suggested_fix,
                "applied": a.applied,
            })
        })
        .collect();
    let scan_errors: Vec<serde_json::Value> = report
        .scan_errors
        .iter()
        .map(|(p, reason)| {
            serde_json::json!({
                "path": redact_path(&report.workspace, p),
                "reason": reason,
            })
        })
        .collect();
    // [MED-2 fix mirror of redact_path posture] Don't leak the absolute
    // workspace path into JSON output — it surfaces CI runner layout
    // (`/home/runner/work/owner/repo/.forgeplan`) and is useless to
    // consumers, who only care that this is a Forgeplan workspace. Emit
    // the canonical relative `.forgeplan` shape instead. The scanned
    // paths inside `actions` and `scan_errors` are already redacted to
    // workspace-relative form by `redact_path`.
    serde_json::json!({
        "schema_version": 1,
        "timestamp": timestamp,
        "workspace": ".forgeplan",
        "check_only": report.check_only,
        "actions": actions,
        "scan_errors": scan_errors,
        "summary": {
            "total_actions": report.actions.len(),
            "unresolved": report.has_unresolved(),
        }
    })
}

pub fn render_human(report: &ReconcileReport) -> String {
    let mut out = String::new();
    out.push_str("Forgeplan reconcile-ids (PROB-060 / RFC-009 §Phase 2.4)\n");
    // [Round 3 Sec FINDING-5] Emit `Workspace: .forgeplan` for parity
    // with the JSON renderer (Round 2 MED-2). The internal absolute
    // path leaks CI runner layout (`/home/runner/work/owner/repo/...`)
    // and is never interesting to a human reader — they only need to
    // know they're in a Forgeplan workspace. The scan-error and action
    // paths inside the body are still redacted relative to workspace
    // by `redact_path`.
    out.push_str("Workspace: .forgeplan\n");
    out.push_str(&format!(
        "Mode: {}\n",
        if report.check_only {
            "check-only"
        } else {
            "apply"
        }
    ));
    out.push_str(&format!(
        "Per-kind counts: {} kinds, {} artifacts total\n",
        report.per_kind_count.len(),
        report.per_kind_count.values().sum::<usize>(),
    ));
    out.push('\n');

    if report.actions.is_empty() {
        out.push_str("No drift detected. Workspace is coherent.\n");
        if !report.scan_errors.is_empty() {
            out.push_str(&format!(
                "\nScan errors: {} (see --json for detail)\n",
                report.scan_errors.len()
            ));
        }
        return out;
    }

    out.push_str(&format!("Actions: {}\n", report.actions.len()));
    for a in &report.actions {
        let applied = match a.applied {
            Some(true) => "[applied]",
            Some(false) => "[not applied]",
            None => "[pending]",
        };
        out.push_str(&format!(
            "  {} {} {} {}\n",
            applied,
            a.category.as_str(),
            a.artifact_id,
            redact_path(&report.workspace, &a.artifact_path)
        ));
    }
    if !report.scan_errors.is_empty() {
        out.push_str(&format!("\nScan errors: {}\n", report.scan_errors.len()));
    }
    if report.has_unresolved() {
        out.push_str(
            "\nUnresolved drift remains. Manual review needed for \
             duplicate_assigned / body_links_drift; rerun without \
             --check-only to apply auto-fixable categories.\n",
        );
    }
    out
}

// =====================================================================
// Entry point
// =====================================================================

fn report_preflight_error(json: bool, code: &str, message: &str) -> Result<()> {
    if json {
        let legacy = serde_json::json!({"ok": false, "error": message});
        crate::json_envelope::emit_failure(
            &legacy,
            code,
            "identity reconciliation failed",
            &serde_json::Map::new(),
        )?;
    }
    if json
        && crate::json_envelope::selected_version() == Some(crate::json_envelope::JsonVersion::V2)
    {
        eprintln!("Error: identity reconciliation failed");
    } else {
        eprintln!("Error: {message}");
    }
    Ok(())
}

/// Public entry point. Returns process exit code (0 / 1 / 2 per module
/// docs). Caller in `main.rs` is responsible for `std::process::exit`.
pub fn run(args: ReconcileIdsArgs) -> Result<i32> {
    // The repair modes are exclusive. A plan, an apply and a recovery are
    // three different operations, and running two of them in one command
    // would hide which one actually did the work.
    let selected = [
        args.plan_out.is_some(),
        args.apply_plan.is_some(),
        args.recover.is_some(),
    ];
    if selected.iter().filter(|chosen| **chosen).count() > 1 {
        report_preflight_error(
            args.json,
            "invalid_reconcile_options",
            "--plan-out, --apply-plan and --recover are mutually exclusive",
        )?;
        return Ok(2);
    }
    if args.rollback && args.recover.is_none() {
        report_preflight_error(
            args.json,
            "invalid_reconcile_options",
            "--rollback needs --recover <transaction-id>",
        )?;
        return Ok(2);
    }
    if args.reconcile_index && (args.recover.is_none() || args.rollback) {
        report_preflight_error(
            args.json,
            "invalid_reconcile_options",
            "--reconcile-index needs --recover <transaction-id> and cannot be combined with --rollback",
        )?;
        return Ok(2);
    }
    if args.after_blocked.is_some()
        && args.apply_plan.is_none()
        && !(args.recover.is_some() && args.rollback)
    {
        report_preflight_error(
            args.json,
            "invalid_reconcile_options",
            "--after-blocked needs --apply-plan <file> or --recover <transaction-id> --rollback",
        )?;
        return Ok(2);
    }
    if args.publish_prepared && (args.recover.is_none() || args.reconcile_index) {
        report_preflight_error(
            args.json,
            "invalid_reconcile_options",
            "--publish-prepared needs --recover <transaction-id> and cannot be combined with --reconcile-index",
        )?;
        return Ok(2);
    }
    if args.plan_out.is_some() {
        return run_plan_out(&args);
    }
    if args.apply_plan.is_some() || args.recover.is_some() {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        return if args.apply_plan.is_some() {
            run_apply_plan(&args, deadline)
        } else {
            run_recover(&args, deadline)
        };
    }

    let forgeplan_dir = match resolve_forgeplan_dir(args.workspace.as_deref()) {
        Ok(p) => p,
        Err(e) => {
            report_preflight_error(args.json, "reconcile_workspace_failed", &format!("{e:#}"))?;
            return Ok(2);
        }
    };
    let _guard = if args.check_only {
        None
    } else {
        match forgeplan_core::workspace::lock::acquire_workspace_lock_blocking(&forgeplan_dir) {
            Ok(guard) => Some(guard),
            Err(error) => {
                report_preflight_error(args.json, "reconcile_lock_failed", &format!("{error:#}"))?;
                return Ok(2);
            }
        }
    };
    let (records, scan_errors) = match discover_artifacts(&forgeplan_dir) {
        Ok(v) => v,
        Err(e) => {
            report_preflight_error(args.json, "reconcile_discovery_failed", &format!("{e:#}"))?;
            return Ok(2);
        }
    };

    let mut per_kind_count: BTreeMap<String, usize> = BTreeMap::new();
    for r in &records {
        *per_kind_count.entry(kind_sort_key(&r.kind)).or_insert(0) += 1;
    }

    // Build actions. In apply mode, mark `applied = None` for
    // auto-fixable categories before mutation; non-fixable categories
    // stay `Some(false)`.
    let mut actions = build_actions(&records, args.report_cross_pr, &forgeplan_dir);

    // In check-only mode, leave applied as-is from build_actions:
    //   - filename_mismatch / missing_predicted → None (pending review)
    //   - duplicate_assigned / body_links_drift → Some(false) (never fixed)
    //   - cross_pr_deferred → Some(true) (no-op)
    //
    // [Round 3 Sec FINDING-4] apply_actions can fail loudly if the
    // workspace cannot be canonicalized (mid-removal, EACCES, dangling
    // symlink). Surface that as exit-code 2 (workspace error) instead
    // of swallowing it — the same exit class used for "no .forgeplan/"
    // and "scan failure".
    if !args.check_only
        && let Err(e) = apply_actions(&mut actions, &forgeplan_dir)
    {
        report_preflight_error(args.json, "reconcile_apply_failed", &format!("{e:#}"))?;
        return Ok(2);
    }

    let report = ReconcileReport {
        workspace: forgeplan_dir.clone(),
        check_only: args.check_only,
        actions,
        scan_errors,
        per_kind_count,
    };

    if args.json {
        let json = render_json(&report);
        crate::json_envelope::emit_result(&json)?;
    } else {
        println!("{}", render_human(&report));
    }

    let exit = if report.has_unresolved() { 1 } else { 0 };
    Ok(exit)
}

// =====================================================================
// The identity repair (SPEC-009)
// =====================================================================

/// Write the identity-repair plan of the workspace.
///
/// Planning is read-only: the census reads the workspace, the plan lands
/// in the requested file, and nothing else changes. A reference that no
/// review has attributed stays unresolved, and the command says so
/// instead of guessing.
fn run_plan_out(args: &ReconcileIdsArgs) -> Result<i32> {
    let plan_path = args
        .plan_out
        .as_deref()
        .expect("plan-out dispatch requires a plan path");
    let forgeplan_dir = match resolve_forgeplan_dir(args.workspace.as_deref()) {
        Ok(path) => path,
        Err(error) => {
            report_preflight_error(args.json, "reconcile_workspace_failed", &format!("{error}"))?;
            return Ok(2);
        }
    };
    let census = match census_workspace(&forgeplan_dir) {
        Ok(census) => census,
        Err(error) => {
            report_preflight_error(args.json, "reconcile_plan_failed", &format!("{error:#}"))?;
            return Ok(2);
        }
    };
    let decisions = match load_reviewed_decisions(&forgeplan_dir) {
        Ok(decisions) => decisions,
        Err(error) => {
            report_preflight_error(args.json, "reconcile_plan_failed", &format!("{error:#}"))?;
            return Ok(2);
        }
    };
    let plan = match build_repair_plan(&forgeplan_dir, &census, &decisions) {
        Ok(plan) => plan,
        Err(error) => {
            report_preflight_error(args.json, "reconcile_plan_failed", &format!("{error:#}"))?;
            return Ok(2);
        }
    };
    if let Err(error) = write_plan_json(&plan, plan_path) {
        if args.json
            && crate::json_envelope::selected_version()
                == Some(crate::json_envelope::JsonVersion::V2)
        {
            #[cfg(unix)]
            let message = "repair plan publication was not confirmed";
            #[cfg(not(unix))]
            let message = format!("{error:#}");
            #[cfg(not(unix))]
            let message = message.as_str();
            let publication_state = if cfg!(unix) { "unknown" } else { "not_started" };
            let legacy = serde_json::json!({"ok": false, "error": message});
            let serde_json::Value::Object(details) = serde_json::json!({
                "plan_path": plan_path.display().to_string(),
                "plan_digest": plan.digest,
                "publication_state": publication_state,
            }) else {
                unreachable!()
            };
            crate::json_envelope::emit_failure(
                &legacy,
                "reconcile_plan_failed",
                message,
                &details,
            )?;
            eprintln!("Error: {message}");
        } else {
            report_preflight_error(args.json, "reconcile_plan_failed", &format!("{error:#}"))?;
        }
        return Ok(2);
    }
    let unresolved: Vec<&PlannedReference> = plan
        .references
        .iter()
        .filter(|reference| !reference.is_resolved())
        .collect();
    if args.json {
        let mut groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for source in &plan.sources {
            groups
                .entry(source.old_key.clone())
                .or_default()
                .push(source.relative_path.clone());
        }
        let report = serde_json::json!({
            "schema_version": 1,
            "mode": "plan",
            "plan_path": plan_path.display().to_string(),
            "digest": plan.digest,
            "workspace": plan.workspace_path,
            "inventory_digest": plan.inventory_digest,
            "documents": census.documents.len(),
            "groups": groups,
            "sources": plan.sources.len(),
            "references": plan.references.len(),
            "unresolved": unresolved.len(),
            "sidecar_conflicts": plan.sidecar_conflicts,
            "unresolved_references": unresolved
                .iter()
                .map(|reference| serde_json::json!({
                    "source_path": reference.source_path,
                    "field": reference.field,
                    "occurrence": reference.occurrence,
                    "from": reference.from,
                    "candidates": reference.mapping.keys().collect::<Vec<_>>(),
                }))
                .collect::<Vec<_>>(),
        });
        crate::json_envelope::emit_result(&report)?;
    } else {
        println!("{}", render_plan_human(&plan, plan_path, unresolved.len()));
    }
    Ok(
        if unresolved.is_empty() && plan.sidecar_conflicts.is_empty() {
            0
        } else {
            1
        },
    )
}

enum ReconciliationOutcome {
    Constellation(RepairReconcileOutcome),
    Legacy,
}

/// This command is synchronous but the CLI already runs in a Tokio runtime.
/// A separate thread owns the runtime for the async owner-specific workflow.
fn reconcile_repair_index(
    workspace: &Path,
    transaction_id: &str,
    expected: JournalStatus,
    deadline: std::time::Instant,
) -> Result<(JournalStatus, ReconciliationOutcome)> {
    let workspace = fs::canonicalize(workspace)?;
    let thread_workspace = workspace.clone();
    let id = transaction_id.to_string();
    let thread_id = id.clone();
    let worker = std::thread::Builder::new()
        .name("identity-repair-index".to_string())
        .spawn(move || -> std::result::Result<ReconciliationOutcome, String> {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all().build().map_err(|error| error.to_string())?;
            runtime.block_on(async {
                let mut budget = forgeplan_core::constellation::capture::CaptureBudget::until(deadline);
                let root = forgeplan_core::constellation::source_root::OpenedSourceRoot::open_registered(
                    &thread_workspace, &mut budget,
                ).map_err(|error| format!("{error:#}"))?;
                let capability = forgeplan_core::constellation::facade::MaintainCapability::from_opened_root(
                    &thread_workspace, root,
                ).map_err(|error| format!("{error:#}"))?;
                if forgeplan_core::constellation::facade::repair_uses_managed_index(
                    &capability, &thread_id, deadline,
                ).await.map_err(|error| format!("{error:#}"))? {
                    let capture = forgeplan_core::constellation::capture::capture_canonical_census_at_with_budget(
                        &forgeplan_core::constellation::capture::CaptureRequest::new(&thread_workspace),
                        forgeplan_core::constellation::capture::CaptureLimits::default(),
                        &mut budget,
                        capability.opened_root().map_err(|error| format!("{error:#}"))?,
                    ).await.map_err(|error| format!("{error:#}"))?;
                    let configured = if capture.is_complete() {
                        capture.config_bytes()
                            .map(serde_yaml::from_slice::<forgeplan_core::config::types::Config>)
                            .transpose()
                            .map_err(|_| "captured repair configuration is invalid".to_string())?
                            .and_then(|config| config.embedding)
                            .is_some()
                    } else {
                        false
                    };
                    let authorization = if configured {
                        let home = forgeplan_core::constellation::runtime::semantic_user_home()
                            .map_err(|error| format!("{error:#}"))?;
                        Some(forgeplan_core::constellation::authority::load_grant(
                            &home.join(".forgeplan-semantic"), capability.clone(), &capture,
                            forgeplan_core::constellation::authority::Operation::CachedMaintenance,
                        ).map_err(|error| format!("{error:#}"))?)
                    } else {
                        None
                    };
                    forgeplan_core::constellation::facade::reconcile_identity_repair(
                        &capability, &thread_id, authorization.as_ref(), deadline,
                    ).await.map(ReconciliationOutcome::Constellation)
                        .map_err(|error| format!("{error:#}"))
                } else {
                    let home = forgeplan_core::constellation::runtime::semantic_user_home().ok();
                    let authorization = forgeplan_core::db::store::LanceStore::semantic_authority_for_legacy_repair(
                        &capability, &thread_id, home.as_deref(), deadline,
                    ).await.map_err(|error| format!("{error:#}"))?;
                    forgeplan_core::db::store::LanceStore::reconcile_legacy_repair(
                        &capability, &thread_id, authorization.as_ref(), deadline,
                    ).await.map(|()| ReconciliationOutcome::Legacy)
                        .map_err(|error| format!("{error:#}"))
                }
            })
        })?;
    let outcome = worker
        .join()
        .map_err(|_| anyhow::anyhow!("identity index reconciliation thread panicked"))?
        .map_err(|error| anyhow::anyhow!("identity index reconciliation failed: {error}"))?;
    let journal = inspect_repair_journal(&workspace, &id)?;
    if journal.status != expected {
        anyhow::bail!(
            "identity reconciliation returned an unexpected journal status: {:?}",
            journal.status
        );
    }
    if matches!(
        &outcome,
        ReconciliationOutcome::Constellation(RepairReconcileOutcome::RollbackDiagnostic { .. })
    ) && expected != JournalStatus::RolledBack
    {
        anyhow::bail!("a diagnostic rollback result cannot complete an apply");
    }
    Ok((journal.status, outcome))
}

fn reconciliation_fields(outcome: &ReconciliationOutcome) -> Result<serde_json::Value> {
    Ok(match outcome {
        ReconciliationOutcome::Legacy => serde_json::json!({
            "index_rebuilt": true, "index_state": "healthy", "ready": true,
        }),
        ReconciliationOutcome::Constellation(RepairReconcileOutcome::Healthy(proof)) => {
            serde_json::json!({
                "index_rebuilt": true, "index_state": "healthy", "ready": true, "proof": proof,
            })
        }
        ReconciliationOutcome::Constellation(RepairReconcileOutcome::RollbackDiagnostic {
            proof,
            conflicts,
            semantic,
        }) => serde_json::json!({
            "restored": true,
            "index_rebuilt": true,
            "index_state": "diagnostic_identity_conflicts",
            "ready": false,
            "semantic": semantic,
            "conflict_documents": conflicts,
            "proof": proof,
        }),
    })
}

fn extend_report(report: &mut serde_json::Value, outcome: &ReconciliationOutcome) -> Result<()> {
    let fields = reconciliation_fields(outcome)?;
    let object = report
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("recovery report is not an object"))?;
    let fields = fields
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("recovery fields are not an object"))?;
    object.extend(
        fields
            .iter()
            .map(|(key, value)| (key.clone(), value.clone())),
    );
    Ok(())
}

fn is_healthy(outcome: &ReconciliationOutcome) -> bool {
    matches!(
        outcome,
        ReconciliationOutcome::Legacy
            | ReconciliationOutcome::Constellation(RepairReconcileOutcome::Healthy(_))
    )
}

/// Apply an identity-repair plan.
fn run_apply_plan(args: &ReconcileIdsArgs, deadline: std::time::Instant) -> Result<i32> {
    let forgeplan_dir = match resolve_forgeplan_dir(args.workspace.as_deref()) {
        Ok(path) => path,
        Err(error) => {
            report_preflight_error(args.json, "reconcile_workspace_failed", &format!("{error}"))?;
            return Ok(2);
        }
    };
    let plan_path = args.apply_plan.as_ref().expect("apply_plan is set");
    let plan = match read_plan_json(plan_path) {
        Ok(plan) => plan,
        Err(error) => {
            report_preflight_error(args.json, "reconcile_plan_failed", &format!("{error:#}"))?;
            return Ok(2);
        }
    };
    if std::time::Instant::now() >= deadline {
        report_preflight_error(
            args.json,
            "reconcile_apply_failed",
            "repair deadline expired before mutation",
        )?;
        return Ok(2);
    }
    let apply_result = if let Some(old_id) = &args.after_blocked {
        let workspace = forgeplan_dir.clone();
        let old_id = old_id.clone();
        let worker = std::thread::Builder::new()
            .name("identity-repair-linked-apply".to_owned())
            .spawn(move || -> Result<_> {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?;
                runtime.block_on(
                    forgeplan_core::artifact::identity_repair::apply_repair_plan_after_blocked(
                        &workspace, &plan, &old_id,
                    ),
                )
            })?;
        worker
            .join()
            .map_err(|_| anyhow::anyhow!("linked identity repair thread panicked"))?
    } else {
        apply_repair_plan(&forgeplan_dir, &plan)
    };
    let outcome = match apply_result {
        Ok(outcome) => outcome,
        Err(error) => {
            report_preflight_error(args.json, "reconcile_apply_failed", &format!("{error:#}"))?;
            return Ok(2);
        }
    };
    // apply_repair_plan has released its workspace guard before the owner is acquired.
    let reconciliation = reconcile_repair_index(
        &forgeplan_dir,
        &outcome.transaction_id,
        JournalStatus::CanonicalCommitted,
        deadline,
    );
    let observed = match &reconciliation {
        Ok((status, _)) => Some(*status),
        Err(_) => match inspect_repair_journal(&forgeplan_dir, &outcome.transaction_id) {
            Ok(journal) => Some(journal.status),
            Err(error) => {
                if args.json
                    && crate::json_envelope::selected_version()
                        == Some(crate::json_envelope::JsonVersion::V2)
                {
                    eprintln!("Cannot inspect repair journal after reconciliation");
                } else {
                    eprintln!("Cannot inspect repair journal after reconciliation: {error:#}");
                }
                None
            }
        },
    };
    let error = reconciliation.as_ref().err().map(|error| {
        if crate::json_envelope::selected_version() == Some(crate::json_envelope::JsonVersion::V2) {
            "index reconciliation was not confirmed".to_string()
        } else {
            format!("{error:#}")
        }
    });
    if let Some(error) = &error {
        eprintln!("Index reconciliation was not confirmed: {error}");
    }
    if args.json {
        let mut report = serde_json::json!({
            "schema_version": 1,
            "mode": "apply",
            "transaction_id": outcome.transaction_id,
            "journal_dir": outcome.journal_dir.display().to_string(),
            "published": outcome.published.clone(),
            "observed_status": observed,
            "reconciliation_confirmed": reconciliation.is_ok(),
            "reconciliation_error": error,
        });
        if let Ok((_, result)) = &reconciliation {
            extend_report(&mut report, result)?;
        }
        crate::json_envelope::emit_result(&report)?;
    } else {
        println!(
            "Canonical repair committed: transaction {}\n  published: {} document(s)\n  journal: {}\n  index status: {:?}",
            outcome.transaction_id,
            outcome.published.len(),
            outcome.journal_dir.display(),
            observed
        );
    }
    Ok(if reconciliation.is_ok() { 0 } else { 1 })
}

fn inspect_linked_statuses(
    workspace: &Path,
    old_id: &str,
    new_id: &str,
) -> Result<(JournalStatus, JournalStatus)> {
    let workspace = workspace.to_path_buf();
    let old_id = old_id.to_owned();
    let new_id = new_id.to_owned();
    std::thread::Builder::new()
        .name("identity-repair-linked-inspect".to_owned())
        .spawn(move || -> Result<_> {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            let (old, new) = runtime.block_on(
                forgeplan_core::artifact::identity_repair::inspect_linked_repair_journals(
                    &workspace, &old_id, &new_id,
                ),
            )?;
            Ok((old.status, new.status))
        })?
        .join()
        .map_err(|_| anyhow::anyhow!("linked inspection thread panicked"))?
}

/// Report — or roll back — an identity-repair transaction.
fn run_recover(args: &ReconcileIdsArgs, deadline: std::time::Instant) -> Result<i32> {
    let forgeplan_dir = match resolve_forgeplan_dir(args.workspace.as_deref()) {
        Ok(path) => path,
        Err(error) => {
            report_preflight_error(args.json, "reconcile_workspace_failed", &format!("{error}"))?;
            return Ok(2);
        }
    };
    let transaction_id = args.recover.as_ref().expect("recover is set");
    if std::time::Instant::now() >= deadline {
        report_preflight_error(
            args.json,
            "reconcile_recovery_failed",
            "repair deadline expired before recovery",
        )?;
        return Ok(2);
    }
    if args.publish_prepared {
        if let Err(error) = forgeplan_core::artifact::identity_repair::recover_prepared_repair(
            &forgeplan_dir,
            transaction_id,
        ) {
            if args.json
                && crate::json_envelope::selected_version()
                    == Some(crate::json_envelope::JsonVersion::V2)
            {
                let message = "prepared journal publication was not confirmed";
                let legacy = serde_json::json!({"ok": false, "error": message});
                let serde_json::Value::Object(details) = serde_json::json!({
                    "requested_transaction_id": transaction_id,
                    "publication_state": "unknown",
                }) else {
                    unreachable!()
                };
                crate::json_envelope::emit_failure(
                    &legacy,
                    "journal_publication_failed",
                    message,
                    &details,
                )?;
                eprintln!("Error: {message}");
            } else {
                report_preflight_error(
                    args.json,
                    "journal_publication_failed",
                    &format!("Prepared journal publication was not confirmed: {error:#}"),
                )?;
            }
            return Ok(1);
        }
        if !args.rollback {
            if args.json {
                crate::json_envelope::emit_result(&serde_json::json!({
                    "schema_version": 1, "mode": "publish_prepared",
                    "transaction_id": transaction_id,
                    "journal_published": true, "ready": false,
                }))?;
            } else {
                eprintln!(
                    "Prepared journal {transaction_id} published; explicit rollback or recovery remains required."
                );
            }
            return Ok(1);
        }
    }
    if let Some(old_id) = &args.after_blocked {
        let (_, status) = inspect_linked_statuses(&forgeplan_dir, old_id, transaction_id)?;
        if matches!(
            status,
            JournalStatus::InProgress
                | JournalStatus::Conflict
                | JournalStatus::CanonicalCommittedIndexPending
        ) {
            let workspace = forgeplan_dir.clone();
            let old = old_id.clone();
            let new = transaction_id.clone();
            let worker = std::thread::Builder::new()
                .name("identity-repair-linked-rollback".to_owned())
                .spawn(move || -> Result<_> {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()?;
                    runtime.block_on(
                        forgeplan_core::artifact::identity_repair::rollback_linked_repair(
                            &workspace, &old, &new,
                        ),
                    )
                })?;
            let result = worker
                .join()
                .map_err(|_| anyhow::anyhow!("linked rollback thread panicked"))?;
            let observed = inspect_linked_statuses(&forgeplan_dir, old_id, transaction_id);
            if args.json {
                crate::json_envelope::emit_result(&serde_json::json!({
                    "schema_version": 1, "mode": "recover_linked_rollback",
                    "transaction_id": transaction_id, "predecessor_id": old_id,
                    "canonical_preimages_restored": result.is_ok(),
                    "observed_status": observed.as_ref().ok().map(|(_, status)| status),
                    "error": result.as_ref().err().map(|error| if crate::json_envelope::selected_version() == Some(crate::json_envelope::JsonVersion::V2) { "linked rollback was not confirmed".to_string() } else { format!("{error:#}") }),
                    "ready": false,
                }))?;
            } else {
                eprintln!(
                    "Linked rollback index reconciliation remains unconfirmed; observed status: {:?}",
                    observed.as_ref().ok().map(|(_, status)| status)
                );
                if let Err(error) = &result {
                    eprintln!("{error:#}");
                }
                if let Err(error) = &observed {
                    eprintln!("Cannot inspect successor journal: {error:#}");
                }
            }
            return Ok(1);
        }
        if status != JournalStatus::RolledBackIndexBlocked {
            report_preflight_error(
                args.json,
                "invalid_journal_status",
                "this successor status does not permit linked rollback recovery",
            )?;
            return Ok(2);
        }
        let workspace = forgeplan_dir.clone();
        let old = old_id.clone();
        let new = transaction_id.clone();
        let worker = std::thread::Builder::new()
            .name("identity-repair-linked-finish".to_owned())
            .spawn(move || -> Result<()> {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?;
                runtime.block_on(
                    forgeplan_core::artifact::identity_repair::finish_blocked_linked_repair(
                        &workspace, &old, &new,
                    ),
                )
            })?;
        let result = worker
            .join()
            .map_err(|_| anyhow::anyhow!("linked recovery thread panicked"))?;
        let observed = inspect_linked_statuses(&forgeplan_dir, old_id, transaction_id);
        let confirmed = result.is_ok()
            && observed.as_ref().is_ok_and(|(old, new)| {
                *old == JournalStatus::RolledBack && *new == JournalStatus::RolledBackIndexBlocked
            });
        if args.json {
            crate::json_envelope::emit_result(&serde_json::json!({
                "schema_version": 1, "mode": "recover_linked_rollback",
                "transaction_id": transaction_id, "predecessor_id": old_id,
                "predecessor_observed_status": observed.as_ref().ok().map(|(old, _)| old),
                "observed_status": observed.as_ref().ok().map(|(_, new)| new),
                "link_finish_confirmed": confirmed,
                "error": result.err().map(|error| if crate::json_envelope::selected_version() == Some(crate::json_envelope::JsonVersion::V2) { "linked recovery was not confirmed".to_string() } else { format!("{error:#}") }),
                "ready": false,
            }))?;
        } else if confirmed {
            eprintln!(
                "Linked rollback resolved predecessor {old_id}; successor {transaction_id} remains blocked and requires a new repair."
            );
        } else {
            eprintln!(
                "Linked rollback completion is unconfirmed; inspect both journals before retrying."
            );
            if let Err(error) = result {
                eprintln!("{error:#}");
            }
            if let Err(error) = observed {
                eprintln!("Cannot inspect linked journals: {error:#}");
            }
        }
        return Ok(1);
    }
    if args.rollback {
        let outcome = match rollback_repair(&forgeplan_dir, transaction_id) {
            Ok(outcome) => outcome,
            Err(error) => {
                report_preflight_error(
                    args.json,
                    "reconcile_rollback_failed",
                    &format!("{error:#}"),
                )?;
                return Ok(2);
            }
        };
        // rollback_repair has released its workspace guard before owner acquisition.
        let reconciliation = reconcile_repair_index(
            &forgeplan_dir,
            transaction_id,
            JournalStatus::RolledBack,
            deadline,
        );
        let observed = match &reconciliation {
            Ok((status, _)) => Some(*status),
            Err(_) => match inspect_repair_journal(&forgeplan_dir, transaction_id) {
                Ok(journal) => Some(journal.status),
                Err(error) => {
                    if args.json
                        && crate::json_envelope::selected_version()
                            == Some(crate::json_envelope::JsonVersion::V2)
                    {
                        eprintln!("Cannot inspect repair journal after reconciliation");
                    } else {
                        eprintln!("Cannot inspect repair journal after reconciliation: {error:#}");
                    }
                    None
                }
            },
        };
        let error = reconciliation.as_ref().err().map(|error| {
            if crate::json_envelope::selected_version()
                == Some(crate::json_envelope::JsonVersion::V2)
            {
                "index reconciliation was not confirmed".to_string()
            } else {
                format!("{error:#}")
            }
        });
        if let Some(error) = &error {
            eprintln!("Index reconciliation was not confirmed: {error}");
        }
        if args.json {
            let mut report = serde_json::json!({
                "schema_version": 1,
                "mode": "recover",
                "canonical_preimages_restored": true,
                "reconciliation_confirmed": reconciliation.is_ok(),
                "reconciliation_error": error,
                "transaction_id": outcome.transaction_id,
                "journal_dir": outcome.journal_dir.display().to_string(),
                "restored_paths": outcome.restored.clone(),
                "conflicts": outcome.conflicts.clone(),
                "observed_status": observed,
            });
            if let Ok((_, result)) = &reconciliation {
                extend_report(&mut report, result)?;
            }
            crate::json_envelope::emit_result(&report)?;
        } else {
            println!(
                "Canonical preimages restored for {}: {} document(s); index status: {:?}",
                outcome.transaction_id,
                outcome.restored.len(),
                observed
            );
            if let Ok((
                _,
                ReconciliationOutcome::Constellation(RepairReconcileOutcome::RollbackDiagnostic {
                    conflicts,
                    ..
                }),
            )) = &reconciliation
            {
                eprintln!(
                    "Rollback completed with {} conflicting documents; semantic indexing is blocked. Create a new identity repair plan.",
                    conflicts.len()
                );
                for candidate in conflicts {
                    eprintln!(
                        "  {}: {} ({})",
                        candidate.canonical_key, candidate.relative_path, candidate.display_id
                    );
                }
            }
        }
        return Ok(
            if reconciliation
                .as_ref()
                .is_ok_and(|(_, result)| is_healthy(result))
            {
                0
            } else {
                1
            },
        );
    }

    let journal = match inspect_repair_journal(&forgeplan_dir, transaction_id) {
        Ok(journal) => journal,
        Err(error) => {
            report_preflight_error(args.json, "reconcile_inspect_failed", &format!("{error:#}"))?;
            return Ok(2);
        }
    };
    if args.reconcile_index {
        let expected = match journal.status {
            JournalStatus::CanonicalCommittedIndexPending => JournalStatus::CanonicalCommitted,
            JournalStatus::RolledBackIndexPending => JournalStatus::RolledBack,
            JournalStatus::RolledBackIndexBlocked => {
                if args.json {
                    crate::json_envelope::emit_result(&serde_json::json!({
                        "schema_version": 1, "mode": "reconcile_index",
                        "transaction_id": transaction_id,
                        "observed_status": journal.status,
                        "index_state": "diagnostic_identity_conflicts",
                        "ready": false, "semantic": "blocked_by_identity_conflicts",
                    }))?;
                } else {
                    eprintln!(
                        "Error: transaction {transaction_id} has a blocked legacy diagnostic index; ordinary reads and writes remain blocked. A linked identity repair is required."
                    );
                }
                return Ok(1);
            }
            _ => {
                report_preflight_error(
                    args.json,
                    "invalid_journal_status",
                    &format!(
                        "transaction {transaction_id} is not awaiting index reconciliation ({:?})",
                        journal.status
                    ),
                )?;
                return Ok(2);
            }
        };
        return match reconcile_repair_index(&forgeplan_dir, transaction_id, expected, deadline) {
            Ok((status, result)) => {
                let ready = is_healthy(&result);
                if args.json {
                    let mut report = serde_json::json!({
                        "schema_version": 1, "mode": "reconcile_index",
                        "transaction_id": transaction_id, "observed_status": status,
                        "reconciliation_confirmed": true,
                    });
                    extend_report(&mut report, &result)?;
                    crate::json_envelope::emit_result(&report)?;
                } else if let ReconciliationOutcome::Constellation(
                    RepairReconcileOutcome::RollbackDiagnostic { conflicts, .. },
                ) = &result
                {
                    eprintln!(
                        "Rollback completed with {} conflicting documents; semantic indexing is blocked. Create a new identity repair plan.",
                        conflicts.len()
                    );
                    for candidate in conflicts {
                        eprintln!(
                            "  {}: {} ({})",
                            candidate.canonical_key, candidate.relative_path, candidate.display_id
                        );
                    }
                } else {
                    println!(
                        "Transaction {transaction_id}: index reconciliation completed ({status:?})"
                    );
                }
                Ok(if ready { 0 } else { 1 })
            }
            Err(error) => {
                if args.json
                    && crate::json_envelope::selected_version()
                        == Some(crate::json_envelope::JsonVersion::V2)
                {
                    eprintln!("Index reconciliation was not confirmed");
                } else {
                    eprintln!("Index reconciliation was not confirmed: {error:#}");
                }
                let observed = match inspect_repair_journal(&forgeplan_dir, transaction_id) {
                    Ok(journal) => Some(journal.status),
                    Err(inspect_error) => {
                        if args.json
                            && crate::json_envelope::selected_version()
                                == Some(crate::json_envelope::JsonVersion::V2)
                        {
                            eprintln!("Cannot inspect repair journal after reconciliation");
                        } else {
                            eprintln!(
                                "Cannot inspect repair journal after reconciliation: {inspect_error:#}"
                            );
                        }
                        None
                    }
                };
                if args.json {
                    crate::json_envelope::emit_result(&serde_json::json!({
                        "schema_version": 1, "mode": "reconcile_index",
                        "transaction_id": transaction_id, "observed_status": observed,
                        "reconciliation_confirmed": false,
                        "error": if crate::json_envelope::selected_version() == Some(crate::json_envelope::JsonVersion::V2) { "index reconciliation was not confirmed".to_string() } else { format!("{error:#}") },
                    }))?;
                } else {
                    eprintln!("Observed journal status: {observed:?}; durability is not confirmed");
                }
                Ok(1)
            }
        };
    }
    if args.json {
        let report = serde_json::json!({
            "schema_version": 1,
            "mode": "recover",
            "rolled_back": false,
            "transaction_id": journal.transaction_id,
            "journal_dir": repair_journal_dir(&forgeplan_dir, transaction_id)
                .display()
                .to_string(),
            "status": journal.status,
            "operations": journal.operations.len(),
            "pending": journal
                .operations
                .iter()
                .filter(|operation| operation.state == OperationState::Pending)
                .count(),
            "published": journal
                .operations
                .iter()
                .filter(|operation| operation.state == OperationState::Published)
                .count(),
        });
        crate::json_envelope::emit_result(&report)?;
    } else {
        println!(
            "Transaction {} ({:?}): {} operation(s), {} published, {} pending\n  journal: {}",
            journal.transaction_id,
            journal.status,
            journal.operations.len(),
            journal
                .operations
                .iter()
                .filter(|operation| operation.state == OperationState::Published)
                .count(),
            journal
                .operations
                .iter()
                .filter(|operation| operation.state == OperationState::Pending)
                .count(),
            repair_journal_dir(&forgeplan_dir, transaction_id).display()
        );
    }
    Ok(0)
}

/// Load explicit reviewed decisions. Historical built-ins lack occurrence
/// and source hashes and therefore cannot resolve references on their own.
fn load_reviewed_decisions(forgeplan_dir: &Path) -> Result<Vec<ReferenceDecision>> {
    let path = repair_journal_root(forgeplan_dir).join("decisions.json");
    let extra = match fs::symlink_metadata(&path) {
        Ok(_) => read_decision_file(&path)?.decisions,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error.into()),
    };
    Ok(merge_decisions(&PILOT_REFERENCE_DECISIONS, &extra))
}

/// The human-readable summary of a repair plan.
fn render_plan_human(plan: &RepairPlan, plan_path: &Path, unresolved: usize) -> String {
    let mut out = String::new();
    out.push_str("Forgeplan reconcile-ids — identity repair plan\n");
    out.push_str(&format!("Plan: {}\n", plan_path.display()));
    out.push_str(&format!("Digest: {}\n", plan.digest));
    out.push_str(&format!("Documents to re-key: {}\n", plan.sources.len()));
    out.push_str(&format!(
        "References to rewrite: {}\n",
        plan.references.len()
    ));
    out.push_str(&format!("Unresolved references: {unresolved}\n"));
    out.push_str(&format!(
        "Sidecar conflicts: {}\n",
        plan.sidecar_conflicts.len()
    ));
    for conflict in &plan.sidecar_conflicts {
        out.push_str(&format!("  {conflict}\n"));
    }
    if unresolved > 0 || !plan.sidecar_conflicts.is_empty() {
        out.push_str(
            "The plan cannot be applied until all references and sidecar conflicts are reviewed.\n",
        );
    }
    out.push_str("Nothing in the workspace was changed.\n");
    out
}

// =====================================================================
// Tests
// =====================================================================

#[cfg(test)]
mod repair_tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn diagnostic_rollback_reports_every_candidate_and_is_not_ready() {
        use forgeplan_core::constellation::facade::{RepairIndexProof, SemanticRecoveryState};
        use forgeplan_core::constellation::manifest::{ConflictSource, TableVersions};
        let proof = RepairIndexProof {
            generation_id: "gen-1".into(),
            source_set_digest: "source-digest".into(),
            config_digest: "config-digest".into(),
            table_versions: TableVersions::new(1, 2, 3),
            transaction_id: "repair-1".into(),
            journal_digest: "journal-digest".into(),
        };
        let candidate = |path: &str, title: &str| ConflictSource {
            relative_path: path.into(),
            canonical_key: "prd:shared".into(),
            display_id: "PRD-001".into(),
            title: title.into(),
            source_digest: format!("digest-{title}"),
            declared_outgoing: vec![],
        };
        let outcome =
            ReconciliationOutcome::Constellation(RepairReconcileOutcome::RollbackDiagnostic {
                proof,
                conflicts: vec![candidate("prds/a.md", "A"), candidate("prds/b.md", "B")],
                semantic: SemanticRecoveryState::BlockedByIdentityConflicts,
            });
        let mut report = serde_json::json!({"observed_status": JournalStatus::RolledBack});
        extend_report(&mut report, &outcome).unwrap();
        assert!(!is_healthy(&outcome));
        assert_eq!(report["observed_status"], "rolled_back");
        assert_eq!(report["restored"], true);
        assert_eq!(report["index_rebuilt"], true);
        assert_eq!(report["ready"], false);
        assert_eq!(report["index_state"], "diagnostic_identity_conflicts");
        assert_eq!(report["semantic"], "blocked_by_identity_conflicts");
        assert_eq!(report["conflict_documents"].as_array().unwrap().len(), 2);
        assert_eq!(
            report["conflict_documents"][0]["relative_path"],
            "prds/a.md"
        );
        assert_eq!(
            report["conflict_documents"][1]["relative_path"],
            "prds/b.md"
        );
        assert_eq!(report["proof"]["transaction_id"], "repair-1");
    }

    /// A document with a display id and a title, and no slug.
    fn document(id: &str, kind: &str, title: &str) -> String {
        format!("---\nid: {id}\nkind: {kind}\ntitle: {title}\n---\n\n# {id}\n\nBody of {id}.\n")
    }

    /// A document that links to one target.
    fn linking_document(id: &str, kind: &str, target: &str) -> String {
        format!(
            "---\nid: {id}\nkind: {kind}\ntitle: {id}\nlinks:\n- target: {target}\n  relation: informs\n---\n\n# {id}\n\nBody of {id}.\n"
        )
    }

    /// A workspace with two PRDs that share a display id and one evidence
    /// document that links to it.
    fn colliding_workspace() -> TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        let forgeplan = dir.path().join(".forgeplan");
        for kind in SCAN_KINDS {
            fs::create_dir_all(forgeplan.join(kind.dir_name())).expect("kind dir");
        }
        fs::write(
            forgeplan.join("prds/PRD-001-a.md"),
            document("PRD-001", "prd", "First"),
        )
        .expect("write");
        fs::write(
            forgeplan.join("prds/PRD-001-b.md"),
            document("PRD-001", "prd", "Second"),
        )
        .expect("write");
        fs::write(
            forgeplan.join("evidence/EVID-001.md"),
            linking_document("EVID-001", "evidence", "PRD-001"),
        )
        .expect("write");
        dir
    }

    #[test]
    fn expired_repair_deadline_does_not_open_or_create_an_index() {
        let workspace = colliding_workspace();
        let root = workspace.path().join(".forgeplan");
        let before = fs::read(root.join("prds/PRD-001-a.md")).unwrap();
        let deadline = std::time::Instant::now() - std::time::Duration::from_secs(1);
        assert!(
            reconcile_repair_index(
                &root,
                "expired-transaction",
                JournalStatus::CanonicalCommitted,
                deadline,
            )
            .is_err()
        );
        assert!(!root.join("lance").exists());
        assert_eq!(fs::read(root.join("prds/PRD-001-a.md")).unwrap(), before);
    }

    #[test]
    fn sidecar_only_conflict_blocks_both_plan_modes() {
        let workspace = colliding_workspace();
        let forgeplan = workspace.path().join(".forgeplan");
        fs::remove_file(forgeplan.join("evidence/EVID-001.md")).unwrap();
        fs::create_dir_all(forgeplan.join("claims")).unwrap();
        fs::write(
            forgeplan.join("claims/PRD-001.yaml"),
            "id: PRD-001\nagent_id: test\n",
        )
        .unwrap();
        let census = census_workspace(&forgeplan).unwrap();
        let plan = build_repair_plan(&forgeplan, &census, &[]).unwrap();
        assert!(plan.references.is_empty());
        assert!(!plan.sidecar_conflicts.is_empty());
        assert!(
            render_plan_human(&plan, Path::new("plan.json"), 0)
                .contains(&plan.sidecar_conflicts[0])
        );
        for json in [false, true] {
            let args = ReconcileIdsArgs {
                workspace: Some(workspace.path().to_path_buf()),
                plan_out: Some(workspace.path().join("plan.json")),
                json,
                ..Default::default()
            };
            assert_eq!(run(args).unwrap(), 1);
            let written = read_plan_json(&workspace.path().join("plan.json")).unwrap();
            assert!(!written.sidecar_conflicts.is_empty());
        }
    }

    #[test]
    fn plan_out_writes_the_plan_and_changes_nothing_in_the_workspace() {
        let workspace = colliding_workspace();
        let forgeplan = workspace.path().join(".forgeplan");
        let before = fs::read_to_string(forgeplan.join("prds/PRD-001-a.md")).expect("read");
        let plan_path = workspace.path().join("plan.json");

        let args = ReconcileIdsArgs {
            workspace: Some(workspace.path().to_path_buf()),
            plan_out: Some(plan_path.clone()),
            json: true,
            ..Default::default()
        };
        // The link points at a colliding key and no review has attributed
        // it, so the plan is written but the command reports the
        // unresolved reference.
        let code = run(args).expect("run");
        assert_eq!(code, 1);
        assert!(plan_path.exists(), "the plan file must be written");

        // The workspace is untouched.
        assert_eq!(
            fs::read_to_string(forgeplan.join("prds/PRD-001-a.md")).expect("read"),
            before
        );
        assert!(!forgeplan.join("identity-repair").exists());

        // The plan carries the fields the apply needs.
        let plan: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&plan_path).expect("read")).expect("parse");
        assert_eq!(plan["version"], 1);
        assert_eq!(plan["sources"].as_array().expect("sources").len(), 2);
        assert_eq!(plan["references"].as_array().expect("references").len(), 1);
        assert_eq!(
            plan["references"][0]["to"].as_str().expect("to"),
            "",
            "an unattributed reference stays unresolved"
        );
        assert_eq!(
            plan["references"][0]["mapping"]
                .as_object()
                .expect("mapping")
                .len(),
            2
        );
        assert_eq!(plan["digest"].as_str().expect("digest").len(), 64);
        assert!(
            plan["workspace_path"]
                .as_str()
                .expect("workspace_path")
                .ends_with(".forgeplan")
        );
    }

    #[test]
    fn apply_plan_rewrites_the_documents_and_a_rollback_restores_them() {
        let workspace = colliding_workspace();
        let forgeplan = workspace.path().join(".forgeplan");
        let plan_path = workspace.path().join("plan.json");

        let census = forgeplan_core::artifact::identity_repair::census_workspace(&forgeplan)
            .expect("census reviewed source");
        let source = census
            .documents
            .iter()
            .find(|document| document.relative_path == "evidence/EVID-001.md")
            .expect("reviewed evidence");
        // A review decides which of the two documents the link denotes.
        let decisions = forgeplan.join("identity-repair");
        fs::create_dir_all(&decisions).expect("journal root");
        fs::write(
            decisions.join("decisions.json"),
            serde_json::json!({
                "version": 1,
                "decisions": [{
                    "source_path": "evidence/EVID-001.md",
                    "field": "links",
                    "occurrence": 0,
                    "source_sha256": source.hashes.file_sha256,
                    "from": "PRD-001",
                    "target_path": "prds/PRD-001-b.md",
                }],
            })
            .to_string(),
        )
        .expect("write decisions");

        let args = ReconcileIdsArgs {
            workspace: Some(workspace.path().to_path_buf()),
            plan_out: Some(plan_path.clone()),
            json: false,
            ..Default::default()
        };
        // The review resolved the reference, so the plan is complete.
        assert_eq!(run(args).expect("run"), 0);

        let args = ReconcileIdsArgs {
            workspace: Some(workspace.path().to_path_buf()),
            apply_plan: Some(plan_path.clone()),
            json: false,
            ..Default::default()
        };
        assert_eq!(run(args).expect("run"), 1);

        // The documents carry their new keys, and their display numbers
        // and bodies are untouched.
        let rewritten = fs::read_to_string(forgeplan.join("prds/PRD-001-b.md")).expect("read");
        assert!(rewritten.contains("slug:"), "the key must be rewritten");
        assert!(
            rewritten.contains("id: PRD-001"),
            "the display number stays"
        );
        assert!(rewritten.contains("Body of PRD-001."), "the body stays");
        let evidence = fs::read_to_string(forgeplan.join("evidence/EVID-001.md")).expect("read");
        // The reference now names the **canonical key** of the document the
        // review attributed it to — the key the re-keyed document carries in
        // its `slug:` field.
        let key = rewritten
            .lines()
            .find_map(|line| line.strip_prefix("slug: "))
            .expect("the re-keyed document carries its key")
            .trim();
        assert!(
            evidence.contains(&format!("target: {key}")),
            "the reference must name the new key: {evidence}"
        );
        assert!(
            !evidence.contains("target: PRD-001"),
            "the old target is gone"
        );

        // A second apply refuses: the workspace has moved on.
        let args = ReconcileIdsArgs {
            workspace: Some(workspace.path().to_path_buf()),
            apply_plan: Some(plan_path.clone()),
            json: false,
            ..Default::default()
        };
        assert_eq!(run(args).expect("run"), 2);

        // The journal holds the transaction; rolling it back restores the
        // bytes.
        let journal_root = forgeplan.join("identity-repair");
        let transaction = fs::read_dir(&journal_root)
            .expect("journal root")
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .find(|name| name.starts_with("repair-"))
            .expect("a transaction directory");
        let args = ReconcileIdsArgs {
            workspace: Some(workspace.path().to_path_buf()),
            recover: Some(transaction.clone()),
            rollback: true,
            json: false,
            ..Default::default()
        };
        assert_eq!(run(args).expect("run"), 1);
        let restored = fs::read_to_string(forgeplan.join("prds/PRD-001-b.md")).expect("read");
        assert!(!restored.contains("slug:"), "the rollback must restore");
        assert!(restored.contains("id: PRD-001"));
    }

    #[test]
    fn apply_plan_refuses_an_unresolved_reference() {
        let workspace = colliding_workspace();
        let forgeplan = workspace.path().join(".forgeplan");
        let plan_path = workspace.path().join("plan.json");

        // A plan without the review decision: the apply refuses it.
        let args = ReconcileIdsArgs {
            workspace: Some(workspace.path().to_path_buf()),
            plan_out: Some(plan_path.clone()),
            json: false,
            ..Default::default()
        };
        assert_eq!(run(args).expect("run"), 1);

        let args = ReconcileIdsArgs {
            workspace: Some(workspace.path().to_path_buf()),
            apply_plan: Some(plan_path.clone()),
            json: false,
            ..Default::default()
        };
        // The unresolved reference blocks the apply.
        assert_eq!(run(args).expect("run"), 2);

        // Nothing was published.
        let content = fs::read_to_string(forgeplan.join("prds/PRD-001-a.md")).expect("read");
        assert!(!content.contains("slug:"), "no document may be re-keyed");
    }

    #[test]
    fn the_repair_modes_are_mutually_exclusive() {
        let workspace = colliding_workspace();
        let args = ReconcileIdsArgs {
            workspace: Some(workspace.path().to_path_buf()),
            plan_out: Some(workspace.path().join("plan.json")),
            apply_plan: Some(workspace.path().join("plan.json")),
            json: false,
            ..Default::default()
        };
        assert_eq!(run(args).expect("run"), 2);

        // --rollback without --recover is refused too.
        let args = ReconcileIdsArgs {
            workspace: Some(workspace.path().to_path_buf()),
            rollback: true,
            json: false,
            ..Default::default()
        };
        assert_eq!(run(args).expect("run"), 2);
        let args = ReconcileIdsArgs {
            workspace: Some(workspace.path().to_path_buf()),
            reconcile_index: true,
            ..Default::default()
        };
        assert_eq!(run(args).expect("run"), 2);
        let args = ReconcileIdsArgs {
            workspace: Some(workspace.path().to_path_buf()),
            recover: Some("repair-1".to_string()),
            rollback: true,
            reconcile_index: true,
            ..Default::default()
        };
        assert_eq!(run(args).expect("run"), 2);
        let args = ReconcileIdsArgs {
            workspace: Some(workspace.path().to_path_buf()),
            after_blocked: Some("repair-old".to_string()),
            ..Default::default()
        };
        assert_eq!(run(args).expect("run"), 2);
        let args = ReconcileIdsArgs {
            workspace: Some(workspace.path().to_path_buf()),
            publish_prepared: true,
            ..Default::default()
        };
        assert_eq!(run(args).expect("run"), 2);
    }

    #[test]
    fn recovering_an_unknown_transaction_fails() {
        let workspace = colliding_workspace();
        let args = ReconcileIdsArgs {
            workspace: Some(workspace.path().to_path_buf()),
            recover: Some("repair-does-not-exist".to_string()),
            rollback: true,
            json: false,
            ..Default::default()
        };
        assert_eq!(run(args).expect("run"), 2);
    }

    #[test]
    fn recovery_report_rejects_traversal_and_corrupt_manifests() {
        let workspace = colliding_workspace();
        let forgeplan = workspace.path().join(".forgeplan");
        let transaction = forgeplan.join("identity-repair/repair-damaged");
        fs::create_dir_all(&transaction).unwrap();
        fs::write(transaction.join("manifest.json"), b"{damaged").unwrap();
        for id in ["../escape", "repair-damaged"] {
            let args = ReconcileIdsArgs {
                workspace: Some(workspace.path().to_path_buf()),
                recover: Some(id.to_string()),
                ..Default::default()
            };
            assert_eq!(run(args).unwrap(), 2);
        }
    }

    #[test]
    fn the_existing_modes_keep_working() {
        let workspace = colliding_workspace();
        let args = ReconcileIdsArgs {
            workspace: Some(workspace.path().to_path_buf()),
            check_only: true,
            json: true,
            ..Default::default()
        };
        // The legacy scan still runs: the workspace has duplicate display
        // numbers, which it reports as drift.
        let code = run(args).expect("run");
        assert!(code == 0 || code == 1, "unexpected exit code: {code}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    /// Build a minimal workspace skeleton. Returns the project root (the
    /// caller passes either this or `<root>/.forgeplan` to `--workspace`).
    fn temp_workspace(files: &[(&str, &str, &str)]) -> TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        let fp = dir.path().join(".forgeplan");
        for k in SCAN_KINDS {
            fs::create_dir_all(fp.join(k.dir_name())).unwrap();
        }
        for (subdir, fname, content) in files {
            let p = fp.join(subdir).join(fname);
            fs::write(p, content).unwrap();
        }
        dir
    }

    fn fm_full(id: &str, title: &str, slug: &str, predicted: u32, assigned: Option<u32>) -> String {
        match assigned {
            Some(n) => format!(
                "---\nid: {id}\nkind: prd\nstatus: draft\ntitle: {title}\nslug: {slug}\npredicted_number: {predicted}\nassigned_number: {n}\n---\n\nBody.\n"
            ),
            None => format!(
                "---\nid: {id}\nkind: prd\nstatus: draft\ntitle: {title}\nslug: {slug}\npredicted_number: {predicted}\nassigned_number: null\n---\n\nBody.\n"
            ),
        }
    }

    #[test]
    fn reconcile_ids_happy_path_clean_workspace() {
        // A workspace with two coherent PRDs (assigned, slug, predicted,
        // canonical filename) and one RFC. Expect 0 actions in either
        // mode and exit code 0.
        let ws = temp_workspace(&[
            (
                "prds",
                "PRD-001-auth-system.md",
                &fm_full("PRD-001", "Auth system", "prd-auth-system", 1, Some(1)),
            ),
            (
                "prds",
                "PRD-002-billing-service.md",
                &fm_full(
                    "PRD-002",
                    "Billing service",
                    "prd-billing-service",
                    2,
                    Some(2),
                ),
            ),
        ]);
        let args = ReconcileIdsArgs {
            workspace: Some(ws.path().to_path_buf()),
            check_only: true,
            report_cross_pr: false,
            json: true,
            ..Default::default()
        };
        let code = run(args).unwrap();
        // 0 actions ⇒ no unresolved ⇒ exit 0
        assert_eq!(code, 0);
    }

    #[test]
    fn reconcile_ids_filename_mismatch_detected() {
        // PRD with `assigned_number: 7` and slug `prd-auth-system` lives in
        // a wrong-shaped filename. Detection must flag, suggested fix must
        // be the canonical pattern.
        let ws = temp_workspace(&[(
            "prds",
            "PRD-007-stale-name.md", // wrong: slug suffix doesn't match
            &fm_full("PRD-007", "Auth system", "prd-auth-system", 7, Some(7)),
        )]);
        let fp = ws.path().join(".forgeplan");
        let (records, _) = discover_artifacts(&fp).unwrap();
        let actions = build_actions(&records, false, &fp);
        let mismatch: Vec<&ReconcileAction> = actions
            .iter()
            .filter(|a| a.category == Category::FilenameMismatch)
            .collect();
        assert_eq!(mismatch.len(), 1);
        assert_eq!(
            mismatch[0]
                .suggested_fix
                .get("new_filename")
                .and_then(|v| v.as_str()),
            Some("PRD-007-auth-system.md")
        );
    }

    #[test]
    fn reconcile_ids_missing_predicted_autofill() {
        // Artifact has slug + assigned_number but predicted_number is missing.
        // Apply mode must auto-fill predicted_number = assigned_number.
        let content = "---\nid: PRD-005\nkind: prd\nstatus: draft\ntitle: Search index\nslug: prd-search-index\nassigned_number: 5\n---\n\nBody.\n";
        let ws = temp_workspace(&[("prds", "PRD-005-search-index.md", content)]);
        let args = ReconcileIdsArgs {
            workspace: Some(ws.path().to_path_buf()),
            check_only: false, // apply
            report_cross_pr: false,
            json: false,
            ..Default::default()
        };
        let code = run(args).unwrap();
        // The predicted_number action applied, filename was already canonical
        // ⇒ no unresolved ⇒ exit 0.
        assert_eq!(code, 0);
        let written =
            fs::read_to_string(ws.path().join(".forgeplan/prds/PRD-005-search-index.md")).unwrap();
        assert!(written.contains("predicted_number: 5"));
    }

    #[test]
    fn reconcile_ids_duplicate_assigned_flagged() {
        // Two PRDs with assigned_number: 9 — must surface as
        // duplicate_assigned (never auto-fixed) and exit 1 even in apply
        // mode.
        let ws = temp_workspace(&[
            (
                "prds",
                "PRD-009-first.md",
                &fm_full("PRD-009", "First", "prd-first", 9, Some(9)),
            ),
            (
                "prds",
                "PRD-009-second.md",
                &fm_full("PRD-009", "Second", "prd-second", 9, Some(9)),
            ),
        ]);
        let fp = ws.path().join(".forgeplan");
        let (records, _) = discover_artifacts(&fp).unwrap();
        let actions = build_actions(&records, false, &fp);
        let dups: Vec<&ReconcileAction> = actions
            .iter()
            .filter(|a| a.category == Category::DuplicateAssigned)
            .collect();
        assert_eq!(dups.len(), 1);
        assert_eq!(dups[0].applied, Some(false));
        // run() in apply mode must still exit 1 because the duplicate is
        // never resolved.
        let args = ReconcileIdsArgs {
            workspace: Some(ws.path().to_path_buf()),
            check_only: false,
            report_cross_pr: false,
            json: false,
            ..Default::default()
        };
        let code = run(args).unwrap();
        assert_eq!(code, 1);
    }

    #[test]
    fn reconcile_ids_body_links_drift_reports_without_fix() {
        // PRD body mentions PROB-060 but frontmatter `links:` doesn't
        // include it. Must surface as body_links_drift, never auto-fixed.
        let body =
            "## Related Artifacts\n\n| Artifact | Relation |\n|---|---|\n| PROB-060 | based_on |\n";
        let content = format!(
            "---\nid: PRD-010\nkind: prd\nstatus: draft\ntitle: Linked\nslug: prd-linked\npredicted_number: 10\nassigned_number: 10\nlinks:\n- target: ADR-012\n  relation: based_on\n---\n\n{body}\n"
        );
        let ws = temp_workspace(&[("prds", "PRD-010-linked.md", &content)]);
        let fp = ws.path().join(".forgeplan");
        let (records, _) = discover_artifacts(&fp).unwrap();
        let actions = build_actions(&records, false, &fp);
        let drifts: Vec<&ReconcileAction> = actions
            .iter()
            .filter(|a| a.category == Category::BodyLinksDrift)
            .collect();
        assert_eq!(drifts.len(), 1);
        assert_eq!(drifts[0].applied, Some(false));
        let missing = drifts[0]
            .current_state
            .get("body_refs_not_in_links")
            .unwrap()
            .as_array()
            .unwrap();
        let strs: Vec<&str> = missing.iter().filter_map(|v| v.as_str()).collect();
        assert!(strs.contains(&"PROB-060"));
        assert!(!strs.contains(&"ADR-012")); // present in links → not drifted
    }

    #[test]
    fn reconcile_ids_apply_renames_filename() {
        // End-to-end apply: wrong filename → after run the file is renamed
        // to the canonical pattern.
        let ws = temp_workspace(&[(
            "prds",
            "PRD-007-wrong-name.md",
            &fm_full("PRD-007", "Real title", "prd-real-title", 7, Some(7)),
        )]);
        let args = ReconcileIdsArgs {
            workspace: Some(ws.path().to_path_buf()),
            check_only: false,
            report_cross_pr: false,
            json: false,
            ..Default::default()
        };
        let code = run(args).unwrap();
        assert_eq!(code, 0);
        assert!(
            !ws.path()
                .join(".forgeplan/prds/PRD-007-wrong-name.md")
                .exists()
        );
        assert!(
            ws.path()
                .join(".forgeplan/prds/PRD-007-real-title.md")
                .exists()
        );
    }

    #[test]
    fn damaged_repair_journal_blocks_legacy_mutations() {
        let content = fm_full("PRD-007", "Real title", "prd-real-title", 7, Some(7));
        let ws = temp_workspace(&[("prds", "PRD-007-wrong-name.md", &content)]);
        let forgeplan = ws.path().join(".forgeplan");
        let transaction = forgeplan.join("identity-repair/repair-damaged");
        fs::create_dir_all(&transaction).unwrap();
        fs::write(transaction.join("manifest.json"), b"{damaged").unwrap();
        let args = ReconcileIdsArgs {
            workspace: Some(ws.path().to_path_buf()),
            ..Default::default()
        };
        assert_eq!(run(args).unwrap(), 2);
        assert_eq!(
            fs::read_to_string(forgeplan.join("prds/PRD-007-wrong-name.md")).unwrap(),
            content
        );
        assert!(!forgeplan.join("prds/PRD-007-real-title.md").exists());
    }

    #[test]
    fn reconcile_ids_check_only_does_not_modify_files() {
        let content = "---\nid: PRD-005\nkind: prd\nstatus: draft\ntitle: Search\nslug: prd-search\nassigned_number: 5\n---\n\nBody.\n";
        let ws = temp_workspace(&[("prds", "PRD-005-stale.md", content)]);
        let original =
            fs::read_to_string(ws.path().join(".forgeplan/prds/PRD-005-stale.md")).unwrap();
        let args = ReconcileIdsArgs {
            workspace: Some(ws.path().to_path_buf()),
            check_only: true,
            report_cross_pr: false,
            json: false,
            ..Default::default()
        };
        let code = run(args).unwrap();
        // Two pending fixes (filename + missing_predicted) → unresolved.
        assert_eq!(code, 1);
        // File on disk untouched.
        assert!(ws.path().join(".forgeplan/prds/PRD-005-stale.md").exists());
        let after = fs::read_to_string(ws.path().join(".forgeplan/prds/PRD-005-stale.md")).unwrap();
        assert_eq!(original, after);
    }

    #[test]
    fn reconcile_ids_report_cross_pr_emits_marker() {
        let ws = temp_workspace(&[]);
        let fp = ws.path().join(".forgeplan");
        let actions = build_actions(&[], true, &fp);
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0].category, Category::CrossPrDeferred);
        assert_eq!(actions[0].applied, Some(true));
    }

    #[test]
    fn reconcile_ids_workspace_missing_returns_exit_2() {
        let dir = tempfile::tempdir().unwrap();
        let bogus = dir.path().join("definitely-not-here");
        let args = ReconcileIdsArgs {
            workspace: Some(bogus),
            check_only: true,
            report_cross_pr: false,
            json: false,
            ..Default::default()
        };
        let code = run(args).unwrap();
        assert_eq!(code, 2);
    }

    #[test]
    fn body_artifact_refs_picks_up_canonical_tokens() {
        let body = "Refs PRD-074, ADR-012 and PROB-060? but not WIDGET-1 or LOWER-2.";
        let refs = body_artifact_refs(body);
        assert!(refs.contains("PRD-074"));
        assert!(refs.contains("ADR-012"));
        assert!(refs.contains("PROB-060"));
        // WIDGET prefix maps to no kind → skipped
        assert!(!refs.iter().any(|r| r.starts_with("WIDGET")));
        // lower-case prefix is skipped
        assert!(!refs.iter().any(|r| r.contains("LOWER")));
    }

    #[test]
    fn canonical_filename_round_trip() {
        let mut fm = Frontmatter::new();
        fm.insert(
            "slug".to_string(),
            serde_yaml::Value::String("prd-auth-system".to_string()),
        );
        fm.insert(
            "assigned_number".to_string(),
            serde_yaml::Value::Number(serde_yaml::Number::from(7u32)),
        );
        let r = ArtifactRecord {
            path: PathBuf::from("/tmp/.forgeplan/prds/PRD-007-stale.md"),
            kind: ArtifactKind::Prd,
            fm,
            body: String::new(),
            slug: Some("prd-auth-system".to_string()),
            predicted: None,
            assigned: Some(7),
        };
        assert_eq!(
            canonical_filename(&r).as_deref(),
            Some("PRD-007-auth-system.md")
        );
    }

    // =================================================================
    // Round 1 audit closures — additional coverage for the safety
    // hardening landed in this commit (HIGH-1, HIGH-4, MED-2, LOW-1,
    // LOW-2). Each test pins one invariant that the hardening enforces.
    // =================================================================

    /// [HIGH-1 / SEC-6] `read_record` rejects malformed slugs from
    /// frontmatter so a tampered artifact (slug containing shell
    /// metacharacters, uppercase letters, etc.) cannot reach apply mode.
    /// The test uses `discover_artifacts` (the public entry point that
    /// touches `read_record`) and asserts the bad file lands in
    /// `scan_errors` rather than `records`.
    #[test]
    fn reconcile_ids_read_record_rejects_malformed_slug() {
        // Slug `PRD-Bad slug` violates SPEC-005 (uppercase + space). The
        // file is otherwise well-formed YAML — the only failure should
        // come from `validate_slug`.
        let bad = "---\nid: PRD-099\nkind: prd\nstatus: draft\ntitle: T\nslug: \"PRD-Bad slug\"\npredicted_number: 99\nassigned_number: null\n---\n\nBody.\n";
        let ws = temp_workspace(&[("prds", "prd-bad-slug.md", bad)]);
        let fp = ws.path().join(".forgeplan");
        let (records, scan_errors) = discover_artifacts(&fp).unwrap();
        // The bad file must NOT produce a record.
        assert!(
            records.is_empty(),
            "malformed slug should not yield a record"
        );
        // It MUST surface as a scan error so operators see the violation.
        assert_eq!(scan_errors.len(), 1);
        let (path, msg) = &scan_errors[0];
        assert!(path.ends_with("prd-bad-slug.md"));
        assert!(
            msg.contains("malformed slug") || msg.contains("slug"),
            "scan error should mention slug; got: {msg}"
        );
    }

    /// [HIGH-1] Legacy artifacts that pre-date the slug field (`slug:
    /// None`) must still parse cleanly — `validate_slug` only fires when
    /// a slug is present.
    #[test]
    fn reconcile_ids_read_record_accepts_legacy_no_slug() {
        // No slug field at all — early Phase-1 artifacts look like this.
        let legacy = "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Legacy\nassigned_number: 1\n---\n\nBody.\n";
        let ws = temp_workspace(&[("prds", "PRD-001-legacy.md", legacy)]);
        let fp = ws.path().join(".forgeplan");
        let (records, scan_errors) = discover_artifacts(&fp).unwrap();
        assert_eq!(records.len(), 1, "legacy slug-less artifact must parse");
        assert!(scan_errors.is_empty());
        assert!(records[0].slug.is_none());
    }

    /// [HIGH-1 / SEC-6 CWE-22] `rename_with_git_fallback` refuses to act
    /// on a symlink source. The companion `ci_assign_id.rs` invariant —
    /// here we pin the same posture for the manual-cleanup tool.
    #[cfg(unix)]
    #[test]
    fn rename_with_git_fallback_rejects_symlink_source() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("real.md");
        fs::write(&target, "real").unwrap();
        let link = dir.path().join("link.md");
        symlink(&target, &link).unwrap();
        let dest = dir.path().join("renamed.md");

        let err = rename_with_git_fallback(&link, &dest, None).unwrap_err();
        let msg = format!("{err}");
        assert!(
            msg.contains("symlink") || msg.contains("SEC-6"),
            "expected symlink rejection, got: {msg}"
        );
        // Both source and target untouched.
        assert!(link.exists());
        assert!(target.exists());
        assert!(!dest.exists());
    }

    /// [HIGH-1 / SEC-6] When `canonical_workspace` is supplied the rename
    /// must reject a source path whose canonical form lies outside the
    /// workspace. We construct the situation by passing a `canonical_workspace`
    /// that points at a different temp dir than the actual source.
    #[test]
    fn rename_with_git_fallback_enforces_workspace_boundary() {
        let outer = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();

        // Real file lives under `outer`, NOT under `workspace`.
        let from = outer.path().join("escapes.md");
        fs::write(&from, "x").unwrap();
        let to = outer.path().join("renamed.md");

        let canonical_ws = fs::canonicalize(workspace.path()).unwrap();
        let err = rename_with_git_fallback(&from, &to, Some(&canonical_ws)).unwrap_err();
        let msg = format!("{err}");
        assert!(
            msg.contains("escapes workspace") || msg.contains("SEC-6"),
            "expected workspace-boundary rejection, got: {msg}"
        );
        // Source untouched.
        assert!(from.exists());
        assert!(!to.exists());
    }

    /// [HIGH-4] `write_predicted_number` is atomic — uses a tmp+rename
    /// dance so the destination either has the old content or the new
    /// content, never an empty/half-written file. We can't easily
    /// simulate a crash, so we verify the contract indirectly: after a
    /// successful call no `*.tmp*` sibling remains, the destination
    /// is well-formed and contains the new field, and a *failing* call
    /// (rename to a path whose parent doesn't exist) leaves the original
    /// intact.
    ///
    /// [Round 3 Sec FINDING-12] After switching to `NamedTempFile`, no
    /// deterministic `*.md.tmp` sibling exists at any point during the
    /// happy path; we just confirm no `tempfile::*` sibling leaked into
    /// the parent dir.
    #[test]
    fn write_predicted_number_is_atomic_and_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.md");
        let original = "---\nid: PRD-005\nkind: prd\nstatus: draft\ntitle: T\nslug: prd-search\nassigned_number: 5\n---\n\nBody.\n";
        fs::write(&path, original).unwrap();

        let (fm, body) = parse_frontmatter(original).unwrap();
        // [Round 3 Sec FINDING-4] SEC-6 hardening: canonical workspace is
        // now required (no Option). Use the temp dir as the workspace.
        let canonical_ws = fs::canonicalize(dir.path()).unwrap();
        write_predicted_number(&path, &fm, &body, 5, &canonical_ws).unwrap();

        // No orphan tmp left behind: only the destination file remains.
        let entries: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            entries,
            vec!["x.md"],
            "atomic write must clean up tmp on success, found: {entries:?}",
        );

        // Destination has the new field and the original body.
        let after = fs::read_to_string(&path).unwrap();
        assert!(after.contains("predicted_number: 5"));
        assert!(after.contains("Body."));

        // Round-trip: re-parse must succeed (file is well-formed).
        let (fm2, body2) = parse_frontmatter(&after).unwrap();
        assert_eq!(predicted_number_from_frontmatter(&fm2), Some(5));
        assert_eq!(body2.trim(), "Body.");
    }

    /// [Round 3 Sec FINDING-12] Two concurrent `write_predicted_number`
    /// calls on sibling paths used to collide на a shared deterministic
    /// `<path>.md.tmp` filename. Switching к `NamedTempFile::new_in`
    /// gives each invocation a unique tmp suffix. We exercise the
    /// concurrent path by running two writes back-to-back on
    /// the same parent dir and asserting both completed successfully —
    /// even if tmp filenames did collide we'd see one `persist` clobber
    /// the other's tmp before flush, surfacing as a write error.
    #[test]
    fn write_predicted_number_uses_unique_tmp_filenames() {
        let dir = tempfile::tempdir().unwrap();
        let canonical_ws = fs::canonicalize(dir.path()).unwrap();

        let path_a = dir.path().join("a.md");
        let path_b = dir.path().join("b.md");
        let original = "---\nid: PRD-005\nkind: prd\nstatus: draft\ntitle: T\nslug: prd-x\nassigned_number: 5\n---\n\nBody.\n";
        fs::write(&path_a, original).unwrap();
        fs::write(&path_b, original).unwrap();
        let (fm, body) = parse_frontmatter(original).unwrap();

        // Both calls must succeed without colliding на a shared tmp path.
        write_predicted_number(&path_a, &fm, &body, 5, &canonical_ws).unwrap();
        write_predicted_number(&path_b, &fm, &body, 6, &canonical_ws).unwrap();

        // No deterministic tmp filename left behind (the old buggy
        // pattern `<path>.md.tmp`); only the two destinations remain.
        let mut entries: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        entries.sort();
        assert_eq!(entries, vec!["a.md", "b.md"]);
        assert!(!dir.path().join("a.md.tmp").exists());
        assert!(!dir.path().join("b.md.tmp").exists());

        // Distinct values landed (proves no cross-contamination).
        let (fma, _) = parse_frontmatter(&fs::read_to_string(&path_a).unwrap()).unwrap();
        let (fmb, _) = parse_frontmatter(&fs::read_to_string(&path_b).unwrap()).unwrap();
        assert_eq!(predicted_number_from_frontmatter(&fma), Some(5));
        assert_eq!(predicted_number_from_frontmatter(&fmb), Some(6));
    }

    /// [Round 2 Sec FINDING-5] `write_predicted_number` refuses to follow a
    /// symlinked artifact path. A tampered PR could land a symlink at
    /// `.forgeplan/prds/x.md` pointing at `/etc/passwd`; without this guard
    /// the predicted-number rewrite would clobber the link target. Mirrors
    /// the `rename_with_git_fallback_rejects_symlink_source` test posture.
    #[cfg(unix)]
    #[test]
    fn write_predicted_number_rejects_symlink_artifact() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        // Real target file (could be inside or outside workspace — symlink
        // existence alone is the trigger).
        let real_target = dir.path().join("real.md");
        let real_content = "---\nid: PRD-005\nkind: prd\nstatus: draft\ntitle: T\nslug: prd-x\nassigned_number: 5\n---\n\nBody.\n";
        fs::write(&real_target, real_content).unwrap();

        let link_path = dir.path().join("link.md");
        symlink(&real_target, &link_path).unwrap();

        let (fm, body) = parse_frontmatter(real_content).unwrap();
        // [Round 3 Sec FINDING-4] canonical workspace is now required.
        // Use the temp dir as the workspace — symlink check fires before
        // the boundary check, so this still exercises symlink rejection.
        let canonical_ws = fs::canonicalize(dir.path()).unwrap();
        let err = write_predicted_number(&link_path, &fm, &body, 5, &canonical_ws)
            .expect_err("symlink artifact must be rejected");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("symlink") || msg.contains("SEC-6"),
            "expected symlink rejection message, got: {msg}"
        );
        // The real target must remain untouched (no predicted_number
        // injected), since the rewrite never proceeded.
        let after = fs::read_to_string(&real_target).unwrap();
        assert!(
            !after.contains("predicted_number: 5"),
            "real target must not be clobbered through symlink"
        );
    }

    /// [Round 2 Sec FINDING-5] `write_predicted_number` enforces the
    /// workspace boundary: a path that canonicalizes outside the supplied
    /// workspace root is rejected. Mirrors
    /// `rename_with_git_fallback_enforces_workspace_boundary`.
    #[test]
    fn write_predicted_number_enforces_workspace_boundary() {
        // Two sibling dirs: `workspace/` (the canonical root we pass in)
        // and `outside/` (where the artifact actually lives).
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        let outside = dir.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        let path = outside.join("x.md");
        let original = "---\nid: PRD-005\nkind: prd\nstatus: draft\ntitle: T\nslug: prd-x\nassigned_number: 5\n---\n\nBody.\n";
        fs::write(&path, original).unwrap();

        let (fm, body) = parse_frontmatter(original).unwrap();
        let canonical_ws = fs::canonicalize(&workspace).unwrap();
        let err = write_predicted_number(&path, &fm, &body, 5, &canonical_ws)
            .expect_err("path outside workspace must be rejected");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("escapes workspace") || msg.contains("SEC-6"),
            "expected workspace-boundary rejection, got: {msg}"
        );
        // File untouched — no predicted_number field appended.
        let after = fs::read_to_string(&path).unwrap();
        assert!(
            !after.contains("predicted_number: 5"),
            "file outside workspace must not be modified"
        );
    }

    /// [MED-2] The JSON `workspace` field is the relative `.forgeplan`
    /// string — never the absolute path of the runner. This pins the
    /// fix that prevents CI layout (`/home/runner/work/owner/repo/...`)
    /// from leaking into machine-readable output.
    #[test]
    fn render_json_workspace_field_is_relative() {
        let dir = tempfile::tempdir().unwrap();
        let absolute_ws = dir.path().join(".forgeplan");
        fs::create_dir_all(&absolute_ws).unwrap();
        let report = ReconcileReport {
            workspace: absolute_ws.clone(),
            check_only: true,
            actions: Vec::new(),
            scan_errors: Vec::new(),
            per_kind_count: BTreeMap::new(),
        };
        let v = render_json(&report);
        let ws_field = v.get("workspace").and_then(|v| v.as_str()).unwrap();
        assert_eq!(ws_field, ".forgeplan");
        // Defense check: must NOT contain the absolute path that the
        // report carries internally.
        assert!(
            !ws_field.contains(absolute_ws.to_str().unwrap()),
            "absolute workspace path must not leak into JSON"
        );
    }

    /// [Round 3 Sec FINDING-5] Round 2 fixed JSON output (`workspace`
    /// field == `.forgeplan`) but the human renderer kept emitting the
    /// absolute path. Parity matters because both surfaces appear in
    /// CI logs / agent transcripts and the absolute path leaks runner
    /// layout. After this fix, neither renderer surfaces the internal
    /// absolute path.
    #[test]
    fn render_human_workspace_field_is_relative() {
        let dir = tempfile::tempdir().unwrap();
        let absolute_ws = dir.path().join(".forgeplan");
        fs::create_dir_all(&absolute_ws).unwrap();
        let report = ReconcileReport {
            workspace: absolute_ws.clone(),
            check_only: true,
            actions: Vec::new(),
            scan_errors: Vec::new(),
            per_kind_count: BTreeMap::new(),
        };
        let s = render_human(&report);
        assert!(
            s.contains("Workspace: .forgeplan"),
            "human render must emit relative workspace, got:\n{s}",
        );
        // Defense check: absolute internal path must not leak. We probe
        // both the parent (which reveals the runner's tmp directory
        // layout) and the workspace path itself.
        let absolute_str = absolute_ws.to_str().unwrap();
        assert!(
            !s.contains(absolute_str),
            "absolute workspace path leaked into human output: {s}",
        );
        let parent_str = dir.path().to_str().unwrap();
        assert!(
            !s.contains(parent_str),
            "tmp parent path leaked into human output: {s}",
        );
    }

    /// [LOW-1] `discover_artifacts` surfaces malformed files as scan
    /// errors rather than dropping them silently. Combined с the
    /// loop-level Err propagation (no more `entries.flatten()`), this
    /// guarantees every input file lands in either `records` или
    /// `scan_errors` — never silently disappears.
    #[test]
    fn reconcile_ids_discover_surfaces_malformed_frontmatter() {
        // Two PRDs: one well-formed, one whose frontmatter block never
        // closes — guaranteed to fail `parse_frontmatter` (vs a silently-
        // tolerated bad field value).
        let good = fm_full("PRD-001", "Auth", "prd-auth", 1, Some(1));
        // Missing the closing `---` ⇒ parse_frontmatter must error out.
        let broken = "---\nid: PRD-002\nkind: prd\nstatus: draft\ntitle: T\nslug: prd-broken\npredicted_number: 2\n\nBody-without-end-marker.\n";
        let ws = temp_workspace(&[
            ("prds", "PRD-001-auth.md", &good),
            ("prds", "prd-broken.md", broken),
        ]);
        let fp = ws.path().join(".forgeplan");
        let (records, scan_errors) = discover_artifacts(&fp).unwrap();
        // Exactly one good record.
        assert_eq!(records.len(), 1, "good record must parse");
        assert_eq!(records[0].slug.as_deref(), Some("prd-auth"));
        // Bad file MUST surface as a scan error (not silently dropped).
        assert_eq!(scan_errors.len(), 1, "broken frontmatter must surface");
        assert!(
            scan_errors[0].0.ends_with("prd-broken.md"),
            "scan error must point at the broken file: {:?}",
            scan_errors[0]
        );
        // Conservation rule: every input file accounted for.
        assert_eq!(
            records.len() + scan_errors.len(),
            2,
            "every input must surface as either record or scan_error"
        );
    }

    /// [LOW-2] After cleaning up `dash_pos` and the redundant length
    /// check, `body_artifact_refs` still rejects tokens with no digits
    /// after the dash (the case the old comment lied about).
    #[test]
    fn body_artifact_refs_skips_no_digit_tokens() {
        // `PRD-` and `ADR-foo` must not be accepted — the dash isn't
        // followed by digits. `RFC-001` IS a valid token.
        let body = "Bare dash PRD-, slug-style ADR-foo, but RFC-001 is real.";
        let refs = body_artifact_refs(body);
        assert!(refs.contains("RFC-001"));
        assert!(!refs.iter().any(|r| r == "PRD-"));
        assert!(!refs.iter().any(|r| r.starts_with("ADR-foo")));
    }
}
