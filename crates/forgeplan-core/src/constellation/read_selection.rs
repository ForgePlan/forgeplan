//! Selection of a canonical census against the same opened source root.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Component, Path};
use std::sync::Arc;
use std::time::Instant;

use super::capture::{CanonicalSourceCapture, CaptureBudget};
use super::lance_tables::{ConfinedReadTables, open_table_at_version_confined};
use super::manifest::{BootstrapState, CurrentDescriptor, GenerationManifest, ProtocolMarker};
use super::read_backend::{ConfinedReadBackend, ReadStage};
use super::source_root::{DirRead, DirReadFile, OpenedSourceRoot};
use super::{ConstellationError, storage};

fn unavailable(detail: impl Into<String>) -> ConstellationError {
    ConstellationError::IndexGenerationUnavailable {
        detail: detail.into(),
    }
}

/// A stage-guard failure carrying `TimedOut` means the selection reached
/// its deadline — the same typed `source_busy` an exhausted capture
/// reports. Every other guard failure keeps its unavailable shape.
fn stage_error(error: std::io::Error, context: &str) -> ConstellationError {
    if error.kind() == std::io::ErrorKind::TimedOut {
        ConstellationError::SourceBusy {
            attempts: 1,
            elapsed_ms: 0,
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

/// One verified observation. It contains no write or maintenance capability.
pub struct SelectedSourceBasis {
    root: OpenedSourceRoot,
    census: Arc<CanonicalSourceCapture>,
    managed: Option<ManagedBasis>,
    matches_published: bool,
    config_error: Option<ConstellationError>,
}

impl std::fmt::Debug for SelectedSourceBasis {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SelectedSourceBasis")
            .field("census", &self.census)
            .field("persisted", &self.matches_published)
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
    pub fn manifest(&self) -> Option<&GenerationManifest> {
        self.managed
            .as_ref()
            .map(|managed| managed.manifest.as_ref())
    }

    /// The published basis an ordinary local read may refresh. An unmanaged
    /// workspace, incomplete census or invalid config must not gain an index.
    pub fn stale_managed_manifest(&self) -> Option<&GenerationManifest> {
        if self.is_persisted() || !self.census().is_complete() || self.config_error().is_some() {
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
        let mut budget = CaptureBudget::until(deadline);
        let selected = select_source_basis_at(&self.root, self.census.clone(), &mut budget).await?;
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
        .map_err(|error| stage_error(error, "selection expired"))?;
    let length = file
        .metadata()
        .map_err(|error| unavailable(format!("cannot stat index metadata: {error}")))?
        .len;
    stage
        .check()
        .map_err(|error| stage_error(error, "selection expired"))?;
    let mut result = Vec::new();
    let mut offset = 0u64;
    let mut chunk = [0u8; 64 * 1024];
    while offset < length {
        stage
            .check()
            .map_err(|error| stage_error(error, "selection expired"))?;
        let amount = (length - offset).min(chunk.len() as u64) as usize;
        let count = file
            .read_at(offset, &mut chunk[..amount])
            .map_err(|error| unavailable(format!("cannot read index metadata: {error}")))?;
        stage
            .check()
            .map_err(|error| stage_error(error, "selection expired"))?;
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
        .map_err(|error| stage_error(error, "cannot open index metadata"))
}

fn open_dir(
    dir: &DirRead,
    name: &OsStr,
    stage: &ReadStage,
) -> Result<Option<DirRead>, ConstellationError> {
    dir.open_dir_checked(name, &|| stage.check())
        .map_err(|error| stage_error(error, "cannot open index directory"))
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
        .map_err(|error| stage_error(error, "cannot enumerate index"))?;
    while let Some(name) = entries.next_checked(&|| stage.check()) {
        let name = name.map_err(|error| stage_error(error, "cannot enumerate index"))?;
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
            .map_err(|error| stage_error(error, "cannot enumerate generations"))?;
        while let Some(name) = entries.next_checked(&|| stage.check()) {
            let name = name.map_err(|error| stage_error(error, "cannot enumerate generations"))?;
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
        .map_err(|error| stage_error(error, "selection expired"))?;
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
) -> Result<(), ConstellationError> {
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
    super::publisher::verify_confined_pins(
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
    )
    .await
    .map_err(|error| unavailable(format!("physical pin verification failed: {error}")))?;
    Ok(())
}

async fn verify_matching_capture(
    census: &CanonicalSourceCapture,
    manifest: &GenerationManifest,
    tables: &ConfinedReadTables,
    prefix: usize,
    resolution: &crate::embed::tokenizer::LayoutResolution,
    stage: &ReadStage,
) -> Result<(), ConstellationError> {
    let by_key: BTreeMap<_, _> = manifest
        .source_entries
        .iter()
        .map(|entry| (entry.canonical_key.as_str(), entry))
        .collect();
    if by_key.len() != manifest.source_entries.len() || by_key.len() != census.artifacts().len() {
        return Err(unavailable(
            "published source membership differs from capture",
        ));
    }
    let mut artifacts = Vec::with_capacity(census.artifacts().len());
    for canonical in census.artifacts() {
        stage
            .check()
            .map_err(|error| stage_error(error, "selection expired"))?;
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
    artifacts.sort_by(|a, b| a.canonical_key.cmp(&b.canonical_key));
    let expected = super::publisher::artifacts_batch(
        &artifacts,
        manifest.index_epoch,
        &manifest.checkout_id,
        &BTreeMap::new(),
    )?;
    let schema = tables.artifacts.schema().await?;
    let batches = tables.artifacts.query_batches().await?;
    super::publisher::verify_payload_batches(
        "artifacts",
        &expected,
        &schema,
        &batches,
        false,
        false,
    )?;
    let edges = tables.relations.query_batches().await?;
    super::facade::verify_artifact_edge_batches(&edges, &artifacts)?;
    let mut sections = Vec::new();
    if let Some(tokenizer) = resolution.tokenizer() {
        let layout = resolution.layout();
        let budgets = crate::embed::tokenizer::TokenBudgets::resolve(&layout)
            .map_err(|error| unavailable(format!("invalid layout budgets: {error}")))?;
        for artifact in &artifacts {
            stage
                .check()
                .map_err(|error| stage_error(error, "selection expired"))?;
            sections.extend(super::capture::sections_for(artifact, tokenizer, &budgets)?);
        }
        super::capture::verify_bodies_are_fully_covered(&artifacts, &sections)?;
    }
    let expected = super::publisher::sections_batch_from_parts(
        &sections,
        &artifacts,
        &manifest.source_entries,
        &BTreeMap::new(),
    )?;
    let schema = tables.sections.schema().await?;
    let batches = tables.sections.query_batches().await?;
    super::publisher::verify_payload_batches(
        "sections", &expected, &schema, &batches, false, false,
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
        .map_err(|error| stage_error(error, "classification expired"))?;
    Ok(class)
}

/// Select the same-root census after verifying any managed publication.
pub async fn select_source_basis_at(
    root: &OpenedSourceRoot,
    census: Arc<CanonicalSourceCapture>,
    budget: &mut CaptureBudget,
) -> Result<SelectedSourceBasis, ConstellationError> {
    let deadline = budget.deadline();
    select_source_basis_impl(root, census, budget, deadline, false).await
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
    select_source_basis_impl(root, census, budget, deadline, true).await
}

async fn select_source_basis_impl(
    root: &OpenedSourceRoot,
    census: Arc<CanonicalSourceCapture>,
    budget: &mut CaptureBudget,
    source_deadline: Instant,
    allow_diagnostic: bool,
) -> Result<SelectedSourceBasis, ConstellationError> {
    if !census.matches_root(root) || !root.matches_request(census.workspace()) {
        return Err(ConstellationError::SourceUnavailable {
            detail: "capture and source root have different bindings".into(),
        });
    }
    let stage = Arc::new(ReadStage::new(source_deadline.min(budget.deadline())));
    let index = open_dir(root.dir(), OsStr::new("lance"), &stage)?;
    let Some(index) = index else {
        let config_error = full_prefix(&census).err();
        stage
            .check()
            .map_err(|error| stage_error(error, "selection expired"))?;
        stage.finish_selection();
        return Ok(SelectedSourceBasis {
            root: root.clone(),
            census,
            managed: None,
            matches_published: false,
            config_error,
        });
    };
    let marker = read_marker(&index, &stage)?;
    let current = read_current(&index, &stage)?;
    let Some(descriptor) = current else {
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
            .map_err(|error| stage_error(error, "selection expired"))?;
        stage.finish_selection();
        return Ok(SelectedSourceBasis {
            root: root.clone(),
            census,
            managed: None,
            matches_published: false,
            config_error,
        });
    };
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
    let (pin, manifest) = pin_manifest(&index, &descriptor, &stage, allow_diagnostic)?;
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
    verify_physical(&index_path, &marker, &descriptor, &manifest, &tables).await?;
    // Decode the same captured bytes only after CURRENT and physical pins.
    let config = full_prefix(&census);
    let mut matches_published = false;
    if let Ok(prefix) = config.as_ref() {
        stage
            .check()
            .map_err(|error| stage_error(error, "selection expired"))?;
        let resolution = crate::embed::tokenizer::resolve_layout(super::jobs::DEFAULT_MODEL_REPO);
        let (config_digest, source_digest) =
            census.managed_digests(&resolution.layout().fingerprint());
        let diagnostic_match = allow_diagnostic
            && manifest.is_diagnostic()
            && census.coverage() == manifest.coverage
            && census.diagnostic_inventory().as_deref()
                == Some(manifest.conflict_inventory.as_slice());
        matches_published = ((!manifest.is_diagnostic() && census.is_complete())
            || diagnostic_match)
            && config_digest == manifest.config_digest
            && source_digest == manifest.source_set_digest;
        if matches_published {
            verify_matching_capture(&census, &manifest, &tables, *prefix, &resolution, &stage)
                .await?;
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
    if index
        .identity()
        .map_err(|error| unavailable(format!("cannot identify opened index: {error}")))?
        != named_index
            .identity()
            .map_err(|error| unavailable(format!("cannot identify named index: {error}")))?
    {
        return Err(unavailable("index directory changed during selection"));
    }
    stage
        .check()
        .map_err(|error| stage_error(error, "selection expired"))?;
    stage.finish_selection();
    Ok(SelectedSourceBasis {
        root: root.clone(),
        census,
        managed: Some(ManagedBasis {
            _pin: pin,
            descriptor,
            manifest: Arc::new(manifest),
            _backend: backend,
            tables,
        }),
        matches_published,
        config_error: config.err(),
    })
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
    async fn federated_selection_reaching_its_explicit_deadline_is_typed_busy() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let mut budget = CaptureBudget::default();
        let (opened, captured) = census(&root, &mut budget).await;
        let expired = Instant::now() - std::time::Duration::from_millis(1);
        let error = select_federated_source_basis_at(&opened, captured, &mut budget, expired)
            .await
            .unwrap_err();
        assert!(
            matches!(error, ConstellationError::SourceBusy { .. }),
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
        let published = select_source_basis_at(&opened, captured, &mut budget)
            .await
            .unwrap();
        assert!(published.is_persisted());
        assert!(published.tables().is_some());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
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
        assert!(
            published
                .semantic_states(&["PRD-001", "PRD-001"], deadline)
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
        let moved = select_source_basis_at(&opened, captured, &mut budget)
            .await
            .unwrap();
        assert!(!moved.is_persisted());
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
        assert_eq!(moved.descriptor().unwrap(), published.descriptor().unwrap());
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
