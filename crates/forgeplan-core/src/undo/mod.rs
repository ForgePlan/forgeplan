//! Soft-delete receipt infrastructure (PRD-055, increment 1).
//!
//! Receipt format + trash I/O + TTL purge. Does NOT wire into destructive
//! tool handlers yet — that is increment 2. Does NOT add restore /
//! undo-last tools — that is increment 3.
//!
//! # Design
//!
//! When a destructive op runs we write a JSON receipt to
//! `.forgeplan/trash/<kind>-<id>-<timestamp>-<rand>.json` capturing the
//! full pre-operation state of the artifact (frontmatter + body +
//! relations). The markdown projection is MOVED into the trash
//! directory alongside the receipt, rather than hard-deleted.
//!
//! ## Crash invariant
//!
//! Order of operations is: write receipt → remove from store.
//! A crash after write_receipt leaves a harmless orphan receipt which
//! TTL purge eventually collects. A crash after remove_from_store but
//! before write_receipt would be fatal data loss, so we avoid that
//! ordering entirely.
//!
//! ## TTL purge
//!
//! Receipts older than `undo.ttl_days` (default 30) are removed on
//! demand — specifically on entry to any `forgeplan_restore` call or
//! when wrapping the first destructive op of a session. No background
//! daemon.

use crate::workspace::lock::{WorkspaceLock, WorkspaceReadPermit};
use anyhow::Context;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use tokio::io::AsyncWriteExt;

pub mod restore;
mod safe_restore;
pub use safe_restore::CompletionDurabilityUncertain;

/// Default TTL in days if `undo.ttl_days` is not configured.
pub const DEFAULT_TTL_DAYS: u32 = 30;

/// Which destructive operation produced this receipt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DestructiveOp {
    Delete,
    Supersede,
    Deprecate,
}

impl DestructiveOp {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Delete => "delete",
            Self::Supersede => "supersede",
            Self::Deprecate => "deprecate",
        }
    }
}

/// A relation pair captured at soft-delete time so restore can re-link.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CapturedRelation {
    /// Source artifact ID.
    pub from: String,
    /// Target artifact ID.
    pub to: String,
    /// Relation kind (e.g. "informs", "based_on", "supersedes").
    pub relation: String,
    /// Whether this artifact was the source (`Outgoing`) or the target
    /// (`Incoming`) of the relation at delete time. Restore uses this
    /// to know which direction to re-create.
    pub direction: RelationDirection,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RelationDirection {
    Outgoing,
    Incoming,
}

/// The full pre-operation state of an artifact, captured so `restore`
/// can reproduce it byte-for-byte.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArtifactSnapshot {
    pub id: String,
    pub kind: String,
    pub status: String,
    pub title: String,
    pub depth: String,
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_epic: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valid_until: Option<String>,
    #[serde(default)]
    pub relations: Vec<CapturedRelation>,
    /// Absolute path where the markdown projection lived before the
    /// destructive op. Restore writes the body back to this path.
    pub projection_path: String,
    /// Canonical slug from frontmatter, used to locate the receipt after
    /// the artifact has been removed from the main store.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slug: Option<String>,
    /// Canonical document identity captured before deletion. Missing only
    /// on receipts written before canonical identity was introduced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canonical_key: Option<String>,
}

/// A soft-delete receipt — one JSON file per destructive operation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Receipt {
    /// Stable unique ID of this receipt (used for CLI references).
    /// Format: `<kind>-<id>-<utc_ms>-<rand4>`.
    pub receipt_id: String,
    /// When the operation happened (ISO-8601 UTC millis).
    pub ts: String,
    /// Kind of destructive op.
    pub op: DestructiveOp,
    /// Full state of the artifact before the op.
    pub snapshot: ArtifactSnapshot,
    /// Optional reason string supplied to `forgeplan_deprecate`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Optional replacement artifact ID supplied to
    /// `forgeplan_supersede`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replacement: Option<String>,
    /// Absolute path (in trash) where the original markdown projection
    /// was moved to.
    pub trashed_projection: String,
    /// Activity-log entry hash this receipt corresponds to (ties the
    /// receipt to PRD-054 log entry for audit correlation).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity_log_hash: Option<String>,
    /// Once a restore succeeds, the receipt is marked consumed so
    /// restore cannot double-apply the same recovery.
    #[serde(default)]
    pub consumed: bool,
}

/// Path to the trash directory inside a workspace.
pub fn trash_dir(workspace: &Path) -> PathBuf {
    workspace.join("trash")
}

/// Resolve an artifact path by document identity, never by filename prefix or
/// first matching display alias.
async fn resolve_projection_path(
    workspace: &Path,
    selector: &str,
) -> anyhow::Result<Option<PathBuf>> {
    let candidates = crate::artifact::documents::workspace_candidates(workspace).await?;
    let Some(resolved) = crate::artifact::canonical_key::resolve_artifact(selector, &candidates)
        .map_err(anyhow::Error::new)?
    else {
        return Ok(None);
    };
    Ok(Some(workspace.join(resolved.relative_path)))
}

/// Compose a unique receipt file path inside the trash directory.
pub fn receipt_path(workspace: &Path, receipt_id: &str) -> PathBuf {
    trash_dir(workspace).join(format!("receipt-{receipt_id}.json"))
}

/// Compose a stable path for the moved markdown body, derived from
/// receipt_id so we can find them as a pair.
pub fn trashed_projection_path(workspace: &Path, receipt_id: &str) -> PathBuf {
    trash_dir(workspace).join(format!("body-{receipt_id}.md"))
}

