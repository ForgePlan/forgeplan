//! Selection of a canonical census against the same opened source root.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::path::{Component, Path};
use std::sync::Arc;
use std::time::Instant;

use super::capture::{CanonicalSourceCapture, CaptureBudget};
use super::lance_tables::{ConfinedReadTables, open_table_at_version_confined};
use super::manifest::{BootstrapState, CurrentDescriptor, GenerationManifest, ProtocolMarker};
use super::read_backend::{ConfinedReadBackend, ReadStage};
use super::source_root::{DirRead, DirReadFile, OpenedSourceRoot, PhysicalIdentity};
use super::{ConstellationError, storage};

fn unavailable(detail: impl Into<String>) -> ConstellationError {
    ConstellationError::IndexGenerationUnavailable {
        detail: detail.into(),
    }
}
/// Reserve most of the caller's remaining selection window for canonical
/// guards and cap only the derived-section work.
fn ordinary_section_deadline(source_deadline: Instant, allowance: std::time::Duration) -> Instant {
    let now = Instant::now();
    let remaining = source_deadline.saturating_duration_since(now);
    let reserved = std::time::Duration::from_millis(250).min(remaining / 2);
    now + allowance.min(remaining.saturating_sub(reserved))
}
fn check_derived_section_deadline(
    deadline: Option<Instant>,
    stage: &ReadStage,
) -> Result<(), ConstellationError> {
    if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
        return Err(ConstellationError::SourceDeadline {
            stage: "derived_sections",
            elapsed_ms: stage.elapsed_ms(),
        });
    }
    Ok(())
}
fn verify_bodies_are_fully_covered_with_check<F>(
    artifacts: &[Arc<super::capture::ParsedArtifact>],
    sections: &[super::capture::CapturedSection],
    check: &F,
) -> Result<(), ConstellationError>
where
    F: Fn() -> Result<(), ConstellationError>,
{
    let mut by_parent: BTreeMap<&str, Vec<&super::capture::CapturedSection>> = BTreeMap::new();
    for section in sections {
        check()?;
        by_parent
            .entry(section.parent_key.as_str())
            .or_default()
            .push(section);
    }
    for artifact in artifacts {
        check()?;
        let mut rows = by_parent
            .remove(artifact.canonical_key.as_str())
            .unwrap_or_default();
        rows.sort_unstable_by_key(|row| row.ordinal);
        let mut cursor = 0usize;
        for row in rows {
            check()?;
            if row.byte_start != cursor {
                return Err(ConstellationError::Io {
                    detail: format!(
                        "section {} starts at body byte {} but the previous window ended at {cursor}; \
                         the windows do not tile the body",
                        row.canonical_key, row.byte_start
                    ),
                });
            }
            let slice = artifact
                .body
                .get(row.byte_start..row.byte_end)
                .ok_or_else(|| ConstellationError::Io {
                    detail: format!(
                        "section {} claims body bytes {}..{}, which are not a UTF-8 boundary of the \
                         captured body",
                        row.canonical_key, row.byte_start, row.byte_end
                    ),
                })?;
            if slice != &*row.content {
                return Err(ConstellationError::Io {
                    detail: format!(
                        "section {} stores text that is not the body slice it claims",
                        row.canonical_key
                    ),
                });
            }
            cursor = row.byte_end;
        }
        if cursor != artifact.body.len() {
            return Err(ConstellationError::Io {
                detail: format!(
                    "the section windows of `{}` cover {cursor} of the body's {} bytes and do not \
                     reproduce it exactly; a tail would be unsearchable",
                    artifact.canonical_key,
                    artifact.body.len()
                ),
            });
        }
    }
    check()?;
    if !by_parent.is_empty() {
        return Err(ConstellationError::Io {
            detail: "section rows name a parent absent from the captured artifacts".into(),
        });
    }
    Ok(())
}
fn emit_read_timing(stage: &'static str, started: Instant, count: usize) {
    if std::env::var_os("FORGEPLAN_RECONCILE_TIMING").is_some_and(|value| value == "1") {
        eprintln!(
            "forgeplan_reconcile_read_stage_v1 stage={stage} elapsed_ns={} count={count}",
            started.elapsed().as_nanos()
        );
    }
}

/// A stage-guard timeout is distinct from observed source movement. The
/// diagnostic retains the bounded stage and actual selection elapsed time.
fn stage_error(
    error: std::io::Error,
    context: &'static str,
    stage: &ReadStage,
) -> ConstellationError {
    if error.kind() == std::io::ErrorKind::TimedOut {
        ConstellationError::SourceDeadline {
            stage: context,
            elapsed_ms: stage.elapsed_ms(),
        }
    } else {
        unavailable(format!("{context}: {error}"))
    }
}

fn arrow_text(column: &arrow_array::ArrayRef, row: usize) -> Option<&str> {
    column
        .as_any()
        .downcast_ref::<arrow_array::StringArray>()
        .map(|values| values.value(row))
        .or_else(|| {
            column
                .as_any()
                .downcast_ref::<arrow_array::LargeStringArray>()
                .map(|values| values.value(row))
        })
}

/// Owns the exact locked manifest and the table readers opened under its root.
struct ManagedBasis {
    _pin: DirReadFile,
    descriptor: CurrentDescriptor,
    manifest: Arc<GenerationManifest>,
    _backend: Arc<ConfinedReadBackend>,
    tables: ConfinedReadTables,
}

struct VerifiedPinIdentity {
    descriptor: CurrentDescriptor,
    marker: Option<ProtocolMarker>,
    index: PhysicalIdentity,
}

/// One verified observation. It contains no write or maintenance capability.
pub struct SelectedSourceBasis {
    root: OpenedSourceRoot,
    census: Arc<CanonicalSourceCapture>,
    managed: Option<ManagedBasis>,
    pin_identity: Option<VerifiedPinIdentity>,
    matches_published: bool,
    maintenance_pending: bool,
    config_error: Option<ConstellationError>,
}

impl std::fmt::Debug for SelectedSourceBasis {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SelectedSourceBasis")
            .field("census", &self.census)
            .field("persisted", &self.matches_published)
            .field("maintenance_pending", &self.maintenance_pending)
            .field("config_error", &self.config_error)
            .finish_non_exhaustive()
    }
}

impl SelectedSourceBasis {
    /// The exact two-pass canonical census used for this selection.
    pub fn census(&self) -> &CanonicalSourceCapture {
        &self.census
    }
    /// The held source capability; it grants no maintenance authority.
    pub fn root(&self) -> &OpenedSourceRoot {
        &self.root
    }
    /// Whether the census matches the verified published generation.
    pub fn is_persisted(&self) -> bool {
        self.matches_published
    }
    /// Whether ordinary reads returned canonical data before derived maintenance completed.
    pub fn is_maintenance_pending(&self) -> bool {
        self.maintenance_pending
    }
    /// Downgrade this verified basis to a canonical-only read.
    ///
    /// The published tables and manifest are dropped so callers cannot treat
    /// old derived state as current or use this basis to schedule a refresh.
    pub(crate) fn into_pending_read(mut self) -> Self {
        self.managed = None;
        self.matches_published = false;
        self.maintenance_pending = true;
        self
    }
    /// Full-decode diagnostic from the same captured bytes, if any.
    pub fn config_error(&self) -> Option<&ConstellationError> {
        self.config_error.as_ref()
    }
    /// Project complete captured documents for coverage analysis.
    /// Derived scores and embeddings are not part of this projection.
    pub fn coverage_records(
        &self,
    ) -> Result<Vec<crate::db::store::ArtifactRecord>, ConstellationError> {
        if !self.census.is_complete() {
            return Err(ConstellationError::SourceUnavailable {
                detail: "coverage requires a complete canonical census".into(),
            });
        }
        let mut records: Vec<_> = self
            .census
            .artifacts()
            .iter()
            .map(|artifact| super::workspace_read::record_from_canonical(artifact))
            .collect();
        records.sort_by(|a, b| {
            a.id.cmp(&b.id)
                .then_with(|| a.canonical_key.cmp(&b.canonical_key))
        });
        Ok(records)
    }
    pub fn descriptor(&self) -> Option<&CurrentDescriptor> {
        self.managed.as_ref().map(|managed| &managed.descriptor)
    }
    pub(super) fn recheck_index_directory_identity_at(
        &self,
        deadline: Instant,
    ) -> Result<(), ConstellationError> {
        let expected = self.pin_identity.as_ref().ok_or_else(|| {
            unavailable("pending revalidation has no previously verified pin identity")
        })?;
        let stage = ReadStage::new(deadline);
        let index = open_dir(self.root.dir(), OsStr::new("lance"), &stage)?.ok_or_else(|| {
            unavailable("index directory disappeared before pending revalidation")
        })?;
        if index.identity().map_err(|error| {
            unavailable(format!("cannot identify opened index directory: {error}"))
        })? != expected.index
        {
            return Err(unavailable(
                "index directory changed before pending revalidation",
            ));
        }
        let named_index =
            open_dir(self.root.dir(), OsStr::new("lance"), &stage)?.ok_or_else(|| {
                unavailable("index directory disappeared before pending revalidation")
            })?;
        if named_index.identity().map_err(|error| {
            unavailable(format!("cannot identify named index directory: {error}"))
        })? != expected.index
        {
            return Err(unavailable(
                "index directory changed before pending revalidation",
            ));
        }
        stage
            .check()
            .map_err(|error| stage_error(error, "pending_pin_entry", &stage))
    }

    pub(super) fn has_same_index_directory_identity(&self, other: &Self) -> bool {
        self.pin_identity
            .as_ref()
            .zip(other.pin_identity.as_ref())
            .is_some_and(|(left, right)| left.index == right.index)
    }

    pub(super) fn recheck_verified_pin_identity_at(
        &self,
        deadline: Instant,
    ) -> Result<(), ConstellationError> {
        let expected = self.pin_identity.as_ref().ok_or_else(|| {
            unavailable("pending revalidation has no previously verified pin identity")
        })?;
        let stage = ReadStage::new(deadline);
        let index = open_dir(self.root.dir(), OsStr::new("lance"), &stage)?
            .ok_or_else(|| unavailable("index directory disappeared after canonical census"))?;
        if read_current(&index, &stage)?.as_ref() != Some(&expected.descriptor)
            || read_marker(&index, &stage)? != expected.marker
        {
            return Err(unavailable(
                "CURRENT or PROTOCOL changed after the final canonical census",
            ));
        }
        let current_index_identity = index.identity().map_err(|error| {
            unavailable(format!("cannot identify pinned index directory: {error}"))
        })?;
        if current_index_identity != expected.index {
            return Err(unavailable(
                "index directory changed after the final canonical census",
            ));
        }
        let named_index = open_dir(self.root.dir(), OsStr::new("lance"), &stage)?
            .ok_or_else(|| unavailable("index directory disappeared after canonical census"))?;
        if named_index.identity().map_err(|error| {
            unavailable(format!("cannot identify named index directory: {error}"))
        })? != expected.index
        {
            return Err(unavailable(
                "named index directory changed after canonical census",
            ));
        }
        stage
            .check()
            .map_err(|error| stage_error(error, "pending_pin_recheck", &stage))
    }

    pub fn manifest(&self) -> Option<&GenerationManifest> {
        self.managed
            .as_ref()
            .map(|managed| managed.manifest.as_ref())
    }

    /// The published basis an ordinary local read may refresh. An unmanaged
    /// workspace, incomplete census or invalid config must not gain an index.
    pub fn stale_managed_manifest(&self) -> Option<&GenerationManifest> {
        if self.maintenance_pending
            || self.is_persisted()
            || !self.census().is_complete()
            || self.config_error().is_some()
        {
            return None;
        }
        self.manifest()
    }

    /// Attach an acknowledged publication to these exact canonical bytes.
    /// Reuse the held root and census; a competing publication or a different
    /// capture under the writer's lock cannot stand in for this selection.
    pub async fn repin_after_maintenance(
        &self,
        published: &CurrentDescriptor,
        deadline: Instant,
    ) -> Result<Self, ConstellationError> {
        let selected =
            revalidate_ordinary_basis_at(&self.root, self.census.clone(), published, deadline)
                .await?;
        if selected.is_maintenance_pending() {
            return Ok(selected);
        }
        if !selected.is_persisted() || selected.descriptor() != Some(published) {
            return Err(unavailable(
                "acknowledged publication no longer matches the canonical read",
            ));
        }
        Ok(selected)
    }

    /// Fetch states for a bounded set of keys from this basis's retained table.
    /// Moved and unpublished censuses do not claim a published row state.
    pub async fn semantic_states(
        &self,
        keys: &[&str],
        deadline: std::time::Instant,
    ) -> Result<BTreeMap<String, super::jobs::SemanticState>, ConstellationError> {
        use arrow_array::Array;
        if std::time::Instant::now() >= deadline {
            return Err(unavailable("semantic metadata deadline expired"));
        }
        if keys.len() > self.census.artifacts().len() {
            return Err(unavailable(
                "semantic metadata request exceeds captured source count",
            ));
        }
        if !self.is_persisted() || keys.is_empty() {
            return Ok(BTreeMap::new());
        }
        let manifest = self
            .manifest()
            .ok_or_else(|| unavailable("persisted basis has no manifest"))?;
        let requested: std::collections::BTreeSet<&str> = keys.iter().copied().collect();
        let mut predicates = Vec::with_capacity(requested.len());
        let mut expected = std::collections::BTreeSet::new();
        for entry in &manifest.source_entries {
            if requested.contains(entry.canonical_key.as_str()) {
                expected.insert(entry.canonical_key.as_str());
                predicates.push(format!(
                    "(canonical_key = {} AND incarnation = {} AND row_revision = {})",
                    super::publisher::escape_predicate_literal(&entry.canonical_key),
                    entry.incarnation,
                    entry.row_revision
                ));
            }
        }
        if predicates.is_empty() {
            return Ok(BTreeMap::new());
        }
        let tables = self
            .tables()
            .ok_or_else(|| unavailable("persisted basis has no confined tables"))?;
        let predicate = predicates.join(" OR ");
        let columns = ["canonical_key", "semantic_state"];
        let query = tables.artifacts.query_selected_where(&predicate, &columns);
        let batches = tokio::time::timeout_at(deadline.into(), query)
            .await
            .map_err(|_| unavailable("semantic metadata deadline expired"))??;
        let mut states = BTreeMap::new();
        for batch in batches {
            let key_column = batch
                .column_by_name("canonical_key")
                .ok_or_else(|| unavailable("artifact table has no canonical key"))?;
            let state_column = batch
                .column_by_name("semantic_state")
                .ok_or_else(|| unavailable("artifact table has no semantic state"))?;
            for row in 0..batch.num_rows() {
                if std::time::Instant::now() >= deadline {
                    return Err(unavailable("semantic metadata deadline expired"));
                }
                if key_column.is_null(row) || state_column.is_null(row) {
                    return Err(unavailable("artifact semantic binding is null"));
                }
                let key = arrow_text(key_column, row)
                    .ok_or_else(|| unavailable("artifact key has an invalid type"))?;
                let value = arrow_text(state_column, row)
                    .ok_or_else(|| unavailable("artifact semantic state has an invalid type"))?;
                let state = match value {
                    "ready" => super::jobs::SemanticState::Ready,
                    "pending" => super::jobs::SemanticState::Pending,
                    "failed" => super::jobs::SemanticState::Failed,
                    "unavailable" => super::jobs::SemanticState::Unavailable,
                    _ => return Err(unavailable("artifact semantic state is invalid")),
                };
                if !expected.contains(key) || states.insert(key.to_owned(), state).is_some() {
                    return Err(unavailable(
                        "artifact semantic state is unexpected or duplicated",
                    ));
                }
            }
        }
        if states.len() != expected.len() {
            return Err(unavailable("published artifact semantic row is absent"));
        }
        Ok(states)
    }
    pub(crate) fn tables(&self) -> Option<&ConfinedReadTables> {
        if self.config_error.is_some() {
            None
        } else {
            self.managed.as_ref().map(|managed| &managed.tables)
        }
    }
}

