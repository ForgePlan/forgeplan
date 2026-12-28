//! Stage 1 — federated reads over explicitly named `.forgeplan` sources.
//!
//! Registry selections retain opened source-root capabilities; explicit paths
//! use the separate ad-hoc binding. Each read selects a bounded canonical
//! census against that same root and verifies any published generation before
//! serving it. No read grants maintenance authority or triggers writes.
//!
//! Results name their source and the verified generation or captured
//! source-set digest. Unavailable sources are reported, never treated as
//! empty. Semantic state is exposed only from a matching verified generation.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::Serialize;

use super::capture::{CaptureBudget, CaptureLimits, CaptureRequest, DEFAULT_CAPTURE_BUDGET_MS};
use super::registry::SourceRole;
use super::{ConstellationError, DiagnosticCode, sha256_hex};

/// A `.forgeplan` directory named by the caller — the unit of federation.
///
/// The path must exist, canonicalize without crossing a symlink, and look
/// like a Forgeplan workspace (at least one artifact directory). Whether a
/// path that fails any of those is a per-source diagnostic or a fatal
/// error is the `role`/`mode` contract below: `Required` aborts a strict
/// query, `Optional` lands in `failures`.
#[derive(Debug, Clone)]
pub struct SourceSpec {
    pub path: PathBuf,
    /// Required or optional under the strict-query contract.
    pub role: SourceRole,
    /// Registration-time descriptor identity; absent only for explicit
    /// ad-hoc sources or legacy registry rows that must fail closed.
    pub expected_root_binding: Option<String>,
}

impl SourceSpec {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            role: SourceRole::Required,
            expected_root_binding: None,
        }
    }

    pub fn new_optional(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            role: SourceRole::Optional,
            expected_root_binding: None,
        }
    }

    pub fn with_role(mut self, role: SourceRole) -> Self {
        self.role = role;
        self
    }

    pub(crate) fn with_expected_root_binding(mut self, binding: Option<String>) -> Self {
        self.expected_root_binding = binding;
        self
    }
}

/// How a read treats a source that cannot answer.
///
/// `Strict` is the default on every surface: a `required` source that
/// fails aborts the query with [`ConstellationError::SourceUnavailable`]
/// — no envelope, so nothing reads like a complete answer. `AllowPartial`
/// is the caller's explicit "take what answers" (`--allow-partial`,
/// `strict: false` over MCP): it demotes every source to optional for
/// that call, so failures land in `failures` and flip `partial`.
///
/// Snapshot reads never consult it — a lockfile's source set is frozen
/// at pin time and `skipped` entries are already the honest report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QueryMode {
    /// Required sources must answer or the query fails.
    #[default]
    Strict,
    /// Every source is treated as optional for this call.
    AllowPartial,
}

/// Whether `failure` aborts the read outright under `mode` — the single
/// place the "required source unavailable ⇒ strict error" rule lives, so
/// every `*_live` surface enforces it identically.
pub(crate) fn failure_is_fatal(spec: &SourceSpec, mode: QueryMode) -> bool {
    mode == QueryMode::Strict && spec.role == SourceRole::Required
}

/// The strict-mode error a required source's failure maps to.
pub(crate) fn source_unavailable(failure: &SourceFailure) -> ConstellationError {
    ConstellationError::SourceUnavailable {
        detail: format!(
            "required source {} is unavailable: {}",
            failure.path, failure.reason
        ),
    }
}

/// Identity of a source inside one answer — stable for a canonical path.
///
/// `source_id` is a digest of the canonical `.forgeplan` path, so the same
/// workspace reached through different spellings reports one identity and
/// two genuinely different checkouts report two — the ambiguity the spec
/// names (`ADR-001` in two projects must never merge).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SourceRef {
    pub source_id: String,
    pub path: String,
    /// `pinned` — answered from a published generation; `markdown` — read
    /// from canonical bytes because no generation exists.
    pub channel: SourceChannel,
    /// The version the answer was read at: a generation id when pinned, the
    /// capture's `sourceSetDigest` when reading markdown directly.
    pub version_key: String,
    /// Source-set content identity carried by the actual read. `None` for
    /// Git snapshots, whose immutable identity is `version_key`.
    #[serde(skip)]
    pub source_set_digest: Option<String>,
}

/// Which read channel produced a source's rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceChannel {
    /// Opened the published Constellation tables at the manifest's pinned
    /// versions — immutable, verified.
    Pinned,
    /// Parsed the canonical markdown on disk. Reflects files as captured
    /// now; never claims the durability guarantees of a published index.
    Markdown,
    /// Read from pinned Git objects (`git show` at a recorded OID) —
    /// stage-3 snapshot channel. As immutable as `pinned`, without needing
    /// a published Constellation index at all.
    PinnedGit,
}

impl SourceChannel {
    /// The short label CLI/MCP output prints per hit.
    pub fn channel_str(&self) -> &'static str {
        match self {
            Self::Pinned => "pinned",
            Self::Markdown => "markdown",
            Self::PinnedGit => "git",
        }
    }
}

/// Per-source outcome when the source could not be read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct SourceFailure {
    /// The path as the caller spelled it — there may be no canonical form.
    pub path: String,
    pub reason: String,
}

/// Presentation-only projection: paths in read DTOs are relative to their
/// selected source root. The root itself is `.`; source id and version retain
/// provenance without disclosing the host checkout path. Never use this
/// projection for opening or selecting a source.
pub fn public_source(source: &SourceRef) -> SourceRef {
    let mut public = source.clone();
    public.path = ".".into();
    public
}

/// Failure details can contain operating-system paths, so public read DTOs
/// retain the failure shape without disclosing those implementation details.
pub fn public_failure(_failure: &SourceFailure) -> SourceFailure {
    SourceFailure {
        path: ".".into(),
        reason: "source unavailable".into(),
    }
}

/// One search hit, stamped with the source that produced it.
#[derive(Debug, Clone, Serialize)]
pub struct FederatedHit {
    pub source: SourceRef,
    pub canonical_key: String,
    pub relative_path: String,
    pub conflicting: bool,
    pub display_id: Option<String>,
    pub title: String,
    pub kind: Option<String>,
    pub status: Option<String>,
    /// Stored `semantic_state` for pinned rows; `None` on the markdown
    /// channel — an unindexed workspace has no vector coverage to report,
    /// and inventing `unavailable` would describe a queue that does not exist.
    pub semantic_state: Option<String>,
}

/// Versioned, source-scoped lexical diagnostics independent of hit limits.
#[derive(Debug, Clone, Serialize)]
pub struct SearchDiagnostics {
    pub version: u8,
    pub sources: Vec<SearchSourceDiagnostics>,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchCoverage {
    Complete,
    Partial,
    Unavailable,
    Skipped,
}

#[derive(Debug, Clone, Serialize)]
pub struct SearchSourceDiagnostics {
    pub source_id: String,
    pub version: Option<String>,
    pub coverage: SearchCoverage,
    pub observed_group_count: usize,
    pub details_complete: bool,
    pub diagnostics: Vec<SearchDiagnostic>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "class", rename_all = "snake_case")]
pub enum SearchDiagnostic {
    CanonicalCollision {
        canonical_key: String,
        claimants: Vec<CollisionClaimant>,
        dedup_key: String,
        reference_coverage: &'static str,
        check_command: &'static str,
        check_context: &'static str,
        lookup_instruction: &'static str,
        filing_instruction: &'static str,
        repair_instruction: &'static str,
    },
    InvalidLinks {
        relative_path: String,
        detail: String,
    },
    IncompleteContent {
        relative_path: Option<String>,
        detail: String,
    },
    /// The source's capture or selection reached its deadline. A unit
    /// variant on purpose: the class is the whole diagnostic, so no path
    /// or raw I/O detail can leak through it.
    SourceBusy,
}

#[derive(Debug, Clone, Serialize)]
pub struct CollisionClaimant {
    pub relative_path: String,
    pub display_id: String,
}

pub(crate) fn collision_diagnostic(
    source_id: &str,
    canonical_key: String,
    mut claimants: Vec<CollisionClaimant>,
) -> SearchDiagnostic {
    claimants.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
    let identity = format!("constellation/canonical-collision/v1\0{source_id}\0{canonical_key}");
    SearchDiagnostic::CanonicalCollision {
        canonical_key,
        claimants,
        dedup_key: format!("canonical-collision:v1:{}", sha256_hex(identity.as_bytes())),
        reference_coverage: "not_checked",
        check_command: "forgeplan reconcile-ids --workspace . --check-only --json",
        check_context: "Run from the parent of the selected .forgeplan directory; other source layouts require a supported workspace path.",
        lookup_instruction: "Search the explicitly approved destination for this exact dedup_key; stop on failed lookup, conflicting matches, or unavailable uniqueness control.",
        filing_instruction: "Report only. File or update only with separate destination approval; reuse an existing match and require destination-enforced uniqueness or review.",
        repair_instruction: "An authorized operator may request reconcile-ids --plan-out; applying a fresh plan requires separate approval for the exact checkout and plan.",
    }
}

/// The envelope every federated read returns, success or partial.
#[derive(Debug)]
pub struct FederatedSearchOutcome {
    /// Sources that answered, with the version each answer was read at.
    pub sources: Vec<SourceRef>,
    /// Sources that did not. `partial` is true iff this is non-empty —
    /// "not read" is never folded into "no matches".
    pub failures: Vec<SourceFailure>,
    pub hits: Vec<FederatedHit>,
    pub diagnostics: SearchDiagnostics,
    pub truncated: bool,
    pub partial: bool,
}

impl SearchSourceDiagnostics {
    pub(crate) fn unavailable(source_id: String, version: Option<String>) -> Self {
        Self::unobserved(
            source_id,
            version,
            SearchCoverage::Unavailable,
            "source unavailable",
        )
    }

    pub(crate) fn skipped(source_id: String) -> Self {
        Self::unobserved(
            source_id,
            None,
            SearchCoverage::Skipped,
            "source was not pinned",
        )
    }

    /// A source whose own clock ran out: same unavailable coverage, but the
    /// typed `source_busy` class instead of a generic unavailable detail.
    pub(crate) fn busy(source_id: String) -> Self {
        Self {
            source_id,
            version: None,
            coverage: SearchCoverage::Unavailable,
            observed_group_count: 0,
            details_complete: false,
            diagnostics: vec![SearchDiagnostic::SourceBusy],
        }
    }

    fn unobserved(
        source_id: String,
        version: Option<String>,
        coverage: SearchCoverage,
        detail: &str,
    ) -> Self {
        Self {
            source_id,
            version,
            coverage,
            observed_group_count: 0,
            details_complete: false,
            diagnostics: vec![SearchDiagnostic::IncompleteContent {
                relative_path: None,
                detail: detail.into(),
            }],
        }
    }
}

pub(crate) fn checked_relative_path(path: &str) -> Result<String, ConstellationError> {
    if path.is_empty()
        || path.starts_with('/')
        || path.contains('\\')
        || path.contains('\0')
        || path
            .split('/')
            .next()
            .is_some_and(|part| part.contains(':'))
        || path
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err(ConstellationError::SourceUnavailable {
            detail: "artifact has an unsafe source-relative path".into(),
        });
    }
    Ok(path.to_string())
}