/// Generate a fresh receipt ID. Format: `<kind>-<id>-<utc_ms>-<rand8>`.
///
/// Uses 32-bit non-crypto PRNG (`rand::random::<u32>()`) for the suffix
/// rather than a 16-bit-masked slice of nanoseconds. Audit R2 H-1 showed
/// that the nanos-mask gives a 1-in-65_536 collision on two concurrent
/// deletes in the same millisecond — plenty under multi-agent usage
/// where `write_receipt` uses `create_new(true)` and would fail the
/// second caller. 32 bits gives ~1-in-4_294_967_296 at the same rate,
/// i.e. effectively never for realistic workloads.
pub fn generate_receipt_id(kind: &str, artifact_id: &str) -> String {
    let now = Utc::now();
    let ms = now.timestamp_millis();
    let rand: u32 = rand::random();
    format!(
        "{}-{}-{}-{:08x}",
        safe_segment(kind),
        safe_segment(artifact_id),
        ms,
        rand
    )
}

/// Make a string safe to use as a filename segment. Keeps alphanumeric
/// and `-` / `_`; replaces anything else with `_`. Not a security
/// boundary — artifact IDs are already validated upstream.
fn safe_segment(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Write a receipt to disk. Creates the trash directory on demand.
///
/// PRD-055 Architecture Decision 4: crash invariant requires this is
/// called BEFORE the corresponding store mutation. We fsync the
/// receipt file before returning so partial writes don't leave an
/// ambiguous state.
///
/// Refuses to write if the trash directory is a symlink (H-2 security
/// from Round 3 audit) — an attacker who can point `.forgeplan/trash/`
/// at a location outside the workspace could redirect the projection
/// move into arbitrary filesystem paths.
pub async fn write_receipt(workspace: &Path, receipt: &Receipt) -> anyhow::Result<PathBuf> {
    let dir = trash_dir(workspace);
    // If the directory exists but is a symlink, refuse. If it does not
    // exist yet we create it fresh (and subsequent calls will pass the
    // symlink check).
    if dir.exists() {
        let meta = tokio::fs::symlink_metadata(&dir).await?;
        if meta.file_type().is_symlink() {
            anyhow::bail!(
                "trash directory {} is a symlink — refusing to write receipt",
                dir.display()
            );
        }
    }
    tokio::fs::create_dir_all(&dir).await?;

    let path = receipt_path(workspace, &receipt.receipt_id);
    let json = serde_json::to_vec_pretty(receipt)?;

    let mut file = tokio::fs::OpenOptions::new()
        .create_new(true) // fail if collision — should never happen with 32-bit PRNG suffix
        .write(true)
        .open(&path)
        .await?;
    file.write_all(&json).await?;
    file.sync_data().await?;
    drop(file);

    // Fsync the parent directory too — on ext4/xfs a hard crash can
    // lose the create() entry even if the file's data was synced.
    // Best-effort on Windows (where directory fsync has no-op semantics).
    if let Ok(dir_handle) = std::fs::File::open(&dir) {
        let _ = tokio::task::spawn_blocking(move || dir_handle.sync_all()).await;
    }
    Ok(path)
}

/// Read a receipt and its digest-bound completion record.
pub async fn read_receipt(path: &Path) -> anyhow::Result<Receipt> {
    #[cfg(any(unix, windows))]
    {
        let filename = path
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| anyhow::anyhow!("invalid receipt filename"))?;
        let id = filename
            .strip_prefix("receipt-")
            .and_then(|s| s.strip_suffix(".json"))
            .filter(|id| safe_restore::valid_id(id))
            .ok_or_else(|| anyhow::anyhow!("invalid receipt filename"))?;
        let workspace = path
            .parent()
            .and_then(Path::parent)
            .ok_or_else(|| anyhow::anyhow!("receipt has no workspace"))?;
        if path.parent() != Some(trash_dir(workspace).as_path()) {
            anyhow::bail!("receipt is not in workspace trash");
        }
        let context = safe_restore::Context::open(workspace, id)?;
        let mut receipt: Receipt = serde_json::from_slice(&context.receipt_bytes)?;
        if receipt.receipt_id != id {
            anyhow::bail!("receipt id does not match its filename");
        }
        receipt.consumed |= context.consumed()?;
        Ok(receipt)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let bytes = tokio::fs::read(path).await?;
        Ok(serde_json::from_slice(&bytes)?)
    }
}

/// Move markdown projection into trash alongside the receipt. Uses
/// `rename` which is atomic on the same filesystem. If the projection
/// is on a different mount, falls back to copy+remove.
///
/// Refuses if the source path is a symlink — prevents an attacker who
/// placed a symlink where the artifact's markdown was expected from
/// causing us to "move" system files into the trash directory.
pub async fn trash_projection(
    workspace: &Path,
    receipt_id: &str,
    original_path: &Path,
) -> anyhow::Result<PathBuf> {
    // Symlink guard on source (H-2 security from Round 3 audit).
    if let Ok(meta) = tokio::fs::symlink_metadata(original_path).await
        && meta.file_type().is_symlink()
    {
        anyhow::bail!(
            "source projection {} is a symlink — refusing to move",
            original_path.display()
        );
    }

    let dir = trash_dir(workspace);
    tokio::fs::create_dir_all(&dir).await?;
    let target = trashed_projection_path(workspace, receipt_id);

    match tokio::fs::rename(original_path, &target).await {
        Ok(()) => Ok(target),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // Nothing to move — record that fact in the receipt.
            // Caller decides whether this is an error (delete on an
            // artifact that had no projection is legitimate).
            anyhow::bail!("projection not found at {}", original_path.display())
        }
        Err(e) if is_cross_device(&e) => {
            // Cross-device rename → copy + remove.
            tokio::fs::copy(original_path, &target).await?;
            tokio::fs::remove_file(original_path).await?;
            Ok(target)
        }
        Err(e) => Err(e.into()),
    }
}

fn is_cross_device(e: &std::io::Error) -> bool {
    // libc::EXDEV = 18 on Linux/macOS. Windows ERROR_NOT_SAME_DEVICE = 17.
    // raw_os_error() returns the platform-specific code.
    #[cfg(unix)]
    {
        matches!(e.raw_os_error(), Some(18))
    }
    #[cfg(windows)]
    {
        matches!(e.raw_os_error(), Some(17))
    }
    #[cfg(not(any(unix, windows)))]
    {
        false
    }
}