fn read_open_file(file: &DirReadFile, stage: &ReadStage) -> Result<Vec<u8>, ConstellationError> {
    stage
        .check()
        .map_err(|error| stage_error(error, "source_selection", stage))?;
    let length = file
        .metadata()
        .map_err(|error| unavailable(format!("cannot stat index metadata: {error}")))?
        .len;
    stage
        .check()
        .map_err(|error| stage_error(error, "source_selection", stage))?;
    let mut result = Vec::new();
    let mut offset = 0u64;
    let mut chunk = [0u8; 64 * 1024];
    while offset < length {
        stage
            .check()
            .map_err(|error| stage_error(error, "source_selection", stage))?;
        let amount = (length - offset).min(chunk.len() as u64) as usize;
        let count = file
            .read_at(offset, &mut chunk[..amount])
            .map_err(|error| unavailable(format!("cannot read index metadata: {error}")))?;
        stage
            .check()
            .map_err(|error| stage_error(error, "source_selection", stage))?;
        if count == 0 {
            return Err(unavailable("index metadata shortened while reading"));
        }
        result
            .try_reserve(count)
            .map_err(|error| unavailable(format!("cannot allocate index metadata: {error}")))?;
        result.extend_from_slice(&chunk[..count]);
        offset += count as u64;
    }
    if file
        .metadata()
        .map_err(|error| unavailable(format!("cannot restat index metadata: {error}")))?
        .len
        != length
    {
        return Err(unavailable("index metadata changed while reading"));
    }
    Ok(result)
}

fn open_file(
    dir: &DirRead,
    name: &OsStr,
    stage: &ReadStage,
) -> Result<Option<DirReadFile>, ConstellationError> {
    dir.open_file_checked(name, &|| stage.check())
        .map_err(|error| stage_error(error, "index_metadata_open", stage))
}

fn open_dir(
    dir: &DirRead,
    name: &OsStr,
    stage: &ReadStage,
) -> Result<Option<DirRead>, ConstellationError> {
    dir.open_dir_checked(name, &|| stage.check())
        .map_err(|error| stage_error(error, "index_directory_open", stage))
}

fn read_optional(
    dir: &DirRead,
    name: &str,
    stage: &ReadStage,
) -> Result<Option<Vec<u8>>, ConstellationError> {
    open_file(dir, OsStr::new(name), stage)?
        .map(|file| read_open_file(&file, stage))
        .transpose()
}

fn read_marker(
    index: &DirRead,
    stage: &ReadStage,
) -> Result<Option<ProtocolMarker>, ConstellationError> {
    let Some(dir) = open_dir(index, OsStr::new("constellation"), stage)? else {
        return Ok(None);
    };
    let Some(bytes) = read_optional(&dir, "PROTOCOL.json", stage)? else {
        return Ok(None);
    };
    let marker: ProtocolMarker = serde_json::from_slice(&bytes).map_err(|error| {
        ConstellationError::IndexProtocolMismatch {
            detail: format!("PROTOCOL.json does not parse: {error}"),
        }
    })?;
    marker.validate()?;
    Ok(Some(marker))
}

fn read_current(
    index: &DirRead,
    stage: &ReadStage,
) -> Result<Option<CurrentDescriptor>, ConstellationError> {
    let Some(bytes) = read_optional(index, "CURRENT.json", stage)? else {
        return Ok(None);
    };
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|error| unavailable(format!("CURRENT.json does not parse: {error}")))
}

fn has_managed_state(index: &DirRead, stage: &ReadStage) -> Result<bool, ConstellationError> {
    let mut entries = index
        .entries_checked(&|| stage.check())
        .map_err(|error| stage_error(error, "index_enumeration", stage))?;
    while let Some(name) = entries.next_checked(&|| stage.check()) {
        let name = name.map_err(|error| stage_error(error, "index_enumeration", stage))?;
        let name = name.to_string_lossy();
        if name == "CURRENT.json"
            || name.ends_with(".legacy-backup")
            || name.ends_with(".legacy-backup.lance")
            || name.strip_suffix(".lance").is_some_and(|name| {
                name == super::manifest::TABLE_SECTIONS_V1
                    || storage::ACTIVE_TABLES
                        .iter()
                        .any(|(_, table)| *table == name)
            })
        {
            return Ok(true);
        }
    }
    if let Some(generations) = open_dir(index, OsStr::new(storage::GENERATIONS_DIR), stage)? {
        let mut entries = generations
            .entries_checked(&|| stage.check())
            .map_err(|error| stage_error(error, "generation_enumeration", stage))?;
        while let Some(name) = entries.next_checked(&|| stage.check()) {
            let name = name.map_err(|error| stage_error(error, "generation_enumeration", stage))?;
            if Path::new(&name)
                .extension()
                .is_some_and(|extension| extension == "json")
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn pin_manifest(
    index: &DirRead,
    descriptor: &CurrentDescriptor,
    stage: &ReadStage,
    allow_diagnostic: bool,
) -> Result<(DirReadFile, GenerationManifest), ConstellationError> {
    let relative = Path::new(&descriptor.manifest_path);
    let mut components = relative.components().peekable();
    let mut parent = index
        .try_clone()
        .map_err(|error| unavailable(format!("cannot clone index capability: {error}")))?;
    let name = loop {
        let part = components
            .next()
            .ok_or_else(|| unavailable("empty manifest path"))?;
        let Component::Normal(part) = part else {
            return Err(unavailable(
                "manifest path is not relative and component confined",
            ));
        };
        if components.peek().is_none() {
            break part;
        }
        parent = open_dir(&parent, part, stage)?
            .ok_or_else(|| unavailable("manifest directory is absent"))?;
    };
    let file = open_file(&parent, name, stage)?.ok_or_else(|| unavailable("manifest is absent"))?;
    stage
        .check()
        .map_err(|error| stage_error(error, "manifest_pin", stage))?;
    file.try_lock_shared()
        .map_err(|error| unavailable(format!("cannot lock manifest: {error}")))?;
    let bytes = read_open_file(&file, stage)?;
    if super::sha256_hex(&bytes) != descriptor.manifest_sha256 {
        return Err(unavailable("manifest checksum does not match CURRENT"));
    }
    let manifest: GenerationManifest = serde_json::from_slice(&bytes)
        .map_err(|error| unavailable(format!("manifest does not parse: {error}")))?;
    let named = open_file(&parent, name, stage)?
        .ok_or_else(|| unavailable("manifest disappeared after locking"))?;
    if file
        .identity()
        .map_err(|error| unavailable(format!("cannot identify manifest: {error}")))?
        != named
            .identity()
            .map_err(|error| unavailable(format!("cannot identify named manifest: {error}")))?
    {
        return Err(unavailable("manifest was replaced after locking"));
    }
    if descriptor.format_version != super::FORMAT_VERSION
        || manifest.generation_id != descriptor.generation_id
        || manifest.index_epoch != descriptor.index_epoch
        || manifest.checkout_id != descriptor.checkout_id
        || manifest.source_set_digest != descriptor.source_set_digest
        || manifest.config_digest != descriptor.config_digest
    {
        return Err(unavailable("manifest identity disagrees with CURRENT"));
    }
    manifest
        .validate_for_publication()
        .map_err(|error| unavailable(format!("invalid published manifest: {error}")))?;
    if !allow_diagnostic {
        manifest.require_addressable()?;
    }
    manifest.validate_section_membership()?;
    Ok((file, manifest))
}

pub(crate) fn full_prefix(census: &CanonicalSourceCapture) -> Result<usize, ConstellationError> {
    match census.config_bytes() {
        None => Ok(super::jobs::DEFAULT_BODY_PREFIX_CHARS),
        Some(bytes) => {
            let config = crate::workspace::init::decode_config(bytes).map_err(|error| {
                ConstellationError::SourceUnavailable {
                    detail: format!(
                        "invalid full config {}: {error}",
                        census.workspace().join("config.yaml").display()
                    ),
                }
            })?;
            Ok(config
                .embedding
                .map_or(super::jobs::DEFAULT_BODY_PREFIX_CHARS, |embedding| {
                    embedding.chunk_size
                }))
        }
    }
}

/// Decode the complete configuration from this capture, without reopening it.
/// A missing file remains an error, as with `workspace::load_config`.
pub fn decode_captured_config(
    census: &CanonicalSourceCapture,
) -> anyhow::Result<crate::config::Config> {
    let bytes = census
        .config_bytes()
        .ok_or_else(|| anyhow::anyhow!("workspace config is missing"))?;
    crate::workspace::init::decode_config(bytes)
}

async fn verify_physical(
    index_path: &Path,
    marker: &ProtocolMarker,
    descriptor: &CurrentDescriptor,
    manifest: &GenerationManifest,
    tables: &ConfinedReadTables,
    stage: &ReadStage,
) -> Result<super::publisher::VerifiedPinnedRows, ConstellationError> {
    for (role, table, version) in [
        (
            "artifacts",
            &tables.artifacts,
            descriptor.effective_artifacts_version(manifest)?,
        ),
        (
            "relations",
            &tables.relations,
            descriptor.effective_relations_version(manifest)?,
        ),
        (
            "sections",
            &tables.sections,
            descriptor.effective_sections_version(manifest)?,
        ),
    ] {
        if table.version().await? != version
            || table.schema().await?.fields()
                != super::lance_tables::schema_for_role(role)?.fields()
        {
            return Err(unavailable(format!(
                "{role} pin has the wrong version or schema"
            )));
        }
    }
    let expected: BTreeMap<String, String> = manifest
        .source_entries
        .iter()
        .map(|entry| (entry.canonical_key.clone(), entry.source_digest.clone()))
        .collect();
    if expected.len() != manifest.source_entries.len() {
        return Err(unavailable("manifest has duplicate source keys"));
    }
    let sections = super::publisher::SectionsExpectation {
        version: descriptor.effective_sections_version(manifest)?,
        digests: manifest
            .section_bindings
            .iter()
            .map(|section| {
                (
                    section.section_key.clone(),
                    expected[&section.parent_key].clone(),
                )
            })
            .collect(),
    };
    let expected_edges = tables.relations.count_rows_where("true").await?;
    let check = || {
        stage
            .check()
            .map_err(|error| stage_error(error, "verify_physical", stage))
    };
    let rows = super::publisher::verify_confined_pins_with_rows(
        &super::publisher::VerificationRequest {
            index_root: index_path,
            marker,
            expected_version: descriptor.effective_artifacts_version(manifest)?,
            expected: &expected,
            expected_relations_version: descriptor.effective_relations_version(manifest)?,
            expected_edges,
            expected_capture: None,
            expected_sections: &sections,
        },
        tables,
        manifest,
        &check,
    )
    .await
    .map_err(|error| match error {
        super::publisher::VerifyFailure::Deadline(error) => error,
        other => unavailable(format!("physical pin verification failed: {other}")),
    })?;
    verify_pinned_relation_sources(&rows.relations, &manifest.source_entries, &check)?;
    Ok(rows)
}

fn verify_pinned_relation_sources(
    batches: &[arrow_array::RecordBatch],
    source_entries: &[super::capture::SourceEntry],
    check: &dyn Fn() -> Result<(), ConstellationError>,
) -> Result<(), ConstellationError> {
    use arrow_array::{Array, StringArray, UInt64Array};

    let mut sources = BTreeMap::new();
    for entry in source_entries {
        check()?;
        if sources
            .insert(entry.canonical_key.as_str(), entry)
            .is_some()
        {
            return Err(unavailable("manifest has duplicate source keys"));
        }
    }
    let mut seen_edges = BTreeSet::new();
    for batch in batches {
        check()?;
        let strings = |name: &str| {
            batch
                .column_by_name(name)
                .and_then(|column| column.as_any().downcast_ref::<StringArray>())
                .ok_or_else(|| unavailable(format!("invalid pinned relations column {name}")))
        };
        let integers = |name: &str| {
            batch
                .column_by_name(name)
                .and_then(|column| column.as_any().downcast_ref::<UInt64Array>())
                .ok_or_else(|| unavailable(format!("invalid pinned relations column {name}")))
        };
        let keys = strings("canonical_key")?;
        let targets = strings("target")?;
        let relations = strings("relation")?;
        let digests = strings("source_digest")?;
        let revisions = integers("row_revision")?;
        let incarnations = integers("incarnation")?;
        for row in 0..batch.num_rows() {
            check()?;
            if keys.is_null(row)
                || targets.is_null(row)
                || relations.is_null(row)
                || digests.is_null(row)
                || revisions.is_null(row)
                || incarnations.is_null(row)
            {
                return Err(unavailable("pinned relation has a null source identity"));
            }
            let source = sources
                .get(keys.value(row))
                .ok_or_else(|| unavailable("pinned relation source is absent from its pin"))?;
            if source.source_digest != digests.value(row)
                || source.row_revision != revisions.value(row)
                || source.incarnation != incarnations.value(row)
            {
                return Err(unavailable(
                    "pinned relation source identity differs from its pin",
                ));
            }
            if !seen_edges.insert((keys.value(row), targets.value(row), relations.value(row))) {
                return Err(unavailable("pinned relations contain a duplicate edge"));
            }
            // A missing target remains a valid unresolved edge in this publication.
        }
    }
    Ok(())
}

fn require_section_parents_for_matching_layout(
    source_entries: &[super::capture::SourceEntry],
    bindings: &[super::manifest::SectionBinding],
    config_layout_matches: bool,
    tokenizer_available: bool,
    live_layout_fingerprint: Option<&str>,
    check: &dyn Fn() -> Result<(), ConstellationError>,
) -> Result<(), ConstellationError> {
    let mut entries_by_key = BTreeMap::new();
    for entry in source_entries {
        check()?;
        if entries_by_key
            .insert(entry.canonical_key.as_str(), entry)
            .is_some()
        {
            return Err(unavailable(
                "published source membership contains duplicate keys",
            ));
        }
    }

    let mut bound_parents = BTreeSet::new();
    let mut pinned_layout_fingerprint = None;
    for binding in bindings {
        check()?;
        let entry = entries_by_key
            .get(binding.parent_key.as_str())
            .ok_or_else(|| unavailable("published section parent is missing"))?;
        let fingerprint = binding.layout_fingerprint.as_str();
        if fingerprint.len() != 64 || !fingerprint.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(unavailable(
                "published section binding has an invalid layout fingerprint",
            ));
        }
        if pinned_layout_fingerprint.is_some_and(|pinned| pinned != fingerprint) {
            return Err(unavailable(
                "published section bindings disagree on layout fingerprint",
            ));
        }
        pinned_layout_fingerprint = Some(fingerprint);

        if binding.section_key != format!("{}#s{}", binding.parent_key, binding.ordinal)
            || binding.parent_input_digest != entry.input_digest.as_deref().unwrap_or_default()
            || (config_layout_matches
                && live_layout_fingerprint != Some(binding.layout_fingerprint.as_str()))
        {
            return Err(unavailable(
                "published section binding differs from the canonical read layout",
            ));
        }
        bound_parents.insert(binding.parent_key.as_str());
    }

    if config_layout_matches && !tokenizer_available && !bindings.is_empty() {
        return Err(unavailable(
            "published sections are present for a matching tokenizer-free layout",
        ));
    }
    if config_layout_matches && tokenizer_available {
        for entry in source_entries {
            check()?;
            if !bound_parents.contains(entry.canonical_key.as_str()) {
                return Err(unavailable(format!(
                    "published sections are missing for `{}`",
                    entry.canonical_key
                )));
            }
        }
    }
    check()
}

#[derive(Clone, Copy)]
struct MatchingCapturePolicy<'a> {
    stage: &'a ReadStage,
    source_deadline: Instant,
    section_allowance: Option<std::time::Duration>,
}

async fn verify_matching_capture(
    census: &CanonicalSourceCapture,
    manifest: &GenerationManifest,
    tables: &ConfinedReadTables,
    rows: &super::publisher::VerifiedPinnedRows,
    prefix: usize,
    resolution: &crate::embed::tokenizer::LayoutResolution,
    policy: MatchingCapturePolicy<'_>,
) -> Result<(), ConstellationError> {
    let MatchingCapturePolicy {
        stage,
        source_deadline,
        section_allowance,
    } = policy;
    let check_source = || {
        stage
            .check()
            .map_err(|error| stage_error(error, "matching_capture", stage))
    };
    let mut by_key = BTreeMap::new();
    for entry in &manifest.source_entries {
        check_source()?;
        if by_key.insert(entry.canonical_key.as_str(), entry).is_some() {
            return Err(unavailable(
                "published source membership contains duplicate keys",
            ));
        }
    }
    if by_key.len() != manifest.source_entries.len() || by_key.len() != census.artifacts().len() {
        return Err(unavailable(
            "published source membership differs from capture",
        ));
    }
    let mut artifacts = Vec::with_capacity(census.artifacts().len());
    for canonical in census.artifacts() {
        stage
            .check()
            .map_err(|error| stage_error(error, "matching_capture", stage))?;
        let entry = by_key
            .get(canonical.canonical_key.as_str())
            .ok_or_else(|| unavailable("published source key missing"))?;
        if entry.relative_path != canonical.relative_path
            || entry.source_digest != canonical.source_digest
            || entry.index_epoch != manifest.index_epoch
            || entry.checkout_id != manifest.checkout_id
            || entry.incarnation == 0
            || entry.row_revision == 0
        {
            return Err(unavailable(
                "published source identity differs from capture",
            ));
        }
        let mut artifact = canonical.as_ref().clone().into_configured(prefix);
        if entry.input_digest.as_deref() != Some(artifact.input_digest.as_str()) {
            return Err(unavailable(
                "published input digest differs from captured input",
            ));
        }
        artifact.incarnation = entry.incarnation;
        artifact.row_revision = entry.row_revision;
        artifacts.push(Arc::new(artifact));
    }
    check_source()?;
    artifacts.sort_by(|a, b| a.canonical_key.cmp(&b.canonical_key));
    check_source()?;
    let expected = super::publisher::artifacts_batch_with_check(
        &artifacts,
        manifest.index_epoch,
        &manifest.checkout_id,
        &BTreeMap::new(),
        &check_source,
    )?;
    check_source()?;
    let schema = tables.artifacts.schema().await?;
    check_source()?;
    super::publisher::verify_payload_batches_with_check(
        "artifacts",
        &expected,
        &schema,
        &rows.artifacts,
        false,
        false,
        &check_source,
    )?;
    super::facade::verify_artifact_edge_batches_with_check(
        &rows.relations,
        &artifacts,
        &check_source,
    )?;
    stage
        .check()
        .map_err(|error| stage_error(error, "matching_capture", stage))?;
    let section_deadline =
        section_allowance.map(|allowance| ordinary_section_deadline(source_deadline, allowance));
    let check_sections = || {
        check_derived_section_deadline(section_deadline, stage)?;
        stage
            .check()
            .map_err(|error| stage_error(error, "matching_capture", stage))
    };
    check_sections()?;
    let mut sections = Vec::new();
    if let Some(tokenizer) = resolution.tokenizer() {
        let layout = resolution.layout();
        let budgets = crate::embed::tokenizer::TokenBudgets::resolve(&layout)
            .map_err(|error| unavailable(format!("invalid layout budgets: {error}")))?;
        for artifact in &artifacts {
            check_sections()?;
            sections.extend(super::capture::sections_for_with_check(
                artifact,
                tokenizer,
                &budgets,
                &check_sections,
            )?);
        }
        verify_bodies_are_fully_covered_with_check(&artifacts, &sections, &check_sections)?;
    }
    check_derived_section_deadline(section_deadline, stage)?;
    let expected = super::publisher::sections_batch_from_parts_with_check(
        &sections,
        &artifacts,
        &manifest.source_entries,
        &BTreeMap::new(),
        &check_sections,
    )?;
    check_derived_section_deadline(section_deadline, stage)?;
    let schema = tables.sections.schema().await?;
    check_derived_section_deadline(section_deadline, stage)?;
    super::publisher::verify_payload_batches_with_check(
        "sections",
        &expected,
        &schema,
        &rows.sections,
        false,
        false,
        &|| {
            check_derived_section_deadline(section_deadline, stage)?;
            stage
                .check()
                .map_err(|error| stage_error(error, "matching_capture", stage))
        },
    )?;
    Ok(())
}

/// A no-write observation used to route authorized semantic maintenance.
/// Any v5 marker is fully decoded before classification.
#[cfg(any(feature = "semantic-search", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DerivedIndexClass {
    Managed,
    LegacyV5,
    LegacyPreV5,
    Missing,
}

