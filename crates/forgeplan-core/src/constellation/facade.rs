//! The narrow surface CLI and MCP call.
//!
//! Everything a caller needs to *read* goes through [`capture_for_read`] and
//! [`ensure_read_view`], and nothing gives a caller a way to write an index
//! row without presenting a [`MaintainCapability`]. That asymmetry is the
//! protocol: a read handler that could reach the publisher would, on a fresh
//! checkout, start creating tables from inside a query — which is how a read
//! path acquires migrations and hidden model downloads it was never supposed
//! to have.
//!
//! ADR-016's resolution chain stays the single source of truth for *which*
//! workspace is addressed. This module never re-implements it; the
//! [`ResolutionPolicy`] below only records which branch of that chain
//! produced the workspace path.
//!
//! # What is here and what is not
//!
//! Present: the two read boundaries, [`maintain_index`], the embedding
//! admission/completion/failure trio, and [`shutdown_runtime`].
//!
//! The embedding path is deliberately **three** functions rather than one
//! fused pass: [`prepare_embedding_batch`] holds the owner only long enough to
//! decide and record what needs computing, the model runs with no guard of any
//! kind in scope, and [`complete_embedding_batch`] reacquires the owner to
//! write each result under its own job's guard. Fusing them is what made the
//! old drain hold an OS-wide exclusive lock across a native inference call.
//! Nothing here exposes a route by which a caller supplies a canonical key and
//! a float vector and has the binding worked out for it — that route is what
//! let a vector computed from superseded bytes be rebind onto the capture
//! taken after the compute.
//!
//! [`fail_embedding_batch`] is the fourth leg: what a caller records when the
//! model failed, so a failing key becomes visible and backs off instead of
//! being handed straight back by the next admission.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::capture::{
    CaptureBudget, CaptureLimits, CaptureMode, CaptureRequest, CapturedSourceView,
    RootedCaptureOptions, canonical_capture_matches, capture_source,
    capture_source_at_with_mode_and_budget,
};
use super::manifest::{CurrentDescriptor, GenerationManifest, PendingArtifactJobs};
use super::storage::{self, IndexProtocolState};
use super::view::ReadView;
use super::{ConstellationError, checked_increment};

/// Hold the real rooted owner lock for bounded contention tests.
#[cfg(all(feature = "test-helpers", debug_assertions))]
pub fn hold_owner_for_test(
    root: &super::source_root::OpenedSourceRoot,
    workspace: &Path,
    timeout: std::time::Duration,
) -> Result<impl Sized, ConstellationError> {
    super::owner::acquire_owner_rooted(root, workspace, timeout)
}

/// Whether this process still admits maintenance.
///
/// Read paths are unaffected: a query must keep answering during a shutdown,
/// because refusing reads would turn a graceful stop into an outage.
static ADMITTING: AtomicBool = AtomicBool::new(true);

/// Which branch of the ADR-016 resolution chain produced the workspace path.
///
/// `SoftFallback` is the read policy: it never escalates to a maintain
/// capability and never errors on multi-worktree detection, because a read
/// that cannot determine a workspace still has an honest answer to give. It
/// is not a permission level — it does not unlock writing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolutionPolicy {
    /// Read path. No owner, no `WorkspaceLock`, no index writes, no
    /// migrations, no model download.
    SoftFallback,
    /// Mutation path. The resolver errors instead of guessing.
    Strict,
}

/// Proof that the caller may maintain one physical index.
///
/// Opaque on purpose: a caller cannot construct its way to a write by
/// assembling a struct literal, and the token names the one index root it is
/// good for. Ordinary construction does not admit legacy bootstrap; the
/// explicit legacy-handoff constructor carries that operator intent.
///
/// # Why it carries the workspace, not just the index root
///
/// It previously stored only an index root, and `maintain_index` recovered
/// the workspace with `index_root.parent()`. That inference is unsound: nothing
/// established that the root was `<workspace>/lance`, so a root that was not a
/// direct child of a workspace made every capture in that function read a
/// different tree — silently, because the capture would simply have found
/// fewer artifacts.
///
/// So the relationship is **established here and nowhere else**: the root is
/// *derived* from the workspace at construction, and neither field can be
/// supplied independently. `maintain_index` never infers one from the other.
#[derive(Debug, Clone)]
pub struct MaintainCapability {
    workspace: PathBuf,
    index_root: PathBuf,
    opened_root: Option<super::source_root::OpenedSourceRoot>,
    explicit_legacy_handoff: bool,
}

impl PartialEq for MaintainCapability {
    fn eq(&self, other: &Self) -> bool {
        self.workspace == other.workspace
            && self.index_root == other.index_root
            && self.explicit_legacy_handoff == other.explicit_legacy_handoff
            && match (&self.opened_root, &other.opened_root) {
                (None, None) => true,
                (Some(left), Some(right)) => left.same_binding(right),
                _ => false,
            }
    }
}
impl Eq for MaintainCapability {}

impl MaintainCapability {
    /// Directory name of the derived index, under a workspace's `.forgeplan`.
    pub const INDEX_DIR: &'static str = "lance";

    /// Issued by the resolver's Strict branch for one **workspace**.
    pub fn for_strict_maintenance(workspace: impl Into<PathBuf>) -> Self {
        let workspace = workspace.into();
        let index_root = workspace.join(Self::INDEX_DIR);
        Self {
            workspace,
            index_root,
            opened_root: None,
            explicit_legacy_handoff: false,
        }
    }

    /// Attach an already-opened source capability to the exact workspace it names.
    ///
    /// This proves only which source was opened; local grant and writable
    /// namespace admission remain separate requirements.
    pub fn from_opened_root(
        workspace: impl Into<PathBuf>,
        opened_root: super::source_root::OpenedSourceRoot,
    ) -> Result<Self, ConstellationError> {
        Self::from_opened_root_with_handoff(workspace.into(), opened_root, false)
    }

    /// Attach an opened root for an explicit operator-requested legacy handoff.
    ///
    /// This differs from ordinary maintenance only in allowing bootstrap to
    /// archive legacy-derived tables under the rooted publisher's owner.
    pub fn from_opened_root_for_legacy_handoff(
        workspace: impl Into<PathBuf>,
        opened_root: super::source_root::OpenedSourceRoot,
    ) -> Result<Self, ConstellationError> {
        Self::from_opened_root_with_handoff(workspace.into(), opened_root, true)
    }

    fn from_opened_root_with_handoff(
        workspace: PathBuf,
        opened_root: super::source_root::OpenedSourceRoot,
        explicit_legacy_handoff: bool,
    ) -> Result<Self, ConstellationError> {
        if !opened_root.matches_request(&workspace) {
            return Err(ConstellationError::SourceUnavailable {
                detail: "opened source capability does not match the requested workspace".into(),
            });
        }
        Ok(Self {
            index_root: workspace.join(Self::INDEX_DIR),
            workspace,
            opened_root: Some(opened_root),
            explicit_legacy_handoff,
        })
    }

    /// A path-only capability is not proof of a physical source binding.
    pub fn opened_root(&self) -> Result<&super::source_root::OpenedSourceRoot, ConstellationError> {
        self.opened_root
            .as_ref()
            .ok_or_else(|| ConstellationError::SourceUnavailable {
                detail: "maintenance requires an explicitly opened source root".into(),
            })
    }

    /// The workspace whose canonical markdown this capability may reconcile.
    ///
    /// This is what capture reads. It is a field, never a `parent()` of the
    /// index root.
    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    /// The single index root this capability covers.
    ///
    /// Derived from [`Self::workspace`] at construction, so a capability can
    /// never name an index that does not belong to the workspace it reads.
    /// A capability that could name several roots is one that could let a
    /// caller publish into a worktree it never resolved.
    pub fn index_root(&self) -> &Path {
        &self.index_root
    }
}

/// Refuse an ordinary mutation unless the complete canonical corpus is
/// addressable and any managed CURRENT is a normal generation.
///
/// The caller holds the workspace guard. This function never acquires it
/// again. Selector-specific resolution must happen first so its conflict
/// candidates are not replaced by this corpus-wide admission error.
pub(crate) fn ensure_workspace_config_valid(workspace: &Path) -> Result<(), ConstellationError> {
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|error| ConstellationError::Io {
                        detail: format!("cannot start config admission: {error}"),
                    })?;
                runtime.block_on(async {
                    let mut budget = super::capture::CaptureBudget::default();
                    let root = super::source_root::OpenedSourceRoot::open_registered(
                        workspace,
                        &mut budget,
                    )?;
                    let census = super::capture::capture_canonical_census_at_with_budget(
                        &CaptureRequest::new(workspace),
                        CaptureLimits::default(),
                        &mut budget,
                        &root,
                    )
                    .await?;
                    validate_captured_config(&census)
                })
            })
            .join()
            .map_err(|_| ConstellationError::Io {
                detail: "config admission thread panicked".into(),
            })?
    })
}

pub(super) fn ensure_workspace_config_valid_at_using(
    workspace: &Path,
    opened_root: &super::source_root::OpenedSourceRoot,
    budget: Option<&mut CaptureBudget>,
) -> Result<(), ConstellationError> {
    if !opened_root.matches_request(workspace) {
        return Err(ConstellationError::SourceUnavailable {
            detail: "config admission root does not match the workspace".into(),
        });
    }
    let root = opened_root.clone();
    std::thread::scope(|scope| {
        scope
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|error| ConstellationError::Io {
                        detail: format!("cannot start config admission: {error}"),
                    })?;
                runtime.block_on(async {
                    let mut local_budget;
                    let budget = match budget {
                        Some(budget) => budget,
                        None => {
                            local_budget = CaptureBudget::default();
                            &mut local_budget
                        }
                    };
                    let census = super::capture::capture_canonical_census_at_with_budget(
                        &CaptureRequest::new(workspace),
                        CaptureLimits::default(),
                        budget,
                        &root,
                    )
                    .await?;
                    validate_captured_config(&census)
                })
            })
            .join()
            .map_err(|_| ConstellationError::Io {
                detail: "config admission thread panicked".into(),
            })?
    })
}

fn validate_captured_config(
    census: &super::capture::CanonicalSourceCapture,
) -> Result<(), ConstellationError> {
    match census.config_disposition() {
        super::capture::ConfigDisposition::Absent => Ok(()),
        super::capture::ConfigDisposition::Present => {
            super::read_selection::decode_captured_config(census)
                .map(|_| ())
                .map_err(|error| ConstellationError::SourceUnavailable {
                    detail: format!(
                        "invalid full config {}: {error}",
                        census.workspace().join("config.yaml").display()
                    ),
                })
        }
    }
}

/// Refuse an ordinary mutation unless the complete canonical corpus is
/// addressable, full config decodes, and any managed CURRENT is normal.
pub fn ensure_ordinary_mutation_allowed(workspace: &Path) -> Result<(), ConstellationError> {
    let captured = std::thread::scope(|scope| {
        scope
            .spawn(|| {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|error| ConstellationError::Io {
                        detail: format!("cannot start mutation census: {error}"),
                    })?;
                runtime.block_on(async {
                    let mut budget = super::capture::CaptureBudget::default();
                    let root = super::source_root::OpenedSourceRoot::open_registered(
                        workspace,
                        &mut budget,
                    )?;
                    let census = super::capture::capture_canonical_census_at_with_budget(
                        &CaptureRequest::new(workspace),
                        CaptureLimits::default(),
                        &mut budget,
                        &root,
                    )
                    .await?;
                    validate_captured_config(&census)?;
                    Ok(census)
                })
            })
            .join()
            .map_err(|_| ConstellationError::Io {
                detail: "mutation census thread panicked".into(),
            })?
    })?;
    if !captured.coverage().is_complete() {
        return Err(ConstellationError::SourceUnavailable {
            detail: format!(
                "ordinary mutation refused: incomplete canonical census: {:?}",
                captured.unusable()
            ),
        });
    }
    let root = workspace.join("lance");
    let marker = storage::read_marker(&root)?;
    match storage::read_current(&root)? {
        Some(descriptor) => {
            if !matches!(marker, IndexProtocolState::Active(_)) {
                return Err(ConstellationError::IndexGenerationUnavailable {
                    detail: "CURRENT has no active managed index marker; ordinary mutation refused"
                        .to_string(),
                });
            }
            storage::read_manifest(&root, &descriptor)?.require_addressable()?;
        }
        None => {
            if !matches!(marker, IndexProtocolState::Uninitialized)
                || has_managed_index_state(&root)?
            {
                return Err(ConstellationError::IndexGenerationUnavailable {
                    detail: "managed index has no CURRENT; ordinary mutation refused".to_string(),
                });
            }
        }
    }
    Ok(())
}

/// Resolve a selector over a confirmed, collision-only diagnostic census.
/// This never turns a claimant path into an ordinary selector or returns a
/// partial corpus; ordinary read views remain unavailable for this capture.
pub fn resolve_diagnostic_artifact(
    captured: &CapturedSourceView,
    input: &str,
) -> Result<
    Option<crate::artifact::canonical_key::ResolvedArtifact>,
    crate::artifact::canonical_key::ResolveError,
> {
    if captured.diagnostic_inventory().is_none() {
        return Err(
            crate::artifact::canonical_key::ResolveError::IncompleteCapture {
                message: "source is not a confirmed collision-only diagnostic census".to_string(),
            },
        );
    }
    resolve_inventory(
        input,
        captured
            .artifacts
            .iter()
            .chain(&captured.conflict_artifacts)
            .map(|artifact| {
                (
                    &artifact.canonical_key,
                    &artifact.display_id,
                    &artifact.title,
                    &artifact.relative_path,
                )
            }),
    )
}

/// Resolve against a complete canonical capture, including collision claimants.
/// An incomplete capture is accepted only when its complete collision inventory
/// is available; successful resolution does not verify a managed generation.
pub fn resolve_canonical_diagnostic_artifact(
    captured: &super::capture::CanonicalSourceCapture,
    input: &str,
) -> Result<
    Option<crate::artifact::canonical_key::ResolvedArtifact>,
    crate::artifact::canonical_key::ResolveError,
> {
    if !captured.is_complete() && captured.diagnostic_inventory().is_none() {
        return Err(
            crate::artifact::canonical_key::ResolveError::IncompleteCapture {
                message: "source is not a complete canonical or collision-only census".to_string(),
            },
        );
    }
    resolve_inventory(
        input,
        captured
            .artifacts()
            .iter()
            .chain(captured.conflict_artifacts())
            .map(|artifact| {
                (
                    &artifact.canonical_key,
                    &artifact.display_id,
                    &artifact.title,
                    &artifact.relative_path,
                )
            }),
    )
}

fn resolve_inventory<'a>(
    input: &str,
    inventory: impl Iterator<Item = (&'a String, &'a String, &'a String, &'a String)>,
) -> Result<
    Option<crate::artifact::canonical_key::ResolvedArtifact>,
    crate::artifact::canonical_key::ResolveError,
> {
    use crate::artifact::canonical_key::{ArtifactCandidate, resolve_artifact};
    let candidates: Vec<_> = inventory
        .map(|(key, display, title, path)| ArtifactCandidate {
            canonical_key: key.clone(),
            display_id: display.clone(),
            title: title.clone(),
            relative_path: PathBuf::from(path),
        })
        .collect();
    resolve_artifact(input, &candidates)
}

/// Read a local workspace through one held source capability.
///
/// No index or canonical writes occur. Callers must expose `config_error()`
/// separately rather than interpreting invalid full configuration as defaults.
pub async fn open_rooted_canonical_read(
    workspace: &Path,
    limits: CaptureLimits,
) -> Result<super::read_selection::SelectedSourceBasis, ConstellationError> {
    let mut budget = super::capture::CaptureBudget::default();
    budget.snapshot_source().check_read_admission()?;
    let leaf = workspace
        .file_name()
        .ok_or_else(|| ConstellationError::SourceUnavailable {
            detail: "workspace must name a source directory".into(),
        })?;
    let parent = workspace
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let parent =
        std::fs::canonicalize(parent).map_err(|error| ConstellationError::SourceUnavailable {
            detail: format!("cannot resolve workspace parent: {error}"),
        })?;
    budget.snapshot_source().check_read_admission()?;
    let canonical = parent.join(leaf);
    let root = super::source_root::OpenedSourceRoot::open_registered(&canonical, &mut budget)?;
    let captured = Arc::new(
        super::capture::capture_canonical_census_at_with_budget(
            &CaptureRequest::new(&canonical),
            limits,
            &mut budget,
            &root,
        )
        .await?,
    );
    if !captured.is_complete() && captured.diagnostic_inventory().is_none() {
        return Err(ConstellationError::Resolve(
            crate::artifact::canonical_key::ResolveError::IncompleteCapture {
                message: super::workspace_read::incomplete_capture_message(
                    captured.coverage(),
                    captured.unusable(),
                ),
            },
        ));
    }
    super::read_selection::select_ordinary_basis_at(&root, captured, &mut budget).await
}

fn same_canonical_witness(
    root: &super::source_root::OpenedSourceRoot,
    expected: &super::capture::CanonicalSourceCapture,
    observed: &super::capture::CanonicalSourceCapture,
) -> bool {
    expected.matches_root(root)
        && observed.matches_root(root)
        && expected.workspace() == observed.workspace()
        && expected.is_complete()
        && observed.is_complete()
        && expected.source_set_digest() == observed.source_set_digest()
        && expected.config_digest() == observed.config_digest()
        && expected.config_disposition() == observed.config_disposition()
        && expected.config_bytes() == observed.config_bytes()
        && expected.coverage() == observed.coverage()
        && expected.enumerated_paths() == observed.enumerated_paths()
        && expected.path_digests().eq(observed.path_digests())
}

/// Revalidate the source and publication before an ordinary read falls back
/// from a timed-out derived refresh. This is not a maintenance retry: it uses
/// the existing root and exact selected descriptor, and cannot publish.
async fn revalidate_pending_stale_basis(
    basis: &super::read_selection::SelectedSourceBasis,
    expected_descriptor: &CurrentDescriptor,
    deadline: std::time::Instant,
) -> Result<(), ConstellationError> {
    revalidate_pending_stale_basis_with_hook(basis, expected_descriptor, deadline, || {}, || {})
        .await
}

async fn revalidate_pending_stale_basis_with_hook(
    basis: &super::read_selection::SelectedSourceBasis,
    expected_descriptor: &CurrentDescriptor,
    deadline: std::time::Instant,
    after_pin_verification: impl FnOnce(),
    after_final_census: impl FnOnce(),
) -> Result<(), ConstellationError> {
    basis.recheck_index_directory_identity_at(deadline)?;
    let mut budget = CaptureBudget::until(deadline);
    budget.set_expected_raw_source_set_digest(basis.census().source_set_digest());
    let observed = Arc::new(
        super::capture::capture_canonical_census_at_with_budget(
            &CaptureRequest::new(basis.census().workspace()),
            CaptureLimits::default(),
            &mut budget,
            basis.root(),
        )
        .await?,
    );
    if !same_canonical_witness(basis.root(), basis.census(), &observed) {
        return Err(ConstellationError::SourceUnavailable {
            detail: "canonical source changed while derived refresh was pending".into(),
        });
    }

    let revalidated = super::read_selection::revalidate_pending_basis_at(
        basis.root(),
        Arc::clone(&observed),
        expected_descriptor,
        deadline,
    )
    .await?;
    if !revalidated.has_same_index_directory_identity(basis) {
        return Err(ConstellationError::SourceUnavailable {
            detail: "index directory changed during pending revalidation".into(),
        });
    }
    after_pin_verification();
    let final_witness = super::capture::capture_canonical_census_at_with_budget(
        &CaptureRequest::new(basis.census().workspace()),
        CaptureLimits::default(),
        &mut budget,
        basis.root(),
    )
    .await?;
    if !same_canonical_witness(basis.root(), basis.census(), &final_witness) {
        return Err(ConstellationError::SourceUnavailable {
            detail: "canonical source moved during pending-basis revalidation".into(),
        });
    }
    after_final_census();
    revalidated.recheck_verified_pin_identity_at(deadline)?;
    Ok(())
}

/// Refresh an already-managed local index and reattach the exact publication
/// to the original census. Call only after the requesting surface has admitted
/// the workspace and, if applicable, resolved its requested artifact.
///
/// The returned count is for reporting source additions, removals and edits.
/// A matching or unmanaged read is a no-op, not an implicit migration.
pub async fn refresh_stale_managed_read(
    basis: super::read_selection::SelectedSourceBasis,
    deadline: std::time::Instant,
) -> Result<(super::read_selection::SelectedSourceBasis, usize), ConstellationError> {
    refresh_stale_managed_read_with_derived_deadline(basis, deadline, deadline).await
}

async fn refresh_stale_managed_read_with_derived_deadline(
    basis: super::read_selection::SelectedSourceBasis,
    deadline: std::time::Instant,
    derived_deadline: std::time::Instant,
) -> Result<(super::read_selection::SelectedSourceBasis, usize), ConstellationError> {
    let Some(previous) = basis.stale_managed_manifest() else {
        return Ok((basis, 0));
    };
    let expected_descriptor = basis.descriptor().cloned().ok_or_else(|| {
        ConstellationError::IndexGenerationUnavailable {
            detail: "stale managed basis has no verified CURRENT descriptor".into(),
        }
    })?;
    let mut previous_sources =
        std::collections::HashMap::with_capacity(previous.source_entries.len());
    for entry in &previous.source_entries {
        previous_sources.insert(entry.relative_path.as_str(), entry.source_digest.as_str());
    }
    let capability = MaintainCapability::from_opened_root(
        basis.census().workspace().to_path_buf(),
        basis.root().clone(),
    )?;
    let (published, _) = match maintain_index_with_derived_deadline(
        &capability,
        CaptureLimits::default(),
        deadline,
        DerivedCapturePolicy {
            deadline: derived_deadline,
            allowance: Some(std::time::Duration::from_secs(2)),
            expected_raw_source_set_digest: Some(basis.census().source_set_digest()),
        },
    )
    .await
    {
        Ok(published) => published,
        Err(ConstellationError::SourceDeadline {
            stage: "derived_sections",
            ..
        }) => {
            revalidate_pending_stale_basis(&basis, &expected_descriptor, deadline).await?;
            return Ok((basis.into_pending_read(), 0));
        }
        Err(error) => return Err(error),
    };
    let selected = basis
        .repin_after_maintenance(&published.descriptor, deadline)
        .await?;
    let changed = published
        .manifest
        .source_entries
        .iter()
        .filter(|entry| {
            previous_sources.remove(entry.relative_path.as_str())
                != Some(entry.source_digest.as_str())
        })
        .count()
        + previous_sources.len();
    Ok((selected, changed))
}

/// Read-only capture for CLI and MCP handlers.
///
/// Takes no owner, no `WorkspaceLock`, writes nothing — not to the index, not
/// to the derived tables, not to canonical markdown — and never triggers
/// maintenance or a model download.
///
/// `previous` lets a caller keep `incarnation` and `row_revision` moving
/// across calls. Passing `None` observes every artifact as new, which is
/// correct for a first read and wrong for a steady-state one.
///
/// # Errors
///
/// [`ConstellationError::SourceBusy`] when the source is moving; the caller
/// may return `index_pending` with honest lexical coverage rather than
/// pretending the previous generation is current.
pub async fn capture_for_read(
    workspace: &Path,
    previous: Option<Arc<CapturedSourceView>>,
    limits: CaptureLimits,
) -> Result<ReadView, ConstellationError> {
    let mut request = CaptureRequest::new(workspace);
    if let Some(previous) = previous {
        request = request.with_previous(previous);
    }
    let captured = capture_source(&request, limits).await?;
    if !captured.is_complete() {
        return Err(ConstellationError::SourceUnavailable {
            detail: format!(
                "canonical source capture is incomplete: {:?}",
                captured.diagnostics
            ),
        });
    }
    Ok(ReadView::from_capture(Arc::new(captured)))
}

/// Read-only freshness barrier: persisted view when the published manifest
/// still matches the capture, ephemeral otherwise.
///
/// Takes no owner, no `WorkspaceLock`, writes nothing, and waits for no
/// owner. It is **not** reconcile persistence: matching digests only decide
/// *which kind* of view the caller gets, never whether to publish one.
///
/// * No pointer and no published/orphaned managed state → ephemeral. A first
///   run or an unpublished bootstrap must answer without creating anything.
/// * Pointer present, but the captured bytes or config moved → ephemeral.
///   The published generation describes a different source set, so serving it
///   would be stale and persisting the new one from a read would be a write.
/// * Pointer present and matching → the published generation, **pinned**: its
///   manifest is opened, checksummed and locked shared before the view exists,
///   and the lock lives as long as the view does. A pointer that does not
///   resolve is not a fast path.
///
/// # Why the pin, and why it is the descriptor that travels with it
///
/// The manifest bytes and the embedding heads live in two places. The heads
/// are on `CURRENT`, which a completion drain republishes; the versions and the
/// source set are in the immutable manifest. A view carrying only the manifest
/// would report the generation's pre-drain heads while serving tables opened
/// at post-drain versions — a reader that says `pending` about rows a previous
/// process already published, with no disagreement anywhere visible to
/// diagnose it. So the view carries both, plus the lock that keeps the
/// generation alive for as long as the answer needs it.
///
/// # Errors
///
/// [`ConstellationError::IndexGenerationUnavailable`] when a published pointer
/// is missing or cannot be resolved, or any of its three physical table pins
/// cannot be read with the expected schema and membership. Corruption is never
/// downgraded to an ephemeral view, even when the canonical source has moved.
pub async fn ensure_read_view(
    workspace: &Path,
    captured: Arc<CapturedSourceView>,
) -> Result<ReadView, ConstellationError> {
    if !captured.is_complete() {
        return Err(ConstellationError::SourceUnavailable {
            detail: format!(
                "canonical source capture is incomplete: {:?}",
                captured.diagnostics
            ),
        });
    }
    ensure_read_view_inner(workspace, captured).await
}

// The selector path can also supply a validated collision-only capture.
// It is never eligible to match a published source set.
async fn ensure_read_view_inner(
    workspace: &Path,
    captured: Arc<CapturedSourceView>,
) -> Result<ReadView, ConstellationError> {
    let index_root = workspace.join("lance");
    let protocol = storage::read_marker(&index_root)?;
    let descriptor = storage::read_current(&index_root)?;

    let Some(descriptor) = descriptor else {
        // Initializing/staged-initial markers can precede the first pointer,
        // including a staged immutable manifest. Published state cannot.
        let missing_publication = match protocol {
            IndexProtocolState::Active(_) => true,
            IndexProtocolState::Initializing(marker) => {
                marker.state == super::manifest::BootstrapState::Published
                    || physical_path_exists(&index_root.join(storage::CURRENT_FILE_NAME))?
            }
            IndexProtocolState::Uninitialized => has_managed_index_state(&index_root)?,
        };
        if missing_publication {
            return Err(ConstellationError::IndexGenerationUnavailable {
                detail: format!(
                    "{} is missing from an index with managed Constellation state",
                    index_root.join(storage::CURRENT_FILE_NAME).display()
                ),
            });
        }
        return Ok(ReadView::from_capture(captured));
    };

    // One manifest open, one checksum, one shared lock. Validate even a cache
    // retained for moved sources: an unreadable published pin is not absence.
    let pin = Arc::new(storage::pin_generation_read(&index_root, &descriptor)?);
    let manifest = pin.manifest_arc();
    manifest.require_addressable()?;
    let persisted = ReadView::from_manifest(Arc::clone(&manifest), descriptor, Arc::clone(&pin))?;
    validate_physical_read_pins(&index_root, pin.descriptor(), &manifest, &captured).await?;
    if !captured.is_complete()
        || manifest.source_set_digest != captured.source_set_digest
        || manifest.config_digest != captured.config_digest
    {
        return Ok(ReadView::Ephemeral {
            captured,
            vector_cache: Some(pin),
        });
    }
    Ok(persisted)
}

/// Inspect names, not their contents: even a dangling pointer or an interrupted
/// legacy backup claims this index and must not admit the legacy writer.
fn physical_path_exists(path: &Path) -> Result<bool, ConstellationError> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(ConstellationError::IndexGenerationUnavailable {
            detail: format!("cannot inspect {}: {error}", path.display()),
        }),
    }
}

fn has_generation_manifest(index_root: &Path) -> Result<bool, ConstellationError> {
    let path = index_root.join(storage::GENERATIONS_DIR);
    let entries = match std::fs::read_dir(&path) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(ConstellationError::IndexGenerationUnavailable {
                detail: format!("cannot inspect {}: {error}", path.display()),
            });
        }
    };
    for entry in entries {
        let entry = entry.map_err(|error| ConstellationError::IndexGenerationUnavailable {
            detail: format!("cannot inspect {}: {error}", path.display()),
        })?;
        if entry
            .path()
            .extension()
            .is_some_and(|extension| extension == "json")
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn has_managed_index_state(index_root: &Path) -> Result<bool, ConstellationError> {
    for relative in [storage::CURRENT_FILE_NAME, storage::PROTOCOL_RELATIVE_PATH] {
        if physical_path_exists(&index_root.join(relative))? {
            return Ok(true);
        }
    }
    let entries = match std::fs::read_dir(index_root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(ConstellationError::IndexGenerationUnavailable {
                detail: format!("cannot inspect {}: {error}", index_root.display()),
            });
        }
    };
    for entry in entries {
        let entry = entry.map_err(|error| ConstellationError::IndexGenerationUnavailable {
            detail: format!("cannot inspect {}: {error}", index_root.display()),
        })?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        // A leftover backup proves the legacy-to-Constellation cutover began.
        // It is managed recovery state, not a table the legacy writer may reopen.
        if name.ends_with(".legacy-backup.lance") || name.ends_with(".legacy-backup") {
            return Ok(true);
        }
        if name.strip_suffix(".lance").is_some_and(|name| {
            name == super::manifest::TABLE_SECTIONS_V1
                || storage::ACTIVE_TABLES
                    .iter()
                    .any(|(_, table)| *table == name)
        }) {
            return Ok(true);
        }
    }
    has_generation_manifest(index_root)
}

/// Check managed metadata before a repair creates its journal. The caller
/// already holds the workspace lock; this never acquires the index owner.
pub(crate) fn preflight_repair_index(workspace: &Path) -> Result<(), ConstellationError> {
    if !has_managed_index_state(&workspace.join("lance"))? {
        return Ok(());
    }
    let mut budget =
        CaptureBudget::until(std::time::Instant::now() + CaptureLimits::default().budget);
    let root = super::source_root::OpenedSourceRoot::open_registered(workspace, &mut budget)?;
    let storage = storage::RootedIndexStorage::open_existing(&root, workspace)?;
    storage.repair_managed_state(workspace)?;
    Ok(())
}

#[cfg(test)]
type EdgeIdentity = (String, String, String, String, u64, u64);

#[cfg(test)]
fn exact_edge_set(
    expected: &std::collections::BTreeSet<EdgeIdentity>,
    rows: impl IntoIterator<Item = EdgeIdentity>,
) -> Result<(), ConstellationError> {
    let mut seen = std::collections::BTreeSet::new();
    for edge in rows {
        if !expected.contains(&edge) || !seen.insert(edge) {
            return Err(ConstellationError::IndexGenerationUnavailable {
                detail: "the pinned relations contain an unexpected or duplicate edge".to_string(),
            });
        }
    }
    if seen.len() != expected.len() {
        return Err(ConstellationError::IndexGenerationUnavailable {
            detail: "the pinned relations are missing captured edges".to_string(),
        });
    }
    Ok(())
}

#[cfg(test)]
async fn verify_captured_edges(
    reader: &super::lance_tables::OpenedTable,
    captured: &CapturedSourceView,
) -> Result<(), ConstellationError> {
    let batches = reader.query_batches().await?;
    verify_captured_edge_batches(&batches, captured)
}

#[cfg(test)]
pub(super) fn verify_captured_edge_batches(
    batches: &[arrow_array::RecordBatch],
    captured: &CapturedSourceView,
) -> Result<(), ConstellationError> {
    verify_artifact_edge_batches(batches, &captured.artifacts)
}

#[cfg(test)]
pub(super) fn verify_artifact_edge_batches(
    batches: &[arrow_array::RecordBatch],
    artifacts: &[Arc<super::capture::ParsedArtifact>],
) -> Result<(), ConstellationError> {
    verify_artifact_edge_batches_with_check(batches, artifacts, &|| Ok(()))
}

pub(super) fn verify_artifact_edge_batches_with_check(
    batches: &[arrow_array::RecordBatch],
    artifacts: &[Arc<super::capture::ParsedArtifact>],
    check: &(dyn Fn() -> Result<(), ConstellationError> + Sync),
) -> Result<(), ConstellationError> {
    use arrow_array::{Array, StringArray, UInt64Array};

    let mut expected = std::collections::BTreeSet::new();
    for artifact in artifacts {
        check()?;
        for edge in &artifact.outgoing {
            check()?;
            expected.insert((
                artifact.canonical_key.clone(),
                edge.target.clone(),
                edge.relation.clone(),
                artifact.source_digest.clone(),
                artifact.row_revision,
                artifact.incarnation,
            ));
        }
    }
    let mut seen = std::collections::BTreeSet::new();
    for batch in batches {
        check()?;
        let column = |name: &str| {
            batch
                .column_by_name(name)
                .and_then(|array| array.as_any().downcast_ref::<StringArray>())
                .ok_or_else(|| ConstellationError::IndexGenerationUnavailable {
                    detail: format!("invalid pinned relations column {name}"),
                })
        };
        let keys = column("canonical_key")?;
        let targets = column("target")?;
        let relations = column("relation")?;
        let digests = column("source_digest")?;
        let integer_column = |name: &str| {
            batch
                .column_by_name(name)
                .and_then(|array| array.as_any().downcast_ref::<UInt64Array>())
                .ok_or_else(|| ConstellationError::IndexGenerationUnavailable {
                    detail: format!("invalid pinned relations column {name}"),
                })
        };
        let revisions = integer_column("row_revision")?;
        let incarnations = integer_column("incarnation")?;
        for row in 0..batch.num_rows() {
            check()?;
            if keys.is_null(row)
                || targets.is_null(row)
                || relations.is_null(row)
                || digests.is_null(row)
                || revisions.is_null(row)
                || incarnations.is_null(row)
            {
                return Err(ConstellationError::IndexGenerationUnavailable {
                    detail: "the pinned relations contain a null edge identity".to_string(),
                });
            }
            let edge = (
                keys.value(row).to_owned(),
                targets.value(row).to_owned(),
                relations.value(row).to_owned(),
                digests.value(row).to_owned(),
                revisions.value(row),
                incarnations.value(row),
            );
            if !expected.contains(&edge) || !seen.insert(edge) {
                return Err(ConstellationError::IndexGenerationUnavailable {
                    detail: "the pinned relations contain an unexpected or duplicate edge"
                        .to_string(),
                });
            }
        }
    }
    check()?;
    if seen.len() != expected.len() {
        return Err(ConstellationError::IndexGenerationUnavailable {
            detail: "the pinned relations are missing captured edges".to_string(),
        });
    }
    Ok(())
}

#[cfg(all(test, feature = "semantic-search"))]
async fn verify_captured_rows_at_versions(
    root: &Path,
    marker: &super::manifest::ProtocolMarker,
    versions: super::manifest::TableVersions,
    captured: &CapturedSourceView,
) -> Result<(), ConstellationError> {
    use arrow_array::{Array, StringArray};
    let artifacts = super::publisher::artifacts_batch(
        &captured.artifacts,
        captured.index_epoch,
        &captured.checkout_id,
        &BTreeMap::new(),
    )?;
    let sections = super::publisher::sections_batch(captured, &BTreeMap::new())?;
    for (role, version, expected) in [
        ("artifacts", versions.artifacts, artifacts),
        ("sections", versions.sections, sections),
    ] {
        let expected_keys = expected
            .column_by_name("canonical_key")
            .and_then(|array| array.as_any().downcast_ref::<StringArray>())
            .ok_or_else(|| ConstellationError::IndexGenerationUnavailable {
                detail: format!("{role} expectation has no key"),
            })?;
        let mut remaining = BTreeMap::new();
        for row in 0..expected.num_rows() {
            if expected_keys.is_null(row)
                || remaining.insert(expected_keys.value(row), row).is_some()
            {
                return Err(ConstellationError::IndexGenerationUnavailable {
                    detail: format!("{role} expectation has duplicate or null keys"),
                });
            }
        }
        let reader =
            super::lance_tables::open_table_at_version(root, marker, role, version).await?;
        for batch in reader.query_batches().await? {
            let keys = batch
                .column_by_name("canonical_key")
                .and_then(|array| array.as_any().downcast_ref::<StringArray>())
                .ok_or_else(|| ConstellationError::IndexGenerationUnavailable {
                    detail: format!("{role} pin has no key"),
                })?;
            for row in 0..batch.num_rows() {
                if keys.is_null(row) {
                    return Err(ConstellationError::IndexGenerationUnavailable {
                        detail: format!("{role} pin has a null key"),
                    });
                }
                let Some(expected_row) = remaining.remove(keys.value(row)) else {
                    return Err(ConstellationError::IndexGenerationUnavailable {
                        detail: format!("{role} pin has an unexpected or duplicate key"),
                    });
                };
                for field in expected.schema().fields() {
                    let name = field.name().as_str();
                    // Model failures overwrite this shared column; the
                    // canonical parser cannot reconstruct operational state.
                    if matches!(
                        name,
                        "embedding"
                            | "profile_id"
                            | "semantic_state"
                            | "retry_after"
                            | "diagnostics"
                    ) {
                        continue;
                    }
                    let actual = batch.column_by_name(name).ok_or_else(|| {
                        ConstellationError::IndexGenerationUnavailable {
                            detail: format!("{role} pin lacks column {name}"),
                        }
                    })?;
                    let wanted = expected
                        .column_by_name(name)
                        .expect("field belongs to expected batch");
                    if actual.slice(row, 1).to_data() != wanted.slice(expected_row, 1).to_data() {
                        return Err(ConstellationError::IndexGenerationUnavailable {
                            detail: format!(
                                "{role} pin disagrees for {} column {name}",
                                keys.value(row)
                            ),
                        });
                    }
                }
            }
        }
        if !remaining.is_empty() {
            return Err(ConstellationError::IndexGenerationUnavailable {
                detail: format!("{role} pin is missing captured rows"),
            });
        }
    }
    Ok(())
}

/// Bind a fresh read's canonical payload to the durable identity of the
/// verified generation. Source identity is adopted only after matching key,
/// path and digest; a read without a baseline otherwise starts at revision 1.
fn capture_with_published_identity(
    captured: &CapturedSourceView,
    manifest: &GenerationManifest,
) -> Result<CapturedSourceView, ConstellationError> {
    let mismatch = || {
        let detail = format!(
            "the generation's durable identity disagrees with its confirmed capture: \
             checkout_id captured={} manifest={} | index_epoch captured={} manifest={} | \
             entries captured={} published={} | artifacts={} entries={}",
            captured.checkout_id,
            manifest.checkout_id,
            captured.index_epoch,
            manifest.index_epoch,
            captured.entries.len(),
            manifest.source_entries.len(),
            captured.artifacts.len(),
            captured.entries.len(),
        );
        ConstellationError::IndexGenerationUnavailable { detail }
    };
    if captured.checkout_id != manifest.checkout_id
        || captured.index_epoch != manifest.index_epoch
        || captured.entries.len() != manifest.source_entries.len()
        || captured.artifacts.len() != captured.entries.len()
    {
        return Err(mismatch());
    }
    let published: BTreeMap<_, _> = manifest
        .source_entries
        .iter()
        .map(|entry| (entry.canonical_key.as_str(), entry))
        .collect();
    if published.len() != manifest.source_entries.len() {
        return Err(mismatch());
    }
    let mut bound = (*captured).clone();
    for entry in &mut bound.entries {
        let source = published
            .get(entry.canonical_key.as_str())
            .ok_or_else(mismatch)?;
        if entry.relative_path != source.relative_path
            || entry.source_digest != source.source_digest
            || source.checkout_id != manifest.checkout_id
            || source.index_epoch != manifest.index_epoch
            || source.incarnation == 0
            || source.row_revision == 0
        {
            return Err(mismatch());
        }
        entry.incarnation = source.incarnation;
        entry.row_revision = source.row_revision;
    }
    let mut seen = std::collections::BTreeSet::new();
    for artifact in &mut bound.artifacts {
        let source = published
            .get(artifact.canonical_key.as_str())
            .ok_or_else(mismatch)?;
        if artifact.relative_path != source.relative_path
            || artifact.source_digest != source.source_digest
            || !seen.insert(artifact.canonical_key.clone())
        {
            return Err(mismatch());
        }
        let artifact = Arc::make_mut(artifact);
        artifact.incarnation = source.incarnation;
        artifact.row_revision = source.row_revision;
    }
    Ok(bound)
}

/// Reuse the publisher's independent exact-version read-back, rather than
/// accepting canonical records as proof that the published tables still exist.
async fn validate_physical_read_pins(
    index_root: &Path,
    descriptor: &CurrentDescriptor,
    manifest: &GenerationManifest,
    captured: &CapturedSourceView,
) -> Result<(), ConstellationError> {
    let marker = marker_for(manifest);
    let same_source = captured.is_complete()
        && descriptor.source_set_digest == captured.source_set_digest
        && descriptor.config_digest == captured.config_digest;
    let mut expected_edges: usize = captured
        .artifacts
        .iter()
        .map(|artifact| artifact.outgoing.len())
        .sum();
    for (role, version) in [
        (
            "artifacts",
            descriptor.effective_artifacts_version(manifest)?,
        ),
        (
            "relations",
            descriptor.effective_relations_version(manifest)?,
        ),
        ("sections", descriptor.effective_sections_version(manifest)?),
    ] {
        let reader =
            super::lance_tables::open_table_at_version(index_root, &marker, role, version).await?;
        let schema = reader.schema().await.map_err(|error| {
            ConstellationError::IndexGenerationUnavailable {
                detail: format!("cannot read the {role} schema at version {version}: {error}"),
            }
        })?;
        let expected_schema = super::lance_tables::schema_for_role(role)?;
        if schema.fields() != expected_schema.fields() {
            return Err(ConstellationError::IndexGenerationUnavailable {
                detail: format!("the {role} schema at version {version} is not the active schema"),
            });
        }
        if role == "relations" && !same_source {
            // A moved capture cannot prescribe the old generation's edge
            // count. Still read all pinned data in verify_staged below; its
            // artifact/section expectations always come from the manifest.
            expected_edges = reader.count_rows_where("true").await.map_err(|error| {
                ConstellationError::IndexGenerationUnavailable {
                    detail: format!("cannot count the pinned relations table: {error}"),
                }
            })?;
        }
    }

    let expected: BTreeMap<String, String> = manifest
        .source_entries
        .iter()
        .map(|entry| (entry.canonical_key.clone(), entry.source_digest.clone()))
        .collect();
    if expected.len() != manifest.source_entries.len()
        || (same_source
            && (captured.entries.len() != manifest.source_entries.len()
                // Both source-entry lists are in canonical relative-path order.
                || captured.entries.iter().zip(&manifest.source_entries).any(
                    |(entry, published)| {
                        published.canonical_key != entry.canonical_key
                            || published.relative_path != entry.relative_path
                            || published.source_digest != entry.source_digest
                    },
                )))
    {
        return Err(ConstellationError::IndexGenerationUnavailable {
            detail: "the generation's source membership disagrees with its confirmed capture"
                .to_string(),
        });
    }
    let section_digests = manifest
        .section_bindings
        .iter()
        .map(|section| {
            // validate_section_membership already proved every parent exists.
            (
                section.section_key.clone(),
                expected[&section.parent_key].clone(),
            )
        })
        .collect();
    let sections = super::publisher::SectionsExpectation {
        version: manifest.table_versions.sections,
        digests: section_digests,
    };
    let verification = if same_source {
        let bound = capture_with_published_identity(captured, manifest)?;
        super::publisher::verify_staged_with_operational_diagnostics(
            &super::publisher::VerificationRequest {
                index_root,
                marker: &marker,
                expected_version: manifest.table_versions.artifacts,
                expected: &expected,
                expected_relations_version: manifest.table_versions.relations,
                expected_edges,
                expected_capture: Some(&bound),
                expected_sections: &sections,
            },
        )
        .await
        .map(|_| ())
    } else {
        super::publisher::verify_historical_pins(&super::publisher::VerificationRequest {
            index_root,
            marker: &marker,
            expected_version: manifest.table_versions.artifacts,
            expected: &expected,
            expected_relations_version: manifest.table_versions.relations,
            expected_edges,
            expected_capture: None,
            expected_sections: &sections,
        })
        .await
    };
    verification.map_err(|error| ConstellationError::IndexGenerationUnavailable {
        detail: format!("the published generation's physical pins failed verification: {error}"),
    })?;
    Ok(())
}

/// One call that produces both halves of a read view.
///
/// `capture_for_read` followed by `ensure_read_view` written at a call site is
/// the same sequence this performs, with one difference that matters: the
/// capture is kept. `ensure_read_view` returns a `Persisted` view that carries
/// the manifest, not the bytes the caller just confirmed — so a caller that
/// wanted the records as well would have to hold two `Arc`s and hope they were
/// the same capture. Here they provably are: the `Arc` handed in is the one
/// wrapped in the result.
///
/// `previous` carries the prior capture forward so `incarnation` and
/// `row_revision` keep moving across reads; passing `None` observes every
/// artifact as new, which is right for a first read and wrong for a
/// steady-state one.
///
/// Takes no owner, no `WorkspaceLock`, writes nothing, and never triggers
/// maintenance or a model download.
///
/// # Errors
///
/// [`ConstellationError::SourceBusy`] when the source is moving, and
/// [`ConstellationError::IndexGenerationUnavailable`] when a pointer exists but
/// its manifest cannot be verified — the same errors the two halves raise, and
/// never a silent substitution.
pub async fn open_workspace_read(
    workspace: &Path,
    previous: Option<Arc<CapturedSourceView>>,
    limits: CaptureLimits,
) -> Result<super::workspace_read::WorkspaceRead, ConstellationError> {
    // The durable identity (`checkout_id` / `index_epoch`) is path-derived —
    // `path_bound_checkout_id` hashes the index root **as spelled**. A caller
    // may hand in any spelling of the workspace (a symlinked `/var/...` on
    // macOS, a relative path, a `..` segment), while `maintain_index` always
    // works on the canonicalized root. Without this normalization the same
    // physical index mints two different checkout ids, and the published
    // manifest's durable identity disagrees with this fresh capture —
    // `IndexGenerationUnavailable` on a read that should have matched.
    // Canonicalize once here so read and publish see one path.
    let workspace = &workspace
        .canonicalize()
        .unwrap_or_else(|_| workspace.to_path_buf());
    let mut request = CaptureRequest::new(workspace);
    if let Some(previous) = previous {
        request = request.with_previous(previous);
    }
    let captured = Arc::new(capture_source(&request, limits).await?);
    if !captured.coverage.is_complete() {
        return Err(ConstellationError::SourceUnavailable {
            detail: format!(
                "canonical source capture is incomplete: {:?}",
                captured.diagnostics
            ),
        });
    }
    let view = ensure_read_view(workspace, Arc::clone(&captured)).await?;
    Ok(super::workspace_read::WorkspaceRead::from_parts(
        workspace, view, captured,
    ))
}

/// Resolve a single selector before requiring a publishable read view.
/// Collision-only captures remain private to this operation and can never be
/// used as a list or search view.
pub async fn open_workspace_selector_with_permit(
    workspace: &Path,
    guard: &dyn crate::workspace::lock::WorkspaceReadPermit,
    input: &str,
) -> Result<Option<super::workspace_read::SelectedWorkspaceRead>, ConstellationError> {
    open_workspace_selector_with_limits(workspace, guard, input, CaptureLimits::default()).await
}

pub(crate) async fn open_workspace_selector_with_limits(
    workspace: &Path,
    guard: &dyn crate::workspace::lock::WorkspaceReadPermit,
    input: &str,
    limits: CaptureLimits,
) -> Result<Option<super::workspace_read::SelectedWorkspaceRead>, ConstellationError> {
    use crate::artifact::canonical_key::{ArtifactCandidate, ResolveError, resolve_artifact};
    crate::workspace::lock::WorkspaceReadPermit::matches_workspace(guard, workspace).map_err(
        |error| ConstellationError::Io {
            detail: format!("invalid workspace read permit: {error}"),
        },
    )?;
    let captured = Arc::new(
        capture_source(&CaptureRequest::new(workspace), limits)
            .await
            .map_err(|error| {
                ConstellationError::Resolve(ResolveError::IncompleteCapture {
                    message: error.to_string(),
                })
            })?,
    );
    let complete = captured.confirmed && captured.is_complete();
    let resolved = if complete {
        let candidates: Vec<_> = captured
            .artifacts
            .iter()
            .map(|artifact| ArtifactCandidate {
                canonical_key: artifact.canonical_key.clone(),
                display_id: artifact.display_id.clone(),
                title: artifact.title.clone(),
                relative_path: PathBuf::from(&artifact.relative_path),
            })
            .collect();
        resolve_artifact(input, &candidates)
    } else if captured.diagnostic_inventory().is_some() {
        resolve_diagnostic_artifact(&captured, input)
    } else {
        Err(ResolveError::IncompleteCapture {
            message: format!(
                "canonical source capture is incomplete: {:?}",
                captured.diagnostics
            ),
        })
    }
    .map_err(ConstellationError::Resolve)?;
    // A selector refusal may diagnose a collision independently, but neither
    // a successful payload nor a complete-negative result can hide a broken
    // managed generation. Validate its manifest and physical pins even when
    // the current capture is a collision-only diagnostic inventory.
    let view = ensure_read_view_inner(workspace, Arc::clone(&captured)).await?;
    let Some(resolved) = resolved else {
        return Ok(None);
    };
    let read = super::workspace_read::WorkspaceRead::from_parts(workspace, view, captured);
    Ok(Some(super::workspace_read::SelectedWorkspaceRead::new(
        read,
        resolved.identity.canonical_key,
    )))
}

/// Open an ordinary workspace view under an existing shared or exclusive
/// workspace permit. It must belong to this workspace and cannot be a
/// transaction-scoped repair guard; no second workspace lock is acquired.
pub async fn open_workspace_read_with_permit(
    workspace: &Path,
    guard: &dyn crate::workspace::lock::WorkspaceReadPermit,
) -> Result<super::workspace_read::WorkspaceRead, ConstellationError> {
    crate::workspace::lock::WorkspaceReadPermit::matches_workspace(guard, workspace).map_err(
        |error| ConstellationError::Io {
            detail: format!("invalid workspace read permit: {error}"),
        },
    )?;
    open_workspace_read(workspace, None, CaptureLimits::default()).await
}

/// Capture the entire corpus under an existing workspace guard. Unlike an
/// ordinary read view, this explicitly exposes conflict claimants separately.
/// Unreadable or otherwise incomplete inventories are refused.
pub async fn capture_full_workspace_with_permit(
    workspace: &Path,
    guard: &crate::workspace::WorkspaceLock,
) -> Result<Arc<CapturedSourceView>, ConstellationError> {
    crate::workspace::lock::WorkspaceReadPermit::matches_workspace(guard, workspace).map_err(
        |error| ConstellationError::Io {
            detail: format!("invalid workspace read permit: {error}"),
        },
    )?;
    let captured =
        capture_source(&CaptureRequest::new(workspace), CaptureLimits::default()).await?;
    if !captured.confirmed || (!captured.is_complete() && captured.diagnostic_inventory().is_none())
    {
        return Err(ConstellationError::Resolve(
            crate::artifact::canonical_key::ResolveError::IncompleteCapture {
                message: format!(
                    "canonical source capture is incomplete: {:?}",
                    captured.diagnostics
                ),
            },
        ));
    }
    Ok(Arc::new(captured))
}

/// Resolve one selector against the complete canonical census while a
/// workspace guard is already held, including every conflict claimant.
pub async fn resolve_workspace_selector_with_permit(
    workspace: &Path,
    guard: &crate::workspace::WorkspaceLock,
    input: &str,
) -> Result<Option<crate::artifact::canonical_key::ResolvedArtifact>, ConstellationError> {
    use crate::artifact::canonical_key::{ArtifactCandidate, ResolveError, resolve_artifact};
    crate::workspace::lock::WorkspaceReadPermit::matches_workspace(guard, workspace).map_err(
        |error| ConstellationError::Io {
            detail: format!("invalid workspace read permit: {error}"),
        },
    )?;
    let captured =
        capture_source(&CaptureRequest::new(workspace), CaptureLimits::default()).await?;
    if !captured.is_complete() {
        if captured.diagnostic_inventory().is_some() {
            return resolve_diagnostic_artifact(&captured, input)
                .map_err(ConstellationError::Resolve);
        }
        return Err(ConstellationError::Resolve(
            ResolveError::IncompleteCapture {
                message: format!(
                    "canonical source capture is incomplete: {:?}",
                    captured.diagnostics
                ),
            },
        ));
    }
    let candidates: Vec<_> = captured
        .artifacts
        .iter()
        .map(|artifact| ArtifactCandidate {
            canonical_key: artifact.canonical_key.clone(),
            display_id: artifact.display_id.clone(),
            title: artifact.title.clone(),
            relative_path: std::path::PathBuf::from(&artifact.relative_path),
        })
        .collect();
    resolve_artifact(input, &candidates).map_err(ConstellationError::Resolve)
}

/// Whether this workspace's index has been cut over to Constellation.
///
/// This is the branch a read path takes **before** it decides whether opening a
/// legacy `LanceStore` is legitimate. It inspects only protocol paths and
/// managed dataset/backup names; opening a legacy store is a migration run.
///
/// # What counts as migrated
///
/// * A `PROTOCOL.json` in any state other than absent — `Active` (published) or
///   `Initializing` (bootstrap in flight). Both own the index; a bootstrap that
///   was interrupted is still a Constellation index, and treating it as legacy
///   is exactly how a half-built index gets a second set of tables beside it.
/// * Physical `CURRENT`, active dataset or generation-manifest names, even if
///   the pointer is damaged or its marker was lost.
/// * A `*.legacy-backup.lance` left by interrupted bootstrap, which cannot
///   safely be reopened through the legacy store.
///
/// # What happens on a damaged marker
///
/// [`IndexProtocolState`] is returned only for a marker that parses. A
/// `PROTOCOL.json` that does **not** parse means the index claims Constellation
/// and cannot say what it published — the two states are "a Constellation index"
/// and "a broken Constellation index", never "a legacy index". Reporting
/// `false` there would hand a damaged workspace to the legacy writer.
pub fn workspace_is_migrated(workspace: &Path) -> bool {
    let index_root = workspace.join(MaintainCapability::INDEX_DIR);
    match super::storage::read_marker(&index_root) {
        Ok(IndexProtocolState::Uninitialized) => {
            has_managed_index_state(&index_root).unwrap_or(true)
        }
        // Any marker state, or a marker that does not parse: the index claims
        // Constellation either way.
        Ok(_) | Err(_) => true,
    }
}

/// A pinned view: exact table versions, nothing newer.
///
/// There is deliberately no `open_pinned_view_at_latest` and no
/// retry-on-stale variant. A reader that refreshed itself would be answering a
/// different question than the one that pinned it, and the one that pinned it
/// is the one whose answer the caller is going to trust.
#[derive(Debug, Clone)]
pub struct PinnedVectorView {
    pub descriptor: CurrentDescriptor,
    pub manifest: Arc<GenerationManifest>,
    pub artifacts_version: u64,
    pub relations_version: u64,
    /// The exact sections version this generation pins.
    ///
    /// Always present: the triple is mandatory. A generation that publishes
    /// **no** semantic sections pins the version its empty commit produced and
    /// carries an empty `section_bindings`, which is how "this generation has
    /// no sections" is now said — instead of the `None` that used to mean both
    /// "no sections" and "written before the table existed".
    pub sections_version: u64,
}

/// Open the generation a descriptor names, at its **exact** versions.
///
/// # Errors
///
/// [`ConstellationError::IndexGenerationUnavailable`] when the manifest is
/// missing, fails its checksum, names a different generation than `CURRENT`,
/// or does not pin a complete artifacts/relations/sections triple. Never a
/// fallback to latest.
pub fn open_pinned_view(
    index_root: &Path,
    descriptor: &CurrentDescriptor,
) -> Result<PinnedVectorView, ConstellationError> {
    let manifest = Arc::new(storage::read_manifest(index_root, descriptor)?);
    manifest.require_addressable()?;

    if manifest.generation_id != descriptor.generation_id {
        return Err(ConstellationError::IndexGenerationUnavailable {
            detail: format!(
                "CURRENT names `{}` but its manifest is `{}`",
                descriptor.generation_id, manifest.generation_id
            ),
        });
    }
    if !manifest.table_versions.is_publishable() {
        return Err(ConstellationError::IndexGenerationUnavailable {
            detail: format!(
                "generation `{}` names table versions {:?}; a coherent triple needs all three",
                manifest.generation_id, manifest.table_versions
            ),
        });
    }
    // The recorded membership must be internally true before a reader serves
    // it: keys sorted and unique, and every parent present. A manifest that
    // fails this is not a generation whose section set can be reasoned about.
    manifest.validate_section_membership()?;

    Ok(PinnedVectorView {
        descriptor: descriptor.clone(),
        artifacts_version: descriptor.effective_artifacts_version(&manifest)?,
        relations_version: descriptor.effective_relations_version(&manifest)?,
        sections_version: descriptor.effective_sections_version(&manifest)?,
        manifest,
    })
}

/// Stop admitting maintenance.
///
/// Admission stops first; joins come next; the owner is released last. The
/// function gets that ordering for free by not holding an owner itself:
/// `acquire_owner` returns a guard scoped to a single maintenance pass, so by
/// the time this runs no guard of ours is live.
///
/// Reads are unaffected — a query keeps answering during a graceful stop,
/// because refusing reads would turn a shutdown into an outage.
///
/// A model soft timeout does **not** kill a native call. That belongs to the
/// inference worker, and it is why shutdown joins rather than detaches: a
/// detached worker still holding publisher capability would let a
/// shutting-down process publish.
pub fn shutdown_runtime() -> Result<(), ConstellationError> {
    ADMITTING.store(false, Ordering::SeqCst);
    // Retention stays off across a restart too: nothing here removes a
    // generation, a table version, or a lock inode.
    storage::assert_retention_policy()
}

/// What one completion pass achieved.
///
/// The fields exist so that "embedded 3" can never be confused with
/// "embedded 0 because 4 could not be judged". Both are the same count of
/// successes over a different total, and only `eligible_keys` beside
/// `cannot_judge` tells them apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddingBatchOutcome {
    /// The profile every vector was published against. It comes from the
    /// **prepared batch**, which admission resolved — never from a caller and
    /// never from whatever the index happens to name now.
    pub profile_id: String,
    /// Keys with a completed result are no longer eligible; this contains only
    /// work still eligible for another embedding pass after publication.
    pub eligible_keys: Vec<String>,
    /// Vectors that were written — rows the guarded update actually moved.
    pub published: Vec<String>,
    /// Keys whose completion matched no row — the row moved, or the profile
    /// it was admitted under is no longer the row's. **Not** a failure; it is
    /// the expected outcome of a stale worker, and it is counted rather than
    /// retried.
    pub stale: Vec<String>,
    /// Rows whose binding could not be confirmed at all, with the reason.
    pub cannot_judge: Vec<(String, String)>,
}

impl EmbeddingBatchOutcome {
    /// Whether every captured row's eligibility was decided.
    pub fn is_complete(&self) -> bool {
        self.cannot_judge.is_empty()
    }
}

/// The engine this build embeds with.
///
/// Identifies the **engine**, not the crate: it must change whenever the
/// `tract-onnx` dependency or the pooling/normalisation it performs changes,
/// because vectors from two engines are not interchangeable.
///
/// Lives here rather than in `embed` because it is part of the *profile
/// identity* and must travel with it; a caller must never supply it, for the
/// same reason it must never supply a `profile_id`.
///
/// Gated with the only body that uses it, so the default build does not warn
/// on a constant it cannot act on.
#[cfg(feature = "semantic-search")]
pub const ENGINE_VERSION: &str = "tract-onnx-0.23";

/// The "is there embed work" answer, before the model is paid for.
///
/// Counts come from the same `artifacts_eligibility` the admission path uses,
/// so what this reports is what [`prepare_embedding_batch`] would find.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EmbedPrecheck {
    /// Rows whose vector the current profile still owes.
    pub eligible: usize,
    /// Rows already bound to the current profile and `ready`.
    pub current: usize,
    /// Rows whose eligibility could not be decided.
    pub cannot_judge: usize,
}

/// Decide whether an explicit `embed` has work **without** loading weights.
///
/// The capture alone cannot answer "nothing to do" — only the stored binding
/// can. This runs the admission path's first half (profile → capture →
/// tables → eligibility) and stops before any job is admitted, any vector is
/// computed, and any row is written.
///
/// `Ok(None)` is an honest abstention, not an error: no published
/// generation, no cached snapshot to checksum, an owner held by another
/// pass — in each case the caller proceeds to the model path, where
/// [`prepare_embedding_batch`] recomputes the same eligibility and does the
/// admission properly. Profile resolution reads only files already in the
/// cache; it never downloads and never loads weights.
#[cfg(feature = "semantic-search")]
pub async fn embedding_precheck(
    workspace: &Path,
) -> Result<Option<EmbedPrecheck>, ConstellationError> {
    let basis = open_rooted_canonical_read(workspace, CaptureLimits::default()).await?;
    if !basis.is_persisted() {
        return Ok(None);
    }
    let prefix = rooted_semantic_prefix(&basis)?;
    let model = rooted_semantic_model(&basis)?;
    let repo = rooted_semantic_repository(&model)?;
    let Ok(resolved) = super::jobs::ResolvedProfile::open(
        &crate::embed::resolve_cache_dir(),
        repo,
        ENGINE_VERSION,
        prefix,
    ) else {
        return Ok(None);
    };
    let profile_id = resolved.profile.profile_id();
    if rooted_semantic_profile(&basis).is_some_and(|served| served != profile_id) {
        return Err(ConstellationError::ProfileIncompatible {
            detail: "cached model differs from the served semantic profile".into(),
        });
    }
    let keys: std::collections::HashSet<&str> = basis
        .census()
        .artifacts()
        .iter()
        .map(|artifact| artifact.canonical_key.as_str())
        .collect();
    let expected = rooted_expected_semantic_rows(&basis, &keys)?;
    let current = count_rooted_semantic(&basis, &profile_id).await?;
    if current > expected {
        return Err(ConstellationError::IndexGenerationUnavailable {
            detail: "semantic cache has more current rows than captured inputs".into(),
        });
    }
    Ok(Some(EmbedPrecheck {
        eligible: expected - current,
        current,
        cannot_judge: 0,
    }))
}

/// Feature-off abstains the way `Ok(None)` does: nothing to report.
#[cfg(not(feature = "semantic-search"))]
pub async fn embedding_precheck(
    _workspace: &Path,
) -> Result<Option<EmbedPrecheck>, ConstellationError> {
    Ok(None)
}

/// Whether this process still admits maintenance.
pub fn is_admitting() -> bool {
    ADMITTING.load(Ordering::SeqCst)
}

/// One commit that ran, as reported to the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitSummary {
    /// `merge`, `column_update` or `delete`.
    pub kind: &'static str,
    pub version: u64,
    /// Rows affected. `0` is a legitimate outcome — "matched nothing" is not
    /// the same as "the commit failed", and the two are told apart here.
    pub rows_affected: u64,
}

/// What one maintenance pass did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconcileOutcome {
    pub progress: super::publisher::BootstrapProgress,
    pub generation_id: String,
    pub table_versions: super::manifest::TableVersions,
    pub commits: Vec<CommitSummary>,
    /// Populated when a stage ran and was verified. `None` when nothing was
    /// staged — a real outcome, and `commits` says which it was.
    pub verification: Option<super::publisher::VerificationReport>,
    /// Head versions **after** any conditional restore. The pre-restore pair
    /// is never what gets published.
    pub head_versions: super::manifest::TableVersions,
    /// What the trigram side-index did this pass: `Bound` means it was rebuilt
    /// from the published generation's exact bytes, `Drifted` means a source
    /// moved mid-build and reads must fall back, `Missing`/`Stale` before a
    /// heal attempt stay `None`-adjacent — the field is `None` only when the
    /// pass never reached the point of tagging.
    pub lexical_index: Option<super::lexical_index::LexicalRebind>,
}

/// A published generation, as the caller receives it.
#[derive(Debug, Clone)]
pub struct PublishedReadView {
    pub descriptor: CurrentDescriptor,
    pub manifest: Arc<GenerationManifest>,
}

/// Bind the trigram side-index to `manifest`'s generation.
///
/// Skips the rebuild entirely when the existing tag already names this
/// generation and digest — the common case for no-op passes. A rebuild
/// failure degrades to `None` in the outcome rather than failing the pass:
/// the pinned scan answers the same queries, slower.
fn rebind_lexical_index(
    publisher: &super::publisher::RootedIndexPublisher,
    guard: &crate::workspace::lock::RootedIndexWorkspaceLock<'_>,
    manifest: &GenerationManifest,
    captured: &CapturedSourceView,
    deadline: std::time::Instant,
) -> Option<super::lexical_index::LexicalRebind> {
    match super::lexical_index::rebuild_rooted_for_generation(
        publisher, guard, manifest, captured, deadline,
    ) {
        Ok(result) => result,
        Err(error) => {
            tracing::warn!(
                generation_id = %manifest.generation_id,
                error = %error,
                "rooted lexical index rebuild failed; the pinned scan remains authoritative"
            );
            None
        }
    }
}

/// The manifest a pass treats as its baseline.
///
/// Now a **validation**, not a substitution: the manifest's own triple is the
/// baseline, and the descriptor's `effective_*` calls confirm it is complete
/// and belongs to the descriptor's generation. It used to overwrite the
/// manifest's artifacts and sections pins with heads the descriptor carried
/// separately, which is how `CURRENT` became a second authority for table
/// versions. A drain now publishes a new generation, so there is nothing to
/// substitute.
///
/// One definition, three callers: [`maintain_index`],
/// [`prepare_embedding_batch`] and [`complete_embedding_batch`] must all agree
/// on what "the published state" is, or a pass that restores will restore to a
/// different place than the one its neighbour published.
pub(super) fn published_baseline(
    descriptor: &CurrentDescriptor,
    published: &GenerationManifest,
) -> Result<GenerationManifest, ConstellationError> {
    // All three legs, so an incomplete or torn triple is refused here rather
    // than half-honoured: a baseline that pinned artifacts and relations while
    // leaving sections to a caller would let a stale section head survive.
    let artifacts = descriptor.effective_artifacts_version(published)?;
    let relations = descriptor.effective_relations_version(published)?;
    let sections = descriptor.effective_sections_version(published)?;
    let mut baseline = published.clone();
    // Qualified like every other `TableVersions` reference in this file
    // (lines 593, 600, 690, 2082) rather than imported, so the type is named
    // the same way wherever a reader meets it.
    baseline.table_versions = super::manifest::TableVersions::new(artifacts, relations, sections);
    Ok(baseline)
}

/// Compare the open tables' physical heads against `baseline` and rewind the
/// diverged ones, returning the versions that exist **after** any restore.
///
/// The shared form of [`maintain_index`]'s recovery step, and the reason
/// admission and completion run it too: all three read the tables as the
/// published baseline, so a head an abandoned pass left behind would
/// otherwise be spliced into their work — a `pending` or `failed` state with
/// no job naming it, or a vector whose binding was never recorded.
///
/// Each restore creates a NEW physical head, so the returned versions are
/// re-read afterwards and are never the pre-restore numbers. Only the affected
/// table is rewound — and all three heads are compared, because the published
/// set is now always a complete triple.
///
/// # Errors
///
/// [`ConstellationError::IndexGenerationUnavailable`] when a pinned version is
/// gone. Explicitly unavailable, never a jump to latest.
pub(super) async fn restore_diverged_heads(
    tables: &super::lance_tables::IndexTables,
    baseline: &GenerationManifest,
    publisher: &super::publisher::RootedIndexPublisher,
    repair: Option<&crate::workspace::lock::RootedRepairIndexAdmission<'_>>,
    deadline: std::time::Instant,
) -> Result<super::manifest::TableVersions, ConstellationError> {
    let heads = tables.head_versions().await?;
    for (role, head, pinned) in [
        (
            "artifacts",
            heads.artifacts,
            baseline.table_versions.artifacts,
        ),
        (
            "relations",
            heads.relations,
            baseline.table_versions.relations,
        ),
        ("sections", heads.sections, baseline.table_versions.sections),
    ] {
        if head == pinned {
            continue;
        }
        let guard = rooted_workspace_guard(publisher, repair, deadline).await?;
        let (_, current) =
            publisher
                .current()?
                .ok_or_else(|| ConstellationError::IndexGenerationUnavailable {
                    detail: "cannot restore without the exact published baseline".into(),
                })?;
        if &current != baseline {
            return Err(ConstellationError::IndexGenerationUnavailable {
                detail: "restore baseline differs from the owner-validated manifest".into(),
            });
        }
        maintenance_budget(deadline)?;
        tables
            .restore_rooted_role_with_deadline(role, pinned, publisher, &guard, deadline)
            .await?;
        drop(guard);
    }
    tables.head_versions().await
}
pub(super) struct RepairContext<'a> {
    admission: &'a crate::workspace::lock::RepairIndexAdmission<'a>,
}

pub(super) async fn acquire_index_workspace_lock(
    workspace: &Path,
    repair: Option<&RepairContext<'_>>,
) -> Result<crate::workspace::WorkspaceLock, ConstellationError> {
    let result = match repair {
        Some(repair) => {
            crate::workspace::lock::acquire_repair_workspace_lock(repair.admission).await
        }
        None => crate::workspace::acquire_workspace_lock(workspace).await,
    };
    result.map_err(|error| ConstellationError::Io {
        detail: format!("cannot lock the workspace for index maintenance: {error}"),
    })
}

fn report_reconcile_timing(stage: &str, started: std::time::Instant, count: usize) {
    if std::env::var_os("FORGEPLAN_RECONCILE_TIMING").as_deref() == Some(std::ffi::OsStr::new("1"))
    {
        eprintln!(
            "forgeplan_reconcile_timing stage={stage} elapsed_ns={} count={count}",
            started.elapsed().as_nanos()
        );
    }
}

pub(super) fn maintenance_budget(
    deadline: std::time::Instant,
) -> Result<std::time::Duration, ConstellationError> {
    if !is_admitting() {
        return Err(ConstellationError::IndexBusy {
            detail: "maintenance admission is closed".into(),
        });
    }
    deadline
        .checked_duration_since(std::time::Instant::now())
        .filter(|remaining| !remaining.is_zero())
        .ok_or_else(|| ConstellationError::IndexBusy {
            detail: "maintenance deadline expired".into(),
        })
}

async fn rooted_workspace_guard<'a>(
    publisher: &'a super::publisher::RootedIndexPublisher,
    repair: Option<&'a crate::workspace::lock::RootedRepairIndexAdmission<'_>>,
    deadline: std::time::Instant,
) -> Result<crate::workspace::lock::RootedIndexWorkspaceLock<'a>, ConstellationError> {
    maintenance_budget(deadline)?;
    let result = match repair {
        Some(admission) => {
            crate::workspace::lock::acquire_rooted_repair_workspace_lock(admission, deadline).await
        }
        None => crate::workspace::lock::acquire_rooted_workspace_lock(publisher, deadline).await,
    };
    let guard = result.map_err(|error| ConstellationError::Io {
        detail: format!("cannot acquire rooted index workspace guard: {error}"),
    })?;
    guard
        .validate_for(publisher)
        .map_err(|error| ConstellationError::Io {
            detail: error.to_string(),
        })?;
    maintenance_budget(deadline)?;
    Ok(guard)
}

fn active_rooted_marker(
    publisher: &super::publisher::RootedIndexPublisher,
    descriptor: &CurrentDescriptor,
) -> Result<super::manifest::ProtocolMarker, ConstellationError> {
    let marker = match publisher.marker()? {
        IndexProtocolState::Active(marker) => marker,
        _ => {
            return Err(ConstellationError::IndexGenerationUnavailable {
                detail: "an active managed index is required".into(),
            });
        }
    };
    marker.check_identity(&path_bound_checkout_id(
        &publisher.workspace().join("lance"),
    ))?;
    if marker.checkout_id != descriptor.checkout_id || marker.index_epoch != descriptor.index_epoch
    {
        return Err(ConstellationError::IndexIdentityMismatch {
            detail: "marker and current generation identity differ".into(),
        });
    }
    Ok(marker)
}

fn repair_member_pending(manifest: &GenerationManifest, key: &str) -> bool {
    manifest
        .vector_repair_v1
        .as_ref()
        .and_then(|record| record.members.get(key))
        .is_some_and(|member| {
            matches!(
                member.state,
                super::manifest::VectorRepairMemberState::Pending
                    | super::manifest::VectorRepairMemberState::Unresolved
            )
        })
}

fn validate_captured_profile(
    captured: &CapturedSourceView,
    profile: &super::jobs::EmbeddingProfile,
) -> Result<(), ConstellationError> {
    if captured.body_prefix_chars != profile.body_prefix_chars
        || captured.layout.fingerprint() != profile.section_layout_fingerprint
    {
        return Err(ConstellationError::ProfileIncompatible {
            detail: "profile prefix or section layout differs from the captured full configuration"
                .into(),
        });
    }
    Ok(())
}

fn require_same_capture(
    captured: &CapturedSourceView,
    recheck: &CapturedSourceView,
) -> Result<(), ConstellationError> {
    if !captured.is_complete()
        || !recheck.is_complete()
        || captured.checkout_id != recheck.checkout_id
        || captured.index_epoch != recheck.index_epoch
        || captured.source_set_digest != recheck.source_set_digest
        || captured.config_digest != recheck.config_digest
        || captured.enumerated_paths != recheck.enumerated_paths
    {
        return Err(ConstellationError::SourceUnavailable {
            detail: "complete canonical source or configuration moved during publication".into(),
        });
    }
    Ok(())
}

async fn capture_rooted_for_index(
    publisher: &super::publisher::RootedIndexPublisher,
    guard: &crate::workspace::lock::RootedIndexWorkspaceLock<'_>,
    marker: &super::manifest::ProtocolMarker,
    previous: Option<Arc<GenerationManifest>>,
    limits: CaptureLimits,
    budget: &mut super::capture::CaptureBudget,
) -> Result<Arc<CapturedSourceView>, ConstellationError> {
    guard
        .validate_for(publisher)
        .map_err(|error| ConstellationError::Io {
            detail: format!("invalid index workspace guard: {error}"),
        })?;
    let mut request = CaptureRequest::new(publisher.workspace());
    if let Some(previous) = previous {
        request = request.with_published_manifest(previous);
    }
    let capture = super::capture::capture_source_at_with_budget(
        &request,
        limits,
        budget,
        publisher.opened_root(),
        &marker.checkout_id,
        marker.index_epoch,
        super::capture::FilesystemSupport::Supported,
    )
    .await?;
    Ok(Arc::new(capture))
}

async fn recheck_rooted_for_index(
    publisher: &super::publisher::RootedIndexPublisher,
    guard: &crate::workspace::lock::RootedIndexWorkspaceLock<'_>,
    marker: &super::manifest::ProtocolMarker,
    previous: Option<Arc<GenerationManifest>>,
    expected: &CapturedSourceView,
    limits: CaptureLimits,
    budget: &mut super::capture::CaptureBudget,
) -> Result<Arc<CapturedSourceView>, ConstellationError> {
    guard
        .validate_for(publisher)
        .map_err(|error| ConstellationError::Io {
            detail: format!("invalid index workspace guard: {error}"),
        })?;
    let mut request = CaptureRequest::new(publisher.workspace());
    if let Some(previous) = previous {
        request = request.with_published_manifest(previous);
    }
    let canonical = capture_source_at_with_mode_and_budget(
        &request,
        limits,
        budget,
        RootedCaptureOptions::new(
            publisher.opened_root(),
            &marker.checkout_id,
            marker.index_epoch,
            super::capture::FilesystemSupport::Supported,
            CaptureMode::CanonicalRead,
        ),
    )
    .await?;
    if !canonical_capture_matches(expected, &canonical) {
        return Err(ConstellationError::SourceUnavailable {
            detail: "canonical source, config, layout or diagnostics moved during publication"
                .into(),
        });
    }
    Ok(Arc::new(canonical))
}

async fn open_rooted_pins(
    publisher: &super::publisher::RootedIndexPublisher,
    guard: &crate::workspace::lock::RootedIndexWorkspaceLock<'_>,
    marker: &super::manifest::ProtocolMarker,
    versions: super::manifest::TableVersions,
    deadline: std::time::Instant,
) -> Result<super::lance_tables::ConfinedReadTables, ConstellationError> {
    use super::lance_tables::{ConfinedReadTables, open_table_at_version_confined};
    use super::read_backend::{ConfinedReadBackend, ReadStage};
    guard
        .validate_for(publisher)
        .map_err(|error| ConstellationError::Io {
            detail: error.to_string(),
        })?;
    let held_index =
        guard
            .index_dir()
            .map_err(|error| ConstellationError::IndexGenerationUnavailable {
                detail: error.to_string(),
            })?;
    let index = held_index.as_read_dir().map_err(|error| {
        ConstellationError::IndexGenerationUnavailable {
            detail: error.to_string(),
        }
    })?;
    let backend = Arc::new(ConfinedReadBackend::from_index(
        publisher.opened_root(),
        publisher.workspace(),
        &index,
        Arc::new(ReadStage::new(deadline)),
    )?);
    let path = publisher.workspace().join("lance");
    Ok(ConfinedReadTables {
        artifacts: open_table_at_version_confined(
            &path,
            marker,
            "artifacts",
            versions.artifacts,
            &backend,
        )
        .await?,
        relations: open_table_at_version_confined(
            &path,
            marker,
            "relations",
            versions.relations,
            &backend,
        )
        .await?,
        sections: open_table_at_version_confined(
            &path,
            marker,
            "sections",
            versions.sections,
            &backend,
        )
        .await?,
    })
}

fn map_verification_failure(
    error: super::publisher::VerifyFailure,
    context: &str,
) -> ConstellationError {
    match error {
        super::publisher::VerifyFailure::Deadline(error) => error,
        error => ConstellationError::IndexGenerationUnavailable {
            detail: format!("{context}: {error}"),
        },
    }
}

async fn verify_rooted_staging(
    publisher: &super::publisher::RootedIndexPublisher,
    guard: &crate::workspace::lock::RootedIndexWorkspaceLock<'_>,
    marker: &super::manifest::ProtocolMarker,
    versions: super::manifest::TableVersions,
    captured: &CapturedSourceView,
    deadline: std::time::Instant,
) -> Result<super::publisher::VerificationReport, ConstellationError> {
    use super::publisher::{SectionsExpectation, VerificationRequest, verify_confined_pins};
    let tables = open_rooted_pins(publisher, guard, marker, versions, deadline).await?;
    if tables
        .artifacts
        .count_rows_where("semantic_state = 'ready' AND embedding IS NULL")
        .await?
        != 0
        || tables
            .sections
            .count_rows_where("semantic_state = 'ready' AND embedding IS NULL")
            .await?
            != 0
    {
        return Err(ConstellationError::IndexGenerationUnavailable {
            detail: "an exact pinned ready row has no physical vector".into(),
        });
    }
    let index_path = publisher.workspace().join("lance");
    let expected: BTreeMap<String, String> = captured
        .entries
        .iter()
        .map(|entry| (entry.canonical_key.clone(), entry.source_digest.clone()))
        .collect();
    let mut section_digests = BTreeMap::new();
    for section in &captured.sections {
        let digest = expected.get(&section.parent_key).ok_or_else(|| {
            ConstellationError::SourceUnavailable {
                detail: format!("section {} has no captured parent", section.canonical_key),
            }
        })?;
        section_digests.insert(section.canonical_key.clone(), digest.clone());
    }
    let sections = SectionsExpectation {
        version: versions.sections,
        digests: section_digests,
    };
    let request = VerificationRequest {
        index_root: &index_path,
        marker,
        expected_version: versions.artifacts,
        expected: &expected,
        expected_relations_version: versions.relations,
        expected_edges: captured
            .artifacts
            .iter()
            .map(|artifact| artifact.outgoing.len())
            .sum(),
        expected_capture: Some(captured),
        expected_sections: &sections,
    };
    verify_confined_pins(&request, &tables, deadline)
        .await
        .map_err(|error| map_verification_failure(error, "rooted staged verification failed"))
}

#[derive(Clone, Copy)]
struct DerivedCapturePolicy<'a> {
    deadline: std::time::Instant,
    allowance: Option<std::time::Duration>,
    expected_raw_source_set_digest: Option<&'a str>,
}

/// Run one steady-state maintenance pass.
///
/// Requires a [`MaintainCapability`]: ordinary callers receive one from the
/// resolver's Strict branch, while the explicit index/watch handoff may use
/// [`MaintainCapability::from_opened_root_for_legacy_handoff`].
/// [`ResolutionPolicy::SoftFallback`] never receives one, so a read cannot
/// reach this and cause a table write.
///
/// # Guard discipline
///
/// * The **owner** spans recover → capture → stage → verify → publish and is
///   released when the publisher drops. It is never held across model
///   loading, inference or a queue wait — none of which this function does.
/// * The **WorkspaceLock** is taken once per storage commit and released
///   before the next, in owner → workspace order. Never across two commits,
///   never acquired before the owner. It is taken once more — and held across
///   the whole switch — for the final source validation and the pointer
///   publish, so nothing can change the workspace between "the source still
///   looks like what we staged" and "CURRENT now names it".
/// * An expired deadline is checked **before** any work starts. Once work has
///   begun it is not enforced mid-commit: the guard is held until every child
///   operation finishes and the caller is told `index_busy`. Releasing a lock
///   on timeout would leave a Lance commit unsupervised.
///
/// # The two-connections assumption
///
/// `verify_staged` opens a **separate** reader through
/// `lance_tables::open_table_at_version` while the writers are still open, so
/// two connections to one index exist at once. That is presumed fine on the
/// `file-object-store` scheme and is **untested**. The reader is deliberately
/// **not** wrapped to make the two look symmetric: a wrapped reader shares
/// the writer's `ObjectStore` instance and could observe in-flight writes,
/// which is exactly what a pinned reader must not do.
///
/// # Errors
///
/// [`ConstellationError::IndexBusy`] when another live process owns the
/// index, or when the deadline had already expired. A `publication_uncertain`
/// surfaces as itself — never a rollback, never a success. A
/// `durability_unavailable` from the closure barrier stops before any
/// generation or CURRENT write, because the barrier runs inside `publish`
/// before either.
///
/// [`restore_diverged_heads`] and [`published_baseline`] below are the shared
/// recovery step this function, [`prepare_embedding_batch`] and
/// [`complete_embedding_batch`] all run against the same baseline.
pub async fn maintain_index(
    capability: &MaintainCapability,
    capture_limits: super::capture::CaptureLimits,
    deadline: std::time::Instant,
) -> Result<(PublishedReadView, ReconcileOutcome), ConstellationError> {
    maintain_index_with_derived_deadline(
        capability,
        capture_limits,
        deadline,
        DerivedCapturePolicy {
            deadline,
            allowance: None,
            expected_raw_source_set_digest: None,
        },
    )
    .await
}

async fn maintain_index_with_derived_deadline(
    capability: &MaintainCapability,
    capture_limits: CaptureLimits,
    deadline: std::time::Instant,
    capture_policy: DerivedCapturePolicy<'_>,
) -> Result<(PublishedReadView, ReconcileOutcome), ConstellationError> {
    if !is_admitting() || std::time::Instant::now() >= deadline {
        return Err(ConstellationError::IndexBusy {
            detail: "maintenance is not admitted or its deadline has expired".to_string(),
        });
    }
    let workspace = capability.workspace();
    super::storage::read_current(&workspace.join("lance"))?;
    maintenance_budget(deadline)?;
    let opened_root = capability.opened_root()?;
    let mut config_budget = CaptureBudget::for_source_admission_until(
        deadline,
        capture_policy.expected_raw_source_set_digest,
    );
    ensure_workspace_config_valid_at_using(workspace, opened_root, Some(&mut config_budget))?;
    let publisher = super::publisher::RootedIndexPublisher::acquire_for_bootstrap_with_check(
        capability.opened_root()?,
        capability.workspace(),
        maintenance_budget(deadline)?,
        &|| maintenance_budget(deadline).map(|_| ()),
    )?;
    maintain_index_owned(
        capture_limits,
        deadline,
        capture_policy,
        &publisher,
        None,
        capability.explicit_legacy_handoff,
    )
    .await
}

async fn maintain_index_owned(
    capture_limits: super::capture::CaptureLimits,
    deadline: std::time::Instant,
    capture_policy: DerivedCapturePolicy<'_>,
    publisher: &super::publisher::RootedIndexPublisher,
    repair: Option<&crate::workspace::lock::RootedRepairIndexAdmission<'_>>,
    explicit_legacy_handoff: bool,
) -> Result<(PublishedReadView, ReconcileOutcome), ConstellationError> {
    maintain_index_owned_using(
        capture_limits,
        deadline,
        capture_policy,
        publisher,
        repair,
        explicit_legacy_handoff,
        None,
    )
    .await
}

async fn maintain_index_owned_using(
    capture_limits: CaptureLimits,
    deadline: std::time::Instant,
    capture_policy: DerivedCapturePolicy<'_>,
    publisher: &super::publisher::RootedIndexPublisher,
    repair: Option<&crate::workspace::lock::RootedRepairIndexAdmission<'_>>,
    explicit_legacy_handoff: bool,
    mut shared_capture: Option<&mut (CaptureBudget, std::time::Instant)>,
) -> Result<(PublishedReadView, ReconcileOutcome), ConstellationError> {
    use super::publisher::{plan_commits, stage_sequence};

    if !is_admitting() {
        return Err(ConstellationError::IndexBusy {
            detail: "this process is shutting down and admits no new maintenance".to_string(),
        });
    }
    if std::time::Instant::now() >= deadline {
        // Refused before anything starts, so no guard exists to leak.
        return Err(ConstellationError::IndexBusy {
            detail: "the maintenance deadline had already expired; no work was started".to_string(),
        });
    }

    // Both paths come from the capability as fields. Nothing here infers one
    // from the other — that inference was unsound and is gone.

    // Bootstrap on a first run, or recover on a restart. Either leaves the
    // index with a published generation or an error.
    let guard = rooted_workspace_guard(publisher, repair, deadline).await?;
    if matches!(publisher.marker()?, IndexProtocolState::Uninitialized) {
        let index = guard.index_dir().map_err(|error| ConstellationError::Io {
            detail: error.to_string(),
        })?;
        for name in index.entries().map_err(|error| ConstellationError::Io {
            detail: error.to_string(),
        })? {
            maintenance_budget(deadline)?;
            let name = name.map_err(|error| ConstellationError::Io {
                detail: error.to_string(),
            })?;
            let name = name.to_string_lossy();
            if !explicit_legacy_handoff
                && (name == crate::db::migrate::IDENTITY_V5_MARKER_FILE
                    || super::manifest::LEGACY_TABLES
                        .iter()
                        .any(|legacy| name == *legacy || name == format!("{legacy}.lance")))
            {
                return Err(ConstellationError::IndexProtocolMismatch {
                    detail: "legacy derived state appeared before bootstrap; use its independently authorized maintenance or migration route".into(),
                });
            }
        }
    }
    let mut expected_capture = None;
    if let Some(expected_digest) = capture_policy.expected_raw_source_set_digest {
        if let Some((budget, _)) = shared_capture.as_deref_mut() {
            budget.set_derived_deadline(capture_policy.deadline);
            if let Some(allowance) = capture_policy.allowance {
                budget.set_derived_allowance(allowance);
            }
            budget.set_expected_raw_source_set_digest(expected_digest);
        } else {
            let capture = expected_capture
                .get_or_insert_with(|| (CaptureBudget::until(deadline), std::time::Instant::now()));
            capture.0.set_derived_deadline(capture_policy.deadline);
            if let Some(allowance) = capture_policy.allowance {
                capture.0.set_derived_allowance(allowance);
            }
            capture
                .0
                .set_expected_raw_source_set_digest(expected_digest);
            shared_capture = Some(capture);
        }
    }

    let (progress, bootstrap_capture) = super::publisher::bootstrap_or_recover_rooted_using(
        publisher,
        &guard,
        capture_limits,
        deadline,
        shared_capture.as_deref_mut(),
    )
    .await?;
    let (descriptor, published) =
        publisher
            .current()?
            .ok_or_else(|| ConstellationError::IndexGenerationUnavailable {
                detail: "maintenance finished without a published pointer".into(),
            })?;
    let published = Arc::new(published);

    // Recover the baseline. Matching heads restore nothing and commit
    // nothing — the rule that stops a pointless commit before every stage.
    let baseline = published_baseline(&descriptor, &published)?;

    // Bootstrap has already staged, verified and acknowledged this complete
    // generation. Do not spend the remaining maintenance budget on a second
    // source capture; a deadline expiring after the acknowledged publication
    // must not turn a successful first index into a reported failure.
    //
    // Diagnostic generations and activation-only recovery deliberately keep
    // the established path below: diagnostic recovery remains strict, and
    // FinishedActivation still reconciles the already-published generation.
    if !published.is_diagnostic()
        && matches!(
            &progress,
            super::publisher::BootstrapProgress::CreatedTables { .. }
                | super::publisher::BootstrapProgress::RestartedExistingTables { .. }
        )
    {
        active_rooted_marker(publisher, &descriptor)?;
        let lexical_index = bootstrap_capture.as_ref().and_then(|captured| {
            rebind_lexical_index(publisher, &guard, &published, captured, deadline)
        });
        let table_versions = published.table_versions;
        return Ok((
            PublishedReadView {
                descriptor,
                manifest: Arc::clone(&published),
            },
            ReconcileOutcome {
                progress,
                generation_id: published.generation_id.clone(),
                table_versions,
                commits: Vec::new(),
                verification: None,
                head_versions: table_versions,
                lexical_index,
            },
        ));
    }

    let marker = active_rooted_marker(publisher, &descriptor)?;
    let tables = publisher.open_tables(&guard, &marker).await?;
    drop(guard);
    let head_versions =
        restore_diverged_heads(&tables, &baseline, publisher, repair, deadline).await?;

    // Capture under the workspace lock, released before the first commit.
    //
    // The baseline is the generation this pass read at its start, under the
    // owner it already holds. It is what keeps `incarnation` and
    // `row_revision` moving across passes: without it every production pass
    // re-derived them as `1`, and a byte-identical delete/recreate would
    // reproduce a retired row's identity — inheriting its vector and
    // satisfying an outstanding job bound to the deleted document.
    let guard = rooted_workspace_guard(publisher, repair, deadline).await?;
    let mut local_budget;
    let (budget, shared_pause) = match shared_capture {
        Some((budget, paused_at)) => {
            budget.resume_after_non_capture(*paused_at, deadline);
            budget.set_derived_deadline(capture_policy.deadline);
            if let Some(allowance) = capture_policy.allowance {
                budget.set_derived_allowance(allowance);
            }
            (budget, Some(paused_at))
        }
        None => {
            local_budget = CaptureBudget::until(deadline);
            local_budget.set_derived_deadline(capture_policy.deadline);
            if let Some(allowance) = capture_policy.allowance {
                local_budget.set_derived_allowance(allowance);
            }
            (&mut local_budget, None)
        }
    };
    if let Some(expected_digest) = capture_policy.expected_raw_source_set_digest {
        budget.set_expected_raw_source_set_digest(expected_digest);
    }
    let captured = capture_rooted_for_index(
        publisher,
        &guard,
        &marker,
        Some(Arc::clone(&published)),
        capture_limits,
        budget,
    )
    .await?;
    let capture_paused_at = std::time::Instant::now();
    drop(guard);
    if !captured.coverage.is_complete() {
        return Err(ConstellationError::SourceUnavailable {
            detail: format!(
                "canonical source capture is incomplete: {:?}",
                captured.diagnostics
            ),
        });
    }
    let reconcile = super::reconciler::plan_reconcile(&captured, Some(&published));
    let commits_plan = plan_commits(&reconcile);
    // Tombstones name artifacts a complete capture proved absent — their
    // whole edge set goes. Changed artifacts get their outgoing edges
    // replaced: delete everything the key owns, then merge the new set.
    let delete_keys: Vec<String> = reconcile
        .tombstones
        .iter()
        .map(|t| t.canonical_key.clone())
        .collect();
    let changed_keys: std::collections::BTreeSet<String> = reconcile
        .deltas
        .iter()
        .filter(|delta| {
            matches!(
                delta.action,
                super::reconciler::DeltaAction::Create | super::reconciler::DeltaAction::Update
            )
        })
        .filter_map(|delta| delta.canonical_key.clone())
        .collect();
    // Keys a re-keyed Update left behind. The vacated key's edges must go:
    // the edge rows a changed key owns are deleted under the *new* key, and
    // nothing else names the old one. Rows are retired through
    // `stage_sequence`'s `retired_keys`; keys this capture re-claims under a
    // different path are filtered — deleting one of those would kill the row
    // the merge just wrote.
    let claimed_keys: std::collections::BTreeSet<&str> = captured
        .entries
        .iter()
        .map(|entry| entry.canonical_key.as_str())
        .collect();
    let retired_keys: Vec<String> = reconcile
        .deltas
        .iter()
        .filter_map(|delta| delta.old_canonical_key.clone())
        .filter(|key| !claimed_keys.contains(key.as_str()))
        .collect();
    let relations_delete_keys: Vec<String> = changed_keys
        .iter()
        .cloned()
        .chain(delete_keys.iter().cloned())
        .chain(
            reconcile
                .deltas
                .iter()
                .filter_map(|delta| delta.old_canonical_key.clone()),
        )
        .collect();
    let changed_artifacts: Vec<Arc<super::capture::ParsedArtifact>> = captured
        .artifacts
        .iter()
        .filter(|artifact| changed_keys.contains(&artifact.canonical_key))
        .cloned()
        .collect();
    let check_deadline = || maintenance_budget(deadline).map(|_| ());
    let edge_batch =
        super::publisher::relations_batch_with_check(&changed_artifacts, &check_deadline)?;
    let relations_plan = super::publisher::RelationsPlan {
        delete_keys: relations_delete_keys,
        merge_rows: edge_batch.num_rows(),
    };

    // The semantic baseline, read from the open tables at the head this pass
    // is about to merge into. Position is load-bearing on both sides:
    //
    // * **After** `compare_heads` and any restore, so a rewound table
    //   contributes the published rows rather than whatever an abandoned
    //   write left behind.
    // * **Under** the owner this pass already holds, so no other publisher
    //   can move the head between the read and the merge that splices it.
    //
    // The gate mirrors `stage_sequence` exactly, because a missed branch here
    // wipes vectors instead of failing loudly. It emits:
    //
    // * `MergeUpsert` when `creates > 0 || updates > 0`;
    // * `SectionsMerge` when the section batch is non-empty **and** either the
    //   commit plan is non-empty — a delete-only pass still rewrites the whole
    //   section set, so gating on creates/updates alone would hand it an empty
    //   preserve map — or the exact section set changed.
    //
    // Everything else it emits (`DeleteByPredicate`, `RelationsDelete`,
    // `RelationsMerge`) is key-addressed and never carries a batch whose
    // semantic columns were reset. When this gate is false the sequence is
    // empty, so the empty maps below are never spliced over anything.
    let sections_changed = super::publisher::section_set_changed(&captured, Some(&published));
    let merges_rows = !commits_plan.is_empty() || sections_changed;
    let (preserved_artifacts, preserved_sections) = if merges_rows {
        (
            tables.artifact_semantics().await?,
            tables.section_semantics().await?,
        )
    } else {
        (
            BTreeMap::<String, super::publisher::SemanticColumns>::new(),
            BTreeMap::new(),
        )
    };

    let section_batch = super::publisher::sections_batch_with_check(
        &captured,
        &preserved_sections,
        &check_deadline,
    )?;
    let mut parent_delete_keys: std::collections::BTreeSet<String> = reconcile
        .tombstones
        .iter()
        .map(|t| t.canonical_key.clone())
        .chain(
            reconcile
                .deltas
                .iter()
                .filter_map(|delta| delta.old_canonical_key.clone()),
        )
        .collect();
    if captured.is_complete() && sections_changed && section_batch.num_rows() == 0 {
        parent_delete_keys.extend(
            published
                .section_bindings
                .iter()
                .map(|binding| binding.parent_key.clone()),
        );
    }
    let sections_plan = super::publisher::SectionsPlan {
        // Tombstones and rekeys remain bounded by the reconciler. When a
        // complete capture proves the section set became empty, retire the
        // old published parents directly rather than issuing an empty merge.
        parent_delete_keys: parent_delete_keys.into_iter().collect(),
        merge_rows: section_batch.num_rows(),
        // A layout change, or a capture whose metadata went absent, changes
        // the exact section set without changing a single artifact row. The
        // merge still has to run, or the previous generation's rows stay
        // published under keys that now mean different bytes.
        set_changed: sections_changed,
    };
    let sequence = stage_sequence(
        &commits_plan,
        captured.artifacts.len(),
        delete_keys,
        retired_keys,
        &relations_plan,
        &sections_plan,
    );

    let mut commits: Vec<CommitSummary> = Vec::new();
    let mut verification: Option<super::publisher::VerificationReport> = None;
    let mut committed_versions = head_versions;

    if !sequence.is_empty() {
        let batch = super::publisher::artifacts_batch_with_check(
            &captured.artifacts,
            captured.index_epoch,
            &captured.checkout_id,
            &preserved_artifacts,
            &check_deadline,
        )?;

        for op in &sequence.ops {
            // One lock per commit, released before the next. Never across two.
            let guard = rooted_workspace_guard(publisher, repair, deadline).await?;
            maintenance_budget(deadline)?;
            match op {
                super::publisher::CommitOp::MergeUpsert {
                    full_source_batch, ..
                } => {
                    let outcome = tables
                        .merge_into_artifacts_with_check(
                            std::sync::Arc::clone(&batch),
                            *full_source_batch,
                            &check_deadline,
                        )
                        .await?;
                    commits.push(CommitSummary {
                        kind: "merge",
                        version: outcome.version,
                        rows_affected: outcome.num_inserted_rows
                            + outcome.num_updated_rows
                            + outcome.num_deleted_rows,
                    });
                }
                super::publisher::CommitOp::ColumnUpdate { keys, assignments } => {
                    let outcome = tables
                        .update_artifacts_columns_with_check(keys, assignments, &check_deadline)
                        .await?;
                    commits.push(CommitSummary {
                        kind: "column_update",
                        version: outcome.version,
                        rows_affected: outcome.rows_updated,
                    });
                }
                super::publisher::CommitOp::DeleteByPredicate { keys } => {
                    let outcome = tables
                        .delete_from_artifacts_with_check(keys, &check_deadline)
                        .await?;
                    commits.push(CommitSummary {
                        kind: "delete",
                        version: outcome.version,
                        rows_affected: outcome.rows_deleted,
                    });
                }
                super::publisher::CommitOp::RelationsDelete { keys } => {
                    let outcome = tables
                        .delete_from_relations_with_check(keys, &check_deadline)
                        .await?;
                    commits.push(CommitSummary {
                        kind: "relations_delete",
                        version: outcome.version,
                        rows_affected: outcome.rows_deleted,
                    });
                }
                super::publisher::CommitOp::RelationsMerge { .. } => {
                    let outcome = tables
                        .merge_into_relations_with_check(
                            std::sync::Arc::clone(&edge_batch),
                            false,
                            &check_deadline,
                        )
                        .await?;
                    commits.push(CommitSummary {
                        kind: "relations_merge",
                        version: outcome.version,
                        rows_affected: outcome.num_inserted_rows
                            + outcome.num_updated_rows
                            + outcome.num_deleted_rows,
                    });
                }
                super::publisher::CommitOp::SectionsDelete { parent_keys } => {
                    let outcome = tables
                        .delete_from_sections_with_check(parent_keys, &check_deadline)
                        .await?;
                    commits.push(CommitSummary {
                        kind: "sections_delete",
                        version: outcome.version,
                        rows_affected: outcome.rows_deleted,
                    });
                }
                super::publisher::CommitOp::SectionsMerge {
                    full_source_batch, ..
                } => {
                    let outcome = tables
                        .merge_into_sections_with_check(
                            std::sync::Arc::clone(&section_batch),
                            *full_source_batch,
                            &check_deadline,
                        )
                        .await?;
                    commits.push(CommitSummary {
                        kind: "sections_merge",
                        version: outcome.version,
                        rows_affected: outcome.num_inserted_rows
                            + outcome.num_updated_rows
                            + outcome.num_deleted_rows,
                    });
                }
            }
            drop(guard);
        }

        // The versions the manifest will pin must be the ones the commits
        // produced — re-read after the last commit. Pinning the pre-commit
        // pair would publish a generation whose readers open versions that
        // do not carry the rows it claims.
        committed_versions = tables.head_versions().await?;

        let guard = rooted_workspace_guard(publisher, repair, deadline).await?;
        let verification_started = std::time::Instant::now();
        verification = Some(
            verify_rooted_staging(
                publisher,
                &guard,
                &marker,
                committed_versions,
                &captured,
                deadline,
            )
            .await?,
        );
        report_reconcile_timing(
            "rooted_verification",
            verification_started,
            captured.artifacts.len(),
        );
        drop(guard);
    }

    // A pass that committed nothing publishes nothing: the pointer, the
    // manifest directory and the fsyncs all stay where they are, and the
    // caller gets the already-published generation back. Publishing an
    // identical manifest under a new id on every pass would churn the
    // generations directory for no benefit.
    if sequence.is_empty()
        && head_versions == baseline.table_versions
        && captured.source_set_digest == published.source_set_digest
        && captured.config_digest == published.config_digest
    {
        let guard = rooted_workspace_guard(publisher, repair, deadline).await?;
        let verification_started = std::time::Instant::now();
        verify_rooted_staging(
            publisher,
            &guard,
            &marker,
            head_versions,
            &captured,
            deadline,
        )
        .await?;
        report_reconcile_timing(
            "rooted_verification",
            verification_started,
            captured.artifacts.len(),
        );
        budget.resume_after_non_capture(capture_paused_at, deadline);
        let recheck = recheck_rooted_for_index(
            publisher,
            &guard,
            &marker,
            Some(Arc::clone(&published)),
            &captured,
            capture_limits,
            budget,
        )
        .await?;
        if let Some(paused_at) = shared_pause {
            *paused_at = std::time::Instant::now();
        }
        require_same_capture(&captured, &recheck)?;
        maintenance_budget(deadline)?;
        let lexical_index =
            rebind_lexical_index(publisher, &guard, &published, &captured, deadline);
        return Ok((
            PublishedReadView {
                descriptor,
                manifest: Arc::clone(&published),
            },
            ReconcileOutcome {
                progress,
                generation_id: published.generation_id.clone(),
                table_versions: head_versions,
                commits,
                verification: None,
                head_versions,
                lexical_index,
            },
        ));
    }

    // Final source validation **and** the pointer switch, under one workspace
    // lock, in owner → workspace order like every other step here.
    //
    // They were two lock acquisitions: the recheck captured, released, and the
    // publish re-acquired. A writer that landed in that gap was invisible to
    // the recheck and still got its change published over — a generation whose
    // `source_entries` described bytes the workspace had already moved past.
    // One lock covers both, and nothing else happens inside it: the manifest is
    // assembled from values this pass already holds, so no compute and no
    // second capture is added to the critical section.
    //
    // The digests compared are the ones the staging was computed against —
    // `captured`'s, not the previously published manifest's: comparing against
    // `published.source_set_digest` would refuse every real update, since a
    // changed source is exactly what a publish exists to record.
    // Generation/epoch still come from the published pointer: those catch the
    // CURRENT having moved under us.
    //
    // Same baseline as the staging capture, for the same reason the staged
    // rows need it: identity is derived, and a recheck that derived it
    // differently would be comparing two unrelated observations rather than
    // asking whether the source moved.
    let publish_guard = rooted_workspace_guard(publisher, repair, deadline).await?;
    budget.resume_after_non_capture(capture_paused_at, deadline);
    let recheck = recheck_rooted_for_index(
        publisher,
        &publish_guard,
        &marker,
        Some(Arc::clone(&published)),
        &captured,
        capture_limits,
        budget,
    )
    .await?;
    if let Some(paused_at) = shared_pause {
        *paused_at = std::time::Instant::now();
    }
    require_same_capture(&captured, &recheck)?;
    if !recheck.coverage.is_complete() {
        return Err(ConstellationError::SourceUnavailable {
            detail: format!(
                "canonical source capture is incomplete before publication: {:?}",
                recheck.diagnostics
            ),
        });
    }
    super::publisher::candidate_is_current(
        Some(published.generation_id.as_str()),
        Some(descriptor.generation_id.as_str()),
        published.index_epoch,
        descriptor.index_epoch,
        captured.source_set_digest.as_str(),
        recheck.source_set_digest.as_str(),
        captured.config_digest.as_str(),
        recheck.config_digest.as_str(),
    )?;
    drop(recheck);

    let generation_id = super::publisher::generation_id_for(&captured.evaluated_at);
    let mut next = (*published).clone();
    next.generation_id = generation_id.clone();
    next.source_entries = captured.entries.clone();
    // The two digests that SAY what this generation describes. `next` is a
    // clone of the pointer this pass started from, so without these two lines
    // it keeps naming the PREVIOUS generation's byte set while carrying the
    // new one's `source_entries` — a manifest whose digest contradicts its own
    // rows, and a `CURRENT` whose `source_set_digest` never moves. A watcher
    // that answers "did the set change?" by comparing that field then reports
    // no change forever, however many generations were published. Every other
    // field refreshed here (`coverage`, `evaluated_at`, `tombstones`,
    // `table_versions`) was carried the same way; these two were missed.
    next.source_set_digest = captured.source_set_digest.clone();
    next.config_digest = captured.config_digest.clone();
    next.diagnostics = captured.diagnostics.clone();
    // The confirmed deletes this pass produced, plus the ones earlier passes
    // produced whose keys are still absent (see `plan_reconcile`). Publishing
    // `reconcile.tombstones` alone would drop the record after one generation,
    // and a recreate two passes later would find nothing to skip past — which
    // is the identity reuse this field exists to prevent.
    next.tombstones = reconcile.tombstones;
    next.coverage = captured.coverage;
    next.conflict_inventory.clear();
    next.semantic_blocked_paths.clear();
    next.evaluated_at = captured.evaluated_at.clone();
    next.table_versions = committed_versions;
    next.section_bindings = super::manifest::GenerationManifest::from_capture(
        &captured,
        &generation_id,
        committed_versions,
    )
    .section_bindings;

    // Retire pending inputs absent from this confirmed capture before
    // publishing. In particular, a section key can disappear while its
    // artifact parent remains; if metadata later restores the same key, its
    // old admission token must not become valid again.
    if captured.is_complete() && !next.pending_jobs.is_empty() {
        let captured_parents: std::collections::BTreeSet<&str> = captured
            .entries
            .iter()
            .map(|entry| entry.canonical_key.as_str())
            .collect();
        let captured_sections: std::collections::BTreeSet<&str> = captured
            .sections
            .iter()
            .filter(|section| captured_parents.contains(section.parent_key.as_str()))
            .map(|section| section.canonical_key.as_str())
            .collect();
        for group in next.pending_jobs.values_mut() {
            group.inputs.retain(|key, _| {
                captured_parents.contains(key.as_str()) || captured_sections.contains(key.as_str())
            });
        }
        next.pending_jobs
            .retain(|_, group| !group.inputs.is_empty());
    }
    super::reconciler::advance_vector_repair(&published, &mut next, &captured)?;

    // finish_writes → sync_written_set → write_generation_manifest →
    // descriptor_for(real owner epoch) → publish_current, in that order.
    //
    // The claimed space is carried forward from the pointer this pass read at
    // its start. A manifest does not name the embedding space — the
    // descriptor does, and it outlives every manifest — so passing `None`
    // here would drop the space the rows' vectors were built in and leave
    // pinned semantic reads querying a space the descriptor does not name.
    //
    // Surviving pending jobs retain their exact admission tokens.
    maintenance_budget(deadline)?;
    let publication_started = std::time::Instant::now();
    let new_descriptor = publisher.publish_before(
        &publish_guard,
        &next,
        descriptor.profile_id.as_deref(),
        deadline,
    )?;
    report_reconcile_timing(
        "rooted_publication",
        publication_started,
        next.source_entries.len(),
    );
    let lexical_index = rebind_lexical_index(publisher, &publish_guard, &next, &captured, deadline);
    // The lock is released before the post-publish reads below: they are
    // observation, not part of the switch, and nothing may block on them.
    drop(publish_guard);
    drop(tables);
    // The owner is released when `publisher` drops at the end of this scope.
    // Nothing here signals a watcher. A live runtime learns of this pass
    // because it is the caller; a runtime in another process learns of it from
    // its own full-scan clock.
    //
    // `runtime::mark_dirty` exists and is real, but its only in-tree caller is
    // `forgeplan watch --constellation`, which is also the only place a
    // `MaintenanceSupervisor` is registered. `serve --auto-index` runs a
    // single pass and registers nothing, and no MCP write handler signals it
    // — so an MCP mutation during a `serve` is indexed by whatever maintenance
    // runs next, not by this signal. Stating that here is the point: a comment
    // claiming every writer announces itself would send the next reader
    // looking for wiring that does not exist.

    let new_manifest = Arc::new(next);

    Ok((
        PublishedReadView {
            descriptor: new_descriptor,
            manifest: Arc::clone(&new_manifest),
        },
        ReconcileOutcome {
            progress,
            generation_id,
            table_versions: committed_versions,
            commits,
            verification,
            head_versions,
            lexical_index,
        },
    ))
}

/// What [`rebind_index_identity`] changed about one physical index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RebindReport {
    /// The checkout the marker claimed before the rewrite.
    pub old_checkout_id: String,
    /// The path-bound checkout id the marker now claims — always
    /// `path_bound_checkout_id(index_root)` for the root the call rebound.
    pub new_checkout_id: String,
    /// The durable epoch before the rewrite.
    pub old_epoch: u64,
    /// The durable epoch after: `old_epoch + 1`, checked. Bumping retires
    /// every pending embedding job honestly — job eligibility is the tuple
    /// `(index_epoch, checkout_id, incarnation)`, and work queued under the
    /// old epoch can never satisfy it again.
    pub new_epoch: u64,
}

/// The checkout id an index at `index_root` would mint with no marker at
/// all — `local-<sha256(root)[..16]>` over the root **as spelled**.
///
/// Pure: a function of the path's bytes, no I/O. Callers spell the root
/// exactly as a maintainer would (canonical), and use the id to reason
/// about a marker's claim *before* deciding to rewrite it — a marker whose
/// `checkout_id` equals this value belongs to this path; anything else is
/// a foreign index. This is the one piece of identity the rebind flow
/// needs outside the owner module, so it is named here rather than through
/// a wider `IndexIdentity` export.
pub fn path_bound_checkout_id(index_root: &Path) -> String {
    super::owner::IndexIdentity::path_bound_checkout_id(&super::owner::IndexLocation::new(
        index_root,
    ))
}

/// Result of an explicitly authorized rebind at the selected target.
#[derive(Debug, PartialEq, Eq)]
pub enum RebindIndexOutcome {
    NoMarker,
    AlreadyBound,
    Rebound(RebindReport),
}

/// Publish the target's canonical bytes under its newly bound checkout and
/// epoch. Ordinary readers and maintainers cannot resume a mixed identity.
pub async fn rebind_index_identity(
    target: &super::registry::RebindOutcome,
    force: bool,
    deadline: std::time::Instant,
) -> Result<RebindIndexOutcome, ConstellationError> {
    rebind_index_identity_using(target, force, deadline, |stage| {
        super::fault_barrier_if_selected(stage);
        Ok(())
    })
    .await
}

async fn rebind_index_identity_using(
    target: &super::registry::RebindOutcome,
    force: bool,
    deadline: std::time::Instant,
    mut boundary: impl FnMut(&'static str) -> Result<(), ConstellationError>,
) -> Result<RebindIndexOutcome, ConstellationError> {
    use super::manifest::{BootstrapState, ProtocolMarker, VectorRepairState};
    use super::publisher::{self, RootedIndexPublisher};

    if !cfg!(unix) {
        return Err(ConstellationError::UnsupportedIndexFilesystem {
            detail: "index rebind requires a supported rooted write namespace".into(),
        });
    }
    let workspace = Path::new(&target.new_path);
    let mut budget = super::capture::CaptureBudget::until(deadline);
    let root = target.open_target(&mut budget)?;
    if root
        .dir()
        .open_dir(std::ffi::OsStr::new("lance"))
        .map_err(|error| ConstellationError::Io {
            detail: format!("cannot open rebind index target: {error}"),
        })?
        .is_none()
    {
        return Ok(RebindIndexOutcome::NoMarker);
    }
    let new_checkout = path_bound_checkout_id(&workspace.join("lance"));
    let old_checkout = path_bound_checkout_id(&Path::new(&target.old_path).join("lance"));
    // Refuse definite foreign claims before updating any owner state. Repeat
    // every admission check under the owner before changing the index.
    let metadata = storage::RootedIndexStorage::open_existing(&root, workspace)?;
    let initial_current = metadata.read_current()?;
    let initial_marker = metadata.read_marker()?;
    match (initial_marker.marker(), initial_current) {
        (None, None) => return Ok(RebindIndexOutcome::NoMarker),
        (Some(marker), Some(current))
            if !force
                && current.checkout_id != old_checkout
                && !(current.checkout_id == new_checkout && marker.checkout_id == new_checkout) =>
        {
            return Err(foreign_rebind_error());
        }
        _ => {}
    }
    let mut config_budget = CaptureBudget::for_source_admission_until(deadline, None);
    ensure_workspace_config_valid_at_using(workspace, &root, Some(&mut config_budget))?;
    let publisher = RootedIndexPublisher::acquire(
        &root,
        workspace,
        maintenance_budget(deadline)?.min(std::time::Duration::from_millis(
            super::owner::OWNER_ACQUIRE_BUDGET_MS,
        )),
    )?;
    let guard = rooted_workspace_guard(&publisher, None, deadline).await?;
    let marker_state = publisher.marker()?;
    let current = publisher.current()?;
    let (marker, (prior, previous)) = match (marker_state.marker(), current) {
        (None, None) => return Ok(RebindIndexOutcome::NoMarker),
        (Some(marker), Some(current)) => (marker, current),
        _ => {
            return Err(ConstellationError::IndexGenerationUnavailable {
                detail: "rebind requires both the index marker and its published generation".into(),
            });
        }
    };
    if prior.index_epoch == 0 {
        return Err(ConstellationError::IndexIdentityMismatch {
            detail: "invalid predecessor epoch for index rebind".into(),
        });
    }
    let paired = marker.checkout_id == prior.checkout_id && marker.index_epoch == prior.index_epoch;
    if paired && marker.checkout_id == new_checkout {
        if marker.state == BootstrapState::Active {
            verify_rebind_pins(&publisher, &guard, marker, &previous, deadline).await?;
            maintenance_budget(deadline)?;
            publisher.finish_rebind(&guard, &prior.generation_id)?;
            return Ok(RebindIndexOutcome::AlreadyBound);
        }

        // Recovery activates the rebound generation and retires its witness.
        // Check before that irreversible completion; once it succeeds, return
        // AlreadyBound without a post-ACK deadline check or cleanup call.
        maintenance_budget(deadline)?;
        publisher::bootstrap_or_recover_rooted(
            &publisher,
            &guard,
            CaptureLimits::default(),
            deadline,
        )
        .await?;
        return Ok(RebindIndexOutcome::AlreadyBound);
    }

    if prior.checkout_id != old_checkout && !force {
        return Err(foreign_rebind_error());
    }
    if prior.checkout_id == new_checkout {
        return Err(ConstellationError::IndexIdentityMismatch {
            detail: "invalid predecessor identity for index rebind".into(),
        });
    }
    let next_epoch = checked_increment("index_epoch", prior.index_epoch)?;
    let mut next_marker = ProtocolMarker::initializing(next_epoch, new_checkout, 1);
    let witness = publisher.rebind_witness(&guard, &prior, &next_marker.checkout_id)?;
    if !paired && (marker != &next_marker || !publisher.has_rebind_witness(&guard, &witness)?) {
        return Err(ConstellationError::IndexIdentityMismatch {
            detail: "index marker and CURRENT do not identify a recoverable rebind".into(),
        });
    }
    if previous
        .vector_repair_v1
        .as_ref()
        .is_some_and(|repair| repair.state != VectorRepairState::Completed)
    {
        return Err(ConstellationError::IndexProtocolMismatch {
            detail: "finish the unresolved vector repair before rebinding the index".into(),
        });
    }

    // On retry the on-disk initializer already claims the new epoch, but
    // the old CURRENT still names the only rollback triple. Verify it as
    // historical pins before touching a physical head.
    let mut prior_marker = marker.clone();
    prior_marker.checkout_id.clone_from(&prior.checkout_id);
    prior_marker.index_epoch = prior.index_epoch;
    verify_rebind_pins(&publisher, &guard, &prior_marker, &previous, deadline).await?;
    let limits = CaptureLimits::default();
    budget.set_derived_deadline(deadline);
    let captured =
        capture_rooted_for_index(&publisher, &guard, &next_marker, None, limits, &mut budget)
            .await?;
    if !captured.is_complete() {
        return Err(ConstellationError::SourceUnavailable {
            detail: format!(
                "rebind requires a complete canonical capture: {:?}",
                captured.diagnostics
            ),
        });
    }
    let capture_paused_at = std::time::Instant::now();
    let generation_id =
        RootedIndexPublisher::rebind_generation_id(&captured.evaluated_at, &witness);
    // Retired jobs, vectors and any completed repair stay in the old generation.
    maintenance_budget(deadline)?;
    let tables = publisher.open_tables(&guard, marker).await?;
    tables
        .restore_rooted_heads_with_deadline(&publisher, &guard, deadline)
        .await?;
    maintenance_budget(deadline)?;
    publisher::stage_complete_replacement(&tables, &captured, deadline).await?;
    let versions = tables.head_versions().await?;
    verify_rooted_staging(
        &publisher,
        &guard,
        &next_marker,
        versions,
        &captured,
        deadline,
    )
    .await?;
    budget.resume_after_non_capture(capture_paused_at, deadline);
    drop(
        recheck_rooted_for_index(
            &publisher,
            &guard,
            &next_marker,
            None,
            &captured,
            limits,
            &mut budget,
        )
        .await?,
    );
    let next = publisher::first_generation(&captured, &generation_id, versions)?;
    maintenance_budget(deadline)?;
    publisher.publish_rebound(
        &guard,
        publisher::ReboundPublication {
            prior: &prior,
            held_marker: marker,
            next_marker: &mut next_marker,
            manifest: &next,
            boundary: &mut boundary,
            deadline,
        },
    )?;
    Ok(RebindIndexOutcome::Rebound(RebindReport {
        old_checkout_id: prior.checkout_id,
        new_checkout_id: next_marker.checkout_id,
        old_epoch: prior.index_epoch,
        new_epoch: next_marker.index_epoch,
    }))
}

fn foreign_rebind_error() -> ConstellationError {
    ConstellationError::IndexIdentityMismatch {
        detail: "refusing to rebind a foreign index; rerun with --force to claim it".into(),
    }
}

async fn verify_rebind_pins(
    publisher: &super::publisher::RootedIndexPublisher,
    guard: &crate::workspace::lock::RootedIndexWorkspaceLock<'_>,
    marker: &super::manifest::ProtocolMarker,
    manifest: &GenerationManifest,
    deadline: std::time::Instant,
) -> Result<(), ConstellationError> {
    if manifest.source_entries.iter().any(|entry| {
        entry.checkout_id != manifest.checkout_id || entry.index_epoch != manifest.index_epoch
    }) {
        return Err(ConstellationError::IndexIdentityMismatch {
            detail: "published source entries disagree with the rebind predecessor".into(),
        });
    }
    let pinned =
        open_rooted_pins(publisher, guard, marker, manifest.table_versions, deadline).await?;
    super::publisher::verify_confined_generation(
        &publisher.workspace().join("lance"),
        marker,
        manifest,
        &pinned,
        deadline,
    )
    .await
}

/// What one embedding-queue drain did, as the caller reports it.
#[derive(Debug)]
pub struct EmbeddingQueueOutcome {
    /// The generation the vectors were published onto.
    pub generation_id: String,
    /// The profile the queue ran under.
    pub profile_id: String,
    /// Eligibility *before* the drain — what the index asked for.
    pub before: super::jobs::EligibilityReport,
    /// Vectors that landed (rows actually updated, not merely attempted).
    pub embedded: usize,
    /// Completions that arrived stale — the row moved between admission
    /// and completion, and the conditional update matched zero rows. Counted,
    /// not errored: stale is information, not failure.
    pub stale_completions: usize,
    /// Keys this drain durably recorded `failed` before giving up on them.
    /// Each carries an advanced `attempt` and a `retry_after`, so the next
    /// pass backs off instead of re-spending the same inference.
    pub failed: usize,
    /// Eligibility *after* the drain — the caller-visible coverage proof.
    pub after: super::jobs::EligibilityReport,
}

/// Largest number of inputs one [`prepare_embedding_batch`] call admits.
///
/// The bound applies before materializing input text or writing pending state,
/// not just to the returned vector. Unselected rows stay eligible for the next
/// admission. Existing durable pending jobs are retained even when there are
/// more than one batch of them.
pub const MAX_PREPARED_BATCH: usize = 64;

/// The width of this index's embedding column, in the type a profile declares.
///
/// [`super::lance_tables::EMBEDDING_DIM`] is an `i32` because that is the type
/// Arrow's `FixedSizeList` width is; [`super::jobs::EmbeddingProfile::dimensions`]
/// is a `u32`. The two are the same fact in different types, so the
/// comparison is made in one named place with a **checked** conversion: a bare
/// `as u32` on a schema width that ever went negative or wider than `u32`
/// would compare equal to a profile that declares something else entirely,
/// which is the "profile says 1024, table stores 4294967295" class of bug this
/// whole tree exists to prevent.
fn embedding_column_dimensions() -> Result<u32, ConstellationError> {
    u32::try_from(super::lance_tables::EMBEDDING_DIM).map_err(|_| {
        ConstellationError::IndexProtocolMismatch {
            detail: format!(
                "this index's embedding column declares {} as its width, which is not a \
                 dimension a profile can declare",
                super::lance_tables::EMBEDDING_DIM
            ),
        }
    })
}

/// Point `CURRENT` at `profile_id` as the space this index serves.
///
/// The explicit migration step. [`prepare_embedding_batch`] admits only in the
/// space `CURRENT` already names, so an operator who installs new weights
/// changes the served space **here**, deliberately, and the admission that
/// follows finds the descriptor already agreeing with it.
///
/// # Why this is a separate call rather than a flag on admission
///
/// Because "which space does this index serve" is a decision, and a decision
/// that a routine background drain may take as a side effect is not one. If
/// admission could switch spaces, then any caller holding a profile it
/// resolved at some earlier moment — a `watch` tick, a `serve` pass, a drain
/// that stalled — would be able to move the corpus back by simply being run
/// again. Splitting the two means the only thing that can move the served
/// space is a caller that named the target profile on purpose.
///
/// # What it does and does not touch
///
/// One thing: the descriptor's `profile_id`. It writes no table row, mints no
/// job and loads no weights, so it is cheap and cannot leave a half-admitted
/// corpus — the rows are still `ready` under the old profile until the drain
/// that follows re-points them, and eligibility recomputes that honestly
/// (every row is eligible again, because its stored profile no longer matches
/// the one being admitted).
///
/// Idempotent: adopting the space already served republishes nothing and
/// returns `Ok(false)`.
///
/// # Errors
///
/// [`ConstellationError::IndexBusy`] when the process is shutting down, the
/// deadline had expired, or another process owns the index;
/// [`ConstellationError::IndexGenerationUnavailable`] when no published
/// generation exists — the queue never bootstraps;
/// [`ConstellationError::ProfileIncompatible`] when the profile's dimensions
/// disagree with this index's embedding column.
///
/// Returns `true` when `CURRENT` moved, `false` when it already named
/// `profile_id`.
pub async fn adopt_embedding_profile(
    capability: &MaintainCapability,
    profile: &super::jobs::EmbeddingProfile,
    deadline: std::time::Instant,
) -> Result<bool, ConstellationError> {
    set_embedding_profile(capability, profile, deadline, false).await
}

/// Claim an initially absent served profile without replacing another one.
///
/// The owner and workspace guard cover the current-pointer check and switch.
pub async fn claim_initial_embedding_profile(
    capability: &MaintainCapability,
    profile: &super::jobs::EmbeddingProfile,
    deadline: std::time::Instant,
) -> Result<bool, ConstellationError> {
    set_embedding_profile(capability, profile, deadline, true).await
}

async fn set_embedding_profile(
    capability: &MaintainCapability,
    profile: &super::jobs::EmbeddingProfile,
    deadline: std::time::Instant,
    initial_only: bool,
) -> Result<bool, ConstellationError> {
    let publisher = super::publisher::RootedIndexPublisher::acquire(
        capability.opened_root()?,
        capability.workspace(),
        maintenance_budget(deadline)?,
    )?;
    set_embedding_profile_owned(&publisher, None, profile, deadline, initial_only).await
}

async fn set_embedding_profile_owned(
    publisher: &super::publisher::RootedIndexPublisher,
    repair: Option<&crate::workspace::lock::RootedRepairIndexAdmission<'_>>,
    profile: &super::jobs::EmbeddingProfile,
    deadline: std::time::Instant,
    initial_only: bool,
) -> Result<bool, ConstellationError> {
    maintenance_budget(deadline)?;
    if profile.dimensions != embedding_column_dimensions()? {
        return Err(ConstellationError::ProfileIncompatible {
            detail: "profile dimensions do not fit the managed embedding column".into(),
        });
    }
    let guard = rooted_workspace_guard(publisher, repair, deadline).await?;
    let (descriptor, published) =
        publisher
            .current()?
            .ok_or_else(|| ConstellationError::IndexGenerationUnavailable {
                detail: "profile selection requires a published generation".into(),
            })?;
    published.require_addressable()?;
    let baseline = published_baseline(&descriptor, &published)?;
    let marker = active_rooted_marker(publisher, &descriptor)?;
    let tables = publisher.open_tables(&guard, &marker).await?;
    let profile_id = profile.profile_id();
    if initial_only
        && descriptor
            .profile_id
            .as_deref()
            .is_some_and(|served| served != profile_id)
    {
        return Err(ConstellationError::ProfileIncompatible {
            detail: "a different embedding profile is already served".into(),
        });
    }
    drop(guard);
    let heads = restore_diverged_heads(&tables, &baseline, publisher, repair, deadline).await?;
    let guard = rooted_workspace_guard(publisher, repair, deadline).await?;
    let published = Arc::new(published);
    let mut budget = super::capture::CaptureBudget::until(deadline);
    let captured = capture_rooted_for_index(
        publisher,
        &guard,
        &marker,
        Some(Arc::clone(&published)),
        CaptureLimits::default(),
        &mut budget,
    )
    .await?;
    if !captured.is_complete()
        || captured.source_set_digest != descriptor.source_set_digest
        || captured.config_digest != descriptor.config_digest
    {
        return Err(ConstellationError::SourceUnavailable {
            detail: "source or full configuration moved before profile selection".into(),
        });
    }
    validate_captured_profile(&captured, profile)?;
    let capture_paused_at = std::time::Instant::now();
    verify_rooted_staging(publisher, &guard, &marker, heads, &captured, deadline).await?;
    if descriptor.profile_id.as_deref() == Some(profile_id.as_str())
        && heads == published.table_versions
    {
        return Ok(false);
    }
    budget.resume_after_non_capture(capture_paused_at, deadline);
    let recheck = capture_rooted_for_index(
        publisher,
        &guard,
        &marker,
        Some(Arc::clone(&published)),
        CaptureLimits::default(),
        &mut budget,
    )
    .await?;
    require_same_capture(&captured, &recheck)?;
    maintenance_budget(deadline)?;
    let mut next = (*published).clone();
    next.generation_id = format!(
        "{}-profile-{:032x}",
        super::publisher::generation_id_for(&super::publisher::now()),
        rand::random::<u128>()
    );
    next.table_versions = heads;
    publisher.publish(&guard, &next, Some(&profile_id))?;
    Ok(true)
}

/// Admission: decide what needs computing, put the rows in `pending`, and
/// hand back the exact inputs — with **no** owner held afterwards.
///
/// # The three phases, and why they are three
///
/// ```text
/// prepare (owner held)  →  compute (no owner, no lock, model thread)
///                       →  complete (owner reacquired, per-job guard)
/// ```
///
/// The model call is the slow part and it is native; holding an OS-wide
/// exclusive owner across it would serialise every other process on the
/// machine behind one inference. So admission takes the owner, records
/// everything a later publish needs to be safe, and **releases it before
/// returning**. Nothing between here and [`complete_embedding_batch`] holds a
/// lock of any kind.
///
/// # What admission durably records
///
/// For each eligible row: the target profile and `pending` are written
/// ([`super::lance_tables::IndexTables::admit_embedding_into_artifacts`]), and
/// a new immutable manifest groups one [`super::jobs::EmbeddingJob`] per exact
/// artifact or section input beneath its parent artifact key in `pending_jobs`.
///
/// * the profile term in [`super::jobs::Binding::predicate`] can be compared
///   exactly, because the row already stores the target profile;
/// * a crash before the compute leaves `pending` behind rather than a row
///   that looks current;
/// * a restart re-derives the same jobs from the same capture, because
///   eligibility is recomputed, never read out of the manifest.
///
/// # A pending job that still describes the same work is kept
///
/// An eligible key whose pending job describes the same binding keeps that
/// job — same `captured_input_ref`, same `attempt`, same `retry_after`. Two
/// consequences, both required:
///
/// * an unrelated reconcile between passes no longer mints a new generation
///   for the same outstanding work, so a batch prepared before that reconcile
///   is still completable afterwards;
/// * a key that has failed does not get a fresh attempt counter every pass,
///   so its backoff is real rather than reset by the next admission.
///
/// A key inside its retry delay is not re-admitted at all: it stays pending
/// and its row stays `failed`. That is what stops a drain from spinning on a
/// permanently failing model.
///
/// # Retired keys
///
/// A pending job for a key this capture does not describe — a deleted
/// document, or a section whose parent is gone — is dropped, but **only when
/// the capture is complete**. "Not described" is not evidence of absence under
/// an incomplete capture: an unreadable or identity-colliding artifact is
/// absent from `entries` while its row is still `pending`, and retiring its
/// job would destroy the attempt history and reset its backoff to zero. A row
/// that is present but unreadable is `CannotJudge` in the eligibility report
/// and is never dropped either way.
///
/// # Eligibility is the work list, and it is scalar
///
/// `artifacts_eligibility` / `sections_eligibility` compare stored binding
/// fields; they never run a vector query (see
/// [`super::jobs::eligibility_for`]). A row already current is **not**
/// rewritten — an admission that touched it would move a live row's state for
/// no reason.
///
/// # What the caller does with the result
///
/// Hands `prepared.inputs`' texts to an inference worker, then hands the
/// results to [`complete_embedding_batch`]. The texts are `Arc<str>` and come
/// from this capture; nothing downstream re-reads the files.
///
/// # Errors
///
/// [`ConstellationError::IndexBusy`] when the process is shutting down, the
/// deadline had already expired, or another process owns the index;
/// [`ConstellationError::IndexGenerationUnavailable`] when no publishable
/// generation exists (the queue never bootstraps);
/// [`ConstellationError::ProfileIncompatible`] when the profile's verified
/// dimensions disagree with the table this build writes.
///
/// Not feature-gated: nothing here loads weights or resolves a profile. The
/// caller supplies a verified [`super::jobs::EmbeddingProfile`] — a plain data
/// type that exists in every build — so the whole admission and completion
/// contract is exercisable without `semantic-search`, which is what lets these
/// tests run on a machine that has no model at all.
pub async fn prepare_embedding_batch(
    capability: &MaintainCapability,
    profile: &super::jobs::EmbeddingProfile,
    deadline: std::time::Instant,
) -> Result<super::jobs::PreparedEmbeddingBatch, ConstellationError> {
    let publisher = super::publisher::RootedIndexPublisher::acquire(
        capability.opened_root()?,
        capability.workspace(),
        maintenance_budget(deadline)?,
    )?;
    prepare_embedding_batch_owned(profile, deadline, &publisher, None, false).await
}

async fn prepare_embedding_batch_owned(
    profile: &super::jobs::EmbeddingProfile,
    deadline: std::time::Instant,
    publisher: &super::publisher::RootedIndexPublisher,
    repair: Option<&crate::workspace::lock::RootedRepairIndexAdmission<'_>>,
    full_backlog: bool,
) -> Result<super::jobs::PreparedEmbeddingBatch, ConstellationError> {
    use super::jobs::{EmbeddingJob, PreparedEmbeddingBatch, PreparedEmbeddingInput};

    if !is_admitting() {
        return Err(ConstellationError::IndexBusy {
            detail: "this process is shutting down and admits no new maintenance".to_string(),
        });
    }
    if std::time::Instant::now() >= deadline {
        return Err(ConstellationError::IndexBusy {
            detail: "the admission deadline had already expired; no work was started".to_string(),
        });
    }
    let column_dimensions = embedding_column_dimensions()?;
    if profile.dimensions != column_dimensions {
        return Err(ConstellationError::ProfileIncompatible {
            detail: format!(
                "the resolved profile declares {} dimensions; this index's embedding column is \
                 {} wide. Publishing into it would write a vector no reader can decode.",
                profile.dimensions, column_dimensions
            ),
        });
    }

    let profile_id = profile.profile_id();

    // The owner comes **before** CURRENT. Every decision below — which
    // generation this is, which rows are eligible, what the pending set is —
    // describes state another process is free to move the moment the owner is
    // released. Reading the pointer first and acquiring afterwards admits work
    // from a generation that was already superseded, and the admission write
    // then lands on tables the new generation has already pinned.

    // The queue never bootstraps: an index that is not yet publishable is
    // `maintain_index`'s job, and creating one here would hide the
    // distinction in exactly the wrong place.
    let (descriptor, published) =
        publisher
            .current()?
            .ok_or_else(|| ConstellationError::IndexGenerationUnavailable {
                detail: "no published generation; run index maintenance first".into(),
            })?;
    let published = Arc::new(published);
    published.require_addressable()?;
    if !published.table_versions.is_publishable() {
        return Err(ConstellationError::IndexGenerationUnavailable {
            detail: format!(
                "generation `{}` names non-publishable table versions {:?}",
                published.generation_id, published.table_versions
            ),
        });
    }

    // The caller resolved its profile **before** it got here. Between that
    // resolution and this line another process may have re-embedded the
    // corpus under a newer space and republished `CURRENT` naming it — and a
    // stale caller would otherwise re-point every eligible row at the old
    // space, republish `CURRENT` back onto it, and start a full re-embed of
    // the corpus into weights the operator has already replaced.
    //
    // `Binding::predicate` fences such a caller's *completion* (its job is no
    // longer the pending one, so the guarded update matches zero rows), but
    // admission is what moves the rows in the first place: by the time the
    // late result is refused the migration it started has already been
    // written. So the refusal belongs here.
    //
    // Admission may only work in the space `CURRENT` already publishes.
    //
    // `None` — a generation that never claimed a space — admits anything:
    // that is a first claim, not a move.
    //
    // Migrating to a new space is therefore an explicit act, and it happens
    // before this call: the operator's `forgeplan index --embed-profile <id>`
    // validates the id against the cached snapshot it resolved itself and
    // republishes `CURRENT` naming that space, so by the time admission runs
    // the descriptor and the caller agree. Nothing has to be exempted here to
    // let that happen, and nothing can be — which is the property that makes
    // this rule safe: a caller holding any *other* profile resolved it before
    // that migration, and admitting on it would re-point every eligible row
    // back, republish `CURRENT` onto the replaced weights, and start a full
    // re-embed of the corpus into a space the operator already moved off.
    if let Some(published_profile) = descriptor.profile_id.as_deref()
        && published_profile != profile_id
    {
        return Err(ConstellationError::ProfileIncompatible {
            detail: format!(
                "this index currently publishes embedding space `{published_profile}`, but \
                 admission was asked for `{profile_id}`. A different space is reached through \
                 `forgeplan index --embed-profile <profile-id>`, which resolves the profile from \
                 the cached snapshot it verified and republishes what this index serves; a caller \
                 still holding another one resolved it before that migration and would move the \
                 corpus back to weights this index no longer serves."
            ),
        });
    }

    let marker = active_rooted_marker(publisher, &descriptor)?;
    let guard = rooted_workspace_guard(publisher, repair, deadline).await?;
    let tables = publisher.open_tables(&guard, &marker).await?;
    let baseline = published_baseline(&descriptor, &published)?;
    drop(guard);
    restore_diverged_heads(&tables, &baseline, publisher, repair, deadline).await?;

    // Capture under the workspace lock; the lock is released before any write,
    // exactly as the merge stage does it.
    //
    // With the published manifest as the identity baseline: every job minted
    // below is bound to `captured`'s `(incarnation, row_revision, digests)`,
    // and the guarded completion predicates on the row's stored copy of that
    // same tuple. A capture without the baseline would derive `1` for a row
    // the table holds at any other revision, so every job would be born
    // matching nothing.
    let guard = rooted_workspace_guard(publisher, repair, deadline).await?;
    let mut budget = CaptureBudget::until(deadline);
    let captured = capture_rooted_for_index(
        publisher,
        &guard,
        &marker,
        Some(Arc::clone(&published)),
        CaptureLimits::default(),
        &mut budget,
    )
    .await?;
    validate_captured_profile(&captured, profile)?;
    let capture_paused_at = std::time::Instant::now();
    verify_rooted_staging(
        publisher,
        &guard,
        &marker,
        tables.head_versions().await?,
        &captured,
        deadline,
    )
    .await?;
    drop(guard);
    if !captured.is_complete()
        || captured.source_set_digest != published.source_set_digest
        || captured.config_digest != published.config_digest
    {
        return Err(ConstellationError::SourceUnavailable {
            detail: "semantic admission requires a complete published source and configuration"
                .into(),
        });
    }

    // The prefix comes from the config this capture read, not from a caller
    // argument: the `input_digest` in the binding was computed over exactly
    // that bound, and a different one would produce text whose digest the row
    // never recorded.
    let body_prefix_chars = captured.body_prefix_chars;

    let mut eligibility = tables.artifacts_eligibility(&captured, &profile_id).await?;
    eligibility.merge_unique(&tables.sections_eligibility(&captured, &profile_id).await?)?;
    if full_backlog {
        let expected: std::collections::BTreeSet<&str> = captured
            .entries
            .iter()
            .map(|entry| entry.canonical_key.as_str())
            .chain(
                captured
                    .sections
                    .iter()
                    .map(|section| section.canonical_key.as_str()),
            )
            .collect();
        let observed: std::collections::BTreeSet<&str> = eligibility
            .current_keys()
            .into_iter()
            .chain(eligibility.eligible_keys())
            .chain(eligibility.cannot_judge().into_iter().map(|(key, _)| key))
            .collect();
        if observed != expected || !eligibility.cannot_judge().is_empty() {
            return Err(ConstellationError::IndexGenerationUnavailable {
                detail: "repair cannot admit an incomplete or unjudgeable semantic binding set"
                    .to_string(),
            });
        }
    }

    // The capture must describe the config this generation was published
    // under. If it does not, the `input_digest`s in the rows were computed
    // over a different `chunk_size`, and every binding this admission mints
    // would be judged against digests it cannot satisfy. A reconcile has to
    // record the new config first.
    if captured.config_digest != published.config_digest {
        return Err(ConstellationError::ProfileIncompatible {
            detail: format!(
                "the capture sees config digest `{}` but generation `{}` was published under \
                 `{}`; run index maintenance before draining the queue",
                captured.config_digest, published.generation_id, published.config_digest
            ),
        });
    }

    // The pending set this admission will publish, and the generation it will be
    // published under. The generation id is minted **before** the jobs are
    // built, because `captured_input_ref` names it — the ref is the identity
    // of the right to publish, and a job whose ref names a generation that was
    // never published names nothing.
    let admission_generation =
        admission_generation_id(&captured.evaluated_at, &profile_id, &published.pending_jobs);
    let mut jobs: std::collections::BTreeMap<String, PendingArtifactJobs> =
        published.pending_jobs.clone();
    let mut inputs: Vec<PreparedEmbeddingInput> = Vec::new();
    let now = chrono::Utc::now();

    // Retire the pending jobs this capture can no longer describe — and only
    // from a **complete** capture. A key the capture does not contain is a
    // deleted document, or a section whose parent is gone, and its job names
    // work no completion could ever match; carrying it forward would leave
    // the manifest naming work that can only ever be reported as a gap.
    //
    // "Not contained" means nothing at all when the capture is incomplete.
    // An artifact that is momentarily unreadable, whose frontmatter does not
    // parse, or whose identity collides appears in `unusable` rather than in
    // `entries`, and its row is still sitting in the table as `pending` with
    // its profile set. Retiring from there would delete the durable work
    // record and — because the row is still eligible — the next admission
    // would mint the key a **fresh** job at `attempt: 0` with no
    // `retry_after`. A key that had earned a 32-minute backoff over five
    // attempts would be re-attempted immediately, on the very model failure
    // the backoff existed to survive.
    //
    // So retirement is gated on `captured.is_complete()`, the same gate
    // `reconciler`'s delete planning uses: a partial scan is a diagnostic,
    // never a confirmed delete. A row that is present but unreadable is
    // `CannotJudge` in the eligibility report above and is never touched
    // either way; its job simply survives to the next pass.
    if captured.is_complete() && !jobs.is_empty() {
        let captured_parents: std::collections::BTreeSet<&str> = captured
            .entries
            .iter()
            .map(|entry| entry.canonical_key.as_str())
            .collect();
        let captured_sections: std::collections::BTreeSet<&str> = captured
            .sections
            .iter()
            .filter(|section| captured_parents.contains(section.parent_key.as_str()))
            .map(|section| section.canonical_key.as_str())
            .collect();
        for group in jobs.values_mut() {
            group.inputs.retain(|key, _| {
                captured_parents.contains(key.as_str()) || captured_sections.contains(key.as_str())
            });
        }
        jobs.retain(|_, group| !group.inputs.is_empty());
    }

    for key in eligibility.eligible_keys() {
        if repair_member_pending(&published, key) {
            continue;
        }
        if !full_backlog && inputs.len() == MAX_PREPARED_BATCH {
            break;
        }
        let Some((binding, input_text)) =
            admitted_binding_and_input(&captured, key, &profile_id, body_prefix_chars)
        else {
            if full_backlog {
                return Err(ConstellationError::SourceUnavailable {
                    detail: format!("eligible semantic key {key} has no captured binding"),
                });
            }
            // Eligible but not bindable from this capture. It is left for the
            // next admission rather than guessed at, and the eligibility
            // report's `cannot_judge` half is where that is said out loud.
            continue;
        };

        // An already-pending job over the same binding is the same work, so it
        // is **kept, not reminted**: a fresh `captured_input_ref` and a fresh
        // attempt counter on every pass would reset a failing key's history
        // and publish a new generation each time an unrelated reconcile
        // republishes. It also keeps a batch prepared before that reconcile
        // completable — the pending token it carries is still the one this
        // index has.
        let retained = pending_job(&jobs, key)
            .filter(|job| job.describes(&binding))
            .cloned();
        let job = match retained {
            Some(job) => job,
            None => EmbeddingJob::for_binding(&binding, &admission_generation)?,
        };
        if !job.retry_is_due(now) {
            // Inside its retry delay. The job stays pending exactly as it is
            // — it was retained from the manifest, not minted — and the row
            // stays `failed`. Re-admitting it now would spend the same failing
            // inference over and over inside one drain.
            continue;
        }

        // One workspace lock per admission write, released before the next —
        // the same one-lock-per-commit rule the merge stage follows.
        let guard = rooted_workspace_guard(publisher, repair, deadline).await?;
        let admitted = match job.row_role() {
            super::jobs::EmbeddingRowRole::Artifact => {
                tables.admit_embedding_into_artifacts(&binding).await?
            }
            super::jobs::EmbeddingRowRole::Section => {
                tables.admit_embedding_into_sections(&binding).await?
            }
        };
        drop(guard);

        if admitted.rows_updated == 0 {
            if full_backlog {
                return Err(ConstellationError::SourceUnavailable {
                    detail: format!("semantic admission did not update eligible key {key}"),
                });
            }
            // The row moved between the eligibility scan and this write. Not
            // an error: the next admission sees the new state, and the row is
            // not in `jobs` because nothing was admitted for it.
            continue;
        }
        // The job recorded under this key, whether newly minted or carried
        // forward from the manifest above. Inserted only once the row actually
        // took the write, so a row that moved between the scan and the write
        // names no job.
        insert_pending_job(&mut jobs, job.clone());
        if !full_backlog {
            inputs.push(PreparedEmbeddingInput {
                job,
                input_text: std::sync::Arc::from(input_text),
            });
        }
    }

    // Publish the new pending set as an immutable manifest **before** the
    // compute starts. A crash between here and completion then leaves durable
    // evidence of what was outstanding, rather than rows that look pending
    // with nothing naming them.
    //
    // Only when the pending set actually moved. A manifest is immutable, so
    // republishing an identical one would mint a second generation id for the
    // same work on every pass — generations every reader must checksum and
    // `gc_generations` must reason about, bought for nothing. When nothing
    // moved, the batch still names the generation the pending jobs are
    // recorded under, which is the one `CURRENT` already serves.
    let admission_generation = if jobs != published.pending_jobs
        || tables.head_versions().await? != published.table_versions
    {
        let next = next_manifest_with_pending(
            &published,
            &admission_generation,
            jobs,
            tables.head_versions().await?,
        );
        // The pointer switch happens under the workspace lock, like every
        // other one: the admission writes above each took and released their
        // own lock, and a workspace mutation landing between them and this
        // publish would be invisible to the generation that names the pending
        // set. Nothing is written inside — the manifest is already assembled.
        let guard = rooted_workspace_guard(publisher, repair, deadline).await?;
        budget.resume_after_non_capture(capture_paused_at, deadline);
        let recheck = capture_rooted_for_index(
            publisher,
            &guard,
            &marker,
            Some(Arc::clone(&published)),
            CaptureLimits::default(),
            &mut budget,
        )
        .await?;
        require_same_capture(&captured, &recheck)?;
        verify_rooted_staging(
            publisher,
            &guard,
            &marker,
            next.table_versions,
            &captured,
            deadline,
        )
        .await?;
        maintenance_budget(deadline)?;
        // Fault-injection seam (test-helpers only, no-op in production
        // builds): every eligible row is admitted and every job is recorded
        // in the pending set, but no generation names them yet. A SIGKILL
        // here must leave CURRENT serving the previous complete generation
        // and the next owner must restore the diverged head and republish —
        // never a partial current generation with half the chunk rows.
        super::fault_barrier_if_selected("before_pending_publish");
        publisher.publish(
            &guard,
            &next,
            descriptor.profile_id.as_deref().or(Some(&profile_id)),
        )?;
        drop(guard);
        admission_generation
    } else {
        published.generation_id.clone()
    };

    drop(tables);

    Ok(PreparedEmbeddingBatch {
        admission_generation,
        config_digest: captured.config_digest.clone(),
        profile: profile.clone(),
        inputs,
    })
}

/// Evidence tying repair completion to one durable published generation.
#[derive(Debug, Clone, serde::Serialize)]
pub struct RepairIndexProof {
    pub transaction_id: String,
    pub journal_digest: String,
    pub generation_id: String,
    pub source_set_digest: String,
    pub config_digest: String,
    pub table_versions: super::manifest::TableVersions,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SemanticRecoveryState {
    BlockedByIdentityConflicts,
}

#[derive(Debug, Clone, serde::Serialize)]
pub enum RepairReconcileOutcome {
    Healthy(RepairIndexProof),
    RollbackDiagnostic {
        proof: RepairIndexProof,
        conflicts: Vec<super::manifest::ConflictSource>,
        semantic: SemanticRecoveryState,
    },
}

/// Reconcile and finish exactly one pending identity repair.
///
/// Call only after releasing the workspace lock. This function acquires the
/// physical index owner first, then takes transaction-scoped workspace locks.
/// Failures before journal finalization leave it pending and do not roll back
/// canonical files. Inspect the journal if its final write fails.
async fn begin_rooted_repair<'a>(
    publisher: &'a super::publisher::RootedIndexPublisher,
    transaction: &str,
    deadline: std::time::Instant,
) -> Result<crate::workspace::lock::RootedRepairIndexAdmission<'a>, ConstellationError> {
    crate::workspace::lock::begin_rooted_repair_index_admission(publisher, transaction, deadline)
        .await
        .map_err(|error| ConstellationError::Io {
            detail: format!("repair admission failed: {error}"),
        })
}

/// Route an explicit transaction using its held physical owner, not a path probe.
pub async fn repair_uses_managed_index(
    capability: &MaintainCapability,
    transaction_id: &str,
    deadline: std::time::Instant,
) -> Result<bool, ConstellationError> {
    let publisher = super::publisher::RootedIndexPublisher::acquire(
        capability.opened_root()?,
        capability.workspace(),
        maintenance_budget(deadline)?,
    )?;
    let admission = begin_rooted_repair(&publisher, transaction_id, deadline).await?;
    let guard = rooted_workspace_guard(&publisher, Some(&admission), deadline).await?;
    match publisher.marker()? {
        IndexProtocolState::Active(_) | IndexProtocolState::Initializing(_) => {
            publisher.repair_managed_state()?;
            return Ok(true);
        }
        IndexProtocolState::Uninitialized => {}
    }
    let index = guard.index_dir().map_err(|error| ConstellationError::Io {
        detail: error.to_string(),
    })?;
    for entry in index.entries().map_err(|error| ConstellationError::Io {
        detail: error.to_string(),
    })? {
        maintenance_budget(deadline)?;
        let name = entry.map_err(|error| ConstellationError::Io {
            detail: error.to_string(),
        })?;
        let name = name.to_string_lossy();
        if name == super::storage::CURRENT_FILE_NAME
            || name.ends_with(".legacy-backup")
            || name.ends_with(".legacy-backup.lance")
            || name.strip_suffix(".lance").is_some_and(|table| {
                table == super::manifest::TABLE_SECTIONS_V1
                    || super::storage::ACTIVE_TABLES
                        .iter()
                        .any(|(_, active)| *active == table)
            })
        {
            return Err(ConstellationError::IndexGenerationUnavailable {
                detail: "managed physical state has no valid protocol marker; legacy repair is not a fallback".into(),
            });
        }
    }
    if let Some(generations) = index
        .open_dir(std::ffi::OsStr::new(super::storage::GENERATIONS_DIR))
        .map_err(|error| ConstellationError::Io {
            detail: error.to_string(),
        })?
    {
        for entry in generations
            .entries()
            .map_err(|error| ConstellationError::Io {
                detail: error.to_string(),
            })?
        {
            maintenance_budget(deadline)?;
            let name = entry.map_err(|error| ConstellationError::Io {
                detail: error.to_string(),
            })?;
            if Path::new(&name)
                .extension()
                .is_some_and(|extension| extension == "json")
            {
                return Err(ConstellationError::IndexGenerationUnavailable {
                    detail: "managed generations have no valid protocol marker".into(),
                });
            }
        }
    }
    guard
        .validate_for(&publisher)
        .map_err(|error| ConstellationError::Io {
            detail: error.to_string(),
        })?;
    Ok(false)
}

pub async fn reconcile_identity_repair(
    capability: &MaintainCapability,
    transaction_id: &str,
    authorized: Option<&super::authority::AuthorizedWorkspace>,
    deadline: std::time::Instant,
) -> Result<RepairReconcileOutcome, ConstellationError> {
    let embedding =
        {
            let publisher = super::publisher::RootedIndexPublisher::acquire(
                capability.opened_root()?,
                capability.workspace(),
                maintenance_budget(deadline)?,
            )?;
            let admission = begin_rooted_repair(&publisher, transaction_id, deadline).await?;
            let guard = rooted_workspace_guard(&publisher, Some(&admission), deadline).await?;
            let status = crate::workspace::lock::rooted_repair_status(&admission, &guard).map_err(
                |error| ConstellationError::Io {
                    detail: error.to_string(),
                },
            )?;
            super::publisher::bootstrap_repair_rooted(
                &publisher,
                &guard,
                &admission,
                CaptureLimits::default(),
                deadline,
            )
            .await?;
            let (descriptor, baseline) = publisher.current()?.ok_or_else(|| {
                ConstellationError::IndexGenerationUnavailable {
                    detail: "explicit managed repair requires a valid CURRENT".into(),
                }
            })?;
            let marker = active_rooted_marker(&publisher, &descriptor)?;
            // Only rollback needs to inspect the pre-maintenance corpus. If it
            // has no diagnostic inventory, carry its charges through reconcile.
            let mut repair_capture = if status
                == crate::artifact::identity_repair::JournalStatus::RolledBackIndexPending
            {
                let baseline = Arc::new(baseline);
                let mut budget = CaptureBudget::until(deadline);
                let captured = capture_rooted_for_index(
                    &publisher,
                    &guard,
                    &marker,
                    Some(Arc::clone(&baseline)),
                    CaptureLimits::default(),
                    &mut budget,
                )
                .await?;
                let capture_paused_at = std::time::Instant::now();
                drop(guard);
                if let Some(conflicts) = captured.diagnostic_inventory() {
                    return reconcile_rollback_diagnostic(
                        RollbackDiagnosticRequest {
                            transaction_id,
                            deadline,
                            publisher: &publisher,
                            repair: &admission,
                            descriptor: &descriptor,
                            published: &baseline,
                            captured: &captured,
                            conflicts,
                        },
                        &mut budget,
                        capture_paused_at,
                    )
                    .await;
                }
                Some((budget, capture_paused_at))
            } else {
                drop(guard);
                None
            };
            maintain_index_owned_using(
                CaptureLimits::default(),
                deadline,
                DerivedCapturePolicy {
                    deadline,
                    allowance: None,
                    expected_raw_source_set_digest: None,
                },
                &publisher,
                Some(&admission),
                false,
                repair_capture.as_mut(),
            )
            .await?;
            let guard = rooted_workspace_guard(&publisher, Some(&admission), deadline).await?;
            let (descriptor, manifest) = publisher.current()?.ok_or_else(|| {
                ConstellationError::IndexGenerationUnavailable {
                    detail: "repair lost CURRENT".into(),
                }
            })?;
            let marker = active_rooted_marker(&publisher, &descriptor)?;
            let mut budget = match repair_capture {
                Some((mut budget, paused_at)) => {
                    budget.resume_after_non_capture(paused_at, deadline);
                    budget
                }
                None => CaptureBudget::until(deadline),
            };
            let canonical = super::capture::capture_canonical_census_at_with_budget(
                &CaptureRequest::new(capability.workspace()),
                CaptureLimits::default(),
                &mut budget,
                capability.opened_root()?,
            )
            .await?;
            let captured = capture_rooted_for_index(
                &publisher,
                &guard,
                &marker,
                Some(Arc::new(manifest)),
                CaptureLimits::default(),
                &mut budget,
            )
            .await?;
            if !canonical.is_complete()
                || canonical.managed_digests(&captured.layout.fingerprint())
                    != (
                        descriptor.config_digest.clone(),
                        descriptor.source_set_digest.clone(),
                    )
            {
                return Err(ConstellationError::SourceUnavailable {
                    detail: "repair full configuration and managed source differ".into(),
                });
            }
            let configured = canonical
                .config_bytes()
                .map(crate::workspace::init::decode_config)
                .transpose()
                .map_err(|error| ConstellationError::SourceUnavailable {
                    detail: format!("invalid captured repair configuration: {error}"),
                })?
                .and_then(|config| config.embedding);
            if let Some(grant) = authorized {
                if grant.maintenance_capability() != capability {
                    return Err(ConstellationError::SourceUnavailable {
                        detail: "semantic grant belongs to another held workspace".into(),
                    });
                }
                grant
                    .authorize(super::authority::Operation::CachedMaintenance)
                    .map_err(|error| ConstellationError::SourceUnavailable {
                        detail: error.to_string(),
                    })?;
                let policy =
                    super::authority::ModelPolicy::from_capture(&canonical).map_err(|error| {
                        ConstellationError::SourceUnavailable {
                            detail: error.to_string(),
                        }
                    })?;
                if &policy != grant.model_policy() {
                    return Err(ConstellationError::ProfileIncompatible {
                        detail: "captured repair model policy differs from its grant".into(),
                    });
                }
                Some((
                    policy.model().to_owned(),
                    policy.repository().to_owned(),
                    policy.chunk_size(),
                    captured.layout.fingerprint().to_owned(),
                ))
            } else if configured.is_some() {
                return Err(ConstellationError::SourceUnavailable {
                detail:
                    "configured semantic repair requires a same-workspace cached-maintenance grant"
                        .into(),
            });
            } else {
                None
            }
        }; // Every owner and workspace guard ends before profile/model work.
    let profile_id: Option<String> = if let Some((model, repository, prefix, layout_fingerprint)) =
        embedding
    {
        #[cfg(feature = "semantic-search")]
        {
            struct RepairWorkerControls([crate::embed::ModelWorkerControl; 2]);
            impl Drop for RepairWorkerControls {
                fn drop(&mut self) {
                    for control in &self.0 {
                        if let Err(error) = control.cancel_and_reap() {
                            tracing::error!("failed to stop identity repair model worker: {error}");
                        }
                    }
                }
            }
            let profile_control = crate::embed::ModelWorkerControl::new();
            let inference_control = crate::embed::ModelWorkerControl::new();
            let _controls =
                RepairWorkerControls([profile_control.clone(), inference_control.clone()]);
            let cache = crate::embed::resolve_cache_dir();
            let repository_for_worker = repository.clone();
            let profile_worker_control = profile_control.clone();
            let mut profile_task = tokio::task::spawn_blocking(move || {
                crate::embed::resolve_profile_controlled(
                    &cache,
                    &repository_for_worker,
                    ENGINE_VERSION,
                    prefix,
                    deadline,
                    &profile_worker_control,
                )
            });
            let resolved = match tokio::time::timeout_at(deadline.into(), &mut profile_task).await {
                Ok(Ok(Ok(resolved))) => resolved,
                Ok(Ok(Err(error))) => {
                    return Err(ConstellationError::ModelUnavailable {
                        detail: error.to_string(),
                    });
                }
                Ok(Err(error)) => {
                    return Err(ConstellationError::ModelUnavailable {
                        detail: format!("profile verifier task failed: {error}"),
                    });
                }
                Err(_) => {
                    let _ = profile_control.cancel_and_reap();
                    let _ = profile_task.await;
                    return Err(ConstellationError::IndexBusy {
                        detail: "identity repair profile verification deadline expired".into(),
                    });
                }
            };
            if resolved.profile.model_repo != repository
                || resolved.profile.body_prefix_chars != prefix
                || resolved.profile.section_layout_fingerprint != layout_fingerprint
            {
                return Err(ConstellationError::ProfileIncompatible {
                    detail: "identity repair profile does not match the captured model policy and section layout".into(),
                });
            }
            maintenance_budget(deadline)?;
            {
                let publisher = super::publisher::RootedIndexPublisher::acquire(
                    capability.opened_root()?,
                    capability.workspace(),
                    maintenance_budget(deadline)?,
                )?;
                let admission = begin_rooted_repair(&publisher, transaction_id, deadline).await?;
                set_embedding_profile_owned(
                    &publisher,
                    Some(&admission),
                    &resolved.profile,
                    deadline,
                    true,
                )
                .await?;
                prepare_embedding_batch_owned(
                    &resolved.profile,
                    deadline,
                    &publisher,
                    Some(&admission),
                    true,
                )
                .await?;
            }
            let worker = crate::embed::Embedder::isolated_from_snapshot_controlled(
                &resolved.snapshot_root,
                &model,
                deadline,
                &inference_control,
            )
            .map_err(|error| ConstellationError::ModelUnavailable {
                detail: error.to_string(),
            })?;
            drain_repair_embeddings(capability, transaction_id, &resolved, worker, deadline)
                .await?;
            Some(resolved.profile.profile_id())
        }
        #[cfg(not(feature = "semantic-search"))]
        {
            let _ = (model, repository, prefix, layout_fingerprint);
            return Err(ConstellationError::ModelUnavailable {
                detail: "semantic repair requires the semantic-search feature".into(),
            });
        }
    } else {
        None
    };
    let publisher = super::publisher::RootedIndexPublisher::acquire(
        capability.opened_root()?,
        capability.workspace(),
        maintenance_budget(deadline)?,
    )?;
    let admission = begin_rooted_repair(&publisher, transaction_id, deadline).await?;
    verify_and_finish_repair(
        transaction_id,
        &publisher,
        &admission,
        profile_id.as_deref(),
        deadline,
    )
    .await
    .map(RepairReconcileOutcome::Healthy)
}

#[cfg(feature = "semantic-search")]
async fn drain_repair_embeddings(
    capability: &MaintainCapability,
    transaction_id: &str,
    resolved: &super::jobs::ResolvedProfile,
    worker: crate::embed::Embedder,
    deadline: std::time::Instant,
) -> Result<(), ConstellationError> {
    let profile = &resolved.profile;
    let (snapshot, worker_deadline) =
        worker
            .isolated_binding()
            .ok_or_else(|| ConstellationError::ModelUnavailable {
                detail: "repair requires a process-owned isolated model worker".into(),
            })?;
    if snapshot != resolved.snapshot_root
        || worker_deadline != deadline
        || worker.dim() != profile.dimensions as usize
        || crate::embed::resolve_repo(worker.model_name()) != Some(profile.model_repo.as_str())
    {
        return Err(ConstellationError::ProfileIncompatible {
            detail:
                "repair worker does not match its verified snapshot, profile and original deadline"
                    .into(),
        });
    }
    let mut worker = Some(worker);
    loop {
        let prepared = {
            let publisher = super::publisher::RootedIndexPublisher::acquire(
                capability.opened_root()?,
                capability.workspace(),
                maintenance_budget(deadline)?,
            )?;
            let admission = begin_rooted_repair(&publisher, transaction_id, deadline).await?;
            prepare_embedding_batch_owned(profile, deadline, &publisher, Some(&admission), false)
                .await?
        };
        if prepared.inputs.is_empty() {
            let publisher = super::publisher::RootedIndexPublisher::acquire(
                capability.opened_root()?,
                capability.workspace(),
                maintenance_budget(deadline)?,
            )?;
            let admission = begin_rooted_repair(&publisher, transaction_id, deadline).await?;
            let guard = rooted_workspace_guard(&publisher, Some(&admission), deadline).await?;
            let (_, manifest) = publisher.current()?.ok_or_else(|| {
                ConstellationError::IndexGenerationUnavailable {
                    detail: "repair lost its pending generation".into(),
                }
            })?;
            if manifest.pending_jobs.is_empty() {
                return Ok(());
            }
            let retry = manifest
                .pending_jobs
                .values()
                .flat_map(|group| group.inputs.values())
                .filter_map(|job| job.retry_after.as_deref())
                .filter_map(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
                .min();
            drop(guard);
            drop(admission);
            drop(publisher);
            let Some(retry) = retry else {
                return Err(ConstellationError::IndexBusy {
                    detail:
                        "repair has unresolved durable jobs outside ordinary semantic admission"
                            .into(),
                });
            };
            let delay = (retry.with_timezone(&chrono::Utc) - chrono::Utc::now())
                .to_std()
                .unwrap_or_default();
            tokio::time::sleep(
                delay
                    .min(maintenance_budget(deadline)?)
                    .min(std::time::Duration::from_millis(100)),
            )
            .await;
            continue;
        }
        for input in &prepared.inputs {
            maintenance_budget(deadline)?;
            if super::sha256_hex(input.input_text.as_bytes()) != input.job.input_digest {
                return Err(ConstellationError::SourceUnavailable {
                    detail: "repair inference input does not match its durable job".into(),
                });
            }
            let mut active_worker =
                worker
                    .take()
                    .ok_or_else(|| ConstellationError::ModelUnavailable {
                        detail: "repair inference worker was lost".into(),
                    })?;
            let input_text = input.input_text.clone();
            let (active_worker, computed) = tokio::task::spawn_blocking(move || {
                let computed = active_worker.embed(&input_text);
                (active_worker, computed)
            })
            .await
            .map_err(|error| ConstellationError::ModelUnavailable {
                detail: format!("repair inference worker task failed: {error}"),
            })?;
            worker = Some(active_worker);
            let publisher = super::publisher::RootedIndexPublisher::acquire(
                capability.opened_root()?,
                capability.workspace(),
                maintenance_budget(deadline)?,
            )?;
            let admission = begin_rooted_repair(&publisher, transaction_id, deadline).await?;
            match computed {
                Ok(vector) => {
                    let result = super::jobs::ComputedEmbedding {
                        job: input.job.clone(),
                        vector,
                    };
                    let outcome = complete_embedding_batch_owned(
                        &prepared,
                        std::slice::from_ref(&result),
                        deadline,
                        &publisher,
                        Some(&admission),
                    )
                    .await?;
                    if !outcome.stale.is_empty() || outcome.published.len() != 1 {
                        return Err(ConstellationError::SourceUnavailable {
                            detail: "repair input was superseded before durable completion".into(),
                        });
                    }
                }
                Err(error) => {
                    fail_embedding_batch_owned(
                        &prepared,
                        std::slice::from_ref(&input.job),
                        &error.to_string(),
                        deadline,
                        &publisher,
                        Some(&admission),
                    )
                    .await?;
                    break;
                }
            }
        }
    }
}

/// Preserve incarnation fences even if a retired binding survives only in a
/// pinned physical row or an outstanding job, rather than a source entry.
async fn diagnostic_incarnation_floors(
    tables: &super::lance_tables::ConfinedReadTables,
    manifest: &GenerationManifest,
    conflicts: &[super::manifest::ConflictSource],
) -> Result<BTreeMap<String, u64>, ConstellationError> {
    use arrow_array::{Array, StringArray, UInt64Array};
    let mut floors: BTreeMap<String, u64> = conflicts
        .iter()
        .map(|conflict| (conflict.canonical_key.clone(), 0))
        .collect();
    for (parent_key, group) in &manifest.pending_jobs {
        for job in group.inputs.values() {
            if let Some(floor) = floors.get_mut(parent_key) {
                *floor = (*floor).max(job.incarnation);
            }
        }
    }
    for (name, table, key_column) in [
        ("artifacts", &tables.artifacts, "canonical_key"),
        ("sections", &tables.sections, "parent_key"),
    ] {
        for batch in table.select_columns(&[key_column, "incarnation"]).await? {
            let keys = batch
                .column_by_name(key_column)
                .and_then(|column| column.as_any().downcast_ref::<StringArray>())
                .ok_or_else(|| ConstellationError::IndexGenerationUnavailable {
                    detail: format!("{name} missing {key_column}"),
                })?;
            let incarnations = batch
                .column_by_name("incarnation")
                .and_then(|column| column.as_any().downcast_ref::<UInt64Array>())
                .ok_or_else(|| ConstellationError::IndexGenerationUnavailable {
                    detail: format!("{name} missing incarnation"),
                })?;
            for row in 0..batch.num_rows() {
                if keys.is_null(row) || incarnations.is_null(row) {
                    return Err(ConstellationError::IndexGenerationUnavailable {
                        detail: format!("{name} has null identity binding"),
                    });
                }
                if let Some(floor) = floors.get_mut(keys.value(row)) {
                    *floor = (*floor).max(incarnations.value(row));
                }
            }
        }
    }
    Ok(floors)
}

/// Publish a complete path-census without choosing a canonical-key winner.
/// This is reachable only after a validated rollback admission.
struct RollbackDiagnosticRequest<'a, 'repair> {
    transaction_id: &'a str,
    deadline: std::time::Instant,
    publisher: &'a super::publisher::RootedIndexPublisher,
    repair: &'a crate::workspace::lock::RootedRepairIndexAdmission<'repair>,
    descriptor: &'a CurrentDescriptor,
    published: &'a Arc<GenerationManifest>,
    captured: &'a Arc<CapturedSourceView>,
    conflicts: Vec<super::manifest::ConflictSource>,
}

async fn reconcile_rollback_diagnostic(
    request: RollbackDiagnosticRequest<'_, '_>,
    budget: &mut CaptureBudget,
    capture_paused_at: std::time::Instant,
) -> Result<RepairReconcileOutcome, ConstellationError> {
    let RollbackDiagnosticRequest {
        transaction_id,
        deadline,
        publisher,
        repair,
        descriptor,
        published,
        captured,
        conflicts,
    } = request;
    if published
        .vector_repair_v1
        .as_ref()
        .is_some_and(|record| record.state == super::manifest::VectorRepairState::Quarantined)
    {
        return Err(ConstellationError::IndexBusy {
            detail: "identity diagnostic publication cannot supersede an unresolved vector repair"
                .into(),
        });
    }
    let marker = active_rooted_marker(publisher, descriptor)?;
    if published.source_set_digest == captured.source_set_digest
        && published.config_digest == captured.config_digest
        && published.conflict_inventory == conflicts
        && published.semantic_blocked_paths == captured.enumerated_paths
    {
        let guard = rooted_workspace_guard(publisher, Some(repair), deadline).await?;
        return finish_installed_rollback_diagnostic(
            RollbackDiagnosticRequest {
                transaction_id,
                deadline,
                publisher,
                repair,
                descriptor,
                published,
                captured,
                conflicts,
            },
            &guard,
            &marker,
            budget,
            capture_paused_at,
            true,
        )
        .await;
    }
    let baseline = published_baseline(descriptor, published)?;
    let guard = rooted_workspace_guard(publisher, Some(repair), deadline).await?;
    let tables = publisher.open_tables(&guard, &marker).await?;
    drop(guard);
    restore_diverged_heads(&tables, &baseline, publisher, Some(repair), deadline).await?;
    let guard = rooted_workspace_guard(publisher, Some(repair), deadline).await?;
    let pins = open_rooted_pins(
        publisher,
        &guard,
        &marker,
        baseline.table_versions,
        deadline,
    )
    .await?;
    let physical_floors = diagnostic_incarnation_floors(&pins, published, &conflicts).await?;
    drop(pins);
    drop(guard);

    let old_keys: Vec<String> = published
        .source_entries
        .iter()
        .map(|entry| entry.canonical_key.clone())
        .collect();
    let empty = BTreeMap::new();
    let artifacts = super::publisher::artifacts_batch(
        &captured.artifacts,
        captured.index_epoch,
        &captured.checkout_id,
        &empty,
    )?;
    let relations = super::publisher::relations_batch(&captured.artifacts)?;
    let sections = super::publisher::sections_batch(captured, &empty)?;

    // Restore and every mutation use the same owner and scoped journal guard.
    // A non-empty full merge removes every prior artifact not in the census.
    if artifacts.num_rows() > 0 {
        let guard = rooted_workspace_guard(publisher, Some(repair), deadline).await?;
        tables.merge_into_artifacts(artifacts, true).await?;
        drop(guard);
    } else if !old_keys.is_empty() {
        let guard = rooted_workspace_guard(publisher, Some(repair), deadline).await?;
        tables.delete_from_artifacts(&old_keys).await?;
        drop(guard);
    }
    if !old_keys.is_empty() {
        let guard = rooted_workspace_guard(publisher, Some(repair), deadline).await?;
        tables.delete_from_relations(&old_keys).await?;
        drop(guard);
        let guard = rooted_workspace_guard(publisher, Some(repair), deadline).await?;
        tables.delete_from_sections(&old_keys).await?;
        drop(guard);
    }
    if relations.num_rows() > 0 {
        let guard = rooted_workspace_guard(publisher, Some(repair), deadline).await?;
        tables.merge_into_relations(relations, false).await?;
        drop(guard);
    }
    if sections.num_rows() > 0 {
        let guard = rooted_workspace_guard(publisher, Some(repair), deadline).await?;
        tables.merge_into_sections(sections, true).await?;
        drop(guard);
    }
    let versions = tables.head_versions().await?;
    let guard = rooted_workspace_guard(publisher, Some(repair), deadline).await?;
    verify_rooted_staging(publisher, &guard, &marker, versions, captured, deadline).await?;
    let pins = open_rooted_pins(publisher, &guard, &marker, versions, deadline).await?;
    verify_diagnostic_tables(&pins).await?;
    drop(pins);
    drop(guard);

    let generation_id = super::publisher::generation_id_for(&captured.evaluated_at);
    let mut next = GenerationManifest::from_capture(captured, &generation_id, versions);
    next.tombstones = published.tombstones.clone();
    next.identity_retirements = published.identity_retirements.clone();
    next.vector_repair_v1 = published.vector_repair_v1.clone();
    next.pending_jobs = published.pending_jobs.clone();
    for group in next.pending_jobs.values_mut() {
        group.inputs.retain(|key, job| {
            admitted_binding_and_input(captured, key, &job.profile_id, captured.body_prefix_chars)
                .is_some_and(|(binding, _)| job.describes(&binding))
        });
    }
    next.pending_jobs
        .retain(|_, group| !group.inputs.is_empty());
    for conflict in &conflicts {
        let floor = next
            .identity_retirements
            .entry(conflict.canonical_key.clone())
            .or_insert(0);
        *floor = (*floor).max(
            physical_floors
                .get(&conflict.canonical_key)
                .copied()
                .unwrap_or(0),
        );
        for entry in &published.source_entries {
            if entry.canonical_key == conflict.canonical_key {
                *floor = (*floor).max(entry.incarnation);
            }
        }
        for tombstone in &published.tombstones {
            if tombstone.canonical_key == conflict.canonical_key {
                *floor = (*floor).max(tombstone.incarnation);
            }
        }
    }
    if next.conflict_inventory != conflicts
        || next.semantic_blocked_paths != captured.enumerated_paths
    {
        return Err(ConstellationError::IndexGenerationUnavailable {
            detail: "diagnostic manifest does not contain the complete captured inventory"
                .to_string(),
        });
    }
    next.validate_for_publication()?;

    // This guard covers the last complete census, visibility switch, pinned
    // verification and journal transition: no workspace writer can pass it.
    let guard = rooted_workspace_guard(publisher, Some(repair), deadline).await?;
    let status = crate::workspace::lock::rooted_repair_status(repair, &guard).map_err(|error| {
        ConstellationError::Io {
            detail: format!("cannot recheck rollback status: {error}"),
        }
    })?;
    if status != crate::artifact::identity_repair::JournalStatus::RolledBackIndexPending {
        return Err(ConstellationError::SourceUnavailable {
            detail: "diagnostic publication requires rollback/index_pending".to_string(),
        });
    }
    budget.resume_after_non_capture(capture_paused_at, deadline);
    let recheck = capture_rooted_for_index(
        publisher,
        &guard,
        &marker,
        Some(Arc::clone(published)),
        CaptureLimits::default(),
        budget,
    )
    .await?;
    let capture_paused_at = std::time::Instant::now();
    if recheck.source_set_digest != captured.source_set_digest
        || recheck.config_digest != captured.config_digest
        || recheck.enumerated_paths != captured.enumerated_paths
        || recheck.diagnostic_inventory().as_ref() != Some(&conflicts)
        || publisher.current()?.as_ref().map(|(current, _)| current) != Some(descriptor)
    {
        return Err(ConstellationError::SourceUnavailable {
            detail: "rollback corpus or published baseline changed before diagnostic publication"
                .to_string(),
        });
    }
    if std::time::Instant::now() >= deadline {
        return Err(ConstellationError::IndexBusy {
            detail: "rollback diagnostic deadline expired".to_string(),
        });
    }
    let installed = publisher.publish(&guard, &next, None)?;
    let next = Arc::new(next);
    finish_installed_rollback_diagnostic(
        RollbackDiagnosticRequest {
            transaction_id,
            deadline,
            publisher,
            repair,
            descriptor: &installed,
            published: &next,
            captured,
            conflicts,
        },
        &guard,
        &marker,
        budget,
        capture_paused_at,
        false,
    )
    .await
}

async fn finish_installed_rollback_diagnostic(
    request: RollbackDiagnosticRequest<'_, '_>,
    guard: &crate::workspace::lock::RootedIndexWorkspaceLock<'_>,
    marker: &super::manifest::ProtocolMarker,
    budget: &mut CaptureBudget,
    capture_paused_at: std::time::Instant,
    reack_current: bool,
) -> Result<RepairReconcileOutcome, ConstellationError> {
    let RollbackDiagnosticRequest {
        transaction_id,
        deadline,
        publisher,
        repair,
        descriptor,
        published: manifest,
        captured,
        conflicts,
    } = request;
    let confirmed =
        publisher
            .current()?
            .ok_or_else(|| ConstellationError::IndexGenerationUnavailable {
                detail: "diagnostic publication lost CURRENT".into(),
            })?;
    if &confirmed.0 != descriptor || &confirmed.1 != manifest.as_ref() {
        return Err(ConstellationError::IndexGenerationUnavailable {
            detail: "diagnostic publication did not retain its exact manifest".into(),
        });
    }
    let status = crate::workspace::lock::rooted_repair_status(repair, guard).map_err(|error| {
        ConstellationError::Io {
            detail: error.to_string(),
        }
    })?;
    if status != crate::artifact::identity_repair::JournalStatus::RolledBackIndexPending {
        return Err(ConstellationError::SourceUnavailable {
            detail: "diagnostic completion requires rollback/index_pending".into(),
        });
    }
    let versions = manifest.table_versions;
    let pins = open_rooted_pins(publisher, guard, marker, versions, deadline).await?;
    verify_rooted_staging(publisher, guard, marker, versions, captured, deadline).await?;
    verify_diagnostic_tables(&pins).await?;
    budget.resume_after_non_capture(capture_paused_at, deadline);
    let final_capture = capture_rooted_for_index(
        publisher,
        guard,
        marker,
        Some(Arc::new(confirmed.1)),
        CaptureLimits::default(),
        budget,
    )
    .await?;
    if final_capture.source_set_digest != captured.source_set_digest
        || final_capture.config_digest != captured.config_digest
        || final_capture.enumerated_paths != captured.enumerated_paths
        || final_capture.diagnostic_inventory().as_ref() != Some(&conflicts)
    {
        return Err(ConstellationError::SourceUnavailable {
            detail: "rollback corpus changed during diagnostic proof".into(),
        });
    }
    if std::time::Instant::now() >= deadline {
        return Err(ConstellationError::IndexBusy {
            detail: "rollback diagnostic deadline expired before journal completion".into(),
        });
    }
    if reack_current {
        let index = guard.index_dir().map_err(|error| ConstellationError::Io {
            detail: format!("cannot access rooted index for CURRENT acknowledgement: {error}"),
        })?;
        index
            .sync()
            .map_err(|error| ConstellationError::PublicationUncertain {
                detail: format!("rooted CURRENT is visible but its directory sync failed: {error}"),
            })?;
    }
    crate::workspace::lock::finish_rooted_repair_index_admission(repair, guard).map_err(
        |error| ConstellationError::Io {
            detail: format!("cannot finish rollback journal: {error}"),
        },
    )?;
    Ok(RepairReconcileOutcome::RollbackDiagnostic {
        proof: RepairIndexProof {
            transaction_id: transaction_id.to_string(),
            journal_digest: repair.journal_digest().to_string(),
            generation_id: manifest.generation_id.clone(),
            source_set_digest: manifest.source_set_digest.clone(),
            config_digest: manifest.config_digest.clone(),
            table_versions: versions,
        },
        conflicts,
        semantic: SemanticRecoveryState::BlockedByIdentityConflicts,
    })
}

async fn verify_diagnostic_tables(
    tables: &super::lance_tables::ConfinedReadTables,
) -> Result<(), ConstellationError> {
    use arrow_array::{Array, StringArray};
    for (role, table) in [
        ("artifacts", &tables.artifacts),
        ("sections", &tables.sections),
    ] {
        for batch in table.query_batches().await? {
            let vector = batch.column_by_name("embedding").ok_or_else(|| {
                ConstellationError::IndexGenerationUnavailable {
                    detail: format!("diagnostic {role} is missing embedding column"),
                }
            })?;
            let profile = batch.column_by_name("profile_id").ok_or_else(|| {
                ConstellationError::IndexGenerationUnavailable {
                    detail: format!("diagnostic {role} is missing profile column"),
                }
            })?;
            let state = batch
                .column_by_name("semantic_state")
                .and_then(|array| array.as_any().downcast_ref::<StringArray>())
                .ok_or_else(|| ConstellationError::IndexGenerationUnavailable {
                    detail: format!("diagnostic {role} is missing semantic state"),
                })?;
            let retry_after = batch.column_by_name("retry_after").ok_or_else(|| {
                ConstellationError::IndexGenerationUnavailable {
                    detail: format!("diagnostic {role} is missing retry column"),
                }
            })?;
            for row in 0..batch.num_rows() {
                if !vector.is_null(row)
                    || !profile.is_null(row)
                    || !retry_after.is_null(row)
                    || state.is_null(row)
                    || state.value(row) != "unavailable"
                {
                    return Err(ConstellationError::IndexGenerationUnavailable {
                        detail: format!("diagnostic {role} retains a served semantic vector"),
                    });
                }
            }
        }
    }
    Ok(())
}

async fn verify_and_finish_repair(
    transaction_id: &str,
    publisher: &super::publisher::RootedIndexPublisher,
    repair: &crate::workspace::lock::RootedRepairIndexAdmission<'_>,
    profile_id: Option<&str>,
    deadline: std::time::Instant,
) -> Result<RepairIndexProof, ConstellationError> {
    use arrow_array::{Array, FixedSizeListArray, Float32Array, StringArray};
    let guard = rooted_workspace_guard(publisher, Some(repair), deadline).await?;
    let (descriptor, manifest) =
        publisher
            .current()?
            .ok_or_else(|| ConstellationError::IndexGenerationUnavailable {
                detail: "repair has no published generation".into(),
            })?;
    let manifest = Arc::new(manifest);
    if descriptor.profile_id.as_deref() != profile_id || !manifest.pending_jobs.is_empty() {
        return Err(ConstellationError::IndexGenerationUnavailable {
            detail: "repair semantic profile or durable backlog is not settled".to_string(),
        });
    }
    let marker = active_rooted_marker(publisher, &descriptor)?;
    let tables = publisher.open_tables(&guard, &marker).await?;
    let mut budget = super::capture::CaptureBudget::until(deadline);
    let captured = capture_rooted_for_index(
        publisher,
        &guard,
        &marker,
        Some(Arc::clone(&manifest)),
        CaptureLimits::default(),
        &mut budget,
    )
    .await?;
    let capture_paused_at = std::time::Instant::now();
    if !captured.is_complete()
        || captured.source_set_digest != descriptor.source_set_digest
        || captured.config_digest != descriptor.config_digest
    {
        return Err(ConstellationError::SourceUnavailable {
            detail: "repair final capture differs from the published generation".to_string(),
        });
    }
    verify_rooted_staging(
        publisher,
        &guard,
        &marker,
        manifest.table_versions,
        &captured,
        deadline,
    )
    .await?;
    if manifest
        .vector_repair_v1
        .as_ref()
        .is_some_and(|record| record.state != super::manifest::VectorRepairState::Completed)
    {
        return Err(ConstellationError::IndexBusy {
            detail: "vector repair cohort remains unresolved".into(),
        });
    }
    let heads = tables.head_versions().await?;
    if heads.artifacts != descriptor.effective_artifacts_version(&manifest)?
        || heads.relations != descriptor.effective_relations_version(&manifest)?
        || heads.sections != descriptor.effective_sections_version(&manifest)?
    {
        return Err(ConstellationError::IndexGenerationUnavailable {
            detail: "repair semantic scan is not at the published table versions".to_string(),
        });
    }
    if let Some(profile) = profile_id {
        let mut report = tables.artifacts_eligibility(&captured, profile).await?;
        report.merge_unique(&tables.sections_eligibility(&captured, profile).await?)?;
        let expected: std::collections::BTreeSet<&str> = captured
            .entries
            .iter()
            .map(|entry| entry.canonical_key.as_str())
            .chain(
                captured
                    .sections
                    .iter()
                    .map(|section| section.canonical_key.as_str()),
            )
            .collect();
        let current: std::collections::BTreeSet<&str> = report.current_keys().into_iter().collect();
        if current != expected
            || !report.eligible_keys().is_empty()
            || !report.cannot_judge().is_empty()
        {
            return Err(ConstellationError::IndexGenerationUnavailable {
                detail: "repair semantic bindings are incomplete or not current".to_string(),
            });
        }
    }
    let pins = open_rooted_pins(
        publisher,
        &guard,
        &marker,
        manifest.table_versions,
        deadline,
    )
    .await?;
    for (role, reader) in [("artifacts", &pins.artifacts), ("sections", &pins.sections)] {
        for batch in reader.query_batches().await? {
            let vectors = batch
                .column_by_name("embedding")
                .and_then(|array| array.as_any().downcast_ref::<FixedSizeListArray>())
                .ok_or_else(|| ConstellationError::IndexGenerationUnavailable {
                    detail: format!("{role} has no valid embedding column"),
                })?;
            let states = batch
                .column_by_name("semantic_state")
                .and_then(|array| array.as_any().downcast_ref::<StringArray>())
                .ok_or_else(|| ConstellationError::IndexGenerationUnavailable {
                    detail: format!("{role} has no semantic state column"),
                })?;
            for row in 0..batch.num_rows() {
                let valid = match profile_id {
                    Some(_) => {
                        !vectors.is_null(row)
                            && !states.is_null(row)
                            && states.value(row) == "ready"
                    }
                    None => {
                        vectors.is_null(row)
                            && (states.is_null(row) || states.value(row) != "ready")
                    }
                };
                if !valid {
                    return Err(ConstellationError::IndexGenerationUnavailable {
                        detail: format!("{role} contains an unsettled semantic row"),
                    });
                }
                if profile_id.is_some() {
                    let values = vectors.value(row);
                    let values =
                        values
                            .as_any()
                            .downcast_ref::<Float32Array>()
                            .ok_or_else(|| ConstellationError::IndexGenerationUnavailable {
                                detail: format!("{role} has an invalid embedding value type"),
                            })?;
                    if values.len() != super::lance_tables::EMBEDDING_DIM as usize
                        || values
                            .iter()
                            .any(|value| value.is_none_or(|value| !value.is_finite()))
                    {
                        return Err(ConstellationError::IndexGenerationUnavailable {
                            detail: format!("{role} contains an invalid embedding"),
                        });
                    }
                }
            }
        }
    }
    budget.resume_after_non_capture(capture_paused_at, deadline);
    let recheck = capture_rooted_for_index(
        publisher,
        &guard,
        &marker,
        Some(Arc::clone(&manifest)),
        CaptureLimits::default(),
        &mut budget,
    )
    .await?;
    require_same_capture(&captured, &recheck)?;
    if std::time::Instant::now() >= deadline {
        return Err(ConstellationError::IndexBusy {
            detail: "repair deadline expired before journal completion".to_string(),
        });
    }
    crate::workspace::lock::finish_rooted_repair_index_admission(repair, &guard).map_err(
        |error| ConstellationError::Io {
            detail: format!("cannot finish repair journal: {error}"),
        },
    )?;
    Ok(RepairIndexProof {
        transaction_id: transaction_id.to_string(),
        journal_digest: repair.journal_digest().to_string(),
        generation_id: descriptor.generation_id.clone(),
        source_set_digest: descriptor.source_set_digest.clone(),
        config_digest: descriptor.config_digest.clone(),
        table_versions: manifest.table_versions,
    })
}

fn pending_parent_key(input_key: &str) -> &str {
    super::jobs::section_parent_key(input_key).unwrap_or(input_key)
}

fn pending_job<'a>(
    pending_jobs: &'a BTreeMap<String, PendingArtifactJobs>,
    input_key: &str,
) -> Option<&'a super::jobs::EmbeddingJob> {
    pending_jobs
        .get(pending_parent_key(input_key))?
        .inputs
        .get(input_key)
}

fn insert_pending_job(
    pending_jobs: &mut BTreeMap<String, PendingArtifactJobs>,
    job: super::jobs::EmbeddingJob,
) {
    let input_key = job.canonical_key.clone();
    let parent_key = pending_parent_key(&input_key).to_string();
    pending_jobs
        .entry(parent_key)
        .or_default()
        .inputs
        .insert(input_key, job);
}

fn remove_pending_job(
    pending_jobs: &mut BTreeMap<String, PendingArtifactJobs>,
    input_key: &str,
) -> Option<super::jobs::EmbeddingJob> {
    let parent_key = pending_parent_key(input_key);
    let (job, group_is_empty) = {
        let group = pending_jobs.get_mut(parent_key)?;
        let job = group.inputs.remove(input_key)?;
        (job, group.inputs.is_empty())
    };
    if group_is_empty {
        pending_jobs.remove(parent_key);
    }
    Some(job)
}

/// A generation id for an admission, distinct from every other one.
///
/// `generation_id_for` alone would collide: two admissions inside the same
/// millisecond would mint the same id, and the second `write_generation_manifest`
/// would refuse an immutable generation it had already written. The digest
/// binds the id to what this admission is *about*.
///
/// The timestamp alone is **not** enough, and its millisecond resolution is
/// the reason: two passes under the same profile can share one, and each of
/// them moves the pending set, so the second would collide with the first's
/// freshly written generation and fail the whole pass with
/// `index_protocol_mismatch`. `pending_set` is the pending map the pass starts
/// from — the work this one is about to replace — so two passes that describe
/// the same work are the same generation by construction, and two that
/// describe different work cannot collide even inside one millisecond. Under
/// the index owner the second pass necessarily reads the first pass's
/// published pending set, so the second term is what makes the pair distinct.
fn admission_generation_id(
    evaluated_at: &str,
    profile_id: &str,
    pending_set: &BTreeMap<String, PendingArtifactJobs>,
) -> String {
    let mut digest = super::DigestBuilder::new(ADMISSION_GENERATION_DOMAIN);
    digest
        .field(evaluated_at.as_bytes())
        .field(profile_id.as_bytes());
    // Both map levels are sorted. Explicit group/input boundaries and every
    // child binding field keep the digest sensitive to exact job membership,
    // incarnation, retries, and sibling placement.
    for (parent_key, group) in pending_set {
        digest
            .field(parent_key.as_bytes())
            .field(&(group.inputs.len() as u64).to_be_bytes());
        for (input_key, job) in &group.inputs {
            digest
                .field(input_key.as_bytes())
                .field(&job.index_epoch.to_be_bytes())
                .field(job.checkout_id.as_bytes())
                .field(job.canonical_key.as_bytes())
                .field(&job.incarnation.to_be_bytes())
                .field(&job.row_revision.to_be_bytes())
                .field(job.source_digest.as_bytes())
                .field(job.input_digest.as_bytes())
                .field(job.profile_id.as_bytes())
                .field(job.captured_input_ref.as_bytes())
                .field(&job.attempt.to_be_bytes())
                .field(job.retry_after.as_deref().unwrap_or("").as_bytes());
        }
    }
    format!(
        "{}-adm-{}",
        super::publisher::generation_id_for(evaluated_at),
        digest.finish_hex()
    )
}

/// Domain separator for [`admission_generation_id`]. Versioned, so a change to
/// what goes into an admission id cannot silently collide with an older one.
const ADMISSION_GENERATION_DOMAIN: &str = "forgeplan.constellation.admission-generation.v3";

/// The binding and the exact input text for one eligible captured key.
///
/// `None` when the key is not in the capture, or when the section's parent is
/// absent — the two states in which no binding can be built and nothing may
/// be published. Returning `None` rather than an error keeps a single
/// unreadable row from aborting an otherwise sound admission; the row stays
/// eligible and is reported again next pass.
fn admitted_binding_and_input(
    captured: &CapturedSourceView,
    key: &str,
    profile_id: &str,
    body_prefix_chars: usize,
) -> Option<(super::jobs::Binding, String)> {
    if let Some(artifact) = captured.artifact(key) {
        let binding = super::publisher::binding_for(
            captured
                .entries
                .iter()
                .find(|entry| entry.canonical_key == key)?,
            profile_id,
        )
        .ok()?;
        // The **artifact** prefix budget — still a separate additional
        // channel, and deliberately not the section layout's business.
        let text =
            super::jobs::embedding_input_text(&artifact.title, &artifact.body, body_prefix_chars);
        return (super::sha256_hex(text.as_bytes()) == binding.input_digest)
            .then_some((binding, text));
    }
    let section = captured.section(key)?;
    let parent = captured
        .entries
        .iter()
        .find(|entry| entry.canonical_key == section.parent_key)?;
    let binding = super::publisher::binding_for_section(section, parent, profile_id).ok()?;
    // **No** prefix argument. The window was already cut in tokens by this
    // capture's layout, and the shared builder is the only thing allowed to
    // assemble it — a second, independent character budget here is exactly the
    // coupling this removes.
    let text = captured.section_input(section).ok()?;
    (super::sha256_hex(text.as_bytes()) == binding.input_digest).then_some((binding, text))
}

/// The manifest admission publishes: same generation identity and source set,
/// new table versions, new pending set.
///
/// Kept as a separate function so "what admission changes about a manifest"
/// is one readable expression rather than a field assignment buried in a
/// write path.
fn next_manifest_with_pending(
    published: &GenerationManifest,
    admission_generation: &str,
    pending_jobs: BTreeMap<String, PendingArtifactJobs>,
    table_versions: super::manifest::TableVersions,
) -> GenerationManifest {
    let mut next = published.clone();
    next.generation_id = admission_generation.to_string();
    next.table_versions = table_versions;
    next.pending_jobs = pending_jobs;
    next
}

/// Completion: write back vectors computed from a [`super::jobs::PreparedEmbeddingBatch`].
///
/// Reacquires the owner, re-reads `CURRENT` and the manifest, and refuses to
/// write anything unless the batch is still the one this index is serving.
/// Then every result is matched **exactly** against the job it was computed
/// for, and the conditional update runs under the row's own stored binding.
///
/// # What is re-checked, and what each check prevents
///
/// | Check | Prevents |
/// |---|---|
/// | `CURRENT.config_digest == prepared.config_digest` | vectors computed under a config the index no longer serves |
/// | `CURRENT.profile_id` is this batch's space (see [`fence_served_profile`]) | a late completion reverting an [`adopt_embedding_profile`] migration — its rows, jobs and config digest all still pass the checks below, because adoption deliberately touches none of them |
/// | the job is byte-identical to the one in `pending_jobs` | a late A landing after a B admission re-pointed the same key — reported stale, the rest of the batch still lands |
/// | the capture still describes the key with this binding | a delete/recreate between admission and completion |
/// | `Binding::predicate` at the row | any of the above, atomically, at write time |
///
/// The generation id is deliberately **not** a check. An unrelated reconcile
/// between admission and completion republishes the manifest carrying the
/// pending set forward; refusing on the id alone would turn ordinary
/// background maintenance into a lost batch. The pending job is the gate.
///
/// The capture re-read is for **verification only**. No binding is ever built
/// from it: the binding that guards the write comes from the job, which came
/// from admission. A result whose row moved is reported `stale` with zero
/// rows updated — it is not rebindded onto whatever the row is now.
///
/// # Unknown and duplicate keys
///
/// Both are refused **before the first write**, not partway through: a batch
/// that names a key this admission never admitted, or names one twice, is a
/// caller bug, and writing the half of it that happens to match would make a
/// bug look like progress.
///
/// # Superseded results are stale, not fatal
///
/// A result whose job is no longer the pending one is reported in `stale` and
/// the rest of the batch completes. Its key's pending job belongs to the
/// admission that replaced it, so it is left in place rather than retired.
///
/// # Errors
///
/// [`ConstellationError::Io`] for a malformed result batch;
/// [`ConstellationError::IndexBusy`] on a shutdown or expired deadline;
/// [`ConstellationError::ModelUnavailable`] for a wrong-dimension or
/// non-finite vector.
///
/// Not feature-gated, for the same reason as [`prepare_embedding_batch`]: the
/// vectors arrive already computed, so no model is involved on this side of
/// the fence at all.
pub async fn complete_embedding_batch(
    capability: &MaintainCapability,
    prepared: &super::jobs::PreparedEmbeddingBatch,
    results: &[super::jobs::ComputedEmbedding],
    deadline: std::time::Instant,
) -> Result<EmbeddingBatchOutcome, ConstellationError> {
    accepted_results(prepared, results)?;
    let publisher = super::publisher::RootedIndexPublisher::acquire(
        capability.opened_root()?,
        capability.workspace(),
        maintenance_budget(deadline)?,
    )?;
    if results.is_empty() {
        return complete_embedding_batch_owned(prepared, results, deadline, &publisher, None).await;
    }
    let mut aggregate = EmbeddingBatchOutcome {
        profile_id: prepared.profile.profile_id(),
        eligible_keys: Vec::new(),
        published: Vec::new(),
        stale: Vec::new(),
        cannot_judge: Vec::new(),
    };
    for result in results {
        let outcome = complete_embedding_batch_owned(
            prepared,
            std::slice::from_ref(result),
            deadline,
            &publisher,
            None,
        )
        .await?;
        aggregate.eligible_keys = outcome.eligible_keys;
        aggregate.published.extend(outcome.published);
        aggregate.stale.extend(outcome.stale);
        aggregate.cannot_judge = outcome.cannot_judge;
    }
    Ok(aggregate)
}

async fn complete_embedding_batch_owned(
    prepared: &super::jobs::PreparedEmbeddingBatch,
    results: &[super::jobs::ComputedEmbedding],
    deadline: std::time::Instant,
    publisher: &super::publisher::RootedIndexPublisher,
    repair: Option<&crate::workspace::lock::RootedRepairIndexAdmission<'_>>,
) -> Result<EmbeddingBatchOutcome, ConstellationError> {
    use super::publisher::publish_embeddings;

    if !is_admitting() {
        return Err(ConstellationError::IndexBusy {
            detail: "this process is shutting down and admits no new maintenance".to_string(),
        });
    }
    if std::time::Instant::now() >= deadline {
        return Err(ConstellationError::IndexBusy {
            detail: "the completion deadline had already expired; nothing was written".to_string(),
        });
    }

    // Every check that needs no I/O happens first, so a malformed call never
    // reaches the owner at all.
    let accepted = accepted_results(prepared, results)?;

    let profile_id = prepared.profile.profile_id();

    let (descriptor, published) =
        publisher
            .current()?
            .ok_or_else(|| ConstellationError::IndexGenerationUnavailable {
                detail: "no generation exists for completion".into(),
            })?;
    let published = Arc::new(published);
    published.require_addressable()?;

    if descriptor.config_digest != prepared.config_digest {
        return Err(ConstellationError::ProfileIncompatible {
            detail: format!(
                "this batch was admitted against config digest `{}` but the index now serves \
                 `{}`",
                prepared.config_digest, descriptor.config_digest
            ),
        });
    }

    // The served space is a fence, checked under the same owner and before the
    // first write. Everything below it — the pending-job gate, the binding
    // comparison, the row guard — passes for a batch admitted under a space
    // that has since been explicitly replaced, because the rows and the
    // pending jobs were left exactly as that batch left them. Refusing here is
    // what stops a late completion from reverting the migration.
    fence_served_profile(&descriptor, &profile_id, "this completion")?;

    // The generation itself is **not** the gate. An unrelated reconcile
    // between admission and completion republishes the manifest — carrying the
    // pending set forward — and refusing on that alone would turn ordinary
    // background maintenance into a lost batch. The gate is the pending job:
    // a result whose job is not in the current pending set, or is not
    // *identical* to the one there, was computed for a superseded admission,
    // and applying it would migrate a row a newer admission has re-pointed.
    //
    // Superseded is **stale, not fatal**. A mixed batch — three live results
    // and one from an admission that a profile migration replaced — is the
    // normal outcome of a queue that shares a workspace with a reconcile, and
    // aborting it would discard the three live vectors to protect the fourth.
    // The stale result's own pending job belongs to whoever superseded it, so
    // it is reported and left in place: retiring it would retire work this
    // batch never did.
    let mut superseded_keys: Vec<String> = Vec::new();
    let mut admitted: Vec<&super::jobs::ComputedEmbedding> = Vec::with_capacity(accepted.len());
    for result in accepted {
        if repair_member_pending(&published, &result.job.canonical_key) {
            superseded_keys.push(result.job.canonical_key.clone());
            continue;
        }
        match pending_job(&published.pending_jobs, &result.job.canonical_key) {
            Some(current) if current == &result.job => admitted.push(result),
            // Either a different job is pending for this key, or none is: both
            // mean this result was computed for work this index no longer has
            // outstanding.
            Some(_) | None => superseded_keys.push(result.job.canonical_key.clone()),
        }
    }

    let marker = active_rooted_marker(publisher, &descriptor)?;
    let guard = rooted_workspace_guard(publisher, repair, deadline).await?;
    let tables = publisher.open_tables(&guard, &marker).await?;
    let baseline = published_baseline(&descriptor, &published)?;
    drop(guard);
    restore_diverged_heads(&tables, &baseline, publisher, repair, deadline).await?;

    // The same baseline admission used, for the same reason: the check below
    // compares this capture's binding against the job's, and the guarded
    // update compares the job's against the row's. Three views of one
    // identity only agree if all three were derived from the same published
    // state — so a row whose source moved is reported `stale` rather than
    // being misjudged as unchanged.
    let guard = rooted_workspace_guard(publisher, repair, deadline).await?;
    let mut budget = CaptureBudget::until(deadline);
    let captured = capture_rooted_for_index(
        publisher,
        &guard,
        &marker,
        Some(Arc::clone(&published)),
        CaptureLimits::default(),
        &mut budget,
    )
    .await?;
    validate_captured_profile(&captured, &prepared.profile)?;
    if !captured.is_complete() {
        return Err(ConstellationError::SourceUnavailable {
            detail: "completion requires a complete canonical census".into(),
        });
    }
    let capture_paused_at = std::time::Instant::now();
    drop(guard);
    if captured.source_set_digest != published.source_set_digest
        || captured.config_digest != published.config_digest
    {
        // A moved source is not a publication basis. Report only genuinely
        // stale results, leave every durable token intact, and let the normal
        // reconcile install the new census before unchanged work is retried.
        let mut report = tables.artifacts_eligibility(&captured, &profile_id).await?;
        report.merge_unique(&tables.sections_eligibility(&captured, &profile_id).await?)?;
        let mut stale = superseded_keys;
        stale.extend(
            admitted
                .iter()
                .filter(|result| {
                    admitted_binding_and_input(
                        &captured,
                        &result.job.canonical_key,
                        &profile_id,
                        captured.body_prefix_chars,
                    )
                    .is_none_or(|(binding, _)| binding != result.binding())
                })
                .map(|result| result.job.canonical_key.clone()),
        );
        return Ok(EmbeddingBatchOutcome {
            profile_id,
            eligible_keys: report
                .eligible_keys()
                .into_iter()
                .map(str::to_owned)
                .collect(),
            published: Vec::new(),
            stale,
            cannot_judge: report
                .cannot_judge()
                .into_iter()
                .map(|(key, reason)| (key.to_owned(), reason.to_owned()))
                .collect(),
        });
    }

    let body_prefix_chars = captured.body_prefix_chars;

    // Verification only: does the live capture still describe each key with
    // the binding the result carries? No binding is built from it, and a
    // mismatch is reported as `stale` rather than silently dropped — "the row
    // moved" is the answer to "why did my vector not land", and dropping it
    // would leave the caller guessing.
    let mut moved: Vec<String> = Vec::new();
    let mut cannot_judge: Vec<(String, String)> = Vec::new();
    let mut live: Vec<&super::jobs::ComputedEmbedding> = Vec::with_capacity(admitted.len());
    for result in &admitted {
        let key = result.job.canonical_key.as_str();
        let Some((binding, _)) =
            admitted_binding_and_input(&captured, key, &profile_id, body_prefix_chars)
        else {
            cannot_judge.push((
                key.to_string(),
                "the key is no longer in the capture, so its binding cannot be confirmed"
                    .to_string(),
            ));
            continue;
        };
        if binding != result.binding() {
            // The row now describes different bytes than the vector was
            // computed from. Reported stale, never rebound — and the row
            // guard would refuse the write even if it were submitted.
            moved.push(key.to_string());
            continue;
        }
        live.push(*result);
    }

    // One lock for the whole conditional publish, held across exactly the
    // writes that must not interleave with a workspace mutation.
    let mut publishes = Vec::with_capacity(live.len());
    for result in &live {
        let guard = rooted_workspace_guard(publisher, repair, deadline).await?;
        publishes.extend(publish_embeddings(&tables, std::slice::from_ref(*result)).await?);
        drop(guard);
    }

    let mut published_keys = Vec::new();
    // A row the guard refused and a row the capture check found moved are the
    // same fact seen two ways — "the state this vector was computed for no
    // longer exists" — and both are reported as stale.
    //
    // Kept apart from `superseded_keys`: these jobs *are* this batch's and are
    // spent, so they are retired below. A superseded key's pending job belongs
    // to whoever superseded it and must survive untouched.
    let mut spent_keys: Vec<String> = moved;
    for outcome in &publishes {
        if outcome.published() {
            published_keys.push(outcome.binding.canonical_key.clone());
        } else {
            spent_keys.push(outcome.binding.canonical_key.clone());
        }
    }

    // Coverage as the index holds it, not as the batch hoped: a report read
    // under this same owner, after the writes.
    let mut after = tables.artifacts_eligibility(&captured, &profile_id).await?;
    after.merge_unique(&tables.sections_eligibility(&captured, &profile_id).await?)?;
    for (key, reason) in &cannot_judge {
        after.record(
            key.clone(),
            super::jobs::Eligibility::CannotJudge {
                reason: reason.clone(),
            },
        );
    }
    let cannot_judge = after
        .cannot_judge()
        .into_iter()
        .map(|(key, reason)| (key.to_string(), reason.to_string()))
        .collect();

    // Retire every job this pass accounted for — published, refused by the row
    // guard, or dropped because the row had already moved. All three are
    // *spent*: the work was attempted against a state that no longer exists.
    // Leaving any of them pending would make the next admission believe the
    // work is still outstanding, and a crash-to-restart would re-run it
    // forever.
    //
    // A **superseded** result is not in this set. Its pending job names a
    // different admission's binding and belongs to whoever replaced it —
    // retiring it here would delete a live admission's outstanding work.
    let mut remaining = published.pending_jobs.clone();
    for outcome in &publishes {
        remove_pending_job(&mut remaining, &outcome.binding.canonical_key);
    }
    for key in &spent_keys {
        remove_pending_job(&mut remaining, key);
    }
    if remaining != published.pending_jobs
        || tables.head_versions().await? != published.table_versions
    {
        let next = next_manifest_with_pending(
            &published,
            // A **new** immutable generation, not the one this pass read:
            // `write_generation_manifest` refuses to rewrite a generation that
            // exists, and the pending set genuinely moved.
            &admission_generation_id(
                &super::publisher::now(),
                &profile_id,
                &published.pending_jobs,
            ),
            remaining,
            tables.head_versions().await?,
        );
        // One lock for the switch, released before the republish below, which
        // takes its own. Never two at once: the lock is not reentrant.
        let guard = rooted_workspace_guard(publisher, repair, deadline).await?;
        budget.resume_after_non_capture(capture_paused_at, deadline);
        let recheck = capture_rooted_for_index(
            publisher,
            &guard,
            &marker,
            Some(Arc::clone(&published)),
            CaptureLimits::default(),
            &mut budget,
        )
        .await?;
        require_same_capture(&captured, &recheck)?;
        verify_rooted_staging(
            publisher,
            &guard,
            &marker,
            next.table_versions,
            &captured,
            deadline,
        )
        .await?;
        maintenance_budget(deadline)?;
        // The fence above already established that the served space *is*
        // `profile_id` (or that none is claimed yet), so passing it here can
        // only carry the served space forward or make the first claim. The
        // publisher is still held, so no other pass moved the pointer since
        // the fence read it.
        publisher.publish(
            &guard,
            &next,
            descriptor.profile_id.as_deref().or(Some(&profile_id)),
        )?;
        drop(guard);
    }

    drop(tables);

    // Stale is one list, because the caller asks one question: which of my
    // vectors did not land. Supersession is one of three reasons, and they are
    // not distinguished in the type — `cannot_judge` is where "why" is
    // answered per key, and a superseded key is a *reported* outcome of this
    // batch, not a row the index could not judge.
    let mut stale_keys = spent_keys;
    stale_keys.extend(superseded_keys);

    Ok(EmbeddingBatchOutcome {
        profile_id,
        eligible_keys: after
            .eligible_keys()
            .into_iter()
            .map(str::to_owned)
            .collect(),
        published: published_keys,
        stale: stale_keys,
        cannot_judge,
    })
}

/// What one recorded model failure did.
///
/// `failed` names the rows this pass actually moved to `failed`; a row whose
/// guard matched nothing is in `skipped` instead, because "the row moved while
/// the model was failing" and "this key failed" are different facts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddingFailureOutcome {
    pub profile_id: String,
    /// Keys durably marked `failed`, with the attempt they are now at.
    pub failed: Vec<String>,
    /// Keys whose row no longer matched the job, so nothing was written.
    pub skipped: Vec<String>,
    /// The instant every failed key may be attempted again, when any failed.
    pub retry_after: Option<String>,
}

/// Record that a model's attempt at this batch's inputs failed.
///
/// The third leg of the fence, and the one that makes a failing model
/// **visible** instead of invisible. Before it, a worker that died left every
/// admitted row `pending` with `attempt: 0`: the next admission handed the same
/// inputs straight back, the next attempt burned the same inference, and a
/// permanently broken model produced an endless queue that looked like work.
///
/// What this writes:
///
/// * `semantic_state = 'failed'` and `retry_after` on each row, under the
///   **job's own** binding guard — so a row that moved is left alone;
/// * `attempt` advanced on the pending job, which is the only durable count of
///   how many times a key has been tried;
/// * `diagnostics` on the artifacts row, so "this row failed" is answerable
///   from the index rather than from a log nobody kept;
/// * a new manifest carrying the advanced jobs — **still pending**. A failure
///   is not a retirement: the key keeps its place in the durable work list and
///   comes back after its delay.
///
/// Nothing here ever marks a row `ready` or touches `embedding`. A failed
/// recompute leaves any previous vector in place, hidden behind `failed`,
/// which is exactly the state [`super::jobs::SemanticState`] documents.
///
/// # No busy loop
///
/// [`prepare_embedding_batch`] skips a key whose pending job is still inside
/// its retry delay, so a drain that records a failure does not immediately
/// re-admit the same inputs and spin. The delay doubles per attempt and is
/// capped, so a key that keeps failing still converges rather than being
/// parked forever.
///
/// # Errors
///
/// [`ConstellationError::Io`] for a job this batch never prepared — a caller
/// bug, refused before the first write;
/// [`ConstellationError::IndexBusy`] on a shutdown or expired deadline;
/// [`ConstellationError::ProfileIncompatible`] when the index no longer serves
/// this batch's config digest or its embedding space. Both fences are
/// checked under the owner before the first write, exactly as in
/// [`complete_embedding_batch`]: a failure record is a write like any other,
/// and without them a late one from a replaced space would move rows to
/// `failed` under an input digest the index no longer serves and republish
/// `CURRENT` onto the retired space.
///
/// Not feature-gated, exactly like admission and completion: no model is
/// involved here, only the record that one failed.
pub async fn fail_embedding_batch(
    capability: &MaintainCapability,
    prepared: &super::jobs::PreparedEmbeddingBatch,
    failed_jobs: &[super::jobs::EmbeddingJob],
    detail: &str,
    deadline: std::time::Instant,
) -> Result<EmbeddingFailureOutcome, ConstellationError> {
    accepted_results(prepared, &[])?;
    let mut seen = std::collections::BTreeSet::new();
    for job in failed_jobs {
        if !prepared.accepts(&job.canonical_key, job) || !seen.insert(job.canonical_key.as_str()) {
            return Err(ConstellationError::Io {
                detail: "failure batch contains a duplicate or unprepared exact job".into(),
            });
        }
    }
    let publisher = super::publisher::RootedIndexPublisher::acquire(
        capability.opened_root()?,
        capability.workspace(),
        maintenance_budget(deadline)?,
    )?;
    fail_embedding_batch_owned(prepared, failed_jobs, detail, deadline, &publisher, None).await
}

async fn fail_embedding_batch_owned(
    prepared: &super::jobs::PreparedEmbeddingBatch,
    failed_jobs: &[super::jobs::EmbeddingJob],
    detail: &str,
    deadline: std::time::Instant,
    publisher: &super::publisher::RootedIndexPublisher,
    repair: Option<&crate::workspace::lock::RootedRepairIndexAdmission<'_>>,
) -> Result<EmbeddingFailureOutcome, ConstellationError> {
    if !is_admitting() {
        return Err(ConstellationError::IndexBusy {
            detail: "this process is shutting down and admits no new maintenance".to_string(),
        });
    }
    if std::time::Instant::now() >= deadline {
        return Err(ConstellationError::IndexBusy {
            detail: "the failure record's deadline had already expired; nothing was written"
                .to_string(),
        });
    }

    // Refused before the owner is taken: a job this batch never issued is a
    // caller bug, and half-applying it is worse than refusing it.
    for job in failed_jobs {
        if !prepared.accepts(&job.canonical_key, job) {
            return Err(ConstellationError::Io {
                detail: format!(
                    "refusing the failure record: `{}` is not a job this admission issued",
                    job.canonical_key
                ),
            });
        }
    }
    if failed_jobs.is_empty() {
        return Ok(EmbeddingFailureOutcome {
            profile_id: prepared.profile.profile_id(),
            failed: Vec::new(),
            skipped: Vec::new(),
            retry_after: None,
        });
    }

    let profile_id = prepared.profile.profile_id();

    // Owner first, then CURRENT — the same order as admission. A failure
    // record written against a generation another process has already
    // replaced would mark rows the new generation does not own.
    let (descriptor, published) =
        publisher
            .current()?
            .ok_or_else(|| ConstellationError::IndexGenerationUnavailable {
                detail: "no generation exists for failure recording".into(),
            })?;
    let published = Arc::new(published);
    published.require_addressable()?;

    // The same two fences completion applies, for the same reason. A failure
    // record is a write like any other: it moves rows to `failed`, advances
    // the durable attempt, and republishes a manifest — and without the config
    // check it would reset a backoff against an input digest the index no
    // longer serves, and without the space fence it would land a profile-A
    // record on rows an operator has already migrated to B and then republish
    // `CURRENT` onto A, reverting the migration the same way a late completion
    // does.
    if descriptor.config_digest != prepared.config_digest {
        return Err(ConstellationError::ProfileIncompatible {
            detail: format!(
                "this failure record was admitted against config digest `{}` but the index now \
                 serves `{}`",
                prepared.config_digest, descriptor.config_digest
            ),
        });
    }
    fence_served_profile(&descriptor, &profile_id, "this failure record")?;

    let baseline = published_baseline(&descriptor, &published)?;
    let marker = active_rooted_marker(publisher, &descriptor)?;
    let guard = rooted_workspace_guard(publisher, repair, deadline).await?;
    let tables = publisher.open_tables(&guard, &marker).await?;
    drop(guard);
    restore_diverged_heads(&tables, &baseline, publisher, repair, deadline).await?;
    let guard = rooted_workspace_guard(publisher, repair, deadline).await?;
    let mut budget = super::capture::CaptureBudget::until(deadline);
    let captured = capture_rooted_for_index(
        publisher,
        &guard,
        &marker,
        Some(Arc::clone(&published)),
        CaptureLimits::default(),
        &mut budget,
    )
    .await?;
    validate_captured_profile(&captured, &prepared.profile)?;
    if !captured.is_complete() {
        return Err(ConstellationError::SourceUnavailable {
            detail: "failure recording requires a complete census".into(),
        });
    }
    let capture_paused_at = std::time::Instant::now();
    drop(guard);

    let now = chrono::Utc::now();
    let mut remaining = published.pending_jobs.clone();
    let mut failed: Vec<String> = Vec::with_capacity(failed_jobs.len());
    let mut skipped: Vec<String> = Vec::new();
    let mut retry_after: Option<String> = None;

    for job in failed_jobs {
        if repair_member_pending(&published, &job.canonical_key)
            || admitted_binding_and_input(
                &captured,
                &job.canonical_key,
                &profile_id,
                captured.body_prefix_chars,
            )
            .is_none_or(|(binding, _)| binding != job.binding())
        {
            skipped.push(job.canonical_key.clone());
            continue;
        }
        let Some(current) = pending_job(&remaining, &job.canonical_key) else {
            // The key was retired between admission and this record. There is
            // nothing outstanding for it, so there is nothing to fail.
            skipped.push(job.canonical_key.clone());
            continue;
        };
        if current != job {
            // A newer admission owns this row now; its attempt history and its
            // pending job are that admission's, not this one's.
            skipped.push(job.canonical_key.clone());
            continue;
        }
        let until = super::jobs::retry_after_at(job.attempt, now);
        let binding = job.binding();

        let guard = rooted_workspace_guard(publisher, repair, deadline).await?;
        let outcome = match job.row_role() {
            super::jobs::EmbeddingRowRole::Artifact => {
                tables
                    .fail_embedding_into_artifacts(&binding, &until, detail)
                    .await?
            }
            super::jobs::EmbeddingRowRole::Section => {
                tables
                    .fail_embedding_into_sections(&binding, &until)
                    .await?
            }
        };
        drop(guard);

        if outcome.rows_updated == 0 {
            skipped.push(job.canonical_key.clone());
            continue;
        }
        insert_pending_job(&mut remaining, job.failed_at(until.clone())?);
        retry_after = Some(until);
        failed.push(job.canonical_key.clone());
    }

    if remaining != published.pending_jobs {
        let next = next_manifest_with_pending(
            &published,
            &admission_generation_id(
                &super::publisher::now(),
                &profile_id,
                &published.pending_jobs,
            ),
            remaining,
            tables.head_versions().await?,
        );
        let guard = rooted_workspace_guard(publisher, repair, deadline).await?;
        budget.resume_after_non_capture(capture_paused_at, deadline);
        let recheck = capture_rooted_for_index(
            publisher,
            &guard,
            &marker,
            Some(Arc::clone(&published)),
            CaptureLimits::default(),
            &mut budget,
        )
        .await?;
        require_same_capture(&captured, &recheck)?;
        verify_rooted_staging(
            publisher,
            &guard,
            &marker,
            next.table_versions,
            &captured,
            deadline,
        )
        .await?;
        maintenance_budget(deadline)?;
        // Carries the fenced served space forward, or makes the first claim —
        // see the same call in `complete_embedding_batch`.
        publisher.publish(
            &guard,
            &next,
            descriptor.profile_id.as_deref().or(Some(&profile_id)),
        )?;
        drop(guard);
    }

    drop(tables);

    Ok(EmbeddingFailureOutcome {
        profile_id,
        failed,
        skipped,
        retry_after,
    })
}

/// Refuse a batch whose embedding space this index no longer serves.
///
/// The served space is a **fence**, not an output. [`adopt_embedding_profile`]
/// changes only the descriptor's `profile_id`: it writes no row, mints no job
/// and leaves `pending_jobs` alone, so between an adoption and the next
/// admission there is a window in which the manifest still carries profile-A
/// jobs and the rows still store profile A, while `CURRENT` already names B.
/// In that window every other check a late A batch faces still passes — its
/// config digest is unchanged, its jobs are still the pending ones, its rows
/// still match its binding — and the writes would land. Without this fence the
/// pointer then moves back to A, and the operator's migration is silently
/// reverted: `CURRENT` names the space that was just replaced, and a crash in
/// the window loses the migration permanently.
///
/// So a batch is refused outright when `CURRENT` names a space other than the
/// batch's own. `None` is not a mismatch: a generation that never claimed a
/// space admits anything, and a completion is what establishes the claim.
/// Refusing — rather than silently reporting every result stale — is
/// deliberate. This is not one superseded key inside an otherwise live batch,
/// which the pending-job gate handles as `stale` and lands the rest; it is the
/// whole batch computed against weights the operator has replaced, and a
/// caller that kept running would go on to drain again in that same space.
///
/// Called **before** any write and under the owner, so the refusal and the
/// acceptance read the same pointer no other publisher can move between them.
fn fence_served_profile(
    descriptor: &super::manifest::CurrentDescriptor,
    profile_id: &str,
    phase: &str,
) -> Result<(), ConstellationError> {
    match descriptor.profile_id.as_deref() {
        None => Ok(()),
        Some(served) if served == profile_id => Ok(()),
        Some(served) => Err(ConstellationError::ProfileIncompatible {
            detail: format!(
                "{phase} was prepared under embedding space `{profile_id}`, but this index now \
                 serves `{served}`. The prepared batch's inputs were captured under the replaced \
                 profile, so publishing them would move the index back to weights the operator \
                 has migrated away from; re-run the queue under `{served}` instead."
            ),
        }),
    }
}

/// The results of one completion that this batch actually admitted.
///
/// Refuses the whole batch on an unknown key, a duplicate key, or a result
/// whose job is not the exact job admission issued. Returns only the results
/// that passed, so the caller writes nothing at all for a malformed call.
fn accepted_results<'a>(
    prepared: &super::jobs::PreparedEmbeddingBatch,
    results: &'a [super::jobs::ComputedEmbedding],
) -> Result<&'a [super::jobs::ComputedEmbedding], ConstellationError> {
    let profile_id = prepared.profile.profile_id();
    let mut inputs = std::collections::BTreeSet::new();
    for input in &prepared.inputs {
        if !inputs.insert(input.job.canonical_key.as_str())
            || input.job.profile_id != profile_id
            || super::sha256_hex(input.input_text.as_bytes()) != input.job.input_digest
        {
            return Err(ConstellationError::SourceUnavailable {
                detail: "prepared input/profile/job identity is malformed".into(),
            });
        }
    }
    let mut seen = std::collections::BTreeSet::new();
    for result in results {
        if result.vector.len() != prepared.profile.dimensions as usize
            || result.vector.iter().any(|value| !value.is_finite())
        {
            return Err(ConstellationError::ModelUnavailable {
                detail: "computed vector has invalid dimensions or non-finite values".into(),
            });
        }
        let key = result.job.canonical_key.as_str();
        if !prepared.accepts(key, &result.job) {
            return Err(ConstellationError::Io {
                detail: format!(
                    "refusing the completion: `{key}` is not a job this admission issued. A \
                     result may only carry the exact job it was prepared with."
                ),
            });
        }
        if !seen.insert(key.to_string()) {
            return Err(ConstellationError::Io {
                detail: format!(
                    "refusing the completion: two results name `{key}`, and choosing one would \
                     discard the other's vector"
                ),
            });
        }
    }
    Ok(results)
}

/// Drain the embedding queue for one workspace, under one verified profile.
///
/// This is the 0B "queue in serve/watch" runner, and it is now **an
/// orchestrator, not a fused pass**: [`prepare_embedding_batch`] →
/// the inference worker → [`complete_embedding_batch`], repeated until the
/// queue is empty or the deadline expires.
///
/// The split is what keeps the model off the critical section of every lock.
/// Before it, this one function held the OS-wide owner across the inference
/// call; now the owner is held during admission and during completion, and
/// for no time in between. The worker's thread holds no guard of any kind.
///
/// The model is not in core — the worker is injected by the caller, so the
/// core stays model-agnostic and the whole fence/eligibility machinery is
/// testable without weights.
///
/// # `control`: who may stop this drain waiting
///
/// `deadline` bounds how long this function waits; `control` bounds **who
/// else** may end the wait and why. It is checked at the top of every batch
/// and before every poll of the result wait, so a stop or a due control scan
/// ends a drain that a hung native call would otherwise hold for the full soft
/// deadline.
///
/// A give-up is reported as [`ConstellationError::IndexBusy`] and is never a
/// success: the batch is abandoned (so a vector arriving afterwards is
/// discarded rather than attached to a later admission) and the jobs stay
/// durably pending for the next pass. Nothing is recorded `failed`, because
/// nothing failed — a slow model must not spend a retry attempt because the
/// scan came due.
///
/// A storage commit in flight is **not** interrupted: the give-up is only
/// observed between polls and between batches, so a
/// [`complete_embedding_batch`] that has started runs to its end.
#[cfg(feature = "semantic-search")]
pub async fn drain_embedding_queue(
    capability: &MaintainCapability,
    profile: &super::jobs::EmbeddingProfile,
    worker: &mut super::runtime::InferenceWorker,
    deadline: std::time::Instant,
    control: &super::runtime::DrainControl,
) -> Result<EmbeddingQueueOutcome, ConstellationError> {
    use super::runtime::{InferenceJob, Poll, SubmitOutcome};
    #[cfg(test)]
    if !worker.is_injected_test_worker() {
        worker.verify_isolated_binding(profile, deadline)?;
    }
    #[cfg(not(test))]
    worker.verify_isolated_binding(profile, deadline)?;
    let result = async {
        let profile_id = profile.profile_id();
        let before = tables_eligibility_report(capability, &profile_id, deadline).await?;
        let mut embedded = 0;
        let mut stale_completions = 0;
        let mut failed = 0;
        let mut stopped = false;
        loop {
            maintenance_budget(deadline)?;
            if let Some(reason) = control.give_up() {
                return Err(gave_up_error(reason, embedded));
            }
            let prepared = prepare_embedding_batch(capability, profile, deadline).await?;
            if prepared.inputs.is_empty() {
                let (after, generation_id, retry, pending) =
                    rooted_queue_state(capability, &profile_id, deadline).await?;
                if after.eligible_keys().is_empty() && after.cannot_judge().is_empty() && !pending {
                    return Ok(EmbeddingQueueOutcome {
                        generation_id,
                        profile_id,
                        before,
                        embedded,
                        stale_completions,
                        failed,
                        after,
                    });
                }
                if !after.cannot_judge().is_empty() {
                    return Err(ConstellationError::SourceUnavailable {
                        detail: "queue has unjudgeable canonical inputs".into(),
                    });
                }
                let Some(retry) = retry else {
                    return Err(ConstellationError::IndexBusy {
                        detail: "durable queue includes work not admitted by this ordinary drain"
                            .into(),
                    });
                };
                let delay = (retry - chrono::Utc::now()).to_std().unwrap_or_default();
                tokio::time::sleep(
                    delay
                        .min(maintenance_budget(deadline)?)
                        .min(std::time::Duration::from_millis(100)),
                )
                .await;
                continue;
            }
            if stopped {
                worker.restart_isolated(profile, deadline)?;
                stopped = false;
            }
            worker.begin_batch();
            let mut submitted = Vec::new();
            for input in &prepared.inputs {
                if super::sha256_hex(input.input_text.as_bytes()) != input.job.input_digest {
                    return Err(ConstellationError::SourceUnavailable {
                        detail: "inference bytes do not match the exact admitted job".into(),
                    });
                }
                match worker.submit(InferenceJob {
                    job: input.job.clone(),
                    input_text: input.input_text.to_string(),
                }) {
                    SubmitOutcome::Queued => submitted.push(input.job.clone()),
                    SubmitOutcome::QueueFull => break,
                    SubmitOutcome::WorkerStopped => {
                        stopped = true;
                        break;
                    }
                }
            }
            if submitted.is_empty() {
                if stopped {
                    worker.restart_isolated(profile, deadline)?;
                    stopped = false;
                    continue;
                }
                return Err(ConstellationError::IndexBusy {
                    detail: "worker admitted no inputs; jobs remain durable".into(),
                });
            }
            let mut completed = std::collections::BTreeSet::new();
            while completed.len() < submitted.len() {
                maintenance_budget(deadline)?;
                if let Some(reason) = control.give_up() {
                    return Err(gave_up_error(reason, embedded));
                }
                match worker.try_result() {
                    Poll::Ready(result) => {
                        if !submitted.iter().any(|job| job == &result.job)
                            || !prepared.accepts(result.canonical_key(), &result.job)
                            || !completed.insert(result.job.canonical_key.clone())
                        {
                            return Err(ConstellationError::Io {
                                detail: "worker returned an unknown, superseded or duplicate job"
                                    .into(),
                            });
                        }
                        let computed = super::jobs::ComputedEmbedding {
                            job: result.job,
                            vector: result.vector,
                        };
                        let outcome = complete_embedding_batch(
                            capability,
                            &prepared,
                            std::slice::from_ref(&computed),
                            deadline,
                        )
                        .await?;
                        embedded += outcome.published.len();
                        stale_completions += outcome.stale.len();
                    }
                    Poll::Empty => {
                        tokio::time::sleep(
                            std::time::Duration::from_millis(20).min(maintenance_budget(deadline)?),
                        )
                        .await;
                    }
                    Poll::Disconnected => {
                        let detail = match worker.try_failure() {
                            Poll::Ready(detail) => detail,
                            _ => {
                                "isolated inference worker stopped without a failure detail".into()
                            }
                        };
                        let unanswered: Vec<_> = submitted
                            .iter()
                            .filter(|job| !completed.contains(&job.canonical_key))
                            .cloned()
                            .collect();
                        let outcome = fail_embedding_batch(
                            capability,
                            &prepared,
                            &unanswered,
                            &detail,
                            deadline,
                        )
                        .await?;
                        failed += outcome.failed.len();
                        worker.cancel_and_join()?;
                        stopped = true;
                        break;
                    }
                }
            }
        }
    }
    .await;
    if result.is_err() {
        // Native child termination/reaping precedes thread join. No storage
        // commit future is cancelled: every completion above was awaited.
        if let Err(cleanup) = worker.cancel_and_join() {
            return match result {
                Err(ConstellationError::PublicationUncertain { detail }) => {
                    Err(ConstellationError::PublicationUncertain {
                        detail: format!("{detail}; worker cleanup also failed: {cleanup}"),
                    })
                }
                _ => Err(cleanup),
            };
        }
    }
    result
}

/// The error a drain returns when its control asked it to stop waiting.
///
/// `IndexBusy` is the same code the soft deadline returns, deliberately: both
/// mean "this pass did not finish, the outstanding jobs are still pending, and
/// the next pass picks them up". Distinguishing them in the wire code would
/// invite a caller to treat a scan-due yield as a fault, which it is not — a
/// model that is merely slow must not look broken.
///
/// The detail names the reason, because the caller has to decide what to do
/// next: a stopping host stops, a scan-due drain returns to its loop.
#[cfg(feature = "semantic-search")]
fn gave_up_error(reason: super::runtime::DrainGiveUp, embedded: usize) -> ConstellationError {
    ConstellationError::IndexBusy {
        detail: format!(
            "the queue drain stopped waiting after {embedded} publishes because {}; the \
             outstanding jobs stay pending and are picked up by the next pass",
            super::runtime::DrainControl::describe(reason)
        ),
    }
}

/// Read the eligibility report the index holds right now, under its own
/// short-lived owner.
///
/// A separate pass rather than a value carried out of completion: the
/// completion's own report was read before the pointer moved, and this is
/// what a caller asking "is the queue empty now?" needs answered.
#[cfg(feature = "semantic-search")]
pub(super) async fn tables_eligibility_report(
    capability: &MaintainCapability,
    profile_id: &str,
    deadline: std::time::Instant,
) -> Result<super::jobs::EligibilityReport, ConstellationError> {
    rooted_queue_state(capability, profile_id, deadline)
        .await
        .map(|state| state.0)
}

#[cfg(feature = "semantic-search")]
async fn rooted_queue_state(
    capability: &MaintainCapability,
    profile_id: &str,
    deadline: std::time::Instant,
) -> Result<
    (
        super::jobs::EligibilityReport,
        String,
        Option<chrono::DateTime<chrono::Utc>>,
        bool,
    ),
    ConstellationError,
> {
    let publisher = super::publisher::RootedIndexPublisher::acquire(
        capability.opened_root()?,
        capability.workspace(),
        maintenance_budget(deadline)?,
    )?;
    let guard = rooted_workspace_guard(&publisher, None, deadline).await?;
    let (descriptor, published) =
        publisher
            .current()?
            .ok_or_else(|| ConstellationError::IndexGenerationUnavailable {
                detail: "queue inspection requires a published generation".into(),
            })?;
    fence_served_profile(&descriptor, profile_id, "queue inspection")?;
    let marker = active_rooted_marker(&publisher, &descriptor)?;
    let published = Arc::new(published);
    let tables = publisher.open_tables(&guard, &marker).await?;
    let mut budget = super::capture::CaptureBudget::until(deadline);
    let captured = capture_rooted_for_index(
        &publisher,
        &guard,
        &marker,
        Some(Arc::clone(&published)),
        CaptureLimits::default(),
        &mut budget,
    )
    .await?;
    if !captured.is_complete()
        || captured.source_set_digest != published.source_set_digest
        || captured.config_digest != published.config_digest
        || tables.head_versions().await? != published.table_versions
    {
        return Err(ConstellationError::SourceUnavailable {
            detail: "queue inspection requires exact published source and heads".into(),
        });
    }
    verify_rooted_staging(
        &publisher,
        &guard,
        &marker,
        published.table_versions,
        &captured,
        deadline,
    )
    .await?;
    let mut report = tables.artifacts_eligibility(&captured, profile_id).await?;
    report.merge_unique(&tables.sections_eligibility(&captured, profile_id).await?)?;
    let retry = published
        .pending_jobs
        .values()
        .flat_map(|group| group.inputs.values())
        .filter_map(|job| job.retry_after.as_deref())
        .filter_map(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
        .map(|value| value.with_timezone(&chrono::Utc))
        .min();
    maintenance_budget(deadline)?;
    Ok((
        report,
        descriptor.generation_id,
        retry,
        !published.pending_jobs.is_empty(),
    ))
}

/// Kind/status restriction a pinned search applies **before** the limit.
///
/// The pinned artifacts row carries `kind` and `status`, so both are pushed
/// into the query itself rather than applied to the result afterwards. The
/// order matters and is the whole point: `forgeplan search x --kind prd
/// --limit 10` over 50 PRDs ranked below 10 ADRs must return the PRDs, and a
/// post-limit filter returns "no results" — a filtered-out row that was never
/// evaluated is indistinguishable from an empty corpus.
///
/// `None` on both fields means no restriction, which is the common case and
/// costs nothing: no predicate term is added.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PinnedFilter {
    pub kind: Option<String>,
    pub status: Option<String>,
}

impl PinnedFilter {
    /// Whether this filter restricts anything.
    pub fn is_empty(&self) -> bool {
        self.kind.is_none() && self.status.is_none()
    }

    /// The SQL predicate for this filter over a row that has both columns, or
    /// `None` when it restricts nothing.
    ///
    /// Values are escaped with the same
    /// [`super::publisher::escape_predicate_literal`] every other predicate
    /// here uses, so a `--kind` containing a quote cannot become structure.
    pub fn row_predicate(&self) -> Option<String> {
        let mut terms = Vec::new();
        if let Some(kind) = &self.kind {
            terms.push(format!(
                "kind = {}",
                super::publisher::escape_predicate_literal(kind)
            ));
        }
        if let Some(status) = &self.status {
            terms.push(format!(
                "status = {}",
                super::publisher::escape_predicate_literal(status)
            ));
        }
        (!terms.is_empty()).then(|| terms.join(" AND "))
    }

    /// The SQL predicate restricting a **section** row by its parent's
    /// kind/status, given the set of parent keys the filter admits — or `None`
    /// when no parent passes, which means no section row can either.
    ///
    /// A section row has no `kind`/`status` column of its own — it stores its
    /// parent's `source_digest`, not the parent's kind — so the filter is
    /// expressed over `parent_key`.
    ///
    /// An empty admitted set is `None` rather than `parent_key IN ()`: the
    /// empty `IN` list is a form whose acceptance is a SQL dialect question,
    /// and "no parent qualifies, so skip the section query" says the same
    /// thing without depending on it.
    fn section_predicate(
        &self,
        admitted_parents: &std::collections::BTreeSet<String>,
    ) -> Option<String> {
        if admitted_parents.is_empty() {
            return None;
        }
        let keys = admitted_parents
            .iter()
            .map(|key| super::publisher::escape_predicate_literal(key))
            .collect::<Vec<_>>()
            .join(", ");
        Some(format!("parent_key IN ({keys})"))
    }
}

/// One lexical hit at the pinned artifacts version.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct LexicalHit {
    pub canonical_key: String,
    /// Captured source-relative path, not part of the legacy JSON payload.
    #[serde(skip)]
    pub relative_path: Option<String>,
    pub display_id: Option<String>,
    pub title: String,
    pub kind: Option<String>,
    pub status: Option<String>,
    /// The row's stored `semantic_state` as-is — reported honestly, never
    /// interpreted: `ready`/`pending`/`failed`/`unavailable`/absent are all
    /// legal, and the caller sees which.
    pub semantic_state: Option<String>,
}

/// What a lexical search over the pinned projection returned.
#[derive(Debug)]
pub struct LexicalSearchOutcome {
    pub generation_id: String,
    pub source_set_digest: String,
    pub pinned_artifacts_version: u64,
    pub rows_scanned: usize,
    pub truncated: bool,
    /// `true` when hits came through the bound trigram index; `false` when
    /// the pinned table was scanned row by row. Both answer at the same
    /// generation — the flag only reports which path produced them.
    pub via_trigram: bool,
    pub hits: Vec<LexicalHit>,
}

/// A lexical page over the selected canonical census. Published metadata is
/// optional because a valid census can be newer than any published index.
#[derive(Debug)]
pub struct RootedLexicalSearchOutcome {
    pub generation_id: Option<String>,
    pub rows_scanned: usize,
    pub truncated: bool,
    pub hits: Vec<LexicalHit>,
}

/// Search exactly the raw census held by `basis`, without opening a path or
/// triggering maintenance. Semantic states are read only from matching pinned
/// rows; a moved or ephemeral census never invents a state.
pub async fn search_rooted_lexical(
    basis: &super::read_selection::SelectedSourceBasis,
    query: &str,
    limit: usize,
    filter: &PinnedFilter,
    deadline: std::time::Instant,
) -> Result<RootedLexicalSearchOutcome, ConstellationError> {
    if limit == 0 {
        return Err(ConstellationError::Io {
            detail: "a lexical search with limit 0 cannot return anything".into(),
        });
    }
    if !basis.census().is_complete() {
        return Err(ConstellationError::SourceUnavailable {
            detail: "lexical search requires a complete canonical census".into(),
        });
    }
    let needle = query.to_lowercase();
    let mut rows_scanned = 0;
    let mut hits = Vec::new();
    let mut truncated = false;
    for artifact in basis.census().artifacts() {
        if std::time::Instant::now() >= deadline {
            return Err(ConstellationError::SourceUnavailable {
                detail: "lexical search deadline expired".into(),
            });
        }
        rows_scanned += 1;
        if filter
            .kind
            .as_ref()
            .is_some_and(|kind| kind != &artifact.kind)
            || filter
                .status
                .as_ref()
                .is_some_and(|status| status != &artifact.status)
            || (!artifact.canonical_key.to_lowercase().contains(&needle)
                && !artifact.title.to_lowercase().contains(&needle)
                && !artifact.body.to_lowercase().contains(&needle))
        {
            continue;
        }
        if hits.len() == limit {
            truncated = true;
            break;
        }
        hits.push(LexicalHit {
            canonical_key: artifact.canonical_key.clone(),
            relative_path: Some(artifact.relative_path.clone()),
            display_id: Some(artifact.display_id.clone()),
            title: artifact.title.clone(),
            kind: Some(artifact.kind.clone()),
            status: Some(artifact.status.clone()),
            semantic_state: None,
        });
    }
    let keys: Vec<&str> = hits.iter().map(|hit| hit.canonical_key.as_str()).collect();
    let states = basis.semantic_states(&keys, deadline).await?;
    for hit in &mut hits {
        hit.semantic_state = states
            .get(&hit.canonical_key)
            .map(|state| state.as_str().to_owned());
    }
    Ok(RootedLexicalSearchOutcome {
        generation_id: if basis.is_persisted() {
            basis
                .descriptor()
                .map(|descriptor| descriptor.generation_id.clone())
        } else {
            None
        },
        rows_scanned,
        truncated,
        hits,
    })
}

/// One document in the published artifacts table (not a live filesystem scan).
#[derive(Debug, serde::Serialize)]
pub struct IndexedDocument {
    pub canonical_key: String,
    pub display_id: Option<String>,
    pub relative_path: String,
    pub source_digest: String,
    pub semantic_state: Option<String>,
}

/// One bounded inventory page and the generation it was read from.
#[derive(Debug)]
pub struct IndexedDocumentPage {
    pub generation_id: String,
    pub pinned_artifacts_version: u64,
    pub documents: Vec<IndexedDocument>,
    pub has_more: bool,
}

/// List documents at CURRENT's pinned table version without opening a writer.
pub async fn list_pinned_documents(
    index_root: &Path,
    offset: usize,
    limit: usize,
) -> Result<IndexedDocumentPage, ConstellationError> {
    use arrow_array::{Array, StringArray};

    if !(1..=100).contains(&limit) {
        return Err(ConstellationError::Io {
            detail: "inventory limit must be between 1 and 100".to_string(),
        });
    }
    let descriptor = super::storage::read_current(index_root)?.ok_or_else(|| {
        ConstellationError::IndexGenerationUnavailable {
            detail: "no published generation to list".to_string(),
        }
    })?;
    // Stage 8 / C06 — pin this generation with a shared OS lock on the
    // manifest file itself, held until this function returns. No lease file,
    // no TTL, and nothing under the index root is created or modified.
    let pinned = super::storage::pin_generation_read(index_root, &descriptor)?;
    let manifest = pinned.manifest();
    manifest.require_addressable()?;
    let artifacts_version = descriptor.effective_artifacts_version(manifest)?;
    let marker = marker_for(manifest);
    let table = super::lance_tables::open_table_at_version(
        index_root,
        &marker,
        "artifacts",
        artifacts_version,
    )
    .await?;
    let batches = table.artifact_page(offset, limit + 1).await?;
    let mut documents = Vec::new();
    for batch in &batches {
        let value = |col: &str, row: usize| {
            batch
                .column_by_name(col)
                .and_then(|c| c.as_any().downcast_ref::<StringArray>())
                .filter(|c| !c.is_null(row))
                .map(|c| c.value(row).to_string())
        };
        for row in 0..batch.num_rows() {
            documents.push(IndexedDocument {
                canonical_key: value("canonical_key", row).unwrap_or_default(),
                display_id: value("id", row),
                relative_path: value("relative_path", row).unwrap_or_default(),
                source_digest: value("source_digest", row).unwrap_or_default(),
                semantic_state: value("semantic_state", row),
            });
        }
    }
    let has_more = documents.len() > limit;
    documents.truncate(limit);
    Ok(IndexedDocumentPage {
        generation_id: manifest.generation_id.clone(),
        pinned_artifacts_version: artifacts_version,
        documents,
        has_more,
    })
}

/// The pinned relation graph of one workspace: every node (id, title,
/// kind) and every exact edge `(from → target, relation)` — the read
/// shape stage-7 impact analysis walks. Read-only, pinned to the
/// published manifest's table versions; never latest, never a writer.
pub struct PinnedGraph {
    pub generation_id: String,
    pub source_set_digest: String,
    /// (canonical_key, display_id, title, kind)
    pub nodes: Vec<(String, Option<String>, String, String)>,
    /// (from canonical_key, target, relation) — `target` is whatever the
    /// source wrote, resolved by the caller against this source's keys.
    pub edges: Vec<(String, String, String)>,
}

/// Read the pinned artifacts+relations tables as a graph.
pub async fn list_pinned_graph(index_root: &Path) -> Result<PinnedGraph, ConstellationError> {
    use arrow_array::{Array, StringArray};

    let descriptor = super::storage::read_current(index_root)?.ok_or_else(|| {
        ConstellationError::IndexGenerationUnavailable {
            detail: "no published generation to read the graph from".to_string(),
        }
    })?;
    // Stage 8 / C06 — the shared OS lock on the manifest, held for the
    // whole read; see [`super::storage::pin_generation_read`].
    let pinned = super::storage::pin_generation_read(index_root, &descriptor)?;
    let manifest = pinned.manifest();
    manifest.require_addressable()?;
    let artifacts_version = descriptor.effective_artifacts_version(manifest)?;
    let marker = marker_for(manifest);
    let artifacts = super::lance_tables::open_table_at_version(
        index_root,
        &marker,
        "artifacts",
        artifacts_version,
    )
    .await?;
    let relations = super::lance_tables::open_table_at_version(
        index_root,
        &marker,
        "relations",
        manifest.table_versions.relations,
    )
    .await?;
    let mut nodes = Vec::new();
    for batch in &artifacts
        .select_columns(&["canonical_key", "id", "title", "kind"])
        .await?
    {
        let value = |col: &str, row: usize| {
            batch
                .column_by_name(col)
                .and_then(|c| c.as_any().downcast_ref::<StringArray>())
                .filter(|c| !c.is_null(row))
                .map(|c| c.value(row).to_string())
        };
        for row in 0..batch.num_rows() {
            nodes.push((
                value("canonical_key", row).unwrap_or_default(),
                value("id", row),
                value("title", row).unwrap_or_default(),
                value("kind", row).unwrap_or_default(),
            ));
        }
    }
    let mut edges = Vec::new();
    for batch in &relations
        .select_columns(&["canonical_key", "target", "relation"])
        .await?
    {
        let value = |col: &str, row: usize| {
            batch
                .column_by_name(col)
                .and_then(|c| c.as_any().downcast_ref::<StringArray>())
                .filter(|c| !c.is_null(row))
                .map(|c| c.value(row).to_string())
        };
        for row in 0..batch.num_rows() {
            edges.push((
                value("canonical_key", row).unwrap_or_default(),
                value("target", row).unwrap_or_default(),
                value("relation", row).unwrap_or_default(),
            ));
        }
    }
    Ok(PinnedGraph {
        generation_id: manifest.generation_id.clone(),
        source_set_digest: manifest.source_set_digest.clone(),
        nodes,
        edges,
    })
}

/// Case-insensitive substring search over the artifacts table **at the
/// version the published manifest pins** — never latest.
///
/// This is the read-side of the 0A/0B query surface: it opens an independent
/// pinned reader, scans scalar columns, and matches on `canonical_key`,
/// `title` and `body`. It is deliberately lexical — the spec's semantic
/// search is gated on profile-bound vectors, and this function never
/// pretends substring matching is similarity. `hits` carry the stored
/// `semantic_state` verbatim so a caller can tell coverage apart from
/// absence.
///
/// Reads only: no locks, no maintenance trigger, no writes of any kind.
///
/// `filter` is applied inside the query, never to the returned page: the
/// shortlist predicate and the streaming scan both carry it, so `limit` counts
/// rows that already passed and a corpus whose top `limit` rows are all
/// filtered out still returns the next ones that are not.
pub async fn search_pinned_lexical(
    index_root: &Path,
    query: &str,
    limit: usize,
    filter: &PinnedFilter,
) -> Result<LexicalSearchOutcome, ConstellationError> {
    if limit == 0 {
        return Err(ConstellationError::Io {
            detail: "a lexical search with limit 0 cannot return anything".to_string(),
        });
    }
    let descriptor = super::storage::read_current(index_root)?.ok_or_else(|| {
        ConstellationError::IndexGenerationUnavailable {
            detail: "no published generation to search".to_string(),
        }
    })?;
    // Stage 8 / C06 — the shared OS lock on the manifest, held for the
    // whole read; see [`super::storage::pin_generation_read`].
    let pinned = super::storage::pin_generation_read(index_root, &descriptor)?;
    let manifest = pinned.manifest();
    manifest.require_addressable()?;
    let artifacts_version = descriptor.effective_artifacts_version(manifest)?;
    if !manifest.table_versions.is_publishable() {
        return Err(ConstellationError::IndexGenerationUnavailable {
            detail: format!(
                "generation `{}` names non-publishable table versions {:?}",
                manifest.generation_id, manifest.table_versions
            ),
        });
    }
    let marker = marker_for(manifest);
    let table = super::lance_tables::open_table_at_version(
        index_root,
        &marker,
        "artifacts",
        artifacts_version,
    )
    .await?;
    let read_str = |batch: &arrow_array::RecordBatch, col: &str, row: usize| -> Option<String> {
        use arrow_array::Array;
        let column = batch.column_by_name(col)?;
        if row >= column.len() || column.is_null(row) {
            return None;
        }
        // `body` is LargeUtf8, the rest are Utf8 — read both.
        if let Some(a) = column.as_any().downcast_ref::<arrow_array::StringArray>() {
            return Some(a.value(row).to_string());
        }
        column
            .as_any()
            .downcast_ref::<arrow_array::LargeStringArray>()
            .map(|a| a.value(row).to_string())
    };

    // Source-byte trigrams cannot see keys derived from filenames. Supplement
    // them with a streamed metadata scan of the same pinned table; on any
    // incomplete or oversized shortlist, the full pinned scan remains safe.
    const SHORTLIST_CAP: usize = 128;
    if let Some(forgeplan_dir) = index_root.parent()
        && super::lexical_index::binding_for(forgeplan_dir, manifest)
            == super::lexical_index::LexicalBinding::Bound
        && query.is_ascii()
        && let Ok(Some(source_paths)) =
            super::lexical_index::query_paths(forgeplan_dir, query, SHORTLIST_CAP)
        && source_paths.len() < SHORTLIST_CAP
        && let Ok(Some(metadata_paths)) = table
            .lexical_metadata_paths(&query.to_lowercase(), SHORTLIST_CAP)
            .await
    {
        let paths: std::collections::BTreeSet<_> =
            source_paths.into_iter().chain(metadata_paths).collect();
        if paths.len() < SHORTLIST_CAP {
            if paths.is_empty()
                && super::lexical_index::binding_for(forgeplan_dir, manifest)
                    == super::lexical_index::LexicalBinding::Bound
            {
                return Ok(LexicalSearchOutcome {
                    generation_id: manifest.generation_id.clone(),
                    source_set_digest: manifest.source_set_digest.clone(),
                    pinned_artifacts_version: artifacts_version,
                    rows_scanned: 0,
                    truncated: false,
                    hits: Vec::new(),
                    via_trigram: true,
                });
            }
            if !paths.is_empty() {
                // The kind/status terms are part of the **same** predicate as
                // the path shortlist, not a check over its results: a
                // filtered-out row must never consume a slot of `limit`.
                let predicate = match filter.row_predicate() {
                    Some(restriction) => format!(
                        "relative_path IN ({}) AND ({restriction})",
                        paths
                            .iter()
                            .map(|p| super::publisher::escape_predicate_literal(p))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                    None => format!(
                        "relative_path IN ({})",
                        paths
                            .iter()
                            .map(|p| super::publisher::escape_predicate_literal(p))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                };
                match table.query_batches_where(&predicate).await {
                    Ok(batches) => {
                        let needle = query.to_lowercase();
                        let mut hits: Vec<LexicalHit> = Vec::new();
                        let mut rows_scanned = 0;
                        'candidates: for batch in &batches {
                            for row in 0..batch.num_rows() {
                                rows_scanned += 1;
                                let key = read_str(batch, "canonical_key", row).unwrap_or_default();
                                let title = read_str(batch, "title", row).unwrap_or_default();
                                let body = read_str(batch, "body", row).unwrap_or_default();
                                if !key.to_lowercase().contains(&needle)
                                    && !title.to_lowercase().contains(&needle)
                                    && !body.to_lowercase().contains(&needle)
                                {
                                    continue;
                                }
                                hits.push(LexicalHit {
                                    canonical_key: key,
                                    relative_path: read_str(batch, "relative_path", row),
                                    display_id: read_str(batch, "id", row),
                                    title,
                                    kind: read_str(batch, "kind", row),
                                    status: read_str(batch, "status", row),
                                    semantic_state: read_str(batch, "semantic_state", row),
                                });
                                if hits.len() >= limit {
                                    break 'candidates;
                                }
                            }
                        }
                        if super::lexical_index::binding_for(forgeplan_dir, manifest)
                            == super::lexical_index::LexicalBinding::Bound
                        {
                            return Ok(LexicalSearchOutcome {
                                generation_id: manifest.generation_id.clone(),
                                source_set_digest: manifest.source_set_digest.clone(),
                                pinned_artifacts_version: artifacts_version,
                                rows_scanned,
                                truncated: hits.len() >= limit,
                                hits,
                                via_trigram: true,
                            });
                        }
                    }
                    Err(e) => tracing::warn!(
                        "trigram shortlist join failed; falling back to the pinned scan: {e}"
                    ),
                }
            }
        }
    }

    // Stream the pinned fallback one batch at a time; a failed side-index
    // must not force every body and embedding into memory for one query.
    //
    // This path has no SQL predicate to push the filter into — it is a full
    // scalar scan, not a point read — so the check happens here, before the
    // `hits.len() >= limit` break rather than after the page is built. Same
    // ordering guarantee as the shortlist path, different mechanism.
    let needle = query.to_lowercase();
    let mut hits: Vec<LexicalHit> = Vec::new();
    let mut rows_scanned = 0usize;
    table
        .scan_lexical_batches(|batch| {
            for row in 0..batch.num_rows() {
                rows_scanned += 1;
                let key = read_str(batch, "canonical_key", row).unwrap_or_default();
                let title = read_str(batch, "title", row).unwrap_or_default();
                let body = read_str(batch, "body", row).unwrap_or_default();
                if !key.to_lowercase().contains(&needle)
                    && !title.to_lowercase().contains(&needle)
                    && !body.to_lowercase().contains(&needle)
                {
                    continue;
                }
                let row_kind = read_str(batch, "kind", row);
                let row_status = read_str(batch, "status", row);
                if filter
                    .kind
                    .as_ref()
                    .is_some_and(|kind| row_kind.as_deref() != Some(kind.as_str()))
                    || filter
                        .status
                        .as_ref()
                        .is_some_and(|status| row_status.as_deref() != Some(status.as_str()))
                {
                    continue;
                }
                hits.push(LexicalHit {
                    canonical_key: key,
                    relative_path: read_str(batch, "relative_path", row),
                    display_id: read_str(batch, "id", row),
                    title,
                    kind: read_str(batch, "kind", row),
                    status: read_str(batch, "status", row),
                    semantic_state: read_str(batch, "semantic_state", row),
                });
                if hits.len() >= limit {
                    return false;
                }
            }
            true
        })
        .await?;

    Ok(LexicalSearchOutcome {
        generation_id: manifest.generation_id.clone(),
        source_set_digest: manifest.source_set_digest.clone(),
        pinned_artifacts_version: artifacts_version,
        rows_scanned,
        truncated: hits.len() >= limit,
        hits,
        via_trigram: false,
    })
}

/// One semantic hit at the pinned generation — artifact row or section row.
#[derive(Debug, serde::Serialize)]
pub struct SemanticHit {
    /// The matched row's own key: the artifact `canonical_key`, or the
    /// section key `"{parent}#s{ordinal}"` when a section row won.
    pub canonical_key: String,
    /// For a section hit, the artifact it belongs to. `None` on an
    /// artifact-level hit — the key already is the artifact's.
    pub parent_key: Option<String>,
    /// Section ordinal within the parent, `None` on an artifact-level hit.
    pub section_ordinal: Option<u64>,
    /// The section's heading text, `None` for the whole-body fallback row.
    pub section_heading: Option<String>,
    pub display_id: Option<String>,
    pub title: String,
    /// Cosine similarity derived from lance's `_distance`: `1.0 - distance`.
    /// Reported as a score, never as a fake rank position.
    pub similarity: f64,
}

/// What a semantic search over the pinned projection returned.
#[derive(Debug)]
pub struct SemanticSearchOutcome {
    pub generation_id: String,
    pub pinned_artifacts_version: u64,
    /// The pinned sections version the search also queried.
    ///
    /// Always present: the pinned generation always names the sections
    /// version it read. A generation with no semantic sections pins the version
    /// its empty commit produced and records no members — so the hits then came
    /// from artifact rows alone, and `semantic_scope` says exactly that.
    pub pinned_sections_version: u64,
    /// Which embedding space the hits span: `prefix` or `prefix+sections`.
    pub semantic_scope: &'static str,
    /// How many stored vectors were eligible to rank — ready under *this*
    /// profile, across both tables. Counted **before** the limit is applied
    /// (a limit-free count over the same predicate), so it is coverage and not
    /// "how many ranked". Distinct from `hits.len()`: a corpus can hold zero
    /// ready rows under the profile and still contain plenty under another,
    /// and `limit` can cut the ranking far short of `eligible_rows`.
    pub eligible_rows: usize,
    pub hits: Vec<SemanticHit>,
}

/// ANN search over the artifacts table **at the version the published
/// manifest pins**, restricted to rows whose vectors were computed for
/// `profile_id` and reached `ready`.
///
/// The `query_vector` is produced by the caller — the core never picks or
/// loads a model — and its profile is the caller's claim. The prefilter
/// (`semantic_state = 'ready' AND profile_id = '<profile>'`) is what makes
/// that claim real: a vector stored under another profile never enters the
/// ranking, so a similarity number is never computed against a foreign
/// embedding space.
///
/// Returns `Ok(outcome)` even with an empty `hits` — "no vectors ready" is
/// honest coverage the client sees via `eligible_rows`, not an error.
///
/// `filter` restricts kind/status **inside** both ANN queries, before
/// `limit`: the artifacts table has the columns, and a section row inherits
/// its parent's restriction through an explicit `parent_key IN (…)` term
/// rather than by being filtered out afterwards. A caller that filtered the
/// returned page would report "no results" for a corpus that simply ranks its
/// matching rows below the cut.
///
/// # This is the CURRENT-lookup operation, and it is not the captured one
///
/// It resolves `CURRENT` **at call time** and pins whatever is published then.
/// That is a distinct question from "answer the view I already captured", and
/// the two must not be confused:
///
/// * a caller that wants *the newest* answer — a CLI `search`, a stand-alone
///   MCP query that resolved its profile from the same `CURRENT` — uses this;
/// * a caller holding a [`ReadView`] — a captured read served through
///   `WorkspaceRead` — uses [`search_semantic_in_view`], because a captured
///   view's records come from generation **G** and scoring them against the
///   vectors of a generation published afterwards attributes another
///   generation's vectors to G's records.
///
/// There is no shared fallback and no aliasing between them. The
/// captured-generation search is a separate function with its own name
/// precisely so that "search the view I have" is not spelled the same way as
/// "search whatever is current now".
pub async fn search_pinned_semantic(
    index_root: &Path,
    query_vector: &[f32],
    profile_id: &str,
    limit: usize,
    filter: &PinnedFilter,
) -> Result<SemanticSearchOutcome, ConstellationError> {
    if limit == 0 {
        return Err(ConstellationError::Io {
            detail: "a semantic search with limit 0 cannot return anything".to_string(),
        });
    }
    let descriptor = super::storage::read_current(index_root)?.ok_or_else(|| {
        ConstellationError::IndexGenerationUnavailable {
            detail: "no published generation to search".to_string(),
        }
    })?;
    // Stage 8 / C06 — the shared OS lock on the manifest, held for the
    // whole read; see [`super::storage::pin_generation_read`].
    let pinned = super::storage::pin_generation_read(index_root, &descriptor)?;
    search_semantic_at(
        index_root,
        &descriptor,
        pinned.manifest(),
        query_vector,
        profile_id,
        limit,
        filter,
        None,
    )
    .await
}

/// ANN search over the artifacts table **at the generation a captured view was
/// taken at**.
///
/// # Why this exists rather than "re-read `CURRENT` and hope"
///
/// A [`ReadView`] is one self-consistent snapshot: its records, its edges and
/// its bodies all came from one capture of the workspace. The index is a
/// different object with its own lifecycle — a maintenance pass, or an
/// embedding completion, publishes a **new** generation while a reader holds
/// the old one. Calling [`search_pinned_semantic`] from a captured read would
/// therefore score generation **G**'s records against generation **H**'s
/// vectors: the prefilter admits only rows ready under `profile_id`, so the
/// similarity numbers are real and the *attribution* is not. Every field of
/// such a result would look internally consistent, and the one fact that made
/// it wrong — that the vectors belong to a different generation — appears
/// nowhere in it.
///
/// This function cannot make that mistake: it never reads `CURRENT`. It serves
/// the descriptor the view captured, whose embedding heads are that
/// generation's, and it re-checks that the `index_root` it was handed still
/// resolves **that** manifest before it opens a single table.
///
/// # The shared lock is already held
///
/// A persisted view holds `Arc<PinnedGeneration>` for its whole life, so the
/// shared manifest lock this read needs is live for the duration of the search
/// without re-acquiring it. GC cannot remove the generation underneath a view
/// that is still answering.
///
/// # Errors
///
/// [`ConstellationError::IndexGenerationUnavailable`] when
///
/// * the ephemeral view has no verified vector cache. This function never
///   substitutes the generation `CURRENT` might name after capture.
/// * `index_root` does not resolve the manifest this view captured — a
///   different index, or a generation that has since been replaced. Checked
///   rather than assumed, because a root that answers is not proof that it
///   answers *this* generation.
///
/// and [`ConstellationError::Io`] for `limit == 0`, exactly as
/// [`search_pinned_semantic`] does.
pub async fn search_semantic_in_view(
    index_root: &Path,
    view: &ReadView,
    query_vector: &[f32],
    profile_id: &str,
    limit: usize,
    filter: &PinnedFilter,
) -> Result<SemanticSearchOutcome, ConstellationError> {
    if limit == 0 {
        return Err(ConstellationError::Io {
            detail: "a semantic search with limit 0 cannot return anything".to_string(),
        });
    }
    let (descriptor, manifest, captured) = match view {
        ReadView::Persisted { pin } => (pin.descriptor(), pin.manifest(), None),
        ReadView::Ephemeral { captured, .. } => {
            let Some(pin) = view.vector_cache() else {
                return Err(ConstellationError::IndexGenerationUnavailable {
                    detail: format!(
                        "this read view is an ephemeral capture of {} (source set {}); it has no \
                         verified vector cache, and this search will not borrow the generation \
                         CURRENT names now — that generation's vectors would be attributed to \
                         this capture's records",
                        view.checkout_id(),
                        view.source_set_digest(),
                    ),
                });
            };
            if captured.checkout_id != pin.manifest().checkout_id {
                return Err(ConstellationError::IndexGenerationUnavailable {
                    detail: "captured source and pinned vector cache belong to different checkouts"
                        .to_string(),
                });
            }
            (pin.descriptor(), pin.manifest(), Some(captured.as_ref()))
        }
    };
    manifest.require_addressable()?;
    // The root must still resolve **this** manifest. `CURRENT` is deliberately
    // not read: it says nothing about generation G once H has been published,
    // and trusting it here would reintroduce the substitution one branch up.
    // `read_manifest` verifies the descriptor's checksum, so a replaced or
    // truncated manifest is an error rather than a different generation.
    let on_disk = super::storage::read_manifest(index_root, descriptor)?;
    if &on_disk != manifest {
        return Err(ConstellationError::IndexGenerationUnavailable {
            detail: format!(
                "{} holds `{}`, not the generation `{}` this view captured; the index root and \
                 the view disagree and this search will not substitute one for the other",
                index_root.display(),
                on_disk.generation_id,
                descriptor.generation_id
            ),
        });
    }
    search_semantic_at(
        index_root,
        descriptor,
        manifest,
        query_vector,
        profile_id,
        limit,
        filter,
        captured,
    )
    .await
}

fn ready_bound_semantic_predicate(ready: &str, bindings: &[String]) -> String {
    const OR: &str = " OR ";
    const AND_OPEN: &str = ") AND (";

    // Keep every exact binding, but keep the SQL planner's recursion
    // logarithmic instead of handing it a left-deep chain of ORs.
    fn append_disjunction(output: &mut String, bindings: &[String]) {
        if let [binding] = bindings {
            output.push_str(binding);
            return;
        }
        let (left, right) = bindings.split_at(bindings.len() / 2);
        output.push('(');
        append_disjunction(output, left);
        output.push_str(OR);
        append_disjunction(output, right);
        output.push(')');
    }

    if bindings.is_empty() {
        return "false".to_string();
    }
    let bytes = ready.len() + bindings.iter().map(String::len).sum::<usize>();
    let syntax_bytes = AND_OPEN.len() + 2 + (bindings.len() - 1) * (OR.len() + 2);
    let mut predicate = String::with_capacity(bytes + syntax_bytes);
    predicate.push('(');
    predicate.push_str(ready);
    predicate.push_str(AND_OPEN);
    append_disjunction(&mut predicate, bindings);
    predicate.push(')');
    predicate
}

fn captured_semantic_predicates(
    captured: &CapturedSourceView,
    manifest: &GenerationManifest,
    filter: &PinnedFilter,
    ready: &str,
) -> (String, String) {
    use super::publisher::escape_predicate_literal as quoted;
    let published: std::collections::HashMap<_, _> = manifest
        .source_entries
        .iter()
        .map(|entry| (entry.canonical_key.as_str(), entry))
        .collect();
    let mut parents = std::collections::HashMap::new();
    let mut artifacts = Vec::new();
    for artifact in &captured.artifacts {
        let Some(previous) = published.get(artifact.canonical_key.as_str()) else {
            continue;
        };
        if previous.relative_path != artifact.relative_path
            || filter
                .kind
                .as_ref()
                .is_some_and(|kind| kind != &artifact.kind)
            || filter
                .status
                .as_ref()
                .is_some_and(|status| status != &artifact.status)
        {
            continue;
        }
        artifacts.push(format!(
            "(canonical_key = {} AND input_digest = {} AND incarnation = {} AND row_revision = {})",
            quoted(&artifact.canonical_key),
            quoted(&artifact.input_digest),
            previous.incarnation,
            previous.row_revision,
        ));
        parents.insert(artifact.canonical_key.as_str(), *previous);
    }
    let sections: Vec<_> = captured.sections.iter().filter_map(|section| {
        let previous = parents.get(section.parent_key.as_str())?;
        Some(format!(
            "(canonical_key = {} AND parent_key = {} AND input_digest = {} AND incarnation = {} AND row_revision = {})",
            quoted(&section.canonical_key), quoted(&section.parent_key), quoted(&section.input_digest),
            previous.incarnation, previous.row_revision,
        ))
    }).collect();
    (
        ready_bound_semantic_predicate(ready, &artifacts),
        ready_bound_semantic_predicate(ready, &sections),
    )
}
fn published_semantic_predicates(manifest: &GenerationManifest, ready: &str) -> (String, String) {
    use super::publisher::escape_predicate_literal as quoted;
    let mut artifacts = Vec::with_capacity(manifest.source_entries.len());
    let mut sections = Vec::with_capacity(manifest.source_entries.len());
    for entry in &manifest.source_entries {
        artifacts.push(format!(
            "(canonical_key = {} AND incarnation = {} AND row_revision = {})",
            quoted(&entry.canonical_key),
            entry.incarnation,
            entry.row_revision,
        ));
        sections.push(format!(
            "(parent_key = {} AND incarnation = {} AND row_revision = {})",
            quoted(&entry.canonical_key),
            entry.incarnation,
            entry.row_revision,
        ));
    }
    (
        ready_bound_semantic_predicate(ready, &artifacts),
        ready_bound_semantic_predicate(ready, &sections),
    )
}

/// How many rows under `profile_id` are ready at the versions this view pins.
///
/// Cheap and model-free: it opens the pinned tables and counts the eligible
/// predicate. A caller uses it to skip query inference when no vector could
/// match — loading the model dominates a CLI invocation, and paying that to
/// rank an empty eligible set is pure latency.
pub async fn count_eligible_semantic(
    index_root: &Path,
    view: &ReadView,
    profile_id: &str,
) -> Result<usize, ConstellationError> {
    let (descriptor, manifest, captured) = match view {
        ReadView::Persisted { pin } => (pin.descriptor(), pin.manifest(), None),
        ReadView::Ephemeral { captured, .. } => match view.vector_cache() {
            Some(pin) => (pin.descriptor(), pin.manifest(), Some(captured.as_ref())),
            None => return Ok(0),
        },
    };
    manifest.require_addressable()?;
    let artifacts_version = descriptor.effective_artifacts_version(manifest)?;
    let marker = marker_for(manifest);
    let ready = format!(
        "semantic_state = 'ready' AND profile_id = {}",
        super::publisher::escape_predicate_literal(profile_id)
    );
    // An ephemeral view must count with the same exact bindings the search
    // will use: ready rows exist for the *old* inputs, so a coarse count
    // would send the caller into a model load that can match nothing.
    let (artifact_predicate, section_predicate) = match captured {
        Some(captured) => {
            let (artifacts, sections) =
                captured_semantic_predicates(captured, manifest, &PinnedFilter::default(), &ready);
            (artifacts, Some(sections))
        }
        None => {
            let (artifacts, sections) = published_semantic_predicates(manifest, &ready);
            (artifacts, Some(sections))
        }
    };
    let table = super::lance_tables::open_table_at_version(
        index_root,
        &marker,
        "artifacts",
        artifacts_version,
    )
    .await?;
    let mut count = table.count_rows_where(&artifact_predicate).await?;
    // The sections table is always part of the pinned generation. A generation
    // with no semantic sections has an empty set at a real version, and
    // counting against it costs one query and returns zero — which is the
    // honest answer rather than a skipped half of the eligible set.
    let sections_version = descriptor.effective_sections_version(manifest)?;
    let sections = super::lance_tables::open_table_at_version(
        index_root,
        &marker,
        "sections",
        sections_version,
    )
    .await?;
    let predicate = section_predicate.unwrap_or_else(|| ready.clone());
    count += sections.count_rows_where(&predicate).await?;
    Ok(count)
}

/// The ranking itself, shared by both entry points above.
///
/// Both published reads and captured vector reuse open the same pinned versions.
/// Captured reuse adds exact input bindings before ranking, not after `limit`.
/// The configured artifact prefix captured with this source, without reopening config.
pub fn rooted_semantic_prefix(
    basis: &super::read_selection::SelectedSourceBasis,
) -> Result<usize, ConstellationError> {
    super::read_selection::full_prefix(basis.census())
}

/// The profile of the verified, retained vector cache, if one exists.
pub fn rooted_semantic_profile(basis: &super::read_selection::SelectedSourceBasis) -> Option<&str> {
    basis
        .descriptor()
        .and_then(|descriptor| descriptor.profile_id.as_deref())
}

/// The model selected by the same fully decoded captured configuration.
pub fn rooted_semantic_model(
    basis: &super::read_selection::SelectedSourceBasis,
) -> Result<String, ConstellationError> {
    let model = match basis.census().config_bytes() {
        None => super::jobs::DEFAULT_MODEL_NAME.to_string(),
        Some(bytes) => crate::workspace::init::decode_config(bytes)
            .map_err(|error| ConstellationError::SourceUnavailable {
                detail: format!("invalid captured configuration: {error}"),
            })?
            .embedding
            .map_or_else(
                || super::jobs::DEFAULT_MODEL_NAME.to_string(),
                |embedding| embedding.model,
            ),
    };
    rooted_semantic_repository(&model)?;
    Ok(model)
}

fn rooted_semantic_repository(model: &str) -> Result<&'static str, ConstellationError> {
    #[cfg(feature = "tract-engine")]
    {
        crate::embed::resolve_repo(model).ok_or_else(|| {
            ConstellationError::IndexGenerationUnavailable {
                detail: format!("configured semantic model `{model}` is unsupported"),
            }
        })
    }
    #[cfg(not(feature = "tract-engine"))]
    {
        let _ = model;
        Err(ConstellationError::IndexGenerationUnavailable {
            detail: "semantic search engine is unavailable".into(),
        })
    }
}
/// Count source-side artifact and section inputs for a filtered rooted capture.
pub fn rooted_expected_semantic_rows(
    basis: &super::read_selection::SelectedSourceBasis,
    keys: &std::collections::HashSet<&str>,
) -> Result<usize, ConstellationError> {
    let model = rooted_semantic_model(basis)?;
    let prefix = rooted_semantic_prefix(basis)?;
    let repo = rooted_semantic_repository(&model)?;
    let resolution = crate::embed::tokenizer::resolve_layout(repo);
    let mut total = keys.len();
    if let Some(tokenizer) = resolution.tokenizer() {
        let budgets = crate::embed::tokenizer::TokenBudgets::resolve(&resolution.layout())
            .map_err(|error| ConstellationError::IndexGenerationUnavailable {
                detail: format!("invalid semantic layout: {error}"),
            })?;
        for artifact in basis.census().artifacts() {
            if keys.contains(artifact.canonical_key.as_str()) {
                let configured = artifact.as_ref().clone().into_configured(prefix);
                total += super::capture::sections_for(&configured, tokenizer, &budgets)?.len();
            }
        }
    }
    Ok(total)
}

fn rooted_semantic_predicates(
    basis: &super::read_selection::SelectedSourceBasis,
    profile: &str,
    filter: &PinnedFilter,
) -> Result<(String, String), ConstellationError> {
    use super::publisher::escape_predicate_literal as quoted;
    let manifest =
        basis
            .manifest()
            .ok_or_else(|| ConstellationError::IndexGenerationUnavailable {
                detail: "the rooted capture has no verified vector generation".into(),
            })?;
    if manifest
        .vector_repair_v1
        .as_ref()
        .is_some_and(|repair| repair.state != super::manifest::VectorRepairState::Completed)
    {
        return Err(ConstellationError::IndexGenerationUnavailable {
            detail: "vector repair is incomplete; semantic results are unavailable".into(),
        });
    }
    let descriptor =
        basis
            .descriptor()
            .ok_or_else(|| ConstellationError::IndexGenerationUnavailable {
                detail: "the rooted capture has no verified descriptor".into(),
            })?;
    if descriptor.profile_id.as_deref() != Some(profile) {
        return Err(ConstellationError::IndexGenerationUnavailable {
            detail: "requested profile is not the verified served profile".into(),
        });
    }
    if !basis.census().is_complete() {
        return Err(ConstellationError::SourceUnavailable {
            detail: "semantic search requires a complete canonical census".into(),
        });
    }
    let model = rooted_semantic_model(basis)?;
    let prefix = rooted_semantic_prefix(basis)?;
    let repo = rooted_semantic_repository(&model)?;
    let resolution = crate::embed::tokenizer::resolve_layout(repo);
    let layout = resolution.layout();
    let (config_digest, _) = basis.census().managed_digests(&layout.fingerprint());
    if config_digest != manifest.config_digest {
        return Err(ConstellationError::IndexGenerationUnavailable {
            detail:
                "captured configuration or section layout differs from the verified vector cache"
                    .into(),
        });
    }
    let previous: std::collections::HashMap<_, _> = manifest
        .source_entries
        .iter()
        .map(|entry| (entry.canonical_key.as_str(), entry))
        .collect();
    if previous.len() != manifest.source_entries.len() {
        return Err(ConstellationError::IndexGenerationUnavailable {
            detail: "duplicate source bindings in vector generation".into(),
        });
    }
    let mut artifacts = Vec::new();
    let mut sections = Vec::new();
    let budgets = if resolution.tokenizer().is_some() {
        Some(
            crate::embed::tokenizer::TokenBudgets::resolve(&layout).map_err(|error| {
                ConstellationError::IndexGenerationUnavailable {
                    detail: format!("invalid semantic layout: {error}"),
                }
            })?,
        )
    } else {
        None
    };
    for artifact in basis.census().artifacts() {
        let Some(entry) = previous.get(artifact.canonical_key.as_str()) else {
            continue;
        };
        if entry.relative_path != artifact.relative_path
            || filter
                .kind
                .as_ref()
                .is_some_and(|kind| kind != &artifact.kind)
            || filter
                .status
                .as_ref()
                .is_some_and(|status| status != &artifact.status)
        {
            continue;
        }
        let configured = artifact.as_ref().clone().into_configured(prefix);
        if entry.input_digest.as_deref() != Some(configured.input_digest.as_str()) {
            continue;
        }
        artifacts.push(format!(
            "(canonical_key = {} AND input_digest = {} AND incarnation = {} AND row_revision = {})",
            quoted(&artifact.canonical_key),
            quoted(&configured.input_digest),
            entry.incarnation,
            entry.row_revision,
        ));
        if let (Some(tokenizer), Some(budgets)) = (resolution.tokenizer(), budgets.as_ref()) {
            for section in super::capture::sections_for(&configured, tokenizer, budgets)? {
                sections.push(format!(
                    "(canonical_key = {} AND parent_key = {} AND input_digest = {} AND incarnation = {} AND row_revision = {})",
                    quoted(&section.canonical_key), quoted(&section.parent_key), quoted(&section.input_digest), entry.incarnation, entry.row_revision,
                ));
            }
        }
    }
    let ready = format!(
        "semantic_state = 'ready' AND profile_id = {}",
        quoted(profile)
    );
    Ok((
        ready_bound_semantic_predicate(&ready, &artifacts),
        ready_bound_semantic_predicate(&ready, &sections),
    ))
}

/// Count exact input-bound vectors on this basis's already-open confined tables.
pub async fn count_rooted_semantic(
    basis: &super::read_selection::SelectedSourceBasis,
    profile: &str,
) -> Result<usize, ConstellationError> {
    let (artifacts, sections) =
        rooted_semantic_predicates(basis, profile, &PinnedFilter::default())?;
    let tables = basis
        .tables()
        .ok_or_else(|| ConstellationError::IndexGenerationUnavailable {
            detail: "verified confined vector tables are unavailable".into(),
        })?;
    Ok(tables.artifacts.count_rows_where(&artifacts).await?
        + tables.sections.count_rows_where(&sections).await?)
}

/// Rank only exact current-input vectors from the retained, confined tables.
pub async fn search_rooted_semantic(
    basis: &super::read_selection::SelectedSourceBasis,
    query_vector: &[f32],
    profile: &str,
    limit: usize,
    filter: &PinnedFilter,
) -> Result<SemanticSearchOutcome, ConstellationError> {
    if limit == 0 {
        return Err(ConstellationError::Io {
            detail: "a semantic search with limit 0 cannot return anything".into(),
        });
    }
    let (artifacts, sections) = rooted_semantic_predicates(basis, profile, filter)?;
    let manifest =
        basis
            .manifest()
            .ok_or_else(|| ConstellationError::IndexGenerationUnavailable {
                detail: "verified vector manifest is unavailable".into(),
            })?;
    let descriptor =
        basis
            .descriptor()
            .ok_or_else(|| ConstellationError::IndexGenerationUnavailable {
                detail: "verified vector descriptor is unavailable".into(),
            })?;
    let tables = basis
        .tables()
        .ok_or_else(|| ConstellationError::IndexGenerationUnavailable {
            detail: "verified confined vector tables are unavailable".into(),
        })?;
    run_semantic_query(
        &tables.artifacts,
        &tables.sections,
        manifest,
        descriptor.effective_artifacts_version(manifest)?,
        descriptor.effective_sections_version(manifest)?,
        query_vector,
        limit,
        artifacts,
        Some(sections),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn search_semantic_at(
    index_root: &Path,
    descriptor: &CurrentDescriptor,
    manifest: &GenerationManifest,
    query_vector: &[f32],
    profile_id: &str,
    limit: usize,
    filter: &PinnedFilter,
    captured: Option<&CapturedSourceView>,
) -> Result<SemanticSearchOutcome, ConstellationError> {
    manifest.require_addressable()?;
    let artifacts_version = descriptor.effective_artifacts_version(manifest)?;
    if !manifest.table_versions.is_publishable() {
        return Err(ConstellationError::IndexGenerationUnavailable {
            detail: format!(
                "generation `{}` names non-publishable table versions {:?}",
                manifest.generation_id, manifest.table_versions
            ),
        });
    }
    let marker = marker_for(manifest);
    let table = super::lance_tables::open_table_at_version(
        index_root,
        &marker,
        "artifacts",
        artifacts_version,
    )
    .await?;

    // The sections half pins to the descriptor's effective version. It is
    // always present: a generation with no semantic sections has an empty set
    // at a real version, so the query returns no section rows rather than
    // skipping a table it could have read. `None` no longer exists here, and
    // there is no "open latest" path.
    let sections_version = descriptor.effective_sections_version(manifest)?;
    let sections_table = super::lance_tables::open_table_at_version(
        index_root,
        &marker,
        "sections",
        sections_version,
    )
    .await?;

    // `escape_predicate_literal` already returns a delimited literal —
    // wrapping it in quotes again would produce `''x''`, which parses as an
    // empty string beside a bare identifier and matches nothing.
    let ready_predicate = format!(
        "semantic_state = 'ready' AND profile_id = {}",
        super::publisher::escape_predicate_literal(profile_id)
    );

    let (artifact_predicate, section_predicate) = if let Some(captured) = captured {
        let (artifacts, sections) =
            captured_semantic_predicates(captured, manifest, filter, &ready_predicate);
        (artifacts, Some(sections))
    } else {
        let (current_artifacts, current_sections) =
            published_semantic_predicates(manifest, &ready_predicate);
        let artifact_predicate = match filter.row_predicate() {
            Some(restriction) => {
                format!("({current_artifacts}) AND ({restriction})")
            }
            None => current_artifacts,
        };

        // Resolve the filtered artifact set before requesting sections; rows
        // from earlier revisions can coexist at this pinned table version.
        let section_predicate = if filter.is_empty() {
            Some(current_sections)
        } else {
            let admitted = table.keys_where(&artifact_predicate).await?;
            filter
                .section_predicate(&admitted)
                .map(|restriction| format!("({current_sections}) AND ({restriction})"))
        };
        (artifact_predicate, section_predicate)
    };

    run_semantic_query(
        &table,
        &sections_table,
        manifest,
        artifacts_version,
        sections_version,
        query_vector,
        limit,
        artifact_predicate,
        section_predicate,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_semantic_query(
    table: &super::lance_tables::OpenedTable,
    sections_table: &super::lance_tables::OpenedTable,
    manifest: &GenerationManifest,
    artifacts_version: u64,
    sections_version: u64,
    query_vector: &[f32],
    limit: usize,
    artifact_predicate: String,
    section_predicate: Option<String>,
) -> Result<SemanticSearchOutcome, ConstellationError> {
    let batches = table
        .nearest_embeddings(query_vector, &artifact_predicate, limit)
        .await?;
    let section_batches = match &section_predicate {
        Some(predicate) => {
            sections_table
                .nearest_embeddings(query_vector, predicate, limit)
                .await?
        }
        None => Vec::new(),
    };

    let read_str = |batch: &arrow_array::RecordBatch, col: &str, row: usize| -> Option<String> {
        use arrow_array::Array;
        let column = batch.column_by_name(col)?;
        if row >= column.len() || column.is_null(row) {
            return None;
        }
        if let Some(a) = column.as_any().downcast_ref::<arrow_array::StringArray>() {
            return Some(a.value(row).to_string());
        }
        column
            .as_any()
            .downcast_ref::<arrow_array::LargeStringArray>()
            .map(|a| a.value(row).to_string())
    };
    let read_dist = |batch: &arrow_array::RecordBatch, row: usize| -> Option<f64> {
        use arrow_array::Array;
        let column = batch.column_by_name("_distance")?;
        if row >= column.len() || column.is_null(row) {
            return None;
        }
        column
            .as_any()
            .downcast_ref::<arrow_array::Float32Array>()
            .map(|a| f64::from(a.value(row)))
            .or_else(|| {
                column
                    .as_any()
                    .downcast_ref::<arrow_array::Float64Array>()
                    .map(|a| a.value(row))
            })
    };
    let read_u64 = |batch: &arrow_array::RecordBatch, col: &str, row: usize| -> Option<u64> {
        use arrow_array::Array;
        let column = batch.column_by_name(col)?;
        if row >= column.len() || column.is_null(row) {
            return None;
        }
        column
            .as_any()
            .downcast_ref::<arrow_array::UInt64Array>()
            .map(|a| a.value(row))
    };

    // Coverage is the size of the **eligible set**, not of what the limit let
    // through. `nearest_embeddings` pushes `limit` into the query, so summing
    // the returned batches counts "how many ranked", and a caller reading that
    // as coverage concludes the corpus is embedded when most of it never
    // entered the ranking at all. The count is therefore a separate,
    // limit-free scan over the same predicate — per table, because the two
    // halves do not share one when a filter is in force.
    let eligible_rows = table.count_rows_where(&artifact_predicate).await?
        + match &section_predicate {
            Some(predicate) => sections_table.count_rows_where(predicate).await?,
            None => 0,
        };

    let mut hits = Vec::new();
    for batch in &batches {
        for row in 0..batch.num_rows() {
            hits.push(SemanticHit {
                canonical_key: read_str(batch, "canonical_key", row).unwrap_or_default(),
                parent_key: None,
                section_ordinal: None,
                section_heading: None,
                display_id: read_str(batch, "id", row),
                title: read_str(batch, "title", row).unwrap_or_default(),
                similarity: read_dist(batch, row).map_or(0.0, |d| 1.0 - d),
            });
        }
    }
    for batch in &section_batches {
        for row in 0..batch.num_rows() {
            hits.push(SemanticHit {
                canonical_key: read_str(batch, "canonical_key", row).unwrap_or_default(),
                parent_key: read_str(batch, "parent_key", row),
                section_ordinal: read_u64(batch, "ordinal", row),
                section_heading: read_str(batch, "heading", row),
                display_id: read_str(batch, "parent_display_id", row),
                title: read_str(batch, "title", row).unwrap_or_default(),
                similarity: read_dist(batch, row).map_or(0.0, |d| 1.0 - d),
            });
        }
    }
    // Merge deterministically: similarity descending, then canonical_key
    // ascending — a bare artifact key sorts before its own `X#sN` sections,
    // so a tie prefers the whole-artifact row over any of its sections. The
    // order is stable across runs because both inputs come from fixed pinned
    // versions and the tie-break is total.
    hits.sort_by(|a, b| {
        b.similarity
            .total_cmp(&a.similarity)
            .then_with(|| a.canonical_key.cmp(&b.canonical_key))
    });
    hits.truncate(limit);

    Ok(SemanticSearchOutcome {
        generation_id: manifest.generation_id.clone(),
        pinned_artifacts_version: artifacts_version,
        pinned_sections_version: sections_version,
        // The scope is decided by the **published membership**, not by whether
        // a sections table happened to be open. A generation that pins the
        // sections table but records no members — which is what a
        // `semantic_unavailable` capture publishes — covers the artifact
        // prefix alone, and saying `prefix+sections` there would advertise
        // coverage the generation does not have.
        semantic_scope: if !manifest.section_bindings.is_empty() {
            super::jobs::SEMANTIC_SCOPE_WITH_SECTIONS
        } else {
            super::jobs::SEMANTIC_SCOPE
        },
        eligible_rows,
        hits,
    })
}

/// A single artifact row at the pinned generation, by canonical key or
/// display id — the `get` half of the read surface.
#[derive(Debug)]
pub struct PinnedArtifact {
    pub canonical_key: String,
    pub display_id: Option<String>,
    pub title: String,
    pub kind: Option<String>,
    pub status: Option<String>,
    pub body: Option<String>,
    pub source_path: Option<String>,
    pub source_digest: Option<String>,
    pub semantic_state: Option<String>,
}

/// The result of one exact read, paired with the manifest that pinned it.
/// Even source-local resolution conflicts retain the source-set witness.
#[derive(Debug)]
pub struct PinnedArtifactRead {
    pub result: Result<Option<PinnedArtifact>, crate::artifact::canonical_key::ResolveError>,
    pub generation_id: String,
    pub artifacts_version: u64,
    pub source_set_digest: String,
}

fn pinned_artifact_string(
    batch: &arrow_array::RecordBatch,
    column: &str,
    row: usize,
) -> Option<String> {
    use arrow_array::Array;
    let column = batch.column_by_name(column)?;
    if row >= column.len() || column.is_null(row) {
        return None;
    }
    // `body` is LargeUtf8, the remaining artifact fields are Utf8.
    if let Some(array) = column.as_any().downcast_ref::<arrow_array::StringArray>() {
        return Some(array.value(row).to_string());
    }
    column
        .as_any()
        .downcast_ref::<arrow_array::LargeStringArray>()
        .map(|array| array.value(row).to_string())
}

fn pinned_artifact_from_row(
    batch: &arrow_array::RecordBatch,
    row: usize,
    canonical_key: String,
    display_id: Option<String>,
) -> PinnedArtifact {
    PinnedArtifact {
        canonical_key,
        display_id,
        title: pinned_artifact_string(batch, "title", row).unwrap_or_default(),
        kind: pinned_artifact_string(batch, "kind", row),
        status: pinned_artifact_string(batch, "status", row),
        body: pinned_artifact_string(batch, "body", row),
        source_path: pinned_artifact_string(batch, "relative_path", row),
        source_digest: pinned_artifact_string(batch, "source_digest", row),
        semantic_state: pinned_artifact_string(batch, "semantic_state", row),
    }
}

/// Read every artifact from one exact published descriptor with one native
/// column scan. The manifest remains pinned until all rows are materialized.
///
/// This does not consult or advance CURRENT, open a writer, or fall back to
/// latest. Missing manifest/table versions remain unavailable errors.
pub async fn read_pinned_artifacts(
    index_root: &Path,
    descriptor: &CurrentDescriptor,
) -> Result<Vec<PinnedArtifact>, ConstellationError> {
    let pinned = super::storage::pin_generation_read(index_root, descriptor)?;
    let manifest = pinned.manifest();
    manifest.require_addressable()?;
    let artifacts_version = descriptor.effective_artifacts_version(manifest)?;
    let table = super::lance_tables::open_table_at_version(
        index_root,
        &marker_for(manifest),
        "artifacts",
        artifacts_version,
    )
    .await?;
    let opened_version = table.version().await?;
    if opened_version != artifacts_version {
        return Err(ConstellationError::IndexGenerationUnavailable {
            detail: format!(
                "pinned artifacts reader opened version {opened_version}, expected {artifacts_version}"
            ),
        });
    }
    let batches = table
        .select_columns(&[
            "canonical_key",
            "id",
            "title",
            "kind",
            "status",
            "body",
            "relative_path",
            "source_digest",
            "semantic_state",
        ])
        .await?;
    let mut artifacts = Vec::with_capacity(batches.iter().map(|batch| batch.num_rows()).sum());
    for batch in batches {
        for row in 0..batch.num_rows() {
            let key = pinned_artifact_string(&batch, "canonical_key", row)
                .filter(|key| !key.is_empty())
                .ok_or_else(|| ConstellationError::IndexGenerationUnavailable {
                    detail: format!("published artifact row {row} has no canonical key"),
                })?;
            let display = pinned_artifact_string(&batch, "id", row);
            artifacts.push(pinned_artifact_from_row(&batch, row, key, display));
        }
    }
    Ok(artifacts)
}

/// Exact read at the pinned generation: one row by `canonical_key`, or by
/// `display_id` when the caller hands over the human-facing id (`SPEC-001`).
///
/// Like the lexical search this opens an independent pinned reader — the row
/// returned is the row the published manifest guarantees, not whatever a
/// later commit may have landed. A miss is a miss: `Ok(None)`, never a
/// substitute row.
pub async fn get_pinned_artifact(
    index_root: &Path,
    key_or_id: &str,
) -> Result<PinnedArtifactRead, ConstellationError> {
    if key_or_id.trim().is_empty() {
        return Err(ConstellationError::Resolve(
            crate::artifact::canonical_key::ResolveError::InvalidSelector {
                input: key_or_id.to_string(),
            },
        ));
    }
    let descriptor = super::storage::read_current(index_root)?.ok_or_else(|| {
        ConstellationError::IndexGenerationUnavailable {
            detail: "no published generation to read".to_string(),
        }
    })?;
    // Stage 8 / C06 — the shared OS lock on the manifest, held for the
    // whole read; see [`super::storage::pin_generation_read`].
    let pinned = super::storage::pin_generation_read(index_root, &descriptor)?;
    let manifest = pinned.manifest();
    let artifacts_version = descriptor.effective_artifacts_version(manifest)?;
    if !manifest.table_versions.is_publishable() {
        return Err(ConstellationError::IndexGenerationUnavailable {
            detail: format!(
                "generation `{}` names non-publishable table versions {:?}",
                manifest.generation_id, manifest.table_versions
            ),
        });
    }
    let marker = marker_for(manifest);
    let table = super::lance_tables::open_table_at_version(
        index_root,
        &marker,
        "artifacts",
        artifacts_version,
    )
    .await?;
    let batches = table.query_batches().await?;

    let mut candidates = Vec::new();
    for (batch_index, batch) in batches.iter().enumerate() {
        for row in 0..batch.num_rows() {
            let key = pinned_artifact_string(batch, "canonical_key", row).unwrap_or_default();
            let Some(display_id) = pinned_artifact_string(batch, "id", row) else {
                continue;
            };
            let title = pinned_artifact_string(batch, "title", row).unwrap_or_default();
            candidates.push((
                crate::artifact::canonical_key::ArtifactCandidate {
                    canonical_key: key,
                    display_id,
                    title,
                    relative_path: pinned_artifact_string(batch, "relative_path", row)
                        .map(std::path::PathBuf::from)
                        .unwrap_or_default(),
                },
                batch_index,
                row,
            ));
        }
    }
    let mut resolver_candidates: Vec<_> = candidates
        .iter()
        .map(|(candidate, _, _)| candidate.clone())
        .collect();
    resolver_candidates.extend(manifest.conflict_inventory.iter().map(|source| {
        crate::artifact::canonical_key::ArtifactCandidate {
            canonical_key: source.canonical_key.clone(),
            display_id: source.display_id.clone(),
            title: source.title.clone(),
            relative_path: std::path::PathBuf::from(&source.relative_path),
        }
    }));
    let resolved =
        match crate::artifact::canonical_key::resolve_artifact(key_or_id, &resolver_candidates) {
            Ok(resolved) => resolved,
            Err(error) => {
                return Ok(PinnedArtifactRead {
                    result: Err(error),
                    generation_id: manifest.generation_id.clone(),
                    artifacts_version,
                    source_set_digest: manifest.source_set_digest.clone(),
                });
            }
        };
    let Some(resolved) = resolved else {
        return Ok(PinnedArtifactRead {
            result: Ok(None),
            generation_id: manifest.generation_id.clone(),
            artifacts_version,
            source_set_digest: manifest.source_set_digest.clone(),
        });
    };
    let Some((_, batch_index, row)) = candidates
        .iter()
        .find(|(candidate, _, _)| candidate.canonical_key == resolved.identity.canonical_key)
    else {
        return Ok(PinnedArtifactRead {
            result: Ok(None),
            generation_id: manifest.generation_id.clone(),
            artifacts_version,
            source_set_digest: manifest.source_set_digest.clone(),
        });
    };
    let batch = &batches[*batch_index];
    let display = pinned_artifact_string(batch, "id", *row);
    Ok(PinnedArtifactRead {
        result: Ok(Some(pinned_artifact_from_row(
            batch,
            *row,
            resolved.identity.canonical_key,
            display,
        ))),
        generation_id: manifest.generation_id.clone(),
        artifacts_version,
        source_set_digest: manifest.source_set_digest.clone(),
    })
}

/// The inner object store the publisher's tracking store wraps.
///
/// The registry builds this for the index URI; constructing it here keeps the
/// wrapper paired with the index the caller actually resolved, rather than
/// with whatever a global happened to point at.
#[cfg(test)]
pub(super) fn inner_store_for(index_root: &Path) -> Arc<dyn object_store::ObjectStore> {
    // Root-anchored, not index-root-prefixed: lance addresses every object
    // by the absolute path the `file-object-store` URI carries, so the inner
    // store's own prefix must be the filesystem root for keys and files to
    // agree. A `new_with_prefix(index_root)` store would double the root into
    // every location — and its keys are what the tracker records, so the
    // path model downstream assumes fs-root-relative strings.
    let _ = index_root;
    Arc::new(object_store::local::LocalFileSystem::new())
}
/// The protocol marker a reader or writer should be opened against.
fn marker_for(manifest: &GenerationManifest) -> super::manifest::ProtocolMarker {
    super::manifest::ProtocolMarker {
        protocol_version: super::FORMAT_VERSION,
        state: super::manifest::BootstrapState::Active,
        index_epoch: manifest.index_epoch,
        checkout_id: manifest.checkout_id.clone(),
        table_names: super::manifest::ProtocolMarker::active_table_names(),
        storage_scheme: super::manifest::STORAGE_SCHEME_FILE_OBJECT_STORE.to_string(),
        bootstrap_attempt: 1,
    }
}

/// Restore admission, for a supervisor that reuses the process.
pub fn resume_admission() {
    ADMITTING.store(true, Ordering::SeqCst)
}

/// What a restart found on disk, re-exported so a caller can report it
/// without importing the storage module directly.
pub type RestartState = IndexProtocolState;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::constellation::manifest::{
        BootstrapState, GenerationManifest, ProtocolMarker, STORAGE_SCHEME_FILE_OBJECT_STORE,
        TableVersions,
    };
    use crate::workspace::ARTIFACT_DIRS;
    use tempfile::TempDir;

    fn bound_capability(workspace: impl Into<PathBuf>) -> MaintainCapability {
        let workspace = workspace.into().canonicalize().unwrap();
        let mut budget = super::super::capture::CaptureBudget::default();
        let root =
            super::super::source_root::OpenedSourceRoot::open_registered(&workspace, &mut budget)
                .unwrap();
        MaintainCapability::from_opened_root(workspace, root).unwrap()
    }

    #[cfg(all(feature = "test-helpers", debug_assertions))]
    #[test]
    fn test_owner_guard_contends_and_releases() {
        let tmp = TempDir::new().unwrap();
        let workspace = tmp.path().canonicalize().unwrap();
        let mut budget = super::super::capture::CaptureBudget::default();
        let root =
            super::super::source_root::OpenedSourceRoot::open_registered(&workspace, &mut budget)
                .unwrap();
        let held =
            hold_owner_for_test(&root, &workspace, std::time::Duration::from_secs(1)).unwrap();
        assert!(
            hold_owner_for_test(&root, &workspace, std::time::Duration::from_millis(20)).is_err()
        );
        drop(held);
        assert!(hold_owner_for_test(&root, &workspace, std::time::Duration::from_secs(1)).is_ok());
    }

    #[tokio::test]
    async fn malformed_full_config_refuses_rooted_bootstrap_without_index_writes() {
        let tmp = TempDir::new().unwrap();
        for directory in ARTIFACT_DIRS {
            std::fs::create_dir_all(tmp.path().join(directory)).unwrap();
        }
        let workspace = tmp.path().canonicalize().unwrap();
        let config = b"integrity:\n  duplicate_threshold: 2\n";
        std::fs::write(workspace.join("config.yaml"), config).unwrap();
        let capability = bound_capability(workspace.clone());

        let result = maintain_index(
            &capability,
            CaptureLimits::default(),
            std::time::Instant::now() + std::time::Duration::from_secs(30),
        )
        .await;

        assert!(result.is_err(), "invalid full config must refuse bootstrap");
        assert_eq!(
            std::fs::read(workspace.join("config.yaml")).unwrap(),
            config
        );
        assert!(
            !workspace.join("lance").exists(),
            "no marker, CURRENT, or table directory may be created"
        );
        for directory in ARTIFACT_DIRS {
            assert_eq!(
                std::fs::read_dir(workspace.join(directory))
                    .unwrap()
                    .count(),
                0,
                "source directory {directory} must remain unchanged",
            );
        }
    }

    #[tokio::test]
    async fn rooted_bootstrap_does_not_follow_a_replaced_workspace_path() {
        resume_admission();
        let parent = TempDir::new().unwrap();
        let selected = parent.path().join("selected");
        std::fs::create_dir(&selected).unwrap();
        for directory in ARTIFACT_DIRS {
            std::fs::create_dir(selected.join(directory)).unwrap();
        }
        let original =
            "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Original\n---\nOriginal payload\n";
        std::fs::write(selected.join("prds/original.md"), original).unwrap();
        let capability = bound_capability(&selected);
        let retained = parent.path().join("retained");
        std::fs::rename(&selected, &retained).unwrap();
        std::fs::create_dir(&selected).unwrap();
        std::fs::write(
            selected.join("replacement-sentinel"),
            b"replacement must stay untouched",
        )
        .unwrap();
        let (view, _) = maintain_index(
            &capability,
            CaptureLimits::default(),
            std::time::Instant::now() + std::time::Duration::from_secs(120),
        )
        .await
        .unwrap();
        assert_eq!(view.manifest.source_entries.len(), 1);
        assert_eq!(
            view.manifest.source_entries[0].source_digest,
            super::super::sha256_hex(original.as_bytes())
        );
        assert!(retained.join("lance/CURRENT.json").exists());
        assert!(!selected.join("lance").exists());
        assert!(!selected.join(".lock").exists());
        assert_eq!(
            std::fs::read(selected.join("replacement-sentinel")).unwrap(),
            b"replacement must stay untouched"
        );
    }

    #[tokio::test]
    async fn active_corrupt_current_is_never_replaced_by_bootstrap() {
        resume_admission();
        let tmp = workspace();
        let capability = bound_capability(tmp.path());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        maintain_index(&capability, CaptureLimits::default(), deadline)
            .await
            .unwrap();
        let current = capability.index_root().join("CURRENT.json");
        let malformed = b"{corrupt CURRENT must remain";
        std::fs::write(&current, malformed).unwrap();
        let source = std::fs::read(capability.workspace().join("prds/PRD-001-auth.md")).unwrap();
        let error = maintain_index(&capability, CaptureLimits::default(), deadline)
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            ConstellationError::IndexGenerationUnavailable { .. }
        ));
        assert_eq!(std::fs::read(current).unwrap(), malformed);
        assert_eq!(
            std::fs::read(capability.workspace().join("prds/PRD-001-auth.md")).unwrap(),
            source
        );
    }

    #[tokio::test]
    async fn missing_layout_bootstrap_refuses_a_legacy_index_under_its_owner() {
        resume_admission();
        let tmp = workspace();
        let capability = bound_capability(tmp.path());
        std::fs::create_dir(capability.index_root()).unwrap();
        let marker = capability
            .index_root()
            .join(crate::db::migrate::IDENTITY_V5_MARKER_FILE);
        std::fs::write(&marker, b"legacy identity sentinel").unwrap();
        let error = maintain_index(
            &capability,
            CaptureLimits::default(),
            std::time::Instant::now() + std::time::Duration::from_secs(120),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            error,
            ConstellationError::IndexProtocolMismatch { .. }
        ));
        assert_eq!(std::fs::read(marker).unwrap(), b"legacy identity sentinel");
        assert!(!capability.index_root().join("CURRENT.json").exists());
        assert!(
            !capability
                .index_root()
                .join("constellation/PROTOCOL.json")
                .exists()
        );
    }

    #[cfg(feature = "semantic-search")]
    #[test]
    fn concurrent_initial_profile_claims_preserve_the_winning_space() {
        resume_admission();
        let tmp = workspace();
        let capability = bound_capability(tmp.path());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(maintain_index(
                &capability,
                CaptureLimits::default(),
                deadline,
            ))
            .unwrap();
        let first = test_profile(2000);
        let mut second = first.clone();
        second.weights_revision = "a-different-space".into();
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let handles: Vec<_> = [first.clone(), second.clone()]
            .into_iter()
            .map(|profile| {
                let capability = capability.clone();
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    let outcome = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .unwrap()
                        .block_on(claim_initial_embedding_profile(
                            &capability,
                            &profile,
                            deadline,
                        ));
                    (profile.profile_id(), outcome)
                })
            })
            .collect();
        let outcomes: Vec<_> = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect();
        assert_eq!(
            outcomes
                .iter()
                .filter(|(_, result)| matches!(result, Ok(true)))
                .count(),
            1
        );
        assert_eq!(
            outcomes
                .iter()
                .filter(|(_, result)| matches!(
                    result,
                    Err(ConstellationError::ProfileIncompatible { .. })
                ))
                .count(),
            1
        );
        let winner = outcomes
            .iter()
            .find(|(_, result)| matches!(result, Ok(true)))
            .unwrap()
            .0
            .as_str();
        let current = storage::read_current(capability.index_root())
            .unwrap()
            .unwrap();
        assert_eq!(current.profile_id.as_deref(), Some(winner));
    }

    #[cfg(feature = "semantic-search")]
    #[tokio::test]
    async fn partial_completion_is_durable_and_bad_later_vectors_cannot_half_publish() {
        resume_admission();
        let tmp = linked_workspace();
        let capability = bound_capability(tmp.path());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        maintain_index(&capability, CaptureLimits::default(), deadline)
            .await
            .unwrap();
        let prepared = prepare_embedding_batch(&capability, &test_profile(2000), deadline)
            .await
            .unwrap();
        assert!(prepared.inputs.len() >= 2);
        let first = super::super::jobs::ComputedEmbedding {
            job: prepared.inputs[0].job.clone(),
            vector: vec![0.25; super::super::lance_tables::EMBEDDING_DIM as usize],
        };
        let mut invalid = super::super::jobs::ComputedEmbedding {
            job: prepared.inputs[1].job.clone(),
            vector: first.vector.clone(),
        };
        invalid.vector[0] = f32::NAN;
        let before = storage::read_current(capability.index_root())
            .unwrap()
            .unwrap();
        let malformed = [first.clone(), invalid];
        assert!(matches!(
            complete_embedding_batch(&capability, &prepared, &malformed, deadline).await,
            Err(ConstellationError::ModelUnavailable { .. })
        ));
        assert_eq!(
            storage::read_current(capability.index_root())
                .unwrap()
                .unwrap(),
            before
        );
        let outcome = complete_embedding_batch(
            &capability,
            &prepared,
            std::slice::from_ref(&first),
            deadline,
        )
        .await
        .unwrap();
        assert_eq!(
            outcome.published.as_slice(),
            std::slice::from_ref(&first.job.canonical_key)
        );
        let after = storage::read_current(capability.index_root())
            .unwrap()
            .unwrap();
        let manifest = storage::read_manifest(capability.index_root(), &after).unwrap();
        assert!(pending_job(&manifest.pending_jobs, &first.job.canonical_key).is_none());
        for input in &prepared.inputs[1..] {
            assert_eq!(
                pending_job(&manifest.pending_jobs, &input.job.canonical_key),
                Some(&input.job)
            );
        }
        let late = complete_embedding_batch(
            &capability,
            &prepared,
            std::slice::from_ref(&first),
            deadline,
        )
        .await
        .unwrap();
        assert!(late.published.is_empty());
        assert_eq!(late.stale, [first.job.canonical_key]);
        assert_eq!(
            storage::read_current(capability.index_root())
                .unwrap()
                .unwrap(),
            after
        );
    }

    #[cfg(feature = "semantic-search")]
    #[tokio::test]
    async fn completion_after_a_canonical_edit_keeps_the_exact_pending_attempt() {
        resume_admission();
        let tmp = workspace();
        let capability = bound_capability(tmp.path());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        maintain_index(&capability, CaptureLimits::default(), deadline)
            .await
            .unwrap();
        let prepared = prepare_embedding_batch(&capability, &test_profile(2000), deadline)
            .await
            .unwrap();
        let input = prepared
            .inputs
            .iter()
            .find(|input| input.job.canonical_key == "PRD-001")
            .unwrap();
        let before = storage::read_current(capability.index_root())
            .unwrap()
            .unwrap();
        std::fs::write(capability.workspace().join("prds/PRD-001-auth.md"),
            "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Changed\n---\nDifferent inference bytes\n").unwrap();
        let result = super::super::jobs::ComputedEmbedding {
            job: input.job.clone(),
            vector: vec![0.25; super::super::lance_tables::EMBEDDING_DIM as usize],
        };
        let outcome = complete_embedding_batch(&capability, &prepared, &[result], deadline)
            .await
            .unwrap();
        assert!(outcome.published.is_empty());
        assert_eq!(outcome.stale, ["PRD-001"]);
        let current = storage::read_current(capability.index_root())
            .unwrap()
            .unwrap();
        assert_eq!(current, before);
        let manifest = storage::read_manifest(capability.index_root(), &current).unwrap();
        assert_eq!(
            pending_job(&manifest.pending_jobs, "PRD-001"),
            Some(&input.job)
        );
    }

    #[cfg(feature = "semantic-search")]
    #[tokio::test]
    async fn every_ordinary_publication_preserves_quarantine_and_section_retry_tokens() {
        let cache = TempDir::new().unwrap();
        let snapshot = cache
            .path()
            .join(format!(
                "models--{}",
                super::super::jobs::DEFAULT_MODEL_REPO.replace('/', "--")
            ))
            .join("snapshots/rev-fixture");
        std::fs::create_dir_all(&snapshot).unwrap();
        crate::embed::tokenizer::testing::write_snapshot(&snapshot, 2000).unwrap();
        crate::embed::tokenizer::with_test_layout_cache(cache.path().to_path_buf(), async {
            resume_admission();
            let tmp = linked_workspace();
            let capability = bound_capability(tmp.path());
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
            maintain_index(&capability, CaptureLimits::default(), deadline)
                .await
                .unwrap();
            let profile = test_profile(2000);
            let old = prepare_embedding_batch(&capability, &profile, deadline)
                .await
                .unwrap();
            let old_artifact = old
                .inputs
                .iter()
                .find(|input| input.job.canonical_key == "PRD-001")
                .unwrap();
            super::super::runtime::quarantine_vector_repair(&capability, deadline)
                .await
                .unwrap();
            let descriptor = storage::read_current(capability.index_root())
                .unwrap()
                .unwrap();
            let quarantined = storage::read_manifest(capability.index_root(), &descriptor).unwrap();
            let record = quarantined.vector_repair_v1.clone().unwrap();
            let new_job = pending_job(&quarantined.pending_jobs, "PRD-001")
                .unwrap()
                .clone();
            assert_ne!(
                new_job.captured_input_ref,
                old_artifact.job.captured_input_ref
            );
            let prepared = prepare_embedding_batch(&capability, &profile, deadline)
                .await
                .unwrap();
            assert!(prepared.inputs.iter().all(|input| {
                super::super::jobs::section_parent_key(&input.job.canonical_key).is_some()
            }));
            let section = prepared
                .inputs
                .first()
                .expect("the tokenizer fixture must admit section work");
            let failure = fail_embedding_batch(
                &capability,
                &prepared,
                std::slice::from_ref(&section.job),
                "controlled failure",
                deadline,
            )
            .await
            .unwrap();
            assert_eq!(
                failure.failed.as_slice(),
                std::slice::from_ref(&section.job.canonical_key)
            );
            let after = storage::read_current(capability.index_root())
                .unwrap()
                .unwrap();
            let failed = storage::read_manifest(capability.index_root(), &after).unwrap();
            assert_eq!(failed.vector_repair_v1.as_ref(), Some(&record));
            assert_eq!(pending_job(&failed.pending_jobs, "PRD-001"), Some(&new_job));
            let retry_job = pending_job(&failed.pending_jobs, &section.job.canonical_key)
                .unwrap()
                .clone();
            assert_eq!(retry_job.attempt, section.job.attempt + 1);
            assert_eq!(retry_job.captured_input_ref, section.job.captured_input_ref);
            let stale = super::super::jobs::ComputedEmbedding {
                job: old_artifact.job.clone(),
                vector: vec![0.25; super::super::lance_tables::EMBEDDING_DIM as usize],
            };
            let outcome = complete_embedding_batch(&capability, &old, &[stale], deadline)
                .await
                .unwrap();
            assert!(outcome.published.is_empty());
            assert_eq!(outcome.stale, ["PRD-001"]);
            assert!(
                !claim_initial_embedding_profile(&capability, &profile, deadline)
                    .await
                    .unwrap()
            );
            let unchanged = storage::read_current(capability.index_root())
                .unwrap()
                .unwrap();
            let unchanged = storage::read_manifest(capability.index_root(), &unchanged).unwrap();
            assert_eq!(unchanged.vector_repair_v1.as_ref(), Some(&record));
            assert_eq!(
                pending_job(&unchanged.pending_jobs, &section.job.canonical_key),
                Some(&retry_job)
            );
            std::fs::write(
                capability.workspace().join("prds/PRD-001-auth.md"),
                "---\nid: PRD-001\nkind: prd\nstatus: active\ntitle: Auth\n---\n\nBody.\n",
            )
            .unwrap();
            let (reconciled, _) = maintain_index(&capability, CaptureLimits::default(), deadline)
                .await
                .unwrap();
            let updated = reconciled.manifest.vector_repair_v1.as_ref().unwrap();
            assert_eq!(updated.repair_id, record.repair_id);
            assert_eq!(updated.baseline, record.baseline);
            assert_eq!(
                updated.members["PRD-001"].state,
                super::super::manifest::VectorRepairMemberState::Superseded
            );
            assert!(pending_job(&reconciled.manifest.pending_jobs, "PRD-001").is_none());
            for (key, member) in &record.members {
                if key != "PRD-001" {
                    assert_eq!(&updated.members[key], member);
                }
            }
        })
        .await;
    }

    #[test]
    fn maintenance_capability_requires_an_explicit_matching_opened_root() {
        let first = TempDir::new().unwrap();
        let second = TempDir::new().unwrap();
        let path = first.path().canonicalize().unwrap();
        let other = second.path().canonicalize().unwrap();
        let mut budget = super::super::capture::CaptureBudget::default();
        let root = super::super::source_root::OpenedSourceRoot::open_registered(&path, &mut budget)
            .unwrap();
        assert!(
            MaintainCapability::for_strict_maintenance(&path)
                .opened_root()
                .is_err()
        );
        assert!(MaintainCapability::from_opened_root(&other, root.clone()).is_err());
        let bound = MaintainCapability::from_opened_root(&path, root).unwrap();
        assert!(bound.opened_root().unwrap().matches_request(&path));
        assert_eq!(bound, bound.clone());
        assert_ne!(bound, MaintainCapability::for_strict_maintenance(&path));
    }

    #[test]
    fn exact_edges_reject_equal_size_wrong_set_and_duplicates() {
        let edge = |target: &str| {
            (
                "source".to_string(),
                target.to_string(),
                "based_on".to_string(),
                "digest".to_string(),
                1,
                1,
            )
        };
        let expected = [edge("a"), edge("b")].into_iter().collect();
        assert!(exact_edge_set(&expected, [edge("a"), edge("b")]).is_ok());
        assert!(exact_edge_set(&expected, [edge("a"), edge("c")]).is_err());
        assert!(exact_edge_set(&expected, [edge("a"), edge("a")]).is_err());
        assert!(exact_edge_set(&expected, [edge("a")]).is_err());
    }

    /// The unrestricted filter, shared by every search call in this module
    /// that is not about filtering.
    const NO_FILTER: PinnedFilter = PinnedFilter {
        kind: None,
        status: None,
    };

    fn workspace() -> TempDir {
        let tmp = TempDir::new().unwrap();
        for dir in ARTIFACT_DIRS {
            std::fs::create_dir_all(tmp.path().join(dir)).unwrap();
        }
        std::fs::write(
            tmp.path().join("prds").join("PRD-001-auth.md"),
            "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Auth\n---\n\nBody.\n",
        )
        .unwrap();
        tmp
    }

    #[tokio::test]
    async fn rooted_lexical_reads_selected_census_without_publishing_or_faking_generation() {
        let tmp = workspace();
        let root = tmp.path().canonicalize().unwrap();
        let basis = open_rooted_canonical_read(&root, CaptureLimits::default())
            .await
            .unwrap();
        std::fs::write(
            root.join("prds/PRD-001-auth.md"),
            "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: New title\n---\n\nNew body.\n",
        )
        .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let old = search_rooted_lexical(&basis, "Auth", 10, &PinnedFilter::default(), deadline)
            .await
            .unwrap();
        assert_eq!(old.hits.len(), 1);
        assert_eq!(old.hits[0].title, "Auth");
        assert!(old.generation_id.is_none());
        assert!(old.hits[0].semantic_state.is_none());
        let filtered = search_rooted_lexical(
            &basis,
            "Auth",
            10,
            &PinnedFilter {
                kind: Some("adr".into()),
                status: None,
            },
            deadline,
        )
        .await
        .unwrap();
        assert!(filtered.hits.is_empty());
        let fresh = open_rooted_canonical_read(&root, CaptureLimits::default())
            .await
            .unwrap();
        let result =
            search_rooted_lexical(&fresh, "New title", 10, &PinnedFilter::default(), deadline)
                .await
                .unwrap();
        assert_eq!(result.hits[0].title, "New title");
        assert!(!root.join("lance").exists());
    }

    #[tokio::test]
    async fn rooted_canonical_read_exposes_fresh_metadata_without_creating_index() {
        let tmp = workspace();
        let root = tmp.path().canonicalize().unwrap();
        let path = root.join("prds/PRD-001-auth.md");
        let basis = open_rooted_canonical_read(&root, CaptureLimits::default())
            .await
            .unwrap();
        std::fs::write(
            &path,
            "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Changed\n---\nchanged\n",
        )
        .unwrap();
        assert_eq!(basis.census().artifact("PRD-001").unwrap().title, "Auth");
        let records = basis.coverage_records().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].title, "Auth");
        assert!(records[0].body.contains("Body."));
        assert!(!basis.is_persisted());
        assert!(basis.config_error().is_none());
        assert!(!root.join("lance").exists());
    }

    #[tokio::test]
    async fn canonical_resolver_preserves_collision_and_alias_candidates() {
        use super::super::capture::{CaptureBudget, capture_canonical_census_at_with_budget};
        use super::super::source_root::OpenedSourceRoot;
        let tmp = workspace();
        let root = tmp.path().canonicalize().unwrap();
        for (name, id, slug, title) in [
            ("PRD-002-a.md", "PRD-002", "prd-shared-key", "First"),
            ("PRD-003-b.md", "PRD-003", "prd-shared-key", "Second"),
        ] {
            std::fs::write(root.join("prds").join(name), format!(
                "---\nid: {id}\nkind: prd\nstatus: draft\ntitle: {title}\nslug: {slug}\n---\nBody\n"
            )).unwrap();
        }
        let request = CaptureRequest::new(&root);
        let mut budget = CaptureBudget::default();
        let opened = OpenedSourceRoot::open_registered(&root, &mut budget).unwrap();
        let canonical = capture_canonical_census_at_with_budget(
            &request,
            CaptureLimits::default(),
            &mut budget,
            &opened,
        )
        .await
        .unwrap();
        let legacy = capture_source(&request, CaptureLimits::default())
            .await
            .unwrap();
        for selector in ["prd-shared-key", "PRD-999"] {
            assert_eq!(
                resolve_canonical_diagnostic_artifact(&canonical, selector),
                resolve_diagnostic_artifact(&legacy, selector),
            );
        }
        assert!(matches!(
            resolve_canonical_diagnostic_artifact(&canonical, "prd-shared-key"),
            Err(crate::artifact::canonical_key::ResolveError::ConflictingCanonicalKey { key, candidates })
                if key == "prd-shared-key" && candidates.len() == 2
        ));
        let alias_root = workspace();
        std::fs::write(
            alias_root.path().join("prds/PRD-004-c.md"),
            "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Alias\nslug: prd-unique-key\n---\nBody\n",
        )
        .unwrap();
        let mut alias_budget = CaptureBudget::default();
        let alias_opened =
            OpenedSourceRoot::open_registered(alias_root.path(), &mut alias_budget).unwrap();
        let alias_capture = capture_canonical_census_at_with_budget(
            &CaptureRequest::new(alias_root.path()),
            CaptureLimits::default(),
            &mut alias_budget,
            &alias_opened,
        )
        .await
        .unwrap();
        assert_eq!(
            resolve_canonical_diagnostic_artifact(&alias_capture, "prd-unique-key")
                .unwrap()
                .unwrap()
                .relative_path,
            std::path::Path::new("prds/PRD-004-c.md"),
        );
        assert!(matches!(
            resolve_canonical_diagnostic_artifact(&alias_capture, "PRD-001"),
            Err(crate::artifact::canonical_key::ResolveError::Ambiguous {
                candidates, ..
            }) if candidates.iter().map(|candidate| candidate.relative_path.as_path()).collect::<Vec<_>>()
                == [
                    std::path::Path::new("prds/PRD-001-auth.md"),
                    std::path::Path::new("prds/PRD-004-c.md"),
                ]
        ));
        std::fs::write(root.join("prds/broken.md"), "---\nid: [unclosed\n").unwrap();
        let mut budget = CaptureBudget::default();
        let opened = OpenedSourceRoot::open_registered(&root, &mut budget).unwrap();
        let incomplete = capture_canonical_census_at_with_budget(
            &request,
            CaptureLimits::default(),
            &mut budget,
            &opened,
        )
        .await
        .unwrap();
        assert!(incomplete.diagnostic_inventory().is_none());
        assert!(matches!(
            resolve_canonical_diagnostic_artifact(&incomplete, "prd-unique-key"),
            Err(crate::artifact::canonical_key::ResolveError::IncompleteCapture { .. })
        ));
    }

    #[tokio::test]
    async fn admission_rejects_input_not_matching_captured_digest() {
        let tmp = workspace();
        let captured = capture_source(&CaptureRequest::new(tmp.path()), CaptureLimits::default())
            .await
            .unwrap();
        let artifact = &captured.artifacts[0];
        let (binding, text) = admitted_binding_and_input(
            &captured,
            &artifact.canonical_key,
            "profile",
            captured.body_prefix_chars,
        )
        .unwrap();
        assert_eq!(
            super::super::sha256_hex(text.as_bytes()),
            binding.input_digest
        );
        assert!(
            admitted_binding_and_input(&captured, &artifact.canonical_key, "profile", 0,).is_none()
        );
    }

    #[tokio::test]
    async fn persisted_read_keeps_original_unknown_frontmatter() {
        resume_admission();
        let tmp = workspace();
        let root = tmp.path().canonicalize().unwrap();
        let path = root.join("prds/PRD-001-auth.md");
        std::fs::write(&path, "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Auth\naffected_files:\n  - before.rs\n---\nBody\n").unwrap();
        let capability = bound_capability(root.clone());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        maintain_index(&capability, CaptureLimits::default(), deadline)
            .await
            .unwrap();
        let read = open_workspace_read(&root, None, CaptureLimits::default())
            .await
            .unwrap();
        assert!(read.is_persisted());
        std::fs::write(&path, "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Auth\naffected_files:\n  - after.rs\n---\nBody\n").unwrap();
        assert_eq!(
            read.captured_frontmatter("PRD-001").unwrap()["affected_files"]
                .as_sequence()
                .unwrap()[0]
                .as_str(),
            Some("before.rs"),
        );
    }

    #[cfg(feature = "semantic-search")]
    #[tokio::test]
    async fn initial_profile_claim_is_absent_or_identical() {
        resume_admission();
        let tmp = workspace();
        let root = tmp.path().canonicalize().unwrap();
        let mut budget = super::super::capture::CaptureBudget::default();
        let opened =
            super::super::source_root::OpenedSourceRoot::open_registered(&root, &mut budget)
                .unwrap();
        let capability = MaintainCapability::from_opened_root(root, opened).unwrap();
        let deadline = || std::time::Instant::now() + std::time::Duration::from_secs(120);
        maintain_index(&capability, CaptureLimits::default(), deadline())
            .await
            .unwrap();
        let first = test_profile(2000);
        let mut other = first.clone();
        other.weights_revision = "different-verified-revision".into();
        assert!(
            claim_initial_embedding_profile(&capability, &first, deadline())
                .await
                .unwrap()
        );
        let committed = storage::read_current(capability.index_root())
            .unwrap()
            .unwrap();
        assert!(
            !claim_initial_embedding_profile(&capability, &first, deadline())
                .await
                .unwrap()
        );
        assert!(matches!(
            claim_initial_embedding_profile(&capability, &other, deadline()).await,
            Err(ConstellationError::ProfileIncompatible { .. })
        ));
        let after = storage::read_current(capability.index_root())
            .unwrap()
            .unwrap();
        assert_eq!(after, committed);
        assert_eq!(
            after.profile_id.as_deref(),
            Some(first.profile_id().as_str())
        );
    }

    #[cfg(feature = "semantic-search")]
    #[tokio::test]
    async fn profile_claim_rejects_source_movement_without_changing_current() {
        resume_admission();
        let tmp = workspace();
        let root = tmp.path().canonicalize().unwrap();
        let mut budget = super::super::capture::CaptureBudget::default();
        let opened =
            super::super::source_root::OpenedSourceRoot::open_registered(&root, &mut budget)
                .unwrap();
        let capability = MaintainCapability::from_opened_root(&root, opened).unwrap();
        let deadline = || std::time::Instant::now() + std::time::Duration::from_secs(120);
        maintain_index(&capability, CaptureLimits::default(), deadline())
            .await
            .unwrap();
        let before = storage::read_current(capability.index_root())
            .unwrap()
            .unwrap();
        let path = root.join("prds/PRD-001-auth.md");
        let changed =
            "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Changed\n---\n\nChanged body.\n";
        std::fs::write(&path, changed).unwrap();
        assert!(matches!(
            claim_initial_embedding_profile(&capability, &test_profile(512), deadline()).await,
            Err(ConstellationError::SourceUnavailable { .. })
        ));
        assert_eq!(
            storage::read_current(capability.index_root())
                .unwrap()
                .unwrap(),
            before
        );
        assert_eq!(std::fs::read_to_string(path).unwrap(), changed);
    }

    #[tokio::test]
    async fn repair_refuses_unknown_transaction_on_repeated_calls() {
        let tmp = workspace();
        let root = tmp.path().canonicalize().unwrap();
        let artifact = root.join("prds/PRD-001-auth.md");
        let before = std::fs::read(&artifact).unwrap();
        let capability = bound_capability(root);
        for _ in 0..2 {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            assert!(
                reconcile_identity_repair(&capability, "missing-transaction", None, deadline)
                    .await
                    .is_err()
            );
            assert_eq!(std::fs::read(&artifact).unwrap(), before);
        }
    }

    #[tokio::test]
    async fn ordinary_mutation_guard_checks_full_census_without_current() {
        let tmp = workspace();
        let root = tmp.path().canonicalize().unwrap();
        let guard = crate::workspace::acquire_workspace_lock(&root)
            .await
            .unwrap();
        assert!(ensure_ordinary_mutation_allowed(&root).is_ok());
        let original = root.join("prds/PRD-001-auth.md");
        let duplicate = root.join("prds/PRD-001-copy.md");
        std::fs::copy(&original, &duplicate).unwrap();
        assert!(matches!(
            ensure_ordinary_mutation_allowed(&root),
            Err(ConstellationError::SourceUnavailable { .. })
        ));
        match resolve_workspace_selector_with_permit(&root, &guard, "PRD-001")
            .await
            .unwrap_err()
        {
            ConstellationError::Resolve(
                crate::artifact::canonical_key::ResolveError::ConflictingCanonicalKey {
                    candidates,
                    ..
                },
            ) => {
                assert_eq!(candidates.len(), 2);
                assert!(candidates.iter().all(|candidate| candidate.title == "Auth"));
            }
            error => panic!("expected selector conflict with candidates, got {error:?}"),
        }
        let complete_census = capture_full_workspace_with_permit(&root, &guard)
            .await
            .unwrap();
        assert_eq!(complete_census.conflict_artifacts.len(), 2);
        assert_eq!(
            complete_census
                .conflict_artifacts
                .iter()
                .map(|artifact| artifact.relative_path.as_str())
                .collect::<std::collections::BTreeSet<_>>(),
            ["prds/PRD-001-auth.md", "prds/PRD-001-copy.md",]
                .into_iter()
                .collect(),
        );
        assert!(complete_census.diagnostic_inventory().is_some());
        assert!(
            open_workspace_read_with_permit(&root, &guard)
                .await
                .is_err()
        );
        std::fs::remove_file(&duplicate).unwrap();
        std::fs::write(root.join("prds/PRD-002-invalid.md"), b"\xff\xfe").unwrap();
        assert!(ensure_ordinary_mutation_allowed(&root).is_err());
        assert!(
            capture_full_workspace_with_permit(&root, &guard)
                .await
                .is_err()
        );
        assert!(
            resolve_workspace_selector_with_permit(&root, &guard, "PRD-001")
                .await
                .is_err()
        );
        drop(guard);
    }

    #[tokio::test]
    async fn workspace_read_permit_is_bound_and_does_not_relock() {
        let first = workspace();
        let second = workspace();
        let root = first.path().canonicalize().unwrap();
        let other = second.path().canonicalize().unwrap();
        let guard = crate::workspace::acquire_workspace_lock(&root)
            .await
            .unwrap();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            open_workspace_read_with_permit(&root, &guard),
        )
        .await
        .expect("read under a held guard must not wait for another lock");
        assert!(result.is_ok());
        assert!(
            open_workspace_read_with_permit(&other, &guard)
                .await
                .is_err()
        );
    }

    async fn pending_real_collision_repair() -> (
        TempDir,
        MaintainCapability,
        crate::artifact::identity_repair::Census,
        crate::artifact::identity_repair::RepairPlan,
        crate::artifact::identity_repair::ApplyOutcome,
    ) {
        use crate::artifact::identity_repair::{
            ReferenceDecision, apply_repair_plan, build_repair_plan, census_workspace,
        };
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let workspace = crate::workspace::init::init_workspace(&root, "repair-test").unwrap();
        let capability = bound_capability(workspace.clone());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        // The old pin contains one would-be claimant; after the second arrives
        // it is not a valid representative of the restored collision.
        std::fs::write(
            workspace.join("prds/PRD-001-a.md"),
            "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: First\n---\n\nFirst body.\n",
        )
        .unwrap();
        maintain_index(&capability, CaptureLimits::default(), deadline)
            .await
            .unwrap();
        for (path, content) in [
            (
                "prds/PRD-001-a.md",
                "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: First\n---\n\nFirst body.\n",
            ),
            (
                "prds/PRD-001-b.md",
                "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Second\n---\n\nSecond body.\n",
            ),
            (
                "prds/PRD-002.md",
                "---\nid: PRD-002\nkind: prd\nstatus: draft\ntitle: Other\n---\n\nOther body.\n",
            ),
            (
                "evidence/EVID-001.md",
                "---\nid: EVID-001\nkind: evidence\nstatus: draft\ntitle: Evidence\nlinks:\n- target: PRD-001\n  relation: informs\n---\n\nEvidence body.\n",
            ),
        ] {
            std::fs::write(workspace.join(path), content).unwrap();
        }
        let census = census_workspace(&workspace).unwrap();
        let decisions = [ReferenceDecision {
            source_path: "evidence/EVID-001.md".to_string(),
            occurrence: Some(0),
            source_sha256: Some(
                census
                    .documents
                    .iter()
                    .find(|doc| doc.relative_path == "evidence/EVID-001.md")
                    .unwrap()
                    .hashes
                    .file_sha256
                    .clone(),
            ),
            field: "links".to_string(),
            from: "PRD-001".to_string(),
            target_path: "prds/PRD-001-b.md".to_string(),
        }];
        let plan = build_repair_plan(&workspace, &census, &decisions).unwrap();
        assert_eq!(plan.sources.len(), 2);
        let outcome = apply_repair_plan(&workspace, &plan).unwrap();
        (tmp, capability, census, plan, outcome)
    }

    #[tokio::test]
    async fn real_apply_pending_reconciles_exact_graph_and_unblocks_writes() {
        use crate::artifact::identity_repair::{JournalStatus, inspect_repair_journal};
        let (_tmp, capability, census, plan, outcome) = pending_real_collision_repair().await;
        let workspace = capability.workspace();
        assert_eq!(
            outcome.status,
            JournalStatus::CanonicalCommittedIndexPending
        );
        assert!(
            crate::workspace::acquire_workspace_lock(workspace)
                .await
                .is_err()
        );

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        reconcile_identity_repair(&capability, &outcome.transaction_id, None, deadline)
            .await
            .unwrap();
        assert_eq!(
            inspect_repair_journal(workspace, &outcome.transaction_id)
                .unwrap()
                .status,
            JournalStatus::CanonicalCommitted,
        );
        let graph = list_pinned_graph(capability.index_root()).await.unwrap();
        let expected_keys: std::collections::BTreeSet<_> = census
            .documents
            .iter()
            .map(|document| {
                plan.sources
                    .iter()
                    .find(|source| source.relative_path == document.relative_path)
                    .map_or_else(
                        || document.canonical_key.clone(),
                        |source| source.new_key.clone(),
                    )
            })
            .collect();
        let actual_keys: std::collections::BTreeSet<_> =
            graph.nodes.iter().map(|node| node.0.clone()).collect();
        assert_eq!(graph.nodes.len(), expected_keys.len());
        assert_eq!(actual_keys, expected_keys);
        let evidence_key = census
            .documents
            .iter()
            .find(|document| document.relative_path == "evidence/EVID-001.md")
            .unwrap()
            .canonical_key
            .clone();
        let target = plan
            .sources
            .iter()
            .find(|source| source.relative_path == "prds/PRD-001-b.md")
            .unwrap()
            .new_key
            .clone();
        assert_eq!(
            graph.edges,
            vec![(evidence_key, target, "informs".to_string())]
        );

        let guard = crate::workspace::acquire_workspace_lock(workspace)
            .await
            .unwrap();
        let path = workspace.join("prds/PRD-002.md");
        std::fs::write(&path, "---\nid: PRD-002\nkind: prd\nstatus: draft\ntitle: Changed\n---\n\nEdited after repair.\n").unwrap();
        drop(guard);
        assert!(
            std::fs::read_to_string(path)
                .unwrap()
                .contains("Edited after repair.")
        );
    }

    #[tokio::test]
    async fn real_apply_external_change_refuses_then_retry_finishes() {
        use crate::artifact::identity_repair::{JournalStatus, inspect_repair_journal};
        let (_tmp, capability, _census, _plan, outcome) = pending_real_collision_repair().await;
        let workspace = capability.workspace();
        let path = workspace.join("prds/PRD-001-a.md");
        let postimage = std::fs::read(&path).unwrap();
        std::fs::write(&path, b"external unrelated edit").unwrap();
        for _ in 0..2 {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
            assert!(
                reconcile_identity_repair(&capability, &outcome.transaction_id, None, deadline)
                    .await
                    .is_err()
            );
            assert_eq!(std::fs::read(&path).unwrap(), b"external unrelated edit");
            assert_eq!(
                inspect_repair_journal(workspace, &outcome.transaction_id)
                    .unwrap()
                    .status,
                JournalStatus::CanonicalCommittedIndexPending
            );
            assert!(
                crate::workspace::acquire_workspace_lock(workspace)
                    .await
                    .is_err()
            );
        }
        std::fs::write(&path, &postimage).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        reconcile_identity_repair(&capability, &outcome.transaction_id, None, deadline)
            .await
            .unwrap();
        assert_eq!(
            inspect_repair_journal(workspace, &outcome.transaction_id)
                .unwrap()
                .status,
            JournalStatus::CanonicalCommitted
        );
        assert!(
            crate::workspace::acquire_workspace_lock(workspace)
                .await
                .is_ok()
        );
        assert!(
            reconcile_identity_repair(&capability, &outcome.transaction_id, None, deadline)
                .await
                .is_err()
        );
        assert_eq!(
            inspect_repair_journal(workspace, &outcome.transaction_id)
                .unwrap()
                .status,
            JournalStatus::CanonicalCommitted
        );
    }

    #[tokio::test]
    async fn real_rollback_publishes_diagnostics_and_allows_a_new_repair() {
        use crate::artifact::identity_repair::{
            JournalStatus, ReferenceDecision, apply_repair_plan, build_repair_plan,
            census_workspace, inspect_repair_journal, rollback_repair,
        };
        let (_tmp, capability, _census, _plan, outcome) = pending_real_collision_repair().await;
        let workspace = capability.workspace();
        let rollback = rollback_repair(workspace, &outcome.transaction_id).unwrap();
        assert_eq!(rollback.status, JournalStatus::RolledBackIndexPending);
        let before = std::fs::read(workspace.join("prds/PRD-001-a.md")).unwrap();
        assert!(
            crate::workspace::acquire_workspace_lock(workspace)
                .await
                .is_err()
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        let result =
            reconcile_identity_repair(&capability, &outcome.transaction_id, None, deadline)
                .await
                .unwrap();
        let RepairReconcileOutcome::RollbackDiagnostic {
            proof,
            conflicts,
            semantic,
        } = result
        else {
            panic!("colliding rollback must be diagnostic, not healthy");
        };
        assert!(matches!(
            semantic,
            SemanticRecoveryState::BlockedByIdentityConflicts
        ));
        assert_eq!(conflicts.len(), 2);
        assert_eq!(conflicts[0].relative_path, "prds/PRD-001-a.md");
        assert_eq!(conflicts[1].relative_path, "prds/PRD-001-b.md");
        assert_eq!(conflicts[0].canonical_key, conflicts[1].canonical_key);
        assert_eq!(
            inspect_repair_journal(workspace, &outcome.transaction_id)
                .unwrap()
                .status,
            JournalStatus::RolledBack
        );
        assert_eq!(
            std::fs::read(workspace.join("prds/PRD-001-a.md")).unwrap(),
            before
        );
        let descriptor = storage::read_current(capability.index_root())
            .unwrap()
            .unwrap();
        let manifest = storage::read_manifest(capability.index_root(), &descriptor).unwrap();
        assert_eq!(manifest.generation_id, proof.generation_id);
        assert_eq!(manifest.conflict_inventory, conflicts);
        assert!(manifest.is_diagnostic());
        assert!(
            manifest
                .identity_retirements
                .get(&conflicts[0].canonical_key)
                .copied()
                .unwrap_or(0)
                >= 1
        );
        assert!(manifest.pending_jobs.is_empty());
        assert_eq!(manifest.semantic_blocked_paths.len(), 4);
        let table = super::super::lance_tables::open_table_at_version(
            capability.index_root(),
            &marker_for(&manifest),
            "artifacts",
            manifest.table_versions.artifacts,
        )
        .await
        .unwrap();
        let mut served = Vec::new();
        for batch in table.query_batches().await.unwrap() {
            let keys = batch
                .column_by_name("canonical_key")
                .unwrap()
                .as_any()
                .downcast_ref::<arrow_array::StringArray>()
                .unwrap();
            served.extend(keys.iter().map(|key| key.unwrap().to_string()));
        }
        assert_eq!(served.len(), 2);
        assert!(
            !served.contains(&conflicts[0].canonical_key),
            "a prior winner must not survive quarantine"
        );
        assert!(list_pinned_graph(capability.index_root()).await.is_err());
        assert!(
            list_pinned_documents(capability.index_root(), 0, 100)
                .await
                .is_err()
        );
        let pinned = get_pinned_artifact(capability.index_root(), &conflicts[0].canonical_key)
            .await
            .unwrap();
        match pinned.result.unwrap_err() {
            crate::artifact::canonical_key::ResolveError::ConflictingCanonicalKey {
                candidates,
                ..
            } => {
                assert_eq!(candidates.len(), 2);
                assert_eq!(candidates[0].title, "First");
                assert_eq!(candidates[1].title, "Second");
                assert_eq!(
                    candidates[0].relative_path,
                    std::path::Path::new("prds/PRD-001-a.md")
                );
                assert_eq!(
                    candidates[1].relative_path,
                    std::path::Path::new("prds/PRD-001-b.md")
                );
            }
            error => panic!("expected structured conflicting key, got {error:?}"),
        }
        let strict = super::super::federation::federated_get(
            &[super::super::federation::SourceSpec::new(workspace)],
            &conflicts[0].canonical_key,
            super::super::federation::QueryMode::Strict,
        )
        .await
        .expect("a captured identity conflict must remain a typed resolution result");
        assert!(!strict.read.partial);
        assert!(strict.read.failures.is_empty());
        assert_eq!(strict.read.sources.len(), 1);
        assert!(!strict.read.sources[0].source_id.is_empty());
        let source_prefix = std::path::Path::new(&strict.read.sources[0].source_id);
        match strict.result {
            super::super::federation::FederatedGetResult::ResolveError(
                crate::artifact::canonical_key::ResolveError::ConflictingCanonicalKey {
                    key,
                    candidates,
                },
            ) => {
                assert_eq!(key, conflicts[0].canonical_key);
                assert_eq!(candidates.len(), 2);
                for (title, relative_path) in [
                    ("First", "prds/PRD-001-a.md"),
                    ("Second", "prds/PRD-001-b.md"),
                ] {
                    assert!(
                        candidates.iter().any(|candidate| {
                            candidate.canonical_key == key
                                && candidate.title == title
                                && candidate.relative_path.strip_prefix(source_prefix).ok()
                                    == Some(std::path::Path::new(relative_path))
                        }),
                        "missing source-qualified conflict {relative_path}: {candidates:?}"
                    );
                }
            }
            other => panic!("expected a typed rollback identity conflict, got {other:?}"),
        }
        let unique = get_pinned_artifact(capability.index_root(), "PRD-002")
            .await
            .unwrap();
        assert!(!unique.source_set_digest.is_empty());
        let unique = unique.result.unwrap().unwrap();
        assert_eq!(unique.title, "Other");
        let guard = crate::workspace::acquire_workspace_lock(workspace)
            .await
            .unwrap();
        assert!(ensure_ordinary_mutation_allowed(workspace).is_err());
        drop(guard);
        let captured = capture_source(&CaptureRequest::new(workspace), CaptureLimits::default())
            .await
            .unwrap();
        match resolve_diagnostic_artifact(&captured, &conflicts[0].canonical_key).unwrap_err() {
            crate::artifact::canonical_key::ResolveError::ConflictingCanonicalKey {
                candidates,
                ..
            } => {
                assert_eq!(candidates.len(), 2);
                assert_eq!(candidates[0].title, "First");
                assert_eq!(candidates[1].title, "Second");
            }
            error => panic!("expected complete conflict candidates, got {error:?}"),
        }

        // Terminal journal removes only the transaction barrier. The next
        // preserve-all plan still uses the full collision census and reviewed edge.
        let census = census_workspace(workspace).unwrap();
        let decision = [ReferenceDecision {
            source_path: "evidence/EVID-001.md".into(),
            field: "links".into(),
            occurrence: Some(0),
            source_sha256: Some(
                census
                    .documents
                    .iter()
                    .find(|doc| doc.relative_path == "evidence/EVID-001.md")
                    .unwrap()
                    .hashes
                    .file_sha256
                    .clone(),
            ),
            from: "PRD-001".into(),
            target_path: "prds/PRD-001-b.md".into(),
        }];
        let plan = build_repair_plan(workspace, &census, &decision).unwrap();
        let next = apply_repair_plan(workspace, &plan).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        assert!(matches!(
            reconcile_identity_repair(&capability, &next.transaction_id, None, deadline)
                .await
                .unwrap(),
            RepairReconcileOutcome::Healthy(_)
        ));
        assert_eq!(
            inspect_repair_journal(workspace, &next.transaction_id)
                .unwrap()
                .status,
            JournalStatus::CanonicalCommitted
        );
        let graph = list_pinned_graph(capability.index_root()).await.unwrap();
        assert_eq!(graph.nodes.len(), 4);
        assert_eq!(graph.edges.len(), 1);
    }

    #[tokio::test]
    async fn rollback_collision_with_unreadable_source_remains_pending_until_fixed() {
        use crate::artifact::identity_repair::{
            JournalStatus, inspect_repair_journal, rollback_repair,
        };
        let (_tmp, capability, _census, _plan, outcome) = pending_real_collision_repair().await;
        let workspace = capability.workspace();
        rollback_repair(workspace, &outcome.transaction_id).unwrap();
        let previous = storage::read_current(capability.index_root())
            .unwrap()
            .unwrap();
        let invalid = workspace.join("prds/PRD-003-invalid.md");
        std::fs::write(&invalid, b"\xff\xfe").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        assert!(
            reconcile_identity_repair(&capability, &outcome.transaction_id, None, deadline)
                .await
                .is_err()
        );
        assert_eq!(
            storage::read_current(capability.index_root())
                .unwrap()
                .unwrap(),
            previous
        );
        assert_eq!(
            inspect_repair_journal(workspace, &outcome.transaction_id)
                .unwrap()
                .status,
            JournalStatus::RolledBackIndexPending
        );
        assert_eq!(std::fs::read(&invalid).unwrap(), b"\xff\xfe");
        std::fs::remove_file(&invalid).unwrap();
        assert!(matches!(
            reconcile_identity_repair(&capability, &outcome.transaction_id, None, deadline)
                .await
                .unwrap(),
            RepairReconcileOutcome::RollbackDiagnostic { .. }
        ));
    }

    #[cfg(feature = "test-helpers")]
    #[tokio::test]
    async fn diagnostic_crash_child() {
        let Ok(workspace) = std::env::var("FORGEPLAN_DIAGNOSTIC_CRASH_WORKSPACE") else {
            return;
        };
        let transaction = std::env::var("FORGEPLAN_DIAGNOSTIC_CRASH_TRANSACTION").unwrap();
        let capability = bound_capability(std::path::PathBuf::from(workspace));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        let _ = reconcile_identity_repair(&capability, &transaction, None, deadline).await;
        panic!("fault child must be killed at the acknowledged CURRENT barrier");
    }

    #[cfg(feature = "test-helpers")]
    #[tokio::test]
    async fn diagnostic_publication_crash_retries_from_real_pending_journal() {
        use crate::artifact::identity_repair::{
            JournalStatus, inspect_repair_journal, rollback_repair,
        };
        use std::io::BufRead;
        let (_tmp, capability, _census, _plan, outcome) = pending_real_collision_repair().await;
        let workspace = capability.workspace();
        rollback_repair(workspace, &outcome.transaction_id).unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let token = "diagnostic-rollback-crash";
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("constellation::facade::tests::diagnostic_crash_child")
            .arg("--nocapture")
            .env("FORGEPLAN_DIAGNOSTIC_CRASH_WORKSPACE", workspace)
            .env(
                "FORGEPLAN_DIAGNOSTIC_CRASH_TRANSACTION",
                &outcome.transaction_id,
            )
            .env(
                super::super::fault_barrier::ENV_ENDPOINT,
                listener.local_addr().unwrap().to_string(),
            )
            .env(super::super::fault_barrier::ENV_TOKEN, token)
            .env(super::super::fault_barrier::ENV_STAGE, "after_current_ack")
            .spawn()
            .unwrap();
        let until = std::time::Instant::now() + std::time::Duration::from_secs(120);
        let stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(
                        child.try_wait().unwrap().is_none(),
                        "fault child exited before publication"
                    );
                    assert!(
                        std::time::Instant::now() < until,
                        "fault child did not reach publication"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Err(error) => panic!("fault listener failed: {error}"),
            }
        };
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .unwrap();
        let mut line = String::new();
        std::io::BufReader::new(stream)
            .read_line(&mut line)
            .unwrap();
        let message: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(message["token"], token);
        assert_eq!(message["stage"], "after_current_ack");
        child.kill().unwrap();
        child.wait().unwrap();

        assert_eq!(
            inspect_repair_journal(workspace, &outcome.transaction_id)
                .unwrap()
                .status,
            JournalStatus::RolledBackIndexPending
        );
        let descriptor = storage::read_current(capability.index_root())
            .unwrap()
            .unwrap();
        assert!(
            storage::read_manifest(capability.index_root(), &descriptor)
                .unwrap()
                .is_diagnostic()
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        assert!(matches!(
            reconcile_identity_repair(&capability, &outcome.transaction_id, None, deadline)
                .await
                .unwrap(),
            RepairReconcileOutcome::RollbackDiagnostic { .. }
        ));
        assert_eq!(
            inspect_repair_journal(workspace, &outcome.transaction_id)
                .unwrap()
                .status,
            JournalStatus::RolledBack
        );
    }

    #[tokio::test]
    async fn changed_edge_after_publication_is_not_a_matching_pin() {
        let tmp = workspace();
        let root = tmp.path().canonicalize().unwrap();
        let path = root.join("prds/PRD-001-auth.md");
        let source = |target: &str| {
            format!(
                "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Auth\nlinks:\n  - target: {target}\n    relation: refines\n---\n\nBody.\n"
            )
        };
        std::fs::write(&path, source("ADR-002")).unwrap();
        let capability = bound_capability(root.clone());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        let (published, _) = maintain_index(&capability, CaptureLimits::default(), deadline)
            .await
            .unwrap();
        let marker = marker_for(&published.manifest);
        let reader = super::super::lance_tables::open_table_at_version(
            capability.index_root(),
            &marker,
            "relations",
            published
                .descriptor
                .effective_relations_version(&published.manifest)
                .unwrap(),
        )
        .await
        .unwrap();
        let original = super::super::publisher::capture_under_workspace_lock(
            &root,
            CaptureLimits::default(),
            Some(Arc::clone(&published.manifest)),
        )
        .await
        .unwrap();
        assert!(verify_captured_edges(&reader, &original).await.is_ok());
        std::fs::write(&path, source("ADR-003")).unwrap();
        let changed = super::super::publisher::capture_under_workspace_lock(
            &root,
            CaptureLimits::default(),
            Some(Arc::clone(&published.manifest)),
        )
        .await
        .unwrap();
        assert_eq!(
            original.artifacts[0].outgoing.len(),
            changed.artifacts[0].outgoing.len()
        );
        let expected: BTreeMap<_, _> = published
            .manifest
            .source_entries
            .iter()
            .map(|entry| (entry.canonical_key.clone(), entry.source_digest.clone()))
            .collect();
        let sections = super::super::publisher::SectionsExpectation {
            version: published.manifest.table_versions.sections,
            digests: published
                .manifest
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
        assert!(
            super::super::publisher::verify_staged(&super::super::publisher::VerificationRequest {
                index_root: capability.index_root(),
                marker: &marker,
                expected_version: published.manifest.table_versions.artifacts,
                expected: &expected,
                expected_relations_version: published.manifest.table_versions.relations,
                expected_edges: 1,
                expected_capture: Some(&original),
                expected_sections: &sections,
            },)
            .await
            .is_ok()
        );
        assert!(
            super::super::publisher::verify_staged(&super::super::publisher::VerificationRequest {
                index_root: capability.index_root(),
                marker: &marker,
                expected_version: published.manifest.table_versions.artifacts,
                expected: &expected,
                expected_relations_version: published.manifest.table_versions.relations,
                expected_edges: 1,
                expected_capture: Some(&changed),
                expected_sections: &sections,
            },)
            .await
            .is_err()
        );
        assert!(verify_captured_edges(&reader, &changed).await.is_err());
    }

    async fn capture(root: &Path) -> Arc<CapturedSourceView> {
        Arc::new(
            capture_source(&CaptureRequest::new(root), CaptureLimits::default())
                .await
                .unwrap(),
        )
    }

    /// The index root this fixture writes into, canonicalised.
    ///
    /// `TempDir::new()` lands under macOS `/var`, which is a symlink to
    /// `/private/var`. The durability barrier refuses a symlinked index-root
    /// component on purpose — two spellings of one index would mean two physical
    /// owners — so the fixture must hand the barrier the physical path, the same
    /// rule `MaintainCapability::for_strict_maintenance` applies to callers.
    fn index_root(tmp: &TempDir) -> std::path::PathBuf {
        tmp.path().canonicalize().unwrap().join("lance")
    }

    fn barrier_for(
        root: &std::path::Path,
    ) -> std::sync::Arc<dyn super::super::durability::PlatformDurability> {
        let (_support, barrier, diagnostic) = super::super::durability::platform_barrier(root);
        assert!(diagnostic.is_none());
        barrier.expect("a supported root gets a barrier")
    }

    fn manifest_for(captured: &CapturedSourceView, generation_id: &str) -> GenerationManifest {
        GenerationManifest::from_capture(captured, generation_id, TableVersions::new(1, 1, 1))
    }

    async fn published_read_fixture(
        tmp: &TempDir,
    ) -> (Arc<CapturedSourceView>, Arc<GenerationManifest>) {
        resume_admission();
        let capability = bound_capability(tmp.path().canonicalize().unwrap());
        let (published, _) = maintain_index(
            &capability,
            CaptureLimits::default(),
            std::time::Instant::now() + std::time::Duration::from_secs(120),
        )
        .await
        .unwrap();
        (capture(capability.workspace()).await, published.manifest)
    }

    #[tokio::test]
    async fn no_pointer_yields_an_ephemeral_view_and_creates_nothing() {
        let tmp = workspace();
        let captured = capture(tmp.path()).await;
        let before = listing(tmp.path());

        let view = ensure_read_view(tmp.path(), Arc::clone(&captured))
            .await
            .unwrap();

        assert!(!view.is_persisted());
        assert_eq!(view.snapshot_id(), captured.snapshot_id);
        assert_eq!(
            listing(tmp.path()),
            before,
            "a read must not create a pointer, a marker or a lock"
        );
    }

    /// A workspace with no index at all is not migrated — this is the case that
    /// protects every pre-Constellation workspace, and a branch that answered
    /// `true` here would send all of them to an index that does not exist.
    #[tokio::test]
    async fn a_workspace_without_an_index_is_not_migrated() {
        let tmp = workspace();
        assert!(
            !workspace_is_migrated(tmp.path()),
            "no PROTOCOL.json and no CURRENT means no Constellation index"
        );
    }

    /// Once `maintain_index` has published, the same workspace is migrated.
    ///
    /// The fixture is the real publisher rather than a hand-written marker, so
    /// this pins the state the branch reads rather than the shape of the file.
    #[tokio::test]
    async fn a_published_workspace_is_migrated() {
        let tmp = workspace();
        let capability = bound_capability(tmp.path().canonicalize().unwrap());
        maintain_index(
            &capability,
            CaptureLimits::default(),
            std::time::Instant::now() + std::time::Duration::from_secs(120),
        )
        .await
        .unwrap();

        assert!(
            workspace_is_migrated(tmp.path()),
            "a published generation is a migrated workspace"
        );
    }

    /// A `PROTOCOL.json` that does not parse still means "Constellation index",
    /// not "legacy index".
    ///
    /// This is the judgement call the branch turns on: the marker exists, so
    /// the index claims Constellation and simply cannot say what it published.
    /// Reporting `false` would route a damaged workspace to the legacy writer,
    /// which would then create tables beside the ones already there.
    #[tokio::test]
    async fn a_damaged_marker_still_counts_as_migrated() {
        let tmp = workspace();
        let marker_path = index_root(&tmp).join(super::super::storage::PROTOCOL_RELATIVE_PATH);
        std::fs::create_dir_all(marker_path.parent().unwrap()).unwrap();
        std::fs::write(&marker_path, b"{ this is not json").unwrap();

        assert!(
            workspace_is_migrated(tmp.path()),
            "an unparseable marker must not be read as 'no Constellation index'"
        );
    }

    /// A `CURRENT` pointer alone is enough. The marker is derived state, so a
    /// workspace that lost it still published something — and the read path must
    /// not fall back to the legacy store for it.
    ///
    /// The descriptor is built through [`CurrentDescriptor`]'s own serde rather
    /// than hand-written JSON, so this fails loudly if the descriptor gains a
    /// required field instead of quietly testing a shape nothing produces.
    #[tokio::test]
    async fn a_current_pointer_without_a_marker_counts_as_migrated() {
        let tmp = workspace();
        let root = index_root(&tmp);
        std::fs::create_dir_all(&root).unwrap();

        let descriptor: CurrentDescriptor = serde_json::from_value(serde_json::json!({
            "format_version": super::super::FORMAT_VERSION,
            "index_epoch": 1,
            "checkout_id": "ck",
            "generation_id": "gen-x",
            "owner_epoch": 1,
            "source_set_digest": "d",
            "config_digest": "c",
            "profile_id": null,
            "evaluated_at": "2026-01-01T00:00:00Z",
            "manifest_path": "generations/gen-x.json",
            "manifest_sha256": "0",
        }))
        .expect("the descriptor is complete");
        std::fs::write(
            root.join(super::super::storage::CURRENT_FILE_NAME),
            serde_json::to_vec(&descriptor).unwrap(),
        )
        .unwrap();

        assert!(
            super::super::storage::read_marker(&root)
                .map(|state| matches!(state, IndexProtocolState::Uninitialized))
                .unwrap_or(false),
            "precondition: the marker really is absent, so CURRENT is the only evidence"
        );
        assert!(
            workspace_is_migrated(tmp.path()),
            "a published generation is proof of migration even without the marker"
        );
    }

    #[tokio::test]
    async fn a_matching_pointer_yields_the_persisted_generation() {
        let tmp = workspace();
        let (captured, manifest) = published_read_fixture(&tmp).await;

        let view = ensure_read_view(tmp.path(), Arc::clone(&captured))
            .await
            .unwrap();
        assert!(view.is_persisted());
        assert_eq!(view.snapshot_id(), manifest.generation_id);
        assert_eq!(view.coverage().read, captured.entries.len());
    }

    #[tokio::test]
    async fn a_persisted_view_holds_its_generation_against_gc_until_it_is_dropped() {
        let tmp = workspace();
        let root = index_root(&tmp);
        let (captured, manifest) = published_read_fixture(&tmp).await;

        let view = ensure_read_view(tmp.path(), Arc::clone(&captured))
            .await
            .unwrap();
        assert_eq!(
            view.pinned_versions(),
            Some((
                manifest.table_versions.artifacts,
                manifest.table_versions.relations,
                manifest.table_versions.sections,
            )),
            "the versions a reader serves are exactly the triple the manifest pinned; CURRENT \
             carries no second copy of them"
        );

        // GC runs while the view is alive. The view holds a shared lock on the
        // manifest, so this generation is protected for that reason — and the
        // reason is the point: it is the reader, not a lease file, that keeps
        // the generation it is answering from alive.
        let report = super::super::generations::gc_generations(&root, 0)
            .await
            .unwrap();
        assert!(
            report.removed_manifests.is_empty(),
            "a live read view must protect the generation it answers from: {:?}",
            report.removed_manifests
        );
        assert!(
            report
                .protected
                .iter()
                .any(|(id, why)| id == &manifest.generation_id && why.starts_with("pinned:")),
            "the protection must be the reader's, not merely `current`: {:?}",
            report.protected
        );
        assert!(
            root.join(CurrentDescriptor::manifest_relative_path(
                &manifest.generation_id
            ))
            .exists()
        );

        // The pin is released with the view. The generation is still CURRENT,
        // so it stays for that reason now, with no lease or timeout involved.
        drop(view);
        let report = super::super::generations::gc_generations(&root, 0)
            .await
            .unwrap();
        assert!(
            !report
                .protected
                .iter()
                .any(|(id, why)| id == &manifest.generation_id && why.starts_with("pinned:")),
            "dropping the reader must release its pin, or a long-lived server would pin every \
             generation it ever read: {:?}",
            report.protected
        );
        assert!(
            root.join(CurrentDescriptor::manifest_relative_path(
                &manifest.generation_id
            ))
            .exists()
        );
    }

    #[tokio::test]
    async fn a_moved_source_yields_an_ephemeral_view_rather_than_a_stale_one() {
        let tmp = workspace();
        let _ = published_read_fixture(&tmp).await;

        // The canonical source moves after publication.
        std::fs::write(
            tmp.path().join("prds").join("PRD-001-auth.md"),
            "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Auth\n---\n\nDifferent.\n",
        )
        .unwrap();
        let fresh = capture(&tmp.path().canonicalize().unwrap()).await;

        let view = ensure_read_view(tmp.path(), Arc::clone(&fresh))
            .await
            .unwrap();
        assert!(
            !view.is_persisted(),
            "serving gen-1 here would answer from bytes that no longer exist"
        );
        assert_eq!(view.snapshot_id(), fresh.snapshot_id);
        assert_eq!(view.source_set_digest(), fresh.source_set_digest);
    }

    #[tokio::test]
    async fn a_pointer_whose_manifest_is_missing_is_unavailable_not_ephemeral() {
        let tmp = workspace();
        let root = index_root(&tmp);
        let barrier = barrier_for(&root);
        let captured = capture(tmp.path()).await;
        let manifest = manifest_for(&captured, "gen-1");
        let sha =
            super::super::storage::write_generation_manifest(&root, &manifest, barrier.as_ref())
                .unwrap();
        let descriptor = super::super::storage::descriptor_for(&manifest, 7, &sha, None);
        super::super::storage::publish_current(&root, &descriptor, barrier.as_ref()).unwrap();

        // The pointer survives; the manifest it names does not.
        std::fs::remove_file(root.join("generations").join("gen-1.json")).unwrap();

        std::fs::write(tmp.path().join("prds/PRD-001-auth.md"), "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Changed\n---\n\nChanged while the manifest is missing.\n").unwrap();
        let captured = capture(tmp.path()).await;
        let err = ensure_read_view(tmp.path(), Arc::clone(&captured))
            .await
            .unwrap_err();
        assert_eq!(
            err.code(),
            crate::constellation::DiagnosticCode::IndexGenerationUnavailable,
            "an unreadable pointer is a fact about the index, not a first run"
        );
    }

    #[tokio::test]
    async fn a_pointer_whose_manifest_checksum_disagrees_is_unavailable() {
        let tmp = workspace();
        let root = index_root(&tmp);
        let barrier = barrier_for(&root);
        let captured = capture(tmp.path()).await;
        let manifest = manifest_for(&captured, "gen-1");
        let sha =
            super::super::storage::write_generation_manifest(&root, &manifest, barrier.as_ref())
                .unwrap();
        let descriptor = super::super::storage::descriptor_for(&manifest, 7, &sha, None);
        super::super::storage::publish_current(&root, &descriptor, barrier.as_ref()).unwrap();

        // Mutate the manifest behind the pointer's back.
        let path = root.join("generations").join("gen-1.json");
        let mut text = std::fs::read_to_string(&path).unwrap();
        text.push('\n');
        std::fs::write(&path, text).unwrap();
        std::fs::write(tmp.path().join("prds/PRD-001-auth.md"), "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Changed\n---\n\nChanged while the manifest is corrupt.\n").unwrap();
        let captured = capture(tmp.path()).await;

        let err = ensure_read_view(tmp.path(), Arc::clone(&captured))
            .await
            .unwrap_err();
        assert_eq!(
            err.code(),
            crate::constellation::DiagnosticCode::IndexGenerationUnavailable
        );
    }

    #[tokio::test]
    async fn open_pinned_view_returns_the_exact_versions_and_refuses_a_half_pair() {
        let tmp = workspace();
        let root = index_root(&tmp);
        let barrier = barrier_for(&root);
        let captured = capture(tmp.path()).await;
        let manifest = manifest_for(&captured, "gen-9");
        let sha =
            super::super::storage::write_generation_manifest(&root, &manifest, barrier.as_ref())
                .unwrap();
        let descriptor = super::super::storage::descriptor_for(&manifest, 3, &sha, None);

        let pinned = open_pinned_view(&root, &descriptor).unwrap();
        assert_eq!(pinned.artifacts_version, 1);
        assert_eq!(pinned.relations_version, 1);
        assert_eq!(pinned.manifest.generation_id, "gen-9");
        assert_eq!(pinned.descriptor.owner_epoch, 3);

        // A descriptor naming a different generation than its manifest.
        let mut wrong = descriptor.clone();
        wrong.generation_id = "gen-8".to_string();
        let err = open_pinned_view(&root, &wrong).unwrap_err();
        assert_eq!(
            err.code(),
            crate::constellation::DiagnosticCode::IndexGenerationUnavailable
        );
    }

    #[tokio::test]
    async fn a_generation_naming_only_one_table_is_never_served_as_a_pair() {
        let tmp = workspace();
        let root = index_root(&tmp);
        let barrier = barrier_for(&root);
        let captured = capture(tmp.path()).await;
        let manifest = manifest_for(&captured, "gen-10");
        // One leg of the triple is version 0: never committed, never coherent.
        // The relations leg is the one refused here, because a generation that
        // never published sections is a legitimate `semantic_unavailable`
        // state and only a missing *pair* can prove it is being served half of
        // what it claims.
        let manifest = GenerationManifest {
            table_versions: TableVersions::new(1, 0, 1),
            ..manifest
        };
        let sha =
            super::super::storage::write_generation_manifest(&root, &manifest, barrier.as_ref())
                .unwrap();
        let descriptor = super::super::storage::descriptor_for(&manifest, 1, &sha, None);
        let err = open_pinned_view(&root, &descriptor).unwrap_err();
        assert_eq!(
            err.code(),
            crate::constellation::DiagnosticCode::IndexGenerationUnavailable
        );
    }

    #[tokio::test]
    async fn an_immutable_generation_may_not_be_republished_under_the_same_id() {
        let tmp = workspace();
        let root = index_root(&tmp);
        let barrier = barrier_for(&root);
        let captured = capture(tmp.path()).await;
        let manifest = manifest_for(&captured, "gen-11");

        super::super::storage::write_generation_manifest(&root, &manifest, barrier.as_ref())
            .unwrap();
        let err =
            super::super::storage::write_generation_manifest(&root, &manifest, barrier.as_ref())
                .unwrap_err();
        assert_eq!(
            err.code(),
            crate::constellation::DiagnosticCode::IndexProtocolMismatch
        );
    }

    #[test]
    fn shutdown_stops_admission_and_leaves_reads_and_retention_alone() {
        resume_admission();
        assert!(is_admitting());
        shutdown_runtime().unwrap();
        assert!(!is_admitting());
        // Retention is a separate promise and is unaffected by shutdown.
        // `AUTOMATIC_RETENTION_ENABLED` is a compile-time false; the live
        // check is the policy assertion below.
        assert!(super::super::storage::assert_retention_policy().is_ok());
        resume_admission();
        assert!(is_admitting());
    }

    #[test]
    fn a_protocol_marker_round_trips_and_an_initializing_one_is_not_uninitialized() {
        let tmp = workspace();
        let root = index_root(&tmp);
        let barrier = barrier_for(&root);
        std::fs::create_dir_all(&root).unwrap();

        assert_eq!(
            super::super::storage::read_marker(&root).unwrap(),
            IndexProtocolState::Uninitialized,
            "a missing marker is a normal first run, not corruption"
        );

        let marker = ProtocolMarker {
            protocol_version: crate::constellation::FORMAT_VERSION,
            state: BootstrapState::Initializing,
            index_epoch: 1,
            checkout_id: "local-x".to_string(),
            table_names: ProtocolMarker::active_table_names(),
            storage_scheme: STORAGE_SCHEME_FILE_OBJECT_STORE.to_string(),
            bootstrap_attempt: 1,
        };
        super::super::storage::write_marker(&root, &marker, barrier.as_ref()).unwrap();

        match super::super::storage::read_marker(&root).unwrap() {
            IndexProtocolState::Initializing(read) => {
                assert_eq!(read.checkout_id, "local-x");
                assert_eq!(read.index_epoch, 1);
            }
            other => panic!("expected Initializing, got {other:?}"),
        }
    }

    #[test]
    fn a_corrupt_marker_is_a_protocol_mismatch_not_an_uninitialized_index() {
        let tmp = workspace();
        let root = index_root(&tmp);
        std::fs::create_dir_all(root.join("constellation")).unwrap();
        std::fs::write(root.join("constellation").join("PROTOCOL.json"), "{nope").unwrap();

        let err = super::super::storage::read_marker(&root).unwrap_err();
        assert_eq!(
            err.code(),
            crate::constellation::DiagnosticCode::IndexProtocolMismatch,
            "silently restarting a bootstrap over an index that was mid-flight \
             is exactly what this must not do"
        );
    }

    #[test]
    fn a_marker_naming_the_wrong_scheme_is_refused() {
        let tmp = workspace();
        let root = index_root(&tmp);
        let barrier = barrier_for(&root);
        std::fs::create_dir_all(&root).unwrap();
        let marker = ProtocolMarker {
            protocol_version: crate::constellation::FORMAT_VERSION,
            state: BootstrapState::Active,
            index_epoch: 1,
            checkout_id: "local-x".to_string(),
            table_names: ProtocolMarker::active_table_names(),
            storage_scheme: "file".to_string(),
            bootstrap_attempt: 1,
        };
        let err =
            super::super::storage::write_marker(&root, &marker, barrier.as_ref()).unwrap_err();
        assert_eq!(
            err.code(),
            crate::constellation::DiagnosticCode::IndexProtocolMismatch
        );
    }

    fn rebind_registry(
        workspace: &Path,
    ) -> (super::super::registry::ConstellationRegistry, String) {
        use super::super::registry::{self, SourceRole};
        let mut registry = registry::ConstellationRegistry::default();
        registry::create(&mut registry, "test").unwrap();
        let previous =
            registry::add_source(&mut registry, "test", workspace, SourceRole::Required).unwrap();
        (registry, previous)
    }

    fn rebind_deadline() -> std::time::Instant {
        std::time::Instant::now() + std::time::Duration::from_secs(120)
    }

    #[cfg(not(unix))]
    #[tokio::test]
    async fn rebind_refuses_before_creating_an_owner_on_unsupported_platforms() {
        use super::super::registry::rebind_source;
        let tmp = workspace();
        let (mut registry, old) = rebind_registry(tmp.path());
        let target = rebind_source(&mut registry, "test", &old, tmp.path()).unwrap();
        let before: std::collections::BTreeSet<_> = std::fs::read_dir(tmp.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert!(matches!(
            rebind_index_identity(&target, false, rebind_deadline()).await,
            Err(ConstellationError::UnsupportedIndexFilesystem { .. })
        ));
        let after: std::collections::BTreeSet<_> = std::fs::read_dir(tmp.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(before, after);
        assert!(!tmp.path().join("lance").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rebind_of_a_root_with_no_marker_rewrites_nothing() {
        use super::super::registry::rebind_source;
        let tmp = workspace();
        let (mut registry, old) = rebind_registry(tmp.path());
        let target = rebind_source(&mut registry, "test", &old, tmp.path()).unwrap();
        assert_eq!(
            rebind_index_identity(&target, false, rebind_deadline())
                .await
                .unwrap(),
            RebindIndexOutcome::NoMarker
        );
        assert!(!tmp.path().join("lance").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rebind_resumes_from_each_durable_boundary_without_advancing_twice() {
        use super::super::registry::rebind_source;
        resume_admission();
        for (boundary, ordinary_retry) in [
            ("before_rebind_marker", false),
            ("after_rebind_marker", false),
            ("after_rebind_current", false),
            ("after_rebind_current", true),
        ] {
            let tmp = workspace();
            let holder = TempDir::new().unwrap();
            let moved = holder.path().join("moved");
            let (mut registry, old) = rebind_registry(tmp.path());
            let original = bound_capability(tmp.path());
            let (before, _) =
                maintain_index(&original, CaptureLimits::default(), rebind_deadline())
                    .await
                    .unwrap();
            let original_marker = storage::read_marker(original.index_root()).unwrap();
            drop(original);
            std::fs::rename(tmp.path(), &moved).unwrap();
            let target = rebind_source(&mut registry, "test", &old, &moved).unwrap();
            let local = bound_capability(&moved);
            let index = local.index_root();
            let shadow = index.join("artifacts.lance");
            let archive = index.join("artifacts.legacy-backup.lance");
            std::fs::create_dir(&shadow).unwrap();
            std::fs::create_dir(&archive).unwrap();
            std::fs::write(shadow.join("sentinel"), b"shadow").unwrap();
            std::fs::write(archive.join("sentinel"), b"archive").unwrap();

            let failure = ConstellationError::StorageIo {
                detail: "interrupted at durable rebind boundary".into(),
            };
            let interrupted =
                rebind_index_identity_using(&target, false, rebind_deadline(), |stage| {
                    if stage == boundary {
                        Err(failure.clone())
                    } else {
                        Ok(())
                    }
                })
                .await
                .unwrap_err();
            assert_eq!(interrupted, failure);
            let state = storage::read_marker(index).unwrap();
            let marker = state.marker().unwrap();
            if boundary == "before_rebind_marker" {
                assert_eq!(state, original_marker);
                assert_eq!(marker.state, BootstrapState::Active);
            } else {
                assert_eq!(marker.state, BootstrapState::Initializing);
                assert_eq!(marker.checkout_id, path_bound_checkout_id(index));
                assert_eq!(marker.index_epoch, before.descriptor.index_epoch + 1);
            }
            let current = storage::read_current(index).unwrap().unwrap();
            let witness = std::fs::read_dir(index)
                .unwrap()
                .map(|entry| entry.unwrap())
                .find(|entry| entry.file_name().to_string_lossy().starts_with(".rebind-"))
                .unwrap()
                .path();
            let witness_name = witness.file_name().unwrap().to_str().unwrap();
            let digest = witness_name.strip_prefix(".rebind-").unwrap();
            let decoy = index.join(format!(".rebind-{}", "f".repeat(64)));
            assert_ne!(witness, decoy);
            std::fs::write(&decoy, []).unwrap();

            let mut orphan = None;
            if boundary == "before_rebind_marker" {
                assert_eq!(current, before.descriptor);
                let suffix = format!("-rebind-{digest}.json");
                let staged = std::fs::read_dir(index.join(storage::GENERATIONS_DIR))
                    .unwrap()
                    .map(|entry| entry.unwrap())
                    .find(|entry| entry.file_name().to_string_lossy().ends_with(&suffix))
                    .unwrap()
                    .path();
                orphan = Some((std::fs::read(&staged).unwrap(), staged));
                assert!(matches!(
                    rebind_index_identity(&target, false, rebind_deadline())
                        .await
                        .unwrap(),
                    RebindIndexOutcome::Rebound(_)
                ));
            } else if boundary == "after_rebind_marker" {
                assert_eq!(current, before.descriptor);
                assert!(matches!(
                    maintain_index(&local, CaptureLimits::default(), rebind_deadline()).await,
                    Err(ConstellationError::IndexIdentityMismatch { .. })
                ));
                // Epoch+1 and the new path are not enough to resume an arbitrary
                // mixed pair, even with --force.
                // Leave another well-formed filename in place: only the
                // exact witness for this predecessor can authorize retry.
                let hidden = holder.path().join("interrupted-witness");
                std::fs::rename(&witness, &hidden).unwrap();
                assert!(matches!(
                    rebind_index_identity(&target, true, rebind_deadline()).await,
                    Err(ConstellationError::IndexIdentityMismatch { .. })
                ));
                assert_eq!(storage::read_current(index).unwrap(), Some(current.clone()));
                assert_eq!(storage::read_marker(index).unwrap(), state);
                std::fs::rename(hidden, &witness).unwrap();
                assert!(matches!(
                    rebind_index_identity(&target, false, rebind_deadline())
                        .await
                        .unwrap(),
                    RebindIndexOutcome::Rebound(_)
                ));
            } else {
                assert_ne!(current, before.descriptor);
                assert_eq!(current.index_epoch, marker.index_epoch);
                assert!(
                    current
                        .generation_id
                        .ends_with(&format!("-rebind-{digest}"))
                );
                let hidden = holder.path().join("interrupted-witness");
                std::fs::rename(&witness, &hidden).unwrap();
                assert!(matches!(
                    maintain_index(&local, CaptureLimits::default(), rebind_deadline()).await,
                    Err(ConstellationError::IndexIdentityMismatch { .. })
                ));
                assert_eq!(storage::read_marker(index).unwrap(), state);
                std::fs::rename(hidden, &witness).unwrap();
                if ordinary_retry {
                    let (maintained, _) =
                        maintain_index(&local, CaptureLimits::default(), rebind_deadline())
                            .await
                            .unwrap();
                    assert_eq!(maintained.descriptor, current);
                } else {
                    assert_eq!(
                        rebind_index_identity(&target, false, rebind_deadline())
                            .await
                            .unwrap(),
                        RebindIndexOutcome::AlreadyBound
                    );
                }
                assert_eq!(storage::read_current(index).unwrap(), Some(current));
            }

            let after = storage::read_current(index).unwrap().unwrap();
            assert!(
                !witness.exists(),
                "the exact rebind witness was not retired"
            );
            assert!(decoy.is_file(), "a different witness was touched");
            if let Some((bytes, staged)) = orphan {
                assert_eq!(std::fs::read(&staged).unwrap(), bytes);
                assert_ne!(index.join(&after.manifest_path), staged);
            }
            assert_eq!(after.index_epoch, before.descriptor.index_epoch + 1);
            assert_eq!(after.checkout_id, path_bound_checkout_id(index));
            assert_eq!(
                storage::read_manifest(index, &before.descriptor).unwrap(),
                *before.manifest
            );
            let state = storage::read_marker(index).unwrap();
            assert!(matches!(state, IndexProtocolState::Active(_)));
            // Retry with the old selector (registry save was lost) and then
            // an explicitly same-path rebind. Neither can publish again.
            assert_eq!(
                rebind_index_identity(&target, false, rebind_deadline())
                    .await
                    .unwrap(),
                RebindIndexOutcome::AlreadyBound
            );
            let same = rebind_source(&mut registry, "test", &target.new_path, &moved).unwrap();
            assert_eq!(
                rebind_index_identity(&same, false, rebind_deadline())
                    .await
                    .unwrap(),
                RebindIndexOutcome::AlreadyBound
            );
            let (maintained, _) =
                maintain_index(&local, CaptureLimits::default(), rebind_deadline())
                    .await
                    .unwrap();
            assert_eq!(maintained.descriptor, after);
            for (path, expected) in [
                (shadow, b"shadow".as_slice()),
                (archive, b"archive".as_slice()),
            ] {
                assert_eq!(std::fs::read(path.join("sentinel")).unwrap(), expected);
                assert_eq!(std::fs::read_dir(path).unwrap().count(), 1);
            }
        }
    }

    #[cfg(all(unix, feature = "semantic-search"))]
    #[tokio::test]
    async fn rebind_fences_a_real_pending_embedding_job_from_the_old_checkout() {
        use super::super::jobs::ComputedEmbedding;
        use super::super::registry::rebind_source;
        resume_admission();
        let tmp = workspace();
        let holder = TempDir::new().unwrap();
        let moved = holder.path().join("moved");
        let (mut registry, old) = rebind_registry(tmp.path());
        let original = bound_capability(tmp.path());
        maintain_index(&original, CaptureLimits::default(), rebind_deadline())
            .await
            .unwrap();
        let batch = prepare_embedding_batch(&original, &test_profile(2000), rebind_deadline())
            .await
            .unwrap();
        let job = batch.inputs[0].job.clone();
        let prior = storage::read_current(original.index_root())
            .unwrap()
            .unwrap();
        let previous = storage::read_manifest(original.index_root(), &prior).unwrap();
        assert_eq!(
            pending_job(&previous.pending_jobs, &job.canonical_key),
            Some(&job)
        );
        drop(original);

        std::fs::rename(tmp.path(), &moved).unwrap();
        let target = rebind_source(&mut registry, "test", &old, &moved).unwrap();
        rebind_index_identity(&target, false, rebind_deadline())
            .await
            .unwrap();
        let local = bound_capability(&moved);
        let after = storage::read_current(local.index_root()).unwrap().unwrap();
        let manifest = storage::read_manifest(local.index_root(), &after).unwrap();
        assert!(manifest.pending_jobs.is_empty());
        assert_ne!(after.checkout_id, job.checkout_id);
        assert_eq!(after.index_epoch, job.index_epoch + 1);
        assert_eq!(after.profile_id, prior.profile_id);
        let key = job.canonical_key.clone();
        let result = ComputedEmbedding {
            job,
            vector: vec![0.25; super::super::lance_tables::EMBEDDING_DIM as usize],
        };
        let late = complete_embedding_batch(&local, &batch, &[result], rebind_deadline())
            .await
            .unwrap();
        assert!(late.published.is_empty());
        assert_eq!(late.stale, [key]);
        assert_eq!(
            storage::read_current(local.index_root()).unwrap(),
            Some(after)
        );
        assert_eq!(
            storage::read_manifest(local.index_root(), &prior).unwrap(),
            previous
        );
    }

    #[test]
    fn path_bound_checkout_id_tracks_the_spelled_root() {
        let tmp = TempDir::new().unwrap();
        let a = tmp.path().join("a").join("lance");
        let b = tmp.path().join("b").join("lance");
        assert_ne!(path_bound_checkout_id(&a), path_bound_checkout_id(&b));
        assert_eq!(path_bound_checkout_id(&a), path_bound_checkout_id(&a));
        assert!(path_bound_checkout_id(&a).starts_with("local-"));
    }

    #[test]
    fn a_capability_derives_its_index_root_from_the_workspace_it_names() {
        let a = MaintainCapability::for_strict_maintenance("/ws/a");
        let b = MaintainCapability::for_strict_maintenance("/ws/b");
        assert_ne!(a, b);
        // The relationship is established at construction, not inferred later:
        // a capability cannot name an index that is not under its workspace.
        assert_eq!(a.workspace(), Path::new("/ws/a"));
        assert_eq!(a.index_root(), Path::new("/ws/a").join("lance"));
        assert_eq!(b.index_root(), Path::new("/ws/b").join("lance"));
    }

    #[test]
    fn two_capabilities_for_one_workspace_are_identical() {
        let a = MaintainCapability::for_strict_maintenance("/ws/a");
        let b = MaintainCapability::for_strict_maintenance("/ws/a");
        assert_eq!(
            a, b,
            "the same workspace must yield the same capability, so two \
             processes agree on which index they are allowed to publish"
        );
    }

    #[test]
    fn resolution_policy_values_are_distinct() {
        assert_ne!(ResolutionPolicy::SoftFallback, ResolutionPolicy::Strict);
    }

    #[tokio::test]
    async fn capture_for_read_returns_an_ephemeral_view_and_writes_nothing() {
        let tmp = workspace();
        let before = listing(tmp.path());

        let view = capture_for_read(tmp.path(), None, CaptureLimits::default())
            .await
            .unwrap();

        assert!(!view.is_persisted());
        assert_eq!(view.coverage().read, 1);
        assert_eq!(
            listing(tmp.path()),
            before,
            "a read must not create files, locks or markers"
        );
    }

    #[tokio::test]
    async fn capture_for_read_carries_the_previous_capture_forward() {
        let tmp = workspace();
        let first = capture_for_read(tmp.path(), None, CaptureLimits::default())
            .await
            .unwrap();
        let captured = Arc::new(first.captured().unwrap().clone());

        let second = capture_for_read(tmp.path(), Some(captured), CaptureLimits::default())
            .await
            .unwrap();
        let entry = &second.captured().unwrap().entries[0];
        assert_eq!(entry.row_revision, 1, "identical bytes keep their revision");
        assert_eq!(entry.incarnation, 1);
    }

    fn listing(root: &Path) -> Vec<String> {
        let mut out = Vec::new();
        for dir in ARTIFACT_DIRS {
            let path = root.join(dir);
            let Ok(entries) = std::fs::read_dir(path) else {
                continue;
            };
            for entry in entries.flatten() {
                out.push(entry.path().to_string_lossy().to_string());
            }
        }
        out.sort();
        out
    }

    // -------------------------------------------------------------------
    // End-to-end publish: the tests above cover each boundary in isolation;
    // this one runs the real pipeline. It is the test that makes a manifest
    // unable to claim rows its tables do not carry — the failure mode the
    // whole protocol exists to prevent.
    // -------------------------------------------------------------------

    fn linked_workspace() -> TempDir {
        let tmp = TempDir::new().unwrap();
        for dir in ARTIFACT_DIRS {
            std::fs::create_dir_all(tmp.path().join(dir)).unwrap();
        }
        std::fs::write(
            tmp.path().join("adrs").join("ADR-002-storage.md"),
            "---\nid: ADR-002\nkind: adr\nstatus: active\ntitle: Storage\n---\n\nBody.\n",
        )
        .unwrap();
        std::fs::write(
            tmp.path().join("prds").join("PRD-001-auth.md"),
            "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Auth\nlinks:\n  - target: ADR-002\n    relation: refines\n---\n\nBody.\n",
        )
        .unwrap();
        tmp
    }

    #[test]
    fn verification_deadline_error_is_preserved() {
        let mapped = map_verification_failure(
            super::super::publisher::VerifyFailure::Deadline(ConstellationError::SourceDeadline {
                stage: "staged_verification",
                elapsed_ms: 17,
            }),
            "staged verification failed",
        );

        assert!(matches!(
            mapped,
            ConstellationError::SourceDeadline {
                stage: "staged_verification",
                elapsed_ms: 17
            }
        ));
    }

    #[tokio::test]
    async fn pending_timeout_refuses_to_return_the_old_pin_after_source_moves() {
        resume_admission();
        let tmp = linked_workspace();
        let canonical = tmp.path().canonicalize().unwrap();
        let capability = bound_capability(canonical.clone());
        let (published, _) = maintain_index(
            &capability,
            CaptureLimits::default(),
            std::time::Instant::now() + std::time::Duration::from_secs(120),
        )
        .await
        .unwrap();
        let basis = open_rooted_canonical_read(&canonical, CaptureLimits::default())
            .await
            .unwrap();
        let expected_descriptor = basis.descriptor().unwrap().clone();
        let expected_manifest = basis.manifest().unwrap().clone();
        assert_eq!(basis.descriptor(), Some(&published.descriptor));
        assert!(basis.is_persisted());

        let source = canonical.join("prds/PRD-001-auth.md");
        let body = std::fs::read_to_string(&source).unwrap();
        let changed = body.replace("Body.", "Body B.");
        assert_ne!(body, changed);
        std::fs::write(&source, changed).unwrap();

        let error = revalidate_pending_stale_basis(
            &basis,
            &expected_descriptor,
            std::time::Instant::now() + std::time::Duration::from_secs(30),
        )
        .await
        .unwrap_err();

        assert!(matches!(
            error,
            ConstellationError::SourceUnavailable { .. }
        ));
        assert!(
            basis.is_persisted(),
            "a rejected pending fallback must not disturb the old verified pin"
        );
        assert_eq!(basis.descriptor(), Some(&expected_descriptor));
        assert_eq!(basis.manifest(), Some(&expected_manifest));
        assert!(
            basis
                .coverage_records()
                .unwrap()
                .iter()
                .any(|record| record.canonical_key == "PRD-001" && record.body.contains("Body."))
        );
    }

    #[tokio::test]
    async fn pending_revalidation_rejects_persistent_edit_after_pin_verification() {
        resume_admission();
        let tmp = linked_workspace();
        let canonical = tmp.path().canonicalize().unwrap();
        let capability = bound_capability(canonical.clone());
        let published = maintain_index(
            &capability,
            CaptureLimits::default(),
            std::time::Instant::now() + std::time::Duration::from_secs(120),
        )
        .await
        .unwrap()
        .0;
        let source = canonical.join("prds/PRD-001-auth.md");
        let body_a = std::fs::read_to_string(&source).unwrap();
        let body_b = body_a.replace("Body.", "Body B.");
        let body_c = body_a.replace("Body.", "Body C.");
        assert_ne!(body_a, body_b);
        assert_ne!(body_b, body_c);

        std::fs::write(&source, &body_b).unwrap();
        let basis = open_rooted_canonical_read(&canonical, CaptureLimits::default())
            .await
            .unwrap();
        let descriptor = basis.descriptor().unwrap().clone();
        assert_eq!(basis.descriptor(), Some(&published.descriptor));
        let current_path = canonical.join("lance").join(storage::CURRENT_FILE_NAME);
        let current_before = std::fs::read(&current_path).unwrap();

        revalidate_pending_stale_basis_with_hook(
            &basis,
            &descriptor,
            std::time::Instant::now() + std::time::Duration::from_secs(30),
            || {},
            || {},
        )
        .await
        .unwrap();

        let pointer_error = revalidate_pending_stale_basis_with_hook(
            &basis,
            &descriptor,
            std::time::Instant::now() + std::time::Duration::from_secs(30),
            || {},
            || std::fs::write(&current_path, b"pointer changed after final census").unwrap(),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            pointer_error,
            ConstellationError::IndexGenerationUnavailable { .. }
                | ConstellationError::IndexProtocolMismatch { .. }
        ));
        assert_eq!(std::fs::read_to_string(&source).unwrap(), body_b);
        std::fs::write(&current_path, &current_before).unwrap();

        let error = revalidate_pending_stale_basis_with_hook(
            &basis,
            &descriptor,
            std::time::Instant::now() + std::time::Duration::from_secs(30),
            || std::fs::write(&source, &body_c).unwrap(),
            || {},
        )
        .await
        .unwrap_err();
        assert!(matches!(
            error,
            ConstellationError::SourceUnavailable { .. }
        ));
        assert_eq!(
            std::fs::read(&current_path).unwrap(),
            current_before,
            "a rejected pending fallback must not change CURRENT"
        );
        std::fs::write(&source, &body_b).unwrap();
        fn copy_tree(source: &std::path::Path, destination: &std::path::Path) {
            std::fs::create_dir_all(destination).unwrap();
            for entry in std::fs::read_dir(source).unwrap() {
                let entry = entry.unwrap();
                let target = destination.join(entry.file_name());
                let kind = entry.file_type().unwrap();
                if kind.is_dir() {
                    copy_tree(&entry.path(), &target);
                } else if kind.is_file() {
                    std::fs::copy(entry.path(), target).unwrap();
                } else {
                    panic!("unexpected special file in Lance directory");
                }
            }
        }

        let live_index = canonical.join("lance");
        let copied_index = canonical.join("lance-copy");
        let retired_index = canonical.join("lance-replaced");
        copy_tree(&live_index, &copied_index);
        std::fs::rename(&live_index, &retired_index).unwrap();
        std::fs::rename(&copied_index, &live_index).unwrap();
        let replacement_error = revalidate_pending_stale_basis_with_hook(
            &basis,
            &descriptor,
            std::time::Instant::now() + std::time::Duration::from_secs(30),
            || {},
            || {},
        )
        .await
        .unwrap_err();
        assert!(matches!(
            replacement_error,
            ConstellationError::IndexGenerationUnavailable { ref detail }
                if detail == "index directory changed before pending revalidation"
        ));
    }

    #[tokio::test]
    async fn confirmed_source_change_is_refused_even_after_source_is_restored() {
        let cache = TempDir::new().unwrap();
        let snapshot = cache
            .path()
            .join(format!(
                "models--{}",
                crate::constellation::jobs::DEFAULT_MODEL_REPO.replace('/', "--")
            ))
            .join("snapshots/rev-fixture");
        std::fs::create_dir_all(&snapshot).unwrap();
        crate::embed::tokenizer::testing::write_snapshot(
            &snapshot,
            crate::embed::tokenizer::MAX_TOKENS_CEILING,
        )
        .unwrap();

        crate::embed::tokenizer::with_test_layout_cache(cache.path().to_path_buf(), async {
            resume_admission();
            let tmp = linked_workspace();
            let canonical = tmp.path().canonicalize().unwrap();
            let capability = bound_capability(canonical.clone());
            let (published, _) = maintain_index(
                &capability,
                CaptureLimits::default(),
                std::time::Instant::now() + std::time::Duration::from_secs(120),
            )
            .await
            .unwrap();
            let old_pin = open_rooted_canonical_read(&canonical, CaptureLimits::default())
                .await
                .unwrap();
            assert!(old_pin.is_persisted());

            let source = canonical.join("prds/PRD-001-auth.md");
            let original = std::fs::read_to_string(&source).unwrap();
            let basis_body = original.replace("Body.", "Body B.");
            let changed_body = original.replace("Body.", "Body C.");
            std::fs::write(&source, &basis_body).unwrap();
            let stale = open_rooted_canonical_read(&canonical, CaptureLimits::default())
                .await
                .unwrap();
            assert_eq!(stale.descriptor(), Some(&published.descriptor));
            assert_ne!(
                stale.census().source_set_digest(),
                published.manifest.source_set_digest
            );

            // The pre-bootstrap config admission confirms C against two
            // source passes. Its expected B witness must reject C before the
            // later semantic capture can return a pending B view.
            std::fs::write(&source, &changed_body).unwrap();
            let Err(error) = refresh_stale_managed_read_with_derived_deadline(
                stale,
                std::time::Instant::now() + std::time::Duration::from_secs(120),
                std::time::Instant::now(),
            )
            .await
            else {
                panic!("a confirmed C witness must not fall back to selected B");
            };

            assert!(
                matches!(
                    &error,
                    ConstellationError::SourceUnavailable { detail }
                        if detail.as_str()
                            == "confirmed source census differs from the selected canonical basis"
                ),
                "the pre-bootstrap admission census must reject confirmed C without entering a later capture: {error}"
            );
            std::fs::write(&source, &basis_body).unwrap();

            // B is the verified basis again. Its admission census must pass,
            // and an independent derived timeout may then serve only pending B.
            let restored_basis =
                open_rooted_canonical_read(&canonical, CaptureLimits::default())
                    .await
                    .unwrap();
            let (pending, reconciled) = refresh_stale_managed_read_with_derived_deadline(
                restored_basis,
                std::time::Instant::now() + std::time::Duration::from_secs(120),
                std::time::Instant::now(),
            )
            .await
            .unwrap();
            assert_eq!(reconciled, 0);
            assert!(pending.is_maintenance_pending());
            assert!(
                pending.coverage_records().unwrap().iter().any(|record| {
                    record.canonical_key == "PRD-001" && record.body.contains("Body B.")
                }),
                "restored B must be accepted as the selected canonical basis"
            );

            assert!(old_pin.is_persisted());
            assert!(
                old_pin.coverage_records().unwrap().iter().any(|record| {
                    record.canonical_key == "PRD-001" && record.body.contains("Body.")
                }),
                "rejecting C and serving pending B must leave the previous A pin intact"
            );
        })
        .await;
    }

    async fn assert_pending_refresh_with_config(config: Option<&str>) {
        resume_admission();
        let tmp = linked_workspace();
        let canonical = tmp.path().canonicalize().unwrap();
        if let Some(config) = config {
            std::fs::write(canonical.join("config.yaml"), config).unwrap();
        }
        let capability = bound_capability(canonical.clone());
        let (published, _) = maintain_index(
            &capability,
            CaptureLimits::default(),
            std::time::Instant::now() + std::time::Duration::from_secs(120),
        )
        .await
        .unwrap();
        assert!(
            !published.manifest.section_bindings.is_empty(),
            "the fixture must publish real tokenizer-derived section pins"
        );
        let old_pin = open_rooted_canonical_read(&canonical, CaptureLimits::default())
            .await
            .unwrap();
        assert!(old_pin.is_persisted());

        let source = canonical.join("prds/PRD-001-auth.md");
        let old_body = std::fs::read_to_string(&source).unwrap();
        let new_body = old_body.replace("Body.", "Body B.");
        assert_ne!(old_body, new_body);
        std::fs::write(&source, new_body).unwrap();

        let stale = open_rooted_canonical_read(&canonical, CaptureLimits::default())
            .await
            .unwrap();
        assert_eq!(stale.descriptor(), Some(&published.descriptor));
        assert_ne!(
            stale.census().source_set_digest(),
            published.manifest.source_set_digest
        );
        assert!(
            stale.stale_managed_manifest().is_some(),
            "the read must carry canonical B beside the still-published A"
        );

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        let (pending, reconciled) = refresh_stale_managed_read_with_derived_deadline(
            stale,
            deadline,
            std::time::Instant::now(),
        )
        .await
        .unwrap();

        assert_eq!(reconciled, 0, "a pending refresh did not reconcile rows");
        assert!(pending.is_maintenance_pending());
        assert!(!pending.is_persisted());
        assert!(pending.manifest().is_none());
        assert!(
            pending.coverage_records().unwrap().iter().any(|record| {
                record.canonical_key == "PRD-001" && record.body.contains("Body B.")
            }),
            "the fallback must serve the fresh canonical capture, not pinned A"
        );
        assert!(old_pin.is_persisted());
        old_pin
            .semantic_states(
                &["PRD-001"],
                std::time::Instant::now() + std::time::Duration::from_secs(30),
            )
            .await
            .unwrap();
        assert!(
            old_pin.coverage_records().unwrap().iter().any(|record| {
                record.canonical_key == "PRD-001" && record.body.contains("Body.")
            }),
            "the previous verified table pin remains readable and unchanged"
        );
        assert_eq!(
            storage::read_current(&canonical.join("lance")).unwrap(),
            Some(published.descriptor)
        );
    }

    async fn independently_published_basis_during_timeout_stays_pending() {
        resume_admission();
        let tmp = linked_workspace();
        let canonical = tmp.path().canonicalize().unwrap();
        let capability = bound_capability(canonical.clone());

        let (published_a, _) = maintain_index(
            &capability,
            CaptureLimits::default(),
            std::time::Instant::now() + std::time::Duration::from_secs(120),
        )
        .await
        .unwrap();
        let old_pin = open_rooted_canonical_read(&canonical, CaptureLimits::default())
            .await
            .unwrap();
        assert!(old_pin.is_persisted());

        let source = canonical.join("prds/PRD-001-auth.md");
        let body_a = std::fs::read_to_string(&source).unwrap();
        let body_b = body_a.replace("Body.", "Body B.");
        assert_ne!(body_a, body_b);
        std::fs::write(&source, body_b).unwrap();

        // Capture B against the still-published A pin, then independently publish B
        // before the bounded stale-read fallback revalidates the CURRENT pointer.
        let stale = open_rooted_canonical_read(&canonical, CaptureLimits::default())
            .await
            .unwrap();
        assert_eq!(stale.descriptor(), Some(&published_a.descriptor));
        assert!(stale.stale_managed_manifest().is_some());
        assert_ne!(
            stale.census().source_set_digest(),
            published_a.manifest.source_set_digest
        );

        let (published_b, _) = maintain_index(
            &capability,
            CaptureLimits::default(),
            std::time::Instant::now() + std::time::Duration::from_secs(120),
        )
        .await
        .unwrap();
        assert_ne!(published_b.descriptor, published_a.descriptor);
        let layout =
            crate::embed::tokenizer::resolve_layout(crate::constellation::jobs::DEFAULT_MODEL_REPO);
        let (config_digest, source_set_digest) =
            stale.census().managed_digests(&layout.fingerprint());
        assert_eq!(
            (
                published_b.manifest.config_digest.as_str(),
                published_b.manifest.source_set_digest.as_str(),
            ),
            (config_digest.as_str(), source_set_digest.as_str()),
            "independent publication B must match the census's managed identity"
        );

        let (pending, reconciled) = refresh_stale_managed_read_with_derived_deadline(
            stale,
            std::time::Instant::now() + std::time::Duration::from_secs(120),
            std::time::Instant::now(),
        )
        .await
        .unwrap();

        assert_eq!(reconciled, 0, "a pending refresh did not reconcile rows");
        assert!(pending.is_maintenance_pending());
        assert!(!pending.is_persisted());
        assert!(pending.manifest().is_none());
        assert!(
            pending.coverage_records().unwrap().iter().any(|record| {
                record.canonical_key == "PRD-001" && record.body.contains("Body B.")
            }),
            "the timeout must return pending canonical B, not stale pin A"
        );

        assert!(old_pin.is_persisted());
        old_pin
            .semantic_states(
                &["PRD-001"],
                std::time::Instant::now() + std::time::Duration::from_secs(30),
            )
            .await
            .unwrap();
        assert!(
            old_pin.coverage_records().unwrap().iter().any(|record| {
                record.canonical_key == "PRD-001" && record.body.contains("Body.")
            }),
            "competing publication and pending fallback must preserve the old verified A pin"
        );
        assert_eq!(
            storage::read_current(&canonical.join("lance")).unwrap(),
            Some(published_b.descriptor)
        );
    }

    #[tokio::test]
    async fn confirmed_derived_timeout_returns_only_fresh_canonical_pending_data() {
        let cache = TempDir::new().unwrap();
        let snapshot = cache
            .path()
            .join(format!(
                "models--{}",
                crate::constellation::jobs::DEFAULT_MODEL_REPO.replace('/', "--")
            ))
            .join("snapshots/rev-fixture");
        std::fs::create_dir_all(&snapshot).unwrap();
        crate::embed::tokenizer::testing::write_snapshot(
            &snapshot,
            crate::embed::tokenizer::MAX_TOKENS_CEILING,
        )
        .unwrap();

        crate::embed::tokenizer::with_test_layout_cache(cache.path().to_path_buf(), async {
            for config in [None, Some("{}\n")] {
                assert_pending_refresh_with_config(config).await;
            }
            independently_published_basis_during_timeout_stays_pending().await;
        })
        .await;
    }

    #[tokio::test]
    async fn a_first_publish_writes_the_rows_the_manifest_claims() {
        resume_admission();
        let tmp = linked_workspace();
        // `/var` is a symlink on macOS; the owner-location check refuses a
        // spelled root whose components are aliases, so the capability is
        // built on the canonical spelling — same rule as the POSIX fixtures.
        let canonical = tmp.path().canonicalize().unwrap();
        let capability = bound_capability(canonical);

        let (view, outcome) = maintain_index(
            &capability,
            CaptureLimits::default(),
            std::time::Instant::now() + std::time::Duration::from_secs(120),
        )
        .await
        .unwrap();

        assert_eq!(view.manifest.source_entries.len(), 2);
        // A first pass publishes exactly one generation — the bootstrap's;
        // the returned capture binds the lexical index before the early
        // return, without a second source capture.
        assert!(
            matches!(
                outcome.progress,
                crate::constellation::publisher::BootstrapProgress::CreatedTables { .. }
            ),
            "a first publish must report table creation, got {:?}",
            outcome.progress
        );
        assert!(
            !view.manifest.generation_id.contains(':'),
            "the id becomes a filename; `:` is illegal on NTFS"
        );

        // The pinned artifacts version must hold exactly the claimed rows —
        assert!(outcome.commits.is_empty());
        assert!(outcome.verification.is_none());
        assert_eq!(outcome.head_versions, view.manifest.table_versions);
        assert!(
            matches!(
                outcome.lexical_index,
                Some(crate::constellation::lexical_index::LexicalRebind::Bound { .. })
            ),
            "the first publish should bind its lexical index: {:?}",
            outcome.lexical_index
        );

        // Read through an independent pinned reader, never latest.
        let marker = marker_for(&view.manifest);
        let artifacts = super::super::lance_tables::open_table_at_version(
            capability.index_root(),
            &marker,
            "artifacts",
            view.manifest.table_versions.artifacts,
        )
        .await
        .unwrap();
        let rows: usize = artifacts
            .query_batches()
            .await
            .unwrap()
            .iter()
            .map(|b| b.num_rows())
            .sum();
        assert_eq!(
            rows, 2,
            "the manifest claims two artifacts; the pinned table must carry them"
        );

        let relations = super::super::lance_tables::open_table_at_version(
            capability.index_root(),
            &marker,
            "relations",
            view.manifest.table_versions.relations,
        )
        .await
        .unwrap();
        let edges: usize = relations
            .query_batches()
            .await
            .unwrap()
            .iter()
            .map(|b| b.num_rows())
            .sum();
        assert_eq!(edges, 1, "PRD-001 -> ADR-002 refines must be written");

        // The trigram side-index must be bound to this generation, and the
        // lexical search must answer through it before any second maintenance
        // call could repair the index.
        let found = search_pinned_lexical(capability.index_root(), "storage", 10, &NO_FILTER)
            .await
            .unwrap();
        assert!(
            found.via_trigram,
            "the bound trigram index must serve the query"
        );
        assert_eq!(found.hits.len(), 1);
        assert_eq!(found.hits[0].canonical_key, "ADR-002");

        // A second pass over an unchanged source commits nothing new.
        let (second_view, second) = maintain_index(
            &capability,
            CaptureLimits::default(),
            std::time::Instant::now() + std::time::Duration::from_secs(120),
        )
        .await
        .unwrap();
        assert_eq!(
            second_view.manifest.generation_id,
            view.manifest.generation_id
        );
        assert!(
            second.commits.is_empty(),
            "an unchanged source must not produce commits: {:?}",
            second.commits
        );
    }

    #[tokio::test]
    async fn recovery_without_a_source_delta_publishes_the_restored_heads_once() {
        resume_admission();
        let tmp = linked_workspace();
        let root = tmp.path().canonicalize().unwrap();
        let capability = bound_capability(root.clone());
        let deadline = || std::time::Instant::now() + std::time::Duration::from_secs(120);
        let (before, _) = maintain_index(&capability, CaptureLimits::default(), deadline())
            .await
            .unwrap();
        {
            let publisher = super::super::publisher::IndexPublisher::acquire(
                capability.index_root(),
                inner_store_for(capability.index_root()),
            )
            .unwrap();
            let tables = super::super::lance_tables::open_active_tables(
                capability.index_root(),
                &marker_for(&before.manifest),
                Arc::clone(publisher.tracking_store()),
                capability.workspace(),
            )
            .await
            .unwrap();
            tables
                .delete_from_artifacts(&["PRD-001".to_string()])
                .await
                .unwrap();
            assert_ne!(
                tables.head_versions().await.unwrap().artifacts,
                before.manifest.table_versions.artifacts
            );
            // Release the owner with a real committed table delta but no CURRENT switch.
        }
        let (recovered, outcome) =
            maintain_index(&capability, CaptureLimits::default(), deadline())
                .await
                .unwrap();
        let descriptor = storage::read_current(capability.index_root())
            .unwrap()
            .unwrap();
        assert_eq!(
            descriptor
                .effective_artifacts_version(&recovered.manifest)
                .unwrap(),
            outcome.head_versions.artifacts
        );
        let read = get_pinned_artifact(capability.index_root(), "PRD-001")
            .await
            .unwrap();
        assert!(read.result.unwrap().is_some());
        let (_, repeated) = maintain_index(&capability, CaptureLimits::default(), deadline())
            .await
            .unwrap();
        assert_eq!(
            repeated.head_versions, outcome.head_versions,
            "a second pass must not restore again"
        );
        assert!(repeated.commits.is_empty());
        assert_eq!(
            storage::read_current(capability.index_root())
                .unwrap()
                .unwrap(),
            descriptor
        );
    }

    #[tokio::test]
    async fn a_configuration_only_change_is_published_once_with_updated_inputs() {
        resume_admission();
        let tmp = linked_workspace();
        let root = tmp.path().canonicalize().unwrap();
        let path = root.join("prds/PRD-001-auth.md");
        let original = format!(
            "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Auth\n---\n\n{}\n",
            "x".repeat(1024)
        );
        std::fs::write(&path, &original).unwrap();
        let capability = bound_capability(root.clone());
        let deadline = || std::time::Instant::now() + std::time::Duration::from_secs(120);
        let (before, _) = maintain_index(&capability, CaptureLimits::default(), deadline())
            .await
            .unwrap();
        std::fs::write(root.join("config.yaml"), "embedding:\n  chunk_size: 512\n").unwrap();
        let (after, _) = maintain_index(&capability, CaptureLimits::default(), deadline())
            .await
            .unwrap();
        assert_ne!(before.manifest.config_digest, after.manifest.config_digest);
        let entry = |manifest: &GenerationManifest| {
            manifest
                .source_entries
                .iter()
                .find(|entry| entry.canonical_key == "PRD-001")
                .unwrap()
                .input_digest
                .clone()
        };
        assert_ne!(entry(&before.manifest), entry(&after.manifest));
        let read = open_workspace_read(&root, None, CaptureLimits::default())
            .await
            .unwrap();
        assert!(
            read.is_persisted(),
            "the new configuration must have been published"
        );
        assert_eq!(read.captured().unwrap().body_prefix_chars, 512);
        let descriptor = storage::read_current(capability.index_root())
            .unwrap()
            .unwrap();
        let (_, unchanged) = maintain_index(&capability, CaptureLimits::default(), deadline())
            .await
            .unwrap();
        assert!(unchanged.commits.is_empty());
        assert_eq!(
            storage::read_current(capability.index_root())
                .unwrap()
                .unwrap(),
            descriptor
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }

    #[tokio::test]
    async fn fresh_persisted_reads_bind_updated_and_renamed_rows_to_manifest_identity() {
        resume_admission();
        for linked in [false, true] {
            let tmp = linked_workspace();
            let root = tmp.path().canonicalize().unwrap();
            let path = root.join("prds/PRD-001-auth.md");
            let content = |body: &str| {
                format!(
                    "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Auth\n{}---\n\n{body}\n",
                    if linked {
                        "links:\n  - target: ADR-002\n    relation: refines\n"
                    } else {
                        ""
                    }
                )
            };
            std::fs::write(&path, content("First body.")).unwrap();
            let capability = bound_capability(root.clone());
            let deadline = || std::time::Instant::now() + std::time::Duration::from_secs(120);
            maintain_index(&capability, CaptureLimits::default(), deadline())
                .await
                .unwrap();
            std::fs::write(&path, content("Updated body.")).unwrap();
            let (updated, _) = maintain_index(&capability, CaptureLimits::default(), deadline())
                .await
                .unwrap();
            let updated_entry = updated
                .manifest
                .source_entries
                .iter()
                .find(|entry| entry.canonical_key == "PRD-001")
                .unwrap();
            assert_eq!(updated_entry.row_revision, 2);
            let read = open_workspace_read(&root, None, CaptureLimits::default())
                .await
                .unwrap();
            assert!(read.is_persisted());
            assert_eq!(
                read.get_record("PRD-001").unwrap().body.trim(),
                "Updated body."
            );

            let renamed = root.join("prds/PRD-001-renamed.md");
            std::fs::rename(&path, &renamed).unwrap();
            let (renamed_view, _) =
                maintain_index(&capability, CaptureLimits::default(), deadline())
                    .await
                    .unwrap();
            let renamed_entry = renamed_view
                .manifest
                .source_entries
                .iter()
                .find(|entry| entry.canonical_key == "PRD-001")
                .unwrap();
            assert_eq!(renamed_entry.incarnation, 2);
            let read = open_workspace_read(&root, None, CaptureLimits::default())
                .await
                .unwrap();
            assert!(read.is_persisted());
            assert_eq!(
                read.get_record("PRD-001").unwrap().body.trim(),
                "Updated body."
            );

            let mut invalid = renamed_view.manifest.as_ref().clone();
            let entry = invalid
                .source_entries
                .iter_mut()
                .find(|entry| entry.canonical_key == "PRD-001")
                .unwrap();
            entry.relative_path = "prds/unrelated.md".into();
            assert!(capture_with_published_identity(read.captured().unwrap(), &invalid).is_err());
        }
    }

    #[tokio::test]
    async fn an_incomplete_canonical_read_is_unavailable_not_an_empty_workspace() {
        let tmp = linked_workspace();
        std::fs::write(
            tmp.path().join("prds/PRD-001-auth.md"),
            "---\ntitle: [broken\n---\nBody.\n",
        )
        .unwrap();
        let error = open_workspace_read(tmp.path(), None, CaptureLimits::default())
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            ConstellationError::SourceUnavailable { .. }
        ));
    }

    #[tokio::test]
    async fn incomplete_maintenance_preserves_the_published_generation_and_readable_rows() {
        resume_admission();
        let tmp = linked_workspace();
        let root = tmp.path().canonicalize().unwrap();
        let capability = bound_capability(root.clone());
        let deadline = || std::time::Instant::now() + std::time::Duration::from_secs(120);
        maintain_index(&capability, CaptureLimits::default(), deadline())
            .await
            .unwrap();
        let current_path = capability.index_root().join(storage::CURRENT_FILE_NAME);
        let current = std::fs::read(&current_path).unwrap();
        let source_path = root.join("prds/PRD-001-auth.md");
        let original = std::fs::read(&source_path).unwrap();
        let invalid = b"\xff\xfe";
        std::fs::write(&source_path, invalid).unwrap();

        let error = maintain_index(&capability, CaptureLimits::default(), deadline())
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            ConstellationError::SourceUnavailable { .. }
        ));
        assert_eq!(std::fs::read(&current_path).unwrap(), current);
        assert_eq!(std::fs::read(&source_path).unwrap(), invalid);
        let found = search_pinned_lexical(capability.index_root(), "Auth", 10, &NO_FILTER)
            .await
            .unwrap();
        assert_eq!(
            found
                .hits
                .iter()
                .map(|hit| hit.canonical_key.as_str())
                .collect::<Vec<_>>(),
            ["PRD-001"]
        );

        std::fs::write(&source_path, original).unwrap();
        let read = open_workspace_read(&root, None, CaptureLimits::default())
            .await
            .unwrap();
        assert!(read.is_persisted());
        assert_eq!(std::fs::read(&current_path).unwrap(), current);
    }

    #[cfg(feature = "semantic-search")]
    #[tokio::test]
    async fn an_ephemeral_capture_reuses_only_vectors_for_its_exact_current_inputs() {
        let cache = TempDir::new().unwrap();
        let snapshot = cache
            .path()
            .join(format!(
                "models--{}",
                super::super::jobs::DEFAULT_MODEL_REPO.replace('/', "--")
            ))
            .join("snapshots/rev-fixture");
        std::fs::create_dir_all(&snapshot).unwrap();
        crate::embed::tokenizer::testing::write_snapshot(&snapshot, 2000).unwrap();
        let fixture_layout = crate::embed::tokenizer::resolve_layout_in(
            cache.path(),
            super::super::jobs::DEFAULT_MODEL_REPO,
        );
        assert!(
            fixture_layout.layout().is_available(),
            "the test's owned tokenizer metadata must produce a usable section layout"
        );

        crate::embed::tokenizer::with_test_layout_cache(cache.path().to_path_buf(), async {
            let scoped_layout =
                crate::embed::tokenizer::resolve_layout(super::super::jobs::DEFAULT_MODEL_REPO);
            assert_eq!(scoped_layout.fingerprint(), fixture_layout.fingerprint());
            an_ephemeral_capture_reuses_only_vectors_for_its_exact_current_inputs_with_layout()
                .await;
        })
        .await;
    }

    #[cfg(feature = "semantic-search")]
    async fn an_ephemeral_capture_reuses_only_vectors_for_its_exact_current_inputs_with_layout() {
        resume_admission();
        let tmp = linked_workspace();
        let root = tmp.path().canonicalize().unwrap();
        let capture = capture_source(&CaptureRequest::new(&root), CaptureLimits::default())
            .await
            .unwrap();
        assert!(
            capture.sections.iter().any(|section| {
                section.parent_key == "ADR-002" && section.canonical_key == "ADR-002#s0"
            }),
            "the fixture must capture ADR-002's actual first section before publication"
        );
        let capability = bound_capability(root.clone());
        let deadline = || std::time::Instant::now() + std::time::Duration::from_secs(120);
        maintain_index(&capability, CaptureLimits::default(), deadline())
            .await
            .unwrap();
        let profile = test_profile(2000);
        embed_once(&capability, &profile, 0.25).await.unwrap();
        let pointer = std::fs::read(capability.index_root().join("CURRENT.json")).unwrap();
        let prd = root.join("prds/PRD-001-auth.md");
        std::fs::write(
            &prd,
            "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Auth\n---\n\nChanged input.\n",
        )
        .unwrap();
        let adr = root.join("adrs/ADR-002-storage.md");
        let text = std::fs::read_to_string(&adr)
            .unwrap()
            .replace("status: active", "status: draft");
        std::fs::write(&adr, text).unwrap();
        std::fs::write(
            root.join("adrs/ADR-003-new.md"),
            "---\nid: ADR-003\nkind: adr\nstatus: draft\ntitle: New\n---\n\nNo vector yet.\n",
        )
        .unwrap();
        let read = open_workspace_read(&root, None, CaptureLimits::default())
            .await
            .unwrap();
        assert!(!read.is_persisted());
        let query = vec![0.25f32; crate::db::schema::EMBEDDING_DIM as usize];
        let found = search_semantic_in_view(
            capability.index_root(),
            read.view().unwrap(),
            &query,
            read.view()
                .unwrap()
                .semantic_profile_id()
                .expect("retain the verified vector space"),
            1,
            &PinnedFilter {
                status: Some("draft".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(
            found.eligible_rows, 2,
            "only unchanged ADR-002 and its section remain eligible"
        );
        assert_eq!(found.hits.len(), 1);
        assert_eq!(
            found.hits[0]
                .parent_key
                .as_deref()
                .unwrap_or(&found.hits[0].canonical_key),
            "ADR-002"
        );
        let rooted = open_rooted_canonical_read(&root, CaptureLimits::default())
            .await
            .unwrap();
        let rooted_found = search_rooted_semantic(
            &rooted,
            &query,
            &profile.profile_id(),
            10,
            &PinnedFilter {
                status: Some("draft".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(rooted_found.eligible_rows, 2);
        assert!(
            rooted_found.hits.iter().all(|hit| hit
                .parent_key
                .as_deref()
                .unwrap_or(&hit.canonical_key)
                == "ADR-002")
        );
        assert!(
            search_rooted_semantic(&rooted, &query, "different-profile", 10, &NO_FILTER)
                .await
                .is_err()
        );
        assert_eq!(
            std::fs::read(capability.index_root().join("CURRENT.json")).unwrap(),
            pointer
        );
        assert_eq!(read.get_record("ADR-002").unwrap().status, "draft");
        std::fs::rename(&adr, root.join("adrs/ADR-002-renamed.md")).unwrap();
        let renamed = open_workspace_read(&root, None, CaptureLimits::default())
            .await
            .unwrap();
        let excluded = search_semantic_in_view(
            capability.index_root(),
            renamed.view().unwrap(),
            &query,
            &profile.profile_id(),
            10,
            &NO_FILTER,
        )
        .await
        .unwrap();
        assert_eq!(
            excluded.eligible_rows, 0,
            "a moved path cannot reuse its previous incarnation"
        );
        assert!(excluded.hits.is_empty());
        let rooted_renamed = open_rooted_canonical_read(&root, CaptureLimits::default())
            .await
            .unwrap();
        let rooted_excluded = search_rooted_semantic(
            &rooted_renamed,
            &query,
            &profile.profile_id(),
            10,
            &NO_FILTER,
        )
        .await
        .unwrap();
        assert_eq!(rooted_excluded.eligible_rows, 0);
        assert!(rooted_excluded.hits.is_empty());
        assert_eq!(
            std::fs::read(capability.index_root().join("CURRENT.json")).unwrap(),
            pointer
        );
    }

    #[tokio::test]
    async fn pinned_get_keeps_shared_aliases_ambiguous_and_keys_exact() {
        resume_admission();
        let tmp = linked_workspace();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::write(
            root.join("prds/PRD-003-alpha.md"),
            "---\nid: PRD-001\nslug: prd-alpha-k11111111111111111111111111111111\n\
             kind: prd\nstatus: active\ntitle: Alpha\n---\n\nAlpha body.\n",
        )
        .unwrap();
        let capability = bound_capability(root);
        let (published, _) = maintain_index(
            &capability,
            CaptureLimits::default(),
            std::time::Instant::now() + std::time::Duration::from_secs(120),
        )
        .await
        .unwrap();

        let ambiguity = get_pinned_artifact(capability.index_root(), "PRD-001")
            .await
            .unwrap()
            .result
            .unwrap_err();
        assert!(matches!(
            ambiguity,
            crate::artifact::canonical_key::ResolveError::Ambiguous { .. }
        ));
        let alpha = get_pinned_artifact(
            capability.index_root(),
            "prd-alpha-k11111111111111111111111111111111",
        )
        .await
        .unwrap();
        assert!(!alpha.source_set_digest.is_empty());
        let alpha = alpha.result.unwrap().unwrap();
        assert_eq!(
            alpha.canonical_key,
            "prd-alpha-k11111111111111111111111111111111"
        );

        let adr = get_pinned_artifact(capability.index_root(), "ADR-002")
            .await
            .unwrap();
        assert!(adr.result.unwrap().is_some());
        assert!(!published.descriptor.generation_id.is_empty());
    }
    #[tokio::test]
    async fn bulk_artifacts_match_single_get_and_keep_the_supplied_native_snapshot() {
        fn assert_same_fields(expected: &PinnedArtifact, actual: &PinnedArtifact) {
            assert_eq!(actual.canonical_key, expected.canonical_key);
            assert_eq!(actual.display_id, expected.display_id);
            assert_eq!(actual.title, expected.title);
            assert_eq!(actual.kind, expected.kind);
            assert_eq!(actual.status, expected.status);
            assert_eq!(actual.body, expected.body);
            assert_eq!(actual.source_path, expected.source_path);
            assert_eq!(actual.source_digest, expected.source_digest);
            assert_eq!(actual.semantic_state, expected.semantic_state);
        }

        resume_admission();
        let tmp = linked_workspace();
        let root = tmp.path().canonicalize().unwrap();
        let capability = bound_capability(root.clone());
        let deadline = || std::time::Instant::now() + std::time::Duration::from_secs(120);
        let (first, _) = maintain_index(&capability, CaptureLimits::default(), deadline())
            .await
            .unwrap();
        let initial = read_pinned_artifacts(capability.index_root(), &first.descriptor)
            .await
            .unwrap();
        assert_eq!(initial.len(), 2);
        for row in &initial {
            let read =
                get_pinned_artifact(capability.index_root(), &row.canonical_key.to_lowercase())
                    .await
                    .unwrap();
            assert!(!read.source_set_digest.is_empty());
            assert_eq!(read.generation_id, first.descriptor.generation_id);
            assert_eq!(
                read.artifacts_version,
                first.manifest.table_versions.artifacts
            );
            let single = read.result.unwrap().unwrap();
            assert_same_fields(&single, row);
        }

        let new_source = "---\nid: ADR-002\nkind: adr\nstatus: active\ntitle: New storage\n---\n\nNew body é.\n\n  ";
        std::fs::write(root.join("adrs/ADR-002-storage.md"), new_source).unwrap();
        std::fs::remove_file(root.join("prds/PRD-001-auth.md")).unwrap();
        let (second, _) = maintain_index(&capability, CaptureLimits::default(), deadline())
            .await
            .unwrap();
        assert_ne!(
            first.descriptor.generation_id,
            second.descriptor.generation_id
        );
        assert_ne!(
            first.manifest.table_versions.artifacts,
            second.manifest.table_versions.artifacts
        );
        let pointer = std::fs::read(capability.index_root().join("CURRENT.json")).unwrap();

        let old = read_pinned_artifacts(capability.index_root(), &first.descriptor)
            .await
            .unwrap();
        assert_eq!(
            old.len(),
            initial.len(),
            "the deleted row still belongs to the old snapshot"
        );
        for expected in &initial {
            let actual = old
                .iter()
                .find(|row| row.canonical_key == expected.canonical_key)
                .unwrap();
            assert_same_fields(expected, actual);
        }
        let current = read_pinned_artifacts(capability.index_root(), &second.descriptor)
            .await
            .unwrap();
        assert_eq!(current.len(), 1);
        assert_eq!(current[0].canonical_key, "ADR-002");
        assert_eq!(current[0].title, "New storage");
        let (_, expected_body) =
            crate::artifact::frontmatter::parse_frontmatter(new_source).unwrap();
        assert_eq!(current[0].body.as_deref(), Some(expected_body.as_str()));

        // A checksummed manifest naming a missing native version must fail,
        // not silently read the current physical table head.
        let mut missing_manifest = (*first.manifest).clone();
        missing_manifest.table_versions.artifacts = u64::MAX;
        let bytes = serde_json::to_vec(&missing_manifest).unwrap();
        let missing_path = "bulk-unavailable-version.json";
        std::fs::write(capability.index_root().join(missing_path), &bytes).unwrap();
        let mut missing_descriptor = first.descriptor.clone();
        missing_descriptor.manifest_path = missing_path.to_string();
        missing_descriptor.manifest_sha256 = super::super::sha256_hex(&bytes);
        assert!(matches!(
            read_pinned_artifacts(capability.index_root(), &missing_descriptor).await,
            Err(ConstellationError::IndexGenerationUnavailable { .. })
        ));
        let mut corrupt_descriptor = first.descriptor.clone();
        corrupt_descriptor.manifest_sha256 = "00".repeat(32);
        assert!(matches!(
            read_pinned_artifacts(capability.index_root(), &corrupt_descriptor).await,
            Err(ConstellationError::IndexGenerationUnavailable { .. })
        ));
        assert_eq!(
            std::fs::read(capability.index_root().join("CURRENT.json")).unwrap(),
            pointer
        );
    }

    #[tokio::test]
    async fn inventory_stays_pinned_and_tracks_updates_and_deletes() {
        resume_admission();
        let tmp = linked_workspace();
        let root = tmp.path().canonicalize().unwrap();
        let capability = bound_capability(root.clone());
        let deadline = || std::time::Instant::now() + std::time::Duration::from_secs(120);
        maintain_index(&capability, CaptureLimits::default(), deadline())
            .await
            .unwrap();
        let first = list_pinned_documents(capability.index_root(), 0, 100)
            .await
            .unwrap();
        assert_eq!(first.documents.len(), 2);
        assert!(
            first
                .documents
                .iter()
                .all(|row| !row.source_digest.is_empty())
        );
        let adr = root.join("adrs/ADR-002-storage.md");
        std::fs::write(
            &adr,
            "---\nid: ADR-002\nkind: adr\nstatus: active\ntitle: New storage\n---\n\nNew body.\n",
        )
        .unwrap();
        maintain_index(&capability, CaptureLimits::default(), deadline())
            .await
            .unwrap();
        let updated = list_pinned_documents(capability.index_root(), 0, 100)
            .await
            .unwrap();
        assert_ne!(first.generation_id, updated.generation_id);
        let digest = |page: &IndexedDocumentPage| {
            page.documents
                .iter()
                .find(|row| row.canonical_key == "ADR-002")
                .unwrap()
                .source_digest
                .clone()
        };
        assert_ne!(digest(&first), digest(&updated));
        std::fs::remove_file(&adr).unwrap();
        maintain_index(&capability, CaptureLimits::default(), deadline())
            .await
            .unwrap();
        let after_delete = list_pinned_documents(capability.index_root(), 0, 100)
            .await
            .unwrap();
        assert_eq!(after_delete.documents.len(), 1);
        assert_eq!(after_delete.documents[0].canonical_key, "PRD-001");
        assert_eq!(
            after_delete.documents[0].source_digest,
            first
                .documents
                .iter()
                .find(|row| row.canonical_key == "PRD-001")
                .unwrap()
                .source_digest
        );
    }

    /// A profile whose dimensions match the table, so admission will accept it.
    /// Distinct profiles differ in `body_prefix_chars`, which changes `profile_id`
    /// and therefore the whole binding identity — that is what makes a
    /// profile-to-profile migration observable here.
    #[cfg(feature = "semantic-search")]
    fn test_profile(body_prefix_chars: usize) -> super::super::jobs::EmbeddingProfile {
        super::super::jobs::EmbeddingProfile {
            model_repo: super::super::jobs::DEFAULT_MODEL_REPO.to_string(),
            weights_revision: "test-revision".to_string(),
            weights_checksums: vec!["weights-sha".to_string()],
            tokenizer_checksum: "tok-sha".to_string(),
            tokenizer_config_checksum: "tokcfg-sha".to_string(),
            dimensions: super::super::lance_tables::EMBEDDING_DIM as u32,
            engine_version: ENGINE_VERSION.to_string(),
            pooling: "cls".to_string(),
            normalization: "l2".to_string(),
            query_prefix: String::new(),
            document_prefix: String::new(),
            body_prefix_chars,
            max_tokens: super::super::jobs::DEFAULT_MAX_TOKENS,
            padding: "none".to_string(),
            truncation: "longest_first".to_string(),
            section_layout_fingerprint: crate::embed::tokenizer::resolve_layout(
                super::super::jobs::DEFAULT_MODEL_REPO,
            )
            .layout()
            .fingerprint(),
        }
    }

    #[cfg(feature = "semantic-search")]
    #[tokio::test]
    async fn fresh_persisted_read_accepts_durable_embedding_failure_diagnostics() {
        use arrow_array::StringArray;
        resume_admission();
        let tmp = linked_workspace();
        let root = tmp.path().canonicalize().unwrap();
        let capability = bound_capability(root.clone());
        let deadline = || std::time::Instant::now() + std::time::Duration::from_secs(120);
        maintain_index(&capability, CaptureLimits::default(), deadline())
            .await
            .unwrap();
        let prepared = prepare_embedding_batch(&capability, &test_profile(2000), deadline())
            .await
            .unwrap();
        let job = prepared
            .inputs
            .iter()
            .find(|input| input.job.row_role() == super::super::jobs::EmbeddingRowRole::Artifact)
            .expect("fixture must admit an artifact")
            .job
            .clone();
        let outcome = fail_embedding_batch(
            &capability,
            &prepared,
            std::slice::from_ref(&job),
            "model failed deliberately",
            deadline(),
        )
        .await
        .unwrap();
        assert!(outcome.failed.contains(&job.canonical_key));
        let read = open_workspace_read(&root, None, CaptureLimits::default())
            .await
            .unwrap();
        assert!(read.is_persisted());
        assert!(read.get_record(&job.canonical_key).is_some());

        let descriptor = storage::read_current(capability.index_root())
            .unwrap()
            .unwrap();
        let manifest = storage::read_manifest(capability.index_root(), &descriptor).unwrap();
        let marker = marker_for(&manifest);
        let bound = capture_with_published_identity(read.captured().unwrap(), &manifest).unwrap();
        verify_captured_rows_at_versions(
            capability.index_root(),
            &marker,
            manifest.table_versions,
            &bound,
        )
        .await
        .unwrap();
        let reader = super::super::lance_tables::open_table_at_version(
            capability.index_root(),
            &marker,
            "artifacts",
            manifest.table_versions.artifacts,
        )
        .await
        .unwrap();
        let mut checked = false;
        for batch in reader.query_batches().await.unwrap() {
            let keys = batch
                .column_by_name("canonical_key")
                .unwrap()
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap();
            let states = batch
                .column_by_name("semantic_state")
                .unwrap()
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap();
            let diagnostics = batch
                .column_by_name("diagnostics")
                .unwrap()
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap();
            for row in 0..batch.num_rows() {
                if keys.value(row) == job.canonical_key {
                    assert_eq!(states.value(row), "failed");
                    assert_eq!(diagnostics.value(row), "model failed deliberately");
                    checked = true;
                }
            }
        }
        assert!(checked, "failed artifact must exist at the published pin");
    }

    #[cfg(feature = "semantic-search")]
    #[tokio::test]
    async fn delete_only_maintenance_preserves_survivors_durable_embedding_failure() {
        use arrow_array::StringArray;

        resume_admission();
        let tmp = linked_workspace();
        let root = tmp.path().canonicalize().unwrap();
        // Keep A independent of B so removing B changes no surviving artifact.
        std::fs::write(
            root.join("prds/PRD-001-auth.md"),
            "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Auth\n---\n\nSurviving body.\n",
        )
        .unwrap();
        let capability = bound_capability(root.clone());
        let deadline = || std::time::Instant::now() + std::time::Duration::from_secs(120);
        maintain_index(&capability, CaptureLimits::default(), deadline())
            .await
            .unwrap();
        let prepared = prepare_embedding_batch(&capability, &test_profile(2000), deadline())
            .await
            .unwrap();
        let job = prepared
            .inputs
            .iter()
            .find(|input| {
                input.job.canonical_key == "PRD-001"
                    && input.job.row_role() == super::super::jobs::EmbeddingRowRole::Artifact
            })
            .expect("surviving artifact A must have an admitted job")
            .job
            .clone();
        let failure = fail_embedding_batch(
            &capability,
            &prepared,
            std::slice::from_ref(&job),
            "durable model failure",
            deadline(),
        )
        .await
        .unwrap();
        assert!(failure.failed.contains(&job.canonical_key));
        let before = storage::read_current(capability.index_root())
            .unwrap()
            .unwrap();
        let before_manifest = storage::read_manifest(capability.index_root(), &before).unwrap();
        assert!(
            before_manifest
                .source_entries
                .iter()
                .any(|entry| entry.canonical_key == "ADR-002")
        );

        std::fs::remove_file(root.join("adrs/ADR-002-storage.md")).unwrap();
        let (published, outcome) =
            maintain_index(&capability, CaptureLimits::default(), deadline())
                .await
                .expect("delete-only maintenance must accept operational diagnostics");
        assert!(
            outcome
                .commits
                .iter()
                .any(|commit| commit.kind == "delete" && commit.rows_affected == 1)
        );
        assert!(
            outcome.commits.iter().all(|commit| commit.kind != "merge"),
            "surviving artifacts must not be rewritten: {:?}",
            outcome.commits
        );
        assert!(outcome.verification.is_some());
        let after = storage::read_current(capability.index_root())
            .unwrap()
            .unwrap();
        assert_ne!(before.generation_id, after.generation_id);
        assert_eq!(after, published.descriptor);
        let manifest = storage::read_manifest(capability.index_root(), &after).unwrap();
        assert!(
            !manifest
                .source_entries
                .iter()
                .any(|entry| entry.canonical_key == "ADR-002")
        );
        assert!(
            manifest
                .source_entries
                .iter()
                .any(|entry| entry.canonical_key == job.canonical_key)
        );

        let marker = marker_for(&manifest);
        let reader = super::super::lance_tables::open_table_at_version(
            capability.index_root(),
            &marker,
            "artifacts",
            manifest.table_versions.artifacts,
        )
        .await
        .unwrap();
        let mut checked = false;
        for batch in reader.query_batches().await.unwrap() {
            let keys = batch
                .column_by_name("canonical_key")
                .unwrap()
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap();
            let states = batch
                .column_by_name("semantic_state")
                .unwrap()
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap();
            let diagnostics = batch
                .column_by_name("diagnostics")
                .unwrap()
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap();
            for row in 0..batch.num_rows() {
                if keys.value(row) == job.canonical_key {
                    assert_eq!(states.value(row), "failed");
                    assert_eq!(diagnostics.value(row), "durable model failure");
                    checked = true;
                }
            }
        }
        assert!(
            checked,
            "A's failed row must remain in the published generation"
        );
        let read = open_workspace_read(&root, None, CaptureLimits::default())
            .await
            .unwrap();
        assert!(read.is_persisted());
        assert_eq!(
            read.get_record("PRD-001").unwrap().body.trim(),
            "Surviving body."
        );
        assert!(read.get_record("ADR-002").is_none());
    }

    #[cfg(feature = "semantic-search")]
    #[tokio::test]
    async fn one_owner_publishes_reconcile_full_backlog_and_multiple_batches() {
        use super::super::capture::CaptureLimits;
        let tmp = workspace();
        for n in 2..=70 {
            std::fs::write(
                tmp.path().join("prds").join(format!("PRD-{n:03}-item.md")),
                format!("---\nid: PRD-{n:03}\nkind: prd\nstatus: draft\ntitle: Item {n}\n---\n\nBody {n}.\n"),
            ).unwrap();
        }
        let capability = bound_capability(tmp.path().canonicalize().unwrap());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(300);
        let publisher = super::super::publisher::RootedIndexPublisher::acquire_for_bootstrap(
            capability.opened_root().unwrap(),
            capability.workspace(),
            deadline.saturating_duration_since(std::time::Instant::now()),
        )
        .unwrap();
        maintain_index_owned(
            CaptureLimits::default(),
            deadline,
            DerivedCapturePolicy {
                deadline,
                allowance: None,
                expected_raw_source_set_digest: None,
            },
            &publisher,
            None,
            false,
        )
        .await
        .unwrap();
        let profile = test_profile(2000);
        prepare_embedding_batch_owned(&profile, deadline, &publisher, None, true)
            .await
            .unwrap();
        let descriptor = storage::read_current(capability.index_root())
            .unwrap()
            .unwrap();
        let manifest = storage::read_manifest(capability.index_root(), &descriptor).unwrap();
        assert!(manifest.pending_jobs.len() > MAX_PREPARED_BATCH);
        let mut batches = 0;
        loop {
            let prepared =
                prepare_embedding_batch_owned(&profile, deadline, &publisher, None, false)
                    .await
                    .unwrap();
            if prepared.inputs.is_empty() {
                break;
            }
            let results: Vec<_> = prepared
                .inputs
                .iter()
                .map(|input| super::super::jobs::ComputedEmbedding {
                    job: input.job.clone(),
                    vector: vec![0.25; crate::db::schema::EMBEDDING_DIM as usize],
                })
                .collect();
            let outcome =
                complete_embedding_batch_owned(&prepared, &results, deadline, &publisher, None)
                    .await
                    .unwrap();
            assert!(outcome.stale.is_empty());
            assert_eq!(outcome.published.len(), results.len());
            batches += 1;
        }
        assert!(batches > 1);
        let descriptor = storage::read_current(capability.index_root())
            .unwrap()
            .unwrap();
        let manifest = storage::read_manifest(capability.index_root(), &descriptor).unwrap();
        assert!(manifest.pending_jobs.is_empty());
    }

    /// Admit, compute a constant fill, and complete — one full cycle, with no
    /// model. `fill` is the marker that lets one cycle's vectors be told from
    /// another's.
    #[cfg(feature = "semantic-search")]
    async fn embed_once(
        capability: &MaintainCapability,
        profile: &super::super::jobs::EmbeddingProfile,
        fill: f32,
    ) -> Result<EmbeddingBatchOutcome, ConstellationError> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        let prepared = prepare_embedding_batch(capability, profile, deadline).await?;
        if prepared.inputs.is_empty() {
            return Ok(EmbeddingBatchOutcome {
                profile_id: profile.profile_id(),
                eligible_keys: Vec::new(),
                published: Vec::new(),
                stale: Vec::new(),
                cannot_judge: Vec::new(),
            });
        }
        let results: Vec<super::super::jobs::ComputedEmbedding> = prepared
            .inputs
            .iter()
            .map(|input| super::super::jobs::ComputedEmbedding {
                job: input.job.clone(),
                vector: vec![fill; crate::db::schema::EMBEDDING_DIM as usize],
            })
            .collect();
        complete_embedding_batch(capability, &prepared, &results, deadline).await
    }

    /// The completion writes vectors past the manifest's pin and records that
    /// head on the descriptor. The next reconcile must treat it as the
    /// baseline — before this contract existed, `compare_heads` read the
    /// movement as divergence and restored over the vectors on every pass.
    ///
    /// No model: the vectors are a constant fill, which is enough to prove
    /// *which* rows completed and never says anything about similarity.
    #[cfg(feature = "semantic-search")]
    #[tokio::test]
    async fn a_completed_embedding_batch_survives_the_next_reconcile() {
        resume_admission();
        let tmp = linked_workspace();
        let root = tmp.path().canonicalize().unwrap();
        let capability = bound_capability(root.clone());
        let deadline = || std::time::Instant::now() + std::time::Duration::from_secs(120);
        maintain_index(&capability, CaptureLimits::default(), deadline())
            .await
            .unwrap();

        let profile = test_profile(2000);
        let first = embed_once(&capability, &profile, 0.25).await.unwrap();
        assert!(
            !first.published.is_empty(),
            "the completion must publish at least one vector: {first:?}"
        );
        assert!(first.stale.is_empty(), "nothing moved: {first:?}");

        // A reconcile over unchanged sources commits nothing — and must not
        // rewind the head the completion recorded.
        maintain_index(&capability, CaptureLimits::default(), deadline())
            .await
            .unwrap();
        let page = list_pinned_documents(capability.index_root(), 0, 100)
            .await
            .unwrap();
        assert!(
            page.documents
                .iter()
                .all(|d| d.semantic_state.as_deref() == Some("ready")),
            "a pinned read of the current generation must serve the completed state"
        );

        // And the queue is closed: a second cycle under the same profile has
        // nothing to admit, so nothing is re-embedded.
        let second = embed_once(&capability, &profile, 0.25).await.unwrap();
        assert!(
            second.published.is_empty(),
            "a completed row must not be re-embedded: {second:?}"
        );

        // The vector itself is reachable: querying with the same vector the
        // completion published must return the row — similarity 1.0 modulo f32.
        let query = vec![0.25f32; crate::db::schema::EMBEDDING_DIM as usize];
        let found = search_pinned_semantic(
            capability.index_root(),
            &query,
            &profile.profile_id(),
            10,
            &NO_FILTER,
        )
        .await
        .unwrap();
        assert!(
            !found.hits.is_empty(),
            "a ready row at the completed head must be queryable: {:?}/{:?}",
            found.eligible_rows,
            found.pinned_artifacts_version
        );
    }

    #[cfg(feature = "semantic-search")]
    #[tokio::test]
    async fn edited_artifact_is_re_admitted_and_only_its_new_vector_is_current_without_supervisor()
    {
        resume_admission();
        let tmp = linked_workspace();
        let root = tmp.path().canonicalize().unwrap();
        let capability = bound_capability(root.clone());
        let deadline = || std::time::Instant::now() + std::time::Duration::from_secs(120);
        maintain_index(&capability, CaptureLimits::default(), deadline())
            .await
            .unwrap();

        let profile = test_profile(2000);
        embed_once(&capability, &profile, 0.25).await.unwrap();
        let old_read = open_workspace_read(
            &root,
            None,
            CaptureLimits {
                budget: std::time::Duration::from_secs(60),
                ..CaptureLimits::default()
            },
        )
        .await
        .unwrap();
        let old_manifest = {
            let descriptor = storage::read_current(capability.index_root())
                .unwrap()
                .unwrap();
            storage::read_manifest(capability.index_root(), &descriptor).unwrap()
        };
        let old_digest = old_manifest
            .source_entries
            .iter()
            .find(|entry| entry.canonical_key == "PRD-001")
            .unwrap()
            .input_digest
            .clone();

        std::fs::write(
            root.join("prds/PRD-001-auth.md"),
            "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Revised auth\n---\n\nNew unique semantic content.\n",
        )
        .unwrap();
        maintain_index(&capability, CaptureLimits::default(), deadline())
            .await
            .unwrap();
        assert!(
            super::super::runtime::MaintenanceSupervisor::registered(&root).is_none(),
            "this path must not depend on a running supervisor"
        );

        let prepared = prepare_embedding_batch(&capability, &profile, deadline())
            .await
            .unwrap();
        assert!(
            prepared
                .inputs
                .iter()
                .any(|input| input.job.canonical_key == "PRD-001"),
            "the edited artifact must be admitted under its canonical key"
        );
        let new_vector = {
            let mut vector = vec![0.0; crate::db::schema::EMBEDDING_DIM as usize];
            vector[1] = 1.0;
            vector
        };
        let results: Vec<_> = prepared
            .inputs
            .iter()
            .map(|input| super::super::jobs::ComputedEmbedding {
                job: input.job.clone(),
                vector: new_vector.clone(),
            })
            .collect();
        let completed = complete_embedding_batch(&capability, &prepared, &results, deadline())
            .await
            .unwrap();
        assert!(
            completed.published.iter().any(|key| key == "PRD-001"),
            "completion must publish the edited artifact's vector"
        );
        assert!(completed.eligible_keys.is_empty());

        let current_manifest = {
            let descriptor = storage::read_current(capability.index_root())
                .unwrap()
                .unwrap();
            storage::read_manifest(capability.index_root(), &descriptor).unwrap()
        };
        let current_entry = current_manifest
            .source_entries
            .iter()
            .find(|entry| entry.canonical_key == "PRD-001")
            .unwrap();
        assert_ne!(old_digest, current_entry.input_digest);
        assert!(current_manifest.pending_jobs.is_empty());
        assert_eq!(
            open_workspace_read(&root, None, CaptureLimits::default())
                .await
                .unwrap()
                .get_record("PRD-001")
                .unwrap()
                .body
                .trim(),
            "New unique semantic content."
        );

        let old_vector = vec![0.25; crate::db::schema::EMBEDDING_DIM as usize];
        let old_hits = search_pinned_semantic(
            capability.index_root(),
            &old_vector,
            &profile.profile_id(),
            100,
            &NO_FILTER,
        )
        .await
        .unwrap();
        let expected_similarity = 1.0 / (crate::db::schema::EMBEDDING_DIM as f64).sqrt();
        let mut edited_hits = old_hits
            .hits
            .iter()
            .filter(|hit| {
                hit.canonical_key == "PRD-001" || hit.parent_key.as_deref() == Some("PRD-001")
            })
            .peekable();
        assert!(
            edited_hits.peek().is_some(),
            "the current document remains searchable"
        );
        assert!(
            edited_hits.all(|hit| (hit.similarity - expected_similarity).abs() < 1e-5),
            "nearest-neighbor search must score the new vector, not serve the old one"
        );

        // The already-open generation remains immutable and still serves its
        // old vector even though CURRENT no longer admits that row.
        let snapshot_hits = search_semantic_in_view(
            capability.index_root(),
            old_read.view().unwrap(),
            &old_vector,
            &profile.profile_id(),
            100,
            &NO_FILTER,
        )
        .await
        .unwrap();
        assert!(
            snapshot_hits.hits.iter().any(|hit| {
                (hit.canonical_key == "PRD-001" || hit.parent_key.as_deref() == Some("PRD-001"))
                    && (hit.similarity - 1.0).abs() < 1e-5
            }),
            "the captured generation must keep serving its original vector"
        );
        let new_hits = search_pinned_semantic(
            capability.index_root(),
            &new_vector,
            &profile.profile_id(),
            100,
            &NO_FILTER,
        )
        .await
        .unwrap();
        assert!(
            new_hits.hits.iter().any(|hit| {
                (hit.canonical_key == "PRD-001" || hit.parent_key.as_deref() == Some("PRD-001"))
                    && (hit.similarity - 1.0).abs() < 1e-5
            }),
            "the edited artifact must be found through its newly published vector"
        );
    }

    /// A captured view must keep answering from the generation it captured,
    /// even after a **later** generation has been published.
    ///
    /// This is the substitution the captured path exists to prevent. The view
    /// is taken at generation G; the workspace is then edited and a second pass
    /// publishes H. A search that re-reads `CURRENT` would score G's records
    /// against H's vectors — every field self-consistent, the attribution
    /// wrong — so both entry points are exercised here and must report
    /// different generations.
    ///
    /// No model is involved: the query vector is the caller's, and the
    /// observable that distinguishes the two answers is the generation each one
    /// reports, which is decided before a single row is ranked.
    #[tokio::test]
    async fn a_captured_view_searches_its_own_generation_after_a_later_one_is_published() {
        resume_admission();
        let tmp = linked_workspace();
        let root = tmp.path().canonicalize().unwrap();
        let capability = bound_capability(root.clone());
        let deadline = || std::time::Instant::now() + std::time::Duration::from_secs(120);
        maintain_index(&capability, CaptureLimits::default(), deadline())
            .await
            .unwrap();

        // The view a read would have captured at G.
        let captured = capture(&root).await;
        let view = ensure_read_view(&root, Arc::clone(&captured))
            .await
            .unwrap();
        assert!(
            view.is_persisted(),
            "an unchanged workspace must read as the published generation"
        );
        let generation_g = view.snapshot_id().to_string();

        // A real change, published. H must be a genuinely different generation,
        // otherwise the assertion below would pass for the wrong reason.
        std::fs::write(
            root.join("adrs").join("ADR-003-payments.md"),
            "---\nid: ADR-003\nkind: adr\nstatus: active\ntitle: Payments\n---\n\nBody.\n",
        )
        .unwrap();
        maintain_index(&capability, CaptureLimits::default(), deadline())
            .await
            .unwrap();
        let generation_h = super::super::storage::read_current(capability.index_root())
            .unwrap()
            .expect("a pass published a generation")
            .generation_id;
        assert_ne!(
            generation_g, generation_h,
            "the fixture must publish a different generation, or this test proves nothing"
        );

        // A profile no row is bound under: the ranking is empty either way, and
        // what is asserted is which generation answered.
        let profile_id = "profile-that-no-row-is-ready-under";
        let query = vec![0.25f32; crate::db::schema::EMBEDDING_DIM as usize];

        let current =
            search_pinned_semantic(capability.index_root(), &query, profile_id, 10, &NO_FILTER)
                .await
                .unwrap();
        assert_eq!(
            current.generation_id, generation_h,
            "the CURRENT lookup is the operation that answers from whatever is published now"
        );

        let at_g = search_semantic_in_view(
            capability.index_root(),
            &view,
            &query,
            profile_id,
            10,
            &NO_FILTER,
        )
        .await
        .unwrap();
        assert_eq!(
            at_g.generation_id, generation_g,
            "a captured view must keep answering from the generation it captured"
        );
        assert_eq!(
            at_g.pinned_artifacts_version,
            view.descriptor()
                .expect("a persisted view carries its descriptor")
                .effective_artifacts_version(
                    view.manifest()
                        .expect("a persisted view carries its manifest"),
                )
                .unwrap(),
            "the tables it opened must be the ones that generation's descriptor resolves to, \
             not the head CURRENT names now"
        );
    }

    /// A capture without a retained pin must not borrow a later CURRENT.
    #[tokio::test]
    async fn a_capture_without_a_pinned_cache_does_not_borrow_current() {
        resume_admission();
        let tmp = linked_workspace();
        let root = tmp.path().canonicalize().unwrap();
        let capability = bound_capability(root.clone());
        let deadline = || std::time::Instant::now() + std::time::Duration::from_secs(120);
        maintain_index(&capability, CaptureLimits::default(), deadline())
            .await
            .unwrap();

        // This capture deliberately has no cache; publication alone cannot
        // authorize a later semantic lookup through it.
        std::fs::write(
            root.join("prds").join("PRD-001-auth.md"),
            "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Auth\nlinks:\n  - target: ADR-002\n    relation: refines\n---\n\nEdited after publication.\n",
        )
        .unwrap();
        let moved = capture(&root).await;
        let view = ReadView::from_capture(Arc::clone(&moved));
        assert!(
            !view.is_persisted(),
            "a capture that does not match the published source set is ephemeral"
        );
        assert!(
            super::super::storage::read_current(capability.index_root())
                .unwrap()
                .is_some(),
            "a generation is published — which is exactly what must not be borrowed"
        );

        let query = vec![0.25f32; crate::db::schema::EMBEDDING_DIM as usize];
        let err = search_semantic_in_view(
            capability.index_root(),
            &view,
            &query,
            "any-profile",
            10,
            &NO_FILTER,
        )
        .await
        .expect_err("an uncached capture cannot borrow a generation");
        assert_eq!(
            err.code(),
            crate::constellation::DiagnosticCode::IndexGenerationUnavailable
        );
    }

    /// An index root that does not resolve the captured generation is refused
    /// rather than answered from whatever is there.
    ///
    /// A second published workspace is the honest fixture: both roots have a
    /// `CURRENT`, and both answer — just not with this view's generation.
    #[tokio::test]
    async fn a_captured_view_refuses_an_index_root_that_serves_another_generation() {
        resume_admission();
        let captured_workspace = linked_workspace();
        let other_workspace = linked_workspace();
        // Deliberately different content: two indexes that publish the *same*
        // generation id would make the mismatch below unrepresentable, and the
        // test would pass for the wrong reason.
        std::fs::write(
            other_workspace
                .path()
                .join("adrs")
                .join("ADR-009-identity.md"),
            "---\nid: ADR-009\nkind: adr\nstatus: active\ntitle: Identity\n---\n\nOther index.\n",
        )
        .unwrap();
        let captured_root = captured_workspace.path().canonicalize().unwrap();
        let other_root = other_workspace.path().canonicalize().unwrap();
        let deadline = || std::time::Instant::now() + std::time::Duration::from_secs(120);
        for root in [&captured_root, &other_root] {
            maintain_index(
                &bound_capability(root.clone()),
                CaptureLimits::default(),
                deadline(),
            )
            .await
            .unwrap();
        }

        let captured = capture(&captured_root).await;
        let view = ensure_read_view(&captured_root, Arc::clone(&captured))
            .await
            .unwrap();
        assert!(view.is_persisted());

        let query = vec![0.25f32; crate::db::schema::EMBEDDING_DIM as usize];

        // The same view against its own root answers, so the refusal below is
        // about the root and not about the fixture.
        search_semantic_in_view(
            &captured_root.join(MaintainCapability::INDEX_DIR),
            &view,
            &query,
            "any-profile",
            10,
            &NO_FILTER,
        )
        .await
        .expect("the view's own index root must answer");

        let err = search_semantic_in_view(
            &other_root.join(MaintainCapability::INDEX_DIR),
            &view,
            &query,
            "any-profile",
            10,
            &NO_FILTER,
        )
        .await
        .expect_err("a root that does not hold this generation must not answer for it");
        assert_eq!(
            err.code(),
            super::super::DiagnosticCode::IndexGenerationUnavailable,
            "a root that cannot resolve this generation is unavailable, never a different \
             generation's answer: {err}"
        );
    }

    /// Abandoned head writes are rewound before admission reads the tables.
    ///
    /// A pass that crashed between its table commits and its manifest publish
    /// leaves a head nobody published. Both admission and completion now run the
    /// same recovery a reconcile does, so the rows an admission writes `pending`
    /// onto — and the state a completion reads to decide what is live — are the
    /// published ones rather than whatever the abandoned pass left behind.
    ///
    /// The write below is made **through a real Lance connection**, not a mock, so
    /// it is exactly the situation the restore exists for.
    #[cfg(feature = "semantic-search")]
    #[tokio::test]
    async fn an_abandoned_head_is_restored_before_admission_reads_the_tables() {
        resume_admission();
        let tmp = linked_workspace();
        let root = tmp.path().canonicalize().unwrap();
        let capability = bound_capability(root.clone());
        let deadline = || std::time::Instant::now() + std::time::Duration::from_secs(120);
        maintain_index(&capability, CaptureLimits::default(), deadline())
            .await
            .unwrap();

        let index_root = capability.index_root().to_path_buf();
        let published_head = {
            let descriptor = super::super::storage::read_current(&index_root)
                .unwrap()
                .unwrap();
            let manifest = super::super::storage::read_manifest(&index_root, &descriptor).unwrap();
            descriptor.effective_artifacts_version(&manifest).unwrap()
        };

        // An abandoned pass: a real commit to the artifacts table that no
        // manifest, and therefore no descriptor, ever names.
        {
            let connection = super::super::lance_tables::open_wrapped_connection(&index_root)
                .await
                .unwrap();
            let table = connection
                .open_table(super::super::manifest::TABLE_ARTIFACTS_V1)
                .execute()
                .await
                .unwrap();
            table
                .update()
                .column("semantic_state", "'failed'")
                .execute()
                .await
                .unwrap();
        }

        let profile = test_profile(2000);
        let prepared = prepare_embedding_batch(&capability, &profile, deadline())
            .await
            .expect("admission must recover the published baseline, not fail on it");
        assert!(
            !prepared.inputs.is_empty(),
            "the restored rows are still owed vectors"
        );

        let descriptor = super::super::storage::read_current(&index_root)
            .unwrap()
            .unwrap();
        let manifest = super::super::storage::read_manifest(&index_root, &descriptor).unwrap();
        assert!(
            manifest.table_versions.artifacts > published_head,
            "admission committed its own `pending` writes on top of the restored head"
        );
        let head_after = descriptor.effective_artifacts_version(&manifest).unwrap();
        assert!(
            head_after > published_head,
            "the head admission published must be the one the manifest and the descriptor agree on"
        );

        // The abandoned `failed` state is gone: the rows now say `pending`,
        // because the restore rewound them and admission re-admitted them.
        let page = list_pinned_documents(&index_root, 0, 100).await.unwrap();
        assert!(
            page.documents
                .iter()
                .all(|d| d.semantic_state.as_deref() == Some("pending")),
            "the abandoned pass's state must not survive into the admitted rows: {:?}",
            page.documents
        );
    }

    async fn projected_artifacts(
        index_root: &Path,
    ) -> std::collections::BTreeMap<String, serde_json::Value> {
        use arrow_array::{Array, LargeStringArray, ListArray, StringArray};
        let descriptor = storage::read_current(index_root).unwrap().unwrap();
        let manifest = storage::read_manifest(index_root, &descriptor).unwrap();
        let table = super::super::lance_tables::open_table_at_version(
            index_root,
            &marker_for(&manifest),
            "artifacts",
            descriptor.effective_artifacts_version(&manifest).unwrap(),
        )
        .await
        .unwrap();
        let mut rows = std::collections::BTreeMap::new();
        for batch in table.query_batches().await.unwrap() {
            for row in 0..batch.num_rows() {
                let mut fields = serde_json::Map::new();
                for name in [
                    "id",
                    "kind",
                    "status",
                    "title",
                    "depth",
                    "author",
                    "parent_epic",
                    "valid_until",
                    "created_at",
                    "updated_at",
                    "canonical_key",
                    "relative_path",
                    "source_digest",
                    "input_digest",
                    "profile_id",
                    "semantic_state",
                ] {
                    let col = batch
                        .column_by_name(name)
                        .unwrap()
                        .as_any()
                        .downcast_ref::<StringArray>()
                        .unwrap();
                    let value = if col.is_null(row) {
                        serde_json::Value::Null
                    } else {
                        col.value(row).into()
                    };
                    fields.insert(name.into(), value);
                }
                let body = batch
                    .column_by_name("body")
                    .unwrap()
                    .as_any()
                    .downcast_ref::<LargeStringArray>()
                    .unwrap();
                fields.insert("body".into(), body.value(row).into());
                let tags = batch
                    .column_by_name("tags")
                    .unwrap()
                    .as_any()
                    .downcast_ref::<ListArray>()
                    .unwrap();
                let values = if tags.is_null(row) {
                    Vec::new()
                } else {
                    let values = tags.value(row);
                    let strings = values.as_any().downcast_ref::<StringArray>().unwrap();
                    (0..strings.len())
                        .map(|i| strings.value(i).to_string())
                        .collect::<Vec<_>>()
                };
                fields.insert("tags".into(), serde_json::json!(values));
                let key = fields
                    .get("canonical_key")
                    .unwrap()
                    .as_str()
                    .unwrap()
                    .to_string();
                assert!(rows.insert(key, fields.into()).is_none());
            }
        }
        rows
    }

    #[cfg(feature = "semantic-search")]
    async fn publish_real_vectors(
        capability: &MaintainCapability,
        profile: &super::super::jobs::EmbeddingProfile,
        embedder: &mut crate::embed::Embedder,
    ) {
        loop {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(600);
            let prepared = prepare_embedding_batch(capability, profile, deadline)
                .await
                .unwrap();
            if prepared.inputs.is_empty() {
                break;
            }
            let results: Vec<_> = prepared
                .inputs
                .iter()
                .map(|input| {
                    assert_eq!(
                        super::super::sha256_hex(input.input_text.as_bytes()),
                        input.job.input_digest
                    );
                    super::super::jobs::ComputedEmbedding {
                        job: input.job.clone(),
                        vector: embedder.embed(&input.input_text).unwrap(),
                    }
                })
                .collect();
            let outcome = complete_embedding_batch(capability, &prepared, &results, deadline)
                .await
                .unwrap();
            assert!(outcome.stale.is_empty());
            assert_eq!(outcome.published.len(), results.len());
        }
    }

    #[cfg(feature = "semantic-search")]
    async fn pinned_vectors(
        index_root: &Path,
        role: &str,
    ) -> std::collections::BTreeMap<String, Vec<f32>> {
        use arrow_array::{Array, FixedSizeListArray, Float32Array, StringArray};
        let descriptor = storage::read_current(index_root).unwrap().unwrap();
        let manifest = storage::read_manifest(index_root, &descriptor).unwrap();
        let version = if role == "artifacts" {
            descriptor.effective_artifacts_version(&manifest).unwrap()
        } else {
            descriptor.effective_sections_version(&manifest).unwrap()
        };
        let table = super::super::lance_tables::open_table_at_version(
            index_root,
            &marker_for(&manifest),
            role,
            version,
        )
        .await
        .unwrap();
        let mut rows = std::collections::BTreeMap::new();
        for batch in table.query_batches().await.unwrap() {
            let keys = batch
                .column_by_name("canonical_key")
                .unwrap()
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap();
            let vectors = batch
                .column_by_name("embedding")
                .unwrap()
                .as_any()
                .downcast_ref::<FixedSizeListArray>()
                .unwrap();
            let state = batch
                .column_by_name("semantic_state")
                .unwrap()
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap();
            for row in 0..batch.num_rows() {
                assert_eq!(state.value(row), "ready");
                assert!(!vectors.is_null(row));
                let vector = vectors.value(row);
                let values = vector.as_any().downcast_ref::<Float32Array>().unwrap();
                assert_eq!(values.len(), 1024, "{role} vector dimension");
                assert_eq!(values.null_count(), 0, "{role} vector has null components");
                assert!(values.values().iter().all(|value| value.is_finite()));
                assert!(values.values().iter().any(|value| *value != 0.0));
                let values = values.values().to_vec();
                assert!(rows.insert(keys.value(row).to_string(), values).is_none());
            }
        }
        rows
    }

    #[cfg(feature = "semantic-search")]
    async fn pinned_sections(
        index_root: &Path,
    ) -> std::collections::BTreeMap<String, (String, usize, usize, String, String, String)> {
        use arrow_array::{LargeStringArray, StringArray, UInt64Array};
        let descriptor = storage::read_current(index_root).unwrap().unwrap();
        let manifest = storage::read_manifest(index_root, &descriptor).unwrap();
        let table = super::super::lance_tables::open_table_at_version(
            index_root,
            &marker_for(&manifest),
            "sections",
            descriptor.effective_sections_version(&manifest).unwrap(),
        )
        .await
        .unwrap();
        let mut result = std::collections::BTreeMap::new();
        for batch in table.query_batches().await.unwrap() {
            let strings = |name: &str| {
                batch
                    .column_by_name(name)
                    .unwrap()
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .unwrap()
            };
            let starts = batch
                .column_by_name("byte_start")
                .unwrap()
                .as_any()
                .downcast_ref::<UInt64Array>()
                .unwrap();
            let ends = batch
                .column_by_name("byte_end")
                .unwrap()
                .as_any()
                .downcast_ref::<UInt64Array>()
                .unwrap();
            let content = batch
                .column_by_name("content")
                .unwrap()
                .as_any()
                .downcast_ref::<LargeStringArray>()
                .unwrap();
            for row in 0..batch.num_rows() {
                let key = strings("canonical_key").value(row).to_string();
                let value = (
                    strings("parent_key").value(row).to_string(),
                    starts.value(row) as usize,
                    ends.value(row) as usize,
                    content.value(row).to_string(),
                    strings("input_digest").value(row).to_string(),
                    strings("profile_id").value(row).to_string(),
                );
                assert!(result.insert(key, value).is_none());
            }
        }
        result
    }

    #[tokio::test]
    async fn incremental_publication_matches_a_fresh_build_after_mixed_changes() {
        resume_admission();
        let incremental = linked_workspace();
        let fresh = TempDir::new().unwrap();
        let external = workspace();
        std::fs::write(
            external.path().join("adrs/ADR-900-external.md"),
            "---\nid: ADR-900\nkind: adr\nstatus: active\ntitle: External\n---\n\nExternal body.\n",
        )
        .unwrap();
        let external_spec =
            super::super::federation::SourceSpec::new(external.path().to_path_buf());
        let external_id = super::super::federation::spec_source_id(&external_spec).unwrap();
        let qualified = format!("ADR-900@{external_id}");
        let initial = incremental.path().join("prds/PRD-001-auth.md");
        let doc = std::fs::read_to_string(&initial).unwrap();
        std::fs::write(
            &initial,
            doc.replace(
                "    relation: refines\n",
                &format!("    relation: refines\n  - target: {qualified}\n    relation: refines\n"),
            ),
        )
        .unwrap();
        let git = |root: &Path, args: &[&str]| -> String {
            let output = std::process::Command::new("git")
                .arg("-C")
                .arg(root)
                .args(args)
                .env("HOME", incremental.path())
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_INDEX_FILE")
                .env_remove("GIT_CONFIG_GLOBAL")
                .env_remove("GIT_CONFIG_COUNT")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        let apply_final_state = |root: &Path| {
            std::fs::remove_file(root.join("adrs/ADR-002-storage.md")).unwrap();
            std::fs::rename(
                root.join("prds/PRD-001-auth.md"),
                root.join("prds/PRD-001-renamed.md"),
            )
            .unwrap();
            std::fs::write(
                root.join("prds/PRD-001-renamed.md"),
                format!("---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Auth revised\ndepth: deep\nauthor: Eli Rum\ntags:\n  - security\nlinks:\n  - target: SPEC-002\n    relation: based_on\n  - target: {qualified}\n    relation: informs\n---\n\nChanged.\n"),
            )
            .unwrap();
            std::fs::write(
                root.join("specs/SPEC-002-new.md"),
                "---\nid: SPEC-002\nkind: spec\nstatus: draft\ntitle: New\n---\n\nNew document.\n",
            )
            .unwrap();
        };
        let incremental_cap = bound_capability(incremental.path().canonicalize().unwrap());
        let deadline = || std::time::Instant::now() + std::time::Duration::from_secs(120);
        #[cfg(feature = "semantic-search")]
        let mut real_model = if std::env::var("FORGEPLAN_REQUIRE_MODEL_IN_TESTS").as_deref()
            == Ok("1")
        {
            let resolved = super::super::jobs::ResolvedProfile::open(
                &crate::embed::resolve_cache_dir(),
                super::super::jobs::DEFAULT_MODEL_REPO,
                ENGINE_VERSION,
                super::super::jobs::DEFAULT_BODY_PREFIX_CHARS,
            )
            .expect("required cached model and tokenizer layout");
            let tokenizer =
                crate::embed::tokenizer::MetadataTokenizer::load(&resolved.snapshot_root)
                    .expect("required cached tokenizer metadata");
            assert_eq!(
                tokenizer.layout().fingerprint(),
                resolved.profile.section_layout_fingerprint
            );
            let embedder = crate::embed::Embedder::from_snapshot(&resolved.snapshot_root, "bge-m3")
                .expect("required cached model must load without downloading");
            Some((resolved.profile, embedder, tokenizer))
        } else {
            None
        };
        maintain_index(&incremental_cap, CaptureLimits::default(), deadline())
            .await
            .unwrap();
        #[cfg(feature = "semantic-search")]
        let metadata_vectors = if let Some((profile, embedder, _)) = &mut real_model {
            publish_real_vectors(&incremental_cap, profile, embedder).await;
            let artifacts = pinned_vectors(incremental_cap.index_root(), "artifacts").await;
            let sections = pinned_vectors(incremental_cap.index_root(), "sections").await;
            assert!(!artifacts.is_empty());
            assert!(!sections.is_empty());
            let section_bindings = pinned_sections(incremental_cap.index_root()).await;
            let descriptor = storage::read_current(incremental_cap.index_root())
                .unwrap()
                .unwrap();
            let manifest =
                storage::read_manifest(incremental_cap.index_root(), &descriptor).unwrap();
            assert!(manifest.pending_jobs.is_empty());
            Some((artifacts, sections, section_bindings))
        } else {
            None
        };
        let original_graph = list_pinned_graph(incremental_cap.index_root())
            .await
            .unwrap();
        assert_eq!(original_graph.edges.len(), 2);
        assert!(original_graph.edges.contains(&(
            "PRD-001".into(),
            "ADR-002".into(),
            "refines".into()
        )));
        assert!(original_graph.edges.contains(&(
            "PRD-001".into(),
            qualified.clone(),
            "refines".into()
        )));
        let before_metadata = projected_artifacts(incremental_cap.index_root()).await;
        let initial_path = incremental.path().join("prds/PRD-001-auth.md");
        let initial_bytes = std::fs::read_to_string(&initial_path).unwrap();
        std::fs::write(
            &initial_path,
            initial_bytes.replace("title: Auth\n", "title: Auth\nauthor: Eli Rum\n"),
        )
        .unwrap();
        maintain_index(&incremental_cap, CaptureLimits::default(), deadline())
            .await
            .unwrap();
        #[cfg(feature = "semantic-search")]
        if let Some((artifacts, sections, section_bindings)) = &metadata_vectors {
            assert_eq!(
                *artifacts,
                pinned_vectors(incremental_cap.index_root(), "artifacts").await
            );
            assert_eq!(
                *sections,
                pinned_vectors(incremental_cap.index_root(), "sections").await
            );
            assert_eq!(
                *section_bindings,
                pinned_sections(incremental_cap.index_root()).await
            );
            let descriptor = storage::read_current(incremental_cap.index_root())
                .unwrap()
                .unwrap();
            let manifest =
                storage::read_manifest(incremental_cap.index_root(), &descriptor).unwrap();
            assert!(
                manifest.pending_jobs.is_empty(),
                "metadata-only reconcile reopened embedding jobs"
            );
        }
        let after_metadata = projected_artifacts(incremental_cap.index_root()).await;
        assert_eq!(after_metadata["PRD-001"]["author"], "Eli Rum");
        assert_ne!(
            before_metadata["PRD-001"]["source_digest"],
            after_metadata["PRD-001"]["source_digest"]
        );
        assert_eq!(
            before_metadata["PRD-001"]["input_digest"],
            after_metadata["PRD-001"]["input_digest"]
        );
        assert_eq!(before_metadata["ADR-002"], after_metadata["ADR-002"]);
        #[cfg(feature = "semantic-search")]
        if metadata_vectors.is_some() {
            for key in ["PRD-001", "ADR-002"] {
                assert_eq!(before_metadata[key]["semantic_state"], "ready");
                assert_eq!(after_metadata[key]["semantic_state"], "ready");
                assert_eq!(
                    before_metadata[key]["profile_id"],
                    after_metadata[key]["profile_id"]
                );
                assert_eq!(
                    before_metadata[key]["input_digest"],
                    after_metadata[key]["input_digest"]
                );
            }
        }
        #[cfg(feature = "semantic-search")]
        drop(metadata_vectors);
        apply_final_state(incremental.path());
        git(incremental.path(), &["init", "-q"]);
        git(
            incremental.path(),
            &[
                "add",
                "--",
                "prds/PRD-001-renamed.md",
                "specs/SPEC-002-new.md",
            ],
        );
        git(
            incremental.path(),
            &[
                "-c",
                "user.name=Eli Rum",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "-qm",
                "final canonical corpus",
            ],
        );
        let oid = git(incremental.path(), &["rev-parse", "HEAD"]);
        let tree = git(incremental.path(), &["rev-parse", "HEAD^{tree}"]);
        assert!(!oid.is_empty() && !tree.is_empty());
        git(
            fresh.path(),
            &[
                "clone",
                "--quiet",
                "--no-hardlinks",
                incremental.path().to_str().unwrap(),
                ".",
            ],
        );
        assert_eq!(git(fresh.path(), &["rev-parse", "HEAD"]), oid);
        assert_eq!(git(fresh.path(), &["rev-parse", "HEAD^{tree}"]), tree);
        for path in ["prds/PRD-001-renamed.md", "specs/SPEC-002-new.md"] {
            let object = git(incremental.path(), &["rev-parse", &format!("HEAD:{path}")]);
            assert!(!object.is_empty());
            assert_eq!(
                git(incremental.path(), &["hash-object", "--", path]),
                object
            );
            assert_eq!(git(fresh.path(), &["hash-object", "--", path]), object);
            assert_eq!(
                std::fs::read(incremental.path().join(path)).unwrap(),
                std::fs::read(fresh.path().join(path)).unwrap()
            );
        }
        for dir in ARTIFACT_DIRS {
            std::fs::create_dir_all(fresh.path().join(dir)).unwrap();
        }
        let fresh_cap = bound_capability(fresh.path().canonicalize().unwrap());
        // Stage 8 requires the equivalence to be *measured*: both the
        // delta pass and the fresh build report their wall time and their
        // commit counters, and the resulting row sets must coincide.
        let t_delta = std::time::Instant::now();
        let (updated, delta_outcome) =
            maintain_index(&incremental_cap, CaptureLimits::default(), deadline())
                .await
                .unwrap();
        let delta_elapsed = t_delta.elapsed();
        let t_fresh = std::time::Instant::now();
        let (rebuilt, fresh_outcome) =
            maintain_index(&fresh_cap, CaptureLimits::default(), deadline())
                .await
                .unwrap();
        let fresh_elapsed = t_fresh.elapsed();
        #[cfg(feature = "semantic-search")]
        if let Some((profile, embedder, _)) = &mut real_model {
            publish_real_vectors(&incremental_cap, profile, embedder).await;
            publish_real_vectors(&fresh_cap, profile, embedder).await;
            for role in ["artifacts", "sections"] {
                let actual = pinned_vectors(incremental_cap.index_root(), role).await;
                let expected = pinned_vectors(fresh_cap.index_root(), role).await;
                assert!(!actual.is_empty(), "{role} must contain real vectors");
                assert_eq!(
                    actual.keys().collect::<Vec<_>>(),
                    expected.keys().collect::<Vec<_>>()
                );
                for (key, vector) in &actual {
                    let reference = &expected[key];
                    assert_eq!(vector.len(), reference.len());
                    for (a, b) in vector.iter().zip(reference) {
                        assert!((a - b).abs() <= 1e-6, "{role} {key}: {a} != {b}");
                    }
                }
            }
        }
        let rows_of = |outcome: &ReconcileOutcome| -> u64 {
            outcome.commits.iter().map(|c| c.rows_affected).sum()
        };
        eprintln!(
            "equivalence measurement: delta pass {delta_elapsed:?} ({} commits, {} rows) vs fresh build {fresh_elapsed:?} ({} commits, {} rows)",
            delta_outcome.commits.len(),
            rows_of(&delta_outcome),
            fresh_outcome.commits.len(),
            rows_of(&fresh_outcome),
        );
        // On a two-doc fixture a delta pass can legitimately touch as
        // many rows as a fresh build — deletes and merges are counted on
        // both sides. The assertion that carries the spec's weight is
        // below: identical resulting key/path/digest sets. The counters
        // above exist so a regression that makes "incremental" mean
        // "rewrite everything" shows up in the numbers, not the verdict.
        assert!(
            !delta_outcome.commits.is_empty(),
            "a changed corpus produced no delta commits"
        );
        let page = |rows: Vec<IndexedDocument>| {
            rows.into_iter()
                .map(|row| {
                    (
                        row.canonical_key,
                        row.display_id,
                        row.relative_path,
                        row.source_digest,
                        row.semantic_state,
                    )
                })
                .collect::<std::collections::BTreeSet<_>>()
        };
        let delta_rows = list_pinned_documents(incremental_cap.index_root(), 0, 100)
            .await
            .unwrap()
            .documents;
        let fresh_rows = list_pinned_documents(fresh_cap.index_root(), 0, 100)
            .await
            .unwrap()
            .documents;
        let delta_rows = page(delta_rows);
        let fresh_rows = page(fresh_rows);
        assert_eq!(delta_rows, fresh_rows);
        assert_eq!(delta_rows.len(), 2);
        assert!(delta_rows.iter().any(|(key, display, path, digest, _)| {
            key == "PRD-001"
                && display.as_deref() == Some("PRD-001")
                && path == "prds/PRD-001-renamed.md"
                && !digest.is_empty()
        }));
        assert!(delta_rows.iter().any(|(key, display, path, digest, _)| {
            key == "SPEC-002"
                && display.as_deref() == Some("SPEC-002")
                && path == "specs/SPEC-002-new.md"
                && !digest.is_empty()
        }));
        for (_, _, path, digest, _) in &delta_rows {
            let bytes = std::fs::read(incremental.path().join(path)).unwrap();
            assert_eq!(
                *digest,
                crate::artifact::identity_repair::sha256_hex(&bytes)
            );
            assert_eq!(bytes, std::fs::read(fresh.path().join(path)).unwrap());
        }
        drop(incremental_cap);
        let reopened = bound_capability(incremental.path().canonicalize().unwrap());
        let mut delta_graph = list_pinned_graph(reopened.index_root()).await.unwrap();
        let mut fresh_graph = list_pinned_graph(fresh_cap.index_root()).await.unwrap();
        let delta_projection = projected_artifacts(reopened.index_root()).await;
        let captured_delta =
            open_rooted_canonical_read(reopened.workspace(), CaptureLimits::default())
                .await
                .unwrap();
        let captured_fresh =
            open_rooted_canonical_read(fresh_cap.workspace(), CaptureLimits::default())
                .await
                .unwrap();
        let canonical = |basis: &super::super::read_selection::SelectedSourceBasis| {
            basis
                .census()
                .artifacts()
                .iter()
                .map(|artifact| {
                    (
                        artifact.canonical_key.clone(),
                        artifact.display_id.clone(),
                        artifact.title.clone(),
                        artifact.body.to_string(),
                        artifact.depth.clone(),
                        artifact.author.clone(),
                        artifact.tags.clone(),
                        artifact.source_digest.clone(),
                        artifact.raw_bytes.to_vec(),
                    )
                })
                .collect::<std::collections::BTreeSet<_>>()
        };
        let canonical_delta = canonical(&captured_delta);
        let canonical_fresh = canonical(&captured_fresh);
        assert_eq!(canonical_delta, canonical_fresh);
        assert_eq!(canonical_delta.len(), 2);
        let captured_prd = captured_delta
            .census()
            .artifacts()
            .iter()
            .find(|artifact| artifact.canonical_key == "PRD-001")
            .unwrap();
        assert_eq!(captured_prd.tags, vec!["security"]);
        assert_eq!(captured_prd.depth.as_deref(), Some("deep"));
        assert_eq!(captured_prd.author.as_deref(), Some("Eli Rum"));
        let fresh_projection = projected_artifacts(fresh_cap.index_root()).await;
        #[cfg(feature = "semantic-search")]
        if let Some((profile, _, tokenizer)) = &real_model {
            let budgets =
                crate::embed::tokenizer::TokenBudgets::resolve(tokenizer.layout()).unwrap();
            let mut expected_sections = std::collections::BTreeMap::new();
            for artifact in captured_delta.census().artifacts() {
                let expected_input = super::super::jobs::embedding_input_digest(
                    &artifact.title,
                    &artifact.body,
                    profile.body_prefix_chars,
                );
                for rows in [&delta_projection, &fresh_projection] {
                    let row = &rows[&artifact.canonical_key];
                    assert_eq!(row["input_digest"], expected_input);
                    assert_eq!(row["profile_id"], profile.profile_id());
                    assert_eq!(row["semantic_state"], "ready");
                }
                let parsed = artifact
                    .as_ref()
                    .clone()
                    .into_configured(profile.body_prefix_chars);
                for section in
                    super::super::capture::sections_for(&parsed, tokenizer, &budgets).unwrap()
                {
                    assert!(
                        expected_sections
                            .insert(section.canonical_key.clone(), section)
                            .is_none()
                    );
                }
            }
            assert!(!expected_sections.is_empty());
            let delta_sections = pinned_sections(reopened.index_root()).await;
            let fresh_sections = pinned_sections(fresh_cap.index_root()).await;
            assert!(!delta_sections.is_empty());
            assert_eq!(delta_sections, fresh_sections);
            let delta_descriptor = storage::read_current(reopened.index_root())
                .unwrap()
                .unwrap();
            let delta_manifest =
                storage::read_manifest(reopened.index_root(), &delta_descriptor).unwrap();
            let fresh_descriptor = storage::read_current(fresh_cap.index_root())
                .unwrap()
                .unwrap();
            let fresh_manifest =
                storage::read_manifest(fresh_cap.index_root(), &fresh_descriptor).unwrap();
            assert!(!delta_manifest.section_bindings.is_empty());
            assert_eq!(
                delta_manifest.section_bindings,
                fresh_manifest.section_bindings
            );
            assert_eq!(delta_sections.len(), expected_sections.len());
            for (key, (parent, start, end, content, input, profile_id)) in &delta_sections {
                let artifact = captured_delta
                    .census()
                    .artifacts()
                    .iter()
                    .find(|artifact| &artifact.canonical_key == parent)
                    .unwrap();
                let expected_section = expected_sections
                    .get(key)
                    .expect("published section must be in canonical layout");
                assert_eq!(expected_section.parent_key, *parent);
                assert_eq!(expected_section.byte_start, *start);
                assert_eq!(expected_section.byte_end, *end);
                assert_eq!(expected_section.content.as_bytes(), content.as_bytes());
                let expected_input = super::super::jobs::section_input_digest(
                    tokenizer,
                    &budgets,
                    &artifact.title,
                    expected_section.heading.as_deref(),
                    &artifact.body[*start..*end],
                )
                .unwrap();
                assert_eq!(*input, expected_input);
                assert_eq!(
                    artifact.body.as_bytes().get(*start..*end).unwrap(),
                    content.as_bytes(),
                    "{key}"
                );
                assert!(!input.is_empty());
                assert_eq!(profile_id, &profile.profile_id());
                let binding = delta_manifest
                    .section_bindings
                    .iter()
                    .find(|binding| &binding.section_key == key)
                    .unwrap();
                assert_eq!(binding.byte_start, *start);
                assert_eq!(binding.byte_end, *end);
                assert_eq!(&binding.section_input_digest, input);
                assert_eq!(
                    binding.layout_fingerprint,
                    profile.section_layout_fingerprint
                );
            }
        }
        assert_eq!(delta_projection, fresh_projection);
        let prd = &delta_projection["PRD-001"];
        assert_eq!(prd["id"], "PRD-001");
        assert_eq!(prd["title"], "Auth revised");
        assert_eq!(prd["depth"], "deep");
        assert_eq!(prd["author"], "Eli Rum");
        assert_eq!(prd["tags"], serde_json::json!(["security"]));
        assert!(prd["body"].as_str().unwrap().contains("Changed."));
        assert!(!prd["input_digest"].as_str().unwrap().is_empty());
        let spec = &delta_projection["SPEC-002"];
        assert_eq!(spec["title"], "New");
        assert!(spec["body"].as_str().unwrap().contains("New document."));
        delta_graph.nodes.sort_unstable();
        fresh_graph.nodes.sort_unstable();
        delta_graph.edges.sort_unstable();
        fresh_graph.edges.sort_unstable();
        assert_eq!(delta_graph.nodes, fresh_graph.nodes);
        assert_eq!(delta_graph.edges, fresh_graph.edges);
        assert_eq!(delta_graph.edges.len(), 2);
        assert!(delta_graph.edges.contains(&(
            "PRD-001".into(),
            "SPEC-002".into(),
            "based_on".into()
        )));
        assert!(delta_graph.edges.contains(&(
            "PRD-001".into(),
            qualified.clone(),
            "informs".into()
        )));
        assert!(!delta_graph.edges.contains(&(
            "PRD-001".into(),
            qualified.clone(),
            "refines".into()
        )));
        for root in [reopened.workspace(), fresh_cap.workspace()] {
            let local_spec = super::super::federation::SourceSpec::new(root.to_path_buf());
            let local_id = super::super::federation::spec_source_id(&local_spec).unwrap();
            let graph = super::super::graph::graph_live(
                &[local_spec, external_spec.clone()],
                super::super::graph::GraphBounds::default(),
                super::super::federation::QueryMode::Strict,
            )
            .await
            .unwrap();
            let edge = graph
                .edges
                .iter()
                .find(|edge| {
                    edge.source_id == local_id
                        && edge.from == "PRD-001"
                        && edge.target == qualified
                        && edge.relation == "informs"
                })
                .unwrap();
            assert_eq!(edge.resolved.as_deref(), Some("ADR-900"));
            assert_eq!(
                edge.resolved_source_id.as_deref(),
                Some(external_id.as_str())
            );
            assert!(!graph.edges.iter().any(|edge| edge.source_id == local_id
                && edge.from == "PRD-001"
                && edge.target == qualified
                && edge.relation == "refines"));
        }
        assert_eq!(updated.manifest.coverage, rebuilt.manifest.coverage);
    }

    #[tokio::test]
    async fn lexical_shortlist_includes_derived_keys_and_falls_back_when_stale() {
        resume_admission();
        let tmp = linked_workspace();
        std::fs::write(
            tmp.path().join("specs/SPEC-003-filenameonly.md"),
            "---\nkind: spec\nstatus: draft\ntitle: Unrelated\n---\n\nNothing about its name.\n",
        )
        .unwrap();
        let capability = bound_capability(tmp.path().canonicalize().unwrap());
        maintain_index(
            &capability,
            CaptureLimits::default(),
            std::time::Instant::now() + std::time::Duration::from_secs(120),
        )
        .await
        .unwrap();
        let result = search_pinned_lexical(capability.index_root(), "filenameonly", 10, &NO_FILTER)
            .await
            .unwrap();
        assert!(result.via_trigram);
        assert_eq!(result.hits.len(), 1);
        assert_eq!(result.hits[0].canonical_key, "SPEC-003-filenameonly");

        std::fs::write(
            tmp.path().join("tgrep/generation.json"),
            r#"{"generation_id":"stale","source_set_digest":"stale","built_at":"now"}"#,
        )
        .unwrap();
        let fallback =
            search_pinned_lexical(capability.index_root(), "filenameonly", 10, &NO_FILTER)
                .await
                .unwrap();
        assert!(!fallback.via_trigram);
        assert_eq!(fallback.hits[0].canonical_key, "SPEC-003-filenameonly");
    }

    /// F11 (issue #538), pipeline level: changing ONE document rebuilds the
    /// index incrementally, and the pinned search serves the new revision
    /// with no `embed` call anywhere in the test.
    ///
    /// What each assertion proves, against a real temp workspace and the real
    /// publisher:
    ///
    /// * a pass with one edited file publishes a **new generation**, and only
    ///   **one** source entry moved — the other two keep their exact
    ///   published `source_digest`, so nothing about them was re-derived
    ///   (an incremental plan, not a full re-scan);
    /// * the pinned lexical search answers at the **new** generation and
    ///   finds the new revision while the old one is gone — the edit is
    ///   served the moment `maintain_index` returns, no manual step between;
    /// * a third pass with nothing changed publishes **nothing**: the same
    ///   generation comes back, `commits` is empty and no verification ran —
    ///   an unchanged index is not rebuilt at all.
    #[tokio::test]
    async fn one_document_change_publishes_a_new_generation_and_search_serves_the_new_revision() {
        let tmp = workspace();
        let root = tmp.path().canonicalize().unwrap();
        let capability = bound_capability(root.clone());
        let deadline = || std::time::Instant::now() + std::time::Duration::from_secs(120);

        // The `workspace()` fixture pre-seeds `prds/PRD-001-auth.md`. This
        // test owns its corpus (three documents), so the seeded one is
        // removed before the first capture — otherwise it would be a fourth
        // source entry and the "one moved / two untouched" story would not
        // be exact.
        std::fs::remove_file(root.join("prds/PRD-001-auth.md")).unwrap();

        let alpha = "---\nid: PRD-101\nkind: prd\nstatus: active\ntitle: Alpha\n---\n\nalpha-unique-token-aaa body.\n";
        let beta_v1 = "---\nid: PRD-102\nkind: prd\nstatus: active\ntitle: Beta\n---\n\nbeta-old-unique-token body.\n";
        let gamma = "---\nid: PRD-103\nkind: prd\nstatus: active\ntitle: Gamma\n---\n\ngamma-unique-token-ccc body.\n";
        std::fs::write(root.join("prds/PRD-101-alpha.md"), alpha).unwrap();
        std::fs::write(root.join("prds/PRD-102-beta.md"), beta_v1).unwrap();
        std::fs::write(root.join("prds/PRD-103-gamma.md"), gamma).unwrap();

        let (first, first_outcome) =
            maintain_index(&capability, CaptureLimits::default(), deadline())
                .await
                .unwrap();
        let first_generation = first_outcome.generation_id.clone();
        assert_eq!(first.manifest.source_entries.len(), 3);

        let digest_of = |manifest: &GenerationManifest, rel: &str| -> String {
            manifest
                .source_entries
                .iter()
                .find(|entry| entry.relative_path == rel)
                .unwrap_or_else(|| panic!("no source entry for {rel:?}"))
                .source_digest
                .clone()
        };

        let alpha_v1_digest = digest_of(&first.manifest, "prds/PRD-101-alpha.md");
        let beta_v1_digest = digest_of(&first.manifest, "prds/PRD-102-beta.md");
        let gamma_v1_digest = digest_of(&first.manifest, "prds/PRD-103-gamma.md");
        assert_ne!(alpha_v1_digest, beta_v1_digest);
        assert_ne!(beta_v1_digest, gamma_v1_digest);

        // Pass one serves the old revision and cannot serve the new one.
        let old_hits = search_pinned_lexical(
            capability.index_root(),
            "beta-old-unique-token",
            10,
            &NO_FILTER,
        )
        .await
        .unwrap();
        assert!(old_hits.hits.iter().any(|h| h.canonical_key == "PRD-102"));
        let absent = search_pinned_lexical(
            capability.index_root(),
            "beta-new-unique-token",
            10,
            &NO_FILTER,
        )
        .await
        .unwrap();
        assert!(
            !absent.hits.iter().any(|h| h.canonical_key == "PRD-102"),
            "the new revision must not be servable before it exists"
        );

        // Edit ONE document.
        let beta_v2 = "---\nid: PRD-102\nkind: prd\nstatus: active\ntitle: Beta\n---\n\nbeta-new-unique-token body.\n";
        assert_eq!(beta_v1.len(), beta_v2.len());
        let beta_path = root.join("prds/PRD-102-beta.md");
        let original_mtime = std::fs::metadata(&beta_path).unwrap().modified().unwrap();
        std::fs::write(root.join("prds/PRD-102-beta.md"), beta_v2).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&beta_path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(original_mtime))
            .unwrap();
        assert_eq!(
            std::fs::metadata(&beta_path).unwrap().modified().unwrap(),
            original_mtime
        );

        let (second, second_outcome) =
            maintain_index(&capability, CaptureLimits::default(), deadline())
                .await
                .unwrap();

        // A new generation was published, pinned at later table versions.
        assert_ne!(second_outcome.generation_id, first_generation);
        assert_ne!(
            second.descriptor.generation_id,
            first.descriptor.generation_id
        );
        assert_ne!(
            second.manifest.table_versions.artifacts,
            first.manifest.table_versions.artifacts
        );

        // The edited row moved...
        assert_ne!(
            digest_of(&second.manifest, "prds/PRD-102-beta.md"),
            beta_v1_digest
        );
        // ...and the two untouched rows kept their EXACT published digests:
        // the incremental pass re-derived nothing about them.
        assert_eq!(
            digest_of(&second.manifest, "prds/PRD-101-alpha.md"),
            alpha_v1_digest
        );
        assert_eq!(
            digest_of(&second.manifest, "prds/PRD-103-gamma.md"),
            gamma_v1_digest
        );
        let moved = second
            .manifest
            .source_entries
            .iter()
            .filter(|entry| {
                digest_of(&second.manifest, &entry.relative_path)
                    != digest_of(&first.manifest, &entry.relative_path)
            })
            .count();
        assert_eq!(moved, 1, "exactly one source moved across the generation");

        // The pinned search answers at the just-published generation and
        // serves the new revision — no `embed`, no manual step in between.
        let new_hits = search_pinned_lexical(
            capability.index_root(),
            "beta-new-unique-token",
            10,
            &NO_FILTER,
        )
        .await
        .unwrap();
        assert_eq!(
            new_hits.generation_id, second_outcome.generation_id,
            "the answer must come from the generation that was just published"
        );
        let hit = new_hits
            .hits
            .iter()
            .find(|h| h.canonical_key == "PRD-102")
            .expect("the new revision must be findable in the pinned index");
        assert_eq!(hit.title, "Beta");
        let gone = search_pinned_lexical(
            capability.index_root(),
            "beta-old-unique-token",
            10,
            &NO_FILTER,
        )
        .await
        .unwrap();
        assert!(
            !gone.hits.iter().any(|h| h.canonical_key == "PRD-102"),
            "the old revision must be gone from the served generation"
        );
        let gamma_hits = search_pinned_lexical(
            capability.index_root(),
            "gamma-unique-token-ccc",
            10,
            &NO_FILTER,
        )
        .await
        .unwrap();
        assert!(gamma_hits.hits.iter().any(|h| h.canonical_key == "PRD-103"));

        // A pass with nothing changed publishes NOTHING: the same generation
        // comes back, no commit staged anything, no verification ran. An
        // unchanged index is not rebuilt at all.
        let (third, third_outcome) =
            maintain_index(&capability, CaptureLimits::default(), deadline())
                .await
                .unwrap();
        assert_eq!(third_outcome.generation_id, second_outcome.generation_id);
        assert_eq!(third.manifest.generation_id, second.manifest.generation_id);
        assert!(
            third_outcome.commits.is_empty(),
            "a no-op pass must stage nothing"
        );
        assert!(
            third_outcome.verification.is_none(),
            "a pass that staged nothing needs no verification"
        );
    }
}