/// List all non-consumed receipts in the workspace trash, newest first.
pub async fn list_receipts(workspace: &Path) -> anyhow::Result<Vec<Receipt>> {
    let dir = trash_dir(workspace);
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut entries = tokio::fs::read_dir(&dir).await?;
    let mut receipts = Vec::new();
    while let Some(entry) = entries.next_entry().await? {
        let path = entry.path();
        if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("receipt-") && n.ends_with(".json"))
        {
            match read_receipt(&path).await {
                Ok(r) => receipts.push(r),
                Err(e) => {
                    tracing::warn!("skipping unreadable receipt {}: {}", path.display(), e);
                }
            }
        }
    }
    // Newest first. Receipt IDs embed `<ms>` so ascending `ts` sort works.
    receipts.sort_by(|a, b| b.ts.cmp(&a.ts));
    Ok(receipts)
}

/// Find the most recent non-consumed receipt for a given artifact ID.
/// Find the most recent non-consumed receipt by canonical key. A display
/// alias is accepted only for legacy receipts that have no canonical key.
pub async fn find_latest_for(workspace: &Path, selector: &str) -> anyhow::Result<Option<Receipt>> {
    let all = list_receipts(workspace).await?;
    if let Some(receipt) = all.iter().find(|receipt| {
        !receipt.consumed
            && receipt
                .snapshot
                .canonical_key
                .as_deref()
                .is_some_and(|key| key.eq_ignore_ascii_case(selector))
    }) {
        return Ok(Some(receipt.clone()));
    }
    let matching: Vec<_> = all
        .into_iter()
        .filter(|receipt| !receipt.consumed && receipt.snapshot.id.eq_ignore_ascii_case(selector))
        .collect();
    let identities: std::collections::BTreeSet<_> = matching
        .iter()
        .map(|receipt| receipt.snapshot.canonical_key.clone())
        .collect();
    if identities.len() > 1 {
        anyhow::bail!("display alias {selector:?} matches multiple receipts; use a canonical key");
    }
    Ok(matching.into_iter().next())
}

/// Find the most recent non-consumed receipt by canonical slug (PROB-060
/// Phase 2.5). Receipts written before Phase 2.5 closure have no `slug`
/// stamped — those are skipped here and remain reachable via display id
/// only. Receipts for legacy pre-Phase-1.5 artifacts also have no slug
/// (no slug ever existed) and are handled identically.
///
/// Slug comparison is case-insensitive to match `resolve_id` semantics.
pub async fn find_latest_for_slug(workspace: &Path, slug: &str) -> anyhow::Result<Option<Receipt>> {
    let all = list_receipts(workspace).await?;
    Ok(all.into_iter().find(|r| {
        !r.consumed
            && r.snapshot
                .slug
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case(slug))
    }))
}

/// Mark the exact receipt bytes consumed without rewriting the receipt.
pub async fn mark_consumed(workspace: &Path, receipt_id: &str) -> anyhow::Result<()> {
    let context = safe_restore::Context::open(workspace, receipt_id)?;
    let receipt: Receipt = serde_json::from_slice(&context.receipt_bytes)?;
    if receipt.receipt_id != receipt_id {
        anyhow::bail!("receipt id does not match its filename");
    }
    if !receipt.consumed {
        context.consume()?;
    }
    Ok(())
}

/// Retry an uncertain completion only for the exact receipt bytes previously
/// reported by [`CompletionDurabilityUncertain`].
pub async fn retry_completion(
    workspace: &Path,
    receipt_id: &str,
    receipt_digest: &str,
) -> anyhow::Result<()> {
    let context = safe_restore::Context::open(workspace, receipt_id)?;
    if context.receipt_hash != receipt_digest {
        anyhow::bail!("receipt changed; refusing to retry another receipt's completion");
    }
    let receipt: Receipt = serde_json::from_slice(&context.receipt_bytes)?;
    if receipt.receipt_id != receipt_id || !context.consumed()? {
        anyhow::bail!("no matching completed receipt to retry");
    }
    context.consume()
}

/// Purge receipts (and their paired projection bodies) older than
/// `ttl_days`. Returns number of receipts removed.
///
/// Lazily invoked from `forgeplan_restore` and from the wrapper around
/// any destructive tool. No background daemon per PRD-055 Architecture
/// Decision 5.
pub async fn purge_expired(workspace: &Path, ttl_days: u32) -> anyhow::Result<usize> {
    let dir = trash_dir(workspace);
    if !dir.exists() {
        return Ok(0);
    }
    let threshold = Utc::now() - Duration::days(i64::from(ttl_days));
    let all = list_receipts(workspace).await?;
    let mut removed = 0usize;

    for receipt in all {
        let ts = match DateTime::parse_from_rfc3339(&receipt.ts) {
            Ok(t) => t.with_timezone(&Utc),
            Err(_) => continue, // unparseable → skip, don't purge
        };
        if ts < threshold {
            let context = safe_restore::Context::open(workspace, &receipt.receipt_id)?;
            if context.has_journal()? {
                continue;
            }
            let mut current: Receipt = serde_json::from_slice(&context.receipt_bytes)?;
            current.consumed |= context.consumed()?;
            if serde_json::to_value(&current)? != serde_json::to_value(&receipt)? {
                anyhow::bail!("receipt changed before purge");
            }
            context.purge()?;
            removed += 1;
        }
    }
    Ok(removed)
}