#[cfg(any(feature = "semantic-search", test))]
pub(crate) fn classify_derived_index_at(
    root: &OpenedSourceRoot,
    workspace: &Path,
    budget: &CaptureBudget,
) -> Result<DerivedIndexClass, ConstellationError> {
    if !root.matches_request(workspace) {
        return Err(ConstellationError::SourceUnavailable {
            detail: "source root does not match semantic workspace".into(),
        });
    }
    let stage = ReadStage::new(budget.deadline());
    let Some(index) = open_dir(root.dir(), OsStr::new("lance"), &stage)? else {
        return Ok(DerivedIndexClass::Missing);
    };
    let marker = read_marker(&index, &stage)?;
    let class = if marker.is_some() || has_managed_state(&index, &stage)? {
        DerivedIndexClass::Managed
    } else if let Some(bytes) =
        read_optional(&index, crate::db::migrate::IDENTITY_V5_MARKER_FILE, &stage)?
    {
        crate::db::migrate::decode_identity_v5_marker(
            &bytes,
            Path::new(crate::db::migrate::IDENTITY_V5_MARKER_FILE),
        )
        .map_err(|error| unavailable(format!("invalid v5 marker: {error}")))?;
        DerivedIndexClass::LegacyV5
    } else {
        let mut legacy = false;
        for name in ["artifacts.lance", "relations.lance", "evidence.lance"] {
            if open_dir(&index, OsStr::new(name), &stage)?.is_some() {
                legacy = true;
            }
        }
        if legacy {
            DerivedIndexClass::LegacyPreV5
        } else {
            DerivedIndexClass::Missing
        }
    };
    let named = open_dir(root.dir(), OsStr::new("lance"), &stage)?
        .ok_or_else(|| unavailable("index disappeared during classification"))?;
    if named
        .identity()
        .map_err(|error| unavailable(format!("cannot identify index: {error}")))?
        != index
            .identity()
            .map_err(|error| unavailable(format!("cannot identify held index: {error}")))?
    {
        return Err(unavailable("index directory changed during classification"));
    }
    stage
        .check()
        .map_err(|error| stage_error(error, "derived_index_classification", &stage))?;
    Ok(class)
}

#[derive(Clone, Copy)]
struct SelectionPolicy<'a> {
    allow_diagnostic: bool,
    ordinary_read: bool,
    expected_descriptor: Option<&'a CurrentDescriptor>,
    allow_same_epoch_pending_advance: bool,
    section_allowance: Option<std::time::Duration>,
}

/// Select the same-root census after verifying any managed publication.
pub async fn select_source_basis_at(
    root: &OpenedSourceRoot,
    census: Arc<CanonicalSourceCapture>,
    budget: &mut CaptureBudget,
) -> Result<SelectedSourceBasis, ConstellationError> {
    let deadline = budget.deadline();
    select_source_basis_impl(
        root,
        census,
        budget,
        deadline,
        SelectionPolicy {
            allow_diagnostic: false,
            ordinary_read: false,
            expected_descriptor: None,
            allow_same_epoch_pending_advance: false,
            section_allowance: None,
        },
    )
    .await
}

/// Select a verified canonical read while bounding derived section matching.
pub(crate) async fn select_ordinary_basis_at(
    root: &OpenedSourceRoot,
    census: Arc<CanonicalSourceCapture>,
    budget: &mut CaptureBudget,
) -> Result<SelectedSourceBasis, ConstellationError> {
    let deadline = budget.deadline();
    select_source_basis_impl(
        root,
        census,
        budget,
        deadline,
        SelectionPolicy {
            allow_diagnostic: false,
            ordinary_read: true,
            expected_descriptor: None,
            allow_same_epoch_pending_advance: false,
            section_allowance: Some(std::time::Duration::from_millis(100)),
        },
    )
    .await
}
/// Revalidate an ordinary canonical observation against an acknowledged publication.
///
/// The caller supplies a fresh, complete census. The selector checks the exact
/// expected CURRENT/PROTOCOL descriptor and all physical pins under the same
/// root before it can return; only a verified canonical mismatch or derived
/// section deadline is converted to a pending canonical-only read.
pub(super) async fn revalidate_ordinary_basis_at(
    root: &OpenedSourceRoot,
    fresh_census: Arc<CanonicalSourceCapture>,
    expected_descriptor: &CurrentDescriptor,
    deadline: Instant,
) -> Result<SelectedSourceBasis, ConstellationError> {
    if !fresh_census.is_complete() {
        return Err(ConstellationError::SourceUnavailable {
            detail: "repinning requires a complete canonical census".into(),
        });
    }
    if !fresh_census.matches_root(root) || !root.matches_request(fresh_census.workspace()) {
        return Err(ConstellationError::SourceUnavailable {
            detail: "capture and source root have different bindings".into(),
        });
    }

    let mut budget = CaptureBudget::until(deadline);
    let selected = select_source_basis_impl(
        root,
        fresh_census,
        &mut budget,
        deadline,
        SelectionPolicy {
            allow_diagnostic: false,
            ordinary_read: true,
            expected_descriptor: Some(expected_descriptor),
            allow_same_epoch_pending_advance: false,
            section_allowance: Some(std::time::Duration::from_millis(100)),
        },
    )
    .await?;

    if let Some(error) = selected.config_error() {
        return Err(error.clone());
    }
    if !selected.is_persisted() && !selected.is_maintenance_pending() {
        return Err(unavailable(
            "acknowledged publication no longer matches the canonical read",
        ));
    }
    if selected.is_persisted() && selected.descriptor() != Some(expected_descriptor) {
        return Err(unavailable(
            "acknowledged publication no longer matches CURRENT during repinning",
        ));
    }
    Ok(selected)
}
/// Revalidate a pending canonical observation against a competing publication.
///
/// A generation published by maintenance while the source read was pending may
/// be newer than the descriptor observed by that read. Accept it only when the
/// physical index identity (checkout and epoch) is unchanged and the complete
/// canonical census exactly matches that generation's config and source digests.
/// The result remains canonical-only: this API never promotes a pending read
/// into a persisted semantic basis.
pub(super) async fn revalidate_pending_basis_at(
    root: &OpenedSourceRoot,
    fresh_census: Arc<CanonicalSourceCapture>,
    expected_descriptor: &CurrentDescriptor,
    deadline: Instant,
) -> Result<SelectedSourceBasis, ConstellationError> {
    if !fresh_census.is_complete() {
        return Err(ConstellationError::SourceUnavailable {
            detail: "pending revalidation requires a complete canonical census".into(),
        });
    }
    if !fresh_census.matches_root(root) || !root.matches_request(fresh_census.workspace()) {
        return Err(ConstellationError::SourceUnavailable {
            detail: "capture and source root have different bindings".into(),
        });
    }

    let mut budget = CaptureBudget::until(deadline);
    let selected = select_source_basis_impl(
        root,
        fresh_census,
        &mut budget,
        deadline,
        SelectionPolicy {
            allow_diagnostic: false,
            ordinary_read: true,
            expected_descriptor: Some(expected_descriptor),
            allow_same_epoch_pending_advance: true,
            section_allowance: Some(std::time::Duration::from_millis(100)),
        },
    )
    .await?;

    if let Some(error) = selected.config_error() {
        return Err(error.clone());
    }
    if !selected.is_persisted()
        && !selected.is_maintenance_pending()
        && selected.descriptor() != Some(expected_descriptor)
    {
        return Err(unavailable(
            "current publication changed while revalidating the pending canonical census",
        ));
    }
    Ok(selected.into_pending_read())
}

/// Federated reads can represent every claimant of a diagnostic generation.
///
/// `deadline` is the source deadline computed once when this source's
/// selection began; the operation budget may only tighten it further, so
/// capture and verified basis selection share one window per source.
pub(crate) async fn select_federated_source_basis_at(
    root: &OpenedSourceRoot,
    census: Arc<CanonicalSourceCapture>,
    budget: &mut CaptureBudget,
    deadline: Instant,
) -> Result<SelectedSourceBasis, ConstellationError> {
    select_source_basis_impl(
        root,
        census,
        budget,
        deadline,
        SelectionPolicy {
            allow_diagnostic: true,
            ordinary_read: false,
            expected_descriptor: None,
            allow_same_epoch_pending_advance: false,
            section_allowance: None,
        },
    )
    .await
}