/// Shared resolution metadata, including sources scanned but not responsible
/// for the selected artifact. A failed source is never interpreted as a miss.
#[derive(Debug)]
pub struct FederatedReadMetadata {
    pub sources: Vec<SourceRef>,
    pub failures: Vec<SourceFailure>,
    pub partial: bool,
}
#[derive(Debug)]
pub struct FederatedArtifact {
    pub source: SourceRef,
    pub canonical_key: String,
    pub display_id: Option<String>,
    pub title: String,
    pub kind: Option<String>,
    pub status: Option<String>,
    pub body: String,
    pub relative_path: String,
    pub source_digest: String,
    pub semantic_state: Option<String>,
}

#[derive(Debug)]
pub enum FederatedGetResult {
    Found(Box<FederatedArtifact>),
    Ambiguous {
        sources: Vec<SourceRef>,
    },
    NotFound,
    /// An identity error; read metadata still proves every captured source
    /// before a scoped caller emits the complete set of ambiguity candidates.
    ResolveError(crate::artifact::canonical_key::ResolveError),
}

/// One artifact resolved across every named source, with completeness.
#[derive(Debug)]
pub struct FederatedGet {
    pub result: FederatedGetResult,
    pub read: FederatedReadMetadata,
}

// -- Resolution -------------------------------------------------------------

/// The `.forgeplan` directories capture iterates — imported lazily so this
/// module does not name a second artifact-dir contract.
fn looks_like_forgeplan_dir(dir: &Path) -> bool {
    crate::workspace::ARTIFACT_DIRS
        .iter()
        .any(|d| dir.join(d).is_dir())
}

/// Resolve ancestor aliases without following the final source-root entry.
/// The opened-root capability must still bind all subsequent reads.
pub(super) fn resolve_source(spec: &SourceSpec) -> Result<PathBuf, SourceFailure> {
    let spelled = spec.path.display().to_string();
    let meta = std::fs::symlink_metadata(&spec.path).map_err(|e| SourceFailure {
        path: spelled.clone(),
        reason: format!("cannot stat the source root: {e}"),
    })?;
    if meta.file_type().is_symlink() {
        return Err(SourceFailure {
            path: spelled,
            reason: "the source root is a symlink; aliases are refused at the boundary".into(),
        });
    }
    if !meta.is_dir() {
        return Err(SourceFailure {
            path: spelled,
            reason: "source root is not a directory".into(),
        });
    }
    let leaf = spec.path.file_name().ok_or_else(|| SourceFailure {
        path: spelled.clone(),
        reason: "the source root has no final component".into(),
    })?;
    let parent = spec
        .path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let canonical = parent
        .canonicalize()
        .map_err(|e| SourceFailure {
            path: spelled.clone(),
            reason: format!("cannot canonicalize the source parent: {e}"),
        })?
        .join(leaf);
    if !looks_like_forgeplan_dir(&canonical) {
        return Err(SourceFailure {
            path: spelled,
            reason: format!(
                "{} does not look like a .forgeplan workspace (no artifact directories)",
                canonical.display()
            ),
        });
    }
    Ok(canonical)
}

pub(crate) fn open_source_root(
    spec: &SourceSpec,
    budget: &mut CaptureBudget,
) -> Result<(PathBuf, super::source_root::OpenedSourceRoot), SourceFailure> {
    let failure = |error: ConstellationError| SourceFailure {
        path: spec.path.display().to_string(),
        reason: error.to_string(),
    };
    budget
        .snapshot_source()
        .check_read_admission()
        .map_err(failure)?;
    let canonical = spec.path.clone();
    let root = super::source_root::OpenedSourceRoot::open_registered(&canonical, budget)
        .map_err(failure)?;
    let expected = spec
        .expected_root_binding
        .as_deref()
        .ok_or_else(|| SourceFailure {
            path: spec.path.display().to_string(),
            reason: "registered source has no physical-root binding; explicitly rebind it".into(),
        })?;
    let actual = root.persistent_identity().map_err(|error| SourceFailure {
        path: spec.path.display().to_string(),
        reason: format!("cannot identify registered source root: {error}"),
    })?;
    if actual != expected {
        return Err(SourceFailure {
            path: spec.path.display().to_string(),
            reason: "registered source root changed; explicitly rebind it".into(),
        });
    }
    Ok((canonical, root))
}

pub(crate) fn open_ad_hoc_source_root(
    spec: &SourceSpec,
    budget: &mut CaptureBudget,
) -> Result<(PathBuf, super::source_root::OpenedSourceRoot), SourceFailure> {
    budget
        .snapshot_source()
        .check_read_admission()
        .map_err(|error| SourceFailure {
            path: spec.path.display().to_string(),
            reason: error.to_string(),
        })?;
    let canonical = resolve_source(spec)?;
    let root = super::source_root::OpenedSourceRoot::open_registered(&canonical, budget).map_err(
        |error| SourceFailure {
            path: spec.path.display().to_string(),
            reason: error.to_string(),
        },
    )?;
    Ok((canonical, root))
}

/// Registry-selected sources bound to the roots actually opened at selection.
/// This read-only context is not maintenance or write authority.
#[derive(Debug, Clone)]
pub struct RegisteredSources {
    pub(crate) bindings: Vec<RegisteredSourceBinding>,
}

impl RegisteredSources {
    /// Read opening tokens using the already-bound roots and one operation budget.
    ///
    /// One entry per binding, in order: the captured source-set digest and
    /// source id, or the standardized diagnostic code — `source_busy` for
    /// exhausted capture or selection time, `source_unavailable` for every
    /// other detection. A source that cannot answer never yields a version,
    /// and the vector's length and order always match the bindings.
    pub async fn version_tokens(
        &self,
        budget: &mut CaptureBudget,
    ) -> Vec<Result<(String, String), DiagnosticCode>> {
        let mut tokens = Vec::with_capacity(self.bindings.len());
        for binding in &self.bindings {
            tokens.push(
                select_registered_source_typed(binding, budget)
                    .await
                    .map(|basis| {
                        (
                            basis.census().source_set_digest().to_string(),
                            source_id_for(&binding.spec.path),
                        )
                    })
                    .map_err(|failed| failed.token_code()),
            );
        }
        tokens
    }