/// Capture a soft-delete receipt for an artifact and (for `Delete` ops)
/// move its markdown projection into `.forgeplan/trash/`. Returns the
/// receipt ID so the caller can include it in user-facing output for
/// `forgeplan_undo_last` / `forgeplan_restore`.
///
/// **Crash invariant**: receipt is written FIRST, projection move SECOND.
/// If the process is killed between the two, the next `restore` finds the
/// receipt and uses the snapshot to recreate the artifact (file move
/// failure is non-fatal — receipt has full body and metadata).
///
/// **Helper used by both CLI `forgeplan delete` AND MCP
/// `forgeplan_delete` / `forgeplan_supersede` / `forgeplan_deprecate`** —
/// previously lived as a private function in MCP server.rs which left CLI
/// `delete` permanently destructive (audit 2026-05-01 follow-up).
///
/// # Errors
/// Returns Err if receipt write fails. The caller MUST NOT proceed with
/// the destructive op in that case.
pub async fn soft_delete_capture(
    workspace: &std::path::Path,
    guard: &WorkspaceLock,
    store: &crate::db::store::LanceStore,
    record: &crate::db::store::ArtifactRecord,
    op: DestructiveOp,
    reason: Option<&str>,
    replacement: Option<&str>,
) -> anyhow::Result<String> {
    guard.matches_workspace(workspace)?;
    // A receipt must never silently omit relationships after a read error.
    let mut relations = Vec::new();
    for (to, relation) in store.get_relations(guard, &record.canonical_key).await? {
        relations.push(CapturedRelation {
            from: record.canonical_key.clone(),
            to,
            relation,
            direction: RelationDirection::Outgoing,
        });
    }
    for (from, relation) in store
        .get_incoming_relations(guard, &record.canonical_key)
        .await?
    {
        relations.push(CapturedRelation {
            from,
            to: record.canonical_key.clone(),
            relation,
            direction: RelationDirection::Incoming,
        });
    }
    soft_delete_capture_with_relations(SoftDeleteCaptureRequest {
        workspace,
        guard,
        legacy_sink: Some(store),
        record,
        relations,
        op,
        reason,
        replacement,
    })
    .await
}

/// Borrowed context and operation data for [`soft_delete_capture_with_relations`].
pub struct SoftDeleteCaptureRequest<'a> {
    pub workspace: &'a std::path::Path,
    pub guard: &'a WorkspaceLock,
    pub legacy_sink: Option<&'a crate::db::store::LanceStore>,
    pub record: &'a crate::db::store::ArtifactRecord,
    pub relations: Vec<CapturedRelation>,
    pub op: DestructiveOp,
    pub reason: Option<&'a str>,
    pub replacement: Option<&'a str>,
}