async fn select_source_basis_impl(
    root: &OpenedSourceRoot,
    census: Arc<CanonicalSourceCapture>,
    budget: &mut CaptureBudget,
    source_deadline: Instant,
    policy: SelectionPolicy<'_>,
) -> Result<SelectedSourceBasis, ConstellationError> {
    let selection_started = Instant::now();
    if !census.matches_root(root) || !root.matches_request(census.workspace()) {
        return Err(ConstellationError::SourceUnavailable {
            detail: "capture and source root have different bindings".into(),
        });
    }
    let stage = Arc::new(ReadStage::new(source_deadline.min(budget.deadline())));
    let index = open_dir(root.dir(), OsStr::new("lance"), &stage)?;
    let Some(index) = index else {
        if policy.expected_descriptor.is_some() {
            return Err(unavailable(
                "acknowledged publication disappeared before repinning",
            ));
        }
        let config_error = full_prefix(&census).err();
        stage
            .check()
            .map_err(|error| stage_error(error, "source_selection", stage.as_ref()))?;
        stage.finish_selection();
        return Ok(SelectedSourceBasis {
            root: root.clone(),
            census,
            managed: None,
            pin_identity: None,
            matches_published: false,
            maintenance_pending: false,
            config_error,
        });
    };
    let marker = read_marker(&index, &stage)?;
    let current = read_current(&index, &stage)?;
    let Some(descriptor) = current else {
        if policy.expected_descriptor.is_some() {
            return Err(unavailable(
                "acknowledged publication disappeared before repinning",
            ));
        }
        let missing = match &marker {
            Some(marker) => matches!(
                marker.state,
                BootstrapState::Active | BootstrapState::Published
            ),
            None => has_managed_state(&index, &stage)?,
        };
        if missing {
            return Err(unavailable("managed index has no CURRENT.json"));
        }
        let config_error = full_prefix(&census).err();
        stage
            .check()
            .map_err(|error| stage_error(error, "source_selection", stage.as_ref()))?;
        stage.finish_selection();
        return Ok(SelectedSourceBasis {
            root: root.clone(),
            census,
            managed: None,
            pin_identity: None,
            matches_published: false,
            maintenance_pending: false,
            config_error,
        });
    };
    let descriptor_advanced = policy
        .expected_descriptor
        .is_some_and(|expected| expected != &descriptor);
    if descriptor_advanced
        && policy.expected_descriptor.is_some_and(|expected| {
            !policy.allow_same_epoch_pending_advance
                || expected.checkout_id != descriptor.checkout_id
                || expected.index_epoch != descriptor.index_epoch
        })
    {
        return Err(unavailable(
            "acknowledged publication no longer matches CURRENT during repinning",
        ));
    }
    let marker = marker.ok_or_else(|| unavailable("CURRENT exists without a PROTOCOL marker"))?;
    let index_path = census.workspace().join("lance");
    let expected_checkout = super::owner::IndexIdentity::path_bound_checkout_id(
        &super::owner::IndexLocation::new(&index_path),
    );
    if marker.checkout_id != descriptor.checkout_id
        || marker.index_epoch != descriptor.index_epoch
        || marker.checkout_id != expected_checkout
        || marker.index_epoch == 0
    {
        return Err(unavailable(
            "PROTOCOL identity disagrees with CURRENT or this source root",
        ));
    }
    let (pin, manifest) = pin_manifest(&index, &descriptor, &stage, policy.allow_diagnostic)?;
    let backend = Arc::new(ConfinedReadBackend::from_index(
        root,
        census.workspace(),
        &index,
        stage.clone(),
    )?);
    let tables = ConfinedReadTables {
        artifacts: open_table_at_version_confined(
            &index_path,
            &marker,
            "artifacts",
            descriptor.effective_artifacts_version(&manifest)?,
            &backend,
        )
        .await?,
        relations: open_table_at_version_confined(
            &index_path,
            &marker,
            "relations",
            descriptor.effective_relations_version(&manifest)?,
            &backend,
        )
        .await?,
        sections: open_table_at_version_confined(
            &index_path,
            &marker,
            "sections",
            descriptor.effective_sections_version(&manifest)?,
            &backend,
        )
        .await?,
    };
    let physical_started = Instant::now();
    let pinned_rows = verify_physical(
        &index_path,
        &marker,
        &descriptor,
        &manifest,
        &tables,
        &stage,
    )
    .await?;
    emit_read_timing("verify_physical", physical_started, 3);
    // Decode the same captured bytes only after CURRENT and physical pins.
    let config = full_prefix(&census);
    let mut matches_published = false;
    let mut maintenance_pending = false;
    let resolution = if config.is_ok() {
        stage
            .check()
            .map_err(|error| stage_error(error, "source_selection", stage.as_ref()))?;
        let layout_started = Instant::now();
        let resolution = crate::embed::tokenizer::resolve_layout(super::jobs::DEFAULT_MODEL_REPO);
        emit_read_timing("layout_resolution", layout_started, 1);
        stage
            .check()
            .map_err(|error| stage_error(error, "layout_resolution", stage.as_ref()))?;
        Some(resolution)
    } else {
        None
    };
    let layout_fingerprint = resolution
        .as_ref()
        .map(|resolution| resolution.layout().fingerprint());
    let mut current_source_digest = None;
    let config_layout_matches = if let Some(layout_fingerprint) = layout_fingerprint.as_deref() {
        let (config_digest, source_digest) = census.managed_digests(layout_fingerprint);
        current_source_digest = Some(source_digest);
        config_digest == manifest.config_digest
    } else {
        false
    };
    let check_manifest_sections = || {
        stage
            .check()
            .map_err(|error| stage_error(error, "source_selection", stage.as_ref()))
    };
    require_section_parents_for_matching_layout(
        &manifest.source_entries,
        &manifest.section_bindings,
        config_layout_matches,
        resolution
            .as_ref()
            .is_some_and(|resolution| resolution.tokenizer().is_some()),
        layout_fingerprint.as_deref(),
        &check_manifest_sections,
    )?;
    if let (Ok(prefix), Some(resolution)) = (config.as_ref(), resolution.as_ref()) {
        let diagnostic_match = policy.allow_diagnostic
            && manifest.is_diagnostic()
            && census.coverage() == manifest.coverage
            && census.diagnostic_inventory().as_deref()
                == Some(manifest.conflict_inventory.as_slice());
        matches_published = ((!manifest.is_diagnostic() && census.is_complete())
            || diagnostic_match)
            && config_layout_matches
            && current_source_digest.as_deref() == Some(manifest.source_set_digest.as_str());
        if descriptor_advanced && !matches_published {
            return Err(unavailable(
                "current publication does not match the pending canonical census",
            ));
        }
        if matches_published {
            let section_started = Instant::now();
            let verified = verify_matching_capture(
                &census,
                &manifest,
                &tables,
                &pinned_rows,
                *prefix,
                resolution,
                MatchingCapturePolicy {
                    stage: &stage,
                    source_deadline,
                    section_allowance: policy.section_allowance,
                },
            )
            .await;
            emit_read_timing(
                "matching_section_verification",
                section_started,
                census.artifacts().len(),
            );
            match verified {
                Ok(()) => {}
                Err(ConstellationError::SourceDeadline {
                    stage: "derived_sections",
                    ..
                }) if policy.ordinary_read => {
                    matches_published = false;
                    maintenance_pending = true;
                }
                Err(error) => return Err(error),
            }
        }
    }
    if read_current(&index, &stage)?.as_ref() != Some(&descriptor) {
        return Err(unavailable("CURRENT changed during source selection"));
    }
    if read_marker(&index, &stage)?.as_ref() != Some(&marker) {
        return Err(unavailable("PROTOCOL changed during source selection"));
    }
    let named_index = open_dir(root.dir(), OsStr::new("lance"), &stage)?
        .ok_or_else(|| unavailable("index directory disappeared during selection"))?;
    let index_identity = index
        .identity()
        .map_err(|error| unavailable(format!("cannot identify opened index: {error}")))?;
    if index_identity
        != named_index
            .identity()
            .map_err(|error| unavailable(format!("cannot identify named index: {error}")))?
    {
        return Err(unavailable("index directory changed during selection"));
    }
    stage
        .check()
        .map_err(|error| stage_error(error, "source_selection", stage.as_ref()))?;
    stage.finish_selection();
    if maintenance_pending {
        emit_read_timing("maintenance_pending", selection_started, 1);
    }
    let selected = SelectedSourceBasis {
        root: root.clone(),
        census,
        pin_identity: Some(VerifiedPinIdentity {
            descriptor: descriptor.clone(),
            marker: Some(marker.clone()),
            index: index_identity,
        }),
        managed: Some(ManagedBasis {
            _pin: pin,
            descriptor,
            manifest: Arc::new(manifest),
            _backend: backend,
            tables,
        }),
        matches_published,
        maintenance_pending: false,
        config_error: config.err(),
    };
    Ok(if maintenance_pending {
        selected.into_pending_read()
    } else {
        selected
    })
}