    /// Narrow an already-bound selection without reopening any root.
    pub fn matching(&self, qualifier: &str) -> Self {
        Self {
            bindings: self
                .bindings
                .iter()
                .filter(|binding| {
                    let path = binding.spec.path.display().to_string();
                    path.contains(qualifier) || {
                        let id = source_id_for(&binding.spec.path);
                        id == qualifier || id.starts_with(qualifier)
                    }
                })
                .cloned()
                .collect(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.bindings.is_empty()
    }

    /// The exact bound specifications held by this selection, in read order.
    pub fn binding_specs(&self) -> impl Iterator<Item = (usize, &SourceSpec)> {
        self.bindings
            .iter()
            .map(|binding| (binding.binding_id, &binding.spec))
    }

    /// Reject duplicate paths and aliases of an already-opened physical root.
    pub fn has_unique_bound_sources(&self) -> bool {
        for (index, binding) in self.bindings.iter().enumerate() {
            let normalized = Self::normalized_source_path(&binding.spec.path);
            // Registered roots have already checked this identity against the
            // opened descriptor; reuse it instead of probing the filesystem.
            let physical = binding
                .root
                .as_ref()
                .ok()
                .and(binding.spec.expected_root_binding.as_deref());
            for previous in &self.bindings[..index] {
                if normalized == Self::normalized_source_path(&previous.spec.path)
                    || source_id_for(&binding.spec.path) == source_id_for(&previous.spec.path)
                {
                    return false;
                }
                let same_opened_root =
                    match (binding.root.as_ref().ok(), previous.root.as_ref().ok()) {
                        (Some(left), Some(right)) if left.same_binding(right) => true,
                        (Some(_), Some(_)) => {
                            physical.is_some()
                                && physical
                                    == previous
                                        .spec
                                        .expected_root_binding
                                        .as_deref()
                                        .filter(|_| previous.root.is_ok())
                        }
                        _ => false,
                    };
                if same_opened_root {
                    return false;
                }
            }
        }
        true
    }

    fn normalized_source_path(path: &Path) -> PathBuf {
        path.components().collect()
    }

    /// Capture only bindings not already attempted in this operation.
    pub async fn witness_unvisited(&self, budget: &mut CaptureBudget) {
        if !budget.source_witnesses_enabled() {
            return;
        }
        for binding in &self.bindings {
            if budget.source_witness_state(binding.binding_id)
                == super::capture::SourceWitnessState::Unvisited
            {
                let _ = select_registered_source_typed(binding, budget).await;
            }
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct RegisteredSourceBinding {
    pub(crate) binding_id: usize,
    pub(crate) spec: SourceSpec,
    pub(crate) root: Result<super::source_root::OpenedSourceRoot, SourceFailure>,
}

pub(crate) fn bind_registered_sources(
    specs: Vec<SourceSpec>,
    budget: &mut CaptureBudget,
) -> RegisteredSources {
    let bindings = specs
        .into_iter()
        .enumerate()
        .map(|(binding_id, spec)| {
            let root = open_source_root(&spec, budget).map(|(_, root)| root);
            RegisteredSourceBinding {
                binding_id,
                spec,
                root,
            }
        })
        .collect();
    RegisteredSources { bindings }
}

/// Bind explicitly supplied paths as ad-hoc roots, without registry authority.
pub(crate) fn bind_ad_hoc_sources(
    specs: &[SourceSpec],
    budget: &mut CaptureBudget,
) -> RegisteredSources {
    RegisteredSources {
        bindings: specs
            .iter()
            .cloned()
            .enumerate()
            .map(|(binding_id, mut spec)| {
                let root = match open_ad_hoc_source_root(&spec, budget) {
                    Ok((canonical, root)) => {
                        spec.path = canonical;
                        Ok(root)
                    }
                    Err(failure) => Err(failure),
                };
                RegisteredSourceBinding {
                    binding_id,
                    spec,
                    root,
                }
            })
            .collect(),
    }
}

/// A selection failure that keeps its typed error alongside the stable
/// per-source failure record, so live surfaces can tell an exhausted clock
/// from any other unavailability without matching diagnostic strings.
pub(crate) struct SelectedSourceFailure {
    pub(crate) failure: SourceFailure,
    pub(crate) error: ConstellationError,
    failure_class: Option<super::capture::CaptureFailureClass>,
}

impl SelectedSourceFailure {
    fn new(path: String, error: ConstellationError) -> Self {
        let failure = SourceFailure {
            path,
            reason: error.to_string(),
        };
        Self {
            failure,
            error,
            failure_class: None,
        }
    }

    fn with_capture_class(
        path: String,
        error: ConstellationError,
        failure_class: Option<super::capture::CaptureFailureClass>,
    ) -> Self {
        let mut failure = Self::new(path, error);
        failure.failure_class = failure_class;
        failure
    }

    fn invalid_configuration(path: String, error: ConstellationError) -> Self {
        Self::with_capture_class(
            path,
            error,
            Some(super::capture::CaptureFailureClass::InvalidConfiguration),
        )
    }

    /// The version-token wire code: exhausted time stays `source_busy`;
    /// every other detection standardizes to `source_unavailable`.
    fn token_code(&self) -> DiagnosticCode {
        match self.error.code() {
            DiagnosticCode::SourceBusy => DiagnosticCode::SourceBusy,
            _ => DiagnosticCode::SourceUnavailable,
        }
    }

    /// The strict-mode answer: a required source failure with the retryable
    /// `SourceBusy` diagnostic keeps its typed error (including deadline
    /// exhaustion); every other failure keeps the stable unavailable shape.
    fn into_strict_error(self) -> ConstellationError {
        if self.error.code() == DiagnosticCode::SourceBusy {
            self.error
        } else {
            source_unavailable(&self.failure)
        }
    }
}

/// Select one bound source under a single per-source deadline.
///
/// The deadline is computed once, at entry to this source's capture and
/// index selection, so both share one window of at most the ordinary
/// capture budget, clamped by the operation's remaining time. Attempt and
/// read quotas are untouched; the typed failure keeps whichever error the
/// capture or selection actually produced.
pub(crate) async fn select_registered_source_typed(
    binding: &RegisteredSourceBinding,
    budget: &mut CaptureBudget,
) -> Result<super::read_selection::SelectedSourceBasis, SelectedSourceFailure> {
    budget.begin_source_witness(binding.binding_id);
    let root = binding
        .root
        .as_ref()
        .map_err(|failure| SelectedSourceFailure {
            failure: failure.clone(),
            error: ConstellationError::SourceUnavailable {
                detail: failure.reason.clone(),
            },
            failure_class: None,
        })?;
    let now = Instant::now();
    let per_source = Duration::from_millis(DEFAULT_CAPTURE_BUDGET_MS);
    let source_deadline = budget.deadline().min(
        now.checked_add(per_source)
            .unwrap_or_else(|| budget.deadline()),
    );
    let path = binding.spec.path.display().to_string();
    let mut limits = CaptureLimits::default();
    limits.budget = limits
        .budget
        .min(source_deadline.saturating_duration_since(Instant::now()));
    let capture = super::capture::capture_canonical_census_at_with_budget_classified(
        &CaptureRequest::new(&binding.spec.path),
        limits,
        budget,
        root,
    )
    .await
    .map_err(|failure| {
        SelectedSourceFailure::with_capture_class(path.clone(), failure.error, failure.class)
    })?;
    let basis = super::read_selection::select_federated_source_basis_at(
        root,
        std::sync::Arc::new(capture),
        budget,
        source_deadline,
    )
    .await
    .map_err(|error| SelectedSourceFailure::new(path.clone(), error))?;
    // This surface has no compatible config-invalid diagnostic block. Refuse
    // rather than serving a view which looks as though configuration decoded.
    if let Some(error) = basis.config_error() {
        return Err(SelectedSourceFailure::invalid_configuration(
            path,
            error.clone(),
        ));
    }
    budget.record_source_witness(binding.binding_id, basis.census().source_set_digest());
    Ok(basis)
}

pub(crate) async fn select_registered_source(
    binding: &RegisteredSourceBinding,
    budget: &mut CaptureBudget,
) -> Result<super::read_selection::SelectedSourceBasis, SourceFailure> {
    select_registered_source_typed(binding, budget)
        .await
        .map_err(|failed| failed.failure)
}

pub(crate) fn registered_source_ref(
    binding: &RegisteredSourceBinding,
    basis: &super::read_selection::SelectedSourceBasis,
) -> SourceRef {
    let digest = basis.census().source_set_digest();
    SourceRef {
        source_id: source_id_for(&binding.spec.path),
        path: binding.spec.path.display().to_string(),
        channel: if basis.is_persisted() {
            SourceChannel::Pinned
        } else {
            SourceChannel::Markdown
        },
        version_key: if basis.is_persisted() {
            basis
                .descriptor()
                .expect("persisted selection has a descriptor")
                .generation_id
                .clone()
        } else {
            digest.to_owned()
        },
        source_set_digest: Some(digest.to_owned()),
    }
}

pub(crate) fn lexical_complete(capture: &super::capture::CanonicalSourceCapture) -> bool {
    capture.artifacts().len()
        + capture.conflict_artifacts().len()
        + capture.lexical_invalid_links().len()
        == capture.coverage().expected
        && capture.unusable().iter().all(|u| match u.code {
            super::DiagnosticCode::IdentityCollision => true,
            super::DiagnosticCode::InvalidLinks => capture
                .lexical_invalid_links()
                .iter()
                .any(|a| a.relative_path == u.relative_path),
            _ => false,
        })
}

pub(crate) fn source_id_for(canonical: &Path) -> String {
    format!(
        "src:{}",
        &sha256_hex(canonical.to_string_lossy().as_bytes())[..16]
    )
}

/// Whether a `KEY@qualifier` names this source.
///
/// Three forms are accepted, because all three are what an operator
/// actually writes: the stable `src:<hash>` id (exact or prefix), the
/// trailing path component (`@shared`), or a full path suffix. Anything
/// else simply does not match, and the caller reports the miss.
pub fn qualifier_matches(source_id: &str, source_path: &str, qualifier: &str) -> bool {
    if source_id == qualifier || source_id.starts_with(qualifier) {
        return true;
    }
    if source_path.ends_with(qualifier) {
        return true;
    }
    source_path
        .split(std::path::MAIN_SEPARATOR)
        .any(|segment| segment == qualifier)
}

/// The [`SourceRef::source_id`] a spec will report, if it resolves.
///
/// CLI uses this to match a user qualifier (`@src:ab12…` or a path
/// fragment) against named sources *before* reading — resolution failures
/// mean `None`, and the qualifier match then happens on what was spelled.
pub fn spec_source_id(spec: &SourceSpec) -> Option<String> {
    resolve_source(spec).ok().map(|c| source_id_for(&c))
}

// -- Qualified references (`KEY@qualifier`) ------------------------------------

/// Split a qualified reference into its artifact key and its source
/// qualifier: `ADR-001@src:b7d6…` → `("ADR-001", Some("src:b7d6…"))`.
///
/// The qualifier exists so a key claimed by two sources can be narrowed
/// to one — `ADR-001` in two projects must never merge. The split is
/// deliberately *syntactic only*: it accepts the first `@` as the
/// separator and returns no qualifier when either side would be empty,
/// so `a@`, `@b`, and a bare `ADR-001` all come back as
/// `(input, None)`. Which characters a qualifier may contain when the
/// ref is *written* is a separate, stricter question — see
/// [`crate::db::store::validate_link_target`].
///
/// A second `@` lands inside the qualifier (`a@b@c` → `("a",
/// Some("b@c"))`) — callers that store the ref validate the charset;
/// callers that only *match* it against sources can live with a
/// qualifier that will simply never match.
pub fn parse_qualified_ref(input: &str) -> (&str, Option<&str>) {
    match input.split_once('@') {
        Some((key, qualifier)) if !key.is_empty() && !qualifier.is_empty() => {
            (key, Some(qualifier))
        }
        _ => (input, None),
    }
}

/// The sources a `@qualifier` narrows to.
///
/// Two readings, the same pair `registry::find_source` uses for rebind
/// selectors and the read commands use for `KEY@q`:
///
/// * the qualifier is a **fragment of the source's spelled path** —
///   `@ws-b` names the source whose path contains `ws-b`;
/// * the qualifier **is or prefixes the source's live `src:` id** —
///   `@src:b7d6` names the source whose id begins that way.
///
/// [`spec_source_id`] resolves the id live, so a source that cannot be
/// read right now still answers to its path fragment but not to its
/// id — the qualifier-miss diagnostic is the caller's job; this helper
/// only answers "which of these match". Zero matches is a legitimate
/// answer, not an error.
pub fn specs_matching<'a>(specs: &'a [SourceSpec], qualifier: &str) -> Vec<&'a SourceSpec> {
    specs
        .iter()
        .filter(|spec| {
            spec.path.display().to_string().contains(qualifier)
                || spec_source_id(spec)
                    .as_deref()
                    .is_some_and(|sid| sid == qualifier || sid.starts_with(qualifier))
        })
        .collect()
}

/// Capture a live ad-hoc source's canonical identity through its held root.
pub async fn live_source_version(spec: &SourceSpec) -> Result<String, SourceFailure> {
    let mut budget = CaptureBudget::default();
    let selected = bind_ad_hoc_sources(std::slice::from_ref(spec), &mut budget);
    let basis = select_registered_source(&selected.bindings[0], &mut budget).await?;
    Ok(basis.census().source_set_digest().to_owned())
}

// -- The facade ---------------------------------------------------------------

/// Search a registry-selected set using only its held root capabilities.
pub async fn search_registered(
    selected: &RegisteredSources,
    query: &str,
    limit: usize,
    mode: QueryMode,
    budget: &mut CaptureBudget,
) -> Result<FederatedSearchOutcome, ConstellationError> {
    search_registered_inner(selected, query, limit, mode, budget, false).await
}

/// Read the same live federation once and return diagnostics for the CLI doctor.
pub async fn doctor_registered(
    selected: &RegisteredSources,
    budget: &mut CaptureBudget,
) -> Result<SearchDiagnostics, ConstellationError> {
    search_registered_inner(selected, "", 1, QueryMode::AllowPartial, budget, true)
        .await
        .map(|outcome| outcome.diagnostics)
}

async fn search_registered_inner(
    selected: &RegisteredSources,
    query: &str,
    limit: usize,
    mode: QueryMode,
    budget: &mut CaptureBudget,
    doctor_only: bool,
) -> Result<FederatedSearchOutcome, ConstellationError> {
    if limit == 0 {
        return Err(ConstellationError::Io {
            detail: "a federated search with limit 0 cannot return anything".into(),
        });
    }
    let mut sources = Vec::new();
    let mut failures = Vec::new();
    let mut hits = Vec::new();
    let mut diagnostics = Vec::new();
    let needle = query.to_lowercase();
    let candidate_limit = limit.saturating_add(1);
    for binding in &selected.bindings {
        let basis = match select_registered_source_typed(binding, budget).await {
            Ok(basis) => basis,
            Err(failed) => {
                if failure_is_fatal(&binding.spec, mode) {
                    return Err(failed.into_strict_error());
                }
                let source_id = source_id_for(Path::new(&failed.failure.path));
                let busy = failed.error.code() == DiagnosticCode::SourceBusy;
                let source_diagnostic = if doctor_only
                    && failed.failure_class
                        == Some(super::capture::CaptureFailureClass::InvalidConfiguration)
                {
                    SearchSourceDiagnostics::unobserved(
                        source_id,
                        None,
                        SearchCoverage::Unavailable,
                        "invalid workspace configuration",
                    )
                } else if busy {
                    SearchSourceDiagnostics::busy(source_id)
                } else {
                    SearchSourceDiagnostics::unavailable(source_id, None)
                };
                diagnostics.push(source_diagnostic);
                failures.push(failed.failure);
                continue;
            }
        };
        let capture = basis.census();
        let source = registered_source_ref(binding, &basis);
        let mut source_diagnostics = Vec::new();
        let mut incomplete = false;
        for item in capture.unusable() {
            match item.code {
                super::DiagnosticCode::IdentityCollision => {}
                super::DiagnosticCode::InvalidLinks
                    if capture
                        .lexical_invalid_links()
                        .iter()
                        .any(|a| a.relative_path == item.relative_path) =>
                {
                    source_diagnostics.push(SearchDiagnostic::InvalidLinks {
                        relative_path: checked_relative_path(&item.relative_path)?,
                        detail: "invalid links".into(),
                    });
                }
                _ => {
                    incomplete = true;
                    source_diagnostics.push(SearchDiagnostic::IncompleteContent {
                        relative_path: Some(checked_relative_path(&item.relative_path)?),
                        detail: "content unavailable".into(),
                    });
                }
            }
        }
        let retained = capture.artifacts().len()
            + capture.conflict_artifacts().len()
            + capture.lexical_invalid_links().len();
        if retained != capture.coverage().expected && !incomplete {
            incomplete = true;
            source_diagnostics.push(SearchDiagnostic::IncompleteContent {
                relative_path: None,
                detail: "source census is incomplete".into(),
            });
        }
        if incomplete {
            let failure = SourceFailure {
                path: source.path.clone(),
                reason: "one or more artifacts have unreadable lexical content".into(),
            };
            if failure_is_fatal(&binding.spec, mode) {
                return Err(source_unavailable(&failure));
            }
            failures.push(failure);
        }
        let mut groups = std::collections::BTreeMap::<String, Vec<CollisionClaimant>>::new();
        let mut local_hits = Vec::new();
        let remaining = candidate_limit.saturating_sub(hits.len());
        let mut observe = |key: &str,
                           id: &str,
                           title: &str,
                           kind: &str,
                           status: &str,
                           body: &str,
                           path: &str|
         -> Result<(), ConstellationError> {
            let relative_path = checked_relative_path(path)?;
            groups
                .entry(key.to_owned())
                .or_default()
                .push(CollisionClaimant {
                    relative_path: relative_path.clone(),
                    display_id: id.to_owned(),
                });
            if local_hits.len() < remaining
                && [key, id, title, body]
                    .iter()
                    .any(|value| value.to_lowercase().contains(&needle))
            {
                local_hits.push(FederatedHit {
                    source: source.clone(),
                    canonical_key: key.to_owned(),
                    relative_path,
                    conflicting: false,
                    display_id: Some(id.to_owned()),
                    title: title.to_owned(),
                    kind: Some(kind.to_owned()),
                    status: Some(status.to_owned()),
                    semantic_state: None,
                });
            }
            Ok(())
        };
        let mut views: Vec<(&str, &str, &str, &str, &str, &str, &str)> = Vec::new();
        for a in capture
            .artifacts()
            .iter()
            .chain(capture.conflict_artifacts())
        {
            views.push((
                &a.canonical_key,
                &a.display_id,
                &a.title,
                &a.kind,
                &a.status,
                &a.body,
                &a.relative_path,
            ));
        }
        for a in capture.lexical_invalid_links() {
            views.push((
                &a.canonical_key,
                &a.display_id,
                &a.title,
                &a.kind,
                &a.status,
                &a.body,
                &a.relative_path,
            ));
        }
        views.sort_unstable_by(|a, b| a.6.cmp(b.6));
        for (key, id, title, kind, status, body, path) in views {
            observe(key, id, title, kind, status, body, path)?;
        }
        if basis.is_persisted() && !local_hits.is_empty() {
            let keys: Vec<&str> = local_hits
                .iter()
                .map(|hit| hit.canonical_key.as_str())
                .collect();
            let states = match basis.semantic_states(&keys, budget.deadline()).await {
                Ok(states) => states,
                Err(error) => {
                    let failure = SourceFailure {
                        path: source.path.clone(),
                        reason: error.to_string(),
                    };
                    if failure_is_fatal(&binding.spec, mode) {
                        return Err(source_unavailable(&failure));
                    }
                    diagnostics.push(SearchSourceDiagnostics::unavailable(
                        source_id_for(Path::new(&failure.path)),
                        None,
                    ));
                    failures.push(failure);
                    continue;
                }
            };
            for hit in &mut local_hits {
                hit.semantic_state = states
                    .get(&hit.canonical_key)
                    .map(|state| state.as_str().to_owned());
            }
        }
        let mut conflicts = std::collections::BTreeSet::new();
        for (key, claimants) in groups.into_iter().filter(|(_, claims)| claims.len() > 1) {
            conflicts.insert(key.clone());
            source_diagnostics.push(collision_diagnostic(&source.source_id, key, claimants));
        }
        for hit in &mut local_hits {
            hit.conflicting = conflicts.contains(&hit.canonical_key);
        }
        hits.extend(local_hits);
        diagnostics.push(SearchSourceDiagnostics {
            source_id: source.source_id.clone(),
            version: Some(source.version_key.clone()),
            coverage: if incomplete {
                SearchCoverage::Partial
            } else {
                SearchCoverage::Complete
            },
            observed_group_count: conflicts.len(),
            details_complete: !incomplete,
            diagnostics: source_diagnostics,
        });
        sources.push(source);
    }
    let truncated = hits.len() > limit;
    hits.truncate(limit);
    Ok(FederatedSearchOutcome {
        partial: !failures.is_empty(),
        sources,
        failures,
        hits,
        diagnostics: SearchDiagnostics {
            version: 1,
            sources: diagnostics,
        },
        truncated,
    })
}

/// Search every named source at whatever honest channel it offers.
///
/// A source with a published Constellation index answers from the pinned
/// generation; a source without one is parsed from canonical markdown.
/// Sources are queried in order, hits are interleaved as returned, and
/// `partial` tells the caller some sources did not answer — the spec's
/// rule that an unreadable source must not read as an empty corpus.
///
/// `mode` draws the line between "partial" and "refused": under
/// [`QueryMode::Strict`] a failed `required` source aborts the whole
/// search with [`ConstellationError::SourceUnavailable`] — or with a
/// `source_busy` diagnostic when that source ran out of time; under
/// [`QueryMode::AllowPartial`] — or for an `optional` source
/// in any mode — the failure is a named `failures` entry (busy sources
/// additionally carry the typed `source_busy` diagnostic) and the answer
/// is `partial`.
pub async fn federated_search(
    specs: &[SourceSpec],
    query: &str,
    limit: usize,
    mode: QueryMode,
) -> Result<FederatedSearchOutcome, ConstellationError> {
    let mut budget = CaptureBudget::default();
    let selected = bind_ad_hoc_sources(specs, &mut budget);
    search_registered(&selected, query, limit, mode, &mut budget).await
}

/// Resolve an artifact against the exact roots held by a registry selection.
pub async fn get_registered(
    selected: &RegisteredSources,
    key_or_id: &str,
    mode: QueryMode,
    budget: &mut CaptureBudget,
) -> Result<FederatedGet, ConstellationError> {
    use crate::artifact::canonical_key::{ArtifactCandidate, resolve_artifact};
    if key_or_id.trim().is_empty() {
        return Err(ConstellationError::Resolve(
            crate::artifact::canonical_key::ResolveError::InvalidSelector {
                input: key_or_id.to_owned(),
            },
        ));
    }
    let mut found = Vec::<FederatedArtifact>::new();
    let mut sources = Vec::new();
    let mut failures = Vec::new();
    let mut errors = Vec::new();
    for binding in &selected.bindings {
        let basis = match select_registered_source_typed(binding, budget).await {
            Ok(basis) => basis,
            Err(failed) => {
                if failure_is_fatal(&binding.spec, mode) {
                    return Err(failed.into_strict_error());
                }
                failures.push(failed.failure);
                continue;
            }
        };
        let capture = basis.census();
        let incomplete = !lexical_complete(capture);
        if incomplete {
            let failure = SourceFailure {
                path: binding.spec.path.display().to_string(),
                reason: "canonical source capture has unreadable content".into(),
            };
            if failure_is_fatal(&binding.spec, mode) {
                return Err(source_unavailable(&failure));
            }
            failures.push(failure);
            continue;
        }
        let source = registered_source_ref(binding, &basis);
        let mut candidates = Vec::new();
        for a in capture
            .artifacts()
            .iter()
            .chain(capture.conflict_artifacts())
        {
            candidates.push(ArtifactCandidate {
                canonical_key: a.canonical_key.clone(),
                display_id: a.display_id.clone(),
                title: a.title.clone(),
                relative_path: checked_relative_path(&a.relative_path)?.into(),
            });
        }
        for a in capture.lexical_invalid_links() {
            candidates.push(ArtifactCandidate {
                canonical_key: a.canonical_key.clone(),
                display_id: a.display_id.clone(),
                title: a.title.clone(),
                relative_path: checked_relative_path(&a.relative_path)?.into(),
            });
        }
        sources.push(source.clone());
        let resolved = match resolve_artifact(key_or_id, &candidates) {
            Ok(value) => value,
            Err(error) => {
                errors.push(qualify_resolve_candidates(error, &source.source_id));
                continue;
            }
        };
        if let Some(resolved) = resolved {
            let semantic_state = if basis.is_persisted() {
                match basis
                    .semantic_states(
                        &[resolved.identity.canonical_key.as_str()],
                        budget.deadline(),
                    )
                    .await
                {
                    Ok(states) => states
                        .get(&resolved.identity.canonical_key)
                        .map(|state| state.as_str().to_owned()),
                    Err(error) => {
                        let failure = SourceFailure {
                            path: source.path.clone(),
                            reason: error.to_string(),
                        };
                        if failure_is_fatal(&binding.spec, mode) {
                            return Err(source_unavailable(&failure));
                        }
                        sources.pop();
                        failures.push(failure);
                        continue;
                    }
                }
            } else {
                None
            };
            let path = resolved.relative_path.to_string_lossy();
            if let Some(a) = capture
                .artifacts()
                .iter()
                .chain(capture.conflict_artifacts())
                .find(|a| a.relative_path == path.as_ref())
            {
                found.push(FederatedArtifact {
                    source,
                    canonical_key: a.canonical_key.clone(),
                    display_id: Some(a.display_id.clone()),
                    title: a.title.clone(),
                    kind: Some(a.kind.clone()),
                    status: Some(a.status.clone()),
                    body: a.body.to_string(),
                    relative_path: a.relative_path.clone(),
                    source_digest: a.source_digest.clone(),
                    semantic_state: semantic_state.clone(),
                });
            } else if let Some(a) = capture
                .lexical_invalid_links()
                .iter()
                .find(|a| a.relative_path == path.as_ref())
            {
                found.push(FederatedArtifact {
                    source,
                    canonical_key: a.canonical_key.clone(),
                    display_id: Some(a.display_id.clone()),
                    title: a.title.clone(),
                    kind: Some(a.kind.clone()),
                    status: Some(a.status.clone()),
                    body: a.body.to_string(),
                    relative_path: a.relative_path.clone(),
                    source_digest: a.source_digest.clone(),
                    semantic_state,
                });
            }
        }
    }
    let result = if let Some(error) = merge_get_resolve_errors(
        errors,
        found.iter().map(|a| ArtifactCandidate {
            canonical_key: a.canonical_key.clone(),
            display_id: a.display_id.clone().unwrap_or_default(),
            title: a.title.clone(),
            relative_path: PathBuf::from(&a.source.source_id).join(&a.relative_path),
        }),
    ) {
        FederatedGetResult::ResolveError(error)
    } else if found.len() > 1 {
        FederatedGetResult::Ambiguous {
            sources: found.iter().map(|a| a.source.clone()).collect(),
        }
    } else if let Some(artifact) = found.pop() {
        FederatedGetResult::Found(Box::new(artifact))
    } else {
        FederatedGetResult::NotFound
    };
    Ok(FederatedGet {
        result,
        read: FederatedReadMetadata {
            partial: !failures.is_empty(),
            sources,
            failures,
        },
    })
}

/// Read one canonical key across every named source.
///
/// Two checkouts may legitimately carry the same `ADR-001`; `Ambiguous`
/// names them all and the caller qualifies the ref. Successful and
/// ambiguous outcomes retain full scan metadata so an unread source
/// cannot make the result appear complete.
///
/// Under [`QueryMode::Strict`] a failed `required` source aborts the get
/// from inside the scan — before `Found`/`Ambiguous` is considered.
/// `AllowPartial` and failed optional sources preserve named failures and
/// mark the returned metadata partial.
pub async fn federated_get(
    specs: &[SourceSpec],
    key_or_id: &str,
    mode: QueryMode,
) -> Result<FederatedGet, ConstellationError> {
    let mut budget = CaptureBudget::default();
    let selected = bind_ad_hoc_sources(specs, &mut budget);
    get_registered(&selected, key_or_id, mode, &mut budget).await
}

/// Preserve identity diagnostics as identity errors, not source availability
/// failures. The source id prefixes each candidate path so candidates remain
/// distinguishable without exposing an absolute source path.
pub(super) fn qualify_resolve_candidates(
    error: crate::artifact::canonical_key::ResolveError,
    source_id: &str,
) -> crate::artifact::canonical_key::ResolveError {
    use crate::artifact::canonical_key::ResolveError;

    let qualify = |candidates: Vec<crate::artifact::canonical_key::ArtifactCandidate>| {
        candidates
            .into_iter()
            .map(|mut candidate| {
                candidate.relative_path = PathBuf::from(source_id).join(candidate.relative_path);
                candidate
            })
            .collect()
    };
    match error {
        ResolveError::Ambiguous { input, candidates } => ResolveError::Ambiguous {
            input,
            candidates: qualify(candidates),
        },
        ResolveError::ConflictingCanonicalKey { key, candidates } => {
            ResolveError::ConflictingCanonicalKey {
                key,
                candidates: qualify(candidates),
            }
        }
        ResolveError::IncompleteCapture { message } => ResolveError::IncompleteCapture {
            message: format!("source {source_id}: {message}"),
        },
        other => other,
    }
}

/// Preserve the primary typed failure while completing an ambiguity with all
/// source-local claims and successful matches. Normal reads never materialize
/// the candidate iterator.
pub(super) fn merge_get_resolve_errors(
    errors: Vec<crate::artifact::canonical_key::ResolveError>,
    found: impl IntoIterator<Item = crate::artifact::canonical_key::ArtifactCandidate>,
) -> Option<crate::artifact::canonical_key::ResolveError> {
    use crate::artifact::canonical_key::ResolveError;

    let mut errors = errors.into_iter();
    let mut error = errors.next()?;
    if let ResolveError::Ambiguous { candidates, .. } = &mut error {
        for next in errors {
            match next {
                ResolveError::Ambiguous {
                    candidates: extra, ..
                }
                | ResolveError::ConflictingCanonicalKey {
                    candidates: extra, ..
                } => candidates.extend(extra),
                _ => {}
            }
        }
        candidates.extend(found);
        candidates.sort_by(|a, b| {
            a.canonical_key
                .cmp(&b.canonical_key)
                .then_with(|| a.relative_path.cmp(&b.relative_path))
        });
    }
    Some(error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::constellation::capture::CaptureLimits;
    use crate::constellation::facade::{MaintainCapability, maintain_index, resume_admission};
    use crate::workspace::ARTIFACT_DIRS;
    use tempfile::TempDir;

    /// A `.forgeplan` directory with the given `(dir, filename, markdown)`
    /// artifacts. The tempdir itself plays the `.forgeplan` role — same
    /// convention the facade tests use.
    fn workspace_with(files: &[(&str, &str, &str)]) -> TempDir {
        let tmp = TempDir::new().unwrap();
        for dir in ARTIFACT_DIRS {
            std::fs::create_dir_all(tmp.path().join(dir)).unwrap();
        }
        for (dir, name, body) in files {
            std::fs::write(tmp.path().join(dir).join(name), body).unwrap();
        }
        tmp
    }

    fn artifact(id: &str, kind: &str, title: &str, body: &str) -> String {
        format!("---\nid: {id}\nkind: {kind}\nstatus: draft\ntitle: {title}\n---\n\n{body}\n")
    }

    async fn publish(tmp: &TempDir) {
        resume_admission();
        let workspace = tmp.path().canonicalize().unwrap();
        let mut budget = crate::constellation::capture::CaptureBudget::default();
        let opened = crate::constellation::source_root::OpenedSourceRoot::open_registered(
            &workspace,
            &mut budget,
        )
        .unwrap();
        let capability = MaintainCapability::from_opened_root(workspace, opened).unwrap();
        maintain_index(
            &capability,
            CaptureLimits::default(),
            std::time::Instant::now() + std::time::Duration::from_secs(120),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn search_answers_two_sources_on_their_own_channels() {
        // One indexed source answers from its pinned generation; the other
        // has no index and answers from parsed markdown. Both hits carry a
        // source identity that tells the two apart.
        let indexed = workspace_with(&[(
            "adrs",
            "ADR-010-cache.md",
            &artifact("ADR-010", "adr", "Cache policy", "sharedterm lives here"),
        )]);
        publish(&indexed).await;
        let markdown = workspace_with(&[(
            "prds",
            "PRD-010-ingest.md",
            &artifact("PRD-010", "prd", "Ingest", "sharedterm appears too"),
        )]);
        // A read must not create files, locks or markers in the source —
        // spec stage 1: "без изменений исходников". Snapshot the tree.
        let listing_before: Vec<String> = walkdir::WalkDir::new(markdown.path())
            .into_iter()
            .filter_map(|e| e.ok())
            .map(|e| e.path().display().to_string())
            .collect();

        let outcome = federated_search(
            &[
                SourceSpec::new(indexed.path()),
                SourceSpec::new(markdown.path()),
            ],
            "sharedterm",
            10,
            QueryMode::Strict,
        )
        .await
        .unwrap();

        assert!(!outcome.partial, "{:?}", outcome.failures);
        assert_eq!(outcome.sources.len(), 2);
        assert_eq!(outcome.hits.len(), 2);
        let mut channels: Vec<SourceChannel> =
            outcome.hits.iter().map(|h| h.source.channel).collect();
        channels.sort_by_key(|c| *c as u8);
        assert_eq!(
            channels,
            vec![SourceChannel::Pinned, SourceChannel::Markdown]
        );
        assert_ne!(
            outcome.hits[0].source.source_id, outcome.hits[1].source.source_id,
            "two workspaces must never collapse into one source identity"
        );
        // The markdown channel's version key is a capture digest, not a
        // generation id — callers can tell which channel answered.
        let md_hit = outcome
            .hits
            .iter()
            .find(|h| h.source.channel == SourceChannel::Markdown)
            .unwrap();
        assert!(!md_hit.source.version_key.is_empty());
        assert_eq!(md_hit.semantic_state, None);

        let listing_after: Vec<String> = walkdir::WalkDir::new(markdown.path())
            .into_iter()
            .filter_map(|e| e.ok())
            .map(|e| e.path().display().to_string())
            .collect();
        assert_eq!(
            listing_before, listing_after,
            "a federated read must not write into the source workspace"
        );
    }

    #[tokio::test]
    async fn an_unreadable_source_is_reported_not_folded_into_empty() {
        let good = workspace_with(&[(
            "specs",
            "SPEC-001-a.md",
            &artifact("SPEC-001", "spec", "Spec", "needle"),
        )]);

        // The dead source is optional — a required one would abort the
        // strict read, which is the *other* arm of the contract.
        let outcome = federated_search(
            &[
                SourceSpec::new(good.path()),
                SourceSpec::new_optional("/definitely/not/a/workspace"),
            ],
            "needle",
            10,
            QueryMode::Strict,
        )
        .await
        .unwrap();

        assert!(outcome.partial);
        assert_eq!(outcome.failures.len(), 1);
        assert_eq!(outcome.hits.len(), 1);
        assert_eq!(outcome.hits[0].canonical_key, "SPEC-001");
    }

    fn registered_fixture_source(path: &Path) -> SourceSpec {
        use crate::constellation::registry;

        let mut registry = registry::ConstellationRegistry::default();
        registry::create(&mut registry, "fixture").unwrap();
        registry::add_source(&mut registry, "fixture", path, SourceRole::Required).unwrap();
        registry::named_sources(&registry, "fixture")
            .unwrap()
            .pop()
            .unwrap()
    }

    #[tokio::test]
    async fn version_tokens_keep_order_and_type_busy_versus_unavailable() {
        let good = workspace_with(&[(
            "adrs",
            "ADR-001-a.md",
            &artifact("ADR-001", "adr", "One", "needle"),
        )]);
        let live = registered_fixture_source(good.path());
        let source_id = source_id_for(&live.path);
        let missing = live.path.join("missing-workspace");
        let specs = vec![live, SourceSpec::new(missing)];
        // Binding runs under a healthy budget; the token reads below run
        // under separate budgets so exhaustion can be simulated exactly.
        let mut binding_budget = CaptureBudget::for_live_federation(specs.len());
        let selected = bind_registered_sources(specs, &mut binding_budget);

        let mut healthy = CaptureBudget::for_live_federation(2);
        let tokens = selected.version_tokens(&mut healthy).await;
        assert_eq!(tokens.len(), 2, "one entry per binding, in order");
        let first = tokens[0].as_ref().expect("healthy source yields a version");
        assert!(!first.0.is_empty(), "Ok carries the census digest");
        assert_eq!(first.1, source_id);
        assert_eq!(
            tokens[1].as_ref().unwrap_err(),
            &DiagnosticCode::SourceUnavailable
        );

        // `until(now)` leaves no remaining time: the healthy source's
        // capture is out of clock and must be typed busy, while the
        // source that failed detection stays unavailable.
        let mut exhausted = CaptureBudget::until(std::time::Instant::now());
        let tokens = selected.version_tokens(&mut exhausted).await;
        assert_eq!(tokens.len(), 2);
        assert_eq!(tokens[0].as_ref().unwrap_err(), &DiagnosticCode::SourceBusy);
        assert_eq!(
            tokens[1].as_ref().unwrap_err(),
            &DiagnosticCode::SourceUnavailable
        );
    }

    #[tokio::test]
    async fn exhausted_time_fails_strict_search_busy_and_lands_typed_in_partial() {
        let good = workspace_with(&[(
            "adrs",
            "ADR-001-a.md",
            &artifact("ADR-001", "adr", "One", "needle"),
        )]);
        let live = registered_fixture_source(good.path());
        let source_id = source_id_for(&live.path);
        let source_path = live.path.display().to_string();
        let missing = live.path.join("missing-workspace");
        let specs = vec![live, SourceSpec::new_optional(missing)];
        let mut binding_budget = CaptureBudget::for_live_federation(specs.len());
        let selected = bind_registered_sources(specs, &mut binding_budget);

        // Strict: the required source is out of time, so the whole search
        // is refused with the typed busy error, not unavailable.
        let mut exhausted = CaptureBudget::until(std::time::Instant::now());
        let strict =
            search_registered(&selected, "needle", 10, QueryMode::Strict, &mut exhausted).await;
        assert!(
            matches!(
                &strict,
                Err(error) if error.code() == DiagnosticCode::SourceBusy
            ),
            "deadline exhaustion must retain the typed busy diagnostic: {strict:?}"
        );

        let mut exhausted = CaptureBudget::until(std::time::Instant::now());
        let strict_get =
            get_registered(&selected, "ADR-001", QueryMode::Strict, &mut exhausted).await;
        assert!(
            matches!(
                &strict_get,
                Err(error) if error.code() == DiagnosticCode::SourceBusy
            ),
            "strict get must preserve busy/deadline classification: {strict_get:?}"
        );

        let mut exhausted = CaptureBudget::until(std::time::Instant::now());
        let partial_get = get_registered(
            &selected,
            "ADR-001",
            QueryMode::AllowPartial,
            &mut exhausted,
        )
        .await
        .unwrap();
        assert!(partial_get.read.partial);
        assert!(partial_get.read.failures.iter().any(|failure| {
            failure.path == source_path && failure.reason.starts_with("source_busy")
        }));

        // Permissive: the same exhaustion is a named failure carrying the
        // typed `source_busy` class, with no path or raw I/O in the detail.
        let mut exhausted = CaptureBudget::until(std::time::Instant::now());
        let outcome = search_registered(
            &selected,
            "needle",
            10,
            QueryMode::AllowPartial,
            &mut exhausted,
        )
        .await
        .unwrap();
        assert!(outcome.partial);
        assert_eq!(outcome.failures.len(), 2);
        assert!(outcome.hits.is_empty(), "busy sources never yield hits");
        let busy = outcome
            .diagnostics
            .sources
            .iter()
            .find(|source| source.source_id == source_id)
            .expect("the timed-out source is named");
        assert!(matches!(busy.coverage, SearchCoverage::Unavailable));
        assert!(matches!(
            busy.diagnostics.as_slice(),
            [SearchDiagnostic::SourceBusy]
        ));
        let busy_failure = outcome
            .failures
            .iter()
            .find(|failure| failure.path == source_path)
            .expect("the timed-out source is recorded as failed");
        assert!(
            busy_failure.reason.starts_with("source_busy"),
            "{}",
            busy_failure.reason
        );
    }

    #[tokio::test]
    async fn the_hit_limit_does_not_hide_a_later_source_failure() {
        let good = workspace_with(&[(
            "adrs",
            "ADR-001-a.md",
            &artifact("ADR-001", "adr", "First decision", "needle"),
        )]);
        let missing = good.path().join("missing-workspace");
        for (role, mode, fatal) in [
            (SourceRole::Required, QueryMode::Strict, true),
            (SourceRole::Optional, QueryMode::Strict, false),
            (SourceRole::Required, QueryMode::AllowPartial, false),
        ] {
            let result = federated_search(
                &[
                    SourceSpec::new(good.path()),
                    SourceSpec::new(&missing).with_role(role),
                ],
                "needle",
                1,
                mode,
            )
            .await;
            if fatal {
                assert!(
                    matches!(result, Err(ConstellationError::SourceUnavailable { .. })),
                    "a later required source must fail strict search even after the hit limit: {result:?}"
                );
            } else {
                let outcome = result.unwrap();
                assert!(outcome.partial);
                assert_eq!(outcome.failures.len(), 1);
                assert_eq!(outcome.failures[0].path, missing.display().to_string());
                assert_eq!(outcome.hits.len(), 1);
                assert_eq!(outcome.hits[0].canonical_key, "ADR-001");
            }
        }
    }

    #[tokio::test]
    async fn a_full_hit_budget_still_reports_later_healthy_sources() {
        let first = workspace_with(&[(
            "adrs",
            "ADR-001-a.md",
            &artifact("ADR-001", "adr", "First decision", "needle"),
        )]);
        let later = workspace_with(&[(
            "adrs",
            "ADR-002-b.md",
            &artifact("ADR-002", "adr", "Later decision", "needle"),
        )]);
        let outcome = federated_search(
            &[SourceSpec::new(first.path()), SourceSpec::new(later.path())],
            "needle",
            1,
            QueryMode::Strict,
        )
        .await
        .unwrap();
        assert!(!outcome.partial);
        assert!(outcome.failures.is_empty());
        let source_paths: Vec<_> = outcome.sources.iter().map(|s| s.path.as_str()).collect();
        let first_path = first.path().canonicalize().unwrap().display().to_string();
        let later_path = later.path().canonicalize().unwrap().display().to_string();
        assert_eq!(source_paths, [first_path.as_str(), later_path.as_str()]);
        assert_eq!(outcome.hits.len(), 1);
        assert_eq!(outcome.hits[0].canonical_key, "ADR-001");
        assert!(outcome.truncated, "the later match exceeds the hit budget");
    }

    #[tokio::test]
    async fn truncation_distinguishes_an_exact_limit_from_an_extra_match() {
        for (second_body, truncated) in [("other text", false), ("needle", true)] {
            let source = workspace_with(&[
                (
                    "adrs",
                    "ADR-001-a.md",
                    &artifact("ADR-001", "adr", "First decision", "needle"),
                ),
                (
                    "adrs",
                    "ADR-002-b.md",
                    &artifact("ADR-002", "adr", "Later decision", second_body),
                ),
            ]);
            let outcome = federated_search(
                &[SourceSpec::new(source.path())],
                "needle",
                1,
                QueryMode::Strict,
            )
            .await
            .unwrap();
            assert_eq!(outcome.hits.len(), 1);
            assert_eq!(outcome.hits[0].canonical_key, "ADR-001");
            assert_eq!(outcome.truncated, truncated);
        }
    }

    #[tokio::test]
    async fn get_is_ambiguous_when_two_sources_claim_one_key() {
        // Two checkouts legitimately carrying ADR-001 must never merge —
        // the caller sees both claimers and qualifies the ref.
        let a = workspace_with(&[(
            "adrs",
            "ADR-001-a.md",
            &artifact("ADR-001", "adr", "Alpha decision", "alpha body"),
        )]);
        let b = workspace_with(&[(
            "adrs",
            "ADR-001-b.md",
            &artifact("ADR-001", "adr", "Beta decision", "beta body"),
        )]);

        let result = federated_get(
            &[SourceSpec::new(a.path()), SourceSpec::new(b.path())],
            "ADR-001",
            QueryMode::Strict,
        )
        .await
        .unwrap();

        match result.result {
            FederatedGetResult::Ambiguous { sources } => {
                assert_eq!(sources.len(), 2);
                assert_ne!(sources[0].source_id, sources[1].source_id);
                assert_eq!(result.read.sources.len(), 2);
                assert!(!result.read.partial);
            }
            other => panic!("two claimers must be ambiguous, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn single_source_get_preserves_conflict_candidates_and_multi_source_isolation() {
        let conflicted = workspace_with(&[
            (
                "prds",
                "PRD-001-a.md",
                &artifact("PRD-001", "prd", "Alpha", "a"),
            ),
            (
                "prds",
                "PRD-001-b.md",
                &artifact("PRD-001", "prd", "Beta", "b"),
            ),
            (
                "prds",
                "PRD-002-unrelated.md",
                &artifact("PRD-002", "prd", "Unrelated", "unrelated body"),
            ),
        ]);
        let healthy = workspace_with(&[(
            "prds",
            "PRD-001-c.md",
            &artifact("PRD-001", "prd", "Healthy", "c"),
        )]);
        let read = federated_get(
            &[SourceSpec::new(conflicted.path())],
            "PRD-001",
            QueryMode::Strict,
        )
        .await
        .unwrap();
        match read.result {
            FederatedGetResult::ResolveError(
                crate::artifact::canonical_key::ResolveError::ConflictingCanonicalKey {
                    key,
                    candidates,
                },
            ) => {
                assert_eq!(key, "PRD-001");
                assert_eq!(candidates.len(), 2);
                assert!(candidates.iter().any(|candidate| {
                    candidate.title == "Alpha"
                        && candidate
                            .relative_path
                            .to_string_lossy()
                            .starts_with("src:")
                }));
                assert!(candidates.iter().any(|candidate| candidate.title == "Beta"));
                assert_eq!(read.read.sources.len(), 1);
            }
            other => panic!("expected typed source conflict, got {other:?}"),
        }

        let unrelated = federated_get(
            &[SourceSpec::new(conflicted.path())],
            "PRD-002",
            QueryMode::Strict,
        )
        .await
        .unwrap();
        assert!(
            matches!(unrelated.result, FederatedGetResult::Found(a) if a.body.contains("unrelated body"))
        );

        for specs in [
            vec![
                SourceSpec::new(conflicted.path()),
                SourceSpec::new(healthy.path()),
            ],
            vec![
                SourceSpec::new_optional(conflicted.path()),
                SourceSpec::new(healthy.path()),
            ],
        ] {
            match federated_get(&specs, "PRD-001", QueryMode::Strict).await {
                Ok(read) => match read.result {
                    FederatedGetResult::ResolveError(
                        crate::artifact::canonical_key::ResolveError::ConflictingCanonicalKey {
                            candidates,
                            ..
                        },
                    ) => {
                        assert_eq!(candidates.len(), 2);
                        assert!(candidates.iter().all(|candidate| {
                            candidate
                                .relative_path
                                .to_string_lossy()
                                .starts_with("src:")
                        }));
                        assert_eq!(read.read.sources.len(), 2);
                    }
                    other => panic!("expected typed source conflict, got {other:?}"),
                },
                Err(error) => panic!(
                    "known identity conflicts must remain typed and prevent an unqualified hit: {error:?}"
                ),
            }
        }
    }

    #[tokio::test]
    async fn markdown_get_refuses_a_shared_alias_but_accepts_each_key() {
        let first = "---\nid: PRD-001\nslug: prd-alpha\nkind: prd\nstatus: draft\ntitle: Alpha\n---\n\nalpha body\n";
        let second = "---\nid: PRD-001\nslug: prd-beta\nkind: prd\nstatus: draft\ntitle: Beta\n---\n\nbeta body\n";
        let source = workspace_with(&[("prds", "alpha.md", first), ("prds", "beta.md", second)]);
        let specs = [SourceSpec::new(source.path())];

        let ambiguous = federated_get(&specs, "PRD-001", QueryMode::Strict)
            .await
            .unwrap();
        assert!(matches!(
            ambiguous.result,
            FederatedGetResult::ResolveError(
                crate::artifact::canonical_key::ResolveError::Ambiguous { .. }
            )
        ));
        assert_eq!(ambiguous.read.sources.len(), 1);

        for (key, body) in [("prd-alpha", "alpha body"), ("prd-beta", "beta body")] {
            let result = federated_get(&specs, key, QueryMode::Strict).await.unwrap();
            match result.result {
                FederatedGetResult::Found(artifact) => {
                    assert_eq!(artifact.canonical_key, key);
                    assert_eq!(artifact.body.trim(), body);
                }
                other => panic!("canonical key must select one document: {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn get_reads_a_key_through_the_markdown_channel() {
        let tmp = workspace_with(&[(
            "notes",
            "NOTE-001-field.md",
            &artifact("NOTE-001", "note", "Field note", "the exact bytes"),
        )]);

        let result = federated_get(
            &[SourceSpec::new(tmp.path())],
            "NOTE-001",
            QueryMode::Strict,
        )
        .await
        .unwrap();

        match result.result {
            FederatedGetResult::Found(artifact) => {
                assert_eq!(artifact.source.channel, SourceChannel::Markdown);
                assert!(artifact.body.contains("the exact bytes"));
                assert_eq!(artifact.semantic_state, None);
                assert_eq!(
                    artifact.source.source_set_digest,
                    result.read.sources[0].source_set_digest
                );
            }
            other => panic!("expected Found, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn get_prefers_the_pinned_generation_when_it_exists() {
        let tmp = workspace_with(&[(
            "adrs",
            "ADR-020-pinned.md",
            &artifact("ADR-020", "adr", "Pinned", "stored body"),
        )]);
        publish(&tmp).await;

        let result = federated_get(&[SourceSpec::new(tmp.path())], "ADR-020", QueryMode::Strict)
            .await
            .unwrap();

        match result.result {
            FederatedGetResult::Found(artifact) => {
                assert_eq!(artifact.source.channel, SourceChannel::Pinned);
                assert_ne!(
                    artifact.source.version_key,
                    artifact.source.source_set_digest.as_deref().unwrap()
                );
                assert_eq!(result.read.sources.len(), 1);
                assert_eq!(
                    result.read.sources[0].source_set_digest,
                    artifact.source.source_set_digest
                );
            }
            other => panic!("expected Found, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_symlinked_source_root_is_refused() {
        let real = workspace_with(&[(
            "adrs",
            "ADR-030-a.md",
            &artifact("ADR-030", "adr", "Real", "body"),
        )]);
        // The alias lives inside its own tempdir — the shared system temp
        // dir would leak a stale `alias-link` between runs.
        let holder = TempDir::new().unwrap();
        let link = holder.path().join("alias-link");
        std::os::unix::fs::symlink(real.path(), &link).unwrap();

        // Optional role — a refused symlink boundary is a named failure,
        // not a fatal one, when the caller said the source may be absent.
        let outcome = federated_search(
            &[SourceSpec::new_optional(&link)],
            "body",
            10,
            QueryMode::Strict,
        )
        .await
        .unwrap();

        assert!(outcome.partial);
        assert_eq!(outcome.failures.len(), 1);
        assert!(outcome.failures[0].reason.contains("symlink"));
        assert!(outcome.hits.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn registered_source_does_not_follow_a_replaced_ancestor_alias() {
        let holder = TempDir::new().unwrap();
        let original = holder.path().join("original");
        let foreign = holder.path().join("foreign");
        std::fs::create_dir_all(original.join(".forgeplan/adrs")).unwrap();
        std::fs::create_dir_all(foreign.join(".forgeplan/adrs")).unwrap();
        let mut registry = super::super::registry::ConstellationRegistry::default();
        super::super::registry::create(&mut registry, "scope").unwrap();
        super::super::registry::add_source(
            &mut registry,
            "scope",
            &original.join(".forgeplan"),
            SourceRole::Required,
        )
        .unwrap();
        std::fs::rename(&original, holder.path().join("displaced")).unwrap();
        std::os::unix::fs::symlink(&foreign, &original).unwrap();

        let mut budget = CaptureBudget::default();
        let bound =
            super::super::registry::bind_named_sources(&registry, "scope", &mut budget).unwrap();
        assert!(bound.bindings[0].root.is_err());

        // An explicitly named ad-hoc ancestor alias remains a valid spelling.
        let mut budget = CaptureBudget::default();
        let (canonical, _) =
            open_ad_hoc_source_root(&SourceSpec::new(original.join(".forgeplan")), &mut budget)
                .unwrap();
        assert_eq!(
            canonical,
            foreign.canonicalize().unwrap().join(".forgeplan")
        );
    }

    // -- Qualified refs (`KEY@qualifier`) --------------------------------------

    #[test]
    fn parse_qualified_ref_splits_on_the_first_at() {
        assert_eq!(
            parse_qualified_ref("ADR-001@src:b7d6f0e1a2c3d4e5"),
            ("ADR-001", Some("src:b7d6f0e1a2c3d4e5"))
        );
        assert_eq!(
            parse_qualified_ref("ADR-001@ws-b"),
            ("ADR-001", Some("ws-b"))
        );
        // No `@` — the input is the whole key.
        assert_eq!(parse_qualified_ref("ADR-001"), ("ADR-001", None));
        // Empty halves are not a qualifier — the ref comes back whole.
        assert_eq!(parse_qualified_ref("ADR-001@"), ("ADR-001@", None));
        assert_eq!(parse_qualified_ref("@ws-b"), ("@ws-b", None));
        // A second `@` is qualifier text, not a second separator.
        assert_eq!(parse_qualified_ref("a@b@c"), ("a", Some("b@c")));
    }

    /// A forgeplan-shaped dir at an explicit path — `workspace_with` cannot
    /// name its tempdir, and path-fragment matching needs a known fragment.
    fn workspace_at(path: &Path) {
        for dir in ARTIFACT_DIRS {
            std::fs::create_dir_all(path.join(dir)).unwrap();
        }
    }

    #[test]
    fn specs_matching_narrows_by_id_prefix_and_path_fragment() {
        let holder = TempDir::new().unwrap();
        let ws_a = holder.path().join("ws-alpha");
        let ws_b = holder.path().join("ws-beta");
        workspace_at(&ws_a);
        workspace_at(&ws_b);
        let specs = vec![SourceSpec::new(&ws_a), SourceSpec::new(&ws_b)];

        // Exact `src:` id — the full id names exactly one source.
        let id_a = spec_source_id(&specs[0]).expect("ws-a resolves");
        let id_b = spec_source_id(&specs[1]).expect("ws-beta resolves");
        assert_ne!(id_a, id_b);
        let by_id = specs_matching(&specs, &id_a);
        assert_eq!(by_id.len(), 1);
        assert_eq!(by_id[0].path, specs[0].path);

        // A strict prefix of the id still narrows to one.
        let prefix = &id_a[..id_a.len() - 4];
        assert!(prefix.starts_with("src:"));
        let by_prefix = specs_matching(&specs, prefix);
        assert_eq!(by_prefix.len(), 1);
        assert_eq!(by_prefix[0].path, specs[0].path);

        // A path fragment names the source the string way.
        let by_path = specs_matching(&specs, "ws-beta");
        assert_eq!(by_path.len(), 1);
        assert_eq!(by_path[0].path, specs[1].path);

        // A fragment shared by both paths matches both — ambiguity is the
        // caller's diagnostic, not this helper's.
        assert_eq!(specs_matching(&specs, "ws-").len(), 2);

        // Zero matches is an answer, not an error.
        assert!(specs_matching(&specs, "no-such-source").is_empty());
    }

    // -- Required/optional source roles ----------------------------------------

    #[test]
    fn source_spec_builders_pick_a_role() {
        let required = SourceSpec::new("/anywhere");
        assert_eq!(required.role, SourceRole::Required);
        let optional = SourceSpec::new_optional("/anywhere");
        assert_eq!(optional.role, SourceRole::Optional);
        // `with_role` is how the registry applies a stored role.
        let demoted = required.with_role(SourceRole::Optional);
        assert_eq!(demoted.role, SourceRole::Optional);
        assert_eq!(QueryMode::default(), QueryMode::Strict);
    }

    #[tokio::test]
    async fn a_dead_required_source_fails_a_strict_search() {
        // The spec's contract: a required source that cannot answer must
        // abort the query — a partial envelope would read as complete.
        let good = workspace_with(&[(
            "specs",
            "SPEC-001-a.md",
            &artifact("SPEC-001", "spec", "Spec", "needle"),
        )]);

        let err = federated_search(
            &[
                SourceSpec::new(good.path()),
                SourceSpec::new("/definitely/not/a/workspace"),
            ],
            "needle",
            10,
            QueryMode::Strict,
        )
        .await
        .unwrap_err();

        assert_eq!(err_code(&err), "source_unavailable");
        match &err {
            ConstellationError::SourceUnavailable { detail } => {
                assert!(detail.contains("/definitely/not/a/workspace"), "{detail}");
            }
            other => panic!("expected SourceUnavailable, got {other:?}"),
        }
    }

    fn err_code(e: &ConstellationError) -> &'static str {
        e.code().as_str()
    }

    #[tokio::test]
    async fn a_dead_optional_source_is_partial_not_fatal() {
        let good = workspace_with(&[(
            "specs",
            "SPEC-001-a.md",
            &artifact("SPEC-001", "spec", "Spec", "needle"),
        )]);

        let outcome = federated_search(
            &[
                SourceSpec::new(good.path()),
                SourceSpec::new_optional("/definitely/not/a/workspace"),
            ],
            "needle",
            10,
            QueryMode::Strict,
        )
        .await
        .unwrap();

        assert!(outcome.partial);
        assert_eq!(outcome.failures.len(), 1);
        assert_eq!(outcome.hits.len(), 1);
    }

    #[tokio::test]
    async fn allow_partial_demotes_a_dead_required_source() {
        // `--allow-partial` / `strict: false`: the caller explicitly
        // accepts a partial answer, so even a required source's outage is
        // reported in `failures` rather than aborting the read.
        let good = workspace_with(&[(
            "specs",
            "SPEC-001-a.md",
            &artifact("SPEC-001", "spec", "Spec", "needle"),
        )]);

        let outcome = federated_search(
            &[
                SourceSpec::new(good.path()),
                SourceSpec::new("/definitely/not/a/workspace"),
            ],
            "needle",
            10,
            QueryMode::AllowPartial,
        )
        .await
        .unwrap();

        assert!(outcome.partial);
        assert_eq!(outcome.failures.len(), 1);
        assert_eq!(outcome.hits.len(), 1);
    }

    #[tokio::test]
    async fn get_reports_a_dead_required_source_even_when_another_answers() {
        // The order matters: the dead required source sits *after* the
        // one that holds the key, and the failure must still abort — the
        // alternative is a `Found` that quietly conceals an outage.
        let good = workspace_with(&[(
            "notes",
            "NOTE-001-field.md",
            &artifact("NOTE-001", "note", "Field note", "the exact bytes"),
        )]);

        let err = federated_get(
            &[
                SourceSpec::new(good.path()),
                SourceSpec::new("/definitely/not/a/workspace"),
            ],
            "NOTE-001",
            QueryMode::Strict,
        )
        .await
        .unwrap_err();

        match err {
            ConstellationError::SourceUnavailable { detail } => {
                assert!(detail.contains("/definitely/not/a/workspace"), "{detail}");
            }
            other => panic!("expected SourceUnavailable, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn get_with_a_dead_optional_source_still_finds_the_key() {
        let good = workspace_with(&[(
            "notes",
            "NOTE-001-field.md",
            &artifact("NOTE-001", "note", "Field note", "the exact bytes"),
        )]);

        let result = federated_get(
            &[
                SourceSpec::new(good.path()),
                SourceSpec::new_optional("/definitely/not/a/workspace"),
            ],
            "NOTE-001",
            QueryMode::Strict,
        )
        .await
        .unwrap();

        match result.result {
            FederatedGetResult::Found(artifact) => {
                assert_eq!(artifact.canonical_key, "NOTE-001");
                assert!(artifact.body.contains("the exact bytes"));
                assert!(result.read.partial);
                assert_eq!(result.read.failures.len(), 1);
                assert_eq!(result.read.failures[0].path, "/definitely/not/a/workspace");
                assert_eq!(result.read.sources.len(), 1);
                assert!(result.read.sources[0].source_set_digest.is_some());
            }
            other => panic!("expected Found, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn get_with_dead_required_source_allows_named_partial_found() {
        let good = workspace_with(&[(
            "notes",
            "NOTE-001-field.md",
            &artifact("NOTE-001", "note", "Field note", "visible candidate body"),
        )]);
        let read = federated_get(
            &[
                SourceSpec::new(good.path()),
                SourceSpec::new("/definitely/not/a/workspace"),
            ],
            "NOTE-001",
            QueryMode::AllowPartial,
        )
        .await
        .unwrap();
        match read.result {
            FederatedGetResult::Found(artifact) => {
                assert_eq!(artifact.canonical_key, "NOTE-001");
                assert!(artifact.body.contains("visible candidate body"));
                assert!(read.read.partial);
                assert_eq!(read.read.failures.len(), 1);
                assert_eq!(read.read.failures[0].path, "/definitely/not/a/workspace");
                assert_eq!(read.read.sources.len(), 1);
            }
            other => panic!("expected partial Found, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn ambiguous_get_preserves_unread_source_failure() {
        let a = workspace_with(&[(
            "adrs",
            "ADR-001-a.md",
            &artifact("ADR-001", "adr", "Alpha decision", "alpha candidate"),
        )]);
        let b = workspace_with(&[(
            "adrs",
            "ADR-001-b.md",
            &artifact("ADR-001", "adr", "Beta decision", "beta candidate"),
        )]);
        let read = federated_get(
            &[
                SourceSpec::new(a.path()),
                SourceSpec::new(b.path()),
                SourceSpec::new_optional("/definitely/not/a/workspace"),
            ],
            "ADR-001",
            QueryMode::Strict,
        )
        .await
        .unwrap();
        match read.result {
            FederatedGetResult::Ambiguous { sources } => {
                assert_eq!(sources.len(), 2);
                assert!(
                    sources
                        .iter()
                        .all(|source| source.source_set_digest.is_some())
                );
                assert!(read.read.partial);
                assert_eq!(read.read.failures.len(), 1);
                assert_eq!(read.read.failures[0].path, "/definitely/not/a/workspace");
                assert_eq!(read.read.sources.len(), 2);
            }
            other => panic!("expected partial ambiguity, got {other:?}"),
        }
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn registered_get_graph_impact_and_pack_never_switch_to_replaced_root() {
        use crate::constellation::{context_pack, graph, impact, registry};
        let holder = TempDir::new().unwrap();
        let checkout = holder.path().join("checkout");
        let foreign = holder.path().join("foreign");
        for (root, marker) in [(&checkout, "original"), (&foreign, "foreign")] {
            let fp = root.join(".forgeplan");
            workspace_at(&fp);
            std::fs::write(
                fp.join("adrs/one.md"),
                artifact("ADR-001", "adr", marker, marker),
            )
            .unwrap();
            std::fs::write(fp.join("adrs/two.md"), format!(
                "---\nid: ADR-002\nkind: adr\nstatus: draft\ntitle: {marker} dependent\nlinks:\n  - target: ADR-001\n    relation: based_on\n---\n\n{marker} dependent\n"
            )).unwrap();
        }
        let mut registry = registry::ConstellationRegistry::default();
        registry::create(&mut registry, "scope").unwrap();
        registry::add_source(
            &mut registry,
            "scope",
            &checkout.join(".forgeplan"),
            SourceRole::Required,
        )
        .unwrap();
        let mut budget = CaptureBudget::default();
        let selected = registry::bind_named_sources(&registry, "scope", &mut budget).unwrap();
        let normal = get_registered(&selected, "ADR-001", QueryMode::Strict, &mut budget)
            .await
            .unwrap();
        assert!(
            matches!(&normal.result, FederatedGetResult::Found(a) if a.body.contains("original"))
        );
        let mut budget = CaptureBudget::default();
        let graph = graph::graph_registered(
            &selected,
            graph::GraphBounds::default(),
            QueryMode::Strict,
            &mut budget,
        )
        .await
        .unwrap();
        assert_eq!(graph.nodes.len(), 2);
        let mut budget = CaptureBudget::default();
        let impact = impact::impact_registered(
            &selected,
            "ADR-001",
            impact::ImpactBounds::default(),
            QueryMode::Strict,
            &mut budget,
        )
        .await
        .unwrap();
        assert_eq!(impact.impacted.len(), 1);
        let measure = |pack: &context_pack::ContextPack| {
            serde_json::to_vec(pack)
                .map(|v| v.len())
                .map_err(|e| e.to_string())
        };
        let mut budget = CaptureBudget::default();
        let pack = context_pack::pack_registered(
            &selected,
            "original",
            &context_pack::PackOptions::default(),
            QueryMode::Strict,
            &measure,
            &mut budget,
        )
        .await
        .unwrap();
        assert!(!pack.units.is_empty());
        std::fs::rename(&checkout, holder.path().join("displaced")).unwrap();
        std::os::unix::fs::symlink(&foreign, &checkout).unwrap();

        let mut budget = CaptureBudget::default();
        match get_registered(&selected, "ADR-001", QueryMode::Strict, &mut budget).await {
            Ok(read) => assert!(
                matches!(&read.result, FederatedGetResult::Found(a) if a.body.contains("original") && !a.body.contains("foreign"))
            ),
            Err(error) => assert!(matches!(
                error,
                ConstellationError::SourceUnavailable { .. }
            )),
        }
        let mut budget = CaptureBudget::default();
        match graph::graph_registered(
            &selected,
            graph::GraphBounds::default(),
            QueryMode::Strict,
            &mut budget,
        )
        .await
        {
            Ok(outcome) => assert!(
                outcome
                    .nodes
                    .iter()
                    .all(|node| !node.title.contains("foreign"))
            ),
            Err(error) => assert!(matches!(
                error,
                ConstellationError::SourceUnavailable { .. }
            )),
        }
        let mut budget = CaptureBudget::default();
        match impact::impact_registered(
            &selected,
            "ADR-001",
            impact::ImpactBounds::default(),
            QueryMode::Strict,
            &mut budget,
        )
        .await
        {
            Ok(report) => assert!(
                report
                    .impacted
                    .iter()
                    .all(|node| !node.title.contains("foreign"))
            ),
            Err(error) => assert!(matches!(
                error,
                ConstellationError::SourceUnavailable { .. }
            )),
        }
        let mut budget = CaptureBudget::default();
        match context_pack::pack_registered(
            &selected,
            "original",
            &context_pack::PackOptions::default(),
            QueryMode::Strict,
            &measure,
            &mut budget,
        )
        .await
        {
            Ok(pack) => assert!(
                pack.units
                    .iter()
                    .all(|unit| !unit.excerpt.contains("foreign"))
            ),
            Err(error) => assert!(matches!(
                error,
                ConstellationError::SourceUnavailable { .. }
            )),
        }
    }

    #[tokio::test]
    async fn registered_collision_keeps_invalid_links_claimant_and_graph_unresolved() {
        use crate::constellation::{graph, registry};
        let valid = "---\nid: ADR-001\nslug: adr-shared\nkind: adr\nstatus: draft\ntitle: First\n---\n\nneedle\n";
        let invalid = "---\nid: ADR-002\nslug: adr-shared\nkind: adr\nstatus: draft\ntitle: Second\nlinks: invalid\n---\n\nneedle\n";
        let dependent = "---\nid: ADR-003\nkind: adr\nstatus: draft\ntitle: Dependent\nlinks:\n  - target: adr-shared\n    relation: based_on\n---\n\nbody\n";
        let ws = workspace_with(&[
            ("adrs", "first.md", valid),
            ("adrs", "second.md", invalid),
            ("adrs", "dependent.md", dependent),
        ]);
        let mut registry = registry::ConstellationRegistry::default();
        registry::create(&mut registry, "scope").unwrap();
        registry::add_source(&mut registry, "scope", ws.path(), SourceRole::Required).unwrap();
        let mut budget = CaptureBudget::default();
        let selected = registry::bind_named_sources(&registry, "scope", &mut budget).unwrap();
        let search = search_registered(&selected, "needle", 1, QueryMode::Strict, &mut budget)
            .await
            .unwrap();
        assert!(search.truncated);
        assert_eq!(search.diagnostics.sources[0].observed_group_count, 1);
        assert!(search.hits[0].conflicting);
        let mut budget = CaptureBudget::default();
        let read = get_registered(&selected, "adr-shared", QueryMode::Strict, &mut budget)
            .await
            .unwrap();
        assert!(matches!(
            read.result,
            FederatedGetResult::ResolveError(
                crate::artifact::canonical_key::ResolveError::ConflictingCanonicalKey { .. }
            )
        ));
        let mut budget = CaptureBudget::default();
        let graph = graph::graph_registered(
            &selected,
            graph::GraphBounds::default(),
            QueryMode::Strict,
            &mut budget,
        )
        .await
        .unwrap();
        assert!(
            graph
                .edges
                .iter()
                .any(|edge| edge.target == "adr-shared" && edge.resolved.is_none())
        );
        assert!(graph.edges.iter().all(|edge| edge.from != "adr-shared"));
    }
}