/// The store-free half of [`soft_delete_capture`].
///
/// Everything the receipt needs that is NOT a legacy relation lookup: the
/// projection path resolved from the filesystem, the slug parsed out of the
/// body, the receipt write, the trash move, the TTL purge. The caller supplies
/// the relation set it already observed, so a caller whose edges come from the
/// constellation read view (where `artifacts.lance` is retired and must not be
/// opened) gets byte-identical receipts instead of no receipts at all.
///
/// The crash invariant is unchanged: receipt first, projection move second.
pub async fn soft_delete_capture_with_relations(
    request: SoftDeleteCaptureRequest<'_>,
) -> anyhow::Result<String> {
    let SoftDeleteCaptureRequest {
        workspace,
        guard,
        legacy_sink,
        record,
        relations,
        op,
        reason,
        replacement,
    } = request;
    use crate::artifact::types::ArtifactKind;
    guard.matches_workspace(workspace)?;
    if let Some(store) = legacy_sink {
        store.ensure_identity_v5_writable(guard)?;
    }

    // Resolve the canonical name rather than reconstructing it from mutable
    // title metadata. A missing Delete source must not become a successful
    // receipt whose file was never moved.
    let projection_path = match resolve_projection_path(workspace, &record.canonical_key).await? {
        Some(path) => path,
        None if matches!(op, DestructiveOp::Delete) => {
            anyhow::bail!(
                "canonical projection for {} is missing; nothing was deleted",
                record.id
            )
        }
        None => {
            let kind = record.kind.parse::<ArtifactKind>()?;
            let slug = crate::projection::projection_slug(&record.title);
            workspace
                .join(kind.dir_name())
                .join(format!("{}-{slug}.md", record.id))
        }
    };
    let projection_path = projection_path.display().to_string();

    let receipt_id = generate_receipt_id(&record.kind, &record.id);
    let trashed = trashed_projection_path(workspace, &receipt_id)
        .display()
        .to_string();

    // PROB-060 Phase 2.5: parse slug from body frontmatter so restore
    // can find this receipt by slug after the artifact is removed from
    // the main store. Best-effort: legacy pre-Phase-1.5 artifacts have
    // no slug field and that's a documented compatibility case.
    let slug = crate::artifact::frontmatter::parse_frontmatter(&record.body)
        .ok()
        .and_then(|(fm, _body)| {
            crate::artifact::frontmatter::slug_from_frontmatter(&fm).map(str::to_string)
        });

    let snapshot = ArtifactSnapshot {
        id: record.id.clone(),
        canonical_key: Some(record.canonical_key.clone()),
        kind: record.kind.clone(),
        status: record.status.clone(),
        title: record.title.clone(),
        depth: record.depth.clone(),
        body: record.body.clone(),
        author: record.author.clone(),
        parent_epic: record.parent_epic.clone(),
        valid_until: record.valid_until.clone(),
        relations,
        projection_path: projection_path.clone(),
        slug,
    };

    let receipt = Receipt {
        receipt_id: receipt_id.clone(),
        ts: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        op,
        snapshot,
        reason: reason.map(String::from),
        replacement: replacement.map(String::from),
        trashed_projection: trashed,
        activity_log_hash: None,
        consumed: false,
    };

    // Publish the receipt before the intent: a refusal here must not block
    // future deletes on a live projection that was never moved.
    write_receipt(workspace, &receipt).await?;
    let projection_path = Path::new(&projection_path);
    if matches!(op, DestructiveOp::Delete)
        && legacy_sink.is_some()
        && let Err(error) = crate::db::migrate::begin_identity_delete_intent(
            workspace,
            guard,
            &record.canonical_key,
            projection_path,
        )
        .await
    {
        // We haven't attempted the move. Keep a durable, unselectable copy
        // of this exact receipt rather than shadowing valid undo history.
        let invalidate = || -> anyhow::Result<()> {
            let ctx = safe_restore::Context::open(workspace, &receipt_id)?;
            if ctx.receipt_bytes != serde_json::to_vec_pretty(&receipt)? {
                anyhow::bail!("delete receipt changed after publication");
            }
            ctx.consume()
        };
        if let Err(invalidation) = invalidate() {
            return Err(error.context(format!(
                "could not record durable identity delete intent; canonical file was not moved; \
                 unable to invalidate receipt {receipt_id}: {invalidation:#}"
            )));
        }
        return Err(error.context(
            "could not record durable identity delete intent; canonical file was not moved",
        ));
    }
    if matches!(op, DestructiveOp::Delete) {
        trash_projection(workspace, &receipt_id, projection_path)
            .await
            .with_context(|| {
                format!(
                    "could not move canonical projection {} to trash",
                    projection_path.display()
                )
            })?;
    }

    Ok(receipt_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn sample_snapshot(id: &str) -> ArtifactSnapshot {
        ArtifactSnapshot {
            id: id.into(),
            kind: "prd".into(),
            status: "active".into(),
            title: format!("Sample artifact {id}"),
            depth: "standard".into(),
            body: "# Body\n\nHello world.\n".into(),
            author: Some("tester".into()),
            parent_epic: None,
            valid_until: None,
            relations: vec![CapturedRelation {
                from: id.into(),
                to: "EVID-001".into(),
                relation: "informs".into(),
                direction: RelationDirection::Outgoing,
            }],
            projection_path: format!("/ws/.forgeplan/prds/{id}-sample.md"),
            slug: None,
            canonical_key: None,
        }
    }

    fn sample_receipt(id: &str) -> Receipt {
        let receipt_id = generate_receipt_id("prd", id);
        Receipt {
            receipt_id: receipt_id.clone(),
            ts: Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            op: DestructiveOp::Delete,
            snapshot: sample_snapshot(id),
            reason: None,
            replacement: None,
            trashed_projection: format!("/ws/.forgeplan/trash/body-{receipt_id}.md"),
            activity_log_hash: Some("abc123def456".into()),
            consumed: false,
        }
    }

    #[test]
    fn receipt_id_is_unique() {
        let a = generate_receipt_id("prd", "PRD-001");
        let b = generate_receipt_id("prd", "PRD-001");
        // Best effort — with ms + nanos combined, collisions should be
        // astronomically rare. Accept equality only if clocks are at
        // nanosecond resolution the same, which is practically never.
        assert_ne!(a, b);
        assert!(a.starts_with("prd-PRD-001-"));
    }

    #[test]
    fn safe_segment_drops_path_separators() {
        assert_eq!(safe_segment("a/b"), "a_b");
        assert_eq!(safe_segment("a\\b"), "a_b");
        assert_eq!(safe_segment("PRD-001"), "PRD-001");
        assert_eq!(safe_segment("evil..id"), "evil__id");
    }

    #[tokio::test]
    async fn write_read_receipt_round_trip() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join(".forgeplan");
        let r = sample_receipt("PRD-001");
        let path = write_receipt(&ws, &r).await.unwrap();
        assert!(path.exists());
        let back = read_receipt(&path).await.unwrap();
        assert_eq!(back.receipt_id, r.receipt_id);
        assert_eq!(back.snapshot.body, r.snapshot.body);
        assert_eq!(back.op, DestructiveOp::Delete);
        assert_eq!(back.snapshot.relations.len(), 1);
        assert_eq!(back.snapshot.relations[0].to, "EVID-001");
    }

    #[tokio::test]
    async fn list_receipts_sorted_newest_first() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join(".forgeplan");
        // Seed 3 receipts with increasing timestamps.
        for i in 0..3 {
            let mut r = sample_receipt(&format!("PRD-00{i}"));
            r.ts = (Utc::now() + Duration::seconds(i))
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
            // Force unique receipt_id despite same-nanosecond calls
            r.receipt_id = format!("prd-PRD-00{i}-{}-aaaa", i);
            write_receipt(&ws, &r).await.unwrap();
        }
        let listed = list_receipts(&ws).await.unwrap();
        assert_eq!(listed.len(), 3);
        // Newest first.
        assert_eq!(listed[0].snapshot.id, "PRD-002");
        assert_eq!(listed[1].snapshot.id, "PRD-001");
        assert_eq!(listed[2].snapshot.id, "PRD-000");
    }

    #[tokio::test]
    async fn find_latest_for_skips_consumed() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join(".forgeplan");
        let mut r1 = sample_receipt("PRD-001");
        r1.receipt_id = "prd-PRD-001-111-aaaa".into();
        r1.ts = "2026-04-18T10:00:00.000Z".into();
        r1.consumed = true;
        write_receipt(&ws, &r1).await.unwrap();

        let mut r2 = sample_receipt("PRD-001");
        r2.receipt_id = "prd-PRD-001-222-bbbb".into();
        r2.ts = "2026-04-18T09:00:00.000Z".into();
        // r2 is older BUT not consumed — find_latest_for should return it.
        write_receipt(&ws, &r2).await.unwrap();

        let found = find_latest_for(&ws, "PRD-001").await.unwrap();
        assert!(found.is_some());
        assert_eq!(found.unwrap().receipt_id, "prd-PRD-001-222-bbbb");
    }

    #[tokio::test]
    async fn receipts_with_shared_display_ids_resolve_by_canonical_key() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join(".forgeplan");
        let mut alpha = sample_receipt("PRD-001");
        alpha.receipt_id = "alpha-1".into();
        alpha.snapshot.canonical_key = Some("prd-alpha-k11111111111111111111111111111111".into());
        alpha.ts = "2026-04-18T10:00:00.000Z".into();
        let mut beta = sample_receipt("PRD-001");
        beta.receipt_id = "beta-1".into();
        beta.snapshot.canonical_key = Some("prd-beta-k22222222222222222222222222222222".into());
        beta.ts = "2026-04-18T09:00:00.000Z".into();
        write_receipt(&ws, &alpha).await.unwrap();
        write_receipt(&ws, &beta).await.unwrap();

        assert_eq!(
            find_latest_for(&ws, "prd-alpha-k11111111111111111111111111111111")
                .await
                .unwrap()
                .unwrap()
                .receipt_id,
            "alpha-1"
        );
        assert_eq!(
            find_latest_for(&ws, "prd-beta-k22222222222222222222222222222222")
                .await
                .unwrap()
                .unwrap()
                .receipt_id,
            "beta-1"
        );
        assert!(find_latest_for(&ws, "PRD-001").await.is_err());
    }

    #[tokio::test]
    async fn mark_consumed_persists() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join(".forgeplan");
        let r = sample_receipt("PRD-001");
        let receipt_id = r.receipt_id.clone();
        write_receipt(&ws, &r).await.unwrap();
        mark_consumed(&ws, &receipt_id).await.unwrap();

        let path = receipt_path(&ws, &receipt_id);
        let back = read_receipt(&path).await.unwrap();
        assert!(back.consumed);
    }

    #[tokio::test]
    async fn mark_consumed_idempotent() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join(".forgeplan");
        let r = sample_receipt("PRD-001");
        let receipt_id = r.receipt_id.clone();
        write_receipt(&ws, &r).await.unwrap();
        mark_consumed(&ws, &receipt_id).await.unwrap();
        // Second call must not fail.
        mark_consumed(&ws, &receipt_id).await.unwrap();
    }

    #[tokio::test]
    async fn purge_removes_expired_keeps_fresh() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join(".forgeplan");

        // Expired receipt — 35 days old.
        let mut old = sample_receipt("PRD-OLD");
        old.receipt_id = "prd-PRD-OLD-111-aaaa".into();
        old.ts =
            (Utc::now() - Duration::days(35)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let old_path = write_receipt(&ws, &old).await.unwrap();
        // Pretend there's a paired body file.
        let body_path = trashed_projection_path(&ws, &old.receipt_id);
        tokio::fs::write(&body_path, b"old body").await.unwrap();

        // Fresh receipt — 1 day old.
        let mut fresh = sample_receipt("PRD-FRESH");
        fresh.receipt_id = "prd-PRD-FRESH-222-bbbb".into();
        fresh.ts =
            (Utc::now() - Duration::days(1)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let fresh_path = write_receipt(&ws, &fresh).await.unwrap();

        let removed = purge_expired(&ws, 30).await.unwrap();
        assert_eq!(removed, 1);
        assert!(!old_path.exists(), "expired receipt should be removed");
        assert!(!body_path.exists(), "paired body should be removed");
        assert!(fresh_path.exists(), "fresh receipt must survive");
    }

    #[tokio::test]
    async fn purge_on_empty_trash_returns_zero() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join(".forgeplan");
        let removed = purge_expired(&ws, 30).await.unwrap();
        assert_eq!(removed, 0);
    }

    #[tokio::test]
    async fn trash_projection_moves_file() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join(".forgeplan");
        let src_dir = tmp.path().join(".forgeplan/prds");
        tokio::fs::create_dir_all(&src_dir).await.unwrap();
        let src = src_dir.join("PRD-001-sample.md");
        tokio::fs::write(&src, b"# PRD-001\n\nHello\n")
            .await
            .unwrap();

        let target = trash_projection(&ws, "prd-PRD-001-111-aaaa", &src)
            .await
            .unwrap();
        assert!(target.exists(), "projection moved into trash");
        assert!(!src.exists(), "original is gone");
        let content = tokio::fs::read_to_string(&target).await.unwrap();
        assert!(content.contains("Hello"));
    }

    #[tokio::test]
    async fn trash_projection_missing_file_errors() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join(".forgeplan");
        let nowhere = tmp.path().join("ghost.md");
        let err = trash_projection(&ws, "prd-x-111-aaaa", &nowhere).await;
        assert!(err.is_err(), "missing file should error");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn soft_delete_refuses_symlink_during_source_inventory() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join(".forgeplan");
        std::fs::create_dir_all(ws.join("prds")).unwrap();
        let guard = crate::workspace::acquire_workspace_lock(&ws).await.unwrap();
        let foreign = tmp.path().join("foreign.md");
        let foreign_bytes = b"---\nid: PRD-901\nkind: prd\ntitle: Linked\n---\n\nForeign canonical bytes must survive.\n";
        std::fs::write(&foreign, foreign_bytes).unwrap();
        let source = ws.join("prds/PRD-901-linked.md");
        std::os::unix::fs::symlink(&foreign, &source).unwrap();
        let record = crate::db::store::ArtifactRecord {
            canonical_key: "PRD-901".into(),
            id: "PRD-901".into(),
            kind: "prd".into(),
            status: "active".into(),
            title: "Linked".into(),
            body: "Retained recovery snapshot".into(),
            ..Default::default()
        };
        let error = soft_delete_capture_with_relations(SoftDeleteCaptureRequest {
            workspace: &ws,
            guard: &guard,
            legacy_sink: None,
            record: &record,
            relations: Vec::new(),
            op: DestructiveOp::Delete,
            reason: None,
            replacement: None,
        })
        .await
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("artifact source contains a symlink"),
            "the canonical source inventory must refuse a symlink before recording deletion: {error}"
        );
        assert_eq!(std::fs::read(&foreign).unwrap(), foreign_bytes);
        assert!(
            std::fs::symlink_metadata(&source)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(
            find_latest_for(&ws, &record.id).await.unwrap().is_none(),
            "a rejected source inventory must not write a deletion receipt"
        );
    }

    #[tokio::test]
    async fn missing_canonical_delete_does_not_create_a_success_receipt() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join(".forgeplan");
        std::fs::create_dir_all(&ws).unwrap();
        let guard = crate::workspace::acquire_workspace_lock(&ws).await.unwrap();
        let record = crate::db::store::ArtifactRecord {
            canonical_key: "PRD-902".into(),
            id: "PRD-902".into(),
            kind: "prd".into(),
            title: "Missing file".into(),
            ..Default::default()
        };
        let error = soft_delete_capture_with_relations(SoftDeleteCaptureRequest {
            workspace: &ws,
            guard: &guard,
            legacy_sink: None,
            record: &record,
            relations: Vec::new(),
            op: DestructiveOp::Delete,
            reason: None,
            replacement: None,
        })
        .await
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("canonical projection for PRD-902")
        );
        assert!(
            find_latest_for(&ws, &record.id).await.unwrap().is_none(),
            "nothing was deleted, so no receipt may claim otherwise"
        );
    }

    #[test]
    fn destructive_op_round_trips_through_serde() {
        for op in [
            DestructiveOp::Delete,
            DestructiveOp::Supersede,
            DestructiveOp::Deprecate,
        ] {
            let s = serde_json::to_string(&op).unwrap();
            let back: DestructiveOp = serde_json::from_str(&s).unwrap();
            assert_eq!(op, back);
        }
    }

    #[tokio::test]
    async fn corrupted_receipt_file_does_not_break_list() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join(".forgeplan");
        let dir = trash_dir(&ws);
        tokio::fs::create_dir_all(&dir).await.unwrap();
        // Write a bogus receipt file.
        tokio::fs::write(dir.join("receipt-bogus.json"), b"this is not json")
            .await
            .unwrap();
        // And one good one.
        let good = sample_receipt("PRD-001");
        write_receipt(&ws, &good).await.unwrap();
        let listed = list_receipts(&ws).await.unwrap();
        assert_eq!(listed.len(), 1, "good receipt survives corrupt neighbour");
    }

    // ── Audit Round 3 regression tests ────────────────────────

    #[test]
    fn receipt_id_uses_32bit_prng_suffix() {
        // Audit H-1 logic: collision protection. Previous 16-bit
        // nanos-masked suffix collided at ~1/65_536. Now 32-bit PRNG.
        // Probabilistic — generate N receipts, assert all unique.
        let mut ids = std::collections::HashSet::new();
        for _ in 0..1000 {
            let id = generate_receipt_id("prd", "PRD-001");
            assert!(ids.insert(id.clone()), "duplicate receipt_id: {id}");
        }
        // Verify format: the last segment is 8 hex chars.
        let sample = generate_receipt_id("prd", "PRD-001");
        let last_segment = sample.rsplit('-').next().unwrap();
        assert_eq!(
            last_segment.len(),
            8,
            "suffix should be 8 hex chars (32-bit)"
        );
        assert!(
            last_segment.chars().all(|c| c.is_ascii_hexdigit()),
            "suffix must be hex"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn write_receipt_refuses_symlinked_trash_dir() {
        // Audit H-2 security: if .forgeplan/trash/ is a symlink to
        // somewhere outside the workspace, write_receipt must refuse
        // (otherwise the subsequent projection move redirects to the
        // symlink target).
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join(".forgeplan");
        tokio::fs::create_dir_all(&ws).await.unwrap();

        // Create a symlink from .forgeplan/trash -> outside.
        let outside = tmp.path().join("outside");
        tokio::fs::create_dir_all(&outside).await.unwrap();
        std::os::unix::fs::symlink(&outside, ws.join("trash")).unwrap();

        let receipt = sample_receipt("PRD-001");
        let err = write_receipt(&ws, &receipt).await.unwrap_err();
        assert!(
            err.to_string().contains("symlink"),
            "symlinked trash dir must be refused: {err}"
        );
    }

    #[cfg(unix)]
    async fn indexed_delete_fixture() -> (
        TempDir,
        PathBuf,
        WorkspaceLock,
        crate::db::store::LanceStore,
        crate::db::store::ArtifactRecord,
        PathBuf,
        String,
    ) {
        let tmp = TempDir::new().unwrap();
        let ws = crate::workspace::init_workspace(tmp.path(), "delete-intent").unwrap();
        let guard = crate::workspace::acquire_workspace_lock(&ws).await.unwrap();
        let initial = crate::db::store::LanceStore::init_new(&ws, &guard)
            .await
            .unwrap();
        drop(initial);
        let store = crate::db::store::LanceStore::open_for_write(&ws, &guard)
            .await
            .unwrap();
        let key = "prd-intent-k0123456789abcdef0123456789abcdef";
        let content = format!(
            "---\nid: PRD-910\nkind: prd\nslug: {key}\nstatus: active\ntitle: Intent test\ndepth: standard\n---\n\nPreserve this preimage.\n"
        );
        let artifact = crate::db::store::NewArtifact {
            canonical_key: key.into(),
            id: "PRD-910".into(),
            kind: "prd".into(),
            status: "active".into(),
            title: "Intent test".into(),
            body: content.clone(),
            depth: "standard".into(),
            ..Default::default()
        };
        store.create_artifact(&guard, &artifact).await.unwrap();
        let path = ws.join("prds").join(format!("{key}.md"));
        tokio::fs::write(&path, &content).await.unwrap();
        let record = store.get_record(&guard, key).await.unwrap().unwrap();
        (tmp, ws, guard, store, record, path, content)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn legacy_delete_records_checked_preimage_before_move() {
        let (_tmp, ws, guard, store, record, path, content) = indexed_delete_fixture().await;
        let id = soft_delete_capture_with_relations(SoftDeleteCaptureRequest {
            workspace: &ws,
            guard: &guard,
            legacy_sink: Some(&store),
            record: &record,
            relations: Vec::new(),
            op: DestructiveOp::Delete,
            reason: None,
            replacement: None,
        })
        .await
        .unwrap();
        assert!(!path.exists());
        assert_eq!(
            tokio::fs::read(trashed_projection_path(&ws, &id))
                .await
                .unwrap(),
            content.as_bytes()
        );
        let mut entries = tokio::fs::read_dir(ws.join("lance/identity-delete-intents"))
            .await
            .unwrap();
        let entry = entries.next_entry().await.unwrap().unwrap();
        let intent: serde_json::Value =
            serde_json::from_slice(&tokio::fs::read(entry.path()).await.unwrap()).unwrap();
        assert_eq!(
            intent["canonical_key"].as_str(),
            Some(record.canonical_key.as_str())
        );
        assert_eq!(intent["preimage"].as_str(), Some(content.as_str()));
        assert!(entries.next_entry().await.unwrap().is_none());
        assert!(
            !read_receipt(&receipt_path(&ws, &id))
                .await
                .unwrap()
                .consumed
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rejected_delete_intent_never_moves_original() {
        use std::os::unix::fs::symlink;
        let (tmp, ws, guard, store, record, path, content) = indexed_delete_fixture().await;
        let outside = tmp.path().join("outside-intents");
        tokio::fs::create_dir(&outside).await.unwrap();
        symlink(&outside, ws.join("lance/identity-delete-intents")).unwrap();
        let error = soft_delete_capture_with_relations(SoftDeleteCaptureRequest {
            workspace: &ws,
            guard: &guard,
            legacy_sink: Some(&store),
            record: &record,
            relations: Vec::new(),
            op: DestructiveOp::Delete,
            reason: None,
            replacement: None,
        })
        .await
        .unwrap_err();
        assert!(error.to_string().contains("identity delete intent"));
        assert_eq!(tokio::fs::read(&path).await.unwrap(), content.as_bytes());
        assert!(
            tokio::fs::read_dir(&outside)
                .await
                .unwrap()
                .next_entry()
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            find_latest_for(&ws, &record.canonical_key)
                .await
                .unwrap()
                .is_none(),
            "a refused pre-move intent must not appear in undo history"
        );
    }

    #[tokio::test]
    async fn file_first_delete_never_creates_legacy_intent() {
        let tmp = TempDir::new().unwrap();
        let ws = crate::workspace::init_workspace(tmp.path(), "file-first-delete").unwrap();
        let guard = crate::workspace::acquire_workspace_lock(&ws).await.unwrap();
        let path = ws.join("prds/historical.md");
        let text =
            "---\nid: PRD-911\nkind: prd\nstatus: active\ntitle: Historical\n---\n\nOriginal.\n";
        tokio::fs::write(&path, text).await.unwrap();
        let record = crate::db::store::ArtifactRecord {
            canonical_key: "PRD-911".into(),
            id: "PRD-911".into(),
            kind: "prd".into(),
            status: "active".into(),
            title: "Historical".into(),
            body: text.into(),
            ..Default::default()
        };
        let id = soft_delete_capture_with_relations(SoftDeleteCaptureRequest {
            workspace: &ws,
            guard: &guard,
            legacy_sink: None,
            record: &record,
            relations: Vec::new(),
            op: DestructiveOp::Delete,
            reason: None,
            replacement: None,
        })
        .await
        .unwrap();
        assert!(!path.exists());
        assert_eq!(
            tokio::fs::read(trashed_projection_path(&ws, &id))
                .await
                .unwrap(),
            text.as_bytes()
        );
        assert!(!ws.join("lance/identity-delete-intents").exists());
    }

    #[tokio::test]
    async fn delete_rejects_a_guard_from_another_workspace_before_writing() {
        let tmp = TempDir::new().unwrap();
        let other_tmp = TempDir::new().unwrap();
        let ws = crate::workspace::init_workspace(tmp.path(), "delete-target").unwrap();
        let other = crate::workspace::init_workspace(other_tmp.path(), "other-lock").unwrap();
        let guard = crate::workspace::acquire_workspace_lock(&other)
            .await
            .unwrap();
        let path = ws.join("prds/historical.md");
        let text = "---\nid: PRD-912\nkind: prd\nstatus: active\n---\n\nOriginal.\n";
        tokio::fs::write(&path, text).await.unwrap();
        let record = crate::db::store::ArtifactRecord {
            canonical_key: "PRD-912".into(),
            id: "PRD-912".into(),
            kind: "prd".into(),
            status: "active".into(),
            body: text.into(),
            ..Default::default()
        };
        assert!(
            soft_delete_capture_with_relations(SoftDeleteCaptureRequest {
                workspace: &ws,
                guard: &guard,
                legacy_sink: None,
                record: &record,
                relations: Vec::new(),
                op: DestructiveOp::Delete,
                reason: None,
                replacement: None,
            })
            .await
            .is_err()
        );
        assert_eq!(tokio::fs::read(&path).await.unwrap(), text.as_bytes());
        assert!(
            find_latest_for(&ws, &record.canonical_key)
                .await
                .unwrap()
                .is_none()
        );
        assert!(!ws.join("lance/identity-delete-intents").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn trash_projection_refuses_symlinked_source() {
        // Audit H-2 security: source projection being a symlink must
        // be refused — otherwise destructive op moves the symlink
        // target (could be user config files).
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join(".forgeplan");
        tokio::fs::create_dir_all(&ws).await.unwrap();

        // Target the symlink would point at.
        let sensitive = tmp.path().join("sensitive.txt");
        tokio::fs::write(&sensitive, b"secrets").await.unwrap();

        // Plant a symlink where the projection would be.
        let src_dir = ws.join("prds");
        tokio::fs::create_dir_all(&src_dir).await.unwrap();
        let src = src_dir.join("PRD-001-evil.md");
        std::os::unix::fs::symlink(&sensitive, &src).unwrap();

        let err = trash_projection(&ws, "prd-PRD-001-1-deadbeef", &src)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("symlink"),
            "symlinked source must be refused: {err}"
        );
        // Sensitive file must not have moved.
        assert!(sensitive.exists(), "sensitive file must not be moved");
    }
}