#[cfg(test)]
async fn select_ordinary_basis_at_with_allowance(
    root: &OpenedSourceRoot,
    census: Arc<CanonicalSourceCapture>,
    budget: &mut CaptureBudget,
    allowance: std::time::Duration,
) -> Result<SelectedSourceBasis, ConstellationError> {
    let deadline = budget.deadline();
    select_source_basis_impl(
        root,
        census,
        budget,
        deadline,
        SelectionPolicy {
            allow_diagnostic: false,
            ordinary_read: true,
            expected_descriptor: None,
            allow_same_epoch_pending_advance: false,
            section_allowance: Some(allowance),
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::super::capture::{
        CaptureLimits, CaptureRequest, capture_canonical_census_at_with_budget,
    };
    use super::*;

    async fn census(
        root: &Path,
        budget: &mut CaptureBudget,
    ) -> (OpenedSourceRoot, Arc<CanonicalSourceCapture>) {
        let opened = OpenedSourceRoot::open_registered(root, budget).unwrap();
        let census = capture_canonical_census_at_with_budget(
            &CaptureRequest::new(root),
            CaptureLimits::default(),
            budget,
            &opened,
        )
        .await
        .unwrap();
        (opened, Arc::new(census))
    }

    fn workspace_image(root: &Path) -> BTreeMap<std::path::PathBuf, Vec<u8>> {
        fn visit(root: &Path, dir: &Path, image: &mut BTreeMap<std::path::PathBuf, Vec<u8>>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                let relative = path.strip_prefix(root).unwrap().to_path_buf();
                let kind = entry.file_type().unwrap();
                if kind.is_dir() {
                    image.insert(relative, b"<directory>".to_vec());
                    visit(root, &path, image);
                } else if kind.is_file() {
                    image.insert(relative, std::fs::read(path).unwrap());
                } else if kind.is_symlink() {
                    image.insert(
                        relative,
                        std::fs::read_link(path)
                            .unwrap()
                            .as_os_str()
                            .as_encoded_bytes()
                            .to_vec(),
                    );
                } else {
                    panic!("unexpected workspace entry: {}", path.display());
                }
            }
        }
        let mut image = BTreeMap::new();
        visit(root, root, &mut image);
        image
    }

    #[test]
    fn pinned_relation_sources_are_bound_to_pinned_artifact_identities() {
        use super::super::capture::SourceEntry;
        use crate::constellation::jobs::SemanticState;
        use arrow_array::{RecordBatch, StringArray, UInt64Array};

        let source = SourceEntry {
            canonical_key: "NOTE-001".into(),
            relative_path: "notes/note.md".into(),
            checkout_id: "checkout".into(),
            index_epoch: 7,
            incarnation: 2,
            row_revision: 3,
            source_digest: "digest-a".into(),
            input_digest: None,
            profile_id: None,
            semantic_state: SemanticState::Pending,
            diagnostic_codes: Vec::new(),
            observed_at: "now".into(),
        };
        let relation_schema = super::super::lance_tables::relations_v1_schema();
        let make_batch = |targets: &[&str], source_key: &str, digest: &str, revision: u64| {
            let count = targets.len();
            RecordBatch::try_new(
                relation_schema.clone(),
                vec![
                    Arc::new(StringArray::from(vec![source_key; count])),
                    Arc::new(StringArray::from(targets.to_vec())),
                    Arc::new(StringArray::from(vec!["informs"; count])),
                    Arc::new(StringArray::from(vec![digest; count])),
                    Arc::new(UInt64Array::from(vec![revision; count])),
                    Arc::new(UInt64Array::from(vec![2; count])),
                ],
            )
            .unwrap()
        };
        let dangling_target = make_batch(&["MISSING-TARGET"], "NOTE-001", "digest-a", 3);
        assert!(
            verify_pinned_relation_sources(
                &[dangling_target],
                std::slice::from_ref(&source),
                &|| Ok(())
            )
            .is_ok()
        );
        let distinct_edges = make_batch(&["MISSING-A", "MISSING-B"], "NOTE-001", "digest-a", 3);
        assert!(
            verify_pinned_relation_sources(
                &[distinct_edges],
                std::slice::from_ref(&source),
                &|| Ok(())
            )
            .is_ok(),
            "distinct unresolved targets remain valid pinned edges"
        );
        let duplicate_edge = make_batch(&["MISSING-A", "MISSING-A"], "NOTE-001", "digest-a", 3);
        assert!(
            verify_pinned_relation_sources(
                &[duplicate_edge],
                std::slice::from_ref(&source),
                &|| Ok(())
            )
            .is_err(),
            "duplicate canonical_key/target/relation triples must be rejected"
        );

        let deadline = ConstellationError::SourceDeadline {
            stage: "verify_physical",
            elapsed_ms: 10,
        };
        let short_circuit = verify_pinned_relation_sources(
            &[make_batch(&["MISSING-TARGET"], "NOTE-001", "digest-a", 3)],
            std::slice::from_ref(&source),
            &|| Err(deadline.clone()),
        );
        assert_eq!(short_circuit, Err(deadline));

        let stale_corruption = make_batch(&["MISSING-TARGET"], "NOTE-001", "wrong-digest", 3);
        assert!(
            verify_pinned_relation_sources(
                &[stale_corruption],
                std::slice::from_ref(&source),
                &|| Ok(())
            )
            .is_err(),
            "a stale pin with a damaged source identity must fail before pending fallback"
        );
    }

    #[tokio::test]
    async fn diagnostic_selection_preserves_claimants_and_rejects_corrupt_pins() {
        use crate::artifact::identity_repair::{
            apply_repair_plan, build_repair_plan, census_workspace, rollback_repair,
        };
        use crate::constellation::facade::{
            MaintainCapability, maintain_index, reconcile_identity_repair,
        };
        use crate::constellation::jobs::SemanticState;
        use crate::constellation::manifest::SectionBinding;

        let tmp = tempfile::tempdir().unwrap();
        let root = crate::workspace::init_workspace(tmp.path(), "diagnostic-pin-test")
            .unwrap()
            .canonicalize()
            .unwrap();
        let first = root.join("adrs/ADR-001-auth.md");
        let second = root.join("adrs/ADR-001-copy.md");
        std::fs::write(
            &first,
            "---\nid: ADR-001\nkind: adr\nstatus: accepted\ntitle: First\n---\nFirst body.\n",
        )
        .unwrap();
        std::fs::write(
            root.join("adrs/ADR-002-peer.md"),
            "---\nid: ADR-002\nkind: adr\nstatus: accepted\ntitle: Peer\n---\nPeer body.\n",
        )
        .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        let mut budget = CaptureBudget::until(deadline);
        let opened = OpenedSourceRoot::open_registered(&root, &mut budget).unwrap();
        let capability = MaintainCapability::from_opened_root(root.clone(), opened).unwrap();
        maintain_index(&capability, CaptureLimits::default(), deadline)
            .await
            .unwrap();
        std::fs::write(
            &second,
            "---\nid: ADR-001\nkind: adr\nstatus: accepted\ntitle: Second\n---\nSecond body.\n",
        )
        .unwrap();
        let repair_census = census_workspace(&root).unwrap();
        let plan = build_repair_plan(&root, &repair_census, &[]).unwrap();
        let applied = apply_repair_plan(&root, &plan).unwrap();
        rollback_repair(&root, &applied.transaction_id).unwrap();
        reconcile_identity_repair(&capability, &applied.transaction_id, None, deadline)
            .await
            .unwrap();

        let mut budget =
            CaptureBudget::for_fixture(16 * 1024 * 1024, 2048, std::time::Duration::from_secs(120));
        let (opened, captured) = census(&root, &mut budget).await;
        let before = workspace_image(&root);
        let deadline = budget.deadline();
        let basis =
            select_federated_source_basis_at(&opened, captured.clone(), &mut budget, deadline)
                .await
                .unwrap();
        assert!(basis.is_persisted());
        assert!(!basis.census().coverage().is_complete());
        assert_eq!(basis.census().coverage().excluded, 2);
        let claimants: std::collections::BTreeSet<_> = basis
            .census()
            .conflict_artifacts()
            .iter()
            .map(|artifact| {
                (
                    artifact.canonical_key.as_str(),
                    artifact.relative_path.as_str(),
                    artifact.title.as_str(),
                )
            })
            .collect();
        assert_eq!(
            claimants,
            [
                ("ADR-001", "adrs/ADR-001-auth.md", "First"),
                ("ADR-001", "adrs/ADR-001-copy.md", "Second"),
            ]
            .into_iter()
            .collect()
        );
        assert!(matches!(
            select_source_basis_at(&opened, captured.clone(), &mut budget).await,
            Err(ConstellationError::IndexProtocolMismatch { .. })
        ));
        drop(basis);
        assert_eq!(workspace_image(&root), before);

        let index = root.join("lance");
        let current_path = index.join("CURRENT.json");
        let original_current = std::fs::read(&current_path).unwrap();
        let descriptor: CurrentDescriptor = serde_json::from_slice(&original_current).unwrap();
        let manifest_path = index.join(&descriptor.manifest_path);
        let original_manifest = std::fs::read(&manifest_path).unwrap();
        let manifest: GenerationManifest = serde_json::from_slice(&original_manifest).unwrap();
        assert!(manifest.is_diagnostic());

        let original_second = std::fs::read(&second).unwrap();
        std::fs::write(
            &second,
            "---\nid: ADR-001\nkind: adr\nstatus: accepted\ntitle: Changed\n---\nChanged body.\n",
        )
        .unwrap();
        let stale = Arc::new(
            capture_canonical_census_at_with_budget(
                &CaptureRequest::new(&root),
                CaptureLimits::default(),
                &mut budget,
                &opened,
            )
            .await
            .unwrap(),
        );
        let changed_image = workspace_image(&root);
        let stale_deadline = budget.deadline();
        let stale_basis =
            select_federated_source_basis_at(&opened, stale, &mut budget, stale_deadline)
                .await
                .unwrap();
        assert!(!stale_basis.is_persisted());
        assert!(!stale_basis.census().coverage().is_complete());
        assert_eq!(stale_basis.census().conflict_artifacts().len(), 2);
        drop(stale_basis);
        assert_eq!(workspace_image(&root), changed_image);
        std::fs::write(&second, &original_second).unwrap();
        assert_eq!(workspace_image(&root), before);

        for case in ["malformed", "identity", "root", "membership", "physical"] {
            let mut current = descriptor.clone();
            let mut changed = manifest.clone();
            let bytes = match case {
                "malformed" => b"{ invalid manifest".to_vec(),
                "identity" => {
                    changed.generation_id.push_str("-wrong");
                    serde_json::to_vec(&changed).unwrap()
                }
                "root" => {
                    current.checkout_id.push_str("-wrong");
                    original_manifest.clone()
                }
                "membership" | "physical" => {
                    changed.section_bindings = vec![SectionBinding {
                        section_key: "ADR-002#s999".into(),
                        parent_key: if case == "membership" {
                            "ADR-absent"
                        } else {
                            "ADR-002"
                        }
                        .into(),
                        ordinal: 999,
                        byte_start: 0,
                        byte_end: 1,
                        section_input_digest: "a".repeat(64),
                        parent_input_digest: "b".repeat(64),
                        layout_fingerprint: "c".repeat(64),
                        profile_id: None,
                        semantic_state: SemanticState::Unavailable,
                    }];
                    serde_json::to_vec(&changed).unwrap()
                }
                _ => unreachable!(),
            };
            current.manifest_sha256 = super::super::sha256_hex(&bytes);
            std::fs::write(&manifest_path, &bytes).unwrap();
            std::fs::write(&current_path, serde_json::to_vec(&current).unwrap()).unwrap();
            let damaged = workspace_image(&root);
            let corrupt_deadline = budget.deadline();
            let error = select_federated_source_basis_at(
                &opened,
                captured.clone(),
                &mut budget,
                corrupt_deadline,
            )
            .await
            .unwrap_err();
            let detail = error.to_string();
            let expected = match case {
                "malformed" => "manifest does not parse",
                "identity" => "manifest identity disagrees with CURRENT",
                "root" => "PROTOCOL identity disagrees with CURRENT or this source root",
                "membership" => "has no source entry",
                "physical" => "physical pin verification failed",
                _ => unreachable!(),
            };
            assert!(detail.contains(expected), "{case}: {detail}");
            assert_eq!(
                workspace_image(&root),
                damaged,
                "{case} changed the workspace"
            );
            std::fs::write(&manifest_path, &original_manifest).unwrap();
            std::fs::write(&current_path, &original_current).unwrap();
        }
        let recovered_deadline = budget.deadline();
        let recovered =
            select_federated_source_basis_at(&opened, captured, &mut budget, recovered_deadline)
                .await
                .unwrap();
        assert!(recovered.is_persisted());
        assert_eq!(workspace_image(&root), before);
    }

    #[tokio::test]
    async fn absent_index_is_ephemeral_but_wrong_root_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let mut budget = CaptureBudget::default();
        let (opened, captured) = census(&root, &mut budget).await;
        let basis = select_source_basis_at(&opened, captured.clone(), &mut budget)
            .await
            .unwrap();
        assert!(!basis.is_persisted());
        assert!(basis.descriptor().is_none());
        let other = OpenedSourceRoot::open_registered(&root, &mut budget).unwrap();
        assert!(
            select_source_basis_at(&other, captured, &mut budget)
                .await
                .is_err()
        );
        assert!(!root.join("lance").exists());
    }

    #[tokio::test]
    async fn federated_selection_reaching_its_explicit_deadline_is_typed_deadline() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let mut budget = CaptureBudget::default();
        let (opened, captured) = census(&root, &mut budget).await;
        let expired = Instant::now() - std::time::Duration::from_millis(1);
        let error = select_federated_source_basis_at(&opened, captured, &mut budget, expired)
            .await
            .unwrap_err();
        assert!(
            matches!(error, ConstellationError::SourceDeadline { .. }),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn captured_config_uses_original_bytes_and_preserves_missing_and_invalid_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let mut budget = CaptureBudget::default();
        let (_, missing) = census(&root, &mut budget).await;
        assert!(decode_captured_config(&missing).is_err());
        std::fs::write(root.join("config.yaml"), b"embedding:\n  model: bge-m3\n").unwrap();
        let (_, captured) = census(&root, &mut budget).await;
        std::fs::write(
            root.join("config.yaml"),
            b"embedding:\n  chunk_size: wrong\n",
        )
        .unwrap();
        assert!(
            decode_captured_config(&captured)
                .unwrap()
                .embedding
                .is_some()
        );
        let (_, invalid) = census(&root, &mut budget).await;
        assert!(decode_captured_config(&invalid).is_err());
    }

    #[test]
    fn semantic_classification_never_migrates_or_treats_invalid_markers_as_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().canonicalize().unwrap();
        let mut budget = CaptureBudget::default();
        let root = OpenedSourceRoot::open_registered(&workspace, &mut budget).unwrap();
        assert_eq!(
            classify_derived_index_at(&root, &workspace, &budget).unwrap(),
            DerivedIndexClass::Missing
        );
        let index = workspace.join("lance");
        std::fs::create_dir_all(index.join("artifacts.lance")).unwrap();
        assert_eq!(
            classify_derived_index_at(&root, &workspace, &budget).unwrap(),
            DerivedIndexClass::LegacyPreV5
        );
        let marker = crate::db::migrate::IdentityV5Marker {
            version: crate::db::migrate::IDENTITY_V5_VERSION,
            artifacts_table: crate::db::migrate::IDENTITY_V5_ARTIFACTS_TABLE.into(),
            relations_table: crate::db::migrate::IDENTITY_V5_RELATIONS_TABLE.into(),
            evidence_table: crate::db::migrate::IDENTITY_V5_EVIDENCE_TABLE.into(),
            source_digest: "a".repeat(64),
            document_count: 0,
            completed: true,
            embeddings: None,
            semantic: None,
        };
        let path = index.join(crate::db::migrate::IDENTITY_V5_MARKER_FILE);
        std::fs::write(&path, serde_json::to_vec(&marker).unwrap()).unwrap();
        assert_eq!(
            classify_derived_index_at(&root, &workspace, &budget).unwrap(),
            DerivedIndexClass::LegacyV5
        );
        std::fs::write(&path, b"invalid").unwrap();
        assert!(classify_derived_index_at(&root, &workspace, &budget).is_err());
        std::fs::write(index.join("CURRENT.json"), b"invalid").unwrap();
        assert_eq!(
            classify_derived_index_at(&root, &workspace, &budget).unwrap(),
            DerivedIndexClass::Managed
        );
        assert!(index.join("artifacts.lance").exists());
    }

    #[tokio::test]
    async fn partial_census_keeps_diagnostics_without_claiming_publication() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("prds")).unwrap();
        std::fs::write(
            root.join("prds/good.md"),
            "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Good\n---\nbody\n",
        )
        .unwrap();
        std::fs::write(root.join("prds/bad.md"), "---\nid: [\n---\ninvalid\n").unwrap();
        let mut budget = CaptureBudget::default();
        let (opened, captured) = census(&root, &mut budget).await;
        assert!(!captured.is_complete());
        let basis = select_source_basis_at(&opened, captured, &mut budget)
            .await
            .unwrap();
        assert!(!basis.is_persisted());
        assert!(!basis.census().unusable().is_empty());
        assert!(basis.census().artifact("PRD-001").is_some());
        assert!(!root.join("lance").exists());
    }

    #[tokio::test]
    async fn matching_publication_is_pinned_and_edit_is_fresh_ephemeral() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("prds")).unwrap();
        let path = root.join("prds/PRD-001.md");
        std::fs::write(
            &path,
            "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: One\n---\nold\n",
        )
        .unwrap();
        let sibling_path = root.join("prds/PRD-002.md");
        std::fs::write(
            &sibling_path,
            "---\nid: PRD-002\nkind: prd\nstatus: draft\ntitle: Sibling\n---\n## Context\nsibling-old\n",
        )
        .unwrap();
        std::fs::write(
            root.join("prds/PRD-003.md"),
            "---\nid: PRD-003\nkind: prd\nstatus: draft\ntitle: Empty\n---\n",
        )
        .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        let mut maintenance_budget = CaptureBudget::until(deadline);
        let opened = crate::constellation::source_root::OpenedSourceRoot::open_registered(
            &root,
            &mut maintenance_budget,
        )
        .unwrap();
        let capability = crate::constellation::facade::MaintainCapability::from_opened_root(
            root.clone(),
            opened,
        )
        .unwrap();
        crate::constellation::facade::maintain_index(
            &capability,
            CaptureLimits::default(),
            deadline,
        )
        .await
        .unwrap();
        let mut budget =
            CaptureBudget::for_fixture(16 * 1024 * 1024, 2048, std::time::Duration::from_secs(120));
        let (opened, captured) = census(&root, &mut budget).await;
        let published = select_source_basis_at(&opened, captured.clone(), &mut budget)
            .await
            .unwrap();
        assert!(published.is_persisted());
        assert!(published.tables().is_some());
        let index = opened.dir().open_dir(OsStr::new("lance")).unwrap().unwrap();
        let marker = read_marker(
            &index,
            &ReadStage::new(std::time::Instant::now() + std::time::Duration::from_secs(60)),
        )
        .unwrap()
        .unwrap();
        let expired_stage = Arc::new(ReadStage::new(
            std::time::Instant::now() - std::time::Duration::from_millis(1),
        ));
        let confined_backend = Arc::new(
            ConfinedReadBackend::from_index(&opened, &root, &index, expired_stage).unwrap(),
        );
        let open_result = super::super::lance_tables::open_table_at_version_confined(
            &root.join("lance"),
            &marker,
            "artifacts",
            published
                .descriptor()
                .unwrap()
                .effective_artifacts_version(published.manifest().unwrap())
                .unwrap(),
            &confined_backend,
        )
        .await;
        assert!(
            matches!(
                open_result,
                Err(ConstellationError::SourceDeadline {
                    stage: "confined_table_open" | "confined_table_checkout",
                    ..
                })
            ),
            "a deadline carried through a confined Lance read must remain typed: {open_result:?}"
        );
        let ordinary = select_ordinary_basis_at(&opened, captured.clone(), &mut budget)
            .await
            .unwrap();
        let forced_pending = select_ordinary_basis_at_with_allowance(
            &opened,
            captured.clone(),
            &mut budget,
            std::time::Duration::ZERO,
        )
        .await
        .unwrap();
        assert!(forced_pending.is_maintenance_pending());
        assert!(!forced_pending.is_persisted());
        assert!(forced_pending.tables().is_none());
        assert!(forced_pending.stale_managed_manifest().is_none());

        use arrow_array::{
            Array, RecordBatch,
            builder::{LargeStringBuilder, StringBuilder, UInt64Builder},
        };
        let published_manifest = published.manifest().unwrap();
        let section_digest = "a".repeat(64);
        let mut artifacts = Vec::new();
        let valid_layout_fingerprint = "a".repeat(64);
        let mut sections = Vec::new();
        let mut section_bindings = Vec::new();
        for canonical in published.census().artifacts() {
            let mut artifact = canonical
                .as_ref()
                .clone()
                .into_configured(super::super::jobs::DEFAULT_BODY_PREFIX_CHARS);
            let entry = published_manifest
                .source_entries
                .iter()
                .find(|entry| entry.canonical_key == artifact.canonical_key)
                .unwrap();
            artifact.incarnation = entry.incarnation;
            artifact.row_revision = entry.row_revision;
            let artifact = Arc::new(artifact);
            let section_key = format!("{}#s0", artifact.canonical_key);
            let parsed_sections = crate::artifact::sections::list_section_spans(&artifact.body);
            let heading = parsed_sections
                .first()
                .filter(|section| !section.heading.is_empty())
                .map(|section| section.heading.clone());
            let level = parsed_sections.first().map(|section| section.level);
            sections.push(super::super::capture::CapturedSection {
                canonical_key: section_key.clone(),
                parent_key: artifact.canonical_key.clone(),
                ordinal: 0,
                byte_start: 0,
                byte_end: artifact.body.len(),
                heading,
                level,
                content: super::super::capture::CapturedText::try_copy_from(&artifact.body)
                    .unwrap(),
                input_digest: section_digest.clone(),
                parent_input_digest: artifact.input_digest.clone(),
            });
            section_bindings.push(super::super::manifest::SectionBinding {
                section_key,
                parent_key: artifact.canonical_key.clone(),
                ordinal: 0,
                byte_start: 0,
                byte_end: artifact.body.len(),
                section_input_digest: section_digest.clone(),
                parent_input_digest: entry.input_digest.clone().unwrap_or_default(),
                layout_fingerprint: valid_layout_fingerprint.clone(),
                profile_id: None,
                semantic_state: super::super::jobs::SemanticState::Unavailable,
            });
            artifacts.push(artifact);
        }
        let empty_parent_key = artifacts
            .iter()
            .find(|artifact| artifact.body.is_empty())
            .expect("fixture has an empty-body parent")
            .canonical_key
            .clone();
        sections.sort_by(|left, right| {
            (left.parent_key == empty_parent_key)
                .cmp(&(right.parent_key == empty_parent_key))
                .then_with(|| left.parent_key.cmp(&right.parent_key))
        });
        section_bindings.sort_by(|left, right| left.parent_key.cmp(&right.parent_key));
        let mut manifest = published_manifest.clone();
        manifest.section_bindings = section_bindings;
        let artifact_batch = super::super::publisher::artifacts_batch(
            &artifacts,
            manifest.index_epoch,
            &manifest.checkout_id,
            &BTreeMap::new(),
        )
        .unwrap();
        let sections_batch = super::super::publisher::sections_batch_from_parts_with_check(
            &sections,
            &artifacts,
            &manifest.source_entries,
            &BTreeMap::new(),
            &|| Ok(()),
        )
        .unwrap();
        assert!(
            require_section_parents_for_matching_layout(
                &manifest.source_entries,
                &manifest.section_bindings,
                true,
                true,
                Some(&valid_layout_fingerprint),
                &|| Ok(()),
            )
            .is_ok(),
            "a tokenizer-backed layout needs at least one section for every parent"
        );
        assert!(
            require_section_parents_for_matching_layout(
                &manifest.source_entries,
                &[],
                true,
                true,
                Some(&valid_layout_fingerprint),
                &|| Ok(()),
            )
            .is_err(),
            "a tokenizer-backed layout must reject a zero-section corpus before derived work"
        );
        assert!(
            require_section_parents_for_matching_layout(
                &manifest.source_entries,
                &[],
                true,
                false,
                Some(&valid_layout_fingerprint),
                &|| Ok(()),
            )
            .is_ok(),
            "a tokenizer-free historical empty set remains valid"
        );
        assert!(
            require_section_parents_for_matching_layout(
                &manifest.source_entries,
                &[],
                false,
                true,
                Some(&"b".repeat(64)),
                &|| Ok(()),
            )
            .is_ok(),
            "a changed layout may retain a tokenizer-free historical empty set"
        );
        assert!(
            require_section_parents_for_matching_layout(
                &manifest.source_entries,
                &manifest.section_bindings,
                true,
                false,
                Some(&valid_layout_fingerprint),
                &|| Ok(()),
            )
            .is_err(),
            "a matching tokenizer-free layout must not accept pinned sections"
        );
        assert!(
            require_section_parents_for_matching_layout(
                &manifest.source_entries,
                &manifest.section_bindings,
                false,
                false,
                Some(&"b".repeat(64)),
                &|| Ok(()),
            )
            .is_ok(),
            "a genuinely changed layout may retain historical sections"
        );
        super::super::publisher::verify_published_section_content(
            std::slice::from_ref(sections_batch.as_ref()),
            std::slice::from_ref(artifact_batch.as_ref()),
            &manifest,
            &|| Ok(()),
        )
        .unwrap();

        let mut duplicate_empty_sections = sections.clone();
        let mut duplicate_empty_window = duplicate_empty_sections
            .iter()
            .find(|section| section.parent_key == empty_parent_key)
            .expect("empty-body parent has its canonical window")
            .clone();
        duplicate_empty_window.canonical_key = format!("{empty_parent_key}#s1");
        duplicate_empty_window.ordinal = 1;
        duplicate_empty_sections.push(duplicate_empty_window);
        duplicate_empty_sections.sort_by(|left, right| {
            left.parent_key
                .cmp(&right.parent_key)
                .then_with(|| left.ordinal.cmp(&right.ordinal))
        });
        let mut duplicate_empty_manifest = manifest.clone();
        let mut duplicate_empty_binding = duplicate_empty_manifest
            .section_bindings
            .iter()
            .find(|binding| binding.parent_key == empty_parent_key)
            .expect("empty-body parent has its canonical binding")
            .clone();
        duplicate_empty_binding.section_key = format!("{empty_parent_key}#s1");
        duplicate_empty_binding.ordinal = 1;
        duplicate_empty_manifest
            .section_bindings
            .push(duplicate_empty_binding);
        duplicate_empty_manifest
            .section_bindings
            .sort_by(|left, right| left.section_key.cmp(&right.section_key));
        let duplicate_empty_batch = super::super::publisher::sections_batch_from_parts_with_check(
            &duplicate_empty_sections,
            &artifacts,
            &manifest.source_entries,
            &BTreeMap::new(),
            &|| Ok(()),
        )
        .unwrap();
        let duplicate_empty_error = super::super::publisher::verify_published_section_content(
            std::slice::from_ref(duplicate_empty_batch.as_ref()),
            std::slice::from_ref(artifact_batch.as_ref()),
            &duplicate_empty_manifest,
            &|| Ok(()),
        )
        .unwrap_err();
        assert!(
            format!("{duplicate_empty_error:?}").contains("exactly one section window"),
            "an empty parent must reject a second 0..0 window: {duplicate_empty_error:?}"
        );

        let section_parents = sections_batch
            .column_by_name("parent_key")
            .unwrap()
            .as_any()
            .downcast_ref::<arrow_array::StringArray>()
            .unwrap();
        let empty_parent = empty_parent_key.as_str();
        let empty_row = (0..sections_batch.num_rows())
            .find(|row| section_parents.value(*row) == empty_parent)
            .expect("fixture has the empty-body parent's section");
        assert_eq!(
            empty_row + 1,
            sections_batch.num_rows(),
            "fixture orders the empty-body parent last for a contiguous omission control"
        );
        let one_parent_manifest = {
            let mut manifest = manifest.clone();
            manifest
                .section_bindings
                .retain(|binding| binding.parent_key != empty_parent);
            assert_eq!(
                manifest.section_bindings.len(),
                empty_row,
                "every other parent retains its section binding"
            );
            manifest
        };
        let one_parent_sections = sections_batch.slice(0, empty_row);
        assert!(
            super::super::publisher::verify_published_section_content(
                std::slice::from_ref(&one_parent_sections),
                std::slice::from_ref(artifact_batch.as_ref()),
                &one_parent_manifest,
                &|| Ok(()),
            )
            .is_err(),
            "a nonempty historical section set must cover an empty-body parent too"
        );

        let mut tokenizer_free_manifest = manifest.clone();
        tokenizer_free_manifest.section_bindings.clear();
        let no_sections = sections_batch.slice(0, 0);
        super::super::publisher::verify_published_section_content(
            std::slice::from_ref(&no_sections),
            std::slice::from_ref(artifact_batch.as_ref()),
            &tokenizer_free_manifest,
            &|| Ok(()),
        )
        .expect("a genuinely tokenizer-free historical empty set remains valid");
        std::fs::write(
            &sibling_path,
            "---\nid: PRD-002\nkind: prd\nstatus: draft\ntitle: Sibling\n---\n## Context\nsibling-new\n",
        )
        .unwrap();
        let mut stale_budget = CaptureBudget::default();
        let (stale_root, stale_capture) = census(&root, &mut stale_budget).await;
        assert_eq!(
            stale_capture.artifact("PRD-002").unwrap().body.as_ref(),
            "## Context\nsibling-new\n"
        );
        let stale_basis = select_ordinary_basis_at(&stale_root, stale_capture, &mut stale_budget)
            .await
            .unwrap();
        assert!(!stale_basis.is_persisted());
        let mut heading_columns = sections_batch.columns().to_vec();
        let heading_index = sections_batch.schema().index_of("heading").unwrap();
        let original_headings = sections_batch
            .column(heading_index)
            .as_any()
            .downcast_ref::<arrow_array::StringArray>()
            .unwrap();
        let heading_row = (0..sections_batch.num_rows())
            .find(|row| !original_headings.is_null(*row))
            .expect("fixture has a headed section");
        let mut corrupt_heading = StringBuilder::new();
        for row in 0..sections_batch.num_rows() {
            if row == heading_row {
                corrupt_heading.append_value("tampered heading");
            } else if original_headings.is_null(row) {
                corrupt_heading.append_null();
            } else {
                corrupt_heading.append_value(original_headings.value(row));
            }
        }
        heading_columns[heading_index] = Arc::new(corrupt_heading.finish());
        let corrupt_heading_batch =
            RecordBatch::try_new(sections_batch.schema(), heading_columns).unwrap();
        assert!(
            super::super::publisher::verify_published_section_content(
                std::slice::from_ref(&corrupt_heading_batch),
                std::slice::from_ref(artifact_batch.as_ref()),
                &manifest,
                &|| Ok(()),
            )
            .is_err(),
            "a heading must be bound to the pinned body section"
        );

        let mut level_columns = sections_batch.columns().to_vec();
        let level_index = sections_batch.schema().index_of("level").unwrap();
        let original_levels = sections_batch
            .column(level_index)
            .as_any()
            .downcast_ref::<arrow_array::UInt64Array>()
            .unwrap();
        let level_row = (0..sections_batch.num_rows())
            .find(|row| !original_levels.is_null(*row))
            .expect("fixture has a heading level");
        let mut corrupt_level = UInt64Builder::new();
        for row in 0..sections_batch.num_rows() {
            if row == level_row {
                corrupt_level.append_value(original_levels.value(level_row) + 1);
            } else if original_levels.is_null(row) {
                corrupt_level.append_null();
            } else {
                corrupt_level.append_value(original_levels.value(row));
            }
        }
        level_columns[level_index] = Arc::new(corrupt_level.finish());
        let corrupt_level_batch =
            RecordBatch::try_new(sections_batch.schema(), level_columns).unwrap();
        assert!(
            super::super::publisher::verify_published_section_content(
                std::slice::from_ref(&corrupt_level_batch),
                std::slice::from_ref(artifact_batch.as_ref()),
                &manifest,
                &|| Ok(()),
            )
            .is_err(),
            "a heading level must be bound to the pinned body section"
        );
        let mut malformed_manifest = manifest.clone();
        malformed_manifest.section_bindings[0].section_input_digest = "bad-digest".into();
        assert!(
            super::super::publisher::verify_published_section_content(
                std::slice::from_ref(sections_batch.as_ref()),
                std::slice::from_ref(artifact_batch.as_ref()),
                &malformed_manifest,
                &|| Ok(()),
            )
            .is_err(),
            "a malformed section input digest is mandatory failure"
        );
        let mandatory_timeout = super::super::publisher::verify_published_section_content(
            std::slice::from_ref(sections_batch.as_ref()),
            std::slice::from_ref(artifact_batch.as_ref()),
            &manifest,
            &|| {
                Err(ConstellationError::SourceDeadline {
                    stage: "verify_physical",
                    elapsed_ms: 1,
                })
            },
        )
        .unwrap_err();
        assert!(
            matches!(
                mandatory_timeout,
                super::super::publisher::VerifyFailure::Deadline(
                    ConstellationError::SourceDeadline {
                        stage: "verify_physical",
                        ..
                    }
                )
            ),
            "mandatory integrity timeout must fail rather than become pending"
        );
        let mut columns = sections_batch.columns().to_vec();
        let content_index = sections_batch.schema().index_of("content").unwrap();
        let original_content = sections_batch
            .column(content_index)
            .as_any()
            .downcast_ref::<arrow_array::LargeStringArray>()
            .unwrap();
        let mut corrupt_content = LargeStringBuilder::new();
        for row in 0..sections_batch.num_rows() {
            corrupt_content.append_value(if row == 0 {
                "tampered section text"
            } else {
                original_content.value(row)
            });
        }
        columns[content_index] = Arc::new(corrupt_content.finish());
        let corrupt_sections = RecordBatch::try_new(sections_batch.schema(), columns).unwrap();
        let corruption = super::super::publisher::verify_published_section_content(
            &[corrupt_sections],
            std::slice::from_ref(artifact_batch.as_ref()),
            &manifest,
            &|| Ok(()),
        )
        .unwrap_err();
        assert!(
            corruption
                .to_string()
                .contains("disagrees with its pinned source"),
            "{corruption}"
        );
        assert_eq!(
            ordinary.census().artifact("PRD-001").unwrap().body.as_ref(),
            "old\n"
        );
        assert!(
            ordinary.is_persisted() || ordinary.is_maintenance_pending(),
            "an ordinary read must report either verified publication or pending maintenance"
        );
        if ordinary.is_maintenance_pending() {
            assert!(ordinary.tables().is_none());
            assert!(ordinary.stale_managed_manifest().is_none());
        } else {
            assert!(ordinary.tables().is_some());
        }
        let published_descriptor = published.descriptor().unwrap().clone();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let revalidated = revalidate_ordinary_basis_at(
            &opened,
            captured.clone(),
            &published_descriptor,
            deadline,
        )
        .await
        .unwrap();
        assert!(revalidated.is_persisted());
        assert_eq!(revalidated.descriptor(), Some(&published_descriptor));
        let mut wrong_descriptor = published_descriptor.clone();
        wrong_descriptor.generation_id.push_str("-wrong");
        assert!(
            revalidate_ordinary_basis_at(&opened, captured.clone(), &wrong_descriptor, deadline,)
                .await
                .is_err(),
            "a descriptor mismatch must fail, not become pending"
        );
        assert!(
            published
                .semantic_states(&["PRD-001"], deadline)
                .await
                .unwrap()
                .contains_key("PRD-001")
        );
        assert!(
            published
                .semantic_states(&["PRD-absent"], deadline)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            published
                .semantic_states(&["PRD-001"], std::time::Instant::now())
                .await
                .is_err()
        );
        let over_limit_keys = vec!["PRD-001"; published.census().artifacts().len() + 1];
        assert!(
            published
                .semantic_states(&over_limit_keys, deadline)
                .await
                .is_err()
        );
        std::fs::write(
            &path,
            "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: One\n---\nnew\n",
        )
        .unwrap();
        let mut budget =
            CaptureBudget::for_fixture(16 * 1024 * 1024, 2048, std::time::Duration::from_secs(120));
        let (opened, captured) = census(&root, &mut budget).await;
        let moved = select_source_basis_at(&opened, captured.clone(), &mut budget)
            .await
            .unwrap();
        assert!(!moved.is_persisted());
        assert!(
            revalidate_ordinary_basis_at(&opened, captured, &published_descriptor, deadline)
                .await
                .is_err(),
            "strict acknowledged repinning must reject a canonical census that differs from A"
        );
        assert!(
            moved
                .semantic_states(&["PRD-001"], deadline)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            moved.census().artifact("PRD-001").unwrap().body.as_ref(),
            "new\n"
        );
        assert_eq!(moved.descriptor().unwrap(), &published_descriptor);

        crate::constellation::facade::maintain_index(
            &capability,
            CaptureLimits::default(),
            deadline,
        )
        .await
        .unwrap();
        let mut competing_budget =
            CaptureBudget::for_fixture(16 * 1024 * 1024, 2048, std::time::Duration::from_secs(120));
        let (competing_root, competing_census) = census(&root, &mut competing_budget).await;
        let competing = revalidate_pending_basis_at(
            &competing_root,
            competing_census,
            &published_descriptor,
            deadline,
        )
        .await
        .unwrap();
        assert!(competing.is_maintenance_pending());
        assert!(!competing.is_persisted());
        assert!(competing.tables().is_none());
        assert!(competing.stale_managed_manifest().is_none());
        assert_eq!(
            competing
                .census()
                .artifact("PRD-001")
                .unwrap()
                .body
                .as_ref(),
            "new\n"
        );
    }

    #[cfg(feature = "semantic-search")]
    #[tokio::test]
    async fn published_nfkc_ligature_windows_roundtrip_with_repeated_offsets() {
        use super::super::facade::{MaintainCapability, maintain_index};
        use crate::embed::tokenizer::{self, testing};

        const REPO: &str = crate::constellation::jobs::DEFAULT_MODEL_REPO;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let snapshot = cache
            .path()
            .join(format!("models--{}", REPO.replace('/', "--")))
            .join("snapshots/rev-nfkc-ligature");
        testing::write_snapshot(&snapshot, 16).unwrap();

        // Exercise the production metadata loader and tokenizer with Unicode
        // NFKC normalization, which can emit multiple tokens for one source
        // character and consequently repeat the final byte offset.
        let tokenizer_json = snapshot.join("tokenizer.json");
        let mut tokenizer_value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&tokenizer_json).unwrap()).unwrap();
        tokenizer_value["normalizer"] = serde_json::json!({"type": "NFKC"});
        std::fs::write(
            &tokenizer_json,
            serde_json::to_vec(&tokenizer_value).unwrap(),
        )
        .unwrap();

        std::fs::create_dir(root.join("prds")).unwrap();
        std::fs::write(
            root.join("prds/PRD-001.md"),
            "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Ligature\n---\nﬀ\n",
        )
        .unwrap();

        tokenizer::with_test_layout_cache(cache.path().to_path_buf(), async {
            let deadline = Instant::now() + std::time::Duration::from_secs(120);
            let mut budget = CaptureBudget::until(deadline);
            let opened = OpenedSourceRoot::open_registered(&root, &mut budget).unwrap();
            let capability = MaintainCapability::from_opened_root(root.clone(), opened).unwrap();
            maintain_index(&capability, CaptureLimits::default(), deadline)
                .await
                .unwrap();

            let mut budget = CaptureBudget::for_fixture(
                16 * 1024 * 1024,
                2048,
                std::time::Duration::from_secs(120),
            );
            let (opened, captured) = census(&root, &mut budget).await;
            let basis = select_source_basis_at(&opened, captured, &mut budget)
                .await
                .unwrap();
            assert!(
                basis.is_persisted(),
                "the published basis must remain usable"
            );

            let artifact = basis.census().artifact("PRD-001").unwrap();
            assert_eq!(artifact.body.as_ref(), "ﬀ\n");
            let manifest = basis.manifest().expect("persisted basis has manifest");
            let mut windows: Vec<_> = manifest
                .section_bindings
                .iter()
                .filter(|binding| binding.parent_key == artifact.canonical_key)
                .map(|binding| (binding.ordinal, binding.byte_start, binding.byte_end))
                .collect();
            windows.sort_unstable_by_key(|(ordinal, _, _)| *ordinal);
            assert_eq!(
                windows,
                [(0, 0, 3), (1, 3, 3), (2, 3, 4)],
                "NFKC-expanded ligature tokens retain the producer's repeated byte offset"
            );
        })
        .await;
    }

    #[cfg(feature = "semantic-search")]
    #[tokio::test]
    async fn published_normalized_newline_windows_roundtrip_at_heading_boundary() {
        use super::super::facade::{MaintainCapability, maintain_index};
        use crate::embed::tokenizer::{self, testing};

        const REPO: &str = crate::constellation::jobs::DEFAULT_MODEL_REPO;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let snapshot = cache
            .path()
            .join(format!("models--{}", REPO.replace('/', "--")))
            .join("snapshots/rev-normalized-newline");
        testing::write_whitespace_snapshot(&snapshot, 9).unwrap();

        // This supported WordLevel/WhitespaceSplit fixture expands one source
        // newline into adjacent tokens with the same original byte range.
        let tokenizer_json = snapshot.join("tokenizer.json");
        let mut tokenizer_value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&tokenizer_json).unwrap()).unwrap();
        tokenizer_value["normalizer"] = serde_json::json!({
            "type": "Replace",
            "pattern": {"String": "\n"},
            "content": " a b"
        });
        tokenizer_value["post_processor"] = serde_json::Value::Null;
        std::fs::write(
            &tokenizer_json,
            serde_json::to_vec(&tokenizer_value).unwrap(),
        )
        .unwrap();

        std::fs::create_dir(root.join("prds")).unwrap();
        std::fs::write(
            root.join("prds/PRD-001.md"),
            "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Boundary\n---\nIntro\n\n## H\nok\n",
        )
        .unwrap();

        tokenizer::with_test_layout_cache(cache.path().to_path_buf(), async {
            let deadline = Instant::now() + std::time::Duration::from_secs(120);
            let mut budget = CaptureBudget::until(deadline);
            let opened = OpenedSourceRoot::open_registered(&root, &mut budget).unwrap();
            let capability = MaintainCapability::from_opened_root(root.clone(), opened).unwrap();
            maintain_index(&capability, CaptureLimits::default(), deadline)
                .await
                .unwrap();

            let mut budget = CaptureBudget::for_fixture(
                16 * 1024 * 1024,
                2048,
                std::time::Duration::from_secs(120),
            );
            let (opened, captured) = census(&root, &mut budget).await;
            let basis = select_source_basis_at(&opened, captured, &mut budget)
                .await
                .unwrap();
            assert!(
                basis.is_persisted(),
                "the same published generation must be readable"
            );

            let artifact = basis.census().artifact("PRD-001").unwrap();
            let boundary = artifact.body.find("## H").unwrap();
            let mut windows: Vec<_> = basis
                .manifest()
                .unwrap()
                .section_bindings
                .iter()
                .filter(|binding| binding.parent_key == artifact.canonical_key)
                .map(|binding| (binding.ordinal, binding.byte_start, binding.byte_end))
                .collect();
            windows.sort_unstable_by_key(|(ordinal, _, _)| *ordinal);
            let zero_at_boundary = windows
                .iter()
                .position(|(_, start, end)| *start == boundary && *end == boundary)
                .expect("normalized newline creates the preamble's zero-width tail window");
            assert!(
                windows[zero_at_boundary + 1..]
                    .iter()
                    .any(|(_, start, end)| *start == boundary && *end > boundary),
                "the next Markdown span must follow the zero-width preamble window"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn fully_invalid_config_is_visible_without_inventing_a_profile() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::write(
            root.join("config.yaml"),
            b"embedding:\n  chunk_size: wrong\n",
        )
        .unwrap();
        let mut budget = CaptureBudget::default();
        let (opened, captured) = census(&root, &mut budget).await;
        let basis = select_source_basis_at(&opened, captured, &mut budget)
            .await
            .unwrap();
        assert!(basis.config_error().is_some());
        assert!(basis.tables().is_none());
        assert!(!basis.is_persisted());
        assert_eq!(
            basis.census().config_bytes(),
            Some(&b"embedding:\n  chunk_size: wrong\n"[..])
        );
    }

    #[tokio::test]
    async fn unsupported_configured_semantic_model_is_not_silently_replaced() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::write(
            root.join("config.yaml"),
            b"embedding:\n  model: custom-model\n  chunk_size: 42\n",
        )
        .unwrap();
        let mut budget = CaptureBudget::default();
        let (opened, captured) = census(&root, &mut budget).await;
        let basis = select_source_basis_at(&opened, captured, &mut budget)
            .await
            .unwrap();
        assert_eq!(
            super::super::facade::rooted_semantic_prefix(&basis).unwrap(),
            42
        );
        assert!(super::super::facade::rooted_semantic_model(&basis).is_err());
        assert!(!root.join("lance").exists());
    }

    #[cfg(feature = "semantic-search")]
    #[tokio::test]
    async fn stale_source_with_matching_tokenizer_layout_rejects_zero_section_bindings() {
        use super::super::facade::{MaintainCapability, maintain_index};

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("prds")).unwrap();
        std::fs::write(
            root.join("prds/PRD-001.md"),
            "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: One\n---\nbody\n",
        )
        .unwrap();
        let sibling = root.join("prds/PRD-002.md");
        std::fs::write(
            &sibling,
            "---\nid: PRD-002\nkind: prd\nstatus: draft\ntitle: Sibling\n---\nold\n",
        )
        .unwrap();

        let tokenizer_free_cache = tempfile::tempdir().unwrap();
        crate::embed::tokenizer::with_test_layout_cache(
            tokenizer_free_cache.path().to_path_buf(),
            async {
                let deadline = Instant::now() + std::time::Duration::from_secs(120);
                let mut budget = CaptureBudget::until(deadline);
                let opened = OpenedSourceRoot::open_registered(&root, &mut budget).unwrap();
                let capability =
                    MaintainCapability::from_opened_root(root.clone(), opened).unwrap();
                maintain_index(&capability, CaptureLimits::default(), deadline)
                    .await
                    .unwrap();
                let current_bytes = std::fs::read(root.join("lance/CURRENT.json")).unwrap();
                let descriptor: CurrentDescriptor = serde_json::from_slice(&current_bytes).unwrap();
                let manifest_path = root.join("lance").join(&descriptor.manifest_path);
                let manifest: GenerationManifest =
                    serde_json::from_slice(&std::fs::read(&manifest_path).unwrap()).unwrap();
                assert!(
                    manifest.section_bindings.is_empty(),
                    "a tokenizer-free publication has no section bindings"
                );
            },
        )
        .await;

        let tokenizer_cache = tempfile::tempdir().unwrap();
        let snapshot = tokenizer_cache
            .path()
            .join(format!(
                "models--{}",
                super::super::jobs::DEFAULT_MODEL_REPO.replace('/', "--")
            ))
            .join("snapshots/read-selection-fixture");
        std::fs::create_dir_all(&snapshot).unwrap();
        crate::embed::tokenizer::testing::write_snapshot(&snapshot, 2000).unwrap();
        crate::embed::tokenizer::with_test_layout_cache(
            tokenizer_cache.path().to_path_buf(),
            async {
                let resolution =
                    crate::embed::tokenizer::resolve_layout(super::super::jobs::DEFAULT_MODEL_REPO);
                assert!(resolution.tokenizer().is_some());
                let layout_fingerprint = resolution.layout().fingerprint();
                let mut budget = CaptureBudget::for_fixture(
                    16 * 1024 * 1024,
                    2048,
                    std::time::Duration::from_secs(120),
                );
                let (opened, initial_census) = census(&root, &mut budget).await;
                let (config_digest, initial_source_digest) =
                    initial_census.managed_digests(&layout_fingerprint);

                let index = root.join("lance");
                let current_path = index.join("CURRENT.json");
                let mut descriptor: CurrentDescriptor =
                    serde_json::from_slice(&std::fs::read(&current_path).unwrap()).unwrap();
                let manifest_path = index.join(&descriptor.manifest_path);
                let mut manifest: GenerationManifest =
                    serde_json::from_slice(&std::fs::read(&manifest_path).unwrap()).unwrap();
                manifest.section_bindings.clear();
                manifest.config_digest.clone_from(&config_digest);
                manifest
                    .source_set_digest
                    .clone_from(&initial_source_digest);
                let manifest_bytes = serde_json::to_vec(&manifest).unwrap();
                std::fs::write(&manifest_path, &manifest_bytes).unwrap();
                descriptor.config_digest = config_digest;
                descriptor.source_set_digest = initial_source_digest.clone();
                descriptor.manifest_sha256 = super::super::sha256_hex(&manifest_bytes);
                std::fs::write(&current_path, serde_json::to_vec(&descriptor).unwrap()).unwrap();

                std::fs::write(
                    &sibling,
                    "---\nid: PRD-002\nkind: prd\nstatus: draft\ntitle: Sibling\n---\nchanged\n",
                )
                .unwrap();
                let mut stale_budget = CaptureBudget::for_fixture(
                    16 * 1024 * 1024,
                    2048,
                    std::time::Duration::from_secs(120),
                );
                let (stale_root, stale_census) = census(&root, &mut stale_budget).await;
                assert!(stale_census.is_complete());
                let (stale_config_digest, stale_source_digest) =
                    stale_census.managed_digests(&layout_fingerprint);
                assert_eq!(stale_config_digest, descriptor.config_digest);
                assert_ne!(stale_source_digest, initial_source_digest);

                let error = revalidate_ordinary_basis_at(
                    &stale_root,
                    stale_census,
                    &descriptor,
                    Instant::now() + std::time::Duration::from_secs(30),
                )
                .await
                .unwrap_err();
                assert!(
                    matches!(
                        &error,
                        ConstellationError::IndexGenerationUnavailable { detail }
                            if detail.contains("published sections are missing")
                    ),
                    "the stale source must not turn a corrupt zero-section pin into pending: {error}"
                );
                drop(opened);
            },
        )
        .await;
    }

    #[cfg(feature = "semantic-search")]
    #[tokio::test]
    async fn stale_source_with_matching_layout_rejects_bad_section_fingerprint() {
        use super::super::facade::{MaintainCapability, maintain_index};

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("prds")).unwrap();
        std::fs::write(
            root.join("prds/PRD-001.md"),
            "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: One\n---\nbody\n",
        )
        .unwrap();
        let sibling = root.join("prds/PRD-002.md");
        std::fs::write(
            &sibling,
            "---\nid: PRD-002\nkind: prd\nstatus: draft\ntitle: Sibling\n---\nold\n",
        )
        .unwrap();

        let tokenizer_cache = tempfile::tempdir().unwrap();
        let snapshot = tokenizer_cache
            .path()
            .join(format!(
                "models--{}",
                super::super::jobs::DEFAULT_MODEL_REPO.replace('/', "--")
            ))
            .join("snapshots/read-selection-fingerprint-fixture");
        std::fs::create_dir_all(&snapshot).unwrap();
        crate::embed::tokenizer::testing::write_snapshot(&snapshot, 2000).unwrap();
        crate::embed::tokenizer::with_test_layout_cache(
            tokenizer_cache.path().to_path_buf(),
            async {
                let deadline = Instant::now() + std::time::Duration::from_secs(120);
                let mut maintenance_budget = CaptureBudget::for_fixture(
                    16 * 1024 * 1024,
                    2048,
                    std::time::Duration::from_secs(120),
                );
                let opened =
                    OpenedSourceRoot::open_registered(&root, &mut maintenance_budget).unwrap();
                let capability =
                    MaintainCapability::from_opened_root(root.clone(), opened).unwrap();
                maintain_index(&capability, CaptureLimits::default(), deadline)
                    .await
                    .unwrap();

                let resolution =
                    crate::embed::tokenizer::resolve_layout(super::super::jobs::DEFAULT_MODEL_REPO);
                let layout_fingerprint = resolution.layout().fingerprint();
                let wrong_layout_fingerprint = if layout_fingerprint == "a".repeat(64) {
                    "b".repeat(64)
                } else {
                    "a".repeat(64)
                };
                let index = root.join("lance");
                let current_path = index.join("CURRENT.json");
                let mut descriptor: CurrentDescriptor =
                    serde_json::from_slice(&std::fs::read(&current_path).unwrap()).unwrap();
                let manifest_path = index.join(&descriptor.manifest_path);
                let mut manifest: GenerationManifest =
                    serde_json::from_slice(&std::fs::read(&manifest_path).unwrap()).unwrap();
                let binding = manifest
                    .section_bindings
                    .iter_mut()
                    .find(|binding| binding.parent_key == "PRD-001")
                    .expect("tokenizer-backed publication has a section for PRD-001");
                assert_eq!(binding.layout_fingerprint, layout_fingerprint);
                binding
                    .layout_fingerprint
                    .clone_from(&wrong_layout_fingerprint);

                let manifest_bytes = serde_json::to_vec(&manifest).unwrap();
                std::fs::write(&manifest_path, &manifest_bytes).unwrap();
                descriptor.manifest_sha256 = super::super::sha256_hex(&manifest_bytes);
                std::fs::write(&current_path, serde_json::to_vec(&descriptor).unwrap()).unwrap();

                std::fs::write(
                    &sibling,
                    "---\nid: PRD-002\nkind: prd\nstatus: draft\ntitle: Sibling\n---\nchanged\n",
                )
                .unwrap();
                let mut stale_budget = CaptureBudget::for_fixture(
                    16 * 1024 * 1024,
                    2048,
                    std::time::Duration::from_secs(120),
                );
                let (stale_root, stale_census) = census(&root, &mut stale_budget).await;
                let (stale_config_digest, stale_source_digest) =
                    stale_census.managed_digests(&layout_fingerprint);
                assert_eq!(stale_config_digest, descriptor.config_digest);
                assert_ne!(stale_source_digest, descriptor.source_set_digest);

                let error = revalidate_ordinary_basis_at(
                    &stale_root,
                    stale_census,
                    &descriptor,
                    Instant::now() + std::time::Duration::from_secs(30),
                )
                .await
                .unwrap_err();
                assert!(
                    matches!(
                        &error,
                        ConstellationError::IndexGenerationUnavailable { detail }
                            if detail.contains("published section binding differs")
                    ),
                    "an unrelated source edit must not mask a corrupt pinned layout fingerprint: {error}"
                );
            },
        )
        .await;
    }

    #[cfg(feature = "semantic-search")]
    #[tokio::test]
    async fn changed_config_rejects_mixed_historical_section_layouts() {
        use super::super::facade::{MaintainCapability, maintain_index};

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("prds")).unwrap();
        std::fs::write(
            root.join("prds/PRD-001.md"),
            "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: One\n---\nbody\n",
        )
        .unwrap();
        std::fs::write(
            root.join("prds/PRD-002.md"),
            "---\nid: PRD-002\nkind: prd\nstatus: draft\ntitle: Two\n---\nother body\n",
        )
        .unwrap();

        let tokenizer_cache = tempfile::tempdir().unwrap();
        let snapshot = tokenizer_cache
            .path()
            .join(format!(
                "models--{}",
                super::super::jobs::DEFAULT_MODEL_REPO.replace('/', "--")
            ))
            .join("snapshots/read-selection-mixed-layout-fixture");
        std::fs::create_dir_all(&snapshot).unwrap();
        crate::embed::tokenizer::testing::write_snapshot(&snapshot, 2000).unwrap();
        crate::embed::tokenizer::with_test_layout_cache(
            tokenizer_cache.path().to_path_buf(),
            async {
                let deadline = Instant::now() + std::time::Duration::from_secs(120);
                let mut maintenance_budget = CaptureBudget::for_fixture(
                    16 * 1024 * 1024,
                    2048,
                    std::time::Duration::from_secs(120),
                );
                let opened =
                    OpenedSourceRoot::open_registered(&root, &mut maintenance_budget).unwrap();
                let capability =
                    MaintainCapability::from_opened_root(root.clone(), opened).unwrap();
                maintain_index(&capability, CaptureLimits::default(), deadline)
                    .await
                    .unwrap();

                let index = root.join("lance");
                let current_path = index.join("CURRENT.json");
                let mut descriptor: CurrentDescriptor =
                    serde_json::from_slice(&std::fs::read(&current_path).unwrap()).unwrap();
                let manifest_path = index.join(&descriptor.manifest_path);
                let mut manifest: GenerationManifest =
                    serde_json::from_slice(&std::fs::read(&manifest_path).unwrap()).unwrap();
                assert!(manifest.section_bindings.len() >= 2);

                let first_fingerprint = "a".repeat(64);
                let second_fingerprint = "b".repeat(64);
                for binding in &mut manifest.section_bindings {
                    binding.layout_fingerprint.clone_from(&first_fingerprint);
                }
                manifest
                    .section_bindings
                    .iter_mut()
                    .find(|binding| binding.parent_key == "PRD-002")
                    .expect("second pinned parent has a section binding")
                    .layout_fingerprint
                    .clone_from(&second_fingerprint);
                let manifest_bytes = serde_json::to_vec(&manifest).unwrap();
                std::fs::write(&manifest_path, &manifest_bytes).unwrap();
                descriptor.manifest_sha256 = super::super::sha256_hex(&manifest_bytes);
                std::fs::write(&current_path, serde_json::to_vec(&descriptor).unwrap()).unwrap();

                std::fs::write(
                    root.join("config.yaml"),
                    b"embedding:\n  model: bge-m3\n  chunk_size: 42\n",
                )
                .unwrap();
                let mut mixed_budget = CaptureBudget::for_fixture(
                    16 * 1024 * 1024,
                    2048,
                    std::time::Duration::from_secs(120),
                );
                let (mixed_root, mixed_census) = census(&root, &mut mixed_budget).await;
                let mixed_error =
                    select_ordinary_basis_at(&mixed_root, mixed_census, &mut mixed_budget)
                        .await
                        .unwrap_err();
                assert!(
                    matches!(
                        &mixed_error,
                        ConstellationError::IndexGenerationUnavailable { detail }
                            if detail.contains("disagree on layout fingerprint")
                    ),
                    "a valid config edit must not hide contradictory pinned layouts: {mixed_error}"
                );

                for binding in &mut manifest.section_bindings {
                    binding.layout_fingerprint.clone_from(&first_fingerprint);
                }
                let manifest_bytes = serde_json::to_vec(&manifest).unwrap();
                std::fs::write(&manifest_path, &manifest_bytes).unwrap();
                descriptor.manifest_sha256 = super::super::sha256_hex(&manifest_bytes);
                std::fs::write(&current_path, serde_json::to_vec(&descriptor).unwrap()).unwrap();

                let mut consistent_budget = CaptureBudget::for_fixture(
                    16 * 1024 * 1024,
                    2048,
                    std::time::Duration::from_secs(120),
                );
                let (consistent_root, consistent_census) =
                    census(&root, &mut consistent_budget).await;
                let historical = select_ordinary_basis_at(
                    &consistent_root,
                    consistent_census,
                    &mut consistent_budget,
                )
                .await
                .unwrap();
                assert!(!historical.is_persisted());
                assert!(!historical.is_maintenance_pending());
            },
        )
        .await;
    }

    #[cfg(feature = "semantic-search")]
    #[tokio::test]
    async fn stale_tokenizer_free_generation_rejects_source_entry_identity_mismatches() {
        use super::super::facade::{MaintainCapability, maintain_index};

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("prds")).unwrap();
        let source = root.join("prds/PRD-001.md");
        std::fs::write(
            &source,
            "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: One\n---\nold\n",
        )
        .unwrap();

        let tokenizer_free_cache = tempfile::tempdir().unwrap();
        crate::embed::tokenizer::with_test_layout_cache(
            tokenizer_free_cache.path().to_path_buf(),
            async {
                let deadline = Instant::now() + std::time::Duration::from_secs(120);
                let mut maintenance_budget = CaptureBudget::for_fixture(
                    16 * 1024 * 1024,
                    2048,
                    std::time::Duration::from_secs(120),
                );
                let opened =
                    OpenedSourceRoot::open_registered(&root, &mut maintenance_budget).unwrap();
                let capability =
                    MaintainCapability::from_opened_root(root.clone(), opened).unwrap();
                maintain_index(&capability, CaptureLimits::default(), deadline)
                    .await
                    .unwrap();

                let index = root.join("lance");
                let current_path = index.join("CURRENT.json");
                let mut descriptor: CurrentDescriptor =
                    serde_json::from_slice(&std::fs::read(&current_path).unwrap()).unwrap();
                let manifest_path = index.join(&descriptor.manifest_path);
                let mut manifest: GenerationManifest =
                    serde_json::from_slice(&std::fs::read(&manifest_path).unwrap()).unwrap();
                let mut initial_budget = CaptureBudget::for_fixture(
                    16 * 1024 * 1024,
                    2048,
                    std::time::Duration::from_secs(120),
                );
                let (initial_root, initial_census) = census(&root, &mut initial_budget).await;
                let initial = revalidate_ordinary_basis_at(
                    &initial_root,
                    initial_census.clone(),
                    &descriptor,
                    deadline,
                )
                .await
                .unwrap();
                assert!(initial.is_persisted());
                drop(initial);

                let mut zero_identity_manifest = manifest.clone();
                for entry in &mut zero_identity_manifest.source_entries {
                    entry.incarnation = 0;
                    entry.row_revision = 0;
                }
                let zero_identity_artifacts: Vec<_> = initial_census
                    .artifacts()
                    .iter()
                    .map(|canonical| {
                        let mut artifact = canonical
                            .as_ref()
                            .clone()
                            .into_configured(super::super::jobs::DEFAULT_BODY_PREFIX_CHARS);
                        artifact.incarnation = 0;
                        artifact.row_revision = 0;
                        Arc::new(artifact)
                    })
                    .collect();
                let zero_identity_batch = super::super::publisher::artifacts_batch(
                    &zero_identity_artifacts,
                    zero_identity_manifest.index_epoch,
                    &zero_identity_manifest.checkout_id,
                    &BTreeMap::new(),
                )
                .unwrap();
                let zero_identity_error =
                    super::super::publisher::verify_published_section_content(
                        &[],
                        std::slice::from_ref(zero_identity_batch.as_ref()),
                        &zero_identity_manifest,
                        &|| Ok(()),
                    )
                    .unwrap_err();
                assert!(
                    format!("{zero_identity_error:?}").contains("identity disagrees"),
                    "matching zero incarnation/revision values are still impossible: {zero_identity_error:?}"
                );

                assert!(manifest.section_bindings.is_empty());

                std::fs::write(
                    &source,
                    "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: One\n---\nnew\n",
                )
                .unwrap();
                let mut stale_budget = CaptureBudget::for_fixture(
                    16 * 1024 * 1024,
                    2048,
                    std::time::Duration::from_secs(120),
                );
                let (stale_root, stale_census) = census(&root, &mut stale_budget).await;
                let healthy = revalidate_pending_basis_at(
                    &stale_root,
                    stale_census.clone(),
                    &descriptor,
                    deadline,
                )
                .await
                .unwrap();
                assert!(healthy.is_maintenance_pending());
                assert!(!healthy.is_persisted());
                assert!(healthy.descriptor().is_none());
                assert!(healthy.tables().is_none());
                assert_eq!(
                    healthy.census().artifact("PRD-001").unwrap().body.as_ref(),
                    "new\n"
                );

                let entry = manifest
                    .source_entries
                    .iter_mut()
                    .find(|entry| entry.canonical_key == "PRD-001")
                    .expect("published manifest has the source entry");
                let pinned_row_revision = entry.row_revision;
                entry.row_revision += 1;
                let manifest_bytes = serde_json::to_vec(&manifest).unwrap();
                std::fs::write(&manifest_path, &manifest_bytes).unwrap();
                descriptor.manifest_sha256 = super::super::sha256_hex(&manifest_bytes);
                std::fs::write(&current_path, serde_json::to_vec(&descriptor).unwrap()).unwrap();
                let row_revision_error = revalidate_pending_basis_at(
                    &stale_root,
                    stale_census.clone(),
                    &descriptor,
                    deadline,
                )
                .await
                .unwrap_err();
                assert!(
                    matches!(
                        &row_revision_error,
                        ConstellationError::IndexGenerationUnavailable { detail }
                            if detail.contains("pinned artifact `PRD-001` identity disagrees")
                    ),
                    "a tokenizer-free stale pin with a mismatched row revision must be refused: {row_revision_error}"
                );

                let entry = manifest
                    .source_entries
                    .iter_mut()
                    .find(|entry| entry.canonical_key == "PRD-001")
                    .expect("published manifest has the source entry");
                entry.row_revision = pinned_row_revision;
                entry.relative_path = "prds/PRD-001-moved.md".into();
                let manifest_bytes = serde_json::to_vec(&manifest).unwrap();
                std::fs::write(&manifest_path, &manifest_bytes).unwrap();
                descriptor.manifest_sha256 = super::super::sha256_hex(&manifest_bytes);
                std::fs::write(&current_path, serde_json::to_vec(&descriptor).unwrap()).unwrap();
                let relative_path_error = revalidate_pending_basis_at(
                    &stale_root,
                    stale_census,
                    &descriptor,
                    deadline,
                )
                .await
                .unwrap_err();
                assert!(
                    matches!(
                        &relative_path_error,
                        ConstellationError::IndexGenerationUnavailable { detail }
                            if detail.contains("pinned artifact `PRD-001` identity disagrees")
                    ),
                    "a stale pin with a manifest-only path change must be refused: {relative_path_error}"
                );
            },
        )
        .await;
    }

    #[tokio::test]
    async fn corrupt_current_precedes_full_config_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::write(
            root.join("config.yaml"),
            b"embedding:\n  chunk_size: wrong\n",
        )
        .unwrap();
        std::fs::create_dir(root.join("lance")).unwrap();
        std::fs::write(root.join("lance/CURRENT.json"), b"broken").unwrap();
        let mut budget = CaptureBudget::default();
        let (opened, captured) = census(&root, &mut budget).await;
        assert!(matches!(
            select_source_basis_at(&opened, captured, &mut budget).await,
            Err(ConstellationError::IndexGenerationUnavailable { .. })
        ));
    }
}
