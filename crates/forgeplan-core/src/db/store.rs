use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use arrow_array::{Array, Float64Array, Int32Array, RecordBatch, RecordBatchIterator, StringArray};
use arrow_schema::ArrowError;
use chrono::Utc;
use futures::StreamExt;
use lancedb::Table;
use lancedb::connection::Connection;
use lancedb::query::{ExecutableQuery, QueryBase, Select};

use crate::projection::MutationError;

use crate::artifact::canonical_key::{
    ArtifactCandidate, canonical_key_from_document, resolve_artifact,
};
use crate::artifact::store::ArtifactSummary;
use crate::changelog::ChangeLogEntry;
use crate::db::auxiliary::verify_table_manifests;
use crate::db::{convert, migrate, schema};
use crate::workspace::lock::{WorkspaceLock, WorkspaceReadPermit};

#[cfg(feature = "semantic-search")]
type RootedSemanticWork = (String, String, String, String, String);

/// A verified v5 observation, bound to the held root and captured source bytes.
#[cfg(feature = "semantic-search")]
#[derive(Debug, Clone)]
pub struct IdentitySemanticReadiness {
    root: crate::constellation::source_root::OpenedSourceRoot,
    index_identity: crate::constellation::source_root::PhysicalIdentity,
    marker: crate::db::migrate::IdentityV5Marker,
    workspace_identity: String,
    source_digest: String,
    config_digest: String,
    profile_digest: String,
    snapshot_digest: String,
    table_version: u64,
    relations_version: u64,
    evidence_version: u64,
}

#[cfg(feature = "semantic-search")]
impl IdentitySemanticReadiness {
    pub fn root(&self) -> &crate::constellation::source_root::OpenedSourceRoot {
        &self.root
    }
    pub fn workspace_identity(&self) -> &str {
        &self.workspace_identity
    }
    pub fn source_digest(&self) -> &str {
        &self.source_digest
    }
    pub fn config_digest(&self) -> &str {
        &self.config_digest
    }
    pub fn profile_digest(&self) -> &str {
        &self.profile_digest
    }
    pub fn snapshot_digest(&self) -> &str {
        &self.snapshot_digest
    }
    pub fn table_version(&self) -> u64 {
        self.table_version
    }
    pub fn relations_version(&self) -> u64 {
        self.relations_version
    }
    pub fn evidence_version(&self) -> u64 {
        self.evidence_version
    }

    /// Check a later read's captured bytes against this exact held-root proof.
    pub fn matches_capture(
        &self,
        capture: &crate::constellation::capture::CanonicalSourceCapture,
    ) -> anyhow::Result<bool> {
        if !capture.matches_root(&self.root)
            || capture.config_digest() != self.config_digest
            || self.root.persistent_identity()? != self.workspace_identity
        {
            return Ok(false);
        }
        Ok(migrate::identity_v5_source_from_capture(capture)?.source_digest == self.source_digest)
    }
}

#[cfg(feature = "semantic-search")]
async fn open_confined_identity_table(
    workspace: &Path,
    name: &str,
    backend: &Arc<crate::constellation::read_backend::ConfinedReadBackend>,
) -> anyhow::Result<Table> {
    let path = workspace.join("lance").join(format!("{name}.lance"));
    let uri = reqwest::Url::from_file_path(&path)
        .map_err(|_| anyhow::anyhow!("invalid confined identity dataset URL"))?;
    let uri = format!("file-object-store:{}", &uri.as_str()["file:".len()..]);
    let params = lancedb::table::ReadParams {
        session: Some(backend.session()),
        ..Default::default()
    };
    let native = lancedb::table::NativeTable::open_with_params(
        &uri,
        name,
        Vec::new(),
        None,
        Some(params),
        None,
        None,
        false,
        None,
    )
    .await?;
    let base: Arc<dyn lancedb::table::BaseTable> = Arc::new(native);
    Ok(Table::from(base))
}

#[cfg(feature = "semantic-search")]
fn read_confined_identity_marker(
    index: &crate::constellation::source_root::DirRead,
    stage: &crate::constellation::read_backend::ReadStage,
) -> anyhow::Result<migrate::IdentityV5Marker> {
    let file = index
        .open_file_checked(
            std::ffi::OsStr::new(migrate::IDENTITY_V5_MARKER_FILE),
            &|| stage.check(),
        )?
        .ok_or_else(|| anyhow::anyhow!("identity marker disappeared"))?;
    let before = file.metadata()?;
    let length = usize::try_from(before.len)?;
    let mut bytes = vec![0; length];
    let mut offset = 0usize;
    while offset < length {
        stage.check()?;
        let count = file.read_at(offset as u64, &mut bytes[offset..])?;
        if count == 0 {
            anyhow::bail!("identity marker changed while reading");
        }
        offset += count;
    }
    let after = file.metadata()?;
    if before.identity != after.identity
        || before.len != after.len
        || before.modified != after.modified
    {
        anyhow::bail!("identity marker changed while reading");
    }
    migrate::decode_identity_v5_marker(&bytes, Path::new(migrate::IDENTITY_V5_MARKER_FILE))?
        .ok_or_else(|| anyhow::anyhow!("identity marker is unavailable"))
}

async fn acquire_rooted_v5_owner(
    capability: &crate::constellation::facade::MaintainCapability,
    deadline: std::time::Instant,
) -> anyhow::Result<crate::constellation::publisher::RootedIndexPublisher> {
    let root = capability.opened_root()?.clone();
    let workspace = capability.workspace().to_path_buf();
    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
    if remaining.is_zero() {
        anyhow::bail!("semantic drain deadline exceeded");
    }
    let owner = tokio::task::spawn_blocking(move || {
        crate::constellation::publisher::RootedIndexPublisher::acquire(&root, &workspace, remaining)
    })
    .await??;
    if std::time::Instant::now() >= deadline {
        anyhow::bail!("semantic drain deadline exceeded");
    }
    Ok(owner)
}

async fn rooted_identity_records(db: &Connection) -> anyhow::Result<Vec<ArtifactRecord>> {
    let table = db
        .open_table(migrate::IDENTITY_V5_ARTIFACTS_TABLE)
        .execute()
        .await?;
    let batches = collect_batches(table.query().execute().await?).await?;
    let mut records = Vec::new();
    for batch in &batches {
        if batch.schema() != schema::artifacts_schema() {
            anyhow::bail!("identity-v5 artifacts schema differs from the published schema");
        }
        for row in 0..batch.num_rows() {
            records.push(
                extract_record(batch, row)
                    .ok_or_else(|| anyhow::anyhow!("identity-v5 artifact row is malformed"))?,
            );
        }
    }
    Ok(records)
}

#[cfg(feature = "semantic-search")]
fn observed_semantic_predicate(batch: &RecordBatch, row: usize, record: &ArtifactRecord) -> String {
    let quote = |value: &str| format!("'{}'", value.replace('\'', "''"));
    let mut predicate = format!(
        "canonical_key = {} AND title = {} AND body = {}",
        quote(&record.canonical_key),
        quote(&record.title),
        quote(&record.body),
    );
    for name in [
        "semantic_state",
        "semantic_input_digest",
        "semantic_profile_digest",
        "semantic_vector_digest",
        "semantic_job_id",
        "semantic_attempt_token",
    ] {
        match get_string(batch, name, row) {
            Some(value) => predicate.push_str(&format!(" AND {name} = {}", quote(&value))),
            None => predicate.push_str(&format!(" AND {name} IS NULL")),
        }
    }
    predicate
}

#[cfg(feature = "semantic-search")]
async fn claim_rooted_semantic_work(
    table: &Table,
    profile: &migrate::IdentityV5EmbeddingProvenance,
    deadline: std::time::Instant,
) -> anyhow::Result<Vec<RootedSemanticWork>> {
    let batches = collect_batches(table.query().execute().await?).await?;
    let mut work = Vec::new();
    'batches: for batch in &batches {
        for row in 0..batch.num_rows() {
            if std::time::Instant::now() >= deadline {
                anyhow::bail!("semantic drain deadline exceeded");
            }
            let record = extract_record(batch, row)
                .ok_or_else(|| anyhow::anyhow!("semantic index contains an invalid row"))?;
            let state = get_string(batch, "semantic_state", row);
            if state
                .as_deref()
                .is_some_and(|value| !["ready", "pending", "running", "failed"].contains(&value))
            {
                anyhow::bail!("unknown semantic job state for '{}'", record.canonical_key);
            }
            let text = record.embedding_text(profile.chunk_size);
            let input = migrate::identity_input_digest(&text);
            if state.as_deref() == Some("ready")
                && get_string(batch, "semantic_profile_digest", row).as_deref()
                    == Some(profile.profile_digest.as_str())
                && verify_row_local_semantic_provenance(batch, row, &record, profile).is_ok()
            {
                continue;
            }
            let job = semantic_random_token()?;
            let attempt = semantic_random_token()?;
            let updated = table
                .update()
                .only_if(observed_semantic_predicate(batch, row, &record))
                .column("semantic_input_digest", format!("'{input}'"))
                .column(
                    "semantic_profile_digest",
                    format!("'{}'", profile.profile_digest),
                )
                .column("semantic_vector_digest", "NULL")
                .column("semantic_job_id", format!("'{job}'"))
                .column("semantic_attempt_token", format!("'{attempt}'"))
                .column("semantic_state", "'running'")
                .execute()
                .await?;
            if updated.rows_updated != 1 {
                anyhow::bail!(
                    "semantic job claim changed {} rows for '{}'",
                    updated.rows_updated,
                    record.canonical_key
                );
            }
            work.push((record.canonical_key, input, job, attempt, text));
            if work.len() == 64 {
                break 'batches;
            }
        }
    }
    Ok(work)
}

#[cfg(feature = "semantic-search")]
async fn complete_rooted_semantic_work(
    table: &Table,
    profile: &migrate::IdentityV5EmbeddingProvenance,
    work: &[RootedSemanticWork],
    vectors: Vec<Vec<f32>>,
    deadline: std::time::Instant,
) -> anyhow::Result<()> {
    if vectors.len() != work.len() {
        anyhow::bail!("semantic backend returned the wrong number of vectors");
    }
    for ((key, input, job, attempt, _), vector) in work.iter().zip(vectors) {
        if std::time::Instant::now() >= deadline {
            anyhow::bail!("semantic drain deadline exceeded");
        }
        let predicate = format!(
            "canonical_key = '{}' AND semantic_input_digest = '{input}' AND semantic_profile_digest = '{}' AND semantic_job_id = '{job}' AND semantic_attempt_token = '{attempt}' AND semantic_state = 'running'",
            key.replace('\'', "''"),
            profile.profile_digest,
        );
        let literal = format!(
            "[{}]",
            vector
                .iter()
                .map(|value| format!("{value:?}"))
                .collect::<Vec<_>>()
                .join(",")
        );
        let updated = table
            .update()
            .only_if(predicate)
            .column("embedding", literal)
            .column(
                "semantic_vector_digest",
                format!("'{}'", migrate::identity_vector_digest(&vector)),
            )
            .column("semantic_state", "'ready'")
            .column("semantic_attempt_token", "NULL")
            .execute()
            .await?;
        if updated.rows_updated != 1 {
            anyhow::bail!(
                "semantic completion changed {} rows for '{key}'; stale result was not published",
                updated.rows_updated
            );
        }
    }
    Ok(())
}

/// Validate that an artifact ID is safe for use in SQL-like filters AND
/// safe to compose into filesystem paths (audit 2026-05-01 #1 — was a
/// path-traversal vector when import passed unfiltered `id` straight
/// into `format!("{id}-{slug}.md")`).
///
/// Accepts: `PREFIX-NNN` (e.g. PRD-001), `mem-slug-words` (e.g. mem-my-decision).
/// Rejects IDs containing SQL operators, quotes, semicolons, path
/// separators, or any other character outside `[A-Za-z0-9_-]`.
pub fn validate_artifact_id(id: &str) -> anyhow::Result<()> {
    if id.is_empty() {
        anyhow::bail!("Artifact ID cannot be empty");
    }
    // Allow: alphanumeric, hyphens, underscores. Must start with a letter.
    if !id.chars().next().unwrap_or(' ').is_ascii_alphabetic() {
        anyhow::bail!("Artifact ID must start with a letter: '{}'", id);
    }
    if !id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        anyhow::bail!(
            "Artifact ID contains invalid characters (allowed: a-z, A-Z, 0-9, -, _): '{}'",
            id
        );
    }
    Ok(())
}

/// Validate a *link target* — everything [`validate_artifact_id`] accepts,
/// plus a qualified cross-source reference `KEY@qualifier` (Constellation
/// stage 4: `ADR-001@src:b7d6…` or `ADR-001@<path-fragment>`).
///
/// A qualified target names an artifact that lives in a *different*
/// workspace. The relation row stores the ref verbatim in this
/// workspace's `links:` frontmatter and relations table — nothing here
/// opens, resolves, or writes the foreign workspace.
///
/// The qualifier charset is `[A-Za-z0-9._:-]`, deliberately tighter than
/// "anything after the `@`":
///
/// * `:` admits `src:` source ids, `.` `_` `-` admit path fragments like
///   `ws-b` or `forge.plan`.
/// * No whitespace, quotes, `'`/`"`, `/`, `\`, or a second `@` — the
///   stored string is later interpolated into LanceDB delete-filter
///   predicates (`target_id = '{target}'`) and rendered into YAML
///   frontmatter, so the same no-operator-no-quote discipline as
///   [`validate_artifact_id`] applies.
///
/// The *key* half stays under the strict artifact-id rule — qualified
/// refs name a real artifact on the far side, not an arbitrary string.
pub fn validate_link_target(id: &str) -> anyhow::Result<()> {
    if validate_artifact_id(id).is_ok() {
        return Ok(());
    }
    if let Some((key, qualifier)) = id.split_once('@')
        && validate_artifact_id(key).is_ok()
        && !qualifier.is_empty()
        && qualifier
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'))
    {
        return Ok(());
    }
    anyhow::bail!(
        "Link target is neither a valid artifact ID nor a qualified 'KEY@qualifier' \
         reference (qualifier allowed: a-z, A-Z, 0-9, ., _, :, -): '{id}'"
    )
}

/// Storage-layer filter for listing artifacts by kind/status.
///
/// Semantically distinct from the composable query DSL in
/// `crate::search::filter::ArtifactFilter` — this struct is a flat,
/// SQL-translatable predicate used by the LanceDB store. Sprint 13.3 H1
/// renamed it from `ArtifactFilter` to resolve a name collision with the
/// query DSL introduced in Sprint 13.2 (PRD-039).
#[derive(Debug, Default)]
pub struct ListFilter {
    pub kind: Option<String>,
    pub status: Option<String>,
}

/// Deprecated alias kept for source compatibility. New code should use
/// [`ListFilter`] for storage-layer queries or
/// [`crate::search::filter::ArtifactFilter`] for the composable DSL.
#[allow(dead_code)]
pub type ArtifactFilter = ListFilter;

/// The canonical key a row is stored under.
///
/// ADR-030: a document's key is the slug its frontmatter declares when that
/// slug is valid, and its display id when it declares none. A caller that
/// already knows the key passes it; a caller that does not gets the rule
/// applied to the document the row carries.
///
/// The result is never empty: a row without a key cannot be addressed, so an
/// absent key falls back to the display id rather than to "".
pub fn canonical_key_of(canonical_key: &str, display_id: &str, document: &str) -> String {
    let prepared = canonical_key.trim();
    if !prepared.is_empty() {
        return prepared.to_string();
    }
    let derived = canonical_key_from_document(display_id, document);
    if derived.is_empty() {
        display_id.to_string()
    } else {
        derived
    }
}

/// Minimal artifact data for creation.
#[derive(Debug, Default)]
pub struct NewArtifact {
    pub id: String,
    /// The canonical key — the document's permanent identity (ADR-030).
    ///
    /// The `id` field stays the *display* id (`PRD-074`): a human-facing
    /// alias that may repeat inside a workspace and across projects. This
    /// field is the identity a row is keyed by and a reference resolves to.
    ///
    /// Schema v5 stores the key in its own `canonical_key` column, and that
    /// column is the merge key of every upsert. A caller that leaves the
    /// field empty gets the ADR-030 rule applied to `body` — see
    /// [`canonical_key_of`].
    pub canonical_key: String,
    pub kind: String,
    pub status: String,
    pub title: String,
    pub body: String,
    pub depth: String,
    pub author: Option<String>,
    pub parent_epic: Option<String>,
    pub valid_until: Option<String>,
    /// Free-form tags — "key=value" pairs (e.g. "source=code") or bare keys
    /// (e.g. "legacy"). PRD-035 FR-001. Defaults to empty.
    pub tags: Vec<String>,
}

/// Full artifact record from LanceDB — includes body and all metadata.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct ArtifactRecord {
    pub id: String,
    /// The canonical key — the document's permanent identity (ADR-030).
    ///
    /// `id` remains the display id (`PRD-074`): an alias that may repeat.
    /// This is the key a row is identified by and a reference resolves to.
    ///
    /// `#[serde(default)]` so an export bundle written before the key
    /// existed still loads. An absent field means "this payload predates the
    /// key" — it never means "mint a new one" (SPEC-009: the absence of the
    /// field does not mean create a new key). The import path derives the key
    /// from the saved document instead.
    #[serde(default)]
    pub canonical_key: String,
    pub kind: String,
    pub status: String,
    pub title: String,
    pub body: String,
    pub depth: String,
    pub author: Option<String>,
    pub parent_epic: Option<String>,
    pub r_eff_score: f64,
    pub valid_until: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    /// Free-form tags. Defaults to empty (legacy artifacts / NULL column).
    #[serde(default)]
    pub tags: Vec<String>,
    /// Body content hash (PRD-043 integrity). Preserved across full-row
    /// rewrites such as `replace_record` so tag mutations don't drop it.
    #[serde(default)]
    pub body_hash: Option<String>,
    /// Pre-computed embedding vector. Preserved across full-row rewrites
    /// (Sprint 13.3 C2 fix) so tag mutations don't null semantic search.
    #[serde(default, skip_serializing)]
    pub embedding: Option<Vec<f32>>,
}

/// One source reconciliation change, keyed by the stable identity rather than
/// by a display id that may be shared or change over time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdentityV5ReconcileChange {
    pub canonical_key: String,
    pub display_id: String,
    pub action: &'static str,
}

#[cfg(test)]
#[derive(Default)]
struct IdentityReconcileBoundaryHook {
    reached: tokio::sync::Notify,
    resume: tokio::sync::Notify,
}

#[cfg(test)]
static IDENTITY_RECONCILE_BOUNDARY_HOOKS: std::sync::LazyLock<
    std::sync::Mutex<BTreeMap<PathBuf, Arc<IdentityReconcileBoundaryHook>>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(BTreeMap::new()));

#[cfg(test)]
async fn wait_at_identity_reconcile_test_boundary(workspace: &Path) {
    let hook = IDENTITY_RECONCILE_BOUNDARY_HOOKS
        .lock()
        .unwrap()
        .get(workspace)
        .cloned();
    if let Some(hook) = hook {
        hook.reached.notify_one();
        hook.resume.notified().await;
    }
}

fn identity_v5_reconcile_changes(
    before: Vec<ArtifactRecord>,
    after: Vec<ArtifactRecord>,
) -> anyhow::Result<Vec<IdentityV5ReconcileChange>> {
    let index = |records: Vec<ArtifactRecord>| -> anyhow::Result<BTreeMap<String, ArtifactRecord>> {
        let mut indexed = BTreeMap::new();
        for record in records {
            if record.canonical_key.is_empty()
                || indexed
                    .insert(record.canonical_key.clone(), record)
                    .is_some()
            {
                anyhow::bail!("identity-v5 reconciliation returned duplicate or empty keys");
            }
        }
        Ok(indexed)
    };
    let before = index(before)?;
    let after = index(after)?;
    let keys: std::collections::BTreeSet<_> = before.keys().chain(after.keys()).cloned().collect();
    let mut changes = Vec::new();
    for canonical_key in keys {
        match (before.get(&canonical_key), after.get(&canonical_key)) {
            (None, Some(record)) => changes.push(IdentityV5ReconcileChange {
                canonical_key,
                display_id: record.id.clone(),
                action: "create",
            }),
            (Some(record), None) => changes.push(IdentityV5ReconcileChange {
                canonical_key,
                display_id: record.id.clone(),
                action: "delete",
            }),
            (Some(old), Some(new))
                if old.id != new.id
                    || old.kind != new.kind
                    || old.status != new.status
                    || old.title != new.title
                    || old.body.trim() != new.body.trim() =>
            {
                changes.push(IdentityV5ReconcileChange {
                    canonical_key,
                    display_id: new.id.clone(),
                    action: "update",
                });
            }
            _ => {}
        }
    }
    Ok(changes)
}

/// Vector search result: an artifact record paired with its distance from the query.
///
/// `distance` is the raw value from LanceDB (L2 or cosine distance).
/// For cosine distance: 0.0 = identical, 2.0 = opposite.
/// Convert to similarity via `similarity()` method.
#[derive(Debug, Clone)]
pub struct VectorSearchHit {
    pub record: ArtifactRecord,
    pub distance: f64,
}

impl VectorSearchHit {
    /// Convert cosine distance to similarity score in [0.0, 1.0].
    ///
    /// cosine_distance ∈ [0, 2], similarity = 1.0 - distance/2.0
    pub fn similarity(&self) -> f64 {
        (1.0 - self.distance / 2.0).clamp(0.0, 1.0)
    }
}

#[cfg(any(test, all(feature = "test-helpers", debug_assertions)))]
type SemanticTestBackend = Arc<dyn Fn(&str) -> anyhow::Result<Vec<f32>> + Send + Sync>;

#[cfg(any(test, all(feature = "test-helpers", debug_assertions)))]
fn semantic_test_backends()
-> &'static std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, SemanticTestBackend>> {
    static BACKENDS: std::sync::LazyLock<
        std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, SemanticTestBackend>>,
    > = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    &BACKENDS
}

/// Removes the workspace-specific test backend when dropped.
#[cfg(any(test, all(feature = "test-helpers", debug_assertions)))]
pub struct SemanticTestBackendGuard {
    workspace: std::path::PathBuf,
    backend: SemanticTestBackend,
}

#[cfg(any(test, all(feature = "test-helpers", debug_assertions)))]
impl Drop for SemanticTestBackendGuard {
    fn drop(&mut self) {
        if let Ok(mut backends) = semantic_test_backends().lock()
            && backends
                .get(&self.workspace)
                .is_some_and(|backend| Arc::ptr_eq(backend, &self.backend))
        {
            backends.remove(&self.workspace);
        }
    }
}

/// Install an in-process backend only for a test workspace and its guard's lifetime.
#[cfg(any(test, all(feature = "test-helpers", debug_assertions)))]
pub fn install_semantic_backend_for_test(
    workspace: &Path,
    embed: SemanticTestBackend,
) -> anyhow::Result<SemanticTestBackendGuard> {
    let workspace = workspace.canonicalize()?;
    let mut backends = semantic_test_backends()
        .lock()
        .map_err(|_| anyhow::anyhow!("semantic test backend registry is poisoned"))?;
    if backends.contains_key(&workspace) {
        anyhow::bail!("a semantic test backend is already installed for this workspace");
    }
    backends.insert(workspace.clone(), embed.clone());
    Ok(SemanticTestBackendGuard {
        workspace,
        backend: embed,
    })
}

#[cfg(any(test, all(feature = "test-helpers", debug_assertions)))]
pub(crate) fn semantic_backend_for_test(
    workspace: &Path,
) -> anyhow::Result<Option<SemanticTestBackend>> {
    let workspace = workspace.canonicalize()?;
    Ok(semantic_test_backends()
        .lock()
        .map_err(|_| anyhow::anyhow!("semantic test backend registry is poisoned"))?
        .get(&workspace)
        .cloned())
}

/// Private fixture grant plus an optional workspace-scoped deterministic backend.
#[cfg(test)]
pub(crate) struct TestSemanticGrant {
    pub(crate) authorized: crate::constellation::authority::AuthorizedWorkspace,
    _parent: tempfile::TempDir,
    #[cfg(feature = "semantic-search")]
    _backend: Option<SemanticTestBackendGuard>,
}

#[cfg(test)]
pub(crate) async fn semantic_test_grant(workspace: &Path) -> anyhow::Result<TestSemanticGrant> {
    use crate::constellation::{
        authority::{Operation, grant_semantic_setup, load_grant},
        capture::{
            CaptureBudget, CaptureLimits, CaptureRequest, capture_canonical_census_at_with_budget,
        },
        facade::MaintainCapability,
        source_root::OpenedSourceRoot,
    };
    let workspace = workspace.canonicalize()?;
    #[cfg(feature = "semantic-search")]
    let backend = {
        let mut config = crate::workspace::load_config(&workspace)?;
        if config.embedding.is_none() {
            config.embedding = Some(crate::config::types::EmbeddingConfig {
                model: "forgeplan-test".into(),
                ..Default::default()
            });
            std::fs::write(
                workspace.join("config.yaml"),
                serde_yaml::to_string(&config)?,
            )?;
        }
        if config
            .embedding
            .as_ref()
            .is_some_and(|value| value.model == "forgeplan-test")
            && semantic_backend_for_test(&workspace)?.is_none()
        {
            Some(install_semantic_backend_for_test(
                &workspace,
                Arc::new(|_| Ok(vec![0.5; schema::EMBEDDING_DIM as usize])),
            )?)
        } else {
            None
        }
    };
    // The grant store verifies the parent itself, not just its private children.
    #[cfg(unix)]
    let parent = tempfile::Builder::new()
        .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700))
        .tempdir()?;
    #[cfg(not(unix))]
    let parent = tempfile::tempdir()?;
    let mut budget = CaptureBudget::default();
    let root = OpenedSourceRoot::open_registered(&workspace, &mut budget)?;
    let capture = capture_canonical_census_at_with_budget(
        &CaptureRequest::new(&workspace),
        CaptureLimits::default(),
        &mut budget,
        &root,
    )
    .await?;
    let capability = MaintainCapability::from_opened_root(workspace, root)?;
    grant_semantic_setup(parent.path(), &capability, &capture)?;
    let authorized = load_grant(
        parent.path(),
        capability,
        &capture,
        Operation::CachedMaintenance,
    )?;
    Ok(TestSemanticGrant {
        authorized,
        _parent: parent,
        #[cfg(feature = "semantic-search")]
        _backend: backend,
    })
}

#[cfg(test)]
pub(crate) async fn test_reconcile_legacy_repair(workspace: &Path, id: &str) -> anyhow::Result<()> {
    use crate::constellation::{
        capture::CaptureBudget, facade::MaintainCapability, source_root::OpenedSourceRoot,
    };
    let workspace = workspace.canonicalize()?;
    let deadline = std::time::Instant::now() + Duration::from_secs(120);
    let semantic = crate::workspace::load_config(&workspace)
        .ok()
        .and_then(|config| config.embedding)
        .is_some_and(|embedding| {
            embedding.model != "forgeplan-test"
                || semantic_backend_for_test(&workspace)
                    .ok()
                    .flatten()
                    .is_some()
        });
    if semantic {
        let fixture = semantic_test_grant(&workspace).await?;
        LanceStore::reconcile_legacy_repair(
            fixture.authorized.maintenance_capability(),
            id,
            Some(&fixture.authorized),
            deadline,
        )
        .await
    } else {
        let root =
            OpenedSourceRoot::open_registered(&workspace, &mut CaptureBudget::until(deadline))?;
        let capability = MaintainCapability::from_opened_root(&workspace, root)?;
        LanceStore::reconcile_legacy_repair(&capability, id, None, deadline).await
    }
}

/// Exercise the real automatic drain, or its root-bound structural phase in a
/// build without an inference engine.
#[cfg(test)]
pub(crate) async fn test_v5_automatic_reconcile(workspace: &Path) -> anyhow::Result<()> {
    let fixture = semantic_test_grant(workspace).await?;
    let deadline = std::time::Instant::now() + Duration::from_secs(120);
    #[cfg(feature = "semantic-search")]
    {
        LanceStore::drain_identity_semantic_backlog(&fixture.authorized, deadline).await
    }
    #[cfg(not(feature = "semantic-search"))]
    {
        let authorized = &fixture.authorized;
        let capability = authorized.maintenance_capability();
        let root = capability.opened_root()?;
        let control = crate::constellation::runtime::DrainControl::never();
        loop {
            let owner = acquire_rooted_v5_owner(capability, deadline).await?;
            let guard =
                crate::workspace::lock::acquire_rooted_workspace_lock(&owner, deadline).await?;
            let index = guard.index_dir()?;
            if let Some(transaction) = migrate::pending_legacy_semantic_rebuild_rooted(&index)? {
                migrate::resume_legacy_semantic_rebuild_rooted(
                    capability,
                    Some(authorized),
                    &owner,
                    &guard,
                    &transaction,
                    deadline,
                    &control,
                )
                .await?;
                continue;
            }
            let (_, source) = migrate::capture_identity_v5_source_rooted(
                root,
                capability.workspace(),
                &mut crate::constellation::capture::CaptureBudget::until(deadline),
            )
            .await?;
            let marker = migrate::read_identity_v5_marker_rooted(&index)?
                .ok_or_else(|| anyhow::anyhow!("identity-v5 readiness is missing"))?;
            let writer = owner.open_legacy_writer(&guard).await?;
            let needs = migrate::identity_source_reconcile_needed_captured(
                writer.connection(&guard)?,
                &source,
                &marker,
                migrate::has_identity_delete_intents_rooted(&index, capability.workspace())?,
            )
            .await?;
            drop(writer);
            if !needs {
                return Ok(());
            }
            let transaction = migrate::prepare_legacy_semantic_rebuild_rooted(
                capability,
                Some(authorized),
                &owner,
                &guard,
                migrate::RootedReconcileMode::Automatic,
                deadline,
                &control,
            )
            .await?;
            if !migrate::resume_legacy_semantic_rebuild_rooted(
                capability,
                Some(authorized),
                &owner,
                &guard,
                &transaction,
                deadline,
                &control,
            )
            .await?
            {
                anyhow::bail!("automatic source rebuild was discarded before publication");
            }
        }
    }
}

#[cfg(test)]
pub(crate) async fn test_v5_explicit_reconcile(
    workspace: &Path,
) -> anyhow::Result<Vec<IdentityV5ReconcileChange>> {
    let fixture = semantic_test_grant(workspace).await?;
    let capability = fixture.authorized.maintenance_capability();
    LanceStore::reconcile_identity_v5_source(
        capability,
        Some(&fixture.authorized),
        std::time::Instant::now() + Duration::from_secs(120),
    )
    .await
}

#[cfg(test)]
fn verify_identity_vector_provenance(
    record: &ArtifactRecord,
    profile: &migrate::IdentityV5EmbeddingProvenance,
) -> anyhow::Result<()> {
    if profile.profile_digest != migrate::identity_profile_digest(profile) {
        anyhow::bail!("semantic profile fingerprint is inconsistent");
    }
    let vector = record
        .embedding
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("semantic result has no vector"))?;
    if vector.len() != profile.dimension
        || vector.iter().any(|value| !value.is_finite())
        || !vector.iter().any(|value| *value != 0.0)
    {
        anyhow::bail!("semantic result vector has invalid dimension or values");
    }
    let input_digest = migrate::identity_input_digest(&record.embedding_text(profile.chunk_size));
    if profile.input_digests.get(&record.canonical_key) != Some(&input_digest)
        || profile.vector_digests.get(&record.canonical_key)
            != Some(&migrate::identity_vector_digest(vector))
    {
        anyhow::bail!(
            "semantic result '{}' does not match its pinned input and vector provenance",
            record.canonical_key
        );
    }
    Ok(())
}

#[cfg(feature = "semantic-search")]
pub(crate) fn verify_row_local_semantic_provenance(
    batch: &RecordBatch,
    row: usize,
    record: &ArtifactRecord,
    profile: &migrate::IdentityV5EmbeddingProvenance,
) -> anyhow::Result<()> {
    if get_string(batch, "semantic_state", row).as_deref() != Some("ready") {
        anyhow::bail!(
            "semantic embedding for '{}' is pending recomputation",
            record.canonical_key
        );
    }
    let vector = record.embedding.as_ref().ok_or_else(|| {
        anyhow::anyhow!(
            "ready semantic row '{}' has no vector",
            record.canonical_key
        )
    })?;
    if profile.profile_digest != migrate::identity_profile_digest(profile)
        || vector.len() != profile.dimension
        || vector.iter().any(|value| !value.is_finite())
        || !vector.iter().any(|value| *value != 0.0)
        || get_string(batch, "semantic_profile_digest", row).as_deref()
            != Some(profile.profile_digest.as_str())
        || get_string(batch, "semantic_input_digest", row).as_deref()
            != Some(
                migrate::identity_input_digest(&record.embedding_text(profile.chunk_size)).as_str(),
            )
        || get_string(batch, "semantic_vector_digest", row).as_deref()
            != Some(migrate::identity_vector_digest(vector).as_str())
    {
        anyhow::bail!(
            "semantic row '{}' does not match its pinned input and vector provenance",
            record.canonical_key
        );
    }
    Ok(())
}

// Match projection's body comparison: line endings and the renderer's one
// trailing newline are not source drift.
#[cfg(feature = "semantic-search")]
fn semantic_canonical_body(body: &str) -> std::borrow::Cow<'_, str> {
    if body.contains("\r\n") {
        let mut normalized = body.replace("\r\n", "\n");
        if normalized.ends_with('\n') {
            normalized.pop();
        }
        std::borrow::Cow::Owned(normalized)
    } else {
        std::borrow::Cow::Borrowed(body.strip_suffix('\n').unwrap_or(body))
    }
}

#[cfg(feature = "semantic-search")]
fn semantic_random_token() -> anyhow::Result<String> {
    use rand::TryRngCore;
    use std::fmt::Write;
    let mut bytes = [0u8; 16];
    rand::rngs::OsRng
        .try_fill_bytes(&mut bytes)
        .map_err(|error| anyhow::anyhow!("cannot create semantic job token: {error}"))?;
    let mut token = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(&mut token, "{byte:02x}")?;
    }
    Ok(token)
}

impl ArtifactRecord {
    /// Build the text used for embedding: title + first `chunk_size` chars of body.
    ///
    /// ID is excluded — it has no semantic meaning and pollutes the vector space.
    /// Default chunk_size=2000 captures Problem/Goals/FR sections.
    /// Configurable via `embedding.chunk_size` in config.yaml.
    pub fn embedding_text(&self, chunk_size: usize) -> String {
        let body_preview: String = self.body.chars().take(chunk_size).collect();
        format!("{} {}", self.title, body_preview)
    }

    /// Convert to a lightweight ArtifactSummary (drops body and most metadata).
    pub fn to_summary(&self) -> ArtifactSummary {
        ArtifactSummary {
            canonical_key: self.canonical_key.clone(),
            id: self.id.clone(),
            title: self.title.clone(),
            kind: self.kind.clone(),
            status: self.status.clone(),
        }
    }

    /// Reconstruct YAML frontmatter fields as a BTreeMap for serialization.
    ///
    /// ADR-030: `id` stays the display alias and `slug` carries the
    /// canonical key — the identity a reference resolves to. The two are
    /// distinct on purpose: the alias may repeat, the key may not.
    ///
    /// The terms are the ones the rest of the codebase uses:
    /// [`crate::artifact::frontmatter::slug_from_frontmatter`] reads the
    /// `slug` field as the canonical key, and
    /// [`crate::artifact::canonical_key::canonical_key_from_document`]
    /// derives the same key from a document that declares it. A round trip
    /// through [`crate::artifact::frontmatter::render_frontmatter`] and
    /// back therefore hands the same key over — it never rewrites it.
    ///
    /// This map is a reconstruction for validation and comparison; it is
    /// never rendered into a Markdown file, so no document is rewritten by
    /// it.
    pub fn frontmatter_map(&self) -> BTreeMap<String, serde_yaml::Value> {
        use serde_yaml::Value;

        let mut map = BTreeMap::new();
        map.insert("id".to_string(), Value::String(self.id.clone()));
        map.insert(
            "slug".to_string(),
            Value::String(canonical_key_of(&self.canonical_key, &self.id, &self.body)),
        );
        map.insert("kind".to_string(), Value::String(self.kind.clone()));
        map.insert("status".to_string(), Value::String(self.status.clone()));
        map.insert("title".to_string(), Value::String(self.title.clone()));
        map.insert("depth".to_string(), Value::String(self.depth.clone()));
        if let Some(ref author) = self.author {
            map.insert("author".to_string(), Value::String(author.clone()));
        }
        if let Some(ref parent) = self.parent_epic {
            map.insert("parent_epic".to_string(), Value::String(parent.clone()));
        }
        map.insert(
            "r_eff_score".to_string(),
            Value::Number(serde_yaml::Number::from(self.r_eff_score)),
        );
        if let Some(ref vu) = self.valid_until {
            map.insert("valid_until".to_string(), Value::String(vu.clone()));
        }
        map.insert(
            "created_at".to_string(),
            Value::String(self.created_at.clone()),
        );
        map.insert(
            "updated_at".to_string(),
            Value::String(self.updated_at.clone()),
        );
        if !self.tags.is_empty() {
            map.insert(
                "tags".to_string(),
                Value::Sequence(self.tags.iter().map(|t| Value::String(t.clone())).collect()),
            );
        }
        map
    }
}

/// #446 — [`ArtifactRecord::frontmatter_map`] plus the artifact's real
/// outgoing edges merged in as a `links` sequence.
///
/// Extracted from [`LanceStore::frontmatter_map_with_links`] so the
/// constellation read path ([`crate::constellation::workspace_read`]) builds
/// the SAME map from its captured edges. Two builders here would be two
/// answers to "what does validation see", and `body-links-drift` would fire on
/// one layout and not the other.
///
/// `relations` is the edge list the caller's own read source observed —
/// `LanceStore::get_relations` on a legacy layout, `WorkspaceRead::get_relations`
/// on a migrated one. An empty list yields the link-less map, which is the
/// documented degrade-not-refuse behaviour.
pub fn frontmatter_map_with_links_from(
    record: &ArtifactRecord,
    relations: &[(String, String)],
) -> BTreeMap<String, serde_yaml::Value> {
    use serde_yaml::{Mapping, Value};

    let mut map = record.frontmatter_map();
    // The document's own frontmatter is the source of truth for what it
    // declares. Its `links` are written in the ids a reader knows, while the
    // relations table holds the same edges under canonical keys — comparing
    // one against the other reported a drift that does not exist. The
    // declaration wins; the table is the fallback for a record whose body
    // carries no frontmatter at all.
    if let Ok((body_fm, _)) = crate::artifact::frontmatter::parse_frontmatter(&record.body)
        && let Some(links) = body_fm.get("links")
    {
        map.insert("links".to_string(), links.clone());
        return map;
    }
    if relations.is_empty() {
        return map;
    }
    let seq: Vec<Value> = relations
        .iter()
        .map(|(target, relation)| {
            let mut entry = Mapping::new();
            entry.insert(
                Value::String("target".into()),
                Value::String(target.clone()),
            );
            entry.insert(
                Value::String("relation".into()),
                Value::String(relation.clone()),
            );
            Value::Mapping(entry)
        })
        .collect();
    map.insert("links".to_string(), Value::Sequence(seq));
    map
}

/// Fingerprint of the exact text that feeds the embedding: title, then body.
///
/// Title is included deliberately. `ArtifactRecord::embedding_text` embeds
/// title + body, so a title-only edit changes the vector's meaning and must
/// invalidate it; hashing the body alone would call that "unchanged".
///
/// Used by `forgeplan embed` to skip records whose content has not moved since
/// their vector was computed (PROB-093). Before that, [`compute_body_hash`]
/// existed but was called from nowhere, so the `body_hash` column stayed null
/// and there was nothing to compare against — which is why `embed` had to
/// recompute all 400+ records to index one new artifact.
pub fn compute_content_hash(title: &str, body: &str) -> String {
    compute_body_hash(&format!("{title}\n{body}"))
}

/// Compute a simple fingerprint hash for artifact body content.
///
/// Uses a lightweight approach (length + byte sum) to avoid adding sha2 dependency.
/// Sufficient for change detection across artifact versions.
pub fn compute_body_hash(body: &str) -> String {
    let bytes = body.as_bytes();
    let len = bytes.len();
    // Simple hash: sum of bytes with position weighting
    let hash: u64 = bytes.iter().enumerate().fold(0u64, |acc, (i, &b)| {
        acc.wrapping_add((b as u64).wrapping_mul(i as u64 + 1))
    });
    format!("{:016x}-{:08x}", hash, len)
}

/// FPF knowledge base chunk.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct FpfChunk {
    pub id: String,
    pub section_id: String,
    pub parent_section: Option<String>,
    pub title: String,
    pub body: String,
    pub line_count: i32,
    pub file_path: String,
    pub created_at: String,
}

/// FPF chunk summary (without body for listing).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct FpfChunkSummary {
    pub section_id: String,
    pub title: String,
    pub line_count: i32,
}

/// Detect whether an `anyhow::Error` chain looks like a stale-manifest /
/// missing-fragment error from LanceDB. Used by `with_retry_on_stale` to
/// decide whether a transparent `checkout_latest` refresh + single retry is
/// worth attempting before propagating.
///
/// # Why a string-match heuristic
///
/// PROB-074: when the MCP server holds an open `LanceStore` whose `Table`
/// handles pin a manifest at process start, an external `forgeplan reindex`
/// (which rewrites the `.lance/data/*.lance` fragments under new UUIDs)
/// leaves the in-memory manifest pointing at fragments that no longer
/// exist. The next read raises a `lance_core::Error::NotFound { uri,
/// location }` whose `Display` template is:
///
/// ```text
/// Not found: /abs/path/.forgeplan/lance/<table>.lance/data/<uuid>.lance, <location>
/// ```
///
/// That error is wrapped by `lancedb::Error::Lance { source }` (whose
/// Display prepends `lance error: `) and may then be wrapped one or more
/// times by `anyhow::Context::context(...)` calls along the read path.
///
/// **Ideally** we would downcast each cause to `lance_core::Error` and
/// pattern-match on the `NotFound` variant. We do **not** do that here
/// because `lance_core` is a transitive dependency of `lancedb` rather
/// than a direct one — pinning it as a direct dep risks a version-skew
/// drift between `lancedb 0.27.x`'s expected `lance-core` and ours.
/// Instead we walk the chain and string-match on the Display text. The
/// match is anchored tightly on two LanceDB-internal path markers
/// (`.lance/data/` for fragments, `.lance/_versions/` for manifests) so
/// unrelated `NotFound` errors elsewhere in the codebase do not
/// trigger a refresh.
///
/// # Conservative by design
///
/// False negatives (missing a real stale case) → user sees the raw
/// error and can manually restart the daemon; recoverable.
/// False positives (treating a non-stale error as stale) → we make one
/// extra `checkout_latest` call (a no-op when the manifest is current)
/// and retry once; the underlying error reproduces and is propagated.
/// Both failure modes are safe; the cost of a wrong call is one round
/// of disk reads, not data corruption.
fn is_stale_manifest_error(e: &anyhow::Error) -> bool {
    // ─── Pass 1 (PROB-075 F-4): defence-in-depth typed downcast. ───
    //
    // The error chain commonly contains a `lancedb::Error::Lance { source }`
    // wrapper whose `source` is a `lance_core::Error::NotFound`. Without
    // adding `lance-core` as a direct workspace dep (which would couple us
    // to lance's major-version cadence — see PROB-049 H-1 docstring), we
    // cannot pattern-match the inner variant. What we CAN do is detect the
    // outer `lancedb::Error::Lance` shape and inspect its `Display` for
    // the `Not found:` prefix produced by lance-core. This is one layer
    // tighter than the bare-string heuristic (Pass 2 below): it rejects
    // any `Not found:` mention that does NOT originate from a lance error
    // (e.g. artifact-body content echoing the marker — finding F-4).
    //
    // When the downcast succeeds AND the lance source's Display starts
    // with `Not found:`, we trust the typed signal and return early. The
    // path-marker check is retained inside the typed branch as a final
    // anchor — `lance_core` could in principle raise `Not found:` for
    // non-fragment URIs (e.g. a missing namespace), but anchoring on the
    // LanceDB-internal directory layout keeps the recovery path tight.
    for cause in e.chain() {
        // Combined pattern: downcast to lancedb::Error AND match the
        // `Lance { source }` variant in one step. Collapses the nested
        // `if let` chain that clippy's `collapsible_if` / `collapsible_match`
        // lints flag (enforced under -D warnings since Rust 1.91).
        if let Some(lancedb::Error::Lance { source }) = cause.downcast_ref::<lancedb::Error>() {
            let text = source.to_string();
            if text.starts_with("Not found:")
                && (text.contains(".lance/data/") || text.contains(".lance/_versions"))
            {
                return true;
            }
            // Even with the typed match, if the Display does not look
            // like a fragment NotFound it's not a stale-manifest event;
            // fall through to Pass 2 (the bare string heuristic) for
            // defence-in-depth against unexpected wrapping shapes.
        }
    }

    // ─── Pass 2 (legacy fallback): bare string match. ───
    //
    // Retained as defence-in-depth in case (a) a future lancedb release
    // wraps the lance error in a different outer variant, (b) `anyhow`
    // upstream of the call site flattens the typed chain via
    // `anyhow!("{e}")` (which loses the downcast target — Pass 1 sees no
    // typed cause), or (c) lance-core itself routes the NotFound through
    // a different transport (e.g. object_store path errors). The match
    // is anchored tightly on two LanceDB-internal path markers
    // (`.lance/data/` for fragments, `.lance/_versions/` for manifests)
    // so unrelated `Not found:` text in artifact body content does not
    // trigger a false-positive refresh.
    for cause in e.chain() {
        let text = cause.to_string();
        if text.starts_with("Not found:")
            && (text.contains(".lance/data/") || text.contains(".lance/_versions"))
        {
            return true;
        }
    }
    false
}

/// User-facing hint emitted on PROB-074 recovery failure. Kept as a
/// module-level constant so MCP-side detection (`safe_mcp_error`) can
/// match on the exact suffix to avoid double-appending the same hint
/// (e.g. when the same error flows through multiple sanitiser layers).
pub const STALE_LANCE_HANDLE_HINT: &str =
    "Fix: restart MCP server or run `forgeplan reindex` to refresh handles";

/// Total `op()` invocations the stale-manifest retry loop will make in
/// the worst case — initial attempt + N-1 retries (PROB-075 F-2).
///
/// Bounded budget closes the audit finding F-2 (retry loop ran exactly
/// once with no backoff, so two stale events back-to-back propagated the
/// raw second error to the agent). With three attempts and 100/250ms
/// backoff (see [`RETRY_BACKOFF_MS`]) the worst-case latency cap is
/// ~350ms — enough to ride out the typical `forgeplan reindex` window
/// without blocking the MCP tool call indefinitely.
const RETRY_ATTEMPTS: usize = 3;

/// Backoff schedule for the stale-manifest retry loop (PROB-075 F-2).
///
/// Each entry is the sleep before the corresponding retry. The first
/// entry applies before retry #1 (after initial attempt #0 fails), the
/// second entry applies before retry #2, etc. Length MUST equal
/// `RETRY_ATTEMPTS - 1` since the initial attempt has no preceding sleep.
///
/// Schedule rationale: 100ms covers the common case of an in-flight
/// reindex finishing a manifest rewrite; 250ms covers slower disks /
/// macOS fsync latency. Total worst-case wait = 350ms (attempt 0: no sleep;
/// attempt 1: 100ms; attempt 2: 250ms; capped by `RETRY_ATTEMPTS = 3`).
const RETRY_BACKOFF_MS: &[u64] = &[100, 250];
/// Compile-time assertion: array length MUST equal `RETRY_ATTEMPTS - 1`.
/// Changing `RETRY_ATTEMPTS` without updating `RETRY_BACKOFF_MS` is a
/// compile error rather than a runtime out-of-bounds index.
const _: () = assert!(RETRY_BACKOFF_MS.len() == RETRY_ATTEMPTS - 1);

/// Minimum gap (ms) between consecutive `refresh()` calls in the retry
/// loop, per PROB-075 F-3.
///
/// Under steady reindex churn (manifest rewritten every ~200ms) a naive
/// "refresh-per-stale" policy would amplify to ~750 refreshes/min on
/// the worst-case MCP traffic profile. Capping refreshes at one per
/// 250ms means at most ~240 refreshes/min — still bounded, and the
/// retry-budget loop ([`RETRY_ATTEMPTS`]) caps total retries per call.
///
/// The rate-limit lives in the retry-loop policy (see
/// [`LanceStore::with_retry_on_stale`]), NOT inside `refresh()` itself,
/// so `refresh()` remains a "force refresh" primitive that callers can
/// invoke unconditionally during test setup / explicit operator action.
const REFRESH_DEBOUNCE_MS: i64 = 250;

/// Canonicalize a tag: trim → lowercase → spaces to hyphens → keep only
/// alphanumeric, hyphens, underscores, equals, dots. Empty result filtered out.
///
/// Examples: `"UPPER-case"` → `"upper-case"`, `"test tag with spaces"` → `"test-tag-with-spaces"`,
/// `"layer=auth"` → `"layer=auth"`.
fn canonicalize_tag(raw: &str) -> String {
    raw.trim()
        .to_lowercase()
        .replace(' ', "-")
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '-' || *c == '_' || *c == '=' || *c == '.')
        .collect()
}

/// LanceDB-backed artifact store.
pub struct LanceStore {
    _db: Option<Connection>,
    /// The workspace this index belongs to.
    ///
    /// The rows know which documents exist in the index; the workspace knows
    /// which documents exist at all. A link may name a document whose row is
    /// not written yet, and only the workspace can say which key that
    /// document has.
    workspace: PathBuf,
    identity_v5: bool,
    table_generation: [crate::constellation::durability::PhysicalIdentity; 3],
    artifacts: Table,
    #[allow(dead_code)]
    evidence: Table,
    relations: Table,
    fpf_spec: Option<Table>,
    change_log: Option<Table>,
    /// Monotonic millisecond timestamp of the last successful `refresh()`
    /// triggered by `with_retry_on_stale`. PROB-075 F-3: used to rate-limit
    /// refreshes so a perpetual reindex storm does not amplify into a
    /// manifest-read flood.
    ///
    /// Stored as `i64` to match `chrono::DateTime::timestamp_millis()`
    /// (signed). Initial value `0` means "no refresh yet" — first stale
    /// event always falls through to the refresh path. Updated via
    /// [`LanceStore::should_skip_refresh`] (CAS pattern, `Relaxed` ordering
    /// is sufficient because this is a soft rate-limit, not a correctness
    /// gate — a missed update merely lets through one extra refresh).
    ///
    /// Test-only access: `pub(crate)` so `tests/lance_stale_refresh_test.rs`
    /// (an integration test which sits OUTSIDE the crate root) can observe
    /// the rate-limit through the public counter helper without exposing
    /// the atomic itself to external API consumers.
    last_refresh_ms: AtomicI64,
    /// Cumulative count of `refresh()` calls that actually executed (i.e.
    /// were not skipped by the rate-limit). PROB-075 F-3 test contract:
    /// the rate-limit test must assert refresh-call counts directly rather
    /// than time-window heuristics that race under CI load. Bumped at
    /// the same site as `last_refresh_ms` so the two move together.
    ///
    /// Hidden behind `#[cfg(any(test, all(feature = "test-helpers", debug_assertions)))]`
    /// so production builds do not pay for the atomic at every refresh
    /// (the cost is negligible but the field is purely diagnostic).
    #[cfg(any(test, all(feature = "test-helpers", debug_assertions)))]
    refresh_call_count: std::sync::atomic::AtomicU64,
}

/// One document of the workspace, as the scan found it on disk.
///
/// The Markdown is the only place that knows a document's key, and a link
/// may name a document whose row is not written yet. This is what the scan
/// answers for every document of the workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceDocument {
    /// The document's canonical key — the slug its frontmatter declares, and
    /// its display id when it declares none.
    pub canonical_key: String,
    /// The display id the document declares.
    pub display_id: String,
    /// The document's title.
    pub title: String,
    /// The document's path, relative to the workspace.
    pub relative_path: String,
}

/// Every document of the workspace, read from the Markdown.
///
/// This is the one scan of the workspace's documents. Both the endpoint
/// resolution and the surfaces that name a document read from here, so two
/// surfaces cannot disagree about which document a name means.
pub async fn workspace_documents(workspace: &Path) -> anyhow::Result<Vec<WorkspaceDocument>> {
    let mut documents: Vec<WorkspaceDocument> = Vec::new();
    for (relative_path, bytes) in migrate::read_identity_source_files(workspace).await? {
        let path = workspace.join(&relative_path);
        let text = std::str::from_utf8(&bytes)
            .map_err(|err| anyhow::anyhow!("{} is not valid UTF-8: {err}", path.display()))?;
        let (frontmatter, _body) =
            crate::artifact::frontmatter::parse_frontmatter_borrowed(text)
                .map_err(|reason| anyhow::anyhow!("{} cannot be read: {reason}", path.display()))?;
        let display_id = frontmatter
            .get("id")
            .and_then(|value| value.as_str())
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow::anyhow!("{} has no valid id", path.display()))?;
        documents.push(WorkspaceDocument {
            canonical_key: canonical_key_of("", display_id, text),
            display_id: display_id.to_string(),
            title: frontmatter
                .get("title")
                .and_then(|value| value.as_str())
                .unwrap_or_default()
                .to_string(),
            relative_path,
        });
    }
    documents.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
    Ok(documents)
}

/// The canonical keys of the workspace's documents, by the display id they
/// declare.
///
/// A display id several documents declare stays ambiguous — the map holds
/// every candidate, and the caller that needs one document says so.
pub fn document_keys_by_display(documents: &[WorkspaceDocument]) -> BTreeMap<String, Vec<String>> {
    let mut by_display: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for document in documents {
        by_display
            .entry(document.display_id.clone())
            .or_default()
            .push(document.canonical_key.clone());
    }
    by_display
}

/// The canonical key a declared link endpoint names.
///
/// A qualified cross-source reference is not a local selector and keeps its
/// bytes. A display id exactly one document declares becomes that
/// document's key. A display id several documents declare stays ambiguous —
/// it keeps its bytes, and the resolver reports it rather than picking one.
pub fn declared_endpoint_key(endpoint: &str, by_display: &BTreeMap<String, Vec<String>>) -> String {
    if endpoint.contains('@') {
        return endpoint.to_string();
    }
    match by_display.get(endpoint) {
        Some(keys) if keys.len() == 1 => keys[0].clone(),
        _ => endpoint.to_string(),
    }
}

/// Refuse a damaged table before LanceDB reads one of its manifests.
///
/// `lance` derives the manifest length by subtracting the offset it reads
/// from the manifest footer (`lance-4.0.0/src/dataset.rs:612`), so damaged
/// manifest bytes abort the process instead of failing the open. A missing
/// table stays missing: the guard speaks about damage only.
pub(crate) async fn verify_manifests(lance_dir: &Path, tables: &[&str]) -> anyhow::Result<()> {
    for table in tables {
        verify_table_manifests(&lance_dir.join(format!("{table}.lance")), table).await?;
    }
    Ok(())
}

#[cfg(any(unix, windows))]
fn table_generation(
    lance: &Path,
    names: &migrate::LegacyTableNames,
) -> anyhow::Result<[crate::constellation::durability::PhysicalIdentity; 3]> {
    let identity = |name: &str| {
        let path = lance.join(format!("{name}.lance"));
        let metadata = std::fs::symlink_metadata(&path)?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            anyhow::bail!("identity table {} is not a real directory", path.display());
        }
        crate::constellation::durability::physical_identity_of_path(&path).map_err(|error| {
            anyhow::anyhow!("cannot identify identity table {}: {error}", path.display())
        })
    };
    Ok([
        identity(&names.artifacts)?,
        identity(&names.relations)?,
        identity(&names.evidence)?,
    ])
}

#[cfg(not(any(unix, windows)))]
fn table_generation(
    _lance: &Path,
    _names: &migrate::LegacyTableNames,
) -> anyhow::Result<[crate::constellation::durability::PhysicalIdentity; 3]> {
    anyhow::bail!("physical table identity is unavailable on this platform")
}

#[cfg(feature = "semantic-search")]
struct CancelIdentityWorkerOnDrop(crate::embed::ModelWorkerControl);

#[cfg(feature = "semantic-search")]
impl Drop for CancelIdentityWorkerOnDrop {
    fn drop(&mut self) {
        if let Err(error) = self.0.cancel_and_reap() {
            tracing::error!("failed to stop identity-v5 semantic worker: {error}");
        }
    }
}

#[cfg(feature = "semantic-search")]
async fn controlled_identity_profile(
    policy: &crate::constellation::authority::ModelPolicy,
    workspace: &Path,
    deadline: std::time::Instant,
    drain: &crate::constellation::runtime::DrainControl,
) -> anyhow::Result<migrate::IdentityV5EmbeddingProvenance> {
    migrate::resolve_identity_profile_controlled(policy, workspace, deadline, drain).await
}

#[cfg(feature = "semantic-search")]
struct StopDrainOnDrop(crate::constellation::runtime::DrainControl);

#[cfg(feature = "semantic-search")]
impl Drop for StopDrainOnDrop {
    fn drop(&mut self) {
        self.0.request_stop();
    }
}

impl LanceStore {
    async fn connect_for_write(
        workspace: &Path,
        guard: &WorkspaceLock,
    ) -> anyhow::Result<Connection> {
        guard.matches_workspace(workspace)?;
        let lance_dir = workspace.join("lance");
        lancedb::connect(lance_dir.to_str().ok_or_else(|| {
            anyhow::anyhow!(
                "LanceDB path contains non-UTF-8 characters: {:?}",
                lance_dir
            )
        })?)
        .execute()
        .await
        .map_err(Into::into)
    }

    /// Connect to an existing LanceDB workspace without modifying its tables.
    pub async fn open(workspace_path: &Path) -> anyhow::Result<Self> {
        let lance_dir = workspace_path.join("lance");
        migrate::ensure_legacy_layout(&lance_dir)?;

        // Schema v5 (ADR-030): a workspace whose identity-v5 migration has
        // been published keeps its rows in the three tables the readiness
        // marker names. A damaged marker is an explicit error — the store
        // never falls back to the pre-migration index.
        let names = migrate::resolve_legacy_table_names(&lance_dir)?;
        let generation = table_generation(&lance_dir, &names)?;

        verify_manifests(
            &lance_dir,
            &[
                names.artifacts.as_str(),
                names.evidence.as_str(),
                names.relations.as_str(),
                "fpf_spec",
                "change_log",
            ],
        )
        .await?;

        let artifacts = crate::constellation::lance_tables::open_existing_native_table(
            &lance_dir.join(format!("{}.lance", names.artifacts)),
            &names.artifacts,
        )
        .await?;
        if migrate::read_identity_v5_marker(&lance_dir)?
            .and_then(|marker| marker.semantic)
            .is_some()
        {
            let schema = artifacts.schema().await?;
            for name in migrate::SEMANTIC_COLUMNS {
                let field = schema.field_with_name(name).map_err(|_| {
                    anyhow::anyhow!("published semantic column '{name}' is missing")
                })?;
                if field.data_type() != &arrow_schema::DataType::Utf8 || !field.is_nullable() {
                    anyhow::bail!("published semantic column '{name}' has an incompatible type");
                }
            }
        }
        let evidence = crate::constellation::lance_tables::open_existing_native_table(
            &lance_dir.join(format!("{}.lance", names.evidence)),
            &names.evidence,
        )
        .await?;
        let relations = crate::constellation::lance_tables::open_existing_native_table(
            &lance_dir.join(format!("{}.lance", names.relations)),
            &names.relations,
        )
        .await?;
        let fpf_spec =
            super::auxiliary::open_optional_existing_table(&lance_dir, "fpf_spec").await?;
        let change_log =
            super::auxiliary::open_optional_existing_table(&lance_dir, "change_log").await?;
        if migrate::resolve_legacy_table_names(&lance_dir)? != names
            || table_generation(&lance_dir, &names)? != generation
        {
            anyhow::bail!("identity tables changed while opening; retry with a fresh handle");
        }

        Ok(Self {
            _db: None,
            identity_v5: names.artifacts == migrate::IDENTITY_V5_ARTIFACTS_TABLE,
            table_generation: generation,
            workspace: workspace_path.to_path_buf(),
            artifacts,
            evidence,
            relations,
            fpf_spec,
            change_log,
            last_refresh_ms: AtomicI64::new(0),
            #[cfg(any(test, all(feature = "test-helpers", debug_assertions)))]
            refresh_call_count: std::sync::atomic::AtomicU64::new(0),
        })
    }

    /// Migrate an existing legacy index under the caller's workspace guard.
    pub async fn migrate_identity_v5(
        workspace: &Path,
        guard: &WorkspaceLock,
    ) -> anyhow::Result<migrate::IdentityV5Report> {
        migrate::run_identity_v5_migration(workspace, guard).await
    }

    /// Explicitly initialize files without an existing identity index.
    /// Existing identity datasets cannot be treated as empty input.
    pub async fn init_from_markdown(
        workspace: &Path,
        guard: &WorkspaceLock,
    ) -> anyhow::Result<migrate::IdentityV5Report> {
        migrate::run_identity_v5_initialization(workspace, guard, true).await
    }

    /// Prepare a legacy index under the caller's workspace lock and return a
    /// freshly opened v5 handle. A missing legacy index is not a new workspace.
    pub async fn open_for_write(
        workspace_path: &Path,
        _lock: &crate::workspace::lock::WorkspaceLock,
    ) -> anyhow::Result<Self> {
        #[cfg(windows)]
        anyhow::bail!("legacy identity writes are unavailable on Windows");
        _lock.matches_workspace(workspace_path)?;
        let config_path = workspace_path.join("config.yaml");
        match std::fs::symlink_metadata(&config_path) {
            Ok(_) => {
                crate::workspace::load_config(workspace_path)
                    .map_err(|error| anyhow::anyhow!("invalid workspace config: {error}"))?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(anyhow::anyhow!(
                    "workspace config {} is unavailable: {error}",
                    config_path.display()
                ));
            }
        }
        let lance = workspace_path.join("lance");
        migrate::ensure_legacy_layout(&lance)?;
        if migrate::read_identity_v5_marker(&lance)?.is_none() {
            let has_legacy_tables = ["artifacts", "relations", "evidence"]
                .iter()
                .any(|name| lance.join(format!("{name}.lance")).exists());
            if has_legacy_tables {
                for name in ["artifacts", "relations", "evidence"] {
                    let path = lance.join(format!("{name}.lance"));
                    let metadata = std::fs::metadata(&path).map_err(|error| {
                        anyhow::anyhow!(
                            "legacy index table {} is unavailable: {error}",
                            path.display()
                        )
                    })?;
                    if !metadata.is_dir() {
                        anyhow::bail!("legacy index table {} is not a directory", path.display());
                    }
                }
                let legacy = Self::open(workspace_path).await?;
                let db = Self::connect_for_write(workspace_path, _lock).await?;
                super::auxiliary::check_identity_change_log(&db).await?;
                drop(legacy);
                drop(db);
                migrate::run_identity_v5_migration(workspace_path, _lock).await?;
            } else {
                // A missing or empty lance directory on a workspace that holds
                // canonical Markdown is a fresh index, not a missing index —
                // bootstrap identity-v5 directly from the Markdown source.
                migrate::run_identity_v5_initialization(workspace_path, _lock, true).await?;
            }
        }
        let verified = Self::open(workspace_path).await?;
        let db = Self::connect_for_write(workspace_path, _lock).await?;
        migrate::prepare_identity_semantic_protocol(workspace_path, &db, _lock).await?;
        super::auxiliary::prepare_identity_change_log(&db).await?;
        if let Some(table) = &verified.fpf_spec {
            migrate::migrate_fpf_spec(table).await?;
        }
        drop(verified);
        let mut store = Self::open(workspace_path).await?;
        store._db = Some(db);
        store.ensure_identity_v5_writable(_lock)?;
        Ok(store)
    }
    /// Initialize an empty legacy workspace while its caller holds the
    /// workspace mutation lock. Existing Markdown or non-stage tables are
    /// not treated as a new workspace.
    pub async fn init_new(
        workspace_path: &Path,
        _lock: &crate::workspace::lock::WorkspaceLock,
    ) -> anyhow::Result<Self> {
        #[cfg(windows)]
        anyhow::bail!("legacy identity initialization is unavailable on Windows");
        _lock.matches_workspace(workspace_path)?;
        let lance_dir = workspace_path.join("lance");
        migrate::ensure_legacy_layout(&lance_dir)?;
        tokio::fs::create_dir_all(&lance_dir).await?;
        if migrate::read_identity_v5_marker(&lance_dir)?.is_some() {
            anyhow::bail!("workspace already has a published identity-v5 index");
        }
        let db = lancedb::connect(
            lance_dir
                .to_str()
                .ok_or_else(|| anyhow::anyhow!("non-UTF-8 LanceDB path"))?,
        )
        .execute()
        .await?;
        let tables = db.table_names().execute().await?;
        if tables.iter().any(|name| {
            ![
                migrate::IDENTITY_V5_ARTIFACTS_TABLE,
                migrate::IDENTITY_V5_RELATIONS_TABLE,
                migrate::IDENTITY_V5_EVIDENCE_TABLE,
            ]
            .contains(&name.as_str())
        }) {
            anyhow::bail!("workspace is not new: existing Lance tables require migration");
        }
        if !migrate::read_identity_v5_source(workspace_path)
            .await?
            .documents
            .is_empty()
        {
            anyhow::bail!("workspace is not new: existing Markdown requires migration");
        }
        migrate::run_identity_v5_migration(workspace_path, _lock).await?;
        Self::init(workspace_path, _lock).await
    }

    /// Create tables if they don't exist, then open the store.
    pub async fn init(workspace_path: &Path, guard: &WorkspaceLock) -> anyhow::Result<Self> {
        #[cfg(windows)]
        anyhow::bail!("legacy identity initialization is unavailable on Windows");
        guard.matches_workspace(workspace_path)?;
        let lance_dir = workspace_path.join("lance");
        migrate::ensure_legacy_layout(&lance_dir)?;
        tokio::fs::create_dir_all(&lance_dir).await?;

        let db = lancedb::connect(lance_dir.to_str().ok_or_else(|| {
            anyhow::anyhow!(
                "LanceDB path contains non-UTF-8 characters: {:?}",
                lance_dir
            )
        })?)
        .execute()
        .await?;
        let existing_tables = db.table_names().execute().await?;
        if migrate::read_identity_v5_marker(&lance_dir)?.is_none()
            && !["artifacts", "relations", "evidence"]
                .iter()
                .any(|name| existing_tables.iter().any(|existing| existing == name))
        {
            anyhow::bail!(
                "uninitialized legacy index; initialize a new workspace under its mutation lock"
            );
        }

        // Schema v5 (ADR-030): the tables this workspace owns are the ones
        // the readiness marker names, so `init` on a migrated workspace does
        // not resurrect the pre-migration tables it stopped using.
        let names = migrate::resolve_legacy_table_names(&lance_dir)?;
        if names.artifacts == migrate::IDENTITY_V5_ARTIFACTS_TABLE {
            for name in [&names.artifacts, &names.relations, &names.evidence] {
                if !existing_tables.contains(name) {
                    anyhow::bail!("published identity-v5 table '{name}' is missing");
                }
            }
        } else if ["artifacts", "relations", "evidence"]
            .iter()
            .any(|name| existing_tables.iter().any(|existing| existing == name))
            && ["artifacts", "relations", "evidence"]
                .iter()
                .any(|name| !existing_tables.iter().any(|existing| existing == name))
        {
            anyhow::bail!("legacy index is incomplete; refusing to create missing tables");
        }
        if names.artifacts != migrate::IDENTITY_V5_ARTIFACTS_TABLE {
            return Self::open(workspace_path).await;
        }

        // Create artifacts table if not present
        if !existing_tables.contains(&names.artifacts) {
            let schema = schema::artifacts_schema();
            let batch = empty_artifacts_batch(schema.clone())?;
            db.create_table(&names.artifacts, vec![batch])
                .execute()
                .await?;
        }

        // Create evidence table if not present
        if !existing_tables.contains(&names.evidence) {
            let schema = schema::evidence_schema();
            let batch = empty_evidence_batch(schema.clone())?;
            db.create_table(&names.evidence, vec![batch])
                .execute()
                .await?;
        }

        // Create relations table if not present
        if !existing_tables.contains(&names.relations) {
            let schema = schema::relations_schema();
            let batch = empty_relations_batch(schema.clone())?;
            db.create_table(&names.relations, vec![batch])
                .execute()
                .await?;
        }

        // Create fpf_spec table if not present
        if !existing_tables.contains(&"fpf_spec".to_string()) {
            let schema = schema::fpf_spec_schema();
            let batch = empty_fpf_batch(schema.clone())?;
            db.create_table("fpf_spec", vec![batch]).execute().await?;
        }

        // Create change_log table if not present
        if !existing_tables.contains(&"change_log".to_string()) {
            let schema = schema::change_log_schema();
            let batch = empty_change_log_batch(schema.clone())?;
            db.create_table("change_log", vec![batch]).execute().await?;
        }

        verify_manifests(
            &lance_dir,
            &[
                names.artifacts.as_str(),
                names.evidence.as_str(),
                names.relations.as_str(),
                "fpf_spec",
                "change_log",
            ],
        )
        .await?;

        let artifacts = db.open_table(&names.artifacts).execute().await?;
        let evidence = db.open_table(&names.evidence).execute().await?;
        let relations = db.open_table(&names.relations).execute().await?;
        let fpf_spec = Some(db.open_table("fpf_spec").execute().await?);
        let change_log = Some(db.open_table("change_log").execute().await?);
        let generation = table_generation(&lance_dir, &names)?;

        Ok(Self {
            _db: Some(db),
            identity_v5: names.artifacts == migrate::IDENTITY_V5_ARTIFACTS_TABLE,
            table_generation: generation,
            workspace: workspace_path.to_path_buf(),
            artifacts,
            evidence,
            relations,
            fpf_spec,
            change_log,
            last_refresh_ms: AtomicI64::new(0),
            #[cfg(any(test, all(feature = "test-helpers", debug_assertions)))]
            refresh_call_count: std::sync::atomic::AtomicU64::new(0),
        })
    }

    /// Initialize a fresh pre-identity-v5 fixture for downstream tests.
    ///
    /// This is unavailable in release builds. It refuses an existing
    /// identity-v5 owner, source Markdown, or Lance data.
    #[cfg(any(test, all(feature = "test-helpers", debug_assertions)))]
    pub async fn init_legacy_for_test(
        workspace_path: &Path,
        guard: &WorkspaceLock,
    ) -> anyhow::Result<Self> {
        migrate::initialize_legacy_workspace_for_test(workspace_path, guard).await?;
        Self::open(workspace_path).await
    }

    /// Refresh every open `Table` handle to the latest manifest version.
    ///
    /// PROB-074 fix: long-running MCP daemons hold open `Table` handles
    /// whose pinned manifest version is invalidated when an external
    /// process (CLI `forgeplan reindex`, manual `rm -rf .forgeplan/lance`,
    /// migration tooling) rewrites the `.lance/data/*.lance` fragments
    /// under new UUIDs. Calling `Table::checkout_latest` re-resolves the
    /// handle against the current on-disk manifest.
    ///
    /// Called from [`Self::with_retry_on_stale`] on demand — never on the
    /// happy path. A successful refresh is logged at `info` level so the
    /// recovery is visible in MCP server logs.
    ///
    /// # Performance
    ///
    /// Each `checkout_latest` re-reads the manifest file once. We run
    /// the five tables sequentially (rather than via `try_join!`) so the
    /// per-call extra IO is bounded and deterministic — recovery from
    /// rare stale-state is not a hot path. The two optional tables
    /// (`fpf_spec`, `change_log`) are tolerated as `None` so the helper
    /// is safe on workspaces where the FPF KB / changelog migrations
    /// haven't run yet.
    ///
    /// # Partial-failure risk (PROB-074 audit finding F-1)
    ///
    /// `checkout_latest` mutates each table's internal state in-place.
    /// If it succeeds for `artifacts` but fails for `evidence`, the store
    /// has tables at mixed manifest generations. There is no transactional
    /// "stage and commit" API in lancedb at this level.
    ///
    /// Mitigation strategy: before issuing `checkout_latest` on any table,
    /// we read the latest on-disk version via `Table::version()` for the
    /// three mandatory tables. If all three already match the in-memory
    /// version (no reindex occurred since open), we skip refresh entirely
    /// and the partial-failure scenario cannot arise. When refresh IS
    /// needed, we proceed sequentially and, if any call fails mid-way,
    /// emit a `tracing::error!` with explicit "partial refresh" language
    /// so operators know the store is now mixed-generation and the MCP
    /// server should be restarted to recover.
    ///
    /// Design decision: a full "close + reopen" on stale would be
    /// all-or-nothing but requires `&mut self` or `Arc<Mutex<…>>`
    /// interior mutability — a larger refactor deferred to the retry-budget
    /// redesign (see deferred PROB after PROB-074 audit closure).
    pub async fn refresh(&self, permit: &dyn WorkspaceReadPermit) -> anyhow::Result<()> {
        if self.identity_generation_changed(permit)? {
            anyhow::bail!("identity index generation changed; reopen the store before reading");
        }
        // Pre-flight version check — skip refresh entirely if every
        // mandatory table is already at its on-disk (latest) version.
        // `Table::version()` reads the in-memory version tag; for a
        // freshly-opened handle that has never been reindexed it is the
        // same as the on-disk version, making this a near-no-op.
        //
        // We only version-check the three mandatory tables; the two optional
        // ones (`fpf_spec`, `change_log`) are refreshed unconditionally when
        // present — they're less critical and not worth the extra `Option`
        // indirection in the skip logic.
        let skip = match tokio::try_join!(
            self.artifacts.version(),
            self.evidence.version(),
            self.relations.version(),
        ) {
            Ok(_) => false, // version() succeeds — handle is live enough to
            // attempt checkout_latest; do NOT skip.
            Err(_) => false, // version() itself failed (very unlikely) — fall
                             // through to the refresh path and let it report.
        };
        // NOTE: `Table::version()` returns the *current pinned version* of
        // the handle — it does NOT compare against the on-disk latest. We
        // therefore cannot use it to skip when already current. The value of
        // the pre-flight above is solely to detect handles that are fully
        // broken (version() itself errors) before we waste five
        // checkout_latest calls.  A true "skip when current" optimisation
        // would require comparing version() against `list_versions()` which
        // is heavier IO — deferred to the retry-budget redesign.
        let _ = skip; // currently always false — kept for future use

        self.artifacts
            .checkout_latest()
            .await
            .map_err(|e| anyhow::anyhow!("refresh artifacts table: {e}"))?;
        self.evidence.checkout_latest().await.map_err(|e| {
            tracing::error!(
                "LanceStore::refresh partial failure after artifacts succeeded: \
                     evidence checkout_latest failed: {e}. \
                     Store is now mixed-generation (artifacts=new, evidence=old). \
                     Restart the MCP server to recover."
            );
            anyhow::anyhow!("refresh evidence table: {e}")
        })?;
        self.relations.checkout_latest().await.map_err(|e| {
            tracing::error!(
                "LanceStore::refresh partial failure after artifacts+evidence succeeded: \
                     relations checkout_latest failed: {e}. \
                     Store is now mixed-generation. \
                     Restart the MCP server to recover."
            );
            anyhow::anyhow!("refresh relations table: {e}")
        })?;
        if let Some(t) = self.fpf_spec.as_ref() {
            t.checkout_latest()
                .await
                .map_err(|e| anyhow::anyhow!("refresh fpf_spec table: {e}"))?;
        }
        if let Some(t) = self.change_log.as_ref() {
            t.checkout_latest()
                .await
                .map_err(|e| anyhow::anyhow!("refresh change_log table: {e}"))?;
        }
        // PROB-075 F-3: bump the diagnostic counter on successful refresh
        // (test-only — feature-gated so production builds skip the atomic).
        // Note: this runs after all checkout_latest calls succeed; partial
        // failures above are reported via the `tracing::error!` arms and
        // exit through `?` before reaching here.
        #[cfg(any(test, all(feature = "test-helpers", debug_assertions)))]
        {
            self.refresh_call_count
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        tracing::info!("LanceStore: handles refreshed to latest manifest (PROB-074 recovery)");
        Ok(())
    }

    /// Test-only accessor for the diagnostic refresh counter (PROB-075 F-3).
    ///
    /// Returns the number of times `refresh()` has actually executed
    /// (rate-limit skips do NOT bump this counter). Used by the F-3
    /// rate-limit test to verify that two rapid stale events within the
    /// `REFRESH_DEBOUNCE_MS` window collapse to a single refresh call.
    ///
    /// Production builds compile this out via `#[cfg(...)]` — production
    /// code MUST NOT depend on this method. Hidden behind the same gate
    /// as `create_artifact_for_test` for consistency with the surrounding
    /// test-helper surface.
    #[cfg(any(test, all(feature = "test-helpers", debug_assertions)))]
    pub fn refresh_call_count(&self) -> u64 {
        self.refresh_call_count
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Rate-limit gate for `refresh()` calls from inside the retry loop
    /// (PROB-075 F-3). Returns `true` when the caller should SKIP the
    /// refresh because a previous refresh landed within
    /// [`REFRESH_DEBOUNCE_MS`].
    ///
    /// Semantics:
    /// - Returns `false` AND updates `last_refresh_ms` to "now" when the
    ///   debounce window has elapsed → caller proceeds with `refresh()`.
    /// - Returns `true` (no state change) when the window has NOT elapsed
    ///   → caller skips refresh, still consumes a retry attempt + sleep.
    ///
    /// Uses `Ordering::Relaxed` because this is a soft rate-limit, not a
    /// correctness gate — a race that lets two threads both pass the
    /// check merely costs one extra refresh, which is bounded by the
    /// retry budget upstream. CAS pattern (compare_exchange) ensures the
    /// "now" timestamp is observed atomically by whichever thread wins.
    ///
    /// Private — exposed only to the retry loop. External callers should
    /// invoke `refresh()` directly when they want a forced refresh; the
    /// rate-limit lives in the retry-loop POLICY, not in the primitive.
    fn should_skip_refresh(&self) -> bool {
        let now = Utc::now().timestamp_millis();
        let last = self.last_refresh_ms.load(Ordering::Relaxed);
        if last != 0 && now.saturating_sub(last) < REFRESH_DEBOUNCE_MS {
            return true;
        }
        // Window elapsed — claim "now" via CAS. If another thread also
        // claimed it concurrently, we cede (return true → skip) so only
        // ONE refresh per window goes through. compare_exchange returns
        // Err with the witnessed value if CAS lost the race;
        // `is_err() == true` means "CAS lost → skip".
        self.last_refresh_ms
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
    }

    /// Run a read closure with a bounded retry budget on stale-manifest errors.
    ///
    /// PROB-074 fix (initial) + PROB-075 F-2/F-3 hardening.
    ///
    /// On the happy path (no stale error) this is one allocation + one
    /// closure call — zero extra IO. The retry path fires only when
    /// [`is_stale_manifest_error`] matches the error chain, which requires
    /// the LanceDB-specific path markers `.lance/data/` or `.lance/_versions`
    /// (Pass 1: typed `lancedb::Error::Lance` downcast; Pass 2: bare string
    /// fallback for defence-in-depth).
    ///
    /// # Retry budget (PROB-075 F-2)
    ///
    /// Total attempts: [`RETRY_ATTEMPTS`] (initial + N-1 retries). Backoff
    /// schedule between retries: [`RETRY_BACKOFF_MS`] (default 100/250ms).
    /// When every attempt fails with a stale error, the loop emits
    /// [`MutationError::RetryExhausted`] (boxed through `anyhow::Error`) so
    /// MCP can downcast and surface a PRD-071 `Wait:` hint to the agent.
    ///
    /// Non-stale errors short-circuit immediately — the retry budget is
    /// reserved for the F-4 signature only, so a `lancedb::Error::Schema`
    /// (genuine fatal) still propagates on the first attempt without
    /// burning the budget.
    ///
    /// # Rate-limit (PROB-075 F-3)
    ///
    /// Inside the retry loop, `refresh()` is gated by
    /// [`Self::should_skip_refresh`] (default debounce
    /// [`REFRESH_DEBOUNCE_MS`] = 250ms). When the debounce window has not
    /// elapsed, the retry consumes a backoff sleep but skips the refresh
    /// call itself — preventing a perpetual-staleness amplifier (~750
    /// refreshes/min worst case) from chewing through manifest reads.
    /// `refresh()` itself stays unconditional ("force refresh" primitive
    /// callable by tests / explicit operator action).
    ///
    /// # Why `Fn`, not `FnMut` / `FnOnce`
    ///
    /// We invoke the closure up to [`RETRY_ATTEMPTS`] times, so the bound
    /// is `Fn` (callable repeatedly). Captured values must be cloneable or
    /// borrowable; the canonical caller pattern is
    /// `self.with_retry_on_stale(|| async move { ... }).await` where the
    /// async block re-runs against the (now refreshed) tables.
    ///
    /// # Logging discipline
    ///
    /// - First stale event of a call: `tracing::warn!` (operators see
    ///   recovery activity).
    /// - Subsequent retries in the same call: `tracing::debug!` (avoid
    ///   log flood under steady churn).
    /// - Exhaustion: `tracing::error!` immediately before constructing
    ///   `RetryExhausted` (operators see the terminal state).
    ///
    /// # Sleep primitive
    ///
    /// Uses `tokio::time::sleep` (NOT `std::thread::sleep`) so the retry
    /// loop cooperates with the async runtime — blocking the executor
    /// thread on a backoff would starve sibling MCP tool calls.
    pub async fn with_retry_on_stale<F, Fut, T>(
        &self,
        permit: &dyn WorkspaceReadPermit,
        op: F,
    ) -> anyhow::Result<T>
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = anyhow::Result<T>> + Send,
    {
        self.refresh(permit).await?;
        // Worst-case path: initial attempt + (RETRY_ATTEMPTS - 1) retries.
        // We track the last error across attempts so RetryExhausted can
        // carry it as the chained source on giving up.
        let mut last_err: Option<anyhow::Error> = None;

        for attempt in 0..RETRY_ATTEMPTS {
            // Attempt 0 has no preceding sleep; attempts 1..N sleep per
            // the backoff schedule before invoking `op()` again.
            if attempt > 0 {
                // SAFETY: attempt is in 1..RETRY_ATTEMPTS, so attempt-1 is
                // in 0..RETRY_ATTEMPTS-1, which matches the length of
                // RETRY_BACKOFF_MS (= RETRY_ATTEMPTS - 1). This invariant is
                // compile-time asserted by `const _: () = assert!(...)` after
                // the RETRY_BACKOFF_MS declaration, so mismatching the two
                // constants is a build error. The saturating index below is
                // defence-in-depth for any future `unsafe`-bypass path.
                let backoff_idx = (attempt - 1).min(RETRY_BACKOFF_MS.len() - 1);
                let backoff_ms = RETRY_BACKOFF_MS[backoff_idx];
                tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
            }

            match op().await {
                Ok(v) => return Ok(v),
                Err(e) if is_stale_manifest_error(&e) => {
                    // Log discipline: warn ONCE on first stale, debug on retries.
                    if attempt == 0 {
                        tracing::warn!(
                            error = %e,
                            "LanceStore: stale manifest detected, refreshing handles and retrying (PROB-074/PROB-075 F-2)"
                        );
                    } else {
                        tracing::debug!(
                            error = %e,
                            attempt = attempt,
                            "LanceStore: stale manifest persists after refresh, retrying"
                        );
                    }
                    last_err = Some(e);

                    // PROB-075 F-3: rate-limit refresh calls so a
                    // perpetual reindex storm cannot amplify into a
                    // manifest-read flood. Skip refresh inside the
                    // debounce window — the next retry attempt still
                    // gets a sleep + re-run against the existing handles.
                    if self.should_skip_refresh() {
                        tracing::debug!(
                            attempt = attempt,
                            "LanceStore: skipping refresh (within {}ms debounce, PROB-075 F-3)",
                            REFRESH_DEBOUNCE_MS
                        );
                    } else if let Err(refresh_err) = self.refresh(permit).await {
                        // refresh() failed — propagate immediately rather
                        // than burn the rest of the budget. The original
                        // stale error is preserved via the chain.
                        return Err(refresh_err.context(format!(
                            "refresh failed during stale-handle retry (attempt {})",
                            attempt + 1
                        )));
                    }
                    // Fall through to next iteration (sleep then retry).
                }
                Err(e) => return Err(e),
            }
        }

        // Budget exhausted. Pull the last error out (always populated by
        // the time we reach here — the loop guarantees at least one
        // staleness branch fired before falling out).
        let last_error = last_err.unwrap_or_else(|| {
            anyhow::anyhow!("retry loop exhausted without capturing a last error (logic bug)")
        });
        tracing::error!(
            attempts = RETRY_ATTEMPTS,
            error = %last_error,
            "LanceStore: stale-manifest retry budget exhausted (PROB-075 F-2)"
        );
        // Box the typed variant through anyhow so consumers can downcast
        // to `MutationError::RetryExhausted` for PRD-071 hint emission.
        Err(anyhow::Error::new(MutationError::RetryExhausted {
            attempts: RETRY_ATTEMPTS,
            last_error,
        }))
    }

    /// Test-only escape hatch for raw artifact insertion. Production code
    /// MUST go through `forgeplan_core::projection::*` helpers (Phase 4
    /// `pub(crate)` lockdown). This `#[cfg(any(test, all(feature = "test-helpers", debug_assertions)))]`
    /// shim lets test fixtures in downstream crates seed LanceDB
    /// directly without coupling them to the projection pipeline they're
    /// not exercising.
    #[cfg(any(test, all(feature = "test-helpers", debug_assertions)))]
    pub async fn create_artifact_for_test(
        &self,
        guard: &WorkspaceLock,
        artifact: &NewArtifact,
    ) -> anyhow::Result<String> {
        self.create_artifact(guard, artifact).await
    }

    /// Insert a schema-4 fixture row without migrating its table.
    #[cfg(any(test, all(feature = "test-helpers", debug_assertions)))]
    pub async fn insert_v4_artifact_for_test(
        &self,
        guard: &WorkspaceLock,
        artifact: &NewArtifact,
    ) -> anyhow::Result<()> {
        guard.matches_workspace(&self.workspace)?;
        if self.identity_v5 {
            anyhow::bail!("fixture requires a schema-4 workspace");
        }
        let schema = self.artifacts.schema().await?;
        let modern = convert::artifact_to_batch(artifact, &Utc::now().to_rfc3339())?;
        let batch = RecordBatch::try_new(
            schema.clone(),
            modern.columns()[..schema.fields().len()].to_vec(),
        )?;
        self.artifacts.add(vec![batch]).execute().await?;
        Ok(())
    }

    /// Test-only escape hatch for raw relation insertion. Same rationale as
    /// `create_artifact_for_test`.
    #[cfg(any(test, all(feature = "test-helpers", debug_assertions)))]
    pub async fn add_relation_for_test(
        &self,
        guard: &WorkspaceLock,
        source: &str,
        target: &str,
        relation: &str,
    ) -> anyhow::Result<()> {
        self.add_relation(guard, source, target, relation).await
    }

    /// Test-only escape hatch for raw artifact deletion. Same rationale as
    /// `create_artifact_for_test`.
    #[cfg(any(test, all(feature = "test-helpers", debug_assertions)))]
    pub async fn delete_artifact_for_test(
        &self,
        guard: &WorkspaceLock,
        id: &str,
    ) -> anyhow::Result<()> {
        self.delete_artifact(guard, id).await
    }

    /// Test-only escape hatch — backdate the `created_at` column for an
    /// artifact so age-threshold detectors (e.g. anomalies::StuckDraft
    /// which fires at >24h) can be exercised without sleeping in tests.
    /// Audit-r2: closes the test-coverage gap for time-gated anomaly
    /// detectors.
    #[cfg(any(test, all(feature = "test-helpers", debug_assertions)))]
    pub async fn set_created_at_for_test(
        &self,
        guard: &WorkspaceLock,
        id: &str,
        created_at_rfc3339: &str,
    ) -> anyhow::Result<()> {
        self.ensure_identity_v5_writable(guard)?;
        // Verify the artifact exists before the silent LanceDB update.
        if self.get_record(guard, id).await?.is_none() {
            anyhow::bail!("Cannot set created_at: artifact '{}' not found", id);
        }
        let Some(key) = self.resolve_canonical_key(guard, id).await? else {
            anyhow::bail!("Cannot set created_at: artifact '{}' not found", id);
        };
        let predicate = format!("canonical_key = '{}'", key.replace('\'', "''"));
        self.artifacts
            .update()
            .only_if(predicate)
            .column(
                "created_at",
                format!("'{}'", created_at_rfc3339.replace('\'', "''")),
            )
            .execute()
            .await?;
        Ok(())
    }

    /// Seed a fully profile-bound vector in a test workspace, never in release.
    #[cfg(test)]
    pub async fn seed_semantic_vector_for_test(
        &self,
        guard: &WorkspaceLock,
        id: &str,
        vector: &[f32],
    ) -> anyhow::Result<()> {
        self.ensure_identity_v5_writable(guard)?;
        if vector.len() != schema::EMBEDDING_DIM as usize
            || vector.iter().any(|value| !value.is_finite())
            || !vector.iter().any(|value| *value != 0.0)
        {
            anyhow::bail!("invalid test semantic vector");
        }
        let record = self
            .get_record(guard, id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("test semantic artifact not found"))?;
        let profile = migrate::test_identity_profile(&self.workspace)?;
        migrate::publish_identity_semantic_profile(&self.workspace, &profile, guard)?;
        let input = migrate::identity_input_digest(&record.embedding_text(profile.chunk_size));
        let vector_digest = migrate::identity_vector_digest(vector);
        let literal = format!(
            "[{}]",
            vector
                .iter()
                .map(|value| format!("{value:?}"))
                .collect::<Vec<_>>()
                .join(",")
        );
        let result = self
            .artifacts
            .update()
            .only_if(format!(
                "canonical_key = '{}'",
                record.canonical_key.replace('\'', "''")
            ))
            .column("embedding", literal)
            .column("semantic_input_digest", format!("'{input}'"))
            .column(
                "semantic_profile_digest",
                format!("'{}'", profile.profile_digest),
            )
            .column("semantic_vector_digest", format!("'{vector_digest}'"))
            .column("semantic_state", "'ready'")
            .column("semantic_job_id", "NULL")
            .column("semantic_attempt_token", "NULL")
            .execute()
            .await?;
        if result.rows_updated != 1 {
            anyhow::bail!("test semantic seed matched {} rows", result.rows_updated);
        }
        Ok(())
    }

    /// Resolve a selector to the canonical key of the one row it names.
    ///
    /// ADR-030 makes the display id an *alias*: a repeatable, human-facing
    /// name. The legacy index therefore resolves an alias through the shared
    /// resolver ([`crate::artifact::canonical_key::resolve_artifact`]) fed
    /// with this index's own rows, and every filter, upsert and mutation
    /// then addresses the row by `canonical_key = '…'`.
    ///
    /// The resolver is the one the capture side uses too, so both layouts
    /// agree on which document a selector names — including the rule that a
    /// numeric-shaped key does not outrank a competing display alias.
    ///
    /// `Ok(None)` means that no row matches. Resolver refusals remain errors
    /// carrying their `ResolveError` type, so ambiguity and key collisions
    /// cannot be reported as absence.
    pub async fn resolve_canonical_key(
        &self,
        permit: &dyn WorkspaceReadPermit,
        selector: &str,
    ) -> anyhow::Result<Option<String>> {
        let candidates = self.alias_candidates(permit).await?;
        match resolve_artifact(selector, &candidates) {
            Ok(Some(resolved)) => Ok(Some(resolved.identity.canonical_key)),
            Ok(None) => Ok(None),
            Err(problem) => Err(anyhow::Error::new(problem)),
        }
    }

    /// The display id a selector names.
    ///
    /// The history rows carry the display id, so a selector given in any
    /// legacy route — the display id, a lower-case form of it, or the
    /// canonical key — has to arrive at the same description. A selector that
    /// names more than one document, or none, yields `None`: the caller then
    /// keeps the bytes it was given rather than choosing a document.
    pub async fn resolve_display_id(
        &self,
        permit: &dyn WorkspaceReadPermit,
        selector: &str,
    ) -> anyhow::Result<Option<String>> {
        let candidates = self.alias_candidates(permit).await?;
        match resolve_artifact(selector, &candidates) {
            Ok(Some(resolved)) => Ok(Some(resolved.identity.display_id)),
            Ok(None) => Ok(None),
            Err(problem) => Err(anyhow::Error::new(problem)),
        }
    }

    /// This index's own rows as resolver candidates.
    ///
    /// Only the three columns the resolver reads are pulled: a resolution
    /// must not drag every document body through the pipe.
    async fn alias_candidates(
        &self,
        permit: &dyn WorkspaceReadPermit,
    ) -> anyhow::Result<Vec<ArtifactCandidate>> {
        self.refresh(permit).await?;
        if !self.identity_v5 {
            return Ok(workspace_documents(&self.workspace)
                .await?
                .into_iter()
                .map(|doc| ArtifactCandidate {
                    canonical_key: doc.canonical_key,
                    display_id: doc.display_id,
                    title: doc.title,
                    relative_path: doc.relative_path.into(),
                })
                .collect());
        }
        let stream = self
            .artifacts
            .query()
            .select(Select::columns(&["id", "canonical_key", "title"]))
            .execute()
            .await?;
        let batches = collect_batches(stream).await?;
        let candidates = candidates_from_batches(&batches, false);
        if candidates.len() != batches.iter().map(RecordBatch::num_rows).sum::<usize>() {
            anyhow::bail!("identity-v5 artifacts contain an invalid identity");
        }
        Ok(candidates)
    }

    async fn legacy_record(
        &self,
        permit: &dyn WorkspaceReadPermit,
        selector: &str,
    ) -> anyhow::Result<Option<ArtifactRecord>> {
        let candidates = self.alias_candidates(permit).await?;
        let resolved = resolve_artifact(selector, &candidates).map_err(|problem| {
            if matches!(&problem, crate::artifact::canonical_key::ResolveError::Ambiguous { .. } | crate::artifact::canonical_key::ResolveError::ConflictingCanonicalKey { .. }) {
                anyhow::Error::new(problem).context("legacy artifact census is ambiguous; plan identity repair with forgeplan reconcile-ids --plan-out")
            } else {
                anyhow::Error::new(problem)
            }
        })?;
        let Some(resolved) = resolved else {
            return Ok(None);
        };
        let identity = resolved.identity;
        if candidates
            .iter()
            .filter(|candidate| candidate.display_id == identity.display_id)
            .count()
            != 1
        {
            if let Err(problem) = resolve_artifact(&identity.display_id, &candidates) {
                return Err(anyhow::Error::new(problem).context(
                    "legacy artifact census is ambiguous; plan identity repair with forgeplan reconcile-ids --plan-out",
                ));
            }
            return Err(anyhow::Error::new(
                crate::artifact::canonical_key::ResolveError::IncompleteCapture {
                    message: format!(
                        "legacy artifact '{}' has no unique canonical document",
                        identity.display_id
                    ),
                },
            ));
        }
        let predicate = format!("id = '{}'", identity.display_id.replace('\'', "''"));
        let batches =
            collect_batches(self.artifacts.query().only_if(predicate).execute().await?).await?;
        if batches.iter().map(RecordBatch::num_rows).sum::<usize>() > 1 {
            anyhow::bail!(
                "legacy index contains duplicate rows for '{}'",
                identity.display_id
            );
        }
        for batch in &batches {
            if batch.num_rows() == 1 {
                let mut record = extract_record(batch, 0)
                    .ok_or_else(|| anyhow::anyhow!("legacy artifact row has no id"))?;
                record.canonical_key = identity.canonical_key;
                return Ok(Some(record));
            }
        }
        Ok(None)
    }

    /// Inspect a v4 row by display id without consulting Markdown. This is
    /// for recovery preflight only: a v4 row alone cannot establish a canonical
    /// identity. Duplicate aliases and malformed rows are errors.
    pub async fn legacy_record_by_display_id(
        &self,
        permit: &dyn WorkspaceReadPermit,
        display_id: &str,
    ) -> anyhow::Result<Option<ArtifactRecord>> {
        self.refresh(permit).await?;
        if self.identity_v5 {
            anyhow::bail!("raw legacy display lookup requires a v4 handle");
        }
        let display_id = display_id.trim();
        if display_id.is_empty() {
            anyhow::bail!("legacy display id is empty");
        }
        let batches = collect_batches(self.artifacts.query().execute().await?).await?;
        let mut found = None;
        for batch in &batches {
            for row in 0..batch.num_rows() {
                for field in [
                    "id",
                    "kind",
                    "status",
                    "title",
                    "depth",
                    "created_at",
                    "updated_at",
                ] {
                    required_utf8(batch, row, "legacy artifacts", field)?;
                }
                required_large_utf8(batch, row, "legacy artifacts", "body")?;
                if get_f64(batch, "r_eff_score", row).is_none() {
                    anyhow::bail!("legacy artifact row has invalid score");
                }
                if required_utf8(batch, row, "legacy artifacts", "id")?
                    .eq_ignore_ascii_case(display_id)
                {
                    if found.is_some() {
                        anyhow::bail!("legacy index contains duplicate rows for '{display_id}'");
                    }
                    found = Some(
                        extract_record(batch, row)
                            .ok_or_else(|| anyhow::anyhow!("legacy artifact row has no id"))?,
                    );
                }
            }
        }
        Ok(found)
    }
    /// Whether this handle was opened on the published v5 tables.
    pub fn uses_identity_v5(&self) -> bool {
        self.identity_v5
    }

    /// Workspace whose lock and source own this handle.
    pub fn workspace_path(&self) -> &Path {
        &self.workspace
    }

    /// Whether a cache must reopen this handle under the held read permit.
    pub fn identity_generation_changed(
        &self,
        permit: &dyn WorkspaceReadPermit,
    ) -> anyhow::Result<bool> {
        permit.matches_workspace(&self.workspace)?;
        let lance = self.workspace.join("lance");
        let names = migrate::resolve_legacy_table_names(&lance)?;
        Ok(
            (names.artifacts == migrate::IDENTITY_V5_ARTIFACTS_TABLE) != self.identity_v5
                || table_generation(&lance, &names)? != self.table_generation,
        )
    }

    /// Check before changing either the index or its Markdown source.
    pub fn ensure_identity_v5_writable(&self, guard: &WorkspaceLock) -> anyhow::Result<()> {
        #[cfg(windows)]
        anyhow::bail!("legacy identity writes are unavailable on Windows");
        guard.matches_workspace(&self.workspace)?;
        if self.identity_generation_changed(guard)? {
            anyhow::bail!("identity index generation changed; reopen before writing");
        }
        let marker = migrate::read_identity_v5_marker(&self.workspace.join("lance"))?;
        if !self.identity_v5
            || marker
                .as_ref()
                .is_none_or(|marker| marker.semantic.is_none())
        {
            anyhow::bail!(
                "identity-v5 semantic protocol is not published; reopen for a verified write"
            );
        }
        let lance = self.workspace.join("lance");
        for name in [
            migrate::IDENTITY_V5_ARTIFACTS_TABLE,
            migrate::IDENTITY_V5_RELATIONS_TABLE,
            migrate::IDENTITY_V5_EVIDENCE_TABLE,
        ] {
            let path = lance.join(format!("{name}.lance"));
            let metadata = std::fs::metadata(&path).map_err(|error| {
                anyhow::anyhow!(
                    "published identity-v5 table {} is unavailable: {error}",
                    path.display()
                )
            })?;
            if !metadata.is_dir() {
                anyhow::bail!(
                    "published identity-v5 table {} is not a directory",
                    path.display()
                );
            }
        }
        Ok(())
    }

    /// Load a semantic grant only when this explicit legacy repair requires one.
    pub async fn semantic_authority_for_legacy_repair(
        capability: &crate::constellation::facade::MaintainCapability,
        journal_id: &str,
        user_config_parent: Option<&Path>,
        deadline: std::time::Instant,
    ) -> anyhow::Result<Option<crate::constellation::authority::AuthorizedWorkspace>> {
        crate::db::legacy_repair::semantic_authority_for_legacy_repair(
            capability,
            journal_id,
            user_config_parent,
            deadline,
        )
        .await
    }

    /// Finish one journal-bound legacy repair before ordinary reads resume.
    pub async fn reconcile_legacy_repair(
        capability: &crate::constellation::facade::MaintainCapability,
        journal_id: &str,
        authorized: Option<&crate::constellation::authority::AuthorizedWorkspace>,
        deadline: std::time::Instant,
    ) -> anyhow::Result<()> {
        crate::db::legacy_repair::reconcile_legacy_repair(
            capability, journal_id, authorized, deadline,
        )
        .await
    }
    /// Reconcile canonical Markdown through the root-bound v5 transaction.
    ///
    /// Semantic authority is optional: without it this publishes only the
    /// canonical structural rows and leaves changed vectors pending. A grant,
    /// when supplied, is checked against the same opened source root.
    pub async fn reconcile_identity_v5_source(
        capability: &crate::constellation::facade::MaintainCapability,
        authorized: Option<&crate::constellation::authority::AuthorizedWorkspace>,
        deadline: std::time::Instant,
    ) -> anyhow::Result<Vec<IdentityV5ReconcileChange>> {
        use crate::constellation::authority::{ModelPolicy, Operation};
        if let Some(authorized) = authorized {
            authorized.authorize(Operation::CachedMaintenance)?;
        }
        let root = capability.opened_root()?;
        let workspace = capability.workspace();
        if let Some(authorized) = authorized
            && (!root.same_binding(authorized.maintenance_capability().opened_root()?)
                || root.persistent_identity()? != authorized.workspace_identity())
        {
            anyhow::bail!("source reconciliation authority does not match the held root");
        }
        let control = crate::constellation::runtime::DrainControl::never();
        loop {
            let owner = acquire_rooted_v5_owner(capability, deadline).await?;
            let guard =
                crate::workspace::lock::acquire_rooted_workspace_lock(&owner, deadline).await?;
            let index = guard.index_dir()?;
            if let Some(transaction) = migrate::pending_legacy_semantic_rebuild_rooted(&index)? {
                migrate::resume_legacy_semantic_rebuild_rooted(
                    capability,
                    authorized,
                    &owner,
                    &guard,
                    &transaction,
                    deadline,
                    &control,
                )
                .await?;
                continue;
            }
            let (capture, source) = migrate::capture_identity_v5_source_rooted(
                root,
                workspace,
                &mut crate::constellation::capture::CaptureBudget::until(deadline),
            )
            .await?;
            if let Some(authorized) = authorized
                && ModelPolicy::from_capture(&capture)? != *authorized.model_policy()
            {
                anyhow::bail!("captured model policy differs from the granted policy");
            }
            let marker = migrate::read_identity_v5_marker_rooted(&index)?.ok_or_else(|| {
                anyhow::anyhow!("source reconciliation requires a published identity-v5 index")
            })?;
            let writer = owner.open_legacy_writer(&guard).await?;
            let db = writer.connection(&guard)?;
            let before = rooted_identity_records(db).await?;
            let needs = migrate::identity_source_reconcile_needed_captured(
                db,
                &source,
                &marker,
                migrate::has_identity_delete_intents_rooted(&index, workspace)?,
            )
            .await?;
            if !needs {
                let (latest, after) = migrate::capture_identity_v5_source_rooted(
                    root,
                    workspace,
                    &mut crate::constellation::capture::CaptureBudget::until(deadline),
                )
                .await?;
                if after.source_digest != source.source_digest
                    || authorized.is_some_and(|authorization| {
                        ModelPolicy::from_capture(&latest)
                            .map_or(true, |policy| policy != *authorization.model_policy())
                    })
                {
                    anyhow::bail!(
                        "canonical source or authorized policy changed during reconciliation scan"
                    );
                }
                return Ok(Vec::new());
            }
            drop(writer);
            let transaction = migrate::prepare_legacy_semantic_rebuild_rooted(
                capability,
                authorized,
                &owner,
                &guard,
                migrate::RootedReconcileMode::Explicit,
                deadline,
                &control,
            )
            .await?;
            if !migrate::resume_legacy_semantic_rebuild_rooted(
                capability,
                authorized,
                &owner,
                &guard,
                &transaction,
                deadline,
                &control,
            )
            .await?
            {
                anyhow::bail!("explicit source reconciliation was discarded before publication");
            }
            let writer = owner.open_legacy_writer(&guard).await?;
            let after = rooted_identity_records(writer.connection(&guard)?).await?;
            let changes = identity_v5_reconcile_changes(before, after)?;
            drop(writer);
            drop(guard);
            drop(owner);
            #[cfg(test)]
            wait_at_identity_reconcile_test_boundary(workspace).await;
            return Ok(changes);
        }
    }

    /// Verify rooted v5 semantic readiness without modifying rows or obtaining a model.
    #[cfg(feature = "semantic-search")]
    pub async fn verify_identity_semantic_ready(
        authorized: &crate::constellation::authority::AuthorizedWorkspace,
        deadline: std::time::Instant,
    ) -> anyhow::Result<IdentitySemanticReadiness> {
        use crate::constellation::authority::{ModelPolicy, Operation};
        authorized.authorize(Operation::CachedMaintenance)?;
        let capability = authorized.maintenance_capability();
        let root = capability.opened_root()?;
        let workspace = capability.workspace();
        if root.persistent_identity()? != authorized.workspace_identity() {
            anyhow::bail!("semantic authorization does not match the held workspace");
        }
        let owner = acquire_rooted_v5_owner(capability, deadline).await?;
        let guard = crate::workspace::lock::acquire_rooted_workspace_lock(&owner, deadline).await?;
        let index = guard.index_dir()?;
        if migrate::pending_legacy_semantic_rebuild_rooted(&index)?.is_some()
            || migrate::has_identity_delete_intents_rooted(&index, workspace)?
        {
            anyhow::bail!("semantic readiness unavailable: source reconciliation is pending");
        }
        let (capture, source) = migrate::capture_identity_v5_source_rooted(
            root,
            workspace,
            &mut crate::constellation::capture::CaptureBudget::until(deadline),
        )
        .await?;
        if ModelPolicy::from_capture(&capture)? != *authorized.model_policy() {
            anyhow::bail!("semantic readiness policy differs from the captured workspace");
        }
        let marker = migrate::read_identity_v5_marker_rooted(&index)?
            .ok_or_else(|| anyhow::anyhow!("semantic readiness marker is missing"))?;
        let profile_control = crate::constellation::runtime::DrainControl::never();
        let profile = controlled_identity_profile(
            authorized.model_policy(),
            workspace,
            deadline,
            &profile_control,
        )
        .await?;
        if marker
            .embeddings
            .as_ref()
            .is_none_or(|recorded| recorded.profile_digest != profile.profile_digest)
            || marker
                .semantic
                .as_ref()
                .and_then(|semantic| semantic.active_profile_digest.as_deref())
                != Some(profile.profile_digest.as_str())
        {
            anyhow::bail!("semantic readiness profile is not current");
        }
        let writer = owner.open_legacy_writer(&guard).await?;
        let db = writer.connection(&guard)?;
        if migrate::identity_source_reconcile_needed_captured(db, &source, &marker, false).await? {
            anyhow::bail!("semantic readiness source has moved");
        }
        let table = db
            .open_table(migrate::IDENTITY_V5_ARTIFACTS_TABLE)
            .execute()
            .await?;
        let version = table.version().await?;
        let relations = db
            .open_table(migrate::IDENTITY_V5_RELATIONS_TABLE)
            .execute()
            .await?;
        let evidence = db
            .open_table(migrate::IDENTITY_V5_EVIDENCE_TABLE)
            .execute()
            .await?;
        let relations_version = relations.version().await?;
        let evidence_version = evidence.version().await?;
        let batches = collect_batches(table.query().execute().await?).await?;
        let mut expected: std::collections::BTreeSet<&str> = source
            .documents
            .iter()
            .map(|document| document.canonical_key.as_str())
            .collect();
        for batch in &batches {
            for row in 0..batch.num_rows() {
                if std::time::Instant::now() >= deadline {
                    anyhow::bail!("semantic readiness deadline exceeded");
                }
                let record = extract_record(batch, row)
                    .ok_or_else(|| anyhow::anyhow!("invalid semantic artifact row"))?;
                if !expected.remove(record.canonical_key.as_str()) {
                    anyhow::bail!("semantic readiness has a duplicate or unbound row");
                }
                verify_row_local_semantic_provenance(batch, row, &record, &profile)?;
            }
        }
        if !expected.is_empty() {
            anyhow::bail!("semantic readiness is missing source rows");
        }
        let (latest, after) = migrate::capture_identity_v5_source_rooted(
            root,
            workspace,
            &mut crate::constellation::capture::CaptureBudget::until(deadline),
        )
        .await?;
        if after.source_digest != source.source_digest
            || ModelPolicy::from_capture(&latest)? != *authorized.model_policy()
            || migrate::read_identity_v5_marker_rooted(&index)?.as_ref() != Some(&marker)
            || table.version().await? != version
            || relations.version().await? != relations_version
            || evidence.version().await? != evidence_version
        {
            anyhow::bail!("semantic readiness changed during verification");
        }
        guard.validate()?;
        Ok(IdentitySemanticReadiness {
            root: root.clone(),
            index_identity: index.identity()?,
            marker,
            workspace_identity: authorized.workspace_identity().to_owned(),
            source_digest: source.source_digest,
            config_digest: capture.config_digest().to_owned(),
            profile_digest: profile.profile_digest,
            snapshot_digest: profile.snapshot_digest,
            table_version: version,
            relations_version,
            evidence_version,
        })
    }

    /// Search a verified v5 observation through its private, exact-version reader.
    /// The query never obtains a model and rejects any later source/index movement.
    #[cfg(feature = "semantic-search")]
    pub async fn query_identity_semantic(
        authorized: &crate::constellation::authority::AuthorizedWorkspace,
        readiness: &IdentitySemanticReadiness,
        capture: &crate::constellation::capture::CanonicalSourceCapture,
        query: &str,
        limit: usize,
        deadline: std::time::Instant,
    ) -> anyhow::Result<Vec<VectorSearchHit>> {
        let query_control = crate::constellation::runtime::DrainControl::never();
        let _stop_on_drop = StopDrainOnDrop(query_control.clone());
        use crate::constellation::{
            authority::{ModelPolicy, Operation},
            read_backend::{ConfinedReadBackend, ReadStage},
        };
        authorized.authorize(Operation::CachedMaintenance)?;
        let capability = authorized.maintenance_capability();
        let root = capability.opened_root()?;
        let workspace = capability.workspace();
        if !root.same_binding(readiness.root())
            || authorized.workspace_identity() != readiness.workspace_identity()
            || !readiness.matches_capture(capture)?
            || ModelPolicy::from_capture(capture)? != *authorized.model_policy()
        {
            anyhow::bail!("semantic query does not match the verified source and authority");
        }
        let profile = controlled_identity_profile(
            authorized.model_policy(),
            workspace,
            deadline,
            &query_control,
        )
        .await?;
        if profile.profile_digest != readiness.profile_digest
            || profile.snapshot_digest != readiness.snapshot_digest
        {
            anyhow::bail!("semantic query model snapshot differs from the verified profile");
        }
        let stage = Arc::new(ReadStage::new(deadline));
        let index = root
            .dir()
            .open_dir_checked(std::ffi::OsStr::new("lance"), &|| stage.check())?
            .ok_or_else(|| anyhow::anyhow!("identity index disappeared"))?;
        if index.identity()? != readiness.index_identity
            || read_confined_identity_marker(&index, &stage)? != readiness.marker
        {
            anyhow::bail!("identity index changed after semantic verification");
        }
        let backend = Arc::new(ConfinedReadBackend::from_index_legacy(
            root,
            workspace,
            &index,
            stage.clone(),
        )?);
        let table =
            open_confined_identity_table(workspace, migrate::IDENTITY_V5_ARTIFACTS_TABLE, &backend)
                .await?;
        if table.version().await? != readiness.table_version {
            anyhow::bail!("identity artifact version changed after semantic verification");
        }
        table.checkout(readiness.table_version).await?;
        let policy = authorized.model_policy().clone();
        let worker_workspace = workspace.to_path_buf();
        let worker_profile = profile.clone();
        let input = vec![query.to_owned()];
        let worker = crate::embed::ModelWorkerControl::new();
        let child_worker = worker.clone();
        let worker_control = query_control.clone();
        let task = tokio::task::spawn_blocking(move || {
            migrate::embed_identity_batch_authorized_controlled(
                &policy,
                &worker_workspace,
                &worker_profile,
                &input,
                deadline,
                &child_worker,
                &worker_control,
            )
        });
        let _cancel_worker = CancelIdentityWorkerOnDrop(worker.clone());
        let mut vectors = crate::constellation::runtime::await_controlled_model_task(
            task,
            &worker,
            &query_control,
            deadline,
            "identity-v5 query inference",
        )
        .await?;
        let vector = vectors
            .pop()
            .ok_or_else(|| anyhow::anyhow!("query embedding is missing"))?;
        let rows = table
            .vector_search(vector.as_slice())?
            .distance_type(lancedb::DistanceType::Cosine)
            .limit(limit.max(1))
            .execute()
            .await?;
        let batches = collect_batches(rows).await?;
        let mut hits = Vec::new();
        for batch in &batches {
            for row in 0..batch.num_rows() {
                let record = extract_record(batch, row)
                    .ok_or_else(|| anyhow::anyhow!("vector query returned an invalid row"))?;
                verify_row_local_semantic_provenance(batch, row, &record, &profile)?;
                let distance = get_f32(batch, "_distance", row)
                    .filter(|value| value.is_finite())
                    .ok_or_else(|| anyhow::anyhow!("vector query returned an invalid distance"))?
                    as f64;
                hits.push(VectorSearchHit { record, distance });
            }
        }
        let (latest, _) = migrate::capture_identity_v5_source_rooted(
            root,
            workspace,
            &mut crate::constellation::capture::CaptureBudget::until(deadline),
        )
        .await?;
        if !readiness.matches_capture(&latest)?
            || ModelPolicy::from_capture(&latest)? != *authorized.model_policy()
            || read_confined_identity_marker(&index, &stage)? != readiness.marker
            || controlled_identity_profile(
                authorized.model_policy(),
                workspace,
                deadline,
                &query_control,
            )
            .await?
            .profile_digest
                != readiness.profile_digest
        {
            anyhow::bail!("semantic source, marker, or profile moved during query");
        }
        for (name, expected) in [
            (
                migrate::IDENTITY_V5_ARTIFACTS_TABLE,
                readiness.table_version,
            ),
            (
                migrate::IDENTITY_V5_RELATIONS_TABLE,
                readiness.relations_version,
            ),
            (
                migrate::IDENTITY_V5_EVIDENCE_TABLE,
                readiness.evidence_version,
            ),
        ] {
            if open_confined_identity_table(workspace, name, &backend)
                .await?
                .version()
                .await?
                != expected
            {
                anyhow::bail!("identity table changed during semantic query");
            }
        }
        let named = root
            .dir()
            .open_dir_checked(std::ffi::OsStr::new("lance"), &|| stage.check())?
            .ok_or_else(|| anyhow::anyhow!("identity index disappeared during semantic query"))?;
        if named.identity()? != readiness.index_identity {
            anyhow::bail!("identity index was replaced during semantic query");
        }
        stage.check()?;
        Ok(hits)
    }

    /// Reconcile and drain the v5 semantic backlog under a persisted grant.
    /// The caller releases its workspace lock before invoking this operation.
    pub async fn drain_identity_semantic_backlog(
        authorized: &crate::constellation::authority::AuthorizedWorkspace,
        deadline: std::time::Instant,
    ) -> anyhow::Result<()> {
        let control = crate::constellation::runtime::DrainControl::never();
        Self::drain_identity_semantic_backlog_controlled(authorized, deadline, &control).await
    }

    /// Like the one-shot drain, but a host can interrupt and reap its active child.
    pub async fn drain_identity_semantic_backlog_controlled(
        authorized: &crate::constellation::authority::AuthorizedWorkspace,
        deadline: std::time::Instant,
        control: &crate::constellation::runtime::DrainControl,
    ) -> anyhow::Result<()> {
        use crate::constellation::authority::Operation;
        authorized.authorize(Operation::CachedMaintenance)?;
        let capability = authorized.maintenance_capability();
        let root = capability.opened_root()?;
        let workspace = capability.workspace();
        if root.persistent_identity()? != authorized.workspace_identity() {
            anyhow::bail!("semantic authorization does not match the held workspace");
        }
        #[cfg(not(feature = "semantic-search"))]
        {
            let _ = (deadline, workspace, control);
            anyhow::bail!("configured semantic embedding backend is unavailable in this build");
        }
        #[cfg(feature = "semantic-search")]
        {
            use crate::constellation::authority::ModelPolicy;

            // A model acquisition can be performed only under the independent
            // ModelObtain grant; the runtime verifies the captured model policy.
            #[cfg(any(test, all(feature = "test-helpers", debug_assertions)))]
            let test_model = authorized.model_policy().model() == "forgeplan-test";
            #[cfg(not(any(test, all(feature = "test-helpers", debug_assertions))))]
            let test_model = false;
            if !test_model {
                crate::constellation::runtime::resolve_authorized_profile_controlled(
                    authorized, deadline, control,
                )
                .await?;
            }
            loop {
                if control.give_up().is_some() {
                    anyhow::bail!("semantic drain interrupted");
                }
                if std::time::Instant::now() >= deadline {
                    anyhow::bail!("semantic drain deadline exceeded");
                }
                let owner = acquire_rooted_v5_owner(capability, deadline).await?;
                let guard =
                    crate::workspace::lock::acquire_rooted_workspace_lock(&owner, deadline).await?;
                let index = guard.index_dir()?;
                if let Some(transaction) = migrate::pending_legacy_semantic_rebuild_rooted(&index)?
                {
                    migrate::resume_legacy_semantic_rebuild_rooted(
                        capability,
                        Some(authorized),
                        &owner,
                        &guard,
                        &transaction,
                        deadline,
                        control,
                    )
                    .await?;
                    continue;
                }
                let (capture, source) = migrate::capture_identity_v5_source_rooted(
                    root,
                    workspace,
                    &mut crate::constellation::capture::CaptureBudget::until(deadline),
                )
                .await?;
                if ModelPolicy::from_capture(&capture)? != *authorized.model_policy() {
                    anyhow::bail!("captured model policy differs from the granted policy");
                }
                let marker = migrate::read_identity_v5_marker_rooted(&index)?
                    .ok_or_else(|| anyhow::anyhow!("identity-v5 readiness is missing"))?;
                let writer = owner.open_legacy_writer(&guard).await?;
                let db = writer.connection(&guard)?;
                let has_intents = migrate::has_identity_delete_intents_rooted(&index, workspace)?;
                if migrate::identity_source_reconcile_needed_captured(
                    db,
                    &source,
                    &marker,
                    has_intents,
                )
                .await?
                {
                    drop(writer);
                    let transaction = migrate::prepare_legacy_semantic_rebuild_rooted(
                        capability,
                        Some(authorized),
                        &owner,
                        &guard,
                        migrate::RootedReconcileMode::Automatic,
                        deadline,
                        control,
                    )
                    .await?;
                    if !migrate::resume_legacy_semantic_rebuild_rooted(
                        capability,
                        Some(authorized),
                        &owner,
                        &guard,
                        &transaction,
                        deadline,
                        control,
                    )
                    .await?
                    {
                        anyhow::bail!(
                            "automatic semantic rebuild was discarded before publication"
                        );
                    }
                    continue;
                }
                let profile = controlled_identity_profile(
                    authorized.model_policy(),
                    workspace,
                    deadline,
                    control,
                )
                .await?;
                migrate::publish_identity_semantic_profile_rooted(&guard, &profile)?;
                let table = db
                    .open_table(migrate::IDENTITY_V5_ARTIFACTS_TABLE)
                    .execute()
                    .await?;
                let claim = claim_rooted_semantic_work(&table, &profile, deadline).await;
                writer.sync(&guard)?;
                let mut work = claim?;
                if work.is_empty() {
                    let (latest, after) = migrate::capture_identity_v5_source_rooted(
                        root,
                        workspace,
                        &mut crate::constellation::capture::CaptureBudget::until(deadline),
                    )
                    .await?;
                    if after.source_digest != source.source_digest
                        || ModelPolicy::from_capture(&latest)? != *authorized.model_policy()
                    {
                        continue;
                    }
                    return Ok(());
                }
                drop(table);
                drop(writer);
                drop(guard);
                drop(owner);
                let inputs = work
                    .iter_mut()
                    .map(|entry| std::mem::take(&mut entry.4))
                    .collect::<Vec<_>>();
                let policy = authorized.model_policy().clone();
                let inference_workspace = workspace.to_path_buf();
                let inference_profile = profile.clone();
                let worker_control = crate::embed::ModelWorkerControl::new();
                let child_control = worker_control.clone();
                let drain_control = control.clone();
                let task = tokio::task::spawn_blocking(move || {
                    migrate::embed_identity_batch_authorized_controlled(
                        &policy,
                        &inference_workspace,
                        &inference_profile,
                        &inputs,
                        deadline,
                        &child_control,
                        &drain_control,
                    )
                });
                let vectors = crate::constellation::runtime::await_controlled_model_task(
                    task,
                    &worker_control,
                    control,
                    deadline,
                    "identity-v5 semantic drain inference",
                )
                .await?;
                let owner = acquire_rooted_v5_owner(capability, deadline).await?;
                let guard =
                    crate::workspace::lock::acquire_rooted_workspace_lock(&owner, deadline).await?;
                let (latest, after) = migrate::capture_identity_v5_source_rooted(
                    root,
                    workspace,
                    &mut crate::constellation::capture::CaptureBudget::until(deadline),
                )
                .await?;
                if after.source_digest != source.source_digest
                    || ModelPolicy::from_capture(&latest)? != *authorized.model_policy()
                {
                    continue;
                }
                let index = guard.index_dir()?;
                let marker = migrate::read_identity_v5_marker_rooted(&index)?
                    .ok_or_else(|| anyhow::anyhow!("identity-v5 readiness disappeared"))?;
                if marker
                    .semantic
                    .as_ref()
                    .and_then(|semantic| semantic.active_profile_digest.as_deref())
                    != Some(profile.profile_digest.as_str())
                    || controlled_identity_profile(
                        authorized.model_policy(),
                        workspace,
                        deadline,
                        control,
                    )
                    .await?
                    .profile_digest
                        != profile.profile_digest
                {
                    anyhow::bail!("authorized semantic profile changed during inference");
                }
                let writer = owner.open_legacy_writer(&guard).await?;
                let db = writer.connection(&guard)?;
                if migrate::identity_source_reconcile_needed_captured(
                    db,
                    &after,
                    &marker,
                    migrate::has_identity_delete_intents_rooted(&index, workspace)?,
                )
                .await?
                {
                    continue;
                }
                let table = db
                    .open_table(migrate::IDENTITY_V5_ARTIFACTS_TABLE)
                    .execute()
                    .await?;
                let completion =
                    complete_rooted_semantic_work(&table, &profile, &work, vectors, deadline).await;
                writer.sync(&guard)?;
                completion?;
            }
        }
    }

    /// Insert a new artifact, returning its ID.
    ///
    /// Schema v5: the row is keyed by its canonical key. The insert is an
    /// upsert on that key (`merge_insert(&["canonical_key"])`) and the
    /// duplicate guard asks the key, not the display id — two documents may
    /// share a display alias, none may share a key.
    pub(crate) async fn create_artifact(
        &self,
        guard: &WorkspaceLock,
        artifact: &NewArtifact,
    ) -> anyhow::Result<String> {
        self.ensure_identity_v5_writable(guard)?;
        // Validate ID format — prevent path traversal and SQL injection
        if !artifact
            .id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-')
        {
            anyhow::bail!(
                "Invalid artifact ID '{}': must contain only alphanumeric characters and hyphens",
                artifact.id
            );
        }

        // The key the row is stored under. Never empty.
        let canonical_key = canonical_key_of(&artifact.canonical_key, &artifact.id, &artifact.body);

        // Guard: a canonical key is taken. The display id may repeat; the
        // key may not.
        if self
            .resolve_canonical_key(guard, &canonical_key)
            .await?
            .is_some()
        {
            anyhow::bail!(
                "Artifact '{}' already exists (canonical key '{}')",
                artifact.id,
                canonical_key
            );
        }

        let now = Utc::now().to_rfc3339();
        let batch = convert::artifact_to_batch(artifact, &now)?;
        let schema = schema::artifacts_schema();
        let reader = Box::new(RecordBatchIterator::new(vec![Ok(batch)], schema));
        let mut builder = self.artifacts.merge_insert(&["canonical_key"]);
        builder
            .when_matched_update_all(None)
            .when_not_matched_insert_all();
        builder.execute(reader).await.map_err(|e| {
            anyhow::anyhow!(
                "create_artifact: merge_insert failed for canonical key '{}': {}",
                canonical_key,
                e
            )
        })?;
        Ok(artifact.id.clone())
    }

    /// Get a single artifact by ID. Returns None if not found.
    ///
    /// The `id` argument is a *selector*: a canonical key, a display alias,
    /// or a legacy slug. It is resolved to the row's canonical key first
    /// (see [`Self::resolve_canonical_key`]) and the row is then read by
    /// `canonical_key = '…'` — the display id is an alias, never the key.
    ///
    /// PROB-074: wrapped in [`Self::with_retry_on_stale`] so the
    /// `forgeplan_link` MCP path (which calls this to validate source
    /// existence before writing the relation) does not surface a raw lance
    /// error when an external `forgeplan reindex` invalidated the handle
    /// between MCP-server startup and this call.
    pub async fn get_artifact(
        &self,
        permit: &dyn WorkspaceReadPermit,
        id: &str,
    ) -> anyhow::Result<Option<ArtifactSummary>> {
        permit.matches_workspace(&self.workspace)?;
        if !self.identity_v5 {
            return Ok(self
                .legacy_record(permit, id)
                .await?
                .map(|record| ArtifactSummary {
                    canonical_key: record.canonical_key,
                    id: record.id,
                    title: record.title,
                    kind: record.kind,
                    status: record.status,
                }));
        }
        self.with_retry_on_stale(permit, || async {
            let Some(key) = self.resolve_canonical_key(permit, id).await? else {
                return Ok(None);
            };
            let filter = format!("canonical_key = '{}'", key.replace('\'', "''"));
            let batches = collect_batches(
                self.artifacts
                    .query()
                    .only_if(filter.clone())
                    .execute()
                    .await?,
            )
            .await?;
            for batch in &batches {
                if batch.num_rows() == 0 {
                    continue;
                }
                if let Some(summary) = extract_summary(batch, 0) {
                    return Ok(Some(summary));
                }
            }
            Ok(None)
        })
        .await
    }

    /// List artifacts with optional kind/status filter.
    pub async fn list_artifacts(
        &self,
        permit: &dyn WorkspaceReadPermit,
        filter: Option<&ArtifactFilter>,
    ) -> anyhow::Result<Vec<ArtifactSummary>> {
        permit.matches_workspace(&self.workspace)?;
        if !self.identity_v5 {
            return Ok(self
                .list_records(permit, filter)
                .await?
                .into_iter()
                .map(|record| ArtifactSummary {
                    canonical_key: record.canonical_key,
                    id: record.id,
                    title: record.title,
                    kind: record.kind,
                    status: record.status,
                })
                .collect());
        }
        // Pre-build the SQL `only_if` predicate from the filter once so the
        // retry closure does not need to re-borrow the filter reference
        // (closure has `Fn` bound — PROB-074 fix).
        let predicate: Option<String> = filter.map(|f| {
            let mut conditions = Vec::new();
            if let Some(kind) = &f.kind {
                conditions.push(format!("kind = '{}'", kind.replace('\'', "''")));
            }
            if let Some(status) = &f.status {
                conditions.push(format!("status = '{}'", status.replace('\'', "''")));
            }
            conditions.join(" AND ")
        });

        self.with_retry_on_stale(permit, || async {
            let mut query = self.artifacts.query();
            if let Some(p) = predicate.as_deref()
                && !p.is_empty()
            {
                query = query.only_if(p);
            }
            let batches = collect_batches(query.execute().await?).await?;

            let mut results = Vec::new();
            for batch in &batches {
                for row in 0..batch.num_rows() {
                    if let Some(summary) = extract_summary(batch, row) {
                        results.push(summary);
                    }
                }
            }
            results.sort_by(|a, b| a.id.cmp(&b.id));
            Ok(results)
        })
        .await
    }

    /// Update artifact updated_at (and optionally status/title).
    ///
    /// The row is addressed by its canonical key; `id` is a selector.
    pub(crate) async fn update_artifact(
        &self,
        guard: &WorkspaceLock,
        id: &str,
        status: Option<&str>,
        title: Option<&str>,
    ) -> anyhow::Result<()> {
        self.ensure_identity_v5_writable(guard)?;
        let Some(key) = self.resolve_canonical_key(guard, id).await? else {
            anyhow::bail!("Artifact '{}' not found", id);
        };
        let now = Utc::now().to_rfc3339();
        let predicate = format!("canonical_key = '{}'", key.replace('\'', "''"));
        let mut builder = self
            .artifacts
            .update()
            .only_if(predicate)
            .column("updated_at", format!("'{}'", now));
        if let Some(s) = status {
            builder = builder.column("status", format!("'{}'", s.replace('\'', "''")));
        }
        if let Some(t) = title {
            builder = builder
                .column("title", format!("'{}'", t.replace('\'', "''")))
                .column("embedding", "NULL")
                .column("semantic_input_digest", "NULL")
                .column("semantic_profile_digest", "NULL")
                .column("semantic_vector_digest", "NULL")
                .column("semantic_job_id", "NULL")
                .column("semantic_attempt_token", "NULL")
                .column("semantic_state", "'pending'");
        }
        builder.execute().await?;
        Ok(())
    }

    /// Update the valid_until column of an artifact (ADR-005: renew).
    ///
    /// The row is addressed by its canonical key; `id` is a selector.
    pub(crate) async fn update_valid_until(
        &self,
        guard: &WorkspaceLock,
        id: &str,
        valid_until: &str,
    ) -> anyhow::Result<()> {
        self.ensure_identity_v5_writable(guard)?;
        let Some(key) = self.resolve_canonical_key(guard, id).await? else {
            anyhow::bail!("Artifact '{}' not found", id);
        };
        let now = Utc::now().to_rfc3339();
        let predicate = format!("canonical_key = '{}'", key.replace('\'', "''"));
        self.artifacts
            .update()
            .only_if(predicate)
            .column("updated_at", format!("'{}'", now))
            .column(
                "valid_until",
                format!("'{}'", valid_until.replace('\'', "''")),
            )
            .execute()
            .await?;
        Ok(())
    }

    /// Update the depth column of an artifact.
    ///
    /// The row is addressed by its canonical key; `id` is a selector.
    pub(crate) async fn update_depth(
        &self,
        guard: &WorkspaceLock,
        id: &str,
        depth: &str,
    ) -> anyhow::Result<()> {
        self.ensure_identity_v5_writable(guard)?;
        let Some(key) = self.resolve_canonical_key(guard, id).await? else {
            anyhow::bail!("Artifact '{}' not found", id);
        };
        let now = Utc::now().to_rfc3339();
        let predicate = format!("canonical_key = '{}'", key.replace('\'', "''"));
        self.artifacts
            .update()
            .only_if(predicate)
            .column("updated_at", format!("'{}'", now))
            .column("depth", format!("'{}'", depth.replace('\'', "''")))
            .execute()
            .await?;
        Ok(())
    }

    /// Update r_eff_score for an artifact. Verifies the artifact exists first.
    pub async fn update_r_eff_score(
        &self,
        guard: &WorkspaceLock,
        id: &str,
        score: f64,
    ) -> anyhow::Result<()> {
        self.ensure_identity_v5_writable(guard)?;
        let score = if score.is_nan() {
            0.0
        } else {
            score.clamp(0.0, 1.0)
        };
        // Verify artifact exists before update (LanceDB update is silent no-op on missing ID)
        if self.get_record(guard, id).await?.is_none() {
            anyhow::bail!("Cannot update R_eff: artifact '{}' not found", id);
        }
        let Some(key) = self.resolve_canonical_key(guard, id).await? else {
            anyhow::bail!("Cannot update R_eff: artifact '{}' not found", id);
        };
        let now = Utc::now().to_rfc3339();
        let predicate = format!("canonical_key = '{}'", key.replace('\'', "''"));
        self.artifacts
            .update()
            .only_if(predicate)
            .column("updated_at", format!("'{}'", now))
            .column("r_eff_score", format!("{score}"))
            .execute()
            .await?;
        Ok(())
    }

    /// Atomically replace the full row for an artifact via LanceDB's
    /// `merge_insert` upsert API. Used by list-column updates (tags) which
    /// LanceDB's SQL `update` path cannot express.
    ///
    /// Preserves existing `created_at`; callers should update `updated_at`
    /// on the record before calling.
    ///
    /// # Crash safety
    ///
    /// Prior to Sprint 13.3 audit fix H3 this routine performed
    /// `delete` followed by `add` as two separate awaits. If the process
    /// crashed between them — or the `add` failed — the artifact was
    /// permanently lost from the LanceDB index (only recoverable via
    /// `forgeplan scan-import` from the markdown source of truth).
    ///
    /// We now use `Table::merge_insert(&["canonical_key"])` with
    /// `when_matched_update_all` + `when_not_matched_insert_all`, which
    /// LanceDB executes as a single transactional operation against the
    /// underlying Lance dataset. Either the new row is committed or the
    /// previous row remains intact — there is no observable intermediate
    /// state. Concurrent merge_inserts on the same key are serialized by
    /// Lance's optimistic-concurrency commit loop with retries.
    ///
    /// Schema v5: the merge key is the canonical key, not the display id. Two
    /// documents may share a display alias; none may share a key.
    ///
    /// See Sprint 13.3 audit finding H3 for context.
    pub(crate) async fn replace_record(
        &self,
        guard: &WorkspaceLock,
        record: &ArtifactRecord,
    ) -> anyhow::Result<()> {
        self.ensure_identity_v5_writable(guard)?;
        validate_artifact_id(&record.id)?;
        let schema = schema::artifacts_schema();
        let tags_slices: Vec<&[String]> = vec![record.tags.as_slice()];
        let canonical_key = canonical_key_of(&record.canonical_key, &record.id, &record.body);
        let existing = collect_batches(
            self.artifacts
                .query()
                .only_if(format!(
                    "canonical_key = '{}'",
                    canonical_key.replace('\'', "''")
                ))
                .execute()
                .await?,
        )
        .await?;
        let mut old_row = None;
        for batch in &existing {
            for row in 0..batch.num_rows() {
                if old_row.replace(batch.slice(row, 1)).is_some() {
                    anyhow::bail!("duplicate canonical key '{canonical_key}'");
                }
            }
        }
        if let Some(vector) = &record.embedding {
            let previous = old_row.as_ref().and_then(|row| extract_record(row, 0));
            if previous.as_ref().is_none_or(|old| {
                old.title != record.title
                    || old.body != record.body
                    || old.embedding.as_ref() != Some(vector)
            }) {
                anyhow::bail!("cannot replace an artifact with an unbound semantic vector");
            }
            if old_row
                .as_ref()
                .and_then(|row| get_string(row, "semantic_state", 0))
                .as_deref()
                != Some("ready")
            {
                anyhow::bail!("cannot preserve a vector without ready row-local provenance");
            }
        }
        let semantic = |name: &str| -> Arc<dyn arrow_array::Array> {
            if record.embedding.is_some()
                && let Some(column) = old_row.as_ref().and_then(|row| row.column_by_name(name))
            {
                return column.clone();
            }
            Arc::new(StringArray::from(vec![if name == "semantic_state" {
                Some("pending")
            } else {
                None
            }]))
        };
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(StringArray::from(vec![record.id.as_str()])),
                Arc::new(StringArray::from(vec![record.kind.as_str()])),
                Arc::new(StringArray::from(vec![record.status.as_str()])),
                Arc::new(StringArray::from(vec![record.title.as_str()])),
                Arc::new(arrow_array::LargeStringArray::from(vec![
                    record.body.as_str(),
                ])),
                Arc::new(StringArray::from(vec![record.depth.as_str()])),
                Arc::new(StringArray::from(vec![record.author.as_deref()])),
                Arc::new(StringArray::from(vec![record.parent_epic.as_deref()])),
                Arc::new(Float64Array::from(vec![record.r_eff_score])),
                Arc::new(StringArray::from(vec![record.valid_until.as_deref()])),
                Arc::new(StringArray::from(vec![record.created_at.as_str()])),
                Arc::new(StringArray::from(vec![record.updated_at.as_str()])),
                Arc::new(StringArray::from(vec![record.body_hash.as_deref()])),
                convert::make_embedding_col_from_option(record.embedding.as_deref()),
                Arc::new(convert::build_tags_list_array(tags_slices)),
                Arc::new(StringArray::from(vec![canonical_key.as_str()])),
                semantic("semantic_input_digest"),
                semantic("semantic_profile_digest"),
                semantic("semantic_vector_digest"),
                semantic("semantic_job_id"),
                semantic("semantic_attempt_token"),
                semantic("semantic_state"),
            ],
        )?;

        let reader = Box::new(RecordBatchIterator::new(vec![Ok(batch)], schema));
        let mut builder = self.artifacts.merge_insert(&["canonical_key"]);
        builder
            .when_matched_update_all(None)
            .when_not_matched_insert_all();
        builder.execute(reader).await.map_err(|e| {
            anyhow::anyhow!(
                "replace_record: merge_insert failed for '{}' (canonical key '{}'): {}. \
                 Run `forgeplan scan-import` to rebuild the index from markdown if data is missing.",
                record.id,
                canonical_key,
                e
            )
        })?;
        Ok(())
    }

    /// Add tags to an existing artifact. Tags are canonicalized: trimmed,
    /// lowercased, spaces replaced with hyphens, non-alphanumeric/hyphen/=
    /// chars stripped. Deduplicated case-insensitively.
    ///
    /// PROB-026 fix: previously tags were stored as-is (case-sensitive,
    /// spaces allowed, no validation). Now canonicalized for consistent
    /// filtering and display.
    pub(crate) async fn add_tags(
        &self,
        guard: &WorkspaceLock,
        id: &str,
        new_tags: &[String],
    ) -> anyhow::Result<()> {
        let mut record = self
            .get_record(guard, id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Artifact '{}' not found", id))?;
        let before = record.tags.len();
        for t in new_tags {
            let canonical = canonicalize_tag(t);
            if !canonical.is_empty()
                && !record
                    .tags
                    .iter()
                    .any(|x| x.eq_ignore_ascii_case(&canonical))
            {
                record.tags.push(canonical);
            }
        }
        if record.tags.len() == before {
            return Ok(());
        }
        record.updated_at = Utc::now().to_rfc3339();
        self.replace_record(guard, &record).await
    }

    /// Remove the given tags from an existing artifact. Unknown tags are
    /// silently ignored. Returns error if the artifact does not exist.
    pub(crate) async fn remove_tags(
        &self,
        guard: &WorkspaceLock,
        id: &str,
        to_remove: &[String],
    ) -> anyhow::Result<()> {
        let mut record = self
            .get_record(guard, id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Artifact '{}' not found", id))?;
        let before = record.tags.len();
        record.tags.retain(|t| !to_remove.iter().any(|r| r == t));
        if record.tags.len() == before {
            return Ok(());
        }
        record.updated_at = Utc::now().to_rfc3339();
        self.replace_record(guard, &record).await
    }

    /// List artifacts matching a tag filter.
    ///
    /// Filter syntax:
    /// - `"key=value"` → matches artifacts whose tags contain exactly that string.
    /// - `"key"` → matches any tag equal to `"key"` or starting with `"key="`.
    ///
    /// Matching is done Rust-side after a full scan (LanceDB list column
    /// filtering is not uniformly supported).
    pub async fn list_by_tag(
        &self,
        permit: &dyn WorkspaceReadPermit,
        tag_filter: &str,
    ) -> anyhow::Result<Vec<ArtifactRecord>> {
        let all = self.list_records(permit, None).await?;
        let matched: Vec<ArtifactRecord> = all
            .into_iter()
            .filter(|r| crate::search::filter::has_tag_predicate(&r.tags, tag_filter))
            .collect();
        Ok(matched)
    }

    /// Delete an artifact by ID.
    ///
    /// The row is addressed by its canonical key; `id` is a selector.
    pub(crate) async fn delete_artifact(
        &self,
        guard: &WorkspaceLock,
        id: &str,
    ) -> anyhow::Result<()> {
        self.ensure_identity_v5_writable(guard)?;
        validate_artifact_id(id)?;
        let Some(key) = self.resolve_canonical_key(guard, id).await? else {
            anyhow::bail!("Artifact '{}' not found", id);
        };
        let predicate = format!("canonical_key = '{}'", key.replace('\'', "''"));
        self.artifacts.delete(&predicate).await?;
        Ok(())
    }

    /// Add a relation between two artifacts. Rejects duplicates.
    ///
    /// Schema v5: `source_id` and `target_id` hold **canonical keys**. Both
    /// endpoints are resolved through the shared resolver, so a caller that
    /// holds a display alias still writes a keyed edge. A target that names
    /// no row in this workspace — a forward reference, a qualified
    /// `KEY@qualifier` cross-source ref — keeps its declared bytes: it is an
    /// edge with a diagnostic, not a dropped row.
    pub(crate) async fn add_relation(
        &self,
        guard: &WorkspaceLock,
        source: &str,
        target: &str,
        relation: &str,
    ) -> anyhow::Result<()> {
        self.ensure_identity_v5_writable(guard)?;
        validate_artifact_id(source)?;
        // The target may be a qualified cross-source ref (`KEY@qualifier`,
        // stage 4) — stored verbatim, never resolved against this store.
        validate_link_target(target)?;
        let source_key = self.resolve_endpoint(guard, source).await?;
        let target_key = self.resolve_endpoint(guard, target).await?;
        // Self-link guard (PROB-019)
        if source_key.eq_ignore_ascii_case(&target_key) {
            anyhow::bail!("Self-link not allowed: {} cannot link to itself", source);
        }

        // Dedup: check if relation already exists
        let existing = self.get_relations(guard, &source_key).await?;
        let duplicate = existing
            .iter()
            .any(|(t, r)| t.eq_ignore_ascii_case(&target_key) && r == relation);
        if duplicate {
            anyhow::bail!(
                "Relation already exists: {} --{}--> {}",
                source,
                relation,
                target
            );
        }

        let now = Utc::now().to_rfc3339();
        let batch = convert::relation_to_batch(&source_key, &target_key, relation, &now)?;

        self.relations.add(vec![batch]).execute().await?;
        Ok(())
    }

    /// The canonical key an edge endpoint is stored under.
    ///
    /// A qualified cross-source ref (`KEY@qualifier`) is not a selector at
    /// all and keeps its declared bytes. Every other endpoint resolves to
    /// the key of the row it names, or keeps its declared bytes when it names
    /// no row — a forward reference stays an edge instead of disappearing.
    async fn resolve_endpoint(
        &self,
        permit: &dyn WorkspaceReadPermit,
        endpoint: &str,
    ) -> anyhow::Result<String> {
        permit.matches_workspace(&self.workspace)?;
        if endpoint.contains('@') {
            return Ok(endpoint.to_string());
        }
        let candidates = self.alias_candidates(permit).await?;
        if let Some(found) =
            crate::artifact::canonical_key::resolve_structural_target(endpoint, &candidates)?
        {
            return Ok(found.identity.canonical_key);
        }
        // The row is not written yet, but the document may be: a bulk
        // reindex writes the rows in file order and a link may name a
        // document that comes later. The workspace knows the key, so the
        // edge is stored under it instead of under a display id that no
        // key-based query can match.
        let documents = workspace_documents(&self.workspace).await?;
        let candidates = crate::artifact::documents::candidates_from_documents(&documents);
        Ok(
            crate::artifact::canonical_key::resolve_structural_target(endpoint, &candidates)?
                .map(|found| found.identity.canonical_key)
                .unwrap_or_else(|| endpoint.to_string()),
        )
    }

    /// Remove ALL relations where artifact is source or target (cascade on delete).
    ///
    /// Schema v5: the endpoints are canonical keys, so the comparison is
    /// exact — a canonical key is lowercase by construction and the old
    /// `lower()` folding would only hide a mismatch.
    pub(crate) async fn delete_relations_for_artifact(
        &self,
        guard: &WorkspaceLock,
        id: &str,
    ) -> anyhow::Result<()> {
        self.ensure_identity_v5_writable(guard)?;
        validate_artifact_id(id)?;
        let key = self.resolve_endpoint(guard, id).await?;
        let filter = format!(
            "source_id = '{}' OR target_id = '{}'",
            key.replace('\'', "''"),
            key.replace('\'', "''")
        );
        self.relations.delete(&filter).await?;
        Ok(())
    }

    /// Remove a specific relation between two artifacts.
    pub(crate) async fn delete_relation(
        &self,
        guard: &WorkspaceLock,
        source: &str,
        target: &str,
        relation: &str,
    ) -> anyhow::Result<()> {
        self.ensure_identity_v5_writable(guard)?;
        let source_key = self.resolve_endpoint(guard, source).await?;
        let target_key = self.resolve_endpoint(guard, target).await?;
        let filter = format!(
            "source_id = '{}' AND target_id = '{}' AND relation_type = '{}'",
            source_key.replace('\'', "''"),
            target_key.replace('\'', "''"),
            relation.replace('\'', "''"),
        );
        self.relations.delete(&filter).await?;
        Ok(())
    }

    /// Get all relations for an artifact (as source).
    /// Returns Vec<(target_id, relation_type)>.
    ///
    /// Schema v5: `source_id` holds the source's canonical key, so the
    /// selector is resolved to that key before the filter is built.
    ///
    /// PROB-074: wrapped in [`Self::with_retry_on_stale`] so
    /// `forgeplan_graph`, `forgeplan_score`, and other callers that hit
    /// the relations table do not surface a raw lance error when the handle
    /// is stale after an external `forgeplan reindex`. Filter string is
    /// pre-built outside the closure (borrowck: `Fn` bound requires
    /// captured values to be `Clone`-able or pre-computed strings).
    pub async fn get_relations(
        &self,
        permit: &dyn WorkspaceReadPermit,
        id: &str,
    ) -> anyhow::Result<Vec<(String, String)>> {
        permit.matches_workspace(&self.workspace)?;
        if !self.identity_v5 {
            let Some(key) = self.resolve_canonical_key(permit, id).await? else {
                return Ok(Vec::new());
            };
            return Ok(self
                .get_all_relations(permit)
                .await?
                .into_iter()
                .filter_map(|(source, target, relation)| {
                    (source == key).then_some((target, relation))
                })
                .collect());
        }
        let source_key = self.resolve_endpoint(permit, id).await?;
        let filter = format!("source_id = '{}'", source_key.replace('\'', "''"));
        self.with_retry_on_stale(permit, || async {
            let batches = collect_batches(
                self.relations
                    .query()
                    .only_if(filter.clone())
                    .execute()
                    .await?,
            )
            .await?;

            let mut results = Vec::new();
            for batch in &batches {
                let target_col = batch
                    .column_by_name("target_id")
                    .and_then(|c| c.as_any().downcast_ref::<StringArray>());
                let rel_col = batch
                    .column_by_name("relation_type")
                    .and_then(|c| c.as_any().downcast_ref::<StringArray>());

                if let (Some(targets), Some(rels)) = (target_col, rel_col) {
                    for i in 0..batch.num_rows() {
                        if !targets.is_null(i) && !rels.is_null(i) {
                            results.push((targets.value(i).to_string(), rels.value(i).to_string()));
                        }
                    }
                }
            }
            Ok(results)
        })
        .await
    }

    /// The record's frontmatter map **with its real links merged in**.
    ///
    /// #446. [`ArtifactRecord::frontmatter_map`] rebuilds a frontmatter from
    /// the record's columns, and the record has no link columns — so the map
    /// it returns never carries a `links` key. Every rule that compares
    /// something against `extract_frontmatter_link_targets(fm)` was therefore
    /// comparing against an empty set, and `body-links-drift` fired on every
    /// artifact whose `## Related Artifacts` table named anything at all,
    /// including targets that were correctly linked. The warning could not be
    /// silenced by doing the right thing, only by deleting the table.
    ///
    /// Links come from the relations table — the same source `forgeplan graph`
    /// renders and `forgeplan link` writes — so the warning now agrees with
    /// what the user can check by eye.
    ///
    pub async fn frontmatter_map_with_links(
        &self,
        permit: &dyn WorkspaceReadPermit,
        record: &ArtifactRecord,
    ) -> anyhow::Result<BTreeMap<String, serde_yaml::Value>> {
        // The edges are held under the canonical key; the display id is an
        // alias two documents may share. Reading them by the alias would give
        // this rule an empty set and make it warn on a correctly linked
        // document — the very failure #446 describes.
        let key = if record.canonical_key.trim().is_empty() {
            record.id.as_str()
        } else {
            record.canonical_key.as_str()
        };
        let relations = self.get_relations(permit, key).await?;
        Ok(frontmatter_map_with_links_from(record, &relations))
    }

    /// Get incoming relations where this artifact is the TARGET.
    /// Returns Vec<(source_id, relation_type)>.
    ///
    /// Schema v5: `target_id` holds the target's canonical key, so the
    /// selector is resolved to that key before the filter is built.
    ///
    /// PROB-074: wrapped in [`Self::with_retry_on_stale`] — same rationale
    /// as [`Self::get_relations`]. Filter pre-built outside the closure.
    pub async fn get_incoming_relations(
        &self,
        permit: &dyn WorkspaceReadPermit,
        id: &str,
    ) -> anyhow::Result<Vec<(String, String)>> {
        permit.matches_workspace(&self.workspace)?;
        if !self.identity_v5 {
            let Some(key) = self.resolve_canonical_key(permit, id).await? else {
                return Ok(Vec::new());
            };
            return Ok(self
                .get_all_relations(permit)
                .await?
                .into_iter()
                .filter_map(|(source, target, relation)| {
                    (target == key).then_some((source, relation))
                })
                .collect());
        }
        let target_key = self.resolve_endpoint(permit, id).await?;
        let filter = format!("target_id = '{}'", target_key.replace('\'', "''"));
        self.with_retry_on_stale(permit, || async {
            let batches = collect_batches(
                self.relations
                    .query()
                    .only_if(filter.clone())
                    .execute()
                    .await?,
            )
            .await?;

            let mut results = Vec::new();
            for batch in &batches {
                let source_col = batch
                    .column_by_name("source_id")
                    .and_then(|c| c.as_any().downcast_ref::<StringArray>());
                let rel_col = batch
                    .column_by_name("relation_type")
                    .and_then(|c| c.as_any().downcast_ref::<StringArray>());

                if let (Some(sources), Some(rels)) = (source_col, rel_col) {
                    for i in 0..batch.num_rows() {
                        if !sources.is_null(i) && !rels.is_null(i) {
                            results.push((sources.value(i).to_string(), rels.value(i).to_string()));
                        }
                    }
                }
            }
            Ok(results)
        })
        .await
    }

    // -----------------------------------------------------------------------
    // Full-record methods (ArtifactRecord)
    // -----------------------------------------------------------------------

    /// Get a single artifact by ID as a full record. Returns None if not found.
    ///
    /// The `id` argument is a *selector* — a canonical key, a display alias,
    /// or a legacy slug. It is resolved to the row's canonical key and the
    /// row is then read by `canonical_key = '…'`.
    ///
    /// PROB-074: wrapped in [`Self::with_retry_on_stale`] so an external
    /// `forgeplan reindex` that invalidated this handle's manifest does
    /// not surface as a `lance error: Not found` on the next read.
    pub async fn get_record(
        &self,
        permit: &dyn WorkspaceReadPermit,
        id: &str,
    ) -> anyhow::Result<Option<ArtifactRecord>> {
        permit.matches_workspace(&self.workspace)?;
        if !self.identity_v5 {
            return self.legacy_record(permit, id).await;
        }
        self.with_retry_on_stale(permit, || async {
            let Some(key) = self.resolve_canonical_key(permit, id).await? else {
                return Ok(None);
            };
            let filter = format!("canonical_key = '{}'", key.replace('\'', "''"));
            let batches = collect_batches(
                self.artifacts
                    .query()
                    .only_if(filter.clone())
                    .execute()
                    .await?,
            )
            .await?;
            for batch in &batches {
                if batch.num_rows() == 0 {
                    continue;
                }
                if let Some(record) = extract_record(batch, 0) {
                    return Ok(Some(record));
                }
            }
            Ok(None)
        })
        .await
    }
    /// Fetch a record by an already-resolved canonical key. Unlike
    /// [`Self::get_record`], this method never interprets the key as a selector.
    pub async fn get_record_by_canonical_key(
        &self,
        permit: &dyn WorkspaceReadPermit,
        canonical_key: &str,
    ) -> anyhow::Result<Option<ArtifactRecord>> {
        permit.matches_workspace(&self.workspace)?;
        if !self.identity_v5 {
            return self.legacy_record(permit, canonical_key).await;
        }
        self.with_retry_on_stale(permit, || async {
            let filter = format!("canonical_key = '{}'", canonical_key.replace('\'', "''"));
            let batches =
                collect_batches(self.artifacts.query().only_if(filter).execute().await?).await?;
            for batch in &batches {
                for row in 0..batch.num_rows() {
                    let Some(record) = extract_record(batch, row) else {
                        continue;
                    };
                    if record.canonical_key == canonical_key {
                        return Ok(Some(record));
                    }
                }
            }
            Ok(None)
        })
        .await
    }

    /// Resolve a user-supplied id-like input to the display id of the
    /// document it names.
    ///
    /// ADR-030: the selection is made by the shared resolver
    /// ([`Self::resolve_canonical_key`]) — the one the capture side uses —
    /// so this function and [`Self::resolve_canonical_key`] can never
    /// disagree about which document a selector names. The value returned
    /// here is that document's **display id**, because that is what the
    /// callers print; the document's identity is its canonical key.
    ///
    /// Accepts the shapes the shared resolver accepts:
    /// (0) the canonical key itself (`prd-auth-system`) — matched exactly
    /// (SPEC-009 rule 2);
    /// (a) the display alias in any shape (`PRD-074`, `prd-074`, `Prd-74` —
    /// case-insensitive prefix, trailing digits zero-padded to 3 width),
    /// which also covers kinds whose ids are not `KIND-NNN` shaped, notably
    /// Memory (`mem-<slugified-text>`, issue #411);
    /// (b) nothing else. A selector that names more than one document is an
    /// ambiguity, not a winner, and resolves to nothing.
    ///
    /// Returns `Ok(None)` when the selector names no artifact, and
    /// `Ok(Some(display_id))` — the value of the `id` column — otherwise.
    ///
    /// # Performance
    /// Every path goes through one resolution pass over the index's own
    /// (id, canonical_key, title) columns: a columnar read of two small
    /// columns, not a body scan. It replaced the old case-insensitive slug
    /// scan over every record of one kind.
    pub async fn resolve_id(
        &self,
        permit: &dyn WorkspaceReadPermit,
        input: &str,
    ) -> anyhow::Result<Option<String>> {
        permit.matches_workspace(&self.workspace)?;
        // Audit Phase 1.5 M1: trim whitespace from copy-paste / LLM input.
        let input = input.trim();
        if input.is_empty() {
            return Ok(None);
        }

        // ---- Path 0: the shared resolver decides (issue #411) ----
        // `get_record` resolves the selector through the shared resolver and
        // then reads the row by its canonical key. One call therefore
        // answers for every shape the resolver knows: the canonical key
        // itself, the display alias in any casing, and kinds whose ids are
        // not `KIND-NNN` shaped (Memory, `mem-<slugified-text>` — issue
        // #411), without granting Memory a lifecycle, required sections, or
        // any validation weight.
        //
        // Uses the TRIMMED input: the resolver trims too, so the Phase 1.5
        // M1 contract ("  PRD-074  " resolves) holds on this path.
        if let Some(rec) = self.get_record(permit, input).await? {
            return Ok(Some(rec.id));
        }

        // ---- Path 1: display id form (KIND-NNN) ----
        // Accept any case for prefix; trailing digits as u32. The
        // zero-padded form is asked of the SAME shared resolver, so this
        // path cannot pick a different row than Path 0 would.
        // Audit Phase 1.5 H2: when input shape is unambiguously display-id
        // (alpha prefix + digit suffix + valid kind), do NOT fall through
        // on miss — a digit-only suffix cannot be a slug, so no other
        // shape can match it.
        if let Some((prefix, rest)) = input.split_once('-')
            && !prefix.is_empty()
            && !rest.is_empty()
            && rest.chars().all(|c| c.is_ascii_digit())
            && prefix.chars().all(|c| c.is_ascii_alphabetic())
            && let Ok(num) = rest.parse::<u32>()
        {
            // Validate prefix maps to a real kind before hitting DB.
            let prefix_lower = prefix.to_ascii_lowercase();
            if crate::artifact::types::ArtifactKind::from_slug_prefix(&prefix_lower).is_some() {
                let normalized = format!("{}-{num:03}", prefix.to_uppercase());
                if let Some(rec) = self.get_record(permit, &normalized).await? {
                    return Ok(Some(rec.id));
                }
                // Display-id shape with valid kind but DB miss: the input
                // cannot match any other shape either.
                return Ok(None);
            }
        }

        // ---- Path 2: the slug form is the canonical key ----
        //
        // ADR-030: a document's slug IS its canonical key, and the shared
        // resolver matches a key exactly (SPEC-009 rule 2). Path 0 already
        // asked that resolver, so a slug resolves here by the same answer
        // every other selector gets.
        //
        // The old case-insensitive slug scan is gone on purpose: it was a
        // SECOND set of selection rules, and a selector it accepted while
        // `resolve_canonical_key` rejected it made the two resolvers
        // disagree about which document a selector names.
        Ok(None)
    }

    /// List artifacts as full records with optional kind/status filter.
    ///
    /// PROB-074: wrapped in [`Self::with_retry_on_stale`] so external
    /// reindex doesn't break long-running daemons (MCP server).
    pub async fn list_records(
        &self,
        permit: &dyn WorkspaceReadPermit,
        filter: Option<&ArtifactFilter>,
    ) -> anyhow::Result<Vec<ArtifactRecord>> {
        permit.matches_workspace(&self.workspace)?;
        let predicate: Option<String> = filter.map(|f| {
            let mut conditions = Vec::new();
            if let Some(kind) = &f.kind {
                conditions.push(format!("kind = '{}'", kind.replace('\'', "''")));
            }
            if let Some(status) = &f.status {
                conditions.push(format!("status = '{}'", status.replace('\'', "''")));
            }
            conditions.join(" AND ")
        });

        let legacy_candidates = if self.identity_v5 {
            None
        } else {
            Some(self.alias_candidates(permit).await?)
        };
        self.with_retry_on_stale(permit, || async {
            let mut query = self.artifacts.query();
            if let Some(p) = predicate.as_deref()
                && !p.is_empty()
            {
                query = query.only_if(p);
            }
            let batches = collect_batches(query.execute().await?).await?;

            let mut results = Vec::new();
            for batch in &batches {
                for row in 0..batch.num_rows() {
                    let mut record = extract_record(batch, row)
                        .ok_or_else(|| anyhow::anyhow!("artifact row has no id"))?;
                    if let Some(candidates) = &legacy_candidates {
                        let matches = candidates
                            .iter()
                            .filter(|candidate| candidate.display_id == record.id)
                            .count();
                        if matches != 1 {
                            if let Err(problem) = resolve_artifact(&record.id, candidates) {
                                return Err(anyhow::Error::new(problem).context(
                                    "legacy artifact census is ambiguous; plan identity repair with forgeplan reconcile-ids --plan-out",
                                ));
                            }
                            return Err(anyhow::Error::new(
                                crate::artifact::canonical_key::ResolveError::IncompleteCapture {
                                    message: format!("legacy artifact '{}' has no unique canonical document", record.id),
                                },
                            ));
                        }
                        let resolved =
                            resolve_artifact(&record.id, candidates)?.ok_or_else(|| {
                                anyhow::anyhow!("legacy artifact '{}' has no document", record.id)
                            })?;
                        record.canonical_key = resolved.identity.canonical_key;
                        if results
                            .iter()
                            .any(|existing: &ArtifactRecord| existing.id == record.id)
                        {
                            anyhow::bail!(
                                "legacy index contains duplicate rows for '{}'",
                                record.id
                            );
                        }
                    }
                    results.push(record);
                }
            }
            results.sort_by(|a, b| a.id.cmp(&b.id));
            Ok(results)
        })
        .await
    }

    /// Search artifacts by body/title content using case-insensitive substring match.
    ///
    /// LanceDB SQL may not support LIKE on LargeUtf8, so this does a full scan
    /// and filters in Rust for maximum compatibility.
    pub async fn search_body(
        &self,
        permit: &dyn WorkspaceReadPermit,
        query: &str,
        kind_filter: Option<&str>,
    ) -> anyhow::Result<Vec<ArtifactRecord>> {
        let filter = kind_filter.map(|k| ArtifactFilter {
            kind: Some(k.to_string()),
            status: None,
        });
        let all = self.list_records(permit, filter.as_ref()).await?;

        let query_lower = query.to_lowercase();
        let results = all
            .into_iter()
            .filter(|r| {
                r.title.to_lowercase().contains(&query_lower)
                    || r.body.to_lowercase().contains(&query_lower)
            })
            .collect();
        Ok(results)
    }

    /// Verify the complete canonical source and every indexed vector without
    /// repairing, writing, or downloading a model. The caller must certify the
    /// surrounding logical read attempt before returning any result.
    #[cfg(feature = "semantic-search")]
    pub async fn verify_semantic_read_ready(
        &self,
        permit: &dyn WorkspaceReadPermit,
    ) -> anyhow::Result<()> {
        permit.matches_workspace(&self.workspace)?;
        if self.identity_generation_changed(permit)? {
            anyhow::bail!("semantic freshness unavailable: identity generation changed");
        }
        let lance = self.workspace.join("lance");
        let marker = migrate::read_identity_v5_marker(&lance)?.ok_or_else(|| {
            anyhow::anyhow!("semantic freshness unavailable: no verified identity profile")
        })?;
        let profile = marker.embeddings.as_ref().ok_or_else(|| {
            anyhow::anyhow!("semantic freshness unavailable: no verified embedding profile")
        })?;
        verify_manifests(&lance, &[&marker.artifacts_table]).await?;
        let path = lance.join(format!("{}.lance", marker.artifacts_table));
        let pinned = crate::constellation::lance_tables::open_existing_native_table(
            &path,
            &marker.artifacts_table,
        )
        .await?;
        let version = pinned.version().await?;
        pinned.checkout(version).await?;
        let (digest, relation_version) = self
            .verify_semantic_snapshot(&pinned, profile, &marker)
            .await?;
        self.verify_semantic_snapshot_unchanged(&marker, version, relation_version, &digest)
            .await
    }

    #[cfg(feature = "semantic-search")]
    async fn verify_semantic_snapshot(
        &self,
        pinned: &Table,
        profile: &migrate::IdentityV5EmbeddingProvenance,
        marker: &migrate::IdentityV5Marker,
    ) -> anyhow::Result<(String, u64)> {
        if migrate::pending_legacy_semantic_rebuild(&self.workspace)?.is_some()
            || migrate::has_identity_delete_intents(&self.workspace)?
        {
            anyhow::bail!("semantic freshness unavailable: canonical reconciliation is pending");
        }
        migrate::validate_current_embedding_profile(&self.workspace, profile)
            .map_err(|error| anyhow::anyhow!("semantic freshness unavailable: {error}"))?;
        let source = migrate::read_identity_v5_source(&self.workspace).await?;
        let report = migrate::verify_identity_v5_source(&source);
        if report.is_blocked() {
            anyhow::bail!(
                "semantic freshness unavailable: canonical source is ambiguous or unmappable"
            );
        }
        let candidates = migrate::identity_v5_candidates(&source);
        let mut expected: BTreeMap<_, _> = source
            .documents
            .iter()
            .map(|document| (document.canonical_key.as_str(), document))
            .collect();
        let batches = collect_batches(pinned.query().execute().await?).await?;
        for batch in &batches {
            for row in 0..batch.num_rows() {
                let key = required_utf8(batch, row, "artifacts", "canonical_key")?;
                required_utf8(batch, row, "artifacts", "title")?;
                required_large_utf8(batch, row, "artifacts", "body")?;
                let document = expected.remove(key).ok_or_else(|| {
                    anyhow::anyhow!(
                        "semantic freshness unavailable: extra or duplicate indexed key '{key}'"
                    )
                })?;
                let record = extract_record(batch, row).ok_or_else(|| {
                    anyhow::anyhow!("semantic freshness unavailable: invalid indexed row")
                })?;
                let parent = document
                    .parent_epic
                    .as_deref()
                    .map(|value| migrate::resolve_reference(&candidates, value))
                    .transpose()?;
                // The frontmatter parser strips LF separators, so normalize
                // CRLF before parsing rather than trimming the resulting body.
                let normalized_source = if document.full_text.contains("\r\n") {
                    std::borrow::Cow::Owned(document.full_text.replace("\r\n", "\n"))
                } else {
                    std::borrow::Cow::Borrowed(document.full_text.as_str())
                };
                let (frontmatter, source_body) =
                    crate::artifact::frontmatter::parse_frontmatter_borrowed(&normalized_source)
                        .map_err(|error| {
                            anyhow::anyhow!(
                                "semantic freshness unavailable: invalid frontmatter: {error}"
                            )
                        })?;
                let declared_timestamp = |primary: &str, alias: &str| {
                    frontmatter
                        .get(primary)
                        .and_then(|value| value.as_str())
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .or_else(|| {
                            frontmatter
                                .get(alias)
                                .and_then(|value| value.as_str())
                                .map(str::trim)
                                .filter(|value| !value.is_empty())
                        })
                };
                let declared_created = declared_timestamp("created_at", "created");
                let declared_updated = declared_timestamp("updated_at", "updated");
                let source_tags: std::collections::BTreeSet<_> = document.tags.iter().collect();
                let indexed_tags: std::collections::BTreeSet<_> = record.tags.iter().collect();
                if record.canonical_key != key
                    || record.id != document.display_id
                    || record.title != document.title
                    || (semantic_canonical_body(&record.body)
                        != semantic_canonical_body(&document.full_text)
                        && semantic_canonical_body(&record.body)
                            != semantic_canonical_body(source_body))
                    || record.kind != document.kind
                    || record.status != document.status
                    || record.depth != document.depth
                    || record.author != document.author
                    || record.valid_until != document.valid_until
                    || record.parent_epic != parent
                    || declared_created.is_some_and(|value| value != record.created_at.as_str())
                    || declared_updated.is_some_and(|value| value != record.updated_at.as_str())
                    || indexed_tags != source_tags
                // body_hash and r_eff_score are derived index fields, not
                // canonical frontmatter; row-local provenance covers the vector.
                {
                    anyhow::bail!(
                        "semantic freshness unavailable: canonical document '{key}' changed"
                    );
                }
                verify_row_local_semantic_provenance(batch, row, &record, profile)
                    .map_err(|error| anyhow::anyhow!("semantic freshness unavailable: {error}"))?;
            }
        }
        if !expected.is_empty() {
            anyhow::bail!(
                "semantic freshness unavailable: canonical documents are missing from the index"
            );
        }
        let mut expected_edges = std::collections::BTreeSet::new();
        for document in &source.documents {
            for (target, relation) in &document.links {
                expected_edges.insert((
                    document.canonical_key.clone(),
                    migrate::resolve_reference(&candidates, target)?,
                    relation.clone(),
                ));
            }
        }
        let lance = self.workspace.join("lance");
        verify_manifests(&lance, &[&marker.relations_table]).await?;
        let path = lance.join(format!("{}.lance", marker.relations_table));
        let relations = crate::constellation::lance_tables::open_existing_native_table(
            &path,
            &marker.relations_table,
        )
        .await?;
        let relation_version = relations.version().await?;
        relations.checkout(relation_version).await?;
        let mut actual_edges = std::collections::BTreeSet::new();
        for batch in collect_batches(relations.query().execute().await?).await? {
            for row in 0..batch.num_rows() {
                let edge = (
                    required_utf8(&batch, row, "relations", "source_id")?.to_string(),
                    required_utf8(&batch, row, "relations", "target_id")?.to_string(),
                    required_utf8(&batch, row, "relations", "relation_type")?.to_string(),
                );
                actual_edges.insert(edge);
            }
        }
        if actual_edges != expected_edges {
            anyhow::bail!(
                "semantic freshness unavailable: indexed relations differ from canonical source"
            );
        }
        Ok((source.source_digest, relation_version))
    }

    #[cfg(feature = "semantic-search")]
    async fn verify_semantic_snapshot_unchanged(
        &self,
        marker: &migrate::IdentityV5Marker,
        version: u64,
        relation_version: u64,
        source_digest: &str,
    ) -> anyhow::Result<()> {
        if migrate::pending_legacy_semantic_rebuild(&self.workspace)?.is_some()
            || migrate::has_identity_delete_intents(&self.workspace)?
            || migrate::read_identity_v5_source(&self.workspace)
                .await?
                .source_digest
                != source_digest
            || migrate::read_identity_v5_marker(&self.workspace.join("lance"))?.as_ref()
                != Some(marker)
        {
            anyhow::bail!(
                "semantic freshness unavailable: source or readiness changed during the read"
            );
        }
        let profile = marker.embeddings.as_ref().ok_or_else(|| {
            anyhow::anyhow!("semantic freshness unavailable: no verified embedding profile")
        })?;
        migrate::validate_current_embedding_profile(&self.workspace, profile)
            .map_err(|error| anyhow::anyhow!("semantic freshness unavailable: {error}"))?;
        let path = self
            .workspace
            .join("lance")
            .join(format!("{}.lance", marker.artifacts_table));
        verify_manifests(&self.workspace.join("lance"), &[&marker.artifacts_table]).await?;
        if crate::constellation::lance_tables::open_existing_native_table(
            &path,
            &marker.artifacts_table,
        )
        .await?
        .version()
        .await?
            != version
        {
            anyhow::bail!("semantic freshness unavailable: index changed during the read");
        }
        let path = self
            .workspace
            .join("lance")
            .join(format!("{}.lance", marker.relations_table));
        verify_manifests(&self.workspace.join("lance"), &[&marker.relations_table]).await?;
        if crate::constellation::lance_tables::open_existing_native_table(
            &path,
            &marker.relations_table,
        )
        .await?
        .version()
        .await?
            != relation_version
        {
            anyhow::bail!("semantic freshness unavailable: relations changed during the read");
        }
        Ok(())
    }

    /// Query the current v5 profile only under its real maintenance grant.
    /// The deadline covers readiness verification and the supervised worker.
    #[cfg(feature = "semantic-search")]
    pub async fn vector_search(
        &self,
        authorized: &crate::constellation::authority::AuthorizedWorkspace,
        query: &str,
        limit: usize,
        deadline: std::time::Instant,
    ) -> anyhow::Result<Vec<VectorSearchHit>> {
        use crate::constellation::authority::Operation;
        authorized.authorize(Operation::CachedMaintenance)?;
        let capability = authorized.maintenance_capability();
        let root = capability.opened_root()?;
        if !root.matches_request(&self.workspace)
            || root.persistent_identity()? != authorized.workspace_identity()
        {
            anyhow::bail!("semantic search authority does not match the held workspace");
        }
        tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), async {
            let readiness = Self::verify_identity_semantic_ready(authorized, deadline)
                .await
                .map_err(|error| anyhow::anyhow!("semantic freshness unavailable: {error:#}"))?;
            let (capture, _) = migrate::capture_identity_v5_source_rooted(
                root,
                capability.workspace(),
                &mut crate::constellation::capture::CaptureBudget::until(deadline),
            )
            .await?;
            Self::query_identity_semantic(
                authorized,
                &readiness,
                &capture,
                query,
                limit.max(1),
                deadline,
            )
            .await
        })
        .await
        .map_err(|_| anyhow::anyhow!("vector search deadline exceeded"))?
    }

    // `update_embedding` and `update_body_hash` were DELETED, not demoted.
    //
    // Both were unguarded `pub` writes onto an artifacts row: no binding, no
    // incarnation check, no profile identity. `forgeplan embed` reached the first
    // one directly, so a vector could be stamped onto a row whose binding had
    // moved — the exact staleness this protocol exists to prevent. `body_hash`
    // stamped alongside it was then used as an "already embedded" test, which
    // cannot see a profile change.
    //
    // After the migration to `constellation::facade`, which publishes through
    // `complete_embedding_batch` and its conditional `Binding::predicate` guard,
    // they had zero production callers — only their own unit tests, which is not
    // coverage but a reason for the function to survive. Per the cutover rule,
    // old paths are deleted once every consumer has migrated.
    //
    // A vector is now written only by
    // `IndexTables::publish_embedding_into_artifacts`.

    /// Find artifacts where `valid_until` is set and is earlier than the current date.
    pub async fn find_stale(
        &self,
        permit: &dyn WorkspaceReadPermit,
    ) -> anyhow::Result<Vec<ArtifactRecord>> {
        let today = chrono::Utc::now().date_naive();
        let all = self.list_records(permit, None).await?;
        let mut stale: Vec<ArtifactRecord> = all
            .into_iter()
            .filter(|r| {
                r.valid_until.as_ref().is_some_and(|vu| {
                    chrono::NaiveDate::parse_from_str(vu, "%Y-%m-%d")
                        .or_else(|_| {
                            // Try parsing as full ISO datetime and extract date
                            chrono::DateTime::parse_from_rfc3339(vu).map(|dt| dt.date_naive())
                        })
                        .map(|d| d < today)
                        .unwrap_or(false)
                })
            })
            .collect();
        stale.sort_by(|a, b| a.valid_until.cmp(&b.valid_until));
        Ok(stale)
    }

    /// Compute the next sequential ID for a given kind prefix.
    ///
    /// Scans all existing artifact IDs matching the prefix, finds the maximum
    /// numeric suffix, and returns the next one (e.g., "PRD-003" if max is "PRD-002").
    /// If no artifacts exist with that prefix, returns "{PREFIX}-001".
    pub async fn next_id(
        &self,
        permit: &dyn WorkspaceReadPermit,
        kind_prefix: &str,
    ) -> anyhow::Result<String> {
        let prefix_upper = kind_prefix.to_uppercase();
        let all = self.list_artifacts(permit, None).await?;

        let mut max_num: u32 = 0;
        let search_prefix = format!("{}-", prefix_upper);
        let mut memory_ids = std::collections::BTreeMap::<String, (String, String)>::new();
        let mut memory_keys_in_store = std::collections::BTreeMap::<String, String>::new();
        for summary in &all {
            if prefix_upper == "MEM" {
                if summary
                    .id
                    .get(..4)
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case("mem-"))
                {
                    let canonical_key =
                        if crate::artifact::types::is_canonical_key(&summary.canonical_key) {
                            summary.canonical_key.as_str()
                        } else {
                            summary.id.as_str()
                        };
                    crate::artifact::id_alloc::record_memory_identity(
                        &mut memory_ids,
                        &mut memory_keys_in_store,
                        &summary.id,
                        canonical_key,
                    )?;
                }
                if let Some(num) = crate::artifact::id_alloc::memory_id_number(&summary.id)? {
                    max_num = max_num.max(num);
                }
                continue;
            }

            let id_upper = summary.id.to_uppercase();
            if let Some(rest) = id_upper.strip_prefix(&search_prefix)
                && let Some(num_str) = rest.split('-').next()
                && let Ok(num) = num_str.parse::<u32>()
            {
                max_num = max_num.max(num);
            }
        }

        let next = max_num.checked_add(1).ok_or_else(|| {
            anyhow::anyhow!(
                "display number for kind {prefix_upper} exhausted at \
                 {prefix_upper}-{max_num:03} (u32::MAX) — refusing to wrap around"
            )
        })?;
        Ok(format!("{}-{:03}", prefix_upper, next))
    }

    /// Update the body column of an artifact.
    /// Replace an artifact's body, and retire the vector computed from the old one.
    ///
    /// PROB-093: this used to write `body` and `updated_at` only, leaving the
    /// embedding untouched. The vector then described text the artifact no
    /// longer contained — measured on a note rewritten from submarines to bread
    /// baking, the deleted subject still scored 0.80 (unchanged to the
    /// hundredth) while the actual content scored 0.62. The artifact matched
    /// what it did not say better than what it did.
    ///
    /// Invalidating the vector and the job binding is atomic with the body
    /// update; a subsequent ordinary mutation/search reconciliation drains it.
    pub(crate) async fn update_body(
        &self,
        guard: &WorkspaceLock,
        id: &str,
        body: &str,
    ) -> anyhow::Result<()> {
        self.ensure_identity_v5_writable(guard)?;
        let Some(key) = self.resolve_canonical_key(guard, id).await? else {
            anyhow::bail!("Artifact '{}' not found", id);
        };
        let now = Utc::now().to_rfc3339();
        let predicate = format!("canonical_key = '{}'", key.replace('\'', "''"));
        let escaped_body = body.replace('\'', "''");

        // The hash covers title + body, so read the current title rather than
        // hashing the body alone — otherwise a later title edit would leave a
        // matching hash and the stale vector would survive again.
        let title = self
            .get_artifact(guard, id)
            .await?
            .map(|a| a.title)
            .unwrap_or_default();
        let new_hash = compute_content_hash(&title, body);

        // LanceDB coerces string literals to the column's schema type (LargeUtf8).
        self.artifacts
            .update()
            .only_if(predicate)
            .column("updated_at", format!("'{}'", now))
            .column("body", format!("'{}'", escaped_body))
            .column("body_hash", format!("'{}'", new_hash))
            .column("embedding", "NULL")
            .column("semantic_input_digest", "NULL")
            .column("semantic_profile_digest", "NULL")
            .column("semantic_vector_digest", "NULL")
            .column("semantic_job_id", "NULL")
            .column("semantic_attempt_token", "NULL")
            .column("semantic_state", "'pending'")
            .execute()
            .await?;
        Ok(())
    }

    async fn read_raw_relations(
        &self,
        permit: &dyn WorkspaceReadPermit,
    ) -> anyhow::Result<Vec<(String, String, String)>> {
        self.refresh(permit).await?;
        let batches = collect_batches(self.relations.query().execute().await?).await?;

        let mut results = Vec::new();
        for batch in &batches {
            let source_col = batch
                .column_by_name("source_id")
                .and_then(|c| c.as_any().downcast_ref::<StringArray>());
            let target_col = batch
                .column_by_name("target_id")
                .and_then(|c| c.as_any().downcast_ref::<StringArray>());
            let rel_col = batch
                .column_by_name("relation_type")
                .and_then(|c| c.as_any().downcast_ref::<StringArray>());

            let (sources, targets, rels) = match (source_col, target_col, rel_col) {
                (Some(sources), Some(targets), Some(rels)) => (sources, targets, rels),
                _ => anyhow::bail!("relations table has invalid required columns"),
            };
            for i in 0..batch.num_rows() {
                if sources.is_null(i) || targets.is_null(i) || rels.is_null(i) {
                    anyhow::bail!("relations table has a null required value");
                }
                results.push((
                    sources.value(i).to_string(),
                    targets.value(i).to_string(),
                    rels.value(i).to_string(),
                ));
            }
        }
        Ok(results)
    }

    /// Get all relations across all artifacts.
    /// Returns Vec<(source_id, target_id, relation_type)>.
    pub async fn get_all_relations(
        &self,
        permit: &dyn WorkspaceReadPermit,
    ) -> anyhow::Result<Vec<(String, String, String)>> {
        let mut results = self.read_raw_relations(permit).await?;
        if !self.identity_v5 {
            let candidates = self.alias_candidates(permit).await?;
            for (source, target, _) in &mut results {
                let resolved = resolve_artifact(source, &candidates)?.ok_or_else(|| {
                    anyhow::anyhow!("legacy relation source '{source}' has no document")
                })?;
                *source = resolved.identity.canonical_key;
                if !target.contains('@')
                    && let Some(resolved) =
                        crate::artifact::canonical_key::resolve_structural_target(
                            target,
                            &candidates,
                        )?
                {
                    *target = resolved.identity.canonical_key;
                }
            }
        }
        Ok(results)
    }

    /// Relations with a present source and a uniquely resolved local target.
    ///
    /// Forward references are resolved against the current rows. Ambiguous,
    /// missing and qualified targets do not establish coverage. The ordinary
    /// relation export remains unchanged for diagnostics.
    pub async fn get_resolved_relations(
        &self,
        permit: &dyn WorkspaceReadPermit,
    ) -> anyhow::Result<Vec<(String, String, String)>> {
        Ok(self.relation_views_inner(permit, false).await?.1)
    }

    pub(crate) async fn relation_views(
        &self,
        permit: &dyn WorkspaceReadPermit,
    ) -> anyhow::Result<(Vec<(String, String, String)>, Vec<(String, String, String)>)> {
        self.relation_views_inner(permit, true).await
    }

    async fn relation_views_inner(
        &self,
        permit: &dyn WorkspaceReadPermit,
        include_diagnostics: bool,
    ) -> anyhow::Result<(Vec<(String, String, String)>, Vec<(String, String, String)>)> {
        let relations = self.read_raw_relations(permit).await?;
        let candidates = self.alias_candidates(permit).await?;
        let index = crate::artifact::canonical_key::StructuralCandidateIndex::new(&candidates);
        let keys: std::collections::HashSet<&str> = candidates
            .iter()
            .map(|c| c.canonical_key.as_str())
            .collect();
        let mut diagnostics = if include_diagnostics {
            Vec::with_capacity(relations.len())
        } else {
            Vec::new()
        };
        let mut resolved = Vec::new();
        for (source, target, relation) in relations {
            let source_key = if self.identity_v5 {
                keys.contains(source.as_str()).then_some(source.as_str())
            } else {
                index
                    .resolve(&source)
                    .ok()
                    .flatten()
                    .map(|c| c.canonical_key.as_str())
            };
            let target_key = if target.contains('@') {
                None
            } else {
                index
                    .resolve(&target)
                    .ok()
                    .flatten()
                    .map(|c| c.canonical_key.as_str())
            };
            if include_diagnostics {
                if let (Some(source_key), Some(target_key)) = (source_key, target_key) {
                    resolved.push((
                        source_key.to_string(),
                        target_key.to_string(),
                        relation.clone(),
                    ));
                }
                diagnostics.push((
                    source_key.unwrap_or(&source).to_string(),
                    target_key.unwrap_or(&target).to_string(),
                    relation,
                ));
            } else if let (Some(source_key), Some(target_key)) = (source_key, target_key) {
                resolved.push((source_key.to_string(), target_key.to_string(), relation));
            }
        }
        resolved.sort();
        Ok((diagnostics, resolved))
    }

    // ── Change Log ───────────────────────────────────────────────────

    /// Insert a change log entry.
    ///
    /// Schema v5: a history row names the changed artifact by its **canonical
    /// key**, so the same query that finds the artifact finds its history. A
    /// caller that holds a display alias gets it resolved; an artifact that
    /// is no longer in the index (a deleted one) keeps its declared id.
    pub async fn log_change(
        &self,
        guard: &WorkspaceLock,
        entry: &ChangeLogEntry,
    ) -> anyhow::Result<()> {
        self.ensure_identity_v5_writable(guard)?;
        let table = self.change_log.as_ref().ok_or_else(|| {
            anyhow::anyhow!(
                "change_log table not initialized. Run `forgeplan init -y` to recreate workspace."
            )
        })?;

        // A deleted artifact may no longer resolve, but ambiguity and index
        // errors must never be converted into an unqualified audit entry.
        let mut recorded = entry.clone();
        if recorded.canonical_key.is_none() {
            recorded.canonical_key = self
                .resolve_canonical_key(guard, &entry.artifact_id)
                .await?;
        }
        let selector = recorded
            .canonical_key
            .as_deref()
            .unwrap_or(&entry.artifact_id);
        if let Some(display_id) = self.resolve_display_id(guard, selector).await? {
            recorded.artifact_id = display_id;
        }
        crate::db::auxiliary::change_log_append(table, &recorded).await
    }

    /// Query keyed history by canonical key or an unambiguous source alias.
    /// Missing selectors are treated as canonical keys. Unkeyed events cannot
    /// be attributed from current sources or keyed history alone: any such
    /// event makes a filtered history query indeterminate.
    pub async fn get_change_log(
        &self,
        permit: &dyn WorkspaceReadPermit,
        artifact_id: Option<&str>,
        source: Option<&str>,
        limit: usize,
    ) -> anyhow::Result<Vec<ChangeLogEntry>> {
        permit.matches_workspace(&self.workspace)?;
        let table = self
            .change_log
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("change_log table not initialized"))?;

        use crate::db::auxiliary::{HistoryFilter, change_log_query};

        let Some(selector) = artifact_id else {
            return change_log_query(table, None, source, limit).await;
        };
        let documents = workspace_documents(&self.workspace).await?;
        let candidates = crate::artifact::documents::candidates_from_documents(&documents);
        let resolved = resolve_artifact(selector, &candidates)?;
        let key = resolved
            .as_ref()
            .map(|item| item.identity.canonical_key.as_str())
            .unwrap_or(selector);
        // A historical alias may no longer appear in either the current
        // source or keyed rows, so no unkeyed event can safely be excluded.
        let history = change_log_query(table, None, None, usize::MAX).await?;
        if history.iter().any(|row| row.canonical_key.is_none()) {
            anyhow::bail!(
                "history identity is indeterminate: unkeyed events cannot be attributed to '{key}'"
            );
        }
        change_log_query(table, Some(HistoryFilter::Identity(key)), source, limit).await
    }

    // ── FPF Knowledge Base ───────────────────────────────────────────
    //
    // Thin delegations to the shared implementations in `db::auxiliary`. The
    // bodies live there because `AuxiliaryStore` — which on a migrated
    // workspace is the ONLY handle that can touch `fpf_spec` without opening
    // the retired artifact tables — needs the exact same code. Two copies would
    // drift, and a drifted ranking or embedding guard is invisible.

    /// Check if FPF knowledge base is loaded.
    pub fn has_fpf(&self) -> bool {
        self.fpf_spec.is_some()
    }

    /// The table this workspace's FPF knowledge base lives in.
    fn fpf_table(&self) -> anyhow::Result<&Table> {
        self.fpf_spec.as_ref().ok_or_else(|| {
            anyhow::anyhow!("FPF knowledge base not initialized. Run `forgeplan fpf ingest`")
        })
    }

    /// Insert FPF chunks in batch, optionally with pre-computed embeddings
    /// (PRD-042). When `embeddings` is `Some`, the slice MUST have the same
    /// length as `chunks` and every vector MUST have length
    /// `EMBEDDING_DIM` (1024) and be finite. When `None`, the embedding column
    /// is filled with typed nulls — pre-semantic workspaces and tests use this
    /// path.
    pub async fn insert_fpf_chunks(
        &self,
        lock: &crate::workspace::lock::WorkspaceLock,
        chunks: &[FpfChunk],
        embeddings: Option<&[Vec<f32>]>,
    ) -> anyhow::Result<usize> {
        lock.matches_workspace(&self.workspace)?;
        crate::db::auxiliary::fpf_insert_chunks(self.fpf_table()?, chunks, embeddings).await
    }

    /// Vector similarity search over FPF chunks (PRD-042).
    ///
    /// # Feature-flag contract
    ///
    /// This method does NOT require the `semantic-search` feature — it only
    /// does vector similarity search against the `embedding` column.
    /// Feature-gated callers (like `forgeplan fpf search --semantic`) compute
    /// the query vector using `Embedder` and pass it here. Callers without the
    /// feature cannot produce query vectors, so this method is effectively
    /// unused in keyword-only builds, but the code path remains compiled for
    /// testability.
    ///
    /// # Behavior
    /// - errors when `query_vec.len() != EMBEDDING_DIM` (1024).
    /// - returns an empty Vec when the table has no rows or all embedding
    ///   cells are NULL (pre-ingest workspace).
    /// - returns an empty Vec for `limit == 0`; larger limits are bounded by
    ///   the number of embedded rows before reaching the backend.
    /// - returns up to `limit` chunks ordered by ascending cosine distance
    ///   (closest first).
    pub async fn search_fpf_by_vector(
        &self,
        query_vec: &[f32],
        limit: usize,
    ) -> anyhow::Result<Vec<FpfChunk>> {
        crate::db::auxiliary::fpf_search_vector(self.fpf_table()?, query_vec, limit).await
    }

    /// Search FPF spec by keyword (case-insensitive substring match on title + body).
    ///
    /// Retries a stale FPF handle without refreshing the identity tables.
    pub async fn search_fpf(&self, query: &str, limit: usize) -> anyhow::Result<Vec<FpfChunk>> {
        if query.trim().is_empty() {
            anyhow::bail!("Search query cannot be empty");
        }
        let table = self.fpf_table()?;
        let mut last_error = None;
        for attempt in 0..RETRY_ATTEMPTS {
            if attempt > 0 {
                let delay = RETRY_BACKOFF_MS[(attempt - 1).min(RETRY_BACKOFF_MS.len() - 1)];
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
            match crate::db::auxiliary::fpf_search_keyword(table, query, limit).await {
                Ok(chunks) => return Ok(chunks),
                Err(error) if is_stale_manifest_error(&error) => {
                    table.checkout_latest().await?;
                    last_error = Some(error);
                }
                Err(error) => return Err(error),
            }
        }
        Err(last_error.unwrap_or_else(|| anyhow::anyhow!("FPF search retries exhausted")))
    }

    /// Get a specific FPF section by section_id.
    pub async fn get_fpf_section(&self, section_id: &str) -> anyhow::Result<Option<FpfChunk>> {
        crate::db::auxiliary::fpf_get_section(self.fpf_table()?, section_id).await
    }

    /// List all FPF sections (without body content for performance).
    pub async fn list_fpf_sections(&self) -> anyhow::Result<Vec<FpfChunkSummary>> {
        crate::db::auxiliary::fpf_list_sections(self.fpf_table()?).await
    }

    /// Delete all FPF chunks (for re-ingestion).
    pub async fn clear_fpf(
        &self,
        lock: &crate::workspace::lock::WorkspaceLock,
    ) -> anyhow::Result<()> {
        lock.matches_workspace(&self.workspace)?;
        crate::db::auxiliary::fpf_clear(self.fpf_table()?).await
    }
}

/// Collect a stream of RecordBatches into a Vec.
///
/// `pub(crate)`: shared with the auxiliary store, which reads the same
/// `fpf_spec` table through its own handle.
pub(crate) async fn collect_batches(
    stream: lancedb::arrow::SendableRecordBatchStream,
) -> anyhow::Result<Vec<RecordBatch>> {
    let mut batches = Vec::new();
    let mut stream = std::pin::pin!(stream);
    while let Some(result) = stream.next().await {
        batches.push(result?);
    }
    Ok(batches)
}

/// Extract an ArtifactSummary from a RecordBatch row.
fn extract_summary(batch: &RecordBatch, row: usize) -> Option<ArtifactSummary> {
    let id = get_string(batch, "id", row)?;
    let title = get_string(batch, "title", row).unwrap_or_default();
    let kind = get_string(batch, "kind", row).unwrap_or_default();
    let status = get_string(batch, "status", row).unwrap_or_default();

    Some(ArtifactSummary {
        canonical_key: get_string(batch, "canonical_key", row).unwrap_or_else(|| {
            crate::artifact::canonical_key::canonical_key_from_document(&id, "")
        }),
        id,
        title,
        kind,
        status,
    })
}

/// Build resolver candidates from artifacts rows.
///
/// `derive_from_body` serves a schema-4 table that has no `canonical_key`
/// column: there the key is the ADR-030 rule applied to the document the row
/// carries. A schema-5 table always takes the column.
fn candidates_from_batches(
    batches: &[RecordBatch],
    derive_from_body: bool,
) -> Vec<ArtifactCandidate> {
    let mut candidates = Vec::new();
    for batch in batches {
        for row in 0..batch.num_rows() {
            let Some(display_id) = get_string(batch, "id", row) else {
                continue;
            };
            let canonical_key = match get_string(batch, "canonical_key", row) {
                Some(key) => key,
                None if derive_from_body => {
                    let body = get_large_string(batch, "body", row).unwrap_or_default();
                    canonical_key_from_document(&display_id, &body)
                }
                None => continue,
            };
            candidates.push(ArtifactCandidate {
                canonical_key,
                display_id,
                title: get_string(batch, "title", row).unwrap_or_default(),
                relative_path: PathBuf::new(),
            });
        }
    }
    candidates
}

/// Extract a full ArtifactRecord from a RecordBatch row.
pub(crate) fn extract_record(batch: &RecordBatch, row: usize) -> Option<ArtifactRecord> {
    let id = get_string(batch, "id", row)?;
    let kind = get_string(batch, "kind", row).unwrap_or_default();
    let status = get_string(batch, "status", row).unwrap_or_default();
    let title = get_string(batch, "title", row).unwrap_or_default();
    let body = get_large_string(batch, "body", row).unwrap_or_default();
    let depth = get_string(batch, "depth", row).unwrap_or_default();
    let author = get_string(batch, "author", row);
    let parent_epic = get_string(batch, "parent_epic", row);
    let r_eff_score = get_f64(batch, "r_eff_score", row).unwrap_or(0.0);
    let valid_until = get_string(batch, "valid_until", row);
    let created_at = get_string(batch, "created_at", row).unwrap_or_default();
    let updated_at = get_string(batch, "updated_at", row).unwrap_or_default();
    let tags = convert::extract_tags(batch, row);
    let body_hash = get_string(batch, "body_hash", row);
    let embedding = convert::extract_embedding(batch, row);
    // ADR-030: the canonical key is the row's own column (schema v5) — the
    // identity every filter and mutation uses. A schema-4 row that predates
    // the column falls back to the rule applied to the document it carries:
    // the slug its frontmatter declares, and its display id when it declares
    // none.
    let canonical_key = get_string(batch, "canonical_key", row)
        .unwrap_or_else(|| canonical_key_from_document(&id, &body));
    Some(ArtifactRecord {
        canonical_key,
        id,
        kind,
        status,
        title,
        body,
        depth,
        author,
        parent_epic,
        r_eff_score,
        valid_until,
        created_at,
        updated_at,
        tags,
        body_hash,
        embedding,
    })
}

fn get_string(batch: &RecordBatch, col: &str, row: usize) -> Option<String> {
    let array = batch.column_by_name(col)?;
    if let Some(arr) = array.as_any().downcast_ref::<StringArray>() {
        if arr.is_null(row) {
            None
        } else {
            Some(arr.value(row).to_string())
        }
    } else {
        None
    }
}

/// Read one `Utf8` column of a row, for the modules that verify a staged
/// index against the Markdown it was built from.
pub(crate) fn record_string(batch: &RecordBatch, col: &str, row: usize) -> Option<String> {
    get_string(batch, col, row)
}

/// Read one `LargeUtf8` column of a row, for the modules that verify a
/// staged index against the Markdown it was built from.
pub(crate) fn record_large_string(batch: &RecordBatch, col: &str, row: usize) -> Option<String> {
    get_large_string(batch, col, row)
}

/// Read a LargeUtf8 column value from a RecordBatch row.
fn get_large_string(batch: &RecordBatch, col: &str, row: usize) -> Option<String> {
    let array = batch.column_by_name(col)?;
    if let Some(arr) = array
        .as_any()
        .downcast_ref::<arrow_array::LargeStringArray>()
    {
        if arr.is_null(row) {
            None
        } else {
            Some(arr.value(row).to_string())
        }
    } else {
        None
    }
}

/// Read a Float32 column value from a RecordBatch row.
#[cfg(feature = "semantic-search")]
fn get_f32(batch: &RecordBatch, col: &str, row: usize) -> Option<f32> {
    let array = batch.column_by_name(col)?;
    if let Some(arr) = array.as_any().downcast_ref::<arrow_array::Float32Array>() {
        if arr.is_null(row) {
            None
        } else {
            Some(arr.value(row))
        }
    } else {
        None
    }
}

/// Read a Float64 column value from a RecordBatch row.
fn get_f64(batch: &RecordBatch, col: &str, row: usize) -> Option<f64> {
    let array = batch.column_by_name(col)?;
    if let Some(arr) = array.as_any().downcast_ref::<Float64Array>() {
        if arr.is_null(row) {
            None
        } else {
            Some(arr.value(row))
        }
    } else {
        None
    }
}

fn invalid_required_column(table: &str, column: &str, row: usize) -> anyhow::Error {
    anyhow::anyhow!(
        "Invalid {table} row {row}: required column '{column}' is missing, null or has an incompatible type"
    )
}

fn required_utf8<'a>(
    batch: &'a RecordBatch,
    row: usize,
    table: &str,
    column: &str,
) -> anyhow::Result<&'a str> {
    batch
        .column_by_name(column)
        .and_then(|array| array.as_any().downcast_ref::<StringArray>())
        .filter(|array| !array.is_null(row))
        .map(|array| array.value(row))
        .ok_or_else(|| invalid_required_column(table, column, row))
}

fn required_large_utf8<'a>(
    batch: &'a RecordBatch,
    row: usize,
    table: &str,
    column: &str,
) -> anyhow::Result<&'a str> {
    batch
        .column_by_name(column)
        .and_then(|array| {
            array
                .as_any()
                .downcast_ref::<arrow_array::LargeStringArray>()
        })
        .filter(|array| !array.is_null(row))
        .map(|array| array.value(row))
        .ok_or_else(|| invalid_required_column(table, column, row))
}

fn required_i32(batch: &RecordBatch, row: usize, table: &str, column: &str) -> anyhow::Result<i32> {
    batch
        .column_by_name(column)
        .and_then(|array| array.as_any().downcast_ref::<Int32Array>())
        .filter(|array| !array.is_null(row))
        .map(|array| array.value(row))
        .ok_or_else(|| invalid_required_column(table, column, row))
}

/// Extract an FpfChunk from a RecordBatch row.
///
/// `pub(crate)`: the auxiliary store reads the same table and must decode rows
/// with this one function, not a second copy of the column mapping.
pub(crate) fn extract_fpf_chunk(batch: &RecordBatch, row: usize) -> anyhow::Result<FpfChunk> {
    Ok(FpfChunk {
        id: required_utf8(batch, row, "fpf_spec", "id")?.to_string(),
        section_id: required_utf8(batch, row, "fpf_spec", "section_id")?.to_string(),
        parent_section: get_string(batch, "parent_section", row),
        title: required_utf8(batch, row, "fpf_spec", "title")?.to_string(),
        body: required_large_utf8(batch, row, "fpf_spec", "body")?.to_string(),
        line_count: required_i32(batch, row, "fpf_spec", "line_count")?,
        file_path: required_utf8(batch, row, "fpf_spec", "file_path")?.to_string(),
        created_at: required_utf8(batch, row, "fpf_spec", "created_at")?.to_string(),
    })
}

/// Validate the same required row values without allocating a body copy just
/// to discard it from a section summary.
pub(crate) fn extract_fpf_chunk_summary(
    batch: &RecordBatch,
    row: usize,
) -> anyhow::Result<FpfChunkSummary> {
    required_utf8(batch, row, "fpf_spec", "id")?;
    let section_id = required_utf8(batch, row, "fpf_spec", "section_id")?;
    let title = required_utf8(batch, row, "fpf_spec", "title")?;
    required_large_utf8(batch, row, "fpf_spec", "body")?;
    let line_count = required_i32(batch, row, "fpf_spec", "line_count")?;
    required_utf8(batch, row, "fpf_spec", "file_path")?;
    required_utf8(batch, row, "fpf_spec", "created_at")?;
    Ok(FpfChunkSummary {
        section_id: section_id.to_string(),
        title: title.to_string(),
        line_count,
    })
}

/// Create an empty RecordBatch for artifacts (used when initializing tables).
fn empty_artifacts_batch(schema: Arc<arrow_schema::Schema>) -> Result<RecordBatch, ArrowError> {
    let empty_tags: Vec<&[String]> = Vec::new();
    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(StringArray::from(Vec::<&str>::new())),
            Arc::new(StringArray::from(Vec::<&str>::new())),
            Arc::new(StringArray::from(Vec::<&str>::new())),
            Arc::new(StringArray::from(Vec::<&str>::new())),
            Arc::new(arrow_array::LargeStringArray::from(Vec::<&str>::new())),
            Arc::new(StringArray::from(Vec::<&str>::new())),
            Arc::new(StringArray::from(Vec::<Option<&str>>::new())),
            Arc::new(StringArray::from(Vec::<Option<&str>>::new())),
            Arc::new(Float64Array::from(Vec::<f64>::new())),
            Arc::new(StringArray::from(Vec::<Option<&str>>::new())),
            Arc::new(StringArray::from(Vec::<&str>::new())),
            Arc::new(StringArray::from(Vec::<&str>::new())),
            Arc::new(StringArray::from(Vec::<Option<&str>>::new())),
            convert::make_null_embedding_col(0),
            Arc::new(convert::build_tags_list_array(empty_tags)),
            // canonical_key — the row's authoritative identity (ADR-030).
            Arc::new(StringArray::from(Vec::<&str>::new())),
            Arc::new(StringArray::from(Vec::<Option<&str>>::new())),
            Arc::new(StringArray::from(Vec::<Option<&str>>::new())),
            Arc::new(StringArray::from(Vec::<Option<&str>>::new())),
            Arc::new(StringArray::from(Vec::<Option<&str>>::new())),
            Arc::new(StringArray::from(Vec::<Option<&str>>::new())),
            Arc::new(StringArray::from(Vec::<Option<&str>>::new())),
        ],
    )
}

/// Create an empty RecordBatch for evidence.
fn empty_evidence_batch(schema: Arc<arrow_schema::Schema>) -> Result<RecordBatch, ArrowError> {
    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(StringArray::from(Vec::<&str>::new())),
            Arc::new(StringArray::from(Vec::<&str>::new())),
            Arc::new(StringArray::from(Vec::<&str>::new())),
            Arc::new(StringArray::from(Vec::<&str>::new())),
            Arc::new(Int32Array::from(Vec::<i32>::new())),
            Arc::new(StringArray::from(Vec::<Option<&str>>::new())),
            Arc::new(StringArray::from(Vec::<&str>::new())),
            Arc::new(StringArray::from(Vec::<&str>::new())),
        ],
    )
}

/// Create an empty RecordBatch for relations.
fn empty_relations_batch(schema: Arc<arrow_schema::Schema>) -> Result<RecordBatch, ArrowError> {
    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(StringArray::from(Vec::<&str>::new())),
            Arc::new(StringArray::from(Vec::<&str>::new())),
            Arc::new(StringArray::from(Vec::<&str>::new())),
            Arc::new(StringArray::from(Vec::<&str>::new())),
            Arc::new(Int32Array::from(Vec::<Option<i32>>::new())), // congruence_level
        ],
    )
}

/// Extract a ChangeLogEntry from a RecordBatch row.
pub(crate) fn extract_change_log_entry(
    batch: &RecordBatch,
    row: usize,
) -> anyhow::Result<ChangeLogEntry> {
    Ok(ChangeLogEntry {
        timestamp: required_utf8(batch, row, "change_log", "timestamp")?.to_string(),
        artifact_id: required_utf8(batch, row, "change_log", "artifact_id")?.to_string(),
        canonical_key: get_string(batch, "canonical_key", row),
        action: required_utf8(batch, row, "change_log", "action")?.to_string(),
        field: get_string(batch, "field", row),
        old_value: get_string(batch, "old_value", row),
        new_value: get_string(batch, "new_value", row),
        source: required_utf8(batch, row, "change_log", "source")?.to_string(),
        commit_hash: get_string(batch, "commit_hash", row),
    })
}

/// Create an empty RecordBatch for change_log.
pub(crate) fn empty_change_log_batch(
    schema: Arc<arrow_schema::Schema>,
) -> Result<RecordBatch, ArrowError> {
    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(StringArray::from(Vec::<&str>::new())), // timestamp
            Arc::new(StringArray::from(Vec::<&str>::new())), // artifact_id
            Arc::new(StringArray::from(Vec::<&str>::new())), // action
            Arc::new(StringArray::from(Vec::<Option<&str>>::new())), // field (nullable)
            Arc::new(StringArray::from(Vec::<Option<&str>>::new())), // old_value (nullable)
            Arc::new(StringArray::from(Vec::<Option<&str>>::new())), // new_value (nullable)
            Arc::new(StringArray::from(Vec::<&str>::new())), // source
            Arc::new(StringArray::from(Vec::<Option<&str>>::new())), // commit_hash (nullable)
            Arc::new(StringArray::from(Vec::<Option<&str>>::new())), // canonical_key (nullable)
        ],
    )
}

/// The empty `fpf_spec` batch. Public so the auxiliary-only store can create
/// the one table it owns without duplicating the schema layout.
pub fn empty_fpf_batch_for(schema: Arc<arrow_schema::Schema>) -> Result<RecordBatch, ArrowError> {
    empty_fpf_batch(schema)
}

fn empty_fpf_batch(schema: Arc<arrow_schema::Schema>) -> Result<RecordBatch, ArrowError> {
    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(StringArray::from(Vec::<&str>::new())), // id
            Arc::new(StringArray::from(Vec::<&str>::new())), // section_id
            Arc::new(StringArray::from(Vec::<Option<&str>>::new())), // parent_section (nullable)
            Arc::new(StringArray::from(Vec::<&str>::new())), // title
            Arc::new(arrow_array::LargeStringArray::from(Vec::<&str>::new())), // body
            Arc::new(Int32Array::from(Vec::<i32>::new())),   // line_count
            Arc::new(StringArray::from(Vec::<&str>::new())), // file_path
            Arc::new(StringArray::from(Vec::<&str>::new())), // created_at
            convert::make_null_embedding_col(0),             // embedding
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[cfg(feature = "semantic-search")]
    #[test]
    fn dropping_identity_worker_guard_closes_cached_profile_admission() {
        let control = crate::embed::ModelWorkerControl::new();
        {
            let _guard = super::CancelIdentityWorkerOnDrop(control.clone());
        }
        let result = crate::embed::resolve_profile_controlled(
            std::path::Path::new("/definitely/not/a/model/cache"),
            crate::constellation::jobs::DEFAULT_MODEL_REPO,
            "test-engine",
            2400,
            std::time::Instant::now() + std::time::Duration::from_secs(5),
            &control,
        );

        assert!(result.unwrap_err().to_string().contains("cancelled"));
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn table_generation_detects_directory_replacement() {
        let root = TempDir::new().unwrap();
        let names = migrate::LegacyTableNames::default();
        for name in [&names.artifacts, &names.relations, &names.evidence] {
            std::fs::create_dir(root.path().join(format!("{name}.lance"))).unwrap();
        }
        let before = table_generation(root.path(), &names).unwrap();
        assert_eq!(before, table_generation(root.path(), &names).unwrap());
        let old = root.path().join(format!("{}.lance", names.artifacts));
        std::fs::rename(&old, root.path().join("parked.lance")).unwrap();
        std::fs::create_dir(&old).unwrap();
        let after = table_generation(root.path(), &names).unwrap();
        assert_ne!(before[0], after[0]);
        assert_eq!(before[1..], after[1..]);
    }

    #[tokio::test]
    async fn read_open_does_not_recreate_deleted_lance_directory() {
        let tmp = TempDir::new().unwrap();
        let lance = tmp.path().join("lance");
        std::fs::create_dir(&lance).unwrap();
        std::fs::remove_dir(&lance).unwrap();
        assert!(LanceStore::open(tmp.path()).await.is_err());
        assert!(!lance.exists());
    }

    #[test]
    fn semantic_test_backend_is_scoped_to_guard_and_workspace() {
        let first = TempDir::new().unwrap();
        let second = TempDir::new().unwrap();
        let backend = Arc::new(|_: &str| Ok(vec![0.5; schema::EMBEDDING_DIM as usize]));
        let guard = install_semantic_backend_for_test(first.path(), backend.clone()).unwrap();
        assert!(semantic_backend_for_test(first.path()).unwrap().is_some());
        assert!(semantic_backend_for_test(second.path()).unwrap().is_none());
        assert!(install_semantic_backend_for_test(first.path(), backend).is_err());
        drop(guard);
        assert!(semantic_backend_for_test(first.path()).unwrap().is_none());
    }

    #[test]
    fn vector_provenance_rejects_changed_input_and_vector() {
        let mut record = ArtifactRecord {
            canonical_key: "prd-auth".into(),
            id: "PRD-001".into(),
            title: "Auth".into(),
            body: "Body".into(),
            embedding: Some(vec![0.5; schema::EMBEDDING_DIM as usize]),
            ..Default::default()
        };
        let mut profile = migrate::IdentityV5EmbeddingProvenance {
            model: "test".into(),
            repository: "test/repo".into(),
            snapshot_id: "rev".into(),
            snapshot_digest: "a".repeat(64),
            chunk_size: 2000,
            implementation: "deterministic-test-v1".into(),
            profile_digest: String::new(),
            dimension: schema::EMBEDDING_DIM as usize,
            input_digests: BTreeMap::new(),
            vector_digests: BTreeMap::new(),
        };
        profile.profile_digest = migrate::identity_profile_digest(&profile);
        profile.input_digests.insert(
            record.canonical_key.clone(),
            migrate::identity_input_digest(&record.embedding_text(2000)),
        );
        profile.vector_digests.insert(
            record.canonical_key.clone(),
            migrate::identity_vector_digest(record.embedding.as_ref().unwrap()),
        );
        assert!(verify_identity_vector_provenance(&record, &profile).is_ok());
        profile.snapshot_id = "other-revision".into();
        assert!(verify_identity_vector_provenance(&record, &profile).is_err());
        profile.snapshot_id = "rev".into();
        record.title.push_str(" changed");
        assert!(verify_identity_vector_provenance(&record, &profile).is_err());
        record.title = "Auth".into();
        record.embedding.as_mut().unwrap()[0] = 0.75;
        assert!(verify_identity_vector_provenance(&record, &profile).is_err());
    }

    #[test]
    fn identity_reconcile_changes_ignore_legacy_metadata_and_trimmed_body_only() {
        let old = ArtifactRecord {
            canonical_key: "prd-auth".into(),
            id: "PRD-001".into(),
            kind: "prd".into(),
            status: "draft".into(),
            title: "Auth".into(),
            body: "Auth body.\n".into(),
            depth: "standard".into(),
            updated_at: "2026-01-01T00:00:00Z".into(),
            ..Default::default()
        };
        let mut reconciled = old.clone();
        reconciled.depth = "deep".into();
        reconciled.author = Some("Eli Rum".into());
        reconciled.parent_epic = Some("EPIC-001".into());
        reconciled.valid_until = Some("2030-01-01".into());
        reconciled.tags = vec!["source=legacy".into()];
        reconciled.updated_at = "2026-02-01T00:00:00Z".into();
        reconciled.body = "Auth body.   \n".into();
        assert!(
            identity_v5_reconcile_changes(vec![old.clone()], vec![reconciled.clone()])
                .unwrap()
                .is_empty()
        );

        reconciled.title = "Authentication".into();
        assert_eq!(
            identity_v5_reconcile_changes(vec![old], vec![reconciled]).unwrap(),
            vec![IdentityV5ReconcileChange {
                canonical_key: "prd-auth".into(),
                display_id: "PRD-001".into(),
                action: "update",
            }]
        );
    }

    async fn make_store(tmp: &TempDir) -> (LanceStore, crate::workspace::lock::WorkspaceLock) {
        let ws = crate::workspace::init_workspace(tmp.path(), "store-tests").unwrap();
        let guard = crate::workspace::lock::acquire_workspace_lock(&ws)
            .await
            .unwrap();
        let store = LanceStore::init_new(&ws, &guard).await.unwrap();
        (store, guard)
    }

    #[cfg(all(unix, not(feature = "semantic-search")))]
    #[tokio::test]
    async fn no_grant_pending_source_recovery_converges_edit_delete_and_relation_removal() {
        use crate::changelog::ChangeLogEntry;
        use crate::constellation::{
            capture::CaptureBudget, facade::MaintainCapability, source_root::OpenedSourceRoot,
        };
        use crate::db::auxiliary::AuxiliaryStore;
        use std::time::{Duration, Instant};

        let temp = TempDir::new().unwrap();
        let (store, guard) = make_store(&temp).await;
        let workspace = store.workspace.clone();
        let mut config = crate::workspace::load_config(&workspace).unwrap();
        config.embedding = Some(crate::config::types::EmbeddingConfig {
            model: "forgeplan-test".into(),
            ..Default::default()
        });
        std::fs::write(
            workspace.join("config.yaml"),
            serde_yaml::to_string(&config).unwrap(),
        )
        .unwrap();
        let _backend = install_semantic_backend_for_test(
            &workspace,
            Arc::new(|_| Ok(vec![0.5; schema::EMBEDDING_DIM as usize])),
        )
        .unwrap();
        drop(store);
        drop(guard);
        std::fs::create_dir_all(workspace.join("notes")).unwrap();
        let alpha = workspace.join("notes/NOTE-001-alpha.md");
        let beta = workspace.join("notes/NOTE-002-beta.md");
        let linked_alpha = "---\nid: NOTE-001\nslug: note-alpha\nkind: note\nstatus: draft\ntitle: Alpha\nlinks:\n  - target: note-beta\n    relation: informs\n---\n\nOriginal alpha.\n";
        std::fs::write(&alpha, linked_alpha).unwrap();
        std::fs::write(
            &beta,
            "---\nid: NOTE-002\nslug: note-beta\nkind: note\nstatus: draft\ntitle: Beta\n---\n\nOriginal beta.\n",
        )
        .unwrap();
        let gamma = workspace.join("notes/NOTE-003-gamma.md");
        std::fs::write(
            &gamma,
            "---\nid: NOTE-003\nslug: note-gamma\nkind: note\nstatus: draft\ntitle: Gamma\n---\n\nUntouched canonical text.\n",
        )
        .unwrap();

        let mut budget = CaptureBudget::default();
        let root = OpenedSourceRoot::open_registered(&workspace, &mut budget).unwrap();
        let capability = MaintainCapability::from_opened_root(workspace.clone(), root).unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        LanceStore::reconcile_identity_v5_source(&capability, None, deadline)
            .await
            .unwrap();
        let initial_read = crate::workspace::lock::acquire_workspace_read_lock(&workspace)
            .await
            .unwrap();
        let initial_index = LanceStore::open(&workspace).await.unwrap();
        assert_eq!(
            initial_index
                .get_all_relations(&initial_read)
                .await
                .unwrap(),
            vec![("note-alpha".into(), "note-beta".into(), "informs".into())],
            "the fixture starts with the edge whose removal recovery must converge"
        );
        drop(initial_index);
        drop(initial_read);
        let ready_vector = vec![0.25; schema::EMBEDDING_DIM as usize];
        let seed_lock = crate::workspace::lock::acquire_workspace_lock(&workspace)
            .await
            .unwrap();
        let seed_store = LanceStore::open_for_write(&workspace, &seed_lock)
            .await
            .unwrap();
        seed_store
            .seed_semantic_vector_for_test(&seed_lock, "NOTE-003", &ready_vector)
            .await
            .unwrap();
        let seeded = seed_store
            .get_record(&seed_lock, "NOTE-003")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(seeded.embedding.as_deref(), Some(ready_vector.as_slice()));
        drop(seed_store);
        drop(seed_lock);

        let lock = crate::workspace::lock::acquire_workspace_lock(&workspace)
            .await
            .unwrap();
        let history = AuxiliaryStore::open_history_or_create(&workspace)
            .await
            .unwrap();
        let receipt = ChangeLogEntry {
            timestamp: "2026-11-21T00:00:00Z".into(),
            artifact_id: "NOTE-001".into(),
            canonical_key: Some("note-alpha".into()),
            action: "create".into(),
            field: None,
            old_value: None,
            new_value: None,
            source: "fixture".into(),
            commit_hash: None,
        };
        history.log_change(&receipt).await.unwrap();
        drop(history);
        drop(lock);
        let marker_before = migrate::read_identity_v5_marker(&workspace.join("lance"))
            .unwrap()
            .unwrap();
        let profile = migrate::test_identity_profile(&workspace).unwrap();
        assert_eq!(
            marker_before
                .embeddings
                .as_ref()
                .map(|value| value.profile_digest.as_str()),
            Some(profile.profile_digest.as_str())
        );
        assert_eq!(
            marker_before
                .semantic
                .as_ref()
                .and_then(|value| value.active_profile_digest.as_deref()),
            Some(profile.profile_digest.as_str())
        );

        let staged_alpha = linked_alpha.replace("Original alpha.", "Staged edit.");
        std::fs::write(&alpha, staged_alpha).unwrap();
        let owner = acquire_rooted_v5_owner(&capability, deadline)
            .await
            .unwrap();
        let rooted_lock = crate::workspace::lock::acquire_rooted_workspace_lock(&owner, deadline)
            .await
            .unwrap();
        let drain = crate::constellation::runtime::DrainControl::never();
        let pending = migrate::prepare_legacy_semantic_rebuild_rooted(
            &capability,
            None,
            &owner,
            &rooted_lock,
            migrate::RootedReconcileMode::Explicit,
            deadline,
            &drain,
        )
        .await
        .unwrap();
        assert_eq!(
            migrate::pending_legacy_semantic_rebuild_rooted(&rooted_lock.index_dir().unwrap())
                .unwrap()
                .as_deref(),
            Some(pending.as_str()),
            "the staged real-index transaction remains pending before recovery"
        );
        drop(rooted_lock);
        drop(owner);

        std::fs::write(
            &alpha,
            "---\nid: NOTE-001\nslug: note-alpha\nkind: note\nstatus: draft\ntitle: Alpha final\n---\n\nFinal edit.\n",
        )
        .unwrap();
        std::fs::remove_file(&beta).unwrap();
        let changes = LanceStore::reconcile_identity_v5_source(&capability, None, deadline)
            .await
            .unwrap();
        assert_eq!(
            changes
                .iter()
                .map(|change| (change.canonical_key.as_str(), change.action))
                .collect::<BTreeMap<_, _>>(),
            BTreeMap::from([("note-alpha", "update"), ("note-beta", "delete")])
        );
        assert!(
            migrate::pending_legacy_semantic_rebuild(&workspace)
                .unwrap()
                .is_none()
        );

        let read_lock = crate::workspace::lock::acquire_workspace_read_lock(&workspace)
            .await
            .unwrap();
        let reconciled = LanceStore::open(&workspace).await.unwrap();
        let records = reconciled.list_records(&read_lock, None).await.unwrap();
        assert_eq!(
            records
                .iter()
                .map(|record| record.canonical_key.as_str())
                .collect::<Vec<_>>(),
            ["note-alpha", "note-gamma"]
        );
        let gamma_record = reconciled
            .get_record(&read_lock, "note-gamma")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(gamma_record.title, "Gamma");
        assert_eq!(
            gamma_record.embedding.as_deref(),
            Some(ready_vector.as_slice()),
            "no-grant text recovery must preserve the untouched ready vector"
        );
        let alpha_record = reconciled
            .get_record(&read_lock, "note-alpha")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(alpha_record.title, "Alpha final");
        assert_eq!(alpha_record.body.trim(), "Final edit.");
        assert!(
            alpha_record.embedding.is_none(),
            "structural recovery must not invent vector readiness"
        );
        assert!(
            reconciled
                .get_all_relations(&read_lock)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            serde_json::to_value(
                reconciled
                    .get_change_log(&read_lock, None, None, 10)
                    .await
                    .unwrap()
            )
            .unwrap(),
            serde_json::to_value(vec![receipt]).unwrap(),
            "recovery must preserve historical receipts"
        );
        let marker_after = migrate::read_identity_v5_marker(&workspace.join("lance"))
            .unwrap()
            .unwrap();
        assert_eq!(marker_after.embeddings, marker_before.embeddings);
        assert_eq!(marker_after.semantic, marker_before.semantic);
    }

    #[cfg(all(unix, feature = "semantic-search"))]
    #[tokio::test]
    async fn legacy_semantic_inference_releases_workspace_lock_and_retries_changed_source() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        let workspace = store.workspace.clone();
        let config = workspace.join("config.yaml");
        let original_config = std::fs::read_to_string(&config).unwrap();
        std::fs::write(
            &config,
            format!("{original_config}\nembedding:\n  model: forgeplan-test\n"),
        )
        .unwrap();
        let artifact = sample_artifact("PRD-301");
        store.create_artifact(&guard, &artifact).await.unwrap();
        let path = workspace.join("prds/PRD-301.md");
        std::fs::write(&path, format!(
            "---\nid: PRD-301\nkind: prd\nstatus: draft\nauthor: test-author\ntitle: {}\n---\n\n{}\n",
            artifact.title, artifact.body
        )).unwrap();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        let resume_rx = std::sync::Mutex::new(resume_rx);
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let backend_calls = calls.clone();
        let _backend = install_semantic_backend_for_test(
            &workspace,
            Arc::new(move |_| {
                if backend_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                    started_tx.send(()).map_err(anyhow::Error::new)?;
                    resume_rx
                        .lock()
                        .map_err(|_| anyhow::anyhow!("resume mutex poisoned"))?
                        .recv_timeout(Duration::from_secs(15))
                        .map_err(anyhow::Error::new)?;
                }
                Ok(vec![0.5; schema::EMBEDDING_DIM as usize])
            }),
        )
        .unwrap();
        drop(store);
        drop(guard);
        let grant = semantic_test_grant(&workspace).await.unwrap();
        let drain = tokio::spawn(async move {
            LanceStore::drain_identity_semantic_backlog(
                &grant.authorized,
                std::time::Instant::now() + Duration::from_secs(30),
            )
            .await
        });
        let started =
            tokio::task::spawn_blocking(move || started_rx.recv_timeout(Duration::from_secs(15)))
                .await
                .unwrap();
        let mutation = if started.is_ok() {
            match tokio::time::timeout(
                Duration::from_secs(5),
                crate::workspace::lock::acquire_workspace_lock(&workspace),
            )
            .await
            {
                Ok(Ok(guard)) => {
                    let store = LanceStore::open_for_write(&workspace, &guard)
                        .await
                        .unwrap();
                    let context =
                        crate::projection::MutationContext::new(&workspace, &guard, Some(&store));
                    let result = crate::projection::add_tags_with_projection(
                        &context,
                        "PRD-301",
                        &["during-inference".into()],
                    )
                    .await;
                    drop(store);
                    drop(guard);
                    result.is_ok()
                }
                _ => false,
            }
        } else {
            false
        };
        let _ = resume_tx.send(());
        let drained = tokio::time::timeout(Duration::from_secs(30), drain).await;
        assert!(started.is_ok(), "semantic worker did not start");
        assert!(
            mutation,
            "canonical mutation was blocked by semantic inference"
        );
        assert!(
            matches!(drained, Ok(Ok(Ok(())))),
            "same invocation must finish after source change"
        );
        assert!(calls.load(std::sync::atomic::Ordering::SeqCst) >= 2);
    }

    #[cfg(all(unix, feature = "semantic-search"))]
    #[tokio::test]
    async fn identity_profile_claim_does_not_replace_a_different_served_profile() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        let workspace = store.workspace.clone();
        let config = workspace.join("config.yaml");
        let original = std::fs::read_to_string(&config).unwrap();
        std::fs::write(
            &config,
            format!("{original}\nembedding:\n  model: forgeplan-test\n  chunk_size: 42\n"),
        )
        .unwrap();
        let _backend = install_semantic_backend_for_test(
            &workspace,
            Arc::new(|_| Ok(vec![0.5; schema::EMBEDDING_DIM as usize])),
        )
        .unwrap();
        let first = migrate::test_identity_profile(&workspace).unwrap();
        migrate::publish_identity_semantic_profile(&workspace, &first, &guard).unwrap();
        migrate::publish_identity_semantic_profile(&workspace, &first, &guard).unwrap();
        let before = migrate::read_identity_v5_marker(&workspace.join("lance"))
            .unwrap()
            .unwrap();
        std::fs::write(
            &config,
            format!("{original}\nembedding:\n  model: forgeplan-test\n  chunk_size: 43\n"),
        )
        .unwrap();
        let replacement = migrate::test_identity_profile(&workspace).unwrap();
        assert_ne!(first.profile_digest, replacement.profile_digest);
        assert!(
            migrate::publish_identity_semantic_profile(&workspace, &replacement, &guard).is_err()
        );
        let after = migrate::read_identity_v5_marker(&workspace.join("lance"))
            .unwrap()
            .unwrap();
        assert_eq!(before, after, "failed adoption must preserve the marker");
    }

    #[cfg(all(unix, feature = "semantic-search"))]
    #[tokio::test]
    async fn legacy_semantic_drain_processes_more_than_one_bounded_batch() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        let workspace = store.workspace.clone();
        let config = workspace.join("config.yaml");
        let original = std::fs::read_to_string(&config).unwrap();
        std::fs::write(
            &config,
            format!("{original}\nembedding:\n  model: forgeplan-test\n"),
        )
        .unwrap();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let backend_calls = calls.clone();
        let _backend = install_semantic_backend_for_test(
            &workspace,
            Arc::new(move |_| {
                backend_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(vec![0.5; schema::EMBEDDING_DIM as usize])
            }),
        )
        .unwrap();
        for number in 1..=65 {
            let id = format!("PRD-{number:03}");
            let artifact = sample_artifact(&id);
            store.create_artifact(&guard, &artifact).await.unwrap();
            std::fs::write(workspace.join("prds").join(format!("{id}.md")), format!(
                "---\nid: {id}\nkind: prd\nstatus: draft\nauthor: test-author\ntitle: {}\n---\n\n{}\n",
                artifact.title, artifact.body
            )).unwrap();
        }
        drop(store);
        drop(guard);
        let grant = semantic_test_grant(&workspace).await.unwrap();
        let profile_control = crate::constellation::runtime::DrainControl::never();
        let profile = controlled_identity_profile(
            grant.authorized.model_policy(),
            &workspace,
            std::time::Instant::now() + Duration::from_secs(30),
            &profile_control,
        )
        .await
        .unwrap();
        assert_eq!(
            profile.profile_digest,
            migrate::test_identity_profile(&workspace)
                .unwrap()
                .profile_digest
        );
        let cancelled = crate::constellation::runtime::DrainControl::never();
        cancelled.request_stop();
        assert!(
            controlled_identity_profile(
                grant.authorized.model_policy(),
                &workspace,
                std::time::Instant::now() + Duration::from_secs(30),
                &cancelled,
            )
            .await
            .is_err()
        );
        LanceStore::drain_identity_semantic_backlog(
            &grant.authorized,
            std::time::Instant::now() + Duration::from_secs(120),
        )
        .await
        .unwrap();
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 65);
        let deadline = std::time::Instant::now() + Duration::from_secs(120);
        let readiness = LanceStore::verify_identity_semantic_ready(&grant.authorized, deadline)
            .await
            .unwrap();
        let (captured, _) = migrate::capture_identity_v5_source_rooted(
            readiness.root(),
            &workspace,
            &mut crate::constellation::capture::CaptureBudget::until(deadline),
        )
        .await
        .unwrap();
        assert!(readiness.matches_capture(&captured).unwrap());
        let hits = LanceStore::query_identity_semantic(
            &grant.authorized,
            &readiness,
            &captured,
            "test query",
            3,
            deadline,
        )
        .await
        .unwrap();
        assert_eq!(hits.len(), 3);
        assert!(hits.iter().all(|hit| hit.similarity().is_finite()));
        let source = workspace.join("prds/PRD-001.md");
        let original_source = std::fs::read(&source).unwrap();
        std::fs::write(
            &source,
            b"---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: changed\n---\nchanged\n",
        )
        .unwrap();
        let (changed, _) = migrate::capture_identity_v5_source_rooted(
            readiness.root(),
            &workspace,
            &mut crate::constellation::capture::CaptureBudget::until(deadline),
        )
        .await
        .unwrap();
        assert!(!readiness.matches_capture(&changed).unwrap());
        assert!(
            LanceStore::query_identity_semantic(
                &grant.authorized,
                &readiness,
                &changed,
                "test query",
                3,
                deadline
            )
            .await
            .is_err()
        );
        assert!(
            LanceStore::verify_identity_semantic_ready(&grant.authorized, deadline)
                .await
                .is_err()
        );
        std::fs::write(&source, original_source).unwrap();
        let guard = crate::workspace::lock::acquire_workspace_read_lock(&workspace)
            .await
            .unwrap();
        let store = LanceStore::open(&workspace).await.unwrap();
        store.verify_semantic_read_ready(&guard).await.unwrap();
    }
    #[tokio::test]
    async fn explicit_v5_text_reconciliation_runs_without_semantic_authority() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        let workspace = store.workspace.clone();
        let source = workspace.join("prds/PRD-402-text-only.md");
        std::fs::write(
            &source,
            "---\nid: PRD-402\nslug: prd-text-only\nkind: prd\nstatus: draft\ntitle: Text only\n---\n\nCanonical text.\n",
        ).unwrap();
        drop(store);
        drop(guard);

        let canonical = workspace.canonicalize().unwrap();
        let mut budget = crate::constellation::capture::CaptureBudget::default();
        let opened = crate::constellation::source_root::OpenedSourceRoot::open_registered(
            &canonical,
            &mut budget,
        )
        .unwrap();
        let capability =
            crate::constellation::facade::MaintainCapability::from_opened_root(canonical, opened)
                .unwrap();
        let changes = LanceStore::reconcile_identity_v5_source(
            &capability,
            None,
            std::time::Instant::now() + Duration::from_secs(60),
        )
        .await
        .unwrap();
        assert!(
            changes
                .iter()
                .any(|change| change.canonical_key == "prd-text-only")
        );

        let read_guard = crate::workspace::lock::acquire_workspace_read_lock(&workspace)
            .await
            .unwrap();
        let reopened = LanceStore::open(&workspace).await.unwrap();
        let record = reopened
            .get_record(&read_guard, "prd-text-only")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(record.body, "Canonical text.\n");
        assert!(
            record.embedding.is_none(),
            "text reconciliation must not invent semantic readiness"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reconciliation_result_excludes_writer_after_owner_release() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        let workspace = store.workspace.clone();
        std::fs::write(
            workspace.join("prds/PRD-401-source.md"),
            "---\nid: PRD-401\nslug: prd-source-added\nkind: prd\nstatus: draft\ntitle: Source addition\n---\n\nSource body.\n",
        )
        .unwrap();
        drop(store);
        drop(guard);

        let hook = Arc::new(IdentityReconcileBoundaryHook::default());
        IDENTITY_RECONCILE_BOUNDARY_HOOKS
            .lock()
            .unwrap()
            .insert(workspace.clone(), hook.clone());
        let fixture = semantic_test_grant(&workspace).await.unwrap();
        let reconcile = tokio::spawn(async move {
            LanceStore::reconcile_identity_v5_source(
                fixture.authorized.maintenance_capability(),
                Some(&fixture.authorized),
                std::time::Instant::now() + Duration::from_secs(120),
            )
            .await
        });
        tokio::time::timeout(Duration::from_secs(10), hook.reached.notified())
            .await
            .expect("reconciliation did not reach the post-owner boundary");

        let writer_result: anyhow::Result<()> = async {
            let writer_guard = crate::workspace::lock::acquire_workspace_lock(&workspace).await?;
            let writer = LanceStore::open_for_write(&workspace, &writer_guard).await?;
            let foreign = NewArtifact {
                canonical_key: "prd-foreign-writer".into(),
                id: "PRD-402".into(),
                kind: "prd".into(),
                status: "draft".into(),
                title: "Foreign writer".into(),
                body: "Concurrent body.".into(),
                depth: "standard".into(),
                author: None,
                parent_epic: None,
                valid_until: None,
                tags: Vec::new(),
            };
            writer.create_artifact(&writer_guard, &foreign).await?;
            drop(writer);
            drop(writer_guard);
            Ok(())
        }
        .await;
        hook.resume.notify_one();
        let changes = reconcile.await.unwrap().unwrap();
        IDENTITY_RECONCILE_BOUNDARY_HOOKS
            .lock()
            .unwrap()
            .remove(&workspace);
        writer_result.unwrap();
        assert_eq!(
            changes,
            vec![IdentityV5ReconcileChange {
                canonical_key: "prd-source-added".into(),
                display_id: "PRD-401".into(),
                action: "create",
            }]
        );

        let read = crate::workspace::lock::acquire_workspace_read_lock(&workspace)
            .await
            .unwrap();
        let latest = LanceStore::open(&workspace).await.unwrap();
        assert!(
            latest
                .get_record(&read, "prd-source-added")
                .await
                .unwrap()
                .is_some()
        );
        assert_eq!(
            latest
                .get_record(&read, "prd-foreign-writer")
                .await
                .unwrap()
                .unwrap()
                .title,
            "Foreign writer"
        );
    }

    #[cfg(feature = "semantic-search")]
    #[tokio::test]
    async fn semantic_read_rejects_source_drift_and_pending_rows_without_repair() {
        use crate::workspace::lock::acquire_workspace_lock;

        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        let config = store.workspace.join("config.yaml");
        let original_config = std::fs::read_to_string(&config).unwrap();
        std::fs::write(
            &config,
            format!("{original_config}\nembedding:\n  model: forgeplan-test\n"),
        )
        .unwrap();
        let vector = vec![0.5; schema::EMBEDDING_DIM as usize];
        let backend_vector = vector.clone();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let backend_calls = Arc::clone(&calls);
        let _backend = install_semantic_backend_for_test(
            &store.workspace,
            Arc::new(move |_| {
                backend_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(backend_vector.clone())
            }),
        )
        .unwrap();
        let artifact = sample_artifact("PRD-301");
        store.create_artifact(&guard, &artifact).await.unwrap();
        let dir = store.workspace.join("prds");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("PRD-301.md");
        let document = format!(
            "---\nid: PRD-301\nkind: prd\nstatus: draft\nauthor: test-author\ntitle: {}\n---\n\n{}",
            artifact.title, artifact.body,
        );
        std::fs::write(&path, &document).unwrap();
        let grant = semantic_test_grant(&store.workspace).await.unwrap();
        // The real vector query takes its own workspace lock for readiness.
        drop(guard);
        let query_deadline = || std::time::Instant::now() + Duration::from_secs(30);
        let foreign_tmp = TempDir::new().unwrap();
        let foreign_workspace =
            crate::workspace::init_workspace(foreign_tmp.path(), "foreign-query").unwrap();
        let foreign_grant = semantic_test_grant(&foreign_workspace).await.unwrap();
        let error = store
            .vector_search(&foreign_grant.authorized, "test", 1, query_deadline())
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("semantic search authority does not match the held workspace"),
            "{error}"
        );
        let expired_deadline = std::time::Instant::now() - Duration::from_secs(1);
        let error = store
            .vector_search(&grant.authorized, "test", 1, expired_deadline)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("deadline exceeded"), "{error}");

        let guard = acquire_workspace_lock(&store.workspace).await.unwrap();
        store
            .seed_semantic_vector_for_test(&guard, "PRD-301", &vector)
            .await
            .unwrap();
        assert!(store.verify_semantic_read_ready(&guard).await.is_ok());
        let version = store.artifacts.version().await.unwrap();
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        let valid_config = std::fs::read_to_string(&config).unwrap();
        std::fs::write(&config, format!("{valid_config}  chunk_size: 123\n")).unwrap();
        assert!(store.verify_semantic_read_ready(&guard).await.is_err());
        drop(guard);
        let error = store
            .vector_search(&grant.authorized, "test", 1, query_deadline())
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("semantic readiness policy differs from the captured workspace"),
            "{error}"
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        let guard = acquire_workspace_lock(&store.workspace).await.unwrap();
        std::fs::write(&config, &valid_config).unwrap();

        let row = store.get_record(&guard, "PRD-301").await.unwrap().unwrap();
        let with_timestamps = document.replace(
            "kind: prd\n",
            &format!(
                "kind: prd\ncreated: '{}'\nupdated: '{}'\n",
                row.created_at, row.updated_at
            ),
        );
        std::fs::write(&path, &with_timestamps).unwrap();
        assert!(store.verify_semantic_read_ready(&guard).await.is_ok());
        std::fs::write(
            &path,
            with_timestamps.replace(&row.updated_at, "2000-01-01T00:00:00Z"),
        )
        .unwrap();
        assert!(store.verify_semantic_read_ready(&guard).await.is_err());
        std::fs::write(&path, &document).unwrap();
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        let journal = store.workspace.join("lance/legacy-semantic-rebuild");
        let transaction = journal.join("0123456789abcdef0123456789abcdef");
        std::fs::create_dir_all(&transaction).unwrap();
        store.verify_semantic_read_ready(&guard).await.unwrap_err();
        assert!(
            transaction.is_dir(),
            "a read must leave recovery evidence intact"
        );
        assert_eq!(std::fs::read(&path).unwrap(), document.as_bytes());
        std::fs::remove_dir_all(&journal).unwrap();
        assert_eq!(store.artifacts.version().await.unwrap(), version);

        std::fs::write(
            &path,
            document.replace("Test body content.", "Changed body."),
        )
        .unwrap();
        drop(guard);
        let error = store
            .vector_search(&grant.authorized, "test", 1, query_deadline())
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("semantic readiness source has moved"),
            "{error}"
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(store.artifacts.version().await.unwrap(), version);
        let guard = acquire_workspace_lock(&store.workspace).await.unwrap();
        std::fs::write(&path, &document).unwrap();

        let extra = dir.join("PRD-302.md");
        std::fs::write(
            &extra,
            "---\nid: PRD-302\nkind: prd\ntitle: Other\n---\n\nOther.\n",
        )
        .unwrap();
        assert!(store.verify_semantic_read_ready(&guard).await.is_err());
        std::fs::remove_file(&extra).unwrap();

        let duplicate = dir.join("duplicate.md");
        std::fs::write(&duplicate, &document).unwrap();
        assert!(store.verify_semantic_read_ready(&guard).await.is_err());
        std::fs::remove_file(&duplicate).unwrap();

        std::fs::remove_file(&path).unwrap();
        assert!(store.verify_semantic_read_ready(&guard).await.is_err());
        assert_eq!(store.artifacts.version().await.unwrap(), version);
        std::fs::write(&path, &document).unwrap();
        let mut pending = sample_artifact("PRD-302");
        pending.canonical_key = "prd-second".to_string();
        store.create_artifact(&guard, &pending).await.unwrap();
        std::fs::write(&extra, format!(
            "---\nid: PRD-302\nslug: prd-second\nkind: prd\nstatus: draft\nauthor: test-author\ntitle: {}\n---\n\n{}",
            pending.title, pending.body,
        )).unwrap();
        let pending_version = store.artifacts.version().await.unwrap();
        let pending_source = std::fs::read(&extra).unwrap();
        assert!(!journal.exists());
        store.verify_semantic_read_ready(&guard).await.unwrap_err();
        assert_eq!(store.artifacts.version().await.unwrap(), pending_version);
        assert_eq!(std::fs::read(&extra).unwrap(), pending_source);
        assert!(
            !journal.exists(),
            "a read must not create a recovery journal"
        );
        store
            .seed_semantic_vector_for_test(&guard, "PRD-302", &vector)
            .await
            .unwrap();
        store
            .artifacts
            .update()
            .only_if("canonical_key = 'prd-second'")
            .column("semantic_vector_digest", "'invalid'")
            .execute()
            .await
            .unwrap();
        drop(guard);
        let error = store
            .vector_search(&grant.authorized, "test", 1, query_deadline())
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(
                "semantic row 'prd-second' does not match its pinned input and vector provenance"
            ),
            "{error}"
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        let competing_vector: Vec<f32> = (0..schema::EMBEDDING_DIM)
            .map(|index| if index % 2 == 0 { 0.5 } else { -0.5 })
            .collect();
        let guard = acquire_workspace_lock(&store.workspace).await.unwrap();
        store
            .seed_semantic_vector_for_test(&guard, "prd-second", &competing_vector)
            .await
            .unwrap();
        let parent_document = document.replace("kind: prd\n", "kind: prd\nparent_epic: PRD-302\n");
        std::fs::write(&path, &parent_document).unwrap();
        store
            .artifacts
            .update()
            .only_if("canonical_key = 'PRD-301'")
            .column("parent_epic", "'PRD-302'")
            .execute()
            .await
            .unwrap();
        assert!(store.verify_semantic_read_ready(&guard).await.is_err());
        store
            .artifacts
            .update()
            .only_if("canonical_key = 'PRD-301'")
            .column("parent_epic", "'prd-second'")
            .execute()
            .await
            .unwrap();
        assert!(store.verify_semantic_read_ready(&guard).await.is_ok());

        // Exercise the real query while the row matches the canonical body
        // exactly. The legacy compatibility checks below accept other forms.
        drop(guard);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        let hits = store
            .vector_search(&grant.authorized, "test", 1, query_deadline())
            .await
            .unwrap();
        assert_eq!(hits[0].record.canonical_key, "PRD-301");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        let guard = acquire_workspace_lock(&store.workspace).await.unwrap();

        // Body-only rows must accept CRLF delimiters without discarding body
        // whitespace or treating the delimiter separator as body content.
        std::fs::write(&path, parent_document.replace('\n', "\r\n")).unwrap();
        assert!(store.verify_semantic_read_ready(&guard).await.is_ok());
        std::fs::write(
            &path,
            parent_document
                .replace("Test body content.", "Test\n\nbody content.")
                .replace('\n', "\r\n"),
        )
        .unwrap();
        assert!(store.verify_semantic_read_ready(&guard).await.is_err());

        // A migration may index full Markdown rather than body-only text.
        store
            .artifacts
            .update()
            .only_if("canonical_key = 'PRD-301'")
            .column("body", format!("'{}'", parent_document.replace('\'', "''")))
            .execute()
            .await
            .unwrap();
        store
            .seed_semantic_vector_for_test(&guard, "PRD-301", &vector)
            .await
            .unwrap();
        std::fs::write(&path, parent_document.replace('\n', "\r\n")).unwrap();
        assert!(store.verify_semantic_read_ready(&guard).await.is_ok());

        let relation =
            convert::relation_to_batch("PRD-301", "prd-second", "informs", "2026-01-01T00:00:00Z")
                .unwrap();
        store.relations.add(vec![relation]).execute().await.unwrap();
        let error = store
            .verify_semantic_read_ready(&guard)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("relations differ"), "{error}");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        store
            .relations
            .delete("source_id = 'PRD-301'")
            .await
            .unwrap();
        let duplicate_links = parent_document.replace(
            "title: Test PRD PRD-301\n",
            "title: Test PRD PRD-301\nlinks:\n  - target: RFC-999\n    relation: informs\n  - target: RFC-999\n    relation: informs\n",
        );
        std::fs::write(&path, duplicate_links).unwrap();
        store
            .artifacts
            .update()
            .only_if("canonical_key = 'PRD-301'")
            .column("body", "'## Summary\n\nTest body content.'")
            .execute()
            .await
            .unwrap();
        store
            .seed_semantic_vector_for_test(&guard, "PRD-301", &vector)
            .await
            .unwrap();
        let resolved_edge =
            convert::relation_to_batch("PRD-301", "RFC-999", "informs", "2026-01-01T00:00:00Z")
                .unwrap();
        store
            .relations
            .add(vec![resolved_edge])
            .execute()
            .await
            .unwrap();
        drop(guard);
        let hits = store
            .vector_search(&grant.authorized, "test", 1, query_deadline())
            .await
            .unwrap();
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(
            hits.len(),
            1,
            "semantic coverage must return the indexed target"
        );
        assert_eq!(hits[0].record.canonical_key, "PRD-301");
        assert_eq!(hits[0].record.body, "## Summary\n\nTest body content.");
        assert!(
            (hits[0].similarity() - 1.0).abs() < 0.001,
            "duplicate source links must not lower the target's semantic score"
        );
    }

    async fn make_read_store(
        tmp: &TempDir,
    ) -> (LanceStore, crate::workspace::lock::WorkspaceReadLock) {
        let (store, guard) = make_store(tmp).await;
        drop(guard);
        let ws = tmp.path().join(".forgeplan");
        let permit = crate::workspace::lock::acquire_workspace_read_lock(&ws)
            .await
            .unwrap();
        (store, permit)
    }

    #[tokio::test]
    async fn init_new_requires_empty_workspace_and_produces_writable_v5() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join(".forgeplan");
        let lock = crate::workspace::lock::acquire_workspace_lock(&ws)
            .await
            .unwrap();
        let store = LanceStore::init_new(&ws, &lock).await.unwrap();
        store.ensure_identity_v5_writable(&lock).unwrap();
        assert_eq!(store.workspace_path(), ws.as_path());
        assert!(
            migrate::read_identity_v5_marker(&ws.join("lance"))
                .unwrap()
                .is_some()
        );
        assert!(LanceStore::init_new(&ws, &lock).await.is_err());

        let other = tmp.path().join("existing");
        let other_lock = crate::workspace::lock::acquire_workspace_lock(&other)
            .await
            .unwrap();
        tokio::fs::create_dir_all(other.join("prds")).await.unwrap();
        tokio::fs::write(
            other.join("prds/old.md"),
            "---\nid: PRD-001\ntitle: Old\n---\nbody\n",
        )
        .await
        .unwrap();
        assert!(LanceStore::init_new(&other, &other_lock).await.is_err());
        assert!(
            migrate::read_identity_v5_marker(&other.join("lance"))
                .unwrap()
                .is_none()
        );
    }

    // ─────────────────────────────────────────────────────────────────
    // PROB-075 F-4: lancedb::Error downcast in `is_stale_manifest_error`.
    // Defence-in-depth — Pass 1 typed match for a synthetic
    // `lancedb::Error::Lance` that wraps a lance error with the
    // stale-fragment marker. Cannot construct a real `lance::Error`
    // without a direct dep, so we instead exercise Pass 2 (bare string
    // fallback) and assert Pass 1 rejects unrelated `Not found:` text.
    // ─────────────────────────────────────────────────────────────────

    #[test]
    fn is_stale_manifest_error_matches_lance_data_fragment() {
        // Bare lance-shaped Display text wrapped in anyhow. Pass 1
        // downcast finds no `lancedb::Error` in the chain (anyhow!
        // flattens), so Pass 2 fires and matches via the path marker.
        let err = anyhow::anyhow!(
            "Not found: /workspace/.forgeplan/lance/artifacts.lance/data/abc123.lance, location: x"
        );
        assert!(
            is_stale_manifest_error(&err),
            "Pass 2 string-match must catch lance data-fragment NotFound"
        );
    }

    #[test]
    fn is_stale_manifest_error_matches_versions_fragment() {
        let err = anyhow::anyhow!(
            "Not found: /ws/.forgeplan/lance/artifacts.lance/_versions/0001.manifest"
        );
        assert!(
            is_stale_manifest_error(&err),
            "Pass 2 string-match must catch lance _versions marker"
        );
    }

    #[test]
    fn is_stale_manifest_error_rejects_unrelated_not_found() {
        // The F-4 audit concern: artifact body content that happens to
        // echo `Not found:` MUST NOT trigger a stale refresh. Without
        // the LanceDB-specific path marker (`/data/` or `/_versions/`),
        // the heuristic returns false.
        let err = anyhow::anyhow!("Not found: /etc/hostname"); // no .lance marker
        assert!(
            !is_stale_manifest_error(&err),
            "unrelated NotFound (no .lance marker) must NOT be classified as stale"
        );

        let err = anyhow::anyhow!("Not found: artifact PRD-001 in store"); // application-layer
        assert!(
            !is_stale_manifest_error(&err),
            "application-layer NotFound must NOT be classified as stale"
        );
    }

    #[test]
    fn is_stale_manifest_error_typed_downcast_lancedb_lance_variant() {
        // F-4 Pass 1: confirm we can downcast to `lancedb::Error` from an
        // anyhow chain (regardless of which variant). We can't construct
        // `lance::Error` directly (transitive dep — see ADR-style note
        // in `MutationError::from_store_err` rationale), so we exercise
        // the typed downcast against a constructible variant (Schema)
        // and assert two contracts:
        //   1. Pass 1 typed downcast succeeds — i.e. `cause.downcast_ref::<lancedb::Error>()`
        //      returns `Some` from the chain.
        //   2. The Schema variant is correctly REJECTED (it's a fatal,
        //      not a stale event), which means Pass 1's `if let Lance`
        //      arm did not fire — exactly the F-4 audit concern about
        //      distinguishing genuine fatals from stale events.
        //
        // Real-world Pass 1 coverage of `Lance { source }` lives in the
        // integration test `stale_handle_auto_recovers_after_external_reindex`
        // which generates a real `lance_core::Error::NotFound` via disk
        // state manipulation. Pass 2 (string fallback) is covered by the
        // `is_stale_manifest_error_matches_*` tests above.
        let lance_db_err: lancedb::Error = lancedb::Error::Schema {
            message: "Not found: /ws/.forgeplan/lance/data/x.lance".to_string(),
        };
        let err: anyhow::Error = anyhow::Error::new(lance_db_err);

        // Contract 1: typed downcast works against the anyhow chain.
        let typed = err.chain().find_map(|c| c.downcast_ref::<lancedb::Error>());
        assert!(
            typed.is_some(),
            "typed downcast to lancedb::Error must succeed against anyhow chain (F-4 prerequisite)"
        );

        // Contract 2: Schema variant rejected as stale (it's fatal).
        // Note: Pass 1 finds `lancedb::Error::Schema`, not `::Lance`, so
        // the `if let Lance` doesn't match. Pass 2 then runs but the
        // `Display` of Schema is "Schema Error: Not found: ..." which
        // does NOT start with `Not found:`, so Pass 2 also rejects.
        assert!(
            !is_stale_manifest_error(&err),
            "lancedb::Error::Schema must NOT be classified as stale (it's a genuine fatal)"
        );
    }

    // ─────────────────────────────────────────────────────────────────
    // PROB-075 F-3: should_skip_refresh debounce + diagnostic counter.
    // ─────────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn should_skip_refresh_first_call_proceeds() {
        let tmp = TempDir::new().unwrap();
        let (store, _guard) = make_store(&tmp).await;
        // last_refresh_ms initialised to 0 — first call always proceeds.
        assert!(
            !store.should_skip_refresh(),
            "first should_skip_refresh after init must proceed (last_refresh_ms == 0)"
        );
    }

    #[tokio::test]
    async fn should_skip_refresh_within_debounce_window_skips() {
        let tmp = TempDir::new().unwrap();
        let (store, _guard) = make_store(&tmp).await;

        // First call proceeds.
        assert!(!store.should_skip_refresh());
        // Immediately-following call within the same debounce window MUST skip.
        assert!(
            store.should_skip_refresh(),
            "second call inside {}ms window must skip",
            REFRESH_DEBOUNCE_MS
        );
        // Even a third rapid call stays skipped.
        assert!(store.should_skip_refresh());
    }

    #[tokio::test]
    async fn should_skip_refresh_after_window_proceeds() {
        let tmp = TempDir::new().unwrap();
        let (store, _guard) = make_store(&tmp).await;

        // Burn the first slot.
        assert!(!store.should_skip_refresh());
        // Sleep just past the debounce window.
        tokio::time::sleep(Duration::from_millis((REFRESH_DEBOUNCE_MS as u64) + 50)).await;
        // Next call after window elapsed proceeds.
        assert!(
            !store.should_skip_refresh(),
            "call after debounce window expires must proceed"
        );
    }

    #[tokio::test]
    async fn refresh_call_count_bumps_on_actual_refresh() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        assert_eq!(store.refresh_call_count(), 0, "fresh store starts at 0");

        store
            .refresh(&guard)
            .await
            .expect("refresh on healthy handle");
        assert_eq!(
            store.refresh_call_count(),
            1,
            "successful refresh must bump counter by 1"
        );

        store.refresh(&guard).await.expect("second refresh");
        assert_eq!(
            store.refresh_call_count(),
            2,
            "second successful refresh increments to 2"
        );
    }

    fn sample_artifact(id: &str) -> NewArtifact {
        NewArtifact {
            canonical_key: id.to_string(),
            id: id.to_string(),
            kind: "prd".to_string(),
            status: "draft".to_string(),
            title: format!("Test PRD {}", id),
            body: "## Summary\n\nTest body content.".to_string(),
            depth: "standard".to_string(),
            author: Some("test-author".to_string()),
            parent_epic: None,
            valid_until: None,
            tags: Vec::new(),
        }
    }

    #[tokio::test]
    async fn init_creates_tables() {
        let tmp = TempDir::new().unwrap();
        let ws = crate::workspace::init_workspace(tmp.path(), "store-tests").unwrap();
        let guard = crate::workspace::lock::acquire_workspace_lock(&ws)
            .await
            .unwrap();
        let store = LanceStore::init_new(&ws, &guard).await.unwrap();

        // Should be able to list (empty) artifacts without error
        let artifacts = store.list_artifacts(&guard, None).await.unwrap();
        assert!(artifacts.is_empty());
    }

    #[tokio::test]
    async fn create_and_get_artifact() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;

        let artifact = sample_artifact("PRD-001");
        let id = store.create_artifact(&guard, &artifact).await.unwrap();
        assert_eq!(id, "PRD-001");

        let retrieved = store.get_artifact(&guard, "PRD-001").await.unwrap();
        assert!(retrieved.is_some());
        let summary = retrieved.unwrap();
        assert_eq!(summary.id, "PRD-001");
        assert_eq!(summary.kind, "prd");
        assert_eq!(summary.status, "draft");
    }

    #[tokio::test]
    async fn get_nonexistent_artifact_returns_none() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_read_store(&tmp).await;

        let result = store.get_artifact(&guard, "PRD-999").await.unwrap();
        assert!(result.is_none());
    }
    #[tokio::test]
    async fn get_record_by_canonical_key_does_not_resolve_the_key_as_an_alias() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        for (canonical_key, id, title) in [
            ("prd-ordinary", "PRD-001", "Alias claimant"),
            ("PRD-001", "PRD-002", "Exact key"),
        ] {
            store
                .replace_record(
                    &guard,
                    &ArtifactRecord {
                        canonical_key: canonical_key.to_string(),
                        id: id.to_string(),
                        kind: "prd".to_string(),
                        status: "draft".to_string(),
                        title: title.to_string(),
                        body: title.to_string(),
                        depth: "standard".to_string(),
                        created_at: "2026-01-01T00:00:00Z".to_string(),
                        updated_at: "2026-01-01T00:00:00Z".to_string(),
                        ..ArtifactRecord::default()
                    },
                )
                .await
                .unwrap();
        }

        let row = store
            .get_record_by_canonical_key(&guard, "PRD-001")
            .await
            .unwrap()
            .expect("the exact canonical key is present");

        assert_eq!(row.title, "Exact key");
        assert_eq!(row.id, "PRD-002");
        assert_eq!(row.canonical_key, "PRD-001");
    }

    // PROB-060 / SPEC-005 Phase 1.5 — resolve_id accepts both display id
    // and slug form (ADR-012 invariants I-3 + I-4).

    fn artifact_with_slug(id: &str, slug: &str) -> NewArtifact {
        NewArtifact {
            // ADR-030: a document that declares a slug is keyed by it. A
            // prepared key that contradicts the body would give the row and
            // the document two different identities.
            canonical_key: String::new(),
            id: id.to_string(),
            kind: "prd".to_string(),
            status: "draft".to_string(),
            title: format!("Title for {}", id),
            body: format!(
                "---\nid: {}\nslug: {}\npredicted_number: 1\nassigned_number: 1\n---\n\n## Body\n",
                id, slug
            ),
            depth: "standard".to_string(),
            author: None,
            parent_epic: None,
            valid_until: None,
            tags: Vec::new(),
        }
    }

    #[tokio::test]
    async fn resolve_id_display_form_uppercase() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        store
            .create_artifact(&guard, &artifact_with_slug("PRD-074", "prd-auth-system"))
            .await
            .unwrap();
        let resolved = store.resolve_id(&guard, "PRD-074").await.unwrap();
        assert_eq!(resolved, Some("PRD-074".to_string()));
    }

    #[tokio::test]
    async fn resolve_id_display_form_lowercase() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        store
            .create_artifact(&guard, &artifact_with_slug("PRD-074", "prd-auth-system"))
            .await
            .unwrap();
        let resolved = store.resolve_id(&guard, "prd-074").await.unwrap();
        assert_eq!(resolved, Some("PRD-074".to_string()));
    }

    #[tokio::test]
    async fn resolve_id_display_form_unpadded() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        store
            .create_artifact(&guard, &artifact_with_slug("PRD-074", "prd-auth-system"))
            .await
            .unwrap();
        // Input "PRD-74" (no padding) should resolve to canonical "PRD-074".
        let resolved = store.resolve_id(&guard, "PRD-74").await.unwrap();
        assert_eq!(resolved, Some("PRD-074".to_string()));
    }

    #[tokio::test]
    async fn resolve_id_slug_form() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        store
            .create_artifact(&guard, &artifact_with_slug("PRD-074", "prd-auth-system"))
            .await
            .unwrap();
        let resolved = store.resolve_id(&guard, "prd-auth-system").await.unwrap();
        assert_eq!(resolved, Some("PRD-074".to_string()));
    }

    #[tokio::test]
    async fn resolve_id_slug_form_with_multi_segment_suffix() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        store
            .create_artifact(
                &guard,
                &artifact_with_slug("PRD-074", "prd-auth-system-v2-rollout"),
            )
            .await
            .unwrap();
        let resolved = store
            .resolve_id(&guard, "prd-auth-system-v2-rollout")
            .await
            .unwrap();
        assert_eq!(resolved, Some("PRD-074".to_string()));
    }

    #[tokio::test]
    async fn resolve_id_returns_none_for_unknown() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        store
            .create_artifact(&guard, &artifact_with_slug("PRD-074", "prd-auth-system"))
            .await
            .unwrap();
        // Wrong slug.
        assert_eq!(
            store.resolve_id(&guard, "prd-other-thing").await.unwrap(),
            None
        );
        // Wrong display id.
        assert_eq!(store.resolve_id(&guard, "PRD-999").await.unwrap(), None);
    }

    #[tokio::test]
    async fn resolve_id_rejects_invalid_selectors() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        assert_eq!(store.resolve_id(&guard, "").await.unwrap(), None);
        for invalid in ["nonsense", "--", "foo-bar"] {
            assert!(
                store.resolve_id(&guard, invalid).await.is_err(),
                "{invalid:?} is not a valid selector"
            );
        }
    }

    #[tokio::test]
    async fn resolve_id_distinguishes_kinds() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        store
            .create_artifact(&guard, &artifact_with_slug("PRD-074", "prd-auth-system"))
            .await
            .unwrap();
        // Same suffix but wrong kind prefix → no match.
        assert_eq!(
            store.resolve_id(&guard, "rfc-auth-system").await.unwrap(),
            None
        );
    }

    // Audit Phase 1.5 fixes — regression tests.

    #[tokio::test]
    async fn audit_phase15_m1_resolve_id_strips_whitespace() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        store
            .create_artifact(&guard, &artifact_with_slug("PRD-074", "prd-auth-system"))
            .await
            .unwrap();
        // Leading/trailing whitespace + tab + newline.
        assert_eq!(
            store.resolve_id(&guard, "  PRD-074  ").await.unwrap(),
            Some("PRD-074".to_string())
        );
        assert_eq!(
            store
                .resolve_id(&guard, "\tprd-auth-system\n")
                .await
                .unwrap(),
            Some("PRD-074".to_string())
        );
    }

    #[tokio::test]
    async fn audit_phase15_h2_display_id_miss_does_not_trigger_slug_scan() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        store
            .create_artifact(&guard, &artifact_with_slug("PRD-074", "prd-auth-system"))
            .await
            .unwrap();
        // Display-id shape with valid kind but missing artifact: must
        // short-circuit to None instead of scanning slugs.
        assert_eq!(store.resolve_id(&guard, "PRD-999").await.unwrap(), None);
        assert_eq!(store.resolve_id(&guard, "prd-999").await.unwrap(), None);
        // Note: this asserts behavior is correct; performance check is not
        // expressible in a unit test. Manual benchmark confirms no scan.
    }

    #[tokio::test]
    async fn resolve_id_mixed_case_display_form() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        store
            .create_artifact(&guard, &artifact_with_slug("PRD-074", "prd-auth-system"))
            .await
            .unwrap();
        assert_eq!(
            store.resolve_id(&guard, "Prd-74").await.unwrap(),
            Some("PRD-074".to_string())
        );
        assert_eq!(
            store.resolve_id(&guard, "pRd-074").await.unwrap(),
            Some("PRD-074".to_string())
        );
    }

    #[tokio::test]
    async fn resolve_id_rejects_kind_prefix_only() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        // No suffix at all — both paths reject.
        assert!(store.resolve_id(&guard, "prd-").await.is_err());
        assert!(store.resolve_id(&guard, "PRD-").await.is_err());
    }

    #[tokio::test]
    async fn resolve_id_rejects_uppercase_slug() {
        // Slug selectors must be lowercase; malformed selector syntax is an error.
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        store
            .create_artifact(&guard, &artifact_with_slug("PRD-074", "prd-auth-system"))
            .await
            .unwrap();
        assert!(store.resolve_id(&guard, "PRD-AUTH-SYSTEM").await.is_err());
    }

    #[tokio::test]
    async fn resolve_id_legacy_artifact_without_slug_field_still_resolves_by_display_id() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        // Legacy artifact: no slug field in body.
        let legacy = NewArtifact {
            canonical_key: "PRD-018".to_string(),
            id: "PRD-018".to_string(),
            kind: "prd".to_string(),
            status: "active".to_string(),
            title: "Legacy artifact".to_string(),
            body: "---\nid: PRD-018\n---\n\n## Body\n".to_string(),
            depth: "standard".to_string(),
            author: None,
            parent_epic: None,
            valid_until: None,
            tags: Vec::new(),
        };
        store.create_artifact(&guard, &legacy).await.unwrap();

        // Display form works.
        assert_eq!(
            store.resolve_id(&guard, "PRD-018").await.unwrap(),
            Some("PRD-018".to_string())
        );
        // Slug form returns None (no slug field) — caller must fall back to verbatim.
        assert_eq!(
            store
                .resolve_id(&guard, "prd-legacy-artifact")
                .await
                .unwrap(),
            None
        );
    }

    // ── issue #411: Path 0 literal-id match makes Memory a graph citizen ──

    /// Mirrors what `forgeplan remember` writes: id `mem-<slugified-text>`,
    /// kind `memory`, no `slug` frontmatter field, no lifecycle.
    fn memory_artifact(id: &str) -> NewArtifact {
        NewArtifact {
            canonical_key: id.to_string(),
            id: id.to_string(),
            kind: "memory".to_string(),
            status: "active".to_string(),
            title: "Memory entry".to_string(),
            body: format!(
                "---\nid: \"{}\"\nkind: memory\ncategory: fact\nstatus: active\ndepth: tactical\ntitle: \"Memory entry\"\ncreated: 2026-07-26T00:00:00Z\nauthor: cli\n---\n\nMemory body text.\n",
                id
            ),
            depth: "tactical".to_string(),
            author: Some("cli".to_string()),
            parent_epic: None,
            valid_until: None,
            tags: Vec::new(),
        }
    }

    #[tokio::test]
    async fn resolve_id_path0_memory_id_resolves_literally() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        let mem_id = "mem-postgresql-for-concurrent-writes-not-sqlite";
        store
            .create_artifact(&guard, &memory_artifact(mem_id))
            .await
            .unwrap();

        // Before Path 0 this returned None: Path 1 rejects the non-digit
        // suffix, Path 2 finds no `slug` field to compare against.
        assert_eq!(
            store.resolve_id(&guard, mem_id).await.unwrap(),
            Some(mem_id.to_string()),
            "memory id must resolve so it can be a link source/target"
        );
        // Phase 1.5 M1 trim contract holds on Path 0 too.
        assert_eq!(
            store
                .resolve_id(&guard, &format!("  {}\n", mem_id))
                .await
                .unwrap(),
            Some(mem_id.to_string())
        );
    }

    #[tokio::test]
    async fn resolve_id_path0_does_not_shadow_display_form() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        store
            .create_artifact(&guard, &artifact_with_slug("PRD-074", "prd-auth-system"))
            .await
            .unwrap();

        // Canonical input: Path 0 hits and returns the same value as before.
        assert_eq!(
            store.resolve_id(&guard, "PRD-074").await.unwrap(),
            Some("PRD-074".to_string())
        );
        // Non-canonical casing: Path 0 misses (byte-exact predicate), Path 1
        // still normalizes and wins.
        assert_eq!(
            store.resolve_id(&guard, "prd-074").await.unwrap(),
            Some("PRD-074".to_string())
        );
        // Unpadded: Path 0 misses, Path 1 zero-pads and wins.
        assert_eq!(
            store.resolve_id(&guard, "PRD-74").await.unwrap(),
            Some("PRD-074".to_string())
        );
        // Slug path untouched.
        assert_eq!(
            store.resolve_id(&guard, "prd-auth-system").await.unwrap(),
            Some("PRD-074".to_string())
        );
    }

    #[tokio::test]
    async fn resolve_id_path0_preserves_h2_early_exit_and_slug_miss() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        store
            .create_artifact(&guard, &artifact_with_slug("PRD-074", "prd-auth-system"))
            .await
            .unwrap();

        // Display-id shape, valid kind, DB miss: Path 0 misses too, so Path 1
        // still reaches its early `return Ok(None)` and no slug scan happens.
        assert_eq!(store.resolve_id(&guard, "PRD-999").await.unwrap(), None);
        assert_eq!(store.resolve_id(&guard, "prd-999").await.unwrap(), None);
        // Slug-shaped input matching nothing: still None, not an error.
        assert_eq!(
            store.resolve_id(&guard, "prd-other-thing").await.unwrap(),
            None
        );
        assert_eq!(
            store
                .resolve_id(&guard, "mem-never-remembered")
                .await
                .unwrap(),
            None
        );
        // Garbage guards unchanged.
        assert_eq!(store.resolve_id(&guard, "").await.unwrap(), None);
        assert_eq!(store.resolve_id(&guard, "   ").await.unwrap(), None);
        assert!(store.resolve_id(&guard, "nonsense").await.is_err());
    }

    #[tokio::test]
    async fn resolve_id_path0_literal_miss_on_empty_store_is_ok_none() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        // No rows at all: a literal lookup must return Ok(None), never Err.
        let result = store.resolve_id(&guard, "mem-does-not-exist").await;
        assert!(result.is_ok(), "literal miss must not error");
        assert_eq!(result.unwrap(), None);
    }

    #[tokio::test]
    async fn resolve_id_path0_wins_over_display_normalization_for_numeric_memory_id() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        // `forgeplan remember "12345"` produces id `mem-12345` — display-id
        // SHAPE (alpha prefix + all-digit suffix + valid kind prefix `mem`),
        // so Path 1 normalizes it to `MEM-12345`, misses, and early-exits to
        // None. Path 0 must claim it first via the literal id.
        store
            .create_artifact(&guard, &memory_artifact("mem-12345"))
            .await
            .unwrap();
        assert_eq!(
            store.resolve_id(&guard, "mem-12345").await.unwrap(),
            Some("mem-12345".to_string()),
            "Path 0 must precede Path 1 normalization"
        );
    }

    #[tokio::test]
    async fn list_artifacts_returns_all() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;

        store
            .create_artifact(&guard, &sample_artifact("PRD-001"))
            .await
            .unwrap();
        store
            .create_artifact(&guard, &sample_artifact("PRD-002"))
            .await
            .unwrap();

        let list = store.list_artifacts(&guard, None).await.unwrap();
        assert_eq!(list.len(), 2);
        // sorted by id
        assert_eq!(list[0].id, "PRD-001");
        assert_eq!(list[1].id, "PRD-002");
    }

    #[tokio::test]
    async fn list_artifacts_with_kind_filter() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;

        store
            .create_artifact(&guard, &sample_artifact("PRD-001"))
            .await
            .unwrap();

        let mut rfc = sample_artifact("RFC-001");
        rfc.kind = "rfc".to_string();
        store.create_artifact(&guard, &rfc).await.unwrap();

        let filter = ArtifactFilter {
            kind: Some("prd".to_string()),
            status: None,
        };
        let list = store.list_artifacts(&guard, Some(&filter)).await.unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, "PRD-001");
    }

    #[tokio::test]
    async fn delete_artifact() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;

        store
            .create_artifact(&guard, &sample_artifact("PRD-001"))
            .await
            .unwrap();
        store.delete_artifact(&guard, "PRD-001").await.unwrap();

        let result = store.get_artifact(&guard, "PRD-001").await.unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn add_and_get_relations() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;

        store
            .add_relation(&guard, "PRD-001", "RFC-001", "informs")
            .await
            .unwrap();
        store
            .add_relation(&guard, "PRD-001", "ADR-001", "based_on")
            .await
            .unwrap();

        let relations = store.get_relations(&guard, "PRD-001").await.unwrap();
        assert_eq!(relations.len(), 2);

        let targets: Vec<&str> = relations.iter().map(|(t, _)| t.as_str()).collect();
        assert!(targets.contains(&"RFC-001"));
        assert!(targets.contains(&"ADR-001"));
    }

    #[tokio::test]
    async fn self_link_rejected() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;

        let result = store
            .add_relation(&guard, "PRD-001", "PRD-001", "informs")
            .await;
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("Self-link not allowed")
        );
    }

    #[tokio::test]
    async fn self_link_case_insensitive() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;

        let result = store
            .add_relation(&guard, "PRD-001", "prd-001", "informs")
            .await;
        assert!(result.is_err());
    }

    // -----------------------------------------------------------------------
    // Tests for new full-record methods
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn get_record_returns_full_data() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;

        let artifact = sample_artifact("PRD-001");
        store.create_artifact(&guard, &artifact).await.unwrap();

        let record = store.get_record(&guard, "PRD-001").await.unwrap();
        assert!(record.is_some());
        let r = record.unwrap();
        assert_eq!(r.id, "PRD-001");
        assert_eq!(r.kind, "prd");
        assert_eq!(r.status, "draft");
        assert_eq!(r.title, "Test PRD PRD-001");
        assert_eq!(r.body, "## Summary\n\nTest body content.");
        assert_eq!(r.depth, "standard");
        assert_eq!(r.author.as_deref(), Some("test-author"));
        assert!(r.parent_epic.is_none());
        assert!((r.r_eff_score - 0.0).abs() < f64::EPSILON);
        assert!(r.valid_until.is_none());
        assert!(!r.created_at.is_empty());
        assert!(!r.updated_at.is_empty());
    }

    #[tokio::test]
    async fn get_record_nonexistent_returns_none() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_read_store(&tmp).await;

        let result = store.get_record(&guard, "PRD-999").await.unwrap();
        assert!(result.is_none());
    }

    /// PROB-078 repro probe (mechanism A): a store handle opened AFTER a row
    /// already exists — simulating an artifact created by a separate CLI
    /// process before this MCP session — must observe its OWN in-place
    /// `update_body` on a subsequent `get_record` through the SAME handle.
    ///
    /// This is the read-after-write path the stdio repro flagged stale. The
    /// passing #350 in-process tests differ structurally: there the row is
    /// created by the SAME handle's `add()` (which advances the snapshot),
    /// which masks the bug. Here no in-session `add` advances the handle.
    #[tokio::test]
    async fn prob078_reopened_handle_sees_own_update_body() {
        let tmp = TempDir::new().unwrap();
        let ws = crate::workspace::init_workspace(tmp.path(), "store-tests").unwrap();

        // Phase 1: a "prior process" creates the row, then we drop that
        // handle entirely (like a finished CLI invocation).
        {
            let guard = crate::workspace::lock::acquire_workspace_lock(&ws)
                .await
                .unwrap();
            let creator = LanceStore::init_new(&ws, &guard).await.unwrap();
            creator
                .create_artifact(&guard, &sample_artifact("PRD-078"))
                .await
                .unwrap();
        }

        // Phase 2: THIS session opens a fresh handle. LanceDB snapshots the
        // table version at open time (contains PRD-078 with the template
        // body). No in-session `add` will advance this snapshot.
        let session = LanceStore::open(&ws).await.unwrap();
        let guard = crate::workspace::lock::acquire_workspace_lock(&ws)
            .await
            .unwrap();

        // Sanity: the opened handle sees the pre-existing row (template body).
        let before = session
            .get_record(&guard, "PRD-078")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(before.body, "## Summary\n\nTest body content.");

        // Phase 3: this session updates the body in place (LanceDB UPDATE).
        let marker = "MARKER-PROB078-UNIQUE-DEADBEEF";
        session
            .update_body(&guard, "PRD-078", marker)
            .await
            .unwrap();

        // Phase 4: read back through the SAME handle. The bug under test:
        // does the handle observe its own committed UPDATE, or return the
        // stale (template) snapshot?
        let after = session
            .get_record(&guard, "PRD-078")
            .await
            .unwrap()
            .unwrap();
        assert!(
            after.body.contains(marker),
            "read-after-write returned STALE body (PROB-078): got {:?}",
            after.body
        );
    }

    #[tokio::test]
    async fn list_records_returns_full_data() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;

        store
            .create_artifact(&guard, &sample_artifact("PRD-001"))
            .await
            .unwrap();
        store
            .create_artifact(&guard, &sample_artifact("PRD-002"))
            .await
            .unwrap();

        let records = store.list_records(&guard, None).await.unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].id, "PRD-001");
        assert_eq!(records[1].id, "PRD-002");
        // Verify body is present
        assert!(records[0].body.contains("Test body content"));
    }

    #[tokio::test]
    async fn list_records_with_filter() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;

        store
            .create_artifact(&guard, &sample_artifact("PRD-001"))
            .await
            .unwrap();
        let mut rfc = sample_artifact("RFC-001");
        rfc.kind = "rfc".to_string();
        store.create_artifact(&guard, &rfc).await.unwrap();

        let filter = ArtifactFilter {
            kind: Some("rfc".to_string()),
            status: None,
        };
        let records = store.list_records(&guard, Some(&filter)).await.unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].id, "RFC-001");
    }

    #[tokio::test]
    async fn search_body_finds_matching_content() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;

        let mut a1 = sample_artifact("PRD-001");
        a1.body = "This artifact is about authentication flow.".to_string();
        store.create_artifact(&guard, &a1).await.unwrap();

        let mut a2 = sample_artifact("PRD-002");
        a2.body = "This artifact covers database schema design.".to_string();
        store.create_artifact(&guard, &a2).await.unwrap();

        // Search for "authentication" — should match PRD-001 only
        let results = store
            .search_body(&guard, "authentication", None)
            .await
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, "PRD-001");
    }

    #[tokio::test]
    async fn search_body_case_insensitive() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;

        let mut a1 = sample_artifact("PRD-001");
        a1.body = "IMPORTANT: Security review needed.".to_string();
        store.create_artifact(&guard, &a1).await.unwrap();

        let results = store.search_body(&guard, "security", None).await.unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, "PRD-001");
    }

    #[tokio::test]
    async fn search_body_matches_title_too() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;

        let mut a1 = sample_artifact("PRD-001");
        a1.title = "Authentication Module Design".to_string();
        a1.body = "No relevant keywords here.".to_string();
        store.create_artifact(&guard, &a1).await.unwrap();

        let results = store
            .search_body(&guard, "authentication", None)
            .await
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, "PRD-001");
    }

    #[tokio::test]
    async fn search_body_with_kind_filter() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;

        let mut a1 = sample_artifact("PRD-001");
        a1.body = "Search target text here.".to_string();
        store.create_artifact(&guard, &a1).await.unwrap();

        let mut a2 = sample_artifact("RFC-001");
        a2.kind = "rfc".to_string();
        a2.body = "Search target text here too.".to_string();
        store.create_artifact(&guard, &a2).await.unwrap();

        // Filter to rfc only
        let results = store
            .search_body(&guard, "target", Some("rfc"))
            .await
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, "RFC-001");
    }

    #[tokio::test]
    async fn find_stale_returns_expired_artifacts() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;

        // Create an artifact with valid_until in the past
        let mut stale = sample_artifact("PRD-001");
        stale.valid_until = Some("2020-01-01T00:00:00+00:00".to_string());
        store.create_artifact(&guard, &stale).await.unwrap();

        // Create an artifact with valid_until in the future
        let mut fresh = sample_artifact("PRD-002");
        fresh.valid_until = Some("2099-12-31T23:59:59+00:00".to_string());
        store.create_artifact(&guard, &fresh).await.unwrap();

        // Create an artifact with no valid_until
        store
            .create_artifact(&guard, &sample_artifact("PRD-003"))
            .await
            .unwrap();

        let stale_results = store.find_stale(&guard).await.unwrap();
        assert_eq!(stale_results.len(), 1);
        assert_eq!(stale_results[0].id, "PRD-001");
    }

    #[tokio::test]
    async fn find_stale_empty_when_none_expired() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;

        store
            .create_artifact(&guard, &sample_artifact("PRD-001"))
            .await
            .unwrap();

        let stale_results = store.find_stale(&guard).await.unwrap();
        assert!(stale_results.is_empty());
    }

    #[tokio::test]
    async fn next_memory_id_uses_resolver_normalized_aliases() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        for (id, canonical_key) in [("MEM-007", "mem-first"), ("mem-7", "mem-second")] {
            let mut artifact = sample_artifact(id);
            artifact.kind = "memory".to_string();
            artifact.canonical_key = canonical_key.to_string();
            store.create_artifact(&guard, &artifact).await.unwrap();
        }

        let error = store
            .next_id(&guard, "MEM")
            .await
            .expect_err("numeric aliases with different canonical keys are ambiguous");
        let message = error.to_string();
        assert!(message.contains("MEM-007"), "{message}");
        assert!(message.contains("mem-7"), "{message}");
        assert!(message.contains("distinct canonical keys"), "{message}");
    }

    #[tokio::test]
    async fn next_memory_id_rejects_exhausted_max_without_wrapping() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        let mut artifact = sample_artifact("MEM-4294967295");
        artifact.id = "MEM-4294967295".to_string();
        artifact.kind = "memory".to_string();
        artifact.canonical_key = "mem-at-max".to_string();
        store.create_artifact(&guard, &artifact).await.unwrap();

        let error = store
            .next_id(&guard, "MEM")
            .await
            .expect_err("u32::MAX is exhaustion, not a wrapped allocation");
        let message = error.to_string();
        assert!(message.contains("MEM-4294967295"), "{message}");
        assert!(message.contains("exhausted at"), "{message}");
        assert!(message.contains("u32::MAX"), "{message}");
    }

    #[tokio::test]
    async fn next_id_starts_at_001() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_read_store(&tmp).await;

        let id = store.next_id(&guard, "PRD").await.unwrap();
        assert_eq!(id, "PRD-001");
    }

    #[tokio::test]
    async fn next_id_increments_correctly() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;

        store
            .create_artifact(&guard, &sample_artifact("PRD-001"))
            .await
            .unwrap();
        store
            .create_artifact(&guard, &sample_artifact("PRD-002"))
            .await
            .unwrap();

        let id = store.next_id(&guard, "PRD").await.unwrap();
        assert_eq!(id, "PRD-003");
    }

    #[tokio::test]
    async fn next_id_ignores_other_kinds() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;

        store
            .create_artifact(&guard, &sample_artifact("PRD-001"))
            .await
            .unwrap();
        let mut rfc = sample_artifact("RFC-001");
        rfc.kind = "rfc".to_string();
        store.create_artifact(&guard, &rfc).await.unwrap();

        let prd_next = store.next_id(&guard, "PRD").await.unwrap();
        assert_eq!(prd_next, "PRD-002");

        let rfc_next = store.next_id(&guard, "RFC").await.unwrap();
        assert_eq!(rfc_next, "RFC-002");
    }

    #[tokio::test]
    async fn next_id_case_insensitive_prefix() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;

        store
            .create_artifact(&guard, &sample_artifact("PRD-001"))
            .await
            .unwrap();

        // Lowercase prefix should still find PRD-001
        let id = store.next_id(&guard, "prd").await.unwrap();
        assert_eq!(id, "PRD-002");
    }

    #[tokio::test]
    async fn update_body_changes_content() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;

        store
            .create_artifact(&guard, &sample_artifact("PRD-001"))
            .await
            .unwrap();

        store
            .update_body(&guard, "PRD-001", "## Updated\n\nNew body content.")
            .await
            .unwrap();

        let record = store.get_record(&guard, "PRD-001").await.unwrap().unwrap();
        assert_eq!(record.body, "## Updated\n\nNew body content.");
    }

    #[tokio::test]
    async fn get_all_relations_returns_everything() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;

        store
            .add_relation(&guard, "PRD-001", "RFC-001", "informs")
            .await
            .unwrap();
        store
            .add_relation(&guard, "PRD-002", "ADR-001", "based_on")
            .await
            .unwrap();

        let all = store.get_all_relations(&guard).await.unwrap();
        assert_eq!(all.len(), 2);

        let sources: Vec<&str> = all.iter().map(|(s, _, _)| s.as_str()).collect();
        assert!(sources.contains(&"PRD-001"));
        assert!(sources.contains(&"PRD-002"));
    }

    #[tokio::test]
    async fn resolved_relations_recheck_v5_forward_targets_against_current_rows() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        let mut scenario = sample_artifact("SCEN-001");
        scenario.kind = "scenario".into();
        scenario.canonical_key = "scen-example".into();
        store.create_artifact(&guard, &scenario).await.unwrap();
        store
            .add_relation(&guard, "scen-example", "UC-001", "demonstrates")
            .await
            .unwrap();
        assert!(
            store
                .get_resolved_relations(&guard)
                .await
                .unwrap()
                .is_empty()
        );
        let mut slug = sample_artifact("UC-001");
        slug.kind = "use_case".into();
        slug.canonical_key = "uc-slug".into();
        store.create_artifact(&guard, &slug).await.unwrap();
        assert_eq!(
            store.get_resolved_relations(&guard).await.unwrap(),
            vec![(
                "scen-example".into(),
                "uc-slug".into(),
                "demonstrates".into()
            )]
        );
        assert_eq!(
            store.get_all_relations(&guard).await.unwrap()[0].1,
            "UC-001"
        );
        let anomalies = crate::anomalies::detect_anomalies(
            &store,
            &guard,
            &store.workspace,
            &crate::anomalies::AnomalyFilter::default(),
        )
        .await
        .unwrap();
        assert!(
            !anomalies
                .anomalies
                .iter()
                .any(|a| a.kind == crate::anomalies::AnomalyKind::UncoveredUseCase)
        );
        store
            .add_relation(&guard, "uc-slug", "scen-example", "contradicts")
            .await
            .unwrap();
        let reverse = store.get_resolved_relations(&guard).await.unwrap();
        assert!(reverse.iter().any(|edge| edge
            == &(
                "uc-slug".into(),
                "scen-example".into(),
                "contradicts".into()
            )));
        let report = crate::brownfield::coverage_business_report(
            &ArtifactRecord::default(),
            &store.list_records(&guard, None).await.unwrap(),
            &reverse,
        );
        assert_eq!(report.scenarios.coverage_rate, 1.0);
        store
            .relations
            .delete("source_id = 'scen-example' AND target_id = 'UC-001'")
            .await
            .unwrap();
        let reverse = store.get_resolved_relations(&guard).await.unwrap();
        let report = crate::brownfield::coverage_business_report(
            &ArtifactRecord::default(),
            &store.list_records(&guard, None).await.unwrap(),
            &reverse,
        );
        assert_eq!(report.scenarios.coverage_rate, 0.0);
        store
            .add_relation(&guard, "uc-slug", "scen-example", "covers")
            .await
            .unwrap();
        let reverse = store.get_resolved_relations(&guard).await.unwrap();
        let report = crate::brownfield::coverage_business_report(
            &ArtifactRecord::default(),
            &store.list_records(&guard, None).await.unwrap(),
            &reverse,
        );
        assert_eq!(report.scenarios.coverage_rate, 1.0);
        store
            .delete_relation(&guard, "uc-slug", "scen-example", "covers")
            .await
            .unwrap();
        let raw_edge = convert::relation_to_batch(
            "scen-example",
            "UC-001",
            "demonstrates",
            &Utc::now().to_rfc3339(),
        )
        .unwrap();
        store.relations.add(vec![raw_edge]).execute().await.unwrap();
        let mut legacy = sample_artifact("UC-001");
        legacy.kind = "use_case".into();
        legacy.canonical_key = "UC-001".into();
        // Simulate a separately ingested legacy-key claimant after the forward edge.
        let batch = convert::artifact_to_batch(&legacy, &Utc::now().to_rfc3339()).unwrap();
        let reader = Box::new(RecordBatchIterator::new(
            vec![Ok(batch)],
            schema::artifacts_schema(),
        ));
        let mut insert = store.artifacts.merge_insert(&["canonical_key"]);
        insert
            .when_matched_update_all(None)
            .when_not_matched_insert_all();
        insert.execute(reader).await.unwrap();
        let resolved = store.get_resolved_relations(&guard).await.unwrap();
        let report = crate::brownfield::coverage_business_report(
            &ArtifactRecord::default(),
            &store.list_records(&guard, None).await.unwrap(),
            &resolved,
        );
        assert_eq!(report.scenarios.coverage_rate, 0.0);
        assert!(
            store
                .get_all_relations(&guard)
                .await
                .unwrap()
                .iter()
                .any(|(s, t, r)| s == "scen-example" && t == "UC-001" && r == "demonstrates")
        );
        let anomalies = crate::anomalies::detect_anomalies(
            &store,
            &guard,
            &store.workspace,
            &crate::anomalies::AnomalyFilter::default(),
        )
        .await
        .unwrap();
        assert_eq!(
            anomalies
                .anomalies
                .iter()
                .filter(|a| a.kind == crate::anomalies::AnomalyKind::UncoveredUseCase)
                .count(),
            2
        );
    }

    #[tokio::test]
    async fn v4_offline_contested_target_preserves_other_edges_and_anomaly_health() {
        let tmp = TempDir::new().unwrap();
        let ws = crate::workspace::init_workspace(tmp.path(), "v4-report").unwrap();
        for (dir, name, text) in [
            (
                "scenarios",
                "scenario.md",
                "---\nid: SCEN-001\nkind: scenario\nstatus: draft\ntitle: Example\nslug: scen-example\n---\n\nExample.\n",
            ),
            (
                "use_cases",
                "valid.md",
                "---\nid: UC-002\nkind: use_case\nstatus: active\ntitle: Valid\nslug: uc-valid\n---\n\nValid.\n",
            ),
            (
                "use_cases",
                "first.md",
                "---\nid: UC-001\nkind: use_case\nstatus: draft\ntitle: First\n---\n\nFirst.\n",
            ),
        ] {
            std::fs::create_dir_all(ws.join(dir)).unwrap();
            std::fs::write(ws.join(dir).join(name), text).unwrap();
        }
        let db = lancedb::connect(ws.join("lance").to_str().unwrap())
            .execute()
            .await
            .unwrap();
        let modern = schema::artifacts_schema();
        let v4 = Arc::new(arrow_schema::Schema::new(
            modern.fields().iter().take(15).cloned().collect::<Vec<_>>(),
        ));
        let mut rows = Vec::new();
        for (id, kind) in [("SCEN-001", "scenario"), ("UC-002", "use_case")] {
            let mut artifact = sample_artifact(id);
            artifact.kind = kind.into();
            if id == "UC-002" {
                artifact.status = "active".into();
            }
            let batch = convert::artifact_to_batch(&artifact, "2020-01-01T00:00:00Z").unwrap();
            rows.push(RecordBatch::try_new(v4.clone(), batch.columns()[..15].to_vec()).unwrap());
        }
        db.create_table("artifacts", rows).execute().await.unwrap();
        let edges = vec![
            convert::relation_to_batch(
                "SCEN-001",
                "UC-001",
                "demonstrates",
                "2020-01-01T00:00:00Z",
            )
            .unwrap(),
            convert::relation_to_batch("SCEN-001", "UC-002", "covers", "2020-01-01T00:00:00Z")
                .unwrap(),
        ];
        db.create_table("relations", edges).execute().await.unwrap();
        db.create_table(
            "evidence",
            vec![RecordBatch::new_empty(schema::evidence_schema())],
        )
        .execute()
        .await
        .unwrap();
        crate::phase::store::write_phase(
            &ws,
            &crate::phase::initial_state("uc-valid", Some("fixture".into())),
        )
        .await
        .unwrap();
        let guard = crate::workspace::lock::acquire_workspace_lock(&ws)
            .await
            .unwrap();
        let store = LanceStore::open(&ws).await.unwrap();
        let records = store.list_records(&guard, None).await.unwrap();
        let (raw, _) = store.relation_views(&guard).await.unwrap();
        let old_health = crate::health::health_report_with_phase(&store, &guard, &ws)
            .await
            .unwrap();
        let loaded_health =
            crate::health::health_with_phase_from_loaded(&guard, &ws, &records, &raw)
                .await
                .unwrap();
        assert_eq!(
            format!("{:?}", old_health.0.verdict),
            format!("{:?}", loaded_health.0.verdict)
        );
        assert_eq!(old_health.1.len(), loaded_health.1.len());
        assert_eq!(loaded_health.1.len(), 1);
        std::fs::write(ws.join("use_cases/second.md"), "---\nid: UC-001\nkind: use_case\nstatus: draft\ntitle: Second\nslug: uc-second\n---\n\nSecond.\n").unwrap();
        assert!(store.get_all_relations(&guard).await.is_err());
        let (raw, resolved) = store.relation_views(&guard).await.unwrap();
        assert!(
            raw.iter()
                .any(|(s, t, _)| s == "scen-example" && t == "UC-001")
        );
        assert_eq!(
            resolved,
            vec![("scen-example".into(), "uc-valid".into(), "covers".into())]
        );
        let report = crate::anomalies::detect_anomalies(
            &store,
            &guard,
            &ws,
            &crate::anomalies::AnomalyFilter::default(),
        )
        .await
        .unwrap();
        assert!(
            report
                .anomalies
                .iter()
                .any(|a| a.kind == crate::anomalies::AnomalyKind::OrphanLink
                    && a.affected.iter().any(|id| id == "UC-001"))
        );
        assert!(!report.anomalies.iter().any(|a| a.kind
            == crate::anomalies::AnomalyKind::UncoveredUseCase
            && a.affected.iter().any(|id| id == "uc-valid")));
        assert!(
            report
                .anomalies
                .iter()
                .any(|a| a.kind == crate::anomalies::AnomalyKind::PhaseMismatch)
        );
        std::fs::write(ws.join("use_cases/valid-second.md"), "---\nid: UC-002\nkind: use_case\nstatus: draft\ntitle: Second valid\nslug: uc-valid-second\n---\n\nSecond.\n").unwrap();
        let before = std::fs::read(ws.join("use_cases/valid-second.md")).unwrap();
        let error = store.list_records(&guard, None).await.unwrap_err();
        assert!(error.to_string().contains("reconcile-ids --plan-out"));
        match error.downcast_ref::<crate::artifact::canonical_key::ResolveError>() {
            Some(crate::artifact::canonical_key::ResolveError::Ambiguous { input, candidates }) => {
                assert_eq!(input, "UC-002");
                assert_eq!(candidates.len(), 2);
            }
            other => panic!("expected typed ambiguous census refusal, got {other:?}"),
        }
        assert!(
            crate::anomalies::detect_anomalies(
                &store,
                &guard,
                &ws,
                &crate::anomalies::AnomalyFilter::default()
            )
            .await
            .is_err()
        );
        assert_eq!(
            std::fs::read(ws.join("use_cases/valid-second.md")).unwrap(),
            before
        );
    }

    #[tokio::test]
    async fn get_all_relations_empty() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_read_store(&tmp).await;

        let all = store.get_all_relations(&guard).await.unwrap();
        assert!(all.is_empty());
    }

    // ─── Qualified link targets (Constellation stage 4) ───────────────

    #[test]
    fn validate_link_target_accepts_plain_and_qualified_forms() {
        // Plain artifact ids pass through the strict rule unchanged.
        for ok in ["PRD-001", "adr-012", "mem-my-decision"] {
            validate_link_target(ok).unwrap_or_else(|e| panic!("{ok} must pass: {e}"));
        }
        // Qualified forms: `src:` ids, path fragments, dotted/underscored
        // qualifiers.
        for ok in [
            "ADR-001@src:b7d6f0e1a2c3d4e5",
            "ADR-001@ws-b",
            "PRD-001@team_a",
            "NOTE-007@repo.name",
            "mem-x@src:9",
        ] {
            validate_link_target(ok).unwrap_or_else(|e| panic!("{ok} must pass: {e}"));
        }
    }

    #[test]
    fn validate_link_target_rejects_malformed_and_injectable_forms() {
        for bad in [
            "a@",               // empty qualifier
            "@b",               // empty key
            "@",                // both empty
            "a@b c",            // whitespace in qualifier
            "a@b/c",            // path separator
            "a@b\\c",           // backslash
            "a@b'c",            // single quote — filter-predicate escape
            "a@b\"c",           // double quote
            "a@b@c",            // second `@` is not qualifier charset
            "a@b;",             // statement separator
            "1A@b",             // key must still be a valid artifact id
            "../bad@ws-b",      // traversal in the key half
            "ADR-001@@src:x",   // doubled separator
            "ADR-001@ ",        // whitespace-only qualifier
            "ADR-001@ws b/x:y", // mixed separators
        ] {
            assert!(
                validate_link_target(bad).is_err(),
                "{bad} must be rejected as a link target"
            );
        }
    }

    #[tokio::test]
    async fn add_relation_stores_a_qualified_target_verbatim() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;

        // The foreign target does not exist in this store — that is the
        // point of a qualified ref. The row stores the ref verbatim.
        store
            .add_relation(&guard, "PRD-001", "ADR-001@src:b7d6f0e1a2c3d4e5", "informs")
            .await
            .unwrap();

        let rels = store.get_relations(&guard, "PRD-001").await.unwrap();
        assert_eq!(
            rels,
            vec![(
                "ADR-001@src:b7d6f0e1a2c3d4e5".to_string(),
                "informs".to_string()
            )],
            "the qualified target must round-trip byte-for-byte"
        );

        // … and deletes by the same verbatim string (unlink path).
        store
            .delete_relation(&guard, "PRD-001", "ADR-001@src:b7d6f0e1a2c3d4e5", "informs")
            .await
            .unwrap();
        assert!(
            store
                .get_relations(&guard, "PRD-001")
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn add_relation_still_rejects_an_injectable_qualified_target() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;

        // The qualifier charset excludes quotes and separators, so this
        // never reaches the filter builder below.
        let err = store
            .add_relation(&guard, "PRD-001", "ADR-001@x' OR '1'='1", "informs")
            .await
            .expect_err("an injectable qualified target must be rejected");
        assert!(
            format!("{err}").contains("qualified"),
            "the error should name the rejected contract, got: {err}"
        );
    }

    #[tokio::test]
    async fn artifact_record_to_summary() {
        let record = ArtifactRecord {
            canonical_key: "PRD-001".to_string(),
            id: "PRD-001".to_string(),
            kind: "prd".to_string(),
            status: "draft".to_string(),
            title: "Test".to_string(),
            body: "body content".to_string(),
            depth: "standard".to_string(),
            author: Some("author".to_string()),
            parent_epic: None,
            r_eff_score: 0.5,
            valid_until: None,
            created_at: "2024-01-01T00:00:00Z".to_string(),
            updated_at: "2024-01-01T00:00:00Z".to_string(),
            tags: Vec::new(),
            body_hash: None,
            embedding: None,
        };

        let summary = record.to_summary();
        assert_eq!(summary.id, "PRD-001");
        assert_eq!(summary.kind, "prd");
        assert_eq!(summary.status, "draft");
        assert_eq!(summary.title, "Test");
    }

    #[tokio::test]
    async fn artifact_record_frontmatter_map() {
        let record = ArtifactRecord {
            canonical_key: "PRD-001".to_string(),
            id: "PRD-001".to_string(),
            kind: "prd".to_string(),
            status: "draft".to_string(),
            title: "Test Title".to_string(),
            body: "body".to_string(),
            depth: "standard".to_string(),
            author: Some("alice".to_string()),
            parent_epic: None,
            r_eff_score: 0.75,
            valid_until: Some("2025-06-01".to_string()),
            created_at: "2024-01-01T00:00:00Z".to_string(),
            updated_at: "2024-06-01T00:00:00Z".to_string(),
            tags: Vec::new(),
            body_hash: None,
            embedding: None,
        };

        let map = record.frontmatter_map();
        assert_eq!(
            map.get("id").unwrap(),
            &serde_yaml::Value::String("PRD-001".to_string())
        );
        assert_eq!(
            map.get("kind").unwrap(),
            &serde_yaml::Value::String("prd".to_string())
        );
        assert_eq!(
            map.get("author").unwrap(),
            &serde_yaml::Value::String("alice".to_string())
        );
        assert_eq!(
            map.get("valid_until").unwrap(),
            &serde_yaml::Value::String("2025-06-01".to_string())
        );
        // parent_epic should not be present (None)
        assert!(!map.contains_key("parent_epic"));
        // Should have all expected keys
        assert!(map.contains_key("r_eff_score"));
        assert!(map.contains_key("created_at"));
        assert!(map.contains_key("updated_at"));
        // Empty tags should NOT be emitted
        assert!(!map.contains_key("tags"));
    }

    /// #446 — the defect in one assertion: `frontmatter_map()` cannot carry
    /// links, so anything comparing against it sees an artifact with five
    /// edges as an artifact with none.
    #[tokio::test]
    async fn frontmatter_map_alone_never_carries_links() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        store
            .add_relation_for_test(&guard, "SPEC-003", "PRD-065", "refines")
            .await
            .unwrap();

        let record = record_for_links_test("SPEC-003");

        assert!(
            !record.frontmatter_map().contains_key("links"),
            "the record has no link columns, so the reconstruction cannot have them"
        );
        assert!(
            store
                .frontmatter_map_with_links(&guard, &record)
                .await
                .unwrap()
                .contains_key("links"),
            "the store knows the edge and must merge it in"
        );
    }

    /// #446 — the merged map must be in the exact shape
    /// `extract_frontmatter_link_targets` reads, otherwise the rule still sees
    /// an empty set and the fix is cosmetic.
    #[tokio::test]
    async fn merged_links_are_readable_by_the_rule_that_needs_them() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        for (target, relation) in [
            ("PRD-065", "refines"),
            ("ADR-009", "based_on"),
            ("SPEC-004", "informs"),
        ] {
            store
                .add_relation_for_test(&guard, "SPEC-003", target, relation)
                .await
                .unwrap();
        }

        let map = store
            .frontmatter_map_with_links(&guard, &record_for_links_test("SPEC-003"))
            .await
            .unwrap();
        let mut targets = crate::validation::checks::extract_frontmatter_link_targets(&map);
        targets.sort();

        assert_eq!(targets, vec!["ADR-009", "PRD-065", "SPEC-004"]);
    }

    /// An artifact with no edges keeps the link-less map — the merge must not
    /// invent an empty `links` key that reads as "checked and empty" when the
    /// relations read never happened.
    #[tokio::test]
    async fn no_relations_leaves_the_map_untouched() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        let map = store
            .frontmatter_map_with_links(&guard, &record_for_links_test("PRD-777"))
            .await
            .unwrap();
        assert!(!map.contains_key("links"));
    }

    fn record_for_links_test(id: &str) -> ArtifactRecord {
        ArtifactRecord {
            canonical_key: id.to_string(),
            id: id.to_string(),
            kind: "spec".to_string(),
            status: "draft".to_string(),
            title: "Links".to_string(),
            body: "body".to_string(),
            depth: "standard".to_string(),
            author: None,
            parent_epic: None,
            r_eff_score: 0.0,
            valid_until: None,
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
            tags: Vec::new(),
            body_hash: None,
            embedding: None,
        }
    }

    #[tokio::test]
    async fn roundtrip_artifact_with_tags_through_frontmatter_map() {
        let record = ArtifactRecord {
            canonical_key: "PRD-099".to_string(),
            id: "PRD-099".to_string(),
            kind: "prd".to_string(),
            status: "draft".to_string(),
            title: "Tags".to_string(),
            body: "body".to_string(),
            depth: "standard".to_string(),
            author: None,
            parent_epic: None,
            r_eff_score: 0.0,
            valid_until: None,
            created_at: "2024-01-01T00:00:00Z".to_string(),
            updated_at: "2024-01-01T00:00:00Z".to_string(),
            tags: vec!["source=code".to_string(), "layer=auth".to_string()],
            body_hash: None,
            embedding: None,
        };

        let map = record.frontmatter_map();
        let seq = match map.get("tags").unwrap() {
            serde_yaml::Value::Sequence(s) => s,
            _ => panic!("tags should be a sequence"),
        };
        assert_eq!(seq.len(), 2);

        // Round-trip through tags_from_frontmatter
        let tags = crate::artifact::frontmatter::tags_from_frontmatter(&map);
        assert_eq!(tags, vec!["source=code", "layer=auth"]);
    }

    #[tokio::test]
    async fn update_r_eff_score_persists() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;

        store
            .create_artifact(&guard, &sample_artifact("PRD-001"))
            .await
            .unwrap();

        // Default r_eff_score is 0.0
        let before = store.get_record(&guard, "PRD-001").await.unwrap().unwrap();
        assert!((before.r_eff_score - 0.0).abs() < f64::EPSILON);

        store
            .update_r_eff_score(&guard, "PRD-001", 0.85)
            .await
            .unwrap();

        let after = store.get_record(&guard, "PRD-001").await.unwrap().unwrap();
        assert!((after.r_eff_score - 0.85).abs() < f64::EPSILON);
        // updated_at should have changed
        assert_ne!(before.updated_at, after.updated_at);
    }

    #[tokio::test]
    async fn update_r_eff_score_missing_id_returns_error() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;

        let result = store.update_r_eff_score(&guard, "PRD-999", 0.5).await;
        assert!(result.is_err());
        assert!(
            result.unwrap_err().to_string().contains("not found"),
            "Error should mention 'not found'"
        );
    }

    #[tokio::test]
    async fn update_r_eff_score_nan_becomes_zero() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;

        store
            .create_artifact(&guard, &sample_artifact("PRD-002"))
            .await
            .unwrap();
        store
            .update_r_eff_score(&guard, "PRD-002", f64::NAN)
            .await
            .unwrap();

        let record = store.get_record(&guard, "PRD-002").await.unwrap().unwrap();
        assert!(
            (record.r_eff_score - 0.0).abs() < f64::EPSILON,
            "NaN should become 0.0"
        );
    }

    #[tokio::test]
    async fn update_r_eff_score_clamps_out_of_range() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        store
            .create_artifact(&guard, &sample_artifact("PRD-003"))
            .await
            .unwrap();

        // Above range → clamped to 1.0
        store
            .update_r_eff_score(&guard, "PRD-003", 2.5)
            .await
            .unwrap();
        let r = store.get_record(&guard, "PRD-003").await.unwrap().unwrap();
        assert!(
            (r.r_eff_score - 1.0).abs() < f64::EPSILON,
            "2.5 should clamp to 1.0"
        );

        // Below range → clamped to 0.0
        store
            .update_r_eff_score(&guard, "PRD-003", -0.5)
            .await
            .unwrap();
        let r = store.get_record(&guard, "PRD-003").await.unwrap().unwrap();
        assert!(
            (r.r_eff_score - 0.0).abs() < f64::EPSILON,
            "-0.5 should clamp to 0.0"
        );

        // Infinity → clamped to 1.0
        store
            .update_r_eff_score(&guard, "PRD-003", f64::INFINITY)
            .await
            .unwrap();
        let r = store.get_record(&guard, "PRD-003").await.unwrap().unwrap();
        assert!(
            (r.r_eff_score - 1.0).abs() < f64::EPSILON,
            "Infinity should clamp to 1.0"
        );

        // Boundary: exact 0.0 and 1.0
        store
            .update_r_eff_score(&guard, "PRD-003", 0.0)
            .await
            .unwrap();
        let r = store.get_record(&guard, "PRD-003").await.unwrap().unwrap();
        assert!(
            (r.r_eff_score - 0.0).abs() < f64::EPSILON,
            "0.0 should stay 0.0"
        );

        store
            .update_r_eff_score(&guard, "PRD-003", 1.0)
            .await
            .unwrap();
        let r = store.get_record(&guard, "PRD-003").await.unwrap().unwrap();
        assert!(
            (r.r_eff_score - 1.0).abs() < f64::EPSILON,
            "1.0 should stay 1.0"
        );
    }

    #[test]
    fn embedding_text_includes_id_title_and_body_preview() {
        let record = ArtifactRecord {
            canonical_key: "PRD-042".to_string(),
            id: "PRD-042".to_string(),
            kind: "prd".to_string(),
            status: "Draft".to_string(),
            title: "Authentication Module".to_string(),
            body: "## Problem\nUsers cannot log in with OAuth2.\n## Goals\nSupport Google and GitHub OAuth.".to_string(),
            depth: "standard".to_string(),
            author: None,
            parent_epic: None,
            r_eff_score: 0.0,
            valid_until: None,
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
            tags: Vec::new(),
            body_hash: None,
            embedding: None,
        };

        let text = record.embedding_text(2000);
        assert!(
            !text.contains("PRD-042"),
            "should NOT contain artifact id (no semantic value)"
        );
        assert!(
            text.contains("Authentication Module"),
            "should contain title"
        );
        assert!(text.contains("OAuth2"), "should contain body content");
        assert!(
            text.contains("Google and GitHub"),
            "should contain body goals"
        );
    }

    #[test]
    fn embedding_text_truncates_body_at_chunk_size() {
        let long_body = "x".repeat(5000);
        let record = ArtifactRecord {
            canonical_key: "PRD-001".to_string(),
            id: "PRD-001".to_string(),
            kind: "prd".to_string(),
            status: "Draft".to_string(),
            title: "Title".to_string(),
            body: long_body,
            depth: "standard".to_string(),
            author: None,
            parent_epic: None,
            r_eff_score: 0.0,
            valid_until: None,
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
            tags: Vec::new(),
            body_hash: None,
            embedding: None,
        };

        // Default chunk_size=2000
        let text = record.embedding_text(2000);
        let body_part = text.strip_prefix("Title ").unwrap();
        assert_eq!(
            body_part.len(),
            2000,
            "body should be truncated to chunk_size"
        );

        // Custom chunk_size=500
        let text_small = record.embedding_text(500);
        let body_small = text_small.strip_prefix("Title ").unwrap();
        assert_eq!(
            body_small.len(),
            500,
            "body should respect custom chunk_size"
        );
    }

    // ── VectorSearchHit similarity ──────────────────────────────────

    fn make_record(id: &str) -> ArtifactRecord {
        ArtifactRecord {
            canonical_key: id.to_string(),
            id: id.to_string(),
            kind: "prd".to_string(),
            status: "Draft".to_string(),
            title: "Test".to_string(),
            body: String::new(),
            depth: "standard".to_string(),
            author: None,
            parent_epic: None,
            r_eff_score: 0.0,
            valid_until: None,
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
            tags: Vec::new(),
            body_hash: None,
            embedding: None,
        }
    }

    #[test]
    fn similarity_identical_vectors() {
        let hit = VectorSearchHit {
            record: make_record("PRD-001"),
            distance: 0.0, // cosine distance 0 = identical
        };
        assert_eq!(hit.similarity(), 1.0);
    }

    #[test]
    fn similarity_opposite_vectors() {
        let hit = VectorSearchHit {
            record: make_record("PRD-001"),
            distance: 2.0, // cosine distance 2 = opposite
        };
        assert_eq!(hit.similarity(), 0.0);
    }

    #[test]
    fn similarity_mid_distance() {
        let hit = VectorSearchHit {
            record: make_record("PRD-001"),
            distance: 1.0, // cosine distance 1 = orthogonal
        };
        assert!((hit.similarity() - 0.5).abs() < 0.001);
    }

    #[test]
    fn similarity_clamps_out_of_range() {
        // Distance > 2.0 (shouldn't happen, but defensive)
        let hit = VectorSearchHit {
            record: make_record("PRD-001"),
            distance: 3.0,
        };
        assert_eq!(hit.similarity(), 0.0);

        // Negative distance (shouldn't happen)
        let hit2 = VectorSearchHit {
            record: make_record("PRD-001"),
            distance: -0.5,
        };
        assert_eq!(hit2.similarity(), 1.0);
    }

    #[tokio::test]
    async fn delete_relation_nonexistent_is_silent() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        let result = store
            .delete_relation(&guard, "PRD-001", "RFC-001", "informs")
            .await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn delete_relation_removes_existing() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        store
            .add_relation(&guard, "PRD-001", "RFC-001", "informs")
            .await
            .unwrap();
        assert_eq!(
            store.get_relations(&guard, "PRD-001").await.unwrap().len(),
            1
        );
        store
            .delete_relation(&guard, "PRD-001", "RFC-001", "informs")
            .await
            .unwrap();
        assert!(
            store
                .get_relations(&guard, "PRD-001")
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn delete_relations_for_artifact_cascades() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        // PRD-001 is source for two relations
        store
            .add_relation(&guard, "PRD-001", "RFC-001", "informs")
            .await
            .unwrap();
        store
            .add_relation(&guard, "PRD-001", "ADR-001", "based_on")
            .await
            .unwrap();
        // PRD-001 is target for one relation
        store
            .add_relation(&guard, "EVID-001", "PRD-001", "informs")
            .await
            .unwrap();
        // Unrelated relation (should survive)
        store
            .add_relation(&guard, "RFC-001", "ADR-001", "refines")
            .await
            .unwrap();

        let all = store.get_all_relations(&guard).await.unwrap();
        assert_eq!(all.len(), 4);

        // Cascade delete for PRD-001
        store
            .delete_relations_for_artifact(&guard, "PRD-001")
            .await
            .unwrap();

        let remaining = store.get_all_relations(&guard).await.unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(
            remaining[0],
            (
                "RFC-001".to_string(),
                "ADR-001".to_string(),
                "refines".to_string()
            )
        );
    }

    #[tokio::test]
    async fn delete_relations_for_artifact_noop_when_none() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        // Should not error on nonexistent artifact
        store
            .delete_relations_for_artifact(&guard, "NONEXISTENT")
            .await
            .unwrap();
        assert!(store.get_all_relations(&guard).await.unwrap().is_empty());
    }

    #[test]
    fn validate_id_accepts_valid_ids() {
        assert!(validate_artifact_id("PRD-001").is_ok());
        assert!(validate_artifact_id("RFC-002").is_ok());
        assert!(validate_artifact_id("EVID-047").is_ok());
        assert!(validate_artifact_id("mem-my-decision").is_ok());
        assert!(validate_artifact_id("NOTE-001").is_ok());
        assert!(validate_artifact_id("NONEXISTENT").is_ok());
    }

    #[test]
    fn validate_id_rejects_injection_attempts() {
        assert!(validate_artifact_id("").is_err());
        assert!(validate_artifact_id("'; DROP TABLE--").is_err());
        assert!(validate_artifact_id("PRD-001' OR '1'='1").is_err());
        assert!(validate_artifact_id("123-invalid").is_err());
        assert!(validate_artifact_id("has space").is_err());
        assert!(validate_artifact_id("has;semicolon").is_err());
    }

    // ── Tags (PRD-035 FR-001) ───────────────────────────────────────

    #[tokio::test]
    async fn create_artifact_with_tags_roundtrips() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        let mut art = sample_artifact("PRD-100");
        art.tags = vec!["source=code".to_string(), "layer=domain".to_string()];
        store.create_artifact(&guard, &art).await.unwrap();
        let rec = store.get_record(&guard, "PRD-100").await.unwrap().unwrap();
        assert_eq!(rec.tags, vec!["source=code", "layer=domain"]);
    }

    #[tokio::test]
    async fn tags_empty_by_default() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        store
            .create_artifact(&guard, &sample_artifact("PRD-101"))
            .await
            .unwrap();
        let rec = store.get_record(&guard, "PRD-101").await.unwrap().unwrap();
        assert!(rec.tags.is_empty());
    }

    #[tokio::test]
    async fn add_tags_merges_and_deduplicates() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        let mut art = sample_artifact("PRD-102");
        art.tags = vec!["source=code".to_string()];
        store.create_artifact(&guard, &art).await.unwrap();

        store
            .add_tags(
                &guard,
                "PRD-102",
                &[
                    "source=code".to_string(), // dup — ignored
                    "layer=domain".to_string(),
                    "reviewed".to_string(),
                ],
            )
            .await
            .unwrap();

        let rec = store.get_record(&guard, "PRD-102").await.unwrap().unwrap();
        assert_eq!(rec.tags, vec!["source=code", "layer=domain", "reviewed"]);
    }

    #[tokio::test]
    async fn remove_tags_drops_matching_only() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        let mut art = sample_artifact("PRD-103");
        art.tags = vec![
            "source=code".to_string(),
            "layer=domain".to_string(),
            "reviewed".to_string(),
        ];
        store.create_artifact(&guard, &art).await.unwrap();

        store
            .remove_tags(
                &guard,
                "PRD-103",
                &["layer=domain".to_string(), "missing".to_string()],
            )
            .await
            .unwrap();

        let rec = store.get_record(&guard, "PRD-103").await.unwrap().unwrap();
        assert_eq!(rec.tags, vec!["source=code", "reviewed"]);
    }

    /// Sprint 13.3 audit H3 regression: `replace_record` must be atomic.
    /// The previous implementation did delete-then-add as two awaits — a
    /// crash or a failed `add` left the artifact permanently lost. We now
    /// use `merge_insert`, which Lance commits atomically. This test
    /// guards against accidental reintroduction of the delete/add pattern
    /// by confirming that after a successful `add_tags` (which calls
    /// `replace_record`) all original fields are preserved and the row
    /// count for the id stays at exactly 1 — i.e. no duplicates and no
    /// missing rows, as you'd see with a non-atomic implementation that
    /// races against itself.
    #[tokio::test]
    async fn replace_record_is_atomic_preserves_fields() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        let mut art = sample_artifact("PRD-150");
        art.tags = vec!["source=code".to_string()];
        art.author = Some("alice".to_string());
        art.parent_epic = Some("EPIC-001".to_string());
        store.create_artifact(&guard, &art).await.unwrap();

        let original_created_at = store
            .get_record(&guard, "PRD-150")
            .await
            .unwrap()
            .unwrap()
            .created_at
            .clone();

        // Trigger replace_record via add_tags.
        store
            .add_tags(&guard, "PRD-150", &["layer=domain".to_string()])
            .await
            .unwrap();

        // Row must still exist with all fields intact (no data loss).
        let rec = store.get_record(&guard, "PRD-150").await.unwrap().unwrap();
        assert_eq!(rec.id, "PRD-150");
        assert_eq!(rec.kind, art.kind);
        assert_eq!(rec.title, art.title);
        assert_eq!(rec.body, art.body);
        assert_eq!(rec.author.as_deref(), Some("alice"));
        assert_eq!(rec.parent_epic.as_deref(), Some("EPIC-001"));
        assert_eq!(rec.created_at, original_created_at);
        assert_eq!(rec.tags, vec!["source=code", "layer=domain"]);

        // And exactly one row exists (merge_insert must not duplicate).
        let listed = store.list_records(&guard, None).await.unwrap();
        let matches: Vec<_> = listed.iter().filter(|r| r.id == "PRD-150").collect();
        assert_eq!(
            matches.len(),
            1,
            "merge_insert must produce exactly one row per id"
        );
    }

    /// Sprint 13.3 audit H3: repeated replace_record calls must be safe
    /// — no row loss, no duplicates — even when invoked back-to-back.
    /// This is the closest we can get to exercising the atomic-commit
    /// path without injecting failures into the LanceDB internals.
    #[tokio::test]
    async fn replace_record_repeated_calls_no_data_loss() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        let mut art = sample_artifact("PRD-151");
        art.tags = vec!["a".to_string()];
        store.create_artifact(&guard, &art).await.unwrap();

        for i in 0..5 {
            store
                .add_tags(&guard, "PRD-151", &[format!("tag{i}")])
                .await
                .unwrap();
        }

        let rec = store.get_record(&guard, "PRD-151").await.unwrap().unwrap();
        assert_eq!(rec.tags, vec!["a", "tag0", "tag1", "tag2", "tag3", "tag4"]);

        let listed = store.list_records(&guard, None).await.unwrap();
        assert_eq!(
            listed.iter().filter(|r| r.id == "PRD-151").count(),
            1,
            "repeated replace_record must not duplicate rows"
        );
    }

    #[tokio::test]
    async fn list_by_tag_key_value_filter() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        let mut a = sample_artifact("PRD-110");
        a.tags = vec!["source=code".to_string()];
        store.create_artifact(&guard, &a).await.unwrap();
        let mut b = sample_artifact("PRD-111");
        b.tags = vec!["source=docs".to_string()];
        store.create_artifact(&guard, &b).await.unwrap();
        let mut c = sample_artifact("PRD-112");
        c.tags = vec!["source=code".to_string(), "layer=domain".to_string()];
        store.create_artifact(&guard, &c).await.unwrap();

        let hits = store.list_by_tag(&guard, "source=code").await.unwrap();
        let ids: Vec<String> = hits.iter().map(|r| r.id.clone()).collect();
        assert_eq!(ids.len(), 2);
        assert!(ids.contains(&"PRD-110".to_string()));
        assert!(ids.contains(&"PRD-112".to_string()));
    }

    #[tokio::test]
    async fn list_by_tag_key_only_matches_prefix_and_bare() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        let mut a = sample_artifact("PRD-120");
        a.tags = vec!["source=code".to_string()];
        store.create_artifact(&guard, &a).await.unwrap();
        let mut b = sample_artifact("PRD-121");
        b.tags = vec!["reviewed".to_string()];
        store.create_artifact(&guard, &b).await.unwrap();
        let mut c = sample_artifact("PRD-122");
        c.tags = vec!["layer=domain".to_string()];
        store.create_artifact(&guard, &c).await.unwrap();

        let src = store.list_by_tag(&guard, "source").await.unwrap();
        assert_eq!(src.len(), 1);
        assert_eq!(src[0].id, "PRD-120");

        let rev = store.list_by_tag(&guard, "reviewed").await.unwrap();
        assert_eq!(rev.len(), 1);
        assert_eq!(rev[0].id, "PRD-121");
    }

    /// PROB-093 regression for the hash.
    ///
    /// The original test also asserted that `update_body` retires a stale
    /// vector. **That half is gone with `update_embedding`**: seeding a vector
    /// now requires the conditional publisher path, which needs a real
    /// workspace, an owner and a resolved profile. The vector-retirement
    /// property is therefore no longer pinned at this layer; it is a property
    /// of `publish_embedding_into_artifacts`, whose predicate refuses to write
    /// onto a row whose `row_revision` moved.
    ///
    /// What remains here is the part that is still this layer's to pin.
    #[test]
    fn content_hash_changes_when_only_the_title_moves() {
        let a = compute_content_hash("Submarine navigation", "same body");
        let b = compute_content_hash("Sourdough fermentation", "same body");
        assert_ne!(a, b, "a title-only edit must invalidate the vector");

        let c = compute_content_hash("Submarine navigation", "different body");
        assert_ne!(a, c, "a body-only edit must invalidate the vector");
        assert_eq!(
            a,
            compute_content_hash("Submarine navigation", "same body"),
            "identical content must produce an identical hash, or `embed` \
             re-encodes everything every run and the incremental path is dead"
        );
    }

    #[tokio::test]
    async fn create_artifact_stamps_a_content_hash() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        let artifact = sample_artifact("PRD-301");
        store.create_artifact(&guard, &artifact).await.unwrap();

        let rec = store.get_record(&guard, "PRD-301").await.unwrap().unwrap();
        assert_eq!(
            rec.body_hash.as_deref(),
            Some(compute_content_hash(&artifact.title, &artifact.body).as_str()),
            "written as null before PROB-093, which left `embed` nothing to \
             compare and forced a full recompute to index one new artifact"
        );
        assert!(
            rec.embedding.is_none(),
            "a fresh artifact has no vector yet — hash present + vector absent \
             is exactly the state `embed` must recognise as work to do"
        );
    }

    #[tokio::test]
    async fn add_tags_preserves_body_hash() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        store
            .create_artifact(&guard, &sample_artifact("PRD-200"))
            .await
            .unwrap();

        // Seed body_hash via replace_record (simulates PRD-043 integrity write).
        let mut rec = store.get_record(&guard, "PRD-200").await.unwrap().unwrap();
        rec.body_hash = Some("deadbeef-0000abcd".to_string());
        store.replace_record(&guard, &rec).await.unwrap();

        store
            .add_tags(&guard, "PRD-200", &["source=code".to_string()])
            .await
            .unwrap();

        let after = store.get_record(&guard, "PRD-200").await.unwrap().unwrap();
        assert_eq!(
            after.body_hash.as_deref(),
            Some("deadbeef-0000abcd"),
            "C2: add_tags must preserve body_hash"
        );
        assert_eq!(after.tags, vec!["source=code"]);
    }

    #[tokio::test]
    async fn add_tags_preserves_embedding() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        store
            .create_artifact(&guard, &sample_artifact("PRD-201"))
            .await
            .unwrap();

        let dim = crate::db::schema::EMBEDDING_DIM as usize;
        let vec_in: Vec<f32> = (0..dim).map(|i| (i as f32) * 0.001).collect();
        let config = store.workspace.join("config.yaml");
        let original = std::fs::read_to_string(&config).unwrap();
        std::fs::write(
            &config,
            format!("{original}\nembedding:\n  model: forgeplan-test\n"),
        )
        .unwrap();
        let backend_vector = vec_in.clone();
        let _backend = install_semantic_backend_for_test(
            &store.workspace,
            Arc::new(move |_: &str| Ok(backend_vector.clone())),
        )
        .unwrap();
        store
            .seed_semantic_vector_for_test(&guard, "PRD-201", &vec_in)
            .await
            .unwrap();

        store
            .add_tags(&guard, "PRD-201", &["layer=domain".to_string()])
            .await
            .unwrap();

        let after = store.get_record(&guard, "PRD-201").await.unwrap().unwrap();
        let got = after.embedding.expect("C2: embedding must be preserved");
        assert_eq!(got.len(), dim);
        assert_eq!(got, vec_in);
    }

    #[tokio::test]
    async fn remove_tags_preserves_body_hash_and_embedding() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        let mut art = sample_artifact("PRD-202");
        art.tags = vec!["source=code".to_string(), "drop_me".to_string()];
        store.create_artifact(&guard, &art).await.unwrap();

        let dim = crate::db::schema::EMBEDDING_DIM as usize;
        let vec_in: Vec<f32> = vec![0.5f32; dim];
        let mut rec = store.get_record(&guard, "PRD-202").await.unwrap().unwrap();
        rec.body_hash = Some("cafef00d-12345678".to_string());
        store.replace_record(&guard, &rec).await.unwrap();
        let config = store.workspace.join("config.yaml");
        let original = std::fs::read_to_string(&config).unwrap();
        std::fs::write(
            &config,
            format!("{original}\nembedding:\n  model: forgeplan-test\n"),
        )
        .unwrap();
        let backend_vector = vec_in.clone();
        let _backend = install_semantic_backend_for_test(
            &store.workspace,
            Arc::new(move |_: &str| Ok(backend_vector.clone())),
        )
        .unwrap();
        store
            .seed_semantic_vector_for_test(&guard, "PRD-202", &vec_in)
            .await
            .unwrap();

        store
            .remove_tags(&guard, "PRD-202", &["drop_me".to_string()])
            .await
            .unwrap();

        let after = store.get_record(&guard, "PRD-202").await.unwrap().unwrap();
        assert_eq!(after.body_hash.as_deref(), Some("cafef00d-12345678"));
        assert_eq!(after.embedding.as_deref(), Some(vec_in.as_slice()));
        assert_eq!(after.tags, vec!["source=code"]);
    }

    #[tokio::test]
    async fn add_tags_missing_artifact_errors() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        let err = store
            .add_tags(&guard, "PRD-999", &["source=code".to_string()])
            .await;
        assert!(err.is_err());
    }

    // ── PRD-042 fpf_spec embedding column / vector search ────────────

    fn fpf_chunk(idx: usize) -> FpfChunk {
        FpfChunk {
            id: format!("fpf-test-{:03}", idx),
            section_id: format!("T.{}", idx),
            parent_section: None,
            title: format!("Test section {}", idx),
            body: format!("body content {}", idx),
            line_count: 1,
            file_path: "test.md".to_string(),
            created_at: "2026-01-01T00:00:00Z".to_string(),
        }
    }

    #[tokio::test]
    async fn insert_fpf_chunks_none_embeddings_writes_null() {
        let tmp = TempDir::new().unwrap();
        let (store, _guard) = make_store(&tmp).await;
        let chunks = vec![fpf_chunk(1), fpf_chunk(2)];
        let n = store
            .insert_fpf_chunks(&_guard, &chunks, None)
            .await
            .unwrap();
        assert_eq!(n, 2);

        // Read back and verify embedding column is null for all rows.
        let table = store.fpf_spec.as_ref().unwrap();
        let batches = collect_batches(table.query().execute().await.unwrap())
            .await
            .unwrap();
        let mut total = 0;
        for batch in &batches {
            let col = batch
                .column_by_name("embedding")
                .expect("embedding column must exist");
            for row in 0..batch.num_rows() {
                assert!(col.is_null(row), "row {} should be null", row);
                total += 1;
            }
        }
        assert_eq!(total, 2);
    }

    #[tokio::test]
    async fn insert_fpf_chunks_with_embeddings_roundtrip() {
        let tmp = TempDir::new().unwrap();
        let (store, _guard) = make_store(&tmp).await;
        let dim = crate::db::schema::EMBEDDING_DIM as usize;
        let chunks = vec![fpf_chunk(1), fpf_chunk(2)];
        let embeds: Vec<Vec<f32>> = vec![vec![0.1f32; dim], vec![0.2f32; dim]];
        let n = store
            .insert_fpf_chunks(&_guard, &chunks, Some(&embeds))
            .await
            .unwrap();
        assert_eq!(n, 2);

        let table = store.fpf_spec.as_ref().unwrap();
        let batches = collect_batches(table.query().execute().await.unwrap())
            .await
            .unwrap();
        let mut non_null = 0;
        for batch in &batches {
            let col = batch
                .column_by_name("embedding")
                .expect("embedding column must exist");
            for row in 0..batch.num_rows() {
                if !col.is_null(row) {
                    non_null += 1;
                }
            }
        }
        assert_eq!(non_null, 2, "both rows should have non-null embeddings");
    }

    #[tokio::test]
    async fn insert_fpf_chunks_wrong_dim_errors() {
        let tmp = TempDir::new().unwrap();
        let (store, _guard) = make_store(&tmp).await;
        let chunks = vec![fpf_chunk(1)];
        let bad: Vec<Vec<f32>> = vec![vec![0.5f32; 512]];
        let err = store.insert_fpf_chunks(&_guard, &chunks, Some(&bad)).await;
        assert!(err.is_err());
    }

    #[tokio::test]
    async fn insert_fpf_chunks_length_mismatch_errors() {
        let tmp = TempDir::new().unwrap();
        let (store, _guard) = make_store(&tmp).await;
        let dim = crate::db::schema::EMBEDDING_DIM as usize;
        let chunks = vec![fpf_chunk(1), fpf_chunk(2), fpf_chunk(3)];
        // Only 2 embeddings for 3 chunks
        let embeds: Vec<Vec<f32>> = vec![vec![0.0_f32; dim], vec![0.0_f32; dim]];
        let err = store
            .insert_fpf_chunks(&_guard, &chunks, Some(&embeds))
            .await;
        assert!(err.is_err(), "length mismatch must error");
        let msg = format!("{:?}", err.unwrap_err());
        assert!(
            msg.contains("length") || msg.contains("embedding"),
            "error should mention length/embedding, got: {msg}"
        );
    }

    #[tokio::test]
    async fn insert_fpf_chunks_mixed_dim_errors() {
        let tmp = TempDir::new().unwrap();
        let (store, _guard) = make_store(&tmp).await;
        let dim = crate::db::schema::EMBEDDING_DIM as usize;
        let chunks = vec![fpf_chunk(1), fpf_chunk(2)];
        // First vector correct, second wrong dim.
        let embeds: Vec<Vec<f32>> = vec![vec![0.0_f32; dim], vec![0.0_f32; 512]];
        let err = store
            .insert_fpf_chunks(&_guard, &chunks, Some(&embeds))
            .await;
        assert!(err.is_err(), "mixed-dim vectors must error");
    }

    #[tokio::test]
    async fn search_fpf_by_vector_validates_dim() {
        let tmp = TempDir::new().unwrap();
        let (store, _guard) = make_store(&tmp).await;
        let bad = vec![0.0f32; 512];
        let err = store.search_fpf_by_vector(&bad, 5).await;
        assert!(err.is_err());
    }

    #[tokio::test]
    async fn search_fpf_by_vector_empty_db_returns_empty() {
        let tmp = TempDir::new().unwrap();
        let (store, _guard) = make_store(&tmp).await;
        let dim = crate::db::schema::EMBEDDING_DIM as usize;
        let q = vec![0.0f32; dim];
        let results = store.search_fpf_by_vector(&q, 5).await.unwrap();
        assert!(results.is_empty());
    }

    #[tokio::test]
    async fn search_fpf_by_vector_happy_path() {
        let tmp = TempDir::new().unwrap();
        let (store, _guard) = make_store(&tmp).await;
        let dim = crate::db::schema::EMBEDDING_DIM as usize;

        // Three chunks with distinct embeddings: only chunk 1 is close to the
        // query vector (which is dominated by axis 0).
        let mut e1 = vec![0.0f32; dim];
        e1[0] = 1.0;
        let mut e2 = vec![0.0f32; dim];
        e2[1] = 1.0;
        let mut e3 = vec![0.0f32; dim];
        e3[2] = 1.0;

        let chunks = vec![fpf_chunk(1), fpf_chunk(2), fpf_chunk(3)];
        let embeds = vec![e1.clone(), e2, e3];
        store
            .insert_fpf_chunks(&_guard, &chunks, Some(&embeds))
            .await
            .unwrap();

        let results = store.search_fpf_by_vector(&e1, 3).await.unwrap();
        assert_eq!(results.len(), 3, "should return all 3 chunks when limit=3");
        assert_eq!(
            results[0].id, "fpf-test-001",
            "closest match should be chunk 1"
        );
        // Ordering: the last result must not be the closest chunk — proves
        // LanceDB is actually ranking, not just returning insertion order.
        assert_ne!(
            results[2].id, "fpf-test-001",
            "last result should not be the closest match"
        );
        // No duplicates: top-2 are distinct ids.
        assert_ne!(
            results[0].id, results[1].id,
            "consecutive results must be distinct"
        );
    }

    #[tokio::test]
    async fn search_fpf_by_vector_all_null_column_returns_empty() {
        // Migration path: workspace upgraded to v4 schema (embedding column
        // exists) but user hasn't run `forgeplan fpf ingest` yet — all rows
        // have NULL embeddings. LanceDB may either return no rows or surface
        // an error; both cases must degrade to Ok(empty).
        let tmp = TempDir::new().unwrap();
        let (store, _guard) = make_store(&tmp).await;
        let chunks = vec![fpf_chunk(1), fpf_chunk(2), fpf_chunk(3), fpf_chunk(4)];
        // Insert WITHOUT embeddings — column is present but all null.
        let n = store
            .insert_fpf_chunks(&_guard, &chunks, None)
            .await
            .unwrap();
        assert_eq!(n, 4);

        let dim = crate::db::schema::EMBEDDING_DIM as usize;
        let query = vec![0.1_f32; dim];
        let result = store.search_fpf_by_vector(&query, 5).await.unwrap();
        assert!(
            result.is_empty(),
            "all-null embedding column should return empty, got {} rows",
            result.len()
        );
    }

    // ── Sprint 13.7 wave 2 C4: corner case tests ────────────────────

    async fn seeded_fpf_store(
        tmp: &TempDir,
    ) -> (LanceStore, crate::workspace::lock::WorkspaceLock) {
        let (store, guard) = make_store(tmp).await;
        let dim = crate::db::schema::EMBEDDING_DIM as usize;
        let mut e1 = vec![0.0f32; dim];
        e1[0] = 1.0;
        let mut e2 = vec![0.0f32; dim];
        e2[1] = 1.0;
        let mut e3 = vec![0.0f32; dim];
        e3[2] = 1.0;
        let chunks = vec![fpf_chunk(1), fpf_chunk(2), fpf_chunk(3)];
        store
            .insert_fpf_chunks(&guard, &chunks, Some(&[e1, e2, e3]))
            .await
            .unwrap();
        (store, guard)
    }

    #[tokio::test]
    async fn search_fpf_by_vector_nan_query_handled() {
        // C4.1: NaN query. LanceDB cosine on NaN is undefined — our contract
        // is graceful degrade (Ok) OR an Err. Document whichever actually
        // happens; the must-not is a panic.
        let tmp = TempDir::new().unwrap();
        let (store, _guard) = seeded_fpf_store(&tmp).await;
        let dim = crate::db::schema::EMBEDDING_DIM as usize;
        let q = vec![f32::NAN; dim];
        let result = store.search_fpf_by_vector(&q, 5).await;
        // Whatever the backend does, it must not panic. Both Ok and Err are
        // acceptable; documented behavior right now is degraded Ok/empty.
        match result {
            Ok(rows) => {
                // NaN distance sort is undefined; zero rows is the safest
                // observed outcome.
                assert!(rows.len() <= 3, "must not exceed table size");
            }
            Err(_) => {
                // Explicit failure is also acceptable.
            }
        }
    }

    #[tokio::test]
    async fn search_fpf_by_vector_inf_query_handled() {
        // C4.2: same for +INF.
        let tmp = TempDir::new().unwrap();
        let (store, _guard) = seeded_fpf_store(&tmp).await;
        let dim = crate::db::schema::EMBEDDING_DIM as usize;
        let q = vec![f32::INFINITY; dim];
        let _ = store.search_fpf_by_vector(&q, 5).await; // must not panic
    }

    #[tokio::test]
    async fn search_fpf_by_vector_off_by_one_dim_errors() {
        // C4.3: dim-1 and dim+1 both rejected with a clear message.
        let tmp = TempDir::new().unwrap();
        let (store, _guard) = make_store(&tmp).await;
        let dim = crate::db::schema::EMBEDDING_DIM as usize;
        for bad_len in &[dim - 1, dim + 1] {
            let q = vec![0.0f32; *bad_len];
            let err = store.search_fpf_by_vector(&q, 5).await.unwrap_err();
            let msg = format!("{err}");
            assert!(
                msg.contains("wrong dim") && msg.contains(&dim.to_string()),
                "error must mention expected dim: {msg}"
            );
        }
    }

    #[tokio::test]
    async fn search_fpf_by_vector_empty_slice_errors() {
        // C4.4: empty query slice — rejected by dim check.
        let tmp = TempDir::new().unwrap();
        let (store, _guard) = make_store(&tmp).await;
        let err = store.search_fpf_by_vector(&[], 5).await.unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("wrong dim"), "error: {msg}");
    }

    #[tokio::test]
    async fn search_fpf_by_vector_limit_zero() {
        // C4.5: the store handles limit=0 without issuing a zero-k query.
        let tmp = TempDir::new().unwrap();
        let (store, _guard) = seeded_fpf_store(&tmp).await;
        let dim = crate::db::schema::EMBEDDING_DIM as usize;
        let q = vec![0.0f32; dim];
        let results = store.search_fpf_by_vector(&q, 0).await.unwrap();
        assert!(
            results.is_empty(),
            "limit=0 must return empty, got {} rows",
            results.len()
        );
    }

    #[tokio::test]
    async fn search_fpf_by_vector_limit_max() {
        // C4.6: an oversized limit returns every embedded chunk without
        // overflowing the backend limit or allocating for usize::MAX.
        let tmp = TempDir::new().unwrap();
        let (store, _guard) = seeded_fpf_store(&tmp).await;
        let dim = crate::db::schema::EMBEDDING_DIM as usize;
        let mut q = vec![0.0f32; dim];
        q[0] = 1.0;
        let results = store.search_fpf_by_vector(&q, usize::MAX).await.unwrap();
        assert_eq!(results.len(), 3);
        for section_id in ["T.1", "T.2", "T.3"] {
            assert!(
                results.iter().any(|chunk| chunk.section_id == section_id),
                "missing section {section_id}"
            );
        }
    }

    #[tokio::test]
    async fn search_fpf_by_vector_unicode_query_chunks() {
        // C4.7: chunks with unicode bodies are persistable and findable via
        // vector search.
        let tmp = TempDir::new().unwrap();
        let (store, _guard) = make_store(&tmp).await;
        let dim = crate::db::schema::EMBEDDING_DIM as usize;
        let mut chunk = fpf_chunk(1);
        chunk.title = "Привет Мир".to_string();
        chunk.body = "привет мир 🚀 тестовое содержимое".to_string();
        let mut e = vec![0.0f32; dim];
        e[0] = 1.0;
        store
            .insert_fpf_chunks(&_guard, &[chunk], Some(&[e.clone()]))
            .await
            .unwrap();
        let results = store.search_fpf_by_vector(&e, 1).await.unwrap();
        assert_eq!(results.len(), 1);
        assert!(results[0].body.contains("🚀"));
        assert!(results[0].title.contains("Привет"));
    }

    #[tokio::test]
    async fn insert_fpf_chunks_nan_in_embedding_rejected() {
        // C4.8: NaN in an embedding vec is refused at the boundary.
        let tmp = TempDir::new().unwrap();
        let (store, _guard) = make_store(&tmp).await;
        let dim = crate::db::schema::EMBEDDING_DIM as usize;
        let mut bad = vec![0.0f32; dim];
        bad[42] = f32::NAN;
        let err = store
            .insert_fpf_chunks(&_guard, &[fpf_chunk(1)], Some(&[bad]))
            .await
            .unwrap_err();
        let msg = format!("{err}");
        assert!(
            msg.contains("non-finite"),
            "error must mention non-finite: {msg}"
        );

        // +Inf also rejected.
        let mut bad2 = vec![0.0f32; dim];
        bad2[0] = f32::INFINITY;
        let err2 = store
            .insert_fpf_chunks(&_guard, &[fpf_chunk(2)], Some(&[bad2]))
            .await
            .unwrap_err();
        assert!(format!("{err2}").contains("non-finite"));
    }

    // ── Sprint 13.7 hotfix (fix/sprint-13.7-post-closeout-hardening) ────────

    /// FIX-A: real end-to-end semantic roundtrip via actual BGE-M3 model.
    ///
    /// This test is `#[ignore]` because it downloads ~2.1 GB on first run and
    /// exercises the full encoder stack. Run manually with:
    ///
    /// ```text
    /// cargo test -p forgeplan-core --features semantic-search -- \
    ///     --ignored real_semantic_roundtrip_with_bge_m3 --nocapture
    /// ```
    ///
    /// Validates the complete code path no unit test can: Embedder::new →
    /// embed_batch → insert_fpf_chunks → embed(query) → search_fpf_by_vector
    /// → ranked results. Every other FPF vector test uses synthetic vectors.
    #[cfg(feature = "semantic-search")]
    #[tokio::test]
    #[ignore = "requires BGE-M3 model download (~2.1 GB); run with --features semantic-search -- --ignored"]
    async fn real_semantic_roundtrip_with_bge_m3() {
        let tmp = TempDir::new().unwrap();
        let (store, _guard) = make_store(&tmp).await;

        let chunks = vec![
            FpfChunk {
                id: "real-1".into(),
                section_id: "A.1".into(),
                parent_section: None,
                title: "Trust calculus".into(),
                body: "F-G-R scoring with evidence congruence".into(),
                line_count: 1,
                file_path: "a.md".into(),
                created_at: "2026-01-01T00:00:00Z".into(),
            },
            FpfChunk {
                id: "real-2".into(),
                section_id: "B.2".into(),
                parent_section: None,
                title: "Deployment patterns".into(),
                body: "Kubernetes orchestration and service mesh".into(),
                line_count: 1,
                file_path: "b.md".into(),
                created_at: "2026-01-01T00:00:00Z".into(),
            },
        ];

        let mut embedder =
            crate::embed::Embedder::new().expect("BGE-M3 Embedder::new should succeed");

        let bodies: Vec<String> = chunks
            .iter()
            .map(|c| format!("{}: {}", c.title, c.body))
            .collect();
        let body_refs: Vec<&str> = bodies.iter().map(|s| s.as_str()).collect();
        let embeddings = embedder
            .embed_batch(&body_refs)
            .expect("embed_batch should succeed");

        assert_eq!(embeddings.len(), 2, "two chunks → two embeddings");
        assert_eq!(
            embeddings[0].len(),
            crate::db::schema::EMBEDDING_DIM as usize,
            "BGE-M3 must output 1024 dims"
        );

        store
            .insert_fpf_chunks(&_guard, &chunks, Some(&embeddings))
            .await
            .unwrap();

        // Query is semantically close to chunk 1 (trust/evidence), not
        // chunk 2 (kubernetes).
        let query_vec = embedder
            .embed("How do we measure confidence in evidence")
            .expect("query encoding should succeed");

        let results = store.search_fpf_by_vector(&query_vec, 5).await.unwrap();
        assert!(
            !results.is_empty(),
            "semantic query should return at least one chunk"
        );
        assert_eq!(
            results[0].id, "real-1",
            "trust-calculus chunk should outrank kubernetes chunk for this query"
        );
    }

    /// FIX-B: exercise the FULL migration → insert → query path on a legacy
    /// v3 fpf_spec workspace.
    ///
    /// Creates a tempdir LanceDB with a legacy 8-column fpf_spec table (no
    /// embedding column) alongside the other workspace tables, then opens it
    /// via `LanceStore::open_for_write`, which runs `migrate_fpf_spec` and
    /// adds the embedding column. Inserts chunks
    /// without embeddings (legacy ingest style), verifies the embedding
    /// column exists and is null for every row, and finally calls
    /// `search_fpf_by_vector` — which must return Ok(empty) gracefully on an
    /// all-null column rather than panicking or erroring.
    #[tokio::test]
    async fn migrate_real_v3_workspace_adds_fpf_spec_embedding_column() {
        use arrow_schema::{DataType, Field, Schema};

        let tmp = TempDir::new().unwrap();
        let ws = crate::workspace::init_workspace(tmp.path(), "store-tests").unwrap();
        let guard = crate::workspace::lock::acquire_workspace_lock(&ws)
            .await
            .unwrap();

        // Step 1: create a full modern workspace (artifacts/evidence/relations
        // /change_log tables present so writer preparation can reopen it).
        {
            let _store = LanceStore::init_new(&ws, &guard).await.unwrap();
            // drop at end of scope so we can re-create the fpf_spec table
            // via a direct connection.
        }

        // Step 2: drop the modern fpf_spec and recreate it in legacy shape
        // (8 columns, no embedding). Direct LanceDB connection on the same
        // dir as LanceStore uses.
        let lance_dir = ws.join("lance");
        {
            let conn = lancedb::connect(lance_dir.to_str().unwrap())
                .execute()
                .await
                .unwrap();
            conn.drop_table("fpf_spec", &[]).await.unwrap();

            // Legacy pre-PRD-042 fpf_spec schema: 8 columns, no embedding.
            let legacy_schema = Arc::new(Schema::new(vec![
                Field::new("id", DataType::Utf8, false),
                Field::new("section_id", DataType::Utf8, false),
                Field::new("parent_section", DataType::Utf8, true),
                Field::new("title", DataType::Utf8, false),
                Field::new("body", DataType::LargeUtf8, false),
                Field::new("line_count", DataType::Int32, false),
                Field::new("file_path", DataType::Utf8, false),
                Field::new("created_at", DataType::Utf8, false),
            ]));
            let empty = RecordBatch::new_empty(legacy_schema);
            conn.create_table("fpf_spec", vec![empty])
                .execute()
                .await
                .unwrap();
        }

        // Step 3: writer preparation migrates the legacy fpf_spec schema.
        let store = LanceStore::open_for_write(&ws, &guard).await.unwrap();

        // Verify embedding column now exists on the table.
        let table = store.fpf_spec.as_ref().expect("fpf_spec must be present");
        let schema = table.schema().await.unwrap();
        assert!(
            schema.fields().iter().any(|f| f.name() == "embedding"),
            "post-migration fpf_spec must have embedding column"
        );

        // Step 4: insert legacy-style rows (no embeddings).
        let chunks = vec![fpf_chunk(1), fpf_chunk(2), fpf_chunk(3)];
        let n = store
            .insert_fpf_chunks(&guard, &chunks, None)
            .await
            .unwrap();
        assert_eq!(n, 3);

        // Step 5: embedding column is null for every newly-inserted row.
        let batches = collect_batches(table.query().execute().await.unwrap())
            .await
            .unwrap();
        let mut total = 0;
        for batch in &batches {
            let col = batch
                .column_by_name("embedding")
                .expect("embedding column must exist");
            for row in 0..batch.num_rows() {
                assert!(
                    col.is_null(row),
                    "legacy-style insert row {row} must leave embedding null"
                );
                total += 1;
            }
        }
        assert_eq!(total, 3);

        // Step 6: search_fpf_by_vector on an all-null column must return
        // Ok(empty) — the documented migration contract.
        let dim = crate::db::schema::EMBEDDING_DIM as usize;
        let query = vec![0.25_f32; dim];
        let results = store.search_fpf_by_vector(&query, 5).await.unwrap();
        assert!(
            results.is_empty(),
            "all-null embedding column must yield empty results, got {}",
            results.len()
        );
    }

    /// FIX-C: semantic and keyword search agree on the top result for an
    /// obvious match. Uses synthetic orthogonal embeddings (no real model)
    /// so it's fast and deterministic.
    #[tokio::test]
    async fn semantic_and_keyword_top_result_agrees_for_clear_match() {
        let tmp = TempDir::new().unwrap();
        let (store, _guard) = make_store(&tmp).await;
        let dim = crate::db::schema::EMBEDDING_DIM as usize;

        // Three chunks; chunk `m6-2` is the obvious match for "trust":
        // it contains the keyword AND gets embedding axis 0 = 1.0.
        let chunks = vec![
            FpfChunk {
                id: "m6-1".into(),
                section_id: "A.1".into(),
                parent_section: None,
                title: "Deployment basics".into(),
                body: "How to deploy services".into(),
                line_count: 1,
                file_path: "a.md".into(),
                created_at: "2026-01-01T00:00:00Z".into(),
            },
            FpfChunk {
                id: "m6-2".into(),
                section_id: "B.3".into(),
                parent_section: None,
                title: "Trust calculus".into(),
                body: "Trust scoring with evidence and congruence".into(),
                line_count: 1,
                file_path: "b.md".into(),
                created_at: "2026-01-01T00:00:00Z".into(),
            },
            FpfChunk {
                id: "m6-3".into(),
                section_id: "C.1".into(),
                parent_section: None,
                title: "Database schemas".into(),
                body: "Arrow schema definitions for tables".into(),
                line_count: 1,
                file_path: "c.md".into(),
                created_at: "2026-01-01T00:00:00Z".into(),
            },
        ];

        let mut e1 = vec![0.0_f32; dim];
        e1[1] = 1.0; // deployment axis
        let mut e2 = vec![0.0_f32; dim];
        e2[0] = 1.0; // trust axis
        let mut e3 = vec![0.0_f32; dim];
        e3[2] = 1.0; // schema axis
        let embeddings = vec![e1, e2, e3];

        store
            .insert_fpf_chunks(&_guard, &chunks, Some(&embeddings))
            .await
            .unwrap();

        // Keyword path — substring match on "trust".
        let kw_results = store.search_fpf("trust", 3).await.unwrap();
        assert!(!kw_results.is_empty(), "keyword search returned nothing");
        assert_eq!(
            kw_results[0].id, "m6-2",
            "keyword search top result must be the trust chunk"
        );

        // Semantic path — query vector aligned with trust axis.
        let mut query_vec = vec![0.0_f32; dim];
        query_vec[0] = 1.0;
        let sem_results = store.search_fpf_by_vector(&query_vec, 3).await.unwrap();
        assert!(!sem_results.is_empty(), "semantic search returned nothing");
        assert_eq!(
            sem_results[0].id, "m6-2",
            "semantic search top result must be the trust chunk"
        );

        // Both paths agree — the core M6 property.
        assert_eq!(
            kw_results[0].id, sem_results[0].id,
            "semantic and keyword top result must agree for this clear match"
        );
    }

    // ─────────────────────────────────────────────────────────────────
    // ADR-030 / schema v5 — the index is keyed by the canonical key.
    // ─────────────────────────────────────────────────────────────────

    /// A document with a slug in its frontmatter declares its key there; a
    /// document without one keeps its display id as the key.
    #[test]
    fn canonical_key_of_prefers_the_prepared_key_and_never_returns_empty() {
        assert_eq!(
            canonical_key_of("prd-auth-system", "PRD-001", "body"),
            "prd-auth-system",
            "a prepared key wins"
        );
        assert_eq!(
            canonical_key_of("", "PRD-001", "---\nslug: prd-auth-system\n---\n\nbody"),
            "prd-auth-system",
            "an unprepared key is derived from the document's own slug"
        );
        assert_eq!(
            canonical_key_of("", "PRD-001", "no frontmatter here"),
            "PRD-001",
            "a document without a slug keeps its display id as the key"
        );
        assert_eq!(
            canonical_key_of("  ", "PRD-002", "body"),
            "PRD-002",
            "a blank key is not a key"
        );
    }

    /// The store resolves a display alias to the canonical key of the row it
    /// names — and a selector that names no row resolves to nothing.
    #[tokio::test]
    async fn resolve_canonical_key_maps_an_alias_to_the_row_key() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        store
            .create_artifact(
                &guard,
                &NewArtifact {
                    canonical_key: "prd-auth-system".to_string(),
                    id: "PRD-001".to_string(),
                    kind: "prd".to_string(),
                    status: "draft".to_string(),
                    title: "Auth".to_string(),
                    body: "body".to_string(),
                    depth: "standard".to_string(),
                    author: None,
                    parent_epic: None,
                    valid_until: None,
                    tags: Vec::new(),
                },
            )
            .await
            .unwrap();

        assert_eq!(
            store
                .resolve_canonical_key(&guard, "PRD-001")
                .await
                .unwrap(),
            Some("prd-auth-system".to_string()),
            "the display alias must resolve to the row's canonical key"
        );
        assert_eq!(
            store
                .resolve_canonical_key(&guard, "prd-auth-system")
                .await
                .unwrap(),
            Some("prd-auth-system".to_string()),
            "the canonical key must resolve to itself"
        );
        assert_eq!(
            store
                .resolve_canonical_key(&guard, "PRD-404")
                .await
                .unwrap(),
            None,
            "a selector that names no row resolves to nothing"
        );
    }

    /// Two documents may share a display alias; the resolver must not pick
    /// one of them.
    #[tokio::test]
    async fn resolve_canonical_key_refuses_an_ambiguous_alias() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        for (key, id) in [("prd-alpha", "PRD-001"), ("prd-beta", "PRD-002")] {
            store
                .create_artifact(
                    &guard,
                    &NewArtifact {
                        canonical_key: key.to_string(),
                        id: id.to_string(),
                        kind: "prd".to_string(),
                        status: "draft".to_string(),
                        title: id.to_string(),
                        body: "body".to_string(),
                        depth: "standard".to_string(),
                        author: None,
                        parent_epic: None,
                        valid_until: None,
                        tags: Vec::new(),
                    },
                )
                .await
                .unwrap();
        }
        // Force the shared alias: the second row keeps PRD-001 as its display
        // id, so the alias names two rows.
        store
            .create_artifact(
                &guard,
                &NewArtifact {
                    canonical_key: "prd-gamma".to_string(),
                    id: "PRD-001".to_string(),
                    kind: "prd".to_string(),
                    status: "draft".to_string(),
                    title: "Third".to_string(),
                    body: "body".to_string(),
                    depth: "standard".to_string(),
                    author: None,
                    parent_epic: None,
                    valid_until: None,
                    tags: Vec::new(),
                },
            )
            .await
            .unwrap();

        let error = store
            .resolve_canonical_key(&guard, "PRD-001")
            .await
            .unwrap_err();
        let refusal = error
            .downcast_ref::<crate::artifact::canonical_key::ResolveError>()
            .expect("the resolver refusal remains typed in the error chain");
        match refusal {
            crate::artifact::canonical_key::ResolveError::Ambiguous { candidates, .. } => {
                assert_eq!(candidates.len(), 2)
            }
            other => panic!("expected an ambiguity refusal, got {other:?}"),
        }
        assert_eq!(
            store
                .resolve_canonical_key(&guard, "prd-beta")
                .await
                .unwrap(),
            Some("prd-beta".to_string()),
            "an unambiguous key still resolves"
        );
    }

    fn write_history_source(store: &LanceStore, key: &str, display_id: &str) {
        let path = store.workspace.join("prds").join(format!("{key}.md"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, format!(
            "---\nid: {display_id}\ntitle: {key}\nslug: {key}\nkind: prd\nstatus: draft\n---\n\nbody\n"
        )).unwrap();
    }

    #[tokio::test]
    async fn history_isolates_duplicate_aliases_and_survives_deletion() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        for key in ["prd-alpha", "prd-beta"] {
            store
                .create_artifact_for_test(
                    &guard,
                    &NewArtifact {
                        canonical_key: key.to_string(),
                        id: "PRD-001".to_string(),
                        kind: "prd".to_string(),
                        status: "draft".to_string(),
                        title: key.to_string(),
                        body: "body".to_string(),
                        depth: "standard".to_string(),
                        author: None,
                        parent_epic: None,
                        valid_until: None,
                        tags: Vec::new(),
                    },
                )
                .await
                .unwrap();
            write_history_source(&store, key, "PRD-001");
        }
        for key in ["prd-alpha", "prd-beta"] {
            store
                .log_change(&guard, &ChangeLogEntry::new(key, "create", "cli"))
                .await
                .unwrap();
        }
        for key in ["prd-alpha", "prd-beta"] {
            let rows = store
                .get_change_log(&guard, Some(key), Some("cli"), 10)
                .await
                .unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].canonical_key.as_deref(), Some(key));
        }
        assert!(
            store
                .get_change_log(&guard, Some("PRD-001"), None, 10)
                .await
                .is_err()
        );
        store
            .delete_artifact_for_test(&guard, "prd-alpha")
            .await
            .unwrap();
        std::fs::remove_file(store.workspace.join("prds/prd-alpha.md")).unwrap();
        let deleted = store
            .get_change_log(&guard, Some("prd-alpha"), None, 10)
            .await
            .unwrap();
        assert_eq!(deleted.len(), 1);
        assert_eq!(deleted[0].canonical_key.as_deref(), Some("prd-alpha"));
        crate::db::auxiliary::change_log_append(
            store.change_log.as_ref().unwrap(),
            &ChangeLogEntry::new("PRD-001", "legacy", "cli"),
        )
        .await
        .unwrap();
        for key in ["prd-alpha", "prd-beta"] {
            let error = store
                .get_change_log(&guard, Some(key), Some("cli"), 10)
                .await
                .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("history identity is indeterminate")
            );
        }
        assert!(
            store
                .get_change_log(&guard, Some("prd-missing"), None, 10)
                .await
                .unwrap_err()
                .to_string()
                .contains("history identity is indeterminate")
        );
    }

    #[tokio::test]
    async fn history_refuses_unkeyed_rows_even_after_unrecorded_claimant_is_deleted() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        for key in ["prd-old", "prd-current"] {
            store
                .create_artifact_for_test(
                    &guard,
                    &NewArtifact {
                        canonical_key: key.to_string(),
                        id: "PRD-001".to_string(),
                        kind: "prd".to_string(),
                        status: "draft".to_string(),
                        title: key.to_string(),
                        body: "body".to_string(),
                        depth: "standard".to_string(),
                        author: None,
                        parent_epic: None,
                        valid_until: None,
                        tags: Vec::new(),
                    },
                )
                .await
                .unwrap();
            write_history_source(&store, key, "PRD-001");
        }
        store
            .delete_artifact_for_test(&guard, "prd-old")
            .await
            .unwrap();
        std::fs::remove_file(store.workspace.join("prds/prd-old.md")).unwrap();
        crate::db::auxiliary::change_log_append(
            store.change_log.as_ref().unwrap(),
            &ChangeLogEntry::new("PRD-001", "legacy", "cli"),
        )
        .await
        .unwrap();
        let error = store
            .get_change_log(&guard, Some("prd-current"), None, 10)
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("history identity is indeterminate")
        );
    }

    #[tokio::test]
    async fn history_uses_complete_sources_after_index_publication() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        store
            .create_artifact_for_test(
                &guard,
                &NewArtifact {
                    canonical_key: "prd-alpha".to_string(),
                    id: "PRD-001".to_string(),
                    kind: "prd".to_string(),
                    status: "draft".to_string(),
                    title: "Alpha".to_string(),
                    body: "body".to_string(),
                    depth: "standard".to_string(),
                    author: None,
                    parent_epic: None,
                    valid_until: None,
                    tags: Vec::new(),
                },
            )
            .await
            .unwrap();
        write_history_source(&store, "prd-alpha", "PRD-001");
        store
            .log_change(&guard, &ChangeLogEntry::new("prd-alpha", "create", "cli"))
            .await
            .unwrap();
        assert_eq!(
            store
                .get_change_log(&guard, Some("PRD-001"), None, 10)
                .await
                .unwrap()
                .len(),
            1
        );

        // This document is on disk but deliberately absent from the index.
        write_history_source(&store, "prd-beta", "PRD-001");
        let error = store
            .get_change_log(&guard, Some("PRD-001"), None, 10)
            .await
            .unwrap_err();
        assert!(
            error
                .downcast_ref::<crate::artifact::canonical_key::ResolveError>()
                .is_some()
        );
        std::fs::remove_file(store.workspace.join("prds/prd-beta.md")).unwrap();
        std::fs::write(store.workspace.join("prds/broken.md"), b"---\nid: [\n---\n").unwrap();
        assert!(
            store
                .get_change_log(&guard, Some("prd-alpha"), None, 10)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn history_refuses_deleted_key_with_only_unkeyed_history() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        crate::db::auxiliary::change_log_append(
            store.change_log.as_ref().unwrap(),
            &ChangeLogEntry::new("PRD-001", "legacy", "cli"),
        )
        .await
        .unwrap();
        let error = store
            .get_change_log(&guard, Some("prd-deleted"), Some("other"), 1)
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("history identity is indeterminate")
        );
    }

    /// The audit trail keeps the event's own description: a document named by
    /// its canonical key is recorded under the display id a person reads, and
    /// the entry is found through either route.
    #[tokio::test]
    async fn the_journal_records_the_display_id_and_is_found_through_either_route() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        store
            .create_artifact(
                &guard,
                &NewArtifact {
                    canonical_key: "prd-auth-system".to_string(),
                    id: "PRD-001".to_string(),
                    kind: "prd".to_string(),
                    status: "draft".to_string(),
                    title: "Auth".to_string(),
                    body: "body".to_string(),
                    depth: "standard".to_string(),
                    author: None,
                    parent_epic: None,
                    valid_until: None,
                    tags: Vec::new(),
                },
            )
            .await
            .unwrap();
        write_history_source(&store, "prd-auth-system", "PRD-001");

        store
            .log_change(
                &guard,
                &ChangeLogEntry::new("prd-auth-system", "create", "cli"),
            )
            .await
            .unwrap();

        let by_key = store
            .get_change_log(&guard, Some("prd-auth-system"), None, 10)
            .await
            .unwrap();
        assert_eq!(
            by_key.len(),
            1,
            "the entry is found through the canonical key"
        );
        assert_eq!(
            by_key[0].artifact_id, "PRD-001",
            "the row keeps the display id a person reads, not the key"
        );

        let by_display = store
            .get_change_log(&guard, Some("PRD-001"), None, 10)
            .await
            .unwrap();
        assert_eq!(
            by_display.len(),
            1,
            "the entry is found through the display id too"
        );
        assert_eq!(by_display[0].artifact_id, "PRD-001");
    }

    /// The row carries its canonical key, and the row is found by that key
    /// as well as by its display alias.
    #[tokio::test]
    async fn a_row_is_addressed_by_its_canonical_key() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        store
            .create_artifact(
                &guard,
                &NewArtifact {
                    canonical_key: "prd-auth-system".to_string(),
                    id: "PRD-001".to_string(),
                    kind: "prd".to_string(),
                    status: "draft".to_string(),
                    title: "Auth".to_string(),
                    body: "body".to_string(),
                    depth: "standard".to_string(),
                    author: None,
                    parent_epic: None,
                    valid_until: None,
                    tags: Vec::new(),
                },
            )
            .await
            .unwrap();

        let listed = store.list_records(&guard, None).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(
            listed[0].canonical_key, "prd-auth-system",
            "the row must carry the canonical key"
        );
        assert_eq!(
            listed[0].id, "PRD-001",
            "the public id stays the display id"
        );

        let by_key = store.get_record(&guard, "prd-auth-system").await.unwrap();
        let by_alias = store.get_record(&guard, "PRD-001").await.unwrap();
        assert!(by_key.is_some(), "the key must address the row");
        assert!(by_alias.is_some(), "the alias must address the row");
    }

    /// A relation row stores the canonical keys of its endpoints — the
    /// display ids never reach the table.
    #[tokio::test]
    async fn a_relation_row_holds_canonical_keys() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        for (key, id) in [
            ("prd-auth-system", "PRD-001"),
            ("rfc-wire-format", "RFC-001"),
        ] {
            store
                .create_artifact(
                    &guard,
                    &NewArtifact {
                        canonical_key: key.to_string(),
                        id: id.to_string(),
                        kind: "prd".to_string(),
                        status: "draft".to_string(),
                        title: id.to_string(),
                        body: "body".to_string(),
                        depth: "standard".to_string(),
                        author: None,
                        parent_epic: None,
                        valid_until: None,
                        tags: Vec::new(),
                    },
                )
                .await
                .unwrap();
        }

        // The caller may hold the display aliases; the row must not.
        store
            .add_relation(&guard, "PRD-001", "RFC-001", "informs")
            .await
            .unwrap();

        let all = store.get_all_relations(&guard).await.unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].0, "prd-auth-system", "the source must be the key");
        assert_eq!(all[0].1, "rfc-wire-format", "the target must be the key");

        // And the edge is found by the key, not by the display id.
        let outgoing = store
            .get_relations(&guard, "prd-auth-system")
            .await
            .unwrap();
        assert_eq!(outgoing.len(), 1);
        assert_eq!(outgoing[0].0, "rfc-wire-format");
    }

    /// A canonical key is taken: two documents may share a display alias,
    /// none may share a key.
    #[tokio::test]
    async fn a_duplicate_canonical_key_is_refused() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        let artifact = NewArtifact {
            canonical_key: "prd-auth-system".to_string(),
            id: "PRD-001".to_string(),
            kind: "prd".to_string(),
            status: "draft".to_string(),
            title: "Auth".to_string(),
            body: "body".to_string(),
            depth: "standard".to_string(),
            author: None,
            parent_epic: None,
            valid_until: None,
            tags: Vec::new(),
        };
        store.create_artifact(&guard, &artifact).await.unwrap();

        let second = NewArtifact {
            id: "PRD-002".to_string(),
            ..artifact
        };
        let error = store
            .create_artifact(&guard, &second)
            .await
            .expect_err("a taken canonical key must be refused");
        assert!(
            error.to_string().contains("already exists"),
            "the refusal must say the artifact exists, got {error}"
        );
        assert_eq!(
            store.list_records(&guard, None).await.unwrap().len(),
            1,
            "the refused insert must not have added a row"
        );
    }
    /// Distinct canonical identities that share a display alias remain
    /// isolated through resolution, relation storage, and content search.
    #[tokio::test]
    async fn shared_display_alias_does_not_mix_indexed_documents() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        let mut first = artifact_with_slug("PRD-001", "prd-first");
        first.title = "First identity".to_string();
        first.body.push_str("\nUniqueFirstTerm");
        let mut second = artifact_with_slug("PRD-001", "prd-second");
        second.title = "Second identity".to_string();
        second.body.push_str("\nUniqueSecondTerm");

        store.create_artifact(&guard, &first).await.unwrap();
        store.create_artifact(&guard, &second).await.unwrap();
        store
            .add_relation(&guard, "prd-first", "prd-second", "informs")
            .await
            .unwrap();

        let first_record = store
            .get_record(&guard, "prd-first")
            .await
            .unwrap()
            .unwrap();
        let second_record = store
            .get_record(&guard, "prd-second")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (
                first_record.id.as_str(),
                first_record.canonical_key.as_str()
            ),
            ("PRD-001", "prd-first")
        );
        assert_eq!(
            (
                second_record.id.as_str(),
                second_record.canonical_key.as_str()
            ),
            ("PRD-001", "prd-second")
        );
        assert!(first_record.body.contains("UniqueFirstTerm"));
        assert!(second_record.body.contains("UniqueSecondTerm"));

        let alias_error = store
            .resolve_canonical_key(&guard, "PRD-001")
            .await
            .unwrap_err();
        assert!(matches!(
            alias_error.downcast_ref::<crate::artifact::canonical_key::ResolveError>(),
            Some(crate::artifact::canonical_key::ResolveError::Ambiguous { .. })
        ));
        let first_hits = store
            .search_body(&guard, "UniqueFirstTerm", None)
            .await
            .unwrap();
        let second_hits = store
            .search_body(&guard, "UniqueSecondTerm", None)
            .await
            .unwrap();
        assert_eq!(
            first_hits
                .iter()
                .map(|record| record.canonical_key.as_str())
                .collect::<Vec<_>>(),
            vec!["prd-first"]
        );
        assert_eq!(
            second_hits
                .iter()
                .map(|record| record.canonical_key.as_str())
                .collect::<Vec<_>>(),
            vec!["prd-second"]
        );
        assert_eq!(
            store.get_relations(&guard, "prd-first").await.unwrap(),
            vec![("prd-second".to_string(), "informs".to_string())]
        );
        assert!(
            store
                .get_relations(&guard, "prd-second")
                .await
                .unwrap()
                .is_empty()
        );
        store
            .log_change(
                &guard,
                &ChangeLogEntry::new("PRD-001", "first-update", "test")
                    .with_canonical_key("prd-first"),
            )
            .await
            .unwrap();
        store
            .log_change(
                &guard,
                &ChangeLogEntry::new("PRD-001", "second-update", "test")
                    .with_canonical_key("prd-second"),
            )
            .await
            .unwrap();
        let first_history = store
            .get_change_log(&guard, Some("prd-first"), None, 10)
            .await
            .unwrap();
        let second_history = store
            .get_change_log(&guard, Some("prd-second"), None, 10)
            .await
            .unwrap();
        assert_eq!(first_history.len(), 1);
        assert_eq!(first_history[0].canonical_key.as_deref(), Some("prd-first"));
        assert_eq!(first_history[0].action, "first-update");
        assert_eq!(second_history.len(), 1);
        assert_eq!(
            second_history[0].canonical_key.as_deref(),
            Some("prd-second")
        );
        assert_eq!(second_history[0].action, "second-update");
    }

    /// The two resolvers must agree. A selector that names one document
    /// produces that document's key from `resolve_canonical_key` and its
    /// display id from `resolve_id`; a selector that names none produces
    /// nothing from either. Two selection rule sets would let them disagree
    /// about which document a selector names.
    #[tokio::test]
    async fn resolve_id_and_resolve_canonical_key_agree() {
        let tmp = TempDir::new().unwrap();
        let (store, guard) = make_store(&tmp).await;
        store
            .create_artifact(
                &guard,
                &NewArtifact {
                    canonical_key: "prd-auth-system".to_string(),
                    id: "PRD-001".to_string(),
                    kind: "prd".to_string(),
                    status: "draft".to_string(),
                    title: "Auth".to_string(),
                    body: "body".to_string(),
                    depth: "standard".to_string(),
                    author: None,
                    parent_epic: None,
                    valid_until: None,
                    tags: Vec::new(),
                },
            )
            .await
            .unwrap();

        for selector in ["prd-auth-system", "PRD-001", "  PRD-001  ", "prd-1"] {
            let key = store.resolve_canonical_key(&guard, selector).await.unwrap();
            let id = store.resolve_id(&guard, selector).await.unwrap();
            match (key, id) {
                (Some(key), Some(id)) => {
                    assert_eq!(id, "PRD-001", "the display id must come back");
                    let row = store
                        .get_record(&guard, &key)
                        .await
                        .unwrap()
                        .expect("the key must address the row");
                    assert_eq!(
                        row.id, id,
                        "both resolvers must name the same document for '{selector}'"
                    );
                }
                (None, None) => {}
                (key, id) => {
                    panic!("the two resolvers disagree about '{selector}': key={key:?} id={id:?}")
                }
            }
        }

        // A selector that names nothing resolves to nothing in both.
        assert_eq!(
            store
                .resolve_canonical_key(&guard, "PRD-404")
                .await
                .unwrap(),
            None
        );
        assert_eq!(store.resolve_id(&guard, "PRD-404").await.unwrap(), None);
    }

    /// The frontmatter the store reconstructs carries the canonical key in
    /// the `slug` field next to the display id in `id` — the same terms the
    /// frontmatter reader and the document writers use. A round trip through
    /// the frontmatter must not rewrite the key.
    #[test]
    fn the_frontmatter_map_carries_the_key_in_the_slug_field() {
        let record = ArtifactRecord {
            canonical_key: "prd-auth-system".to_string(),
            id: "PRD-001".to_string(),
            kind: "prd".to_string(),
            status: "draft".to_string(),
            title: "Auth".to_string(),
            body: "body".to_string(),
            depth: "standard".to_string(),
            author: None,
            parent_epic: None,
            r_eff_score: 0.0,
            valid_until: None,
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
            tags: Vec::new(),
            body_hash: None,
            embedding: None,
        };

        let map = record.frontmatter_map();
        assert_eq!(
            map.get("id").unwrap(),
            &serde_yaml::Value::String("PRD-001".to_string()),
            "the public id stays the display id"
        );
        assert_eq!(
            map.get("slug").unwrap(),
            &serde_yaml::Value::String("prd-auth-system".to_string()),
            "the canonical key travels in the slug field"
        );

        // The round trip: the map renders to Markdown, and the reader hands
        // the same key back.
        let rendered =
            crate::artifact::frontmatter::render_frontmatter(&map, &record.body).unwrap();
        let (parsed, _body) = crate::artifact::frontmatter::parse_frontmatter(&rendered).unwrap();
        assert_eq!(
            crate::artifact::frontmatter::slug_from_frontmatter(&parsed),
            Some("prd-auth-system"),
            "a round trip through the frontmatter must not rewrite the key"
        );
        assert_eq!(
            crate::artifact::canonical_key::canonical_key_from_document("PRD-001", &rendered),
            "prd-auth-system",
            "the document's own key rule must read back the same key"
        );
    }
}
