//! The blocking inference worker: one native call at a time, in this process.
//!
//! # Why a `std::thread` and not `tokio::spawn_blocking`
//!
//! The engine call is **blocking and native**. `spawn_blocking` holds a slot in
//! the blocking pool that the runtime cannot reclaim until the call returns, so
//! a hung `tract` call prevents process shutdown from completing. A dedicated
//! `std::thread` moves that problem somewhere it can be *decided* rather than
//! inherited — but a dedicated thread is only half an answer, because
//! `JoinHandle::join` blocks for exactly as long as the call does. So this
//! module joins only when joining is bounded, and detaches otherwise:
//! [`InferenceWorker::shutdown`] reports which of the two it did, and a
//! detached thread is provably incapable of writing anything.
//!
//! # What this thread never holds
//!
//! **No guard of any kind.** It does not own the `IndexOwner`, it does not hold
//! a `WorkspaceLock`, and it does not call `prepare_embedding_batch`,
//! `complete_embedding_batch`, `IndexFactory` or `maintain_index`. It produces
//! an [`InferenceResult`] — the job plus its vector — on a bounded channel, and
//! the facade writes it afterwards, outside this module. An inference that ran
//! under the owner guard would hold an OS-wide exclusive lock for the length of
//! a native call.
//!
//! # Why the permit is structural
//!
//! The worker handles **one job at a time**, and the thread *is* the permit: a
//! second job cannot begin until the first `embed` returns, because the code
//! that would start it is the code that has not been reached yet.
//!
//! A soft deadline that released the permit would allow a second inference to
//! start while the first is still running, and "one worker" would become a
//! comment rather than a property. So **no timer in this module cancels a
//! call**. [`INFERENCE_SOFT_DEADLINE_MS`] bounds how long a *caller* waits for
//! a result; it never bounds the work. A caller that stops waiting **abandons
//! the batch** ([`InferenceWorker::begin_batch`]): the vector that arrives
//! afterwards is expired and is discarded, and the job stays durably pending
//! for the next pass.
//!
//! # Two things that are bounded here, and how
//!
//! **Channels.** [`InferenceWorker::submit`] writes to a `sync_channel` with
//! [`READY_QUEUE_CAPACITY`] slots and never blocks: a full queue yields
//! [`SubmitOutcome::QueueFull`], which is not a loss because the durable pending
//! set in the manifest still names the job. Finished vectors travel on a
//! bounded channel too, and the worker `try_send`s rather than blocking — a
//! worker that blocked handing back a vector nobody had asked for any more
//! would be a second way to hang.
//!
//! **Native calls.** At most one is in flight in the whole process, held by the
//! `NATIVE_CALL_PERMIT` below. That is stronger than "one per worker": a worker
//! detached by [`InferenceWorker::shutdown`] may still be inside its call while
//! a fresh worker is constructed, and the permit is what stops those two from
//! overlapping. A worker that cannot take the permit **waits**, and stops
//! waiting the moment admission is closed — so waiting is never a third way to
//! hang.
//!
//! # What is in this module
//!
//! Three layers, in increasing order of how much they do:
//!
//! * [`InferenceWorker`] — the blocking thread and nothing else.
//! * [`ReadyQueue`] — the bounded, coalescing work list, and [`mark_dirty`]’s
//!   registry behind it: who is allowed to signal a live runtime.
//! * [`MaintenanceSupervisor`] — the registered runtime itself: one per
//!   physical index, taking its own passes, recovering the durable pending set
//!   after a restart, and holding the flag that keeps one drain running at a
//!   time.
//!
//! A watcher registers a supervisor and calls [`MaintenanceSupervisor::capture_pass`]
//! on its own tick. Nothing in this module starts a thread on its own.

use super::{ConstellationError, DiagnosticCode};

pub(crate) const SEMANTIC_STATE_PARENT: &str = ".forgeplan-semantic";

/// Locate the same user-home parent for setup and grant lookup without writes.
pub fn semantic_user_home() -> Result<std::path::PathBuf, ConstellationError> {
    let home = dirs::home_dir().ok_or_else(|| ConstellationError::SourceUnavailable {
        detail: "cannot locate the user home for semantic authorization".into(),
    })?;
    physical_semantic_home(&home).map_err(|error| ConstellationError::SourceUnavailable {
        detail: format!("cannot resolve the user home for semantic authorization: {error}"),
    })
}

fn physical_semantic_home(home: &std::path::Path) -> std::io::Result<std::path::PathBuf> {
    use std::path::Component;

    if !home.is_absolute() || home.components().any(|part| part == Component::ParentDir) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "semantic user home must be absolute and cannot contain parent components",
        ));
    }
    let (parent, name) = home.parent().zip(home.file_name()).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "semantic user home has no directory name",
        )
    })?;
    // Resolve system aliases such as macOS /var, not the home entry itself.
    // The held-directory opener rejects links at the home and below it.
    Ok(parent.canonicalize()?.join(name))
}

fn open_semantic_state(
    user_home: &std::path::Path,
    workspace: &std::path::Path,
    create: bool,
    budget: &mut super::capture::CaptureBudget,
) -> Result<Option<super::source_root::WriteDir>, ConstellationError> {
    let error = |detail| ConstellationError::Io { detail };
    let checkout = workspace
        .parent()
        .ok_or_else(|| error("workspace has no checkout parent".into()))?;
    budget.snapshot_source().check_read_admission()?;
    let home = physical_semantic_home(user_home)
        .map_err(|e| error(format!("cannot resolve semantic user home: {e}")))?;
    let physical_checkout = checkout
        .canonicalize()
        .map_err(|e| error(format!("cannot resolve semantic workspace checkout: {e}")))?;
    if user_home.join(SEMANTIC_STATE_PARENT).starts_with(checkout)
        || home
            .join(SEMANTIC_STATE_PARENT)
            .starts_with(physical_checkout)
    {
        return Err(error(
            "semantic user state must be outside the checkout".into(),
        ));
    }
    let parent = super::source_root::open_authority_dir(&home, budget)?;
    parent
        .verify_trusted_user_parent()
        .map_err(|e| error(format!("untrusted user state parent: {e}")))?;
    if create {
        parent
            .ensure_durable_namespace()
            .map_err(|e| error(format!("user state durability unavailable: {e}")))?;
    }
    super::authority::open_private_child(&parent, SEMANTIC_STATE_PARENT, create)
        .map_err(|e| error(e.to_string()))
}

/// Explicit setup creates private local consent outside the checkout. Merely
/// reading workspace configuration never calls this function.
pub async fn setup_semantic_authority(
    workspace: &std::path::Path,
    trusted_user_parent: &std::path::Path,
    deadline: std::time::Instant,
) -> Result<super::authority::AuthorizedWorkspace, ConstellationError> {
    use super::authority;
    use super::capture::{
        CaptureBudget, CaptureLimits, CaptureRequest, capture_canonical_census_at_with_budget,
    };
    use super::facade::MaintainCapability;
    use super::source_root::OpenedSourceRoot;

    let mut budget = CaptureBudget::until(deadline);
    let workspace_root = OpenedSourceRoot::open_registered(workspace, &mut budget)?;
    let capture = capture_canonical_census_at_with_budget(
        &CaptureRequest::new(workspace),
        CaptureLimits::default(),
        &mut budget,
        &workspace_root,
    )
    .await?;
    let capability = MaintainCapability::from_opened_root(workspace, workspace_root)?;
    authority::ModelPolicy::from_capture(&capture).map_err(|error| ConstellationError::Io {
        detail: error.to_string(),
    })?;
    let private = open_semantic_state(trusted_user_parent, workspace, true, &mut budget)?
        .ok_or_else(|| ConstellationError::Io {
            detail: "semantic user state disappeared".into(),
        })?;
    authority::setup_grant_at(&private, capability, &capture).map_err(|error| {
        ConstellationError::Io {
            detail: error.to_string(),
        }
    })
}

/// Load existing local consent for a freshly captured workspace without
/// creating user state, a grant, or an index.
pub async fn load_semantic_authority(
    workspace: &std::path::Path,
    trusted_user_parent: &std::path::Path,
    operation: super::authority::Operation,
    deadline: std::time::Instant,
) -> Result<super::authority::AuthorizedWorkspace, ConstellationError> {
    load_optional_semantic_authority(workspace, trusted_user_parent, operation, deadline)
        .await?
        .ok_or_else(|| ConstellationError::SourceUnavailable {
            detail: super::authority::AuthorityError::MissingGrant.to_string(),
        })
}

/// Read an existing grant without creating state. Only a genuinely missing
/// grant returns `None`; corrupt or mismatched grants remain errors.
pub async fn load_optional_semantic_authority(
    workspace: &std::path::Path,
    trusted_user_parent: &std::path::Path,
    operation: super::authority::Operation,
    deadline: std::time::Instant,
) -> Result<Option<super::authority::AuthorizedWorkspace>, ConstellationError> {
    use super::capture::CaptureBudget;
    use super::facade::MaintainCapability;
    use super::source_root::OpenedSourceRoot;
    let root = OpenedSourceRoot::open_registered(workspace, &mut CaptureBudget::until(deadline))?;
    let capability = MaintainCapability::from_opened_root(workspace, root)?;
    load_optional_semantic_authority_for(capability, trusted_user_parent, operation, deadline).await
}

/// Check a grant against the caller's existing physical source binding.
pub async fn load_optional_semantic_authority_for(
    capability: super::facade::MaintainCapability,
    trusted_user_parent: &std::path::Path,
    operation: super::authority::Operation,
    deadline: std::time::Instant,
) -> Result<Option<super::authority::AuthorizedWorkspace>, ConstellationError> {
    use super::capture::{
        CaptureBudget, CaptureLimits, CaptureRequest, capture_canonical_census_at_with_budget,
    };
    let mut budget = CaptureBudget::until(deadline);
    let capture = capture_canonical_census_at_with_budget(
        &CaptureRequest::new(capability.workspace()),
        CaptureLimits::default(),
        &mut budget,
        capability.opened_root()?,
    )
    .await?;
    let Some(private) = open_semantic_state(
        trusted_user_parent,
        capability.workspace(),
        false,
        &mut budget,
    )?
    else {
        return Ok(None);
    };
    match super::authority::load_grant_at(&private, capability, &capture, operation) {
        Ok(authorization) => Ok(Some(authorization)),
        Err(super::authority::AuthorityError::MissingGrant) => Ok(None),
        Err(error) => Err(ConstellationError::Io {
            detail: error.to_string(),
        }),
    }
}

#[derive(Debug)]
pub(crate) enum RepairQuarantine {
    Published {
        descriptor: super::manifest::CurrentDescriptor,
        repair_id: String,
        members: usize,
    },
    Existing(super::manifest::VectorRepairRecord),
}

/// Stage and publish one complete artifact-only quarantine. Computation is
/// intentionally separate and cannot begin until this publication succeeds.
pub(crate) async fn quarantine_vector_repair(
    capability: &super::facade::MaintainCapability,
    deadline: std::time::Instant,
) -> Result<RepairQuarantine, ConstellationError> {
    use super::capture::{
        CaptureBudget, CaptureLimits, CaptureRequest, capture_canonical_census_at_with_budget,
    };
    use super::manifest::BootstrapState;
    use super::publisher::RootedIndexPublisher;
    use super::storage::IndexProtocolState;
    use std::sync::Arc;
    use std::time::Instant;

    let remaining = deadline
        .checked_duration_since(Instant::now())
        .ok_or_else(|| ConstellationError::IndexBusy {
            detail: "vector repair deadline expired before owner acquisition".into(),
        })?;
    let root = capability.opened_root()?;
    let owner = RootedIndexPublisher::acquire(root, capability.workspace(), remaining)?;
    let (descriptor, previous) =
        owner
            .current()?
            .ok_or_else(|| ConstellationError::IndexGenerationUnavailable {
                detail: "vector repair requires an existing published generation".into(),
            })?;
    let marker = match owner.marker()? {
        IndexProtocolState::Active(marker) if marker.state == BootstrapState::Active => marker,
        _ => {
            return Err(ConstellationError::IndexGenerationUnavailable {
                detail: "vector repair requires an active managed index".into(),
            });
        }
    };
    marker.check_identity(&descriptor.checkout_id)?;
    if marker.index_epoch != descriptor.index_epoch {
        return Err(ConstellationError::IndexIdentityMismatch {
            detail: "marker and repair generation epochs differ".into(),
        });
    }
    if let Some(record) = previous.vector_repair_v1.clone() {
        return Ok(RepairQuarantine::Existing(record));
    }
    let previous = Arc::new(previous);
    let request =
        CaptureRequest::new(capability.workspace()).with_published_manifest(previous.clone());
    let mut budget = CaptureBudget::until(deadline);
    let guard = crate::workspace::lock::acquire_rooted_workspace_lock(&owner, deadline)
        .await
        .map_err(|error| ConstellationError::Io {
            detail: format!("cannot lock workspace for vector repair: {error}"),
        })?;
    let tables = owner.open_tables(&guard, &marker).await?;
    tables
        .restore_rooted_heads_with_deadline(&owner, &guard, deadline)
        .await?;
    let capture = capture_canonical_census_at_with_budget(
        &request,
        CaptureLimits::default(),
        &mut budget,
        root,
    )
    .await?;
    drop(guard);
    let rows = tables.observed_vector_rows().await?;
    let repair_id = format!("repair-{:032x}", rand::random::<u128>());
    let (record, jobs, selected) = super::reconciler::plan_canonical_vector_repair(
        &capture,
        &previous,
        &descriptor,
        &rows,
        &repair_id,
    )?;
    for batch in selected.chunks(256) {
        if Instant::now() >= deadline {
            return Err(ConstellationError::IndexBusy {
                detail: "vector repair deadline expired before quarantine commit".into(),
            });
        }
        let guard = crate::workspace::lock::acquire_rooted_workspace_lock(&owner, deadline)
            .await
            .map_err(|error| ConstellationError::Io {
                detail: format!("cannot lock workspace for quarantine: {error}"),
            })?;
        tables.quarantine_vector_rows(batch).await?;
        drop(guard);
    }
    super::reconciler::verify_vector_quarantine(
        &rows,
        &tables.observed_vector_rows().await?,
        &selected,
    )?;
    let guard = crate::workspace::lock::acquire_rooted_workspace_lock(&owner, deadline)
        .await
        .map_err(|error| ConstellationError::Io {
            detail: format!("cannot lock workspace for repair publication: {error}"),
        })?;
    let recheck = capture_canonical_census_at_with_budget(
        &request,
        CaptureLimits::default(),
        &mut budget,
        root,
    )
    .await?;
    let (rechecked_record, rechecked_jobs, _) = super::reconciler::plan_canonical_vector_repair(
        &recheck,
        &previous,
        &descriptor,
        &rows,
        &repair_id,
    )?;
    if rechecked_record != record
        || rechecked_jobs != jobs
        || recheck.config_bytes() != capture.config_bytes()
        || recheck.source_set_digest() != capture.source_set_digest()
        || owner.current()?.as_ref().map(|(current, _)| current) != Some(&descriptor)
    {
        return Err(ConstellationError::SourceUnavailable {
            detail: "vector repair baseline changed before publication".into(),
        });
    }
    let mut next = (*previous).clone();
    next.generation_id = format!(
        "{}-{repair_id}",
        super::publisher::generation_id_for(capture.evaluated_at())
    );
    if !selected.is_empty() {
        next.table_versions.artifacts = tables.artifacts_version().await?;
    }
    next.pending_jobs = jobs;
    let members = record.members.len();
    let repair_id = record.repair_id.clone();
    next.vector_repair_v1 = Some(record);
    if Instant::now() >= deadline {
        return Err(ConstellationError::IndexBusy {
            detail: "vector repair deadline expired before publication".into(),
        });
    }
    let descriptor = owner.publish(&guard, &next, descriptor.profile_id.as_deref())?;
    Ok(RepairQuarantine::Published {
        descriptor,
        repair_id,
        members,
    })
}

#[cfg(feature = "semantic-search")]
pub(crate) struct RepairPrepared {
    pub state: super::manifest::VectorRepairState,
    pub batch: super::jobs::PreparedEmbeddingBatch,
    pub deferred: Vec<(String, String)>,
    pub unbound: Vec<String>,
    pub remaining_due: usize,
}

#[cfg(feature = "semantic-search")]
struct HeldRepairGeneration<'a> {
    descriptor: &'a super::manifest::CurrentDescriptor,
    previous: &'a std::sync::Arc<super::manifest::GenerationManifest>,
    capture: &'a super::capture::CapturedSourceView,
}

/// Bind previously judgeable, profile-less cohort members without reminting
/// any existing repair token or changing a served profile.
#[cfg(feature = "semantic-search")]
async fn bind_unbound_repair_members(
    owner: &super::publisher::RootedIndexPublisher,
    guard: &crate::workspace::lock::RootedIndexWorkspaceLock<'_>,
    capability: &super::facade::MaintainCapability,
    generation: HeldRepairGeneration<'_>,
    profile_id: &str,
    deadline: std::time::Instant,
) -> Result<
    Option<(
        super::manifest::CurrentDescriptor,
        super::manifest::GenerationManifest,
    )>,
    ConstellationError,
> {
    use super::capture::{
        CaptureBudget, CaptureLimits, CaptureRequest, FilesystemSupport,
        capture_source_at_with_budget,
    };
    use super::manifest::{VectorRepairMemberState, VectorRepairState};
    let HeldRepairGeneration {
        descriptor,
        previous,
        capture,
    } = generation;
    let repair = previous.vector_repair_v1.as_ref().ok_or_else(|| {
        ConstellationError::IndexGenerationUnavailable {
            detail: "repair record is missing".into(),
        }
    })?;
    if repair.state == VectorRepairState::Completed
        || !repair.members.values().any(|member| {
            matches!(
                member.state,
                VectorRepairMemberState::Pending | VectorRepairMemberState::Unresolved
            ) && member.job_token.is_none()
        })
    {
        return Ok(None);
    }
    let marker = owner.marker()?.marker().cloned().ok_or_else(|| {
        ConstellationError::IndexGenerationUnavailable {
            detail: "repair marker is missing".into(),
        }
    })?;
    marker.check_identity(&descriptor.checkout_id)?;
    if marker.state != super::manifest::BootstrapState::Active
        || marker.index_epoch != descriptor.index_epoch
    {
        return Err(ConstellationError::IndexIdentityMismatch {
            detail: "repair marker and CURRENT differ".into(),
        });
    }
    let tables = owner.open_tables(guard, &marker).await?;
    tables
        .restore_rooted_heads_with_deadline(owner, guard, deadline)
        .await?;
    let observed = tables.observed_vector_rows().await?;
    let rows: std::collections::BTreeMap<_, _> =
        observed.iter().map(|row| (row.key.as_str(), row)).collect();
    if rows.len() != observed.len() {
        return Err(ConstellationError::IndexGenerationUnavailable {
            detail: "duplicate physical artifact key during repair binding".into(),
        });
    }
    let mut next = (**previous).clone();
    let repair_id = repair.repair_id.clone();
    let mut bound_keys = std::collections::BTreeSet::new();
    let members = next
        .vector_repair_v1
        .as_mut()
        .expect("repair already checked");
    for (key, member) in &mut members.members {
        if !matches!(
            member.state,
            VectorRepairMemberState::Pending | VectorRepairMemberState::Unresolved
        ) || member.job_token.is_some()
            || member
                .observed
                .profile_id
                .as_deref()
                .is_some_and(|old| old != profile_id)
        {
            continue;
        }
        if std::time::Instant::now() >= deadline {
            return Err(ConstellationError::IndexBusy {
                detail: "deadline expired while binding repair jobs".into(),
            });
        }
        let row = rows
            .get(key.as_str())
            .ok_or_else(|| ConstellationError::SourceUnavailable {
                detail: format!("repair row {key} is absent"),
            })?;
        let mut expected = member.observed.clone();
        expected.semantic_state = Some("pending".into());
        if row.binding != expected {
            return Err(ConstellationError::SourceUnavailable {
                detail: format!("repair row {key} changed after quarantine"),
            });
        }
        let entry = capture
            .entries
            .iter()
            .find(|entry| entry.canonical_key == *key)
            .ok_or_else(|| ConstellationError::SourceUnavailable {
                detail: format!("repair source {key} is absent"),
            })?;
        if expected.index_epoch != Some(entry.index_epoch)
            || expected.checkout_id.as_deref() != Some(entry.checkout_id.as_str())
            || expected.incarnation != Some(entry.incarnation)
            || expected.row_revision != Some(entry.row_revision)
            || expected.source_digest.as_deref() != Some(entry.source_digest.as_str())
            || expected.input_digest.as_deref() != entry.input_digest.as_deref()
        {
            continue;
        }
        let Ok(binding) = super::publisher::binding_for(entry, profile_id) else {
            continue;
        };
        let Some(artifact) = capture.artifact(key) else {
            continue;
        };
        if super::jobs::embedding_input_digest(
            &artifact.title,
            &artifact.body,
            capture.body_prefix_chars,
        ) != binding.input_digest
        {
            continue;
        }
        let job = super::jobs::EmbeddingJob::for_binding(&binding, &repair_id)?;
        if expected.profile_id.is_none() {
            let updated = tables.bind_repair_artifact(row, profile_id).await?;
            if updated.rows_updated != 1 {
                return Err(ConstellationError::SourceUnavailable {
                    detail: format!("repair row {key} changed while binding"),
                });
            }
        }
        member.state = VectorRepairMemberState::Pending;
        member.job_token = Some(job.captured_input_ref.clone());
        next.pending_jobs
            .entry(key.clone())
            .or_default()
            .inputs
            .insert(key.clone(), job);
        bound_keys.insert(key.clone());
    }
    if bound_keys.is_empty() {
        return Ok(None);
    }
    let after = tables.observed_vector_rows().await?;
    if after.len() != observed.len() {
        return Err(ConstellationError::IndexGenerationUnavailable {
            detail: "physical repair census changed while binding".into(),
        });
    }
    let mut seen = std::collections::BTreeSet::new();
    for row in &after {
        let original = rows.get(row.key.as_str()).ok_or_else(|| {
            ConstellationError::IndexGenerationUnavailable {
                detail: "new physical artifact during repair binding".into(),
            }
        })?;
        let mut expected = original.binding.clone();
        if bound_keys.contains(&row.key) {
            expected.profile_id = Some(profile_id.to_owned());
        }
        if !seen.insert(row.key.as_str())
            || row.binding != expected
            || row.has_vector != original.has_vector
        {
            return Err(ConstellationError::IndexGenerationUnavailable {
                detail: "repair binding modified an unexpected artifact".into(),
            });
        }
    }
    let request =
        CaptureRequest::new(capability.workspace()).with_published_manifest(previous.clone());
    let recheck = capture_source_at_with_budget(
        &request,
        CaptureLimits::default(),
        &mut CaptureBudget::until(deadline),
        capability.opened_root()?,
        &descriptor.checkout_id,
        descriptor.index_epoch,
        FilesystemSupport::Supported,
    )
    .await?;
    if !recheck.is_complete()
        || recheck.source_set_digest != capture.source_set_digest
        || recheck.config_digest != capture.config_digest
        || owner.current()?.as_ref().map(|(current, _)| current) != Some(descriptor)
    {
        return Err(ConstellationError::SourceUnavailable {
            detail: "repair source changed while binding jobs".into(),
        });
    }
    next.table_versions.artifacts = tables.artifacts_version().await?;
    next.generation_id = format!(
        "{}-repair-{:032x}",
        super::publisher::generation_id_for(&capture.evaluated_at),
        rand::random::<u128>()
    );
    let current = owner.publish(guard, &next, Some(profile_id))?;
    Ok(Some((current, next)))
}

/// Prepare only jobs already bound to the published repair record.
#[cfg(feature = "semantic-search")]
pub(crate) async fn prepare_repair_batch(
    capability: &super::facade::MaintainCapability,
    resolved: &super::jobs::ResolvedProfile,
    deadline: std::time::Instant,
) -> Result<RepairPrepared, ConstellationError> {
    use super::capture::{
        CaptureBudget, CaptureLimits, CaptureRequest, FilesystemSupport,
        capture_source_at_with_budget,
    };
    use super::publisher::RootedIndexPublisher;
    use std::sync::Arc;
    let remaining = deadline
        .checked_duration_since(std::time::Instant::now())
        .ok_or_else(|| ConstellationError::IndexBusy {
            detail: "repair preparation deadline expired".into(),
        })?;
    let root = capability.opened_root()?;
    let owner = RootedIndexPublisher::acquire(root, capability.workspace(), remaining)?;
    let guard = crate::workspace::lock::acquire_rooted_workspace_lock(&owner, deadline)
        .await
        .map_err(|error| ConstellationError::Io {
            detail: error.to_string(),
        })?;
    let (mut descriptor, manifest) =
        owner
            .current()?
            .ok_or_else(|| ConstellationError::IndexGenerationUnavailable {
                detail: "repair preparation requires a published generation".into(),
            })?;
    let mut manifest = Arc::new(manifest);
    let request =
        CaptureRequest::new(capability.workspace()).with_published_manifest(manifest.clone());
    let capture = capture_source_at_with_budget(
        &request,
        CaptureLimits::default(),
        &mut CaptureBudget::until(deadline),
        root,
        &descriptor.checkout_id,
        descriptor.index_epoch,
        FilesystemSupport::Supported,
    )
    .await?;
    let profile = &resolved.profile;
    if profile.body_prefix_chars != capture.body_prefix_chars
        || profile.section_layout_fingerprint != capture.layout.fingerprint()
    {
        return Err(ConstellationError::IndexGenerationUnavailable {
            detail: "repair profile does not match the captured layout and input prefix".into(),
        });
    }
    if descriptor.profile_id.as_deref() != Some(profile.profile_id().as_str())
        || !capture.is_complete()
        || capture.config_digest != descriptor.config_digest
        || capture.source_set_digest != descriptor.source_set_digest
    {
        return Err(ConstellationError::IndexGenerationUnavailable {
            detail: "repair profile or capture does not match CURRENT".into(),
        });
    }
    if let Some((new_descriptor, new_manifest)) = bind_unbound_repair_members(
        &owner,
        &guard,
        capability,
        HeldRepairGeneration {
            descriptor: &descriptor,
            previous: &manifest,
            capture: &capture,
        },
        &profile.profile_id(),
        deadline,
    )
    .await?
    {
        descriptor = new_descriptor;
        manifest = Arc::new(new_manifest);
    }
    guard
        .validate_for(&owner)
        .map_err(|error| ConstellationError::Io {
            detail: error.to_string(),
        })?;
    let plan = super::reconciler::prepare_repair_inputs(
        &manifest,
        &descriptor,
        &capture,
        &profile.profile_id(),
        chrono::Utc::now(),
    )?;
    Ok(RepairPrepared {
        state: manifest
            .vector_repair_v1
            .as_ref()
            .ok_or_else(|| ConstellationError::IndexGenerationUnavailable {
                detail: "repair record disappeared during preparation".into(),
            })?
            .state,
        batch: super::jobs::PreparedEmbeddingBatch {
            admission_generation: descriptor.generation_id,
            config_digest: capture.config_digest,
            profile: profile.clone(),
            inputs: plan.inputs,
        },
        deferred: plan.deferred,
        unbound: plan.unbound,
        remaining_due: plan.remaining_due,
    })
}

#[cfg(feature = "semantic-search")]
pub(crate) enum RepairAttempt {
    Vector(Vec<f32>),
    Failed,
}

/// Publish one exact cohort result with its durable job transition.
#[cfg(feature = "semantic-search")]
pub(crate) async fn complete_repair_attempt(
    capability: &super::facade::MaintainCapability,
    batch: &super::jobs::PreparedEmbeddingBatch,
    input: &super::jobs::PreparedEmbeddingInput,
    attempt: RepairAttempt,
    deadline: std::time::Instant,
) -> Result<super::manifest::CurrentDescriptor, ConstellationError> {
    use super::capture::{
        CaptureBudget, CaptureLimits, CaptureRequest, FilesystemSupport,
        capture_source_at_with_budget,
    };
    use super::manifest::{VectorRepairMemberState, VectorRepairState};
    use super::publisher::RootedIndexPublisher;
    use std::sync::Arc;
    let stale = || ConstellationError::SourceUnavailable {
        detail: "repair result no longer matches its durable job and source".into(),
    };
    if !batch.inputs.iter().any(|prepared| prepared == input)
        || super::sha256_hex(input.input_text.as_bytes()) != input.job.input_digest
    {
        return Err(stale());
    }
    let remaining = deadline
        .checked_duration_since(std::time::Instant::now())
        .ok_or_else(|| ConstellationError::IndexBusy {
            detail: "repair completion deadline expired".into(),
        })?;
    let root = capability.opened_root()?;
    let owner = RootedIndexPublisher::acquire(root, capability.workspace(), remaining)?;
    let guard = crate::workspace::lock::acquire_rooted_workspace_lock(&owner, deadline)
        .await
        .map_err(|error| ConstellationError::Io {
            detail: error.to_string(),
        })?;
    let (descriptor, previous) = owner.current()?.ok_or_else(stale)?;
    let profile_id = batch.profile.profile_id();
    if descriptor.profile_id.as_deref() != Some(profile_id.as_str())
        || descriptor.config_digest != batch.config_digest
    {
        return Err(stale());
    }
    let repair = previous.vector_repair_v1.as_ref().ok_or_else(stale)?;
    let member = repair
        .members
        .get(&input.job.canonical_key)
        .ok_or_else(stale)?;
    let job = previous
        .pending_jobs
        .get(&input.job.canonical_key)
        .and_then(|group| group.inputs.get(&input.job.canonical_key))
        .ok_or_else(stale)?;
    if repair.state != VectorRepairState::Quarantined
        || member.state != VectorRepairMemberState::Pending
        || member.job_token.as_deref() != Some(input.job.captured_input_ref.as_str())
        || job != &input.job
    {
        return Err(stale());
    }
    let previous = Arc::new(previous);
    let request =
        CaptureRequest::new(capability.workspace()).with_published_manifest(previous.clone());
    let mut budget = CaptureBudget::until(deadline);
    let capture = capture_source_at_with_budget(
        &request,
        CaptureLimits::default(),
        &mut budget,
        root,
        &descriptor.checkout_id,
        descriptor.index_epoch,
        FilesystemSupport::Supported,
    )
    .await?;
    if !capture.is_complete()
        || capture.config_digest != descriptor.config_digest
        || capture.source_set_digest != descriptor.source_set_digest
        || capture.body_prefix_chars != batch.profile.body_prefix_chars
        || capture.layout.fingerprint() != batch.profile.section_layout_fingerprint
    {
        return Err(stale());
    }
    let entry = capture
        .entries
        .iter()
        .find(|entry| entry.canonical_key == input.job.canonical_key)
        .ok_or_else(stale)?;
    let binding = super::publisher::binding_for(entry, &profile_id)?;
    let artifact = capture
        .artifact(&input.job.canonical_key)
        .ok_or_else(stale)?;
    let actual_text = artifact.embedding_input(capture.body_prefix_chars);
    if !input.job.describes(&binding)
        || actual_text != input.input_text.as_ref()
        || super::sha256_hex(actual_text.as_bytes()) != input.job.input_digest
    {
        return Err(stale());
    }
    let marker = owner.marker()?.marker().cloned().ok_or_else(stale)?;
    if marker.state != super::manifest::BootstrapState::Active {
        return Err(stale());
    }
    marker.check_identity(&descriptor.checkout_id)?;
    if marker.index_epoch != descriptor.index_epoch {
        return Err(stale());
    }
    let tables = owner.open_tables(&guard, &marker).await?;
    tables
        .restore_rooted_heads_with_deadline(&owner, &guard, deadline)
        .await?;
    let mut next = (*previous).clone();
    let updated = match attempt {
        RepairAttempt::Vector(vector) => {
            let updated = tables.complete_repair_artifact(&binding, &vector).await?;
            next.retire_repair_job(&input.job)?;
            updated
        }
        RepairAttempt::Failed => {
            let retry_after = super::jobs::retry_after_at(input.job.attempt, chrono::Utc::now());
            let updated = tables.fail_repair_artifact(&binding, &retry_after).await?;
            next.fail_repair_job(&input.job, retry_after)?;
            updated
        }
    };
    if updated.rows_updated != 1 {
        return Err(stale());
    }
    let recheck = capture_source_at_with_budget(
        &request,
        CaptureLimits::default(),
        &mut budget,
        root,
        &descriptor.checkout_id,
        descriptor.index_epoch,
        FilesystemSupport::Supported,
    )
    .await?;
    if !recheck.is_complete()
        || recheck.config_digest != capture.config_digest
        || recheck.source_set_digest != capture.source_set_digest
        || owner.marker()?.marker() != Some(&marker)
    {
        return Err(stale());
    }
    if owner.current()?.as_ref().map(|(current, _)| current) != Some(&descriptor) {
        return Err(stale());
    }
    if std::time::Instant::now() >= deadline {
        return Err(ConstellationError::IndexBusy {
            detail: "repair completion deadline expired before publication".into(),
        });
    }
    next.table_versions.artifacts = updated.version;
    next.generation_id = format!(
        "{}-repair-{:032x}",
        super::publisher::generation_id_for(&capture.evaluated_at),
        rand::random::<u128>()
    );
    owner.publish(&guard, &next, Some(&profile_id))
}

/// Summary of a completed explicit vector-repair cohort.
#[derive(Debug)]
pub struct RepairReport {
    pub repair_id: String,
    pub members: usize,
    pub completed_in_this_run: usize,
}

/// Explicitly quarantine and repair a managed index without downloading a model.
pub async fn repair_vectors(
    capability: &super::facade::MaintainCapability,
    deadline: std::time::Instant,
) -> Result<RepairReport, ConstellationError> {
    use super::manifest::VectorRepairState;
    let (repair_id, members) = match quarantine_vector_repair(capability, deadline).await? {
        RepairQuarantine::Existing(record) if record.state == VectorRepairState::Completed => {
            return Ok(RepairReport {
                repair_id: record.repair_id,
                members: record.members.len(),
                completed_in_this_run: 0,
            });
        }
        RepairQuarantine::Existing(record) => (record.repair_id, record.members.len()),
        RepairQuarantine::Published {
            descriptor,
            repair_id,
            members,
        } => {
            if members == 0 {
                return Ok(RepairReport {
                    repair_id,
                    members,
                    completed_in_this_run: 0,
                });
            }
            // Unresolved members remain quarantined; the cached profile may
            // subsequently prove their previously unknown layout.
            if descriptor.profile_id.is_none() {
                return Err(ConstellationError::ModelUnavailable {
                    detail: format!("repair {repair_id} is quarantined but has no served profile"),
                });
            }
            (repair_id, members)
        }
    };
    #[cfg(not(feature = "semantic-search"))]
    {
        let _ = (capability, deadline, members);
        Err(ConstellationError::ModelUnavailable {
            detail: format!(
                "repair {repair_id} is quarantined; this build has no semantic-search feature"
            ),
        })
    }
    #[cfg(feature = "semantic-search")]
    {
        let completed = drain_repair_cohort(capability, deadline, &DrainControl::never()).await?;
        Ok(RepairReport {
            repair_id,
            members,
            completed_in_this_run: completed,
        })
    }
}

/// Resume only an already-published repair; never admit a fresh quarantine.
#[cfg(feature = "semantic-search")]
pub async fn resume_existing_vector_repair(
    authorization: &super::authority::AuthorizedWorkspace,
    deadline: std::time::Instant,
    control: &DrainControl,
) -> Result<bool, ConstellationError> {
    if control.give_up().is_some() {
        return Err(ConstellationError::IndexBusy {
            detail: "repair recovery interrupted".into(),
        });
    }
    use super::manifest::VectorRepairState;
    use super::publisher::RootedIndexPublisher;
    authorization
        .authorize(super::authority::Operation::CachedMaintenance)
        .map_err(|error| ConstellationError::SourceUnavailable {
            detail: error.to_string(),
        })?;
    let remaining = deadline
        .checked_duration_since(std::time::Instant::now())
        .ok_or_else(|| ConstellationError::IndexBusy {
            detail: "repair recovery deadline expired".into(),
        })?;
    let capability = authorization.maintenance_capability();
    let root = capability.opened_root()?;
    if root
        .dir()
        .open_dir(std::ffi::OsStr::new("lance"))
        .map_err(|error| ConstellationError::Io {
            detail: error.to_string(),
        })?
        .is_none()
    {
        return Ok(false);
    }
    let owner = RootedIndexPublisher::acquire(root, capability.workspace(), remaining)?;
    let guard = crate::workspace::lock::acquire_rooted_workspace_lock(&owner, deadline)
        .await
        .map_err(|error| ConstellationError::Io {
            detail: error.to_string(),
        })?;
    let current = owner.current()?;
    if current.is_none()
        && matches!(
            owner.marker()?,
            super::storage::IndexProtocolState::Active(_)
        )
    {
        return Err(ConstellationError::IndexGenerationUnavailable {
            detail: "active index is missing CURRENT".into(),
        });
    }
    let pending = current
        .and_then(|(_, manifest)| manifest.vector_repair_v1)
        .is_some_and(|repair| repair.state != VectorRepairState::Completed);
    drop(guard);
    drop(owner);
    if !pending {
        return Ok(false);
    }
    drain_repair_cohort(capability, deadline, control).await?;
    Ok(true)
}

#[cfg(feature = "semantic-search")]
async fn drain_repair_cohort(
    capability: &super::facade::MaintainCapability,
    deadline: std::time::Instant,
    control: &DrainControl,
) -> Result<usize, ConstellationError> {
    use super::capture::{
        CaptureBudget, CaptureLimits, CaptureRequest, capture_canonical_census_at_with_budget,
    };
    use super::manifest::VectorRepairState;
    use std::time::Instant;
    let root = capability.opened_root()?;
    let census = capture_canonical_census_at_with_budget(
        &CaptureRequest::new(capability.workspace()),
        CaptureLimits::default(),
        &mut CaptureBudget::until(deadline),
        root,
    )
    .await?;
    if !census.is_complete() {
        return Err(ConstellationError::SourceUnavailable {
            detail: "repair capture is incomplete".into(),
        });
    }
    let policy = super::authority::ModelPolicy::from_capture(&census).map_err(|error| {
        ConstellationError::ModelUnavailable {
            detail: format!("cannot resolve repair model policy: {error}"),
        }
    })?;
    let profile_control = crate::embed::ModelWorkerControl::new();
    let child_profile_control = profile_control.clone();
    let cache = crate::embed::resolve_cache_dir();
    let repository = policy.repository().to_owned();
    let engine = super::facade::ENGINE_VERSION.to_owned();
    let prefix = policy.chunk_size();
    let profile_task = tokio::task::spawn_blocking(move || {
        crate::embed::resolve_profile_controlled(
            &cache,
            &repository,
            &engine,
            prefix,
            deadline,
            &child_profile_control,
        )
    });
    let resolved = await_controlled_model_task(
        profile_task,
        &profile_control,
        control,
        deadline,
        "repair profile verification",
    )
    .await?;
    let mut completed = 0usize;
    loop {
        if control.give_up().is_some() {
            return Err(ConstellationError::IndexBusy {
                detail: "vector repair interrupted".into(),
            });
        }
        if Instant::now() >= deadline {
            return Err(ConstellationError::IndexBusy {
                detail: "vector repair deadline expired with pending work".into(),
            });
        }
        let prepared = prepare_repair_batch(capability, &resolved, deadline).await?;
        if prepared.state == VectorRepairState::Completed {
            return Ok(completed);
        }
        if prepared.batch.inputs.is_empty() {
            if !prepared.unbound.is_empty() {
                return Err(ConstellationError::SourceUnavailable {
                    detail: format!(
                        "vector repair has {} unresolved or unbound member(s)",
                        prepared.unbound.len()
                    ),
                });
            }
            if prepared.remaining_due != 0 {
                return Err(ConstellationError::IndexGenerationUnavailable {
                    detail: "repair preparation lost due jobs".into(),
                });
            }
            let next = prepared
                .deferred
                .iter()
                .filter_map(|(_, stamp)| chrono::DateTime::parse_from_rfc3339(stamp).ok())
                .map(|stamp| stamp.with_timezone(&chrono::Utc))
                .min()
                .ok_or_else(|| ConstellationError::IndexGenerationUnavailable {
                    detail: "incomplete repair has no recoverable pending job".into(),
                })?;
            let wait = (next - chrono::Utc::now()).to_std().unwrap_or_default();
            if Instant::now()
                .checked_add(wait)
                .is_none_or(|at| at >= deadline)
            {
                return Err(ConstellationError::IndexBusy {
                    detail: format!("repair retry is deferred until {next}"),
                });
            }
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = control.inner.notify.notified() => {
                    return Err(ConstellationError::IndexBusy { detail: "vector repair interrupted while waiting for retry".into() });
                }
            }
            continue;
        }
        let inputs = prepared
            .batch
            .inputs
            .iter()
            .map(|input| input.input_text.clone())
            .collect::<Vec<_>>();
        let inference_control = crate::embed::ModelWorkerControl::new();
        let child_control = inference_control.clone();
        let drain_control = control.clone();
        let snapshot_root = resolved.snapshot_root.clone();
        let model = policy.model().to_owned();
        let inference = tokio::task::spawn_blocking(
            move || -> anyhow::Result<Vec<anyhow::Result<Vec<f32>>>> {
                let mut worker = crate::embed::Embedder::isolated_from_snapshot_controlled(
                    &snapshot_root,
                    &model,
                    deadline,
                    &child_control,
                )?;
                let mut vectors = Vec::with_capacity(inputs.len());
                for input in inputs {
                    if std::time::Instant::now() >= deadline || drain_control.give_up().is_some() {
                        anyhow::bail!("repair inference interrupted or deadline expired");
                    }
                    vectors.push(worker.embed_controlled(input.as_ref(), &|| {
                        std::time::Instant::now() >= deadline || drain_control.give_up().is_some()
                    }));
                }
                Ok(vectors)
            },
        );
        let outcomes = await_controlled_model_task(
            inference,
            &inference_control,
            control,
            deadline,
            "repair inference",
        )
        .await?;
        for (input, result) in prepared.batch.inputs.iter().zip(outcomes) {
            if control.give_up().is_some() {
                return Err(ConstellationError::IndexBusy {
                    detail: "vector repair interrupted".into(),
                });
            }
            if Instant::now() >= deadline {
                return Err(ConstellationError::IndexBusy {
                    detail: "vector repair deadline expired before completion".into(),
                });
            }
            let succeeded = result.is_ok();
            let attempt = match result {
                Ok(vector) => RepairAttempt::Vector(vector),
                Err(_) => RepairAttempt::Failed,
            };
            complete_repair_attempt(capability, &prepared.batch, input, attempt, deadline).await?;
            if succeeded {
                completed += 1;
            }
        }
    }
}

/// Rapid successive saves are one scan. **A chosen project bound, not a
/// measured SLA**: fast enough that a human's second edit is folded into the
/// first scan, slow enough that a burst of atomic-save writes does not produce a
/// publish per write.
pub const DEBOUNCE_MS: u64 = 250;

/// How often a live runtime re-checks for changes it was not told about.
/// **A chosen bound, not a measurement**: it is the ceiling on how long a
/// missed event (an overflow, a lost notification, a sleep/resume) can hide a
/// change. Events are hints; this is what makes them safe to miss.
pub const FULL_SCAN_PERIOD_MS: u64 = 30_000;

/// Distinct keys that may wait for admission at once. **A chosen bound**: large
/// enough for a whole workspace to be re-embedded in one pass, small enough that
/// the durable pending map — which survives a crash — cannot grow without limit.
/// Overflow defers to the next scan; it does not drop work.
pub const READY_QUEUE_CAPACITY: usize = 64;

/// After the model is reported unavailable, do not re-probe for this long.
/// **A chosen bound**: re-probing a missing cache on every event turns a clear
/// `unavailable` into a busy loop. A download is not waiting on this.
pub const MODEL_UNAVAILABLE_COOLDOWN_MS: u64 = 60_000;

/// How long a caller waits for one inference before giving up on the *result*.
/// **A chosen bound, not a timeout on the work**: see the module docs. It does
/// not release the permit and cannot cancel a native call; a late result is
/// discarded by the caller, and the inference still ran to completion.
pub const INFERENCE_SOFT_DEADLINE_MS: u64 = 120_000;

/// Why a drain gave up waiting for vectors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrainGiveUp {
    /// The host is stopping. Nothing further is admitted, and the batch that
    /// was in flight is abandoned rather than waited on.
    Stopping,
    /// The control scan is owed. The drain yields so the host can run it
    /// inside its [`FULL_SCAN_PERIOD_MS`] bound, and picks the remaining jobs
    /// up on a later pass.
    ScanDue,
}

// ===========================================================================
// Native-call observation
//
// What this is: a record that a **real** native encode was entered and, when it
// returned, how long the stage took. Two `tracing::debug!` lines on stderr plus
// two relaxed atomic stores.
//
// What this is deliberately not: a gate, a hook, a control, or a detector. It
// does not change CallGate admission, the native permit, the soft deadline, the
// worker lifecycle, engine construction, the embedding call itself, or any
// result value — there is no environment variable, flag, or test-only switch on
// this path, in any build. A production build with no subscriber pays two
// relaxed stores and one `Instant` read per call.
//
// # What it can and cannot establish
//
// It can establish that a native encode was really entered, and that it really
// returned. It **cannot** establish that the ONNX library hangs: nothing here
// interrupts or inspects the call, and a process killed mid-encode leaves an
// entered-with-no-returned record, which is a fact about the kill, not a
// diagnosis of the library. The helper-controlled `native_call_entered` barrier
// is a separate, test-only mechanism and proves something different again.
// ===========================================================================

/// One observed native encode.
///
/// `entered` without a completion is what a record looks like while the call
/// is in flight, and what it still looks like if the process dies inside it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeCallTrace {
    /// Monotonic per-process id, shared by the entry and the return, so a
    /// reader can pair the two lines of one call across concurrent work.
    pub call_id: u64,
    /// `"inference"` for the maintenance worker, `"query"` for the cached
    /// query worker. Two workers, two admission paths.
    pub op: &'static str,
    /// The key whose input was embedded.
    pub canonical_key: String,
    /// Whether the call has returned. `false` while in flight.
    pub returned: bool,
    /// Whether the returned call succeeded. Meaningless until `returned`.
    pub ok: bool,
    /// Wall time of the native stage. Meaningful only once `returned`.
    pub elapsed_ms: u128,
}

/// Process-wide counter of native calls entered.
static NATIVE_CALL_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The most recently entered or returned native call.
///
/// One slot, overwritten. A reader that wants to watch a specific call pairs
/// lines on `call_id` from the tracing stream rather than polling this, which
/// is exactly why this is a convenience and not the mechanism.
static LAST_NATIVE_CALL: std::sync::LazyLock<std::sync::Mutex<Option<NativeCallTrace>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(None));

/// The number of native calls this process has entered.
///
/// Read-only, monotonic, and free of any effect on the call itself.
pub fn native_call_sequence() -> u64 {
    NATIVE_CALL_SEQUENCE.load(std::sync::atomic::Ordering::Relaxed)
}

/// The most recent native-call record, or `None` before the first call.
///
/// Read-only. It does not gate, sample or influence anything: a probe that
/// never calls it behaves identically.
pub fn last_native_call() -> Option<NativeCallTrace> {
    LAST_NATIVE_CALL.lock().ok().and_then(|slot| slot.clone())
}

/// A live native encode.
///
/// Constructed by [`NativeCallInFlight::enter`], which publishes the entry
/// record and the tracing line; closed by [`Self::exited`], which publishes the
/// return record and emits nothing else. The encode it wraps is untouched —
/// this type exists to be passed around a call, not to influence it.
///
/// # Why the gate is `any(test, semantic-search)`
///
/// Its only production callers are the two worker loops (`enter` at the query
/// worker and at the maintenance/inference worker), both inside
/// `semantic-search`. A plain `#[cfg(feature = "semantic-search")]` would
/// remove it from the default build — correct, but it would also remove the
/// observer's unit tests with it, and those tests are about the counter, the
/// single-slot mutex and the entered/returned transition, none of which need a
/// model. `test` is therefore OR-ed in, which is what keeps the ordinary
/// non-test build warning-free *and* keeps the tests running without weights.
///
/// Deliberately **not** `#[allow(dead_code)]`: an allow would suppress the
/// question rather than answer it, and would stay silent if a future
/// `semantic-search` refactor stopped calling `enter` entirely.
///
/// Note the deliberate asymmetry with the accessors below: `native_call_sequence`
/// and `last_native_call` are **not** gated, so a fault harness running under
/// `required-features = ["test-helpers"]` without `semantic-search` can still
/// read the trace. Only the producer is gated.
#[cfg(any(test, feature = "semantic-search"))]
pub(crate) struct NativeCallInFlight {
    pub call_id: u64,
    op: &'static str,
    canonical_key: String,
    started: std::time::Instant,
}

#[cfg(any(test, feature = "semantic-search"))]
impl NativeCallInFlight {
    /// Record that a real native encode is being entered.
    ///
    /// Two relaxed operations and one clock read. A poisoned observation mutex
    /// costs the record and nothing else, because the encode must not depend
    /// on the observation being recordable — which is why `call_id` is derived
    /// from an atomic counter rather than from the mutex.
    pub(crate) fn enter(canonical_key: &str, op: &'static str) -> Self {
        let call_id = NATIVE_CALL_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        tracing::debug!(
            target: "forgeplan::constellation",
            event = "constellation_native_encode_entered",
            call_id,
            op,
            canonical_key,
        );
        if let Ok(mut slot) = LAST_NATIVE_CALL.lock() {
            *slot = Some(NativeCallTrace {
                call_id,
                op,
                canonical_key: canonical_key.to_string(),
                returned: false,
                ok: false,
                elapsed_ms: 0,
            });
        }
        Self {
            call_id,
            op,
            canonical_key: canonical_key.to_string(),
            started: std::time::Instant::now(),
        }
    }

    /// Record that the encode returned.
    ///
    /// `ok` is the encode's own outcome, recorded as observed. The result value
    /// itself is untouched and returned to the caller unchanged — this returns
    /// `()` on purpose, so there is no path by which observation could rewrite
    /// what the worker publishes.
    pub(crate) fn exited(&self, ok: bool) {
        let elapsed_ms = self.started.elapsed().as_millis();
        tracing::debug!(
            target: "forgeplan::constellation",
            event = "constellation_native_encode_returned",
            call_id = self.call_id,
            op = self.op,
            canonical_key = self.canonical_key.as_str(),
            ok,
            elapsed_ms,
        );
        if let Ok(mut slot) = LAST_NATIVE_CALL.lock() {
            *slot = Some(NativeCallTrace {
                call_id: self.call_id,
                op: self.op,
                canonical_key: self.canonical_key.clone(),
                returned: true,
                ok,
                elapsed_ms,
            });
        }
    }
}

impl DrainGiveUp {
    fn as_str(self) -> &'static str {
        match self {
            Self::Stopping => "the maintenance host is stopping",
            Self::ScanDue => "the control scan is due",
        }
    }
}

/// The host's answer to "must this drain stop waiting?".
///
/// # Why this exists instead of a deadline
///
/// The drain's soft deadline ([`INFERENCE_SOFT_DEADLINE_MS`]) answers "how long
/// may a caller wait for one batch". It does **not** answer "may the host keep
/// the loop out of its control scan while a native call hangs", and it cannot:
/// the deadline is 120 s and the scan period is 30 s, so a hung encoder
/// delays a stop signal and the control scan by two minutes.
///
/// This type is polled by the drain **between polls** — never by a timer
/// inside the model path — so yielding is decided by the party that owns the
/// loop, and a give-up is a reported fact rather than a silent expiry.
///
/// # A yield is not a failure
///
/// The batch in flight is abandoned ([`InferenceWorker::begin_batch`]), so a
/// vector that arrives afterwards is discarded where it is recognised, and the
/// jobs stay durably pending. Nothing is recorded `failed`, because nothing
/// failed: a model that is merely slow must not burn retry attempts every time
/// the control scan comes due.
#[derive(Debug, Clone, Default)]
pub struct DrainControl {
    inner: std::sync::Arc<DrainControlInner>,
}

#[derive(Debug, Default)]
struct DrainControlInner {
    /// Set by the host when it is shutting down. Never cleared: a stopped host
    /// does not start admitting again within one process.
    stop: std::sync::atomic::AtomicBool,
    /// The instant the control scan becomes owed, if it has been armed.
    scan_due: std::sync::Mutex<Option<std::time::Instant>>,
    /// Wakes a waiter when a stop is requested, so the response does not wait
    /// for the drain's next poll interval.
    notify: tokio::sync::Notify,
}

impl DrainControl {
    /// A control nobody has asked anything of.
    ///
    /// For a caller with no loop to serve — a one-shot CLI drain, a git hook —
    /// which is therefore bounded by the soft deadline alone until it arms the
    /// control itself or requests a stop.
    pub fn never() -> Self {
        Self::default()
    }

    /// Ask every drain sharing this control to stop waiting.
    ///
    /// Idempotent, and observable from another task: this is what
    /// [`MaintenanceHost::run_until`] calls while a pass is in flight.
    pub fn request_stop(&self) {
        self.inner
            .stop
            .store(true, std::sync::atomic::Ordering::SeqCst);
        // `notify_one` and not `notify_waiters`: it stores a permit when
        // nothing is waiting yet, so a stop that lands between a waiter's
        // flag check and its await cannot be lost. There is one waiter — the
        // host loop — and the drain polls the flag rather than waiting.
        self.inner.notify.notify_one();
    }

    /// Whether a stop has been requested.
    pub fn stop_requested(&self) -> bool {
        self.inner.stop.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Yield once the control scan is owed at `at`.
    ///
    /// `None` disarms. Arming an instant already in the past yields at the
    /// drain's next poll, which is the correct answer for a scan that is
    /// already overdue.
    pub fn arm_scan(&self, at: std::time::Instant) {
        if let Ok(mut slot) = self.inner.scan_due.lock() {
            *slot = Some(at);
        }
    }

    /// Stop yielding for the control scan.
    pub fn disarm_scan(&self) {
        if let Ok(mut slot) = self.inner.scan_due.lock() {
            *slot = None;
        }
    }

    /// Whether a drain must stop waiting, and why.
    ///
    /// A stop outranks a due scan: when both are true the process is going
    /// away and there is no scan left to run.
    pub fn give_up(&self) -> Option<DrainGiveUp> {
        if self.stop_requested() {
            return Some(DrainGiveUp::Stopping);
        }
        let due = self
            .inner
            .scan_due
            .lock()
            .ok()
            .and_then(|slot| *slot)
            .is_some_and(|at| std::time::Instant::now() >= at);
        if due {
            Some(DrainGiveUp::ScanDue)
        } else {
            None
        }
    }

    /// The reason as a caller reports it.
    pub fn describe(reason: DrainGiveUp) -> &'static str {
        reason.as_str()
    }

    /// Resolve once a stop has been requested.
    ///
    /// Used by the host to wake out of its wait between ticks; the drain
    /// itself polls [`Self::give_up`] between result polls, because its wait
    /// is a bounded sleep and not a select over this.
    pub async fn cancelled(&self) {
        loop {
            let notified = self.inner.notify.notified();
            if self.stop_requested() {
                return;
            }
            notified.await;
        }
    }
}

/// One inference request.
///
/// Carries the **job**, not just a key. A key alone cannot tell a late result
/// from a current one: two admissions for the same canonical key under
/// different profiles produce two vectors with one name, and only the job says
/// which one this is. A worker that returned `(key, vector)` would have left
/// the caller to re-derive that association from a key it matched by hand,
/// which is precisely the rebinding this protocol removed.
pub struct InferenceJob {
    /// The job this vector is being computed for.
    pub job: super::jobs::EmbeddingJob,
    /// The exact text the vector must be computed from — the string this
    /// job's `input_digest` was computed over. Never re-read from the file.
    pub input_text: String,
}

/// One computed vector, carrying the job it was computed for.
pub struct InferenceResult {
    /// The job this vector answers to. Returned unchanged, so a result cannot
    /// be re-pointed at a different job on the way back.
    pub job: super::jobs::EmbeddingJob,
    pub vector: Vec<f32>,
}

impl InferenceJob {
    /// The key this job's vector belongs to.
    pub fn canonical_key(&self) -> &str {
        &self.job.canonical_key
    }
}

impl InferenceResult {
    /// The key this vector answers to.
    pub fn canonical_key(&self) -> &str {
        &self.job.canonical_key
    }
}

/// What [`InferenceWorker::submit`] did with a job.
///
/// A submission that returns an outcome has been **told what happened to it**.
/// The previous signature returned nothing and discarded the channel's error,
/// so a worker whose thread had already exited looked exactly like a worker
/// that had queued the job: the caller went on to wait for a vector that could
/// never arrive, and the drain only ended because its deadline expired.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmitOutcome {
    /// The job is on the bounded channel and the worker will run it.
    Queued,
    /// The bounded queue is full. **Not a loss**: the job stays durably
    /// pending in the manifest and the next full scan re-admits it.
    QueueFull,
    /// The worker thread has exited. No retry against this worker can succeed;
    /// the caller must construct a new one after its cooldown.
    WorkerStopped,
}

/// How [`InferenceWorker::shutdown`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownOutcome {
    /// The thread was joined: its function returned, so the call it may have
    /// been inside has returned. No inference is running anywhere.
    Joined,
    /// A native call was still in flight, so the thread was **detached** — the
    /// `JoinHandle` was dropped without joining.
    ///
    /// This is not a failure and not a silent success. It says exactly what it
    /// is: the process may exit while that thread is still inside native code.
    /// What the detached thread provably cannot do is publish — it holds no
    /// publisher capability, and the channels it would report on are dropped
    /// with this handle, so its next send fails and it stops. It also cannot
    /// start another call: admission is closed, so nothing else will be queued
    /// behind it.
    ///
    /// A caller that must report this state — rather than accept it — should
    /// log it. Reporting is what makes a hung model visible; a shutdown that
    /// returned `Joined` here would be claiming a call finished that has not.
    Detached,
}

/// A handle on one batch of jobs a worker has been asked to compute.
///
/// Each batch is numbered, and the number is what makes a late result
/// **discardable rather than fatal**. A caller that stops waiting no longer
/// leaves the previous batch's answers to be mistaken for the current one's:
/// [`InferenceWorker::begin_batch`] moves the worker to a new batch, and any
/// vector that arrives stamped with an older batch is dropped by
/// [`InferenceWorker::try_result`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct BatchToken(pub u64);

/// The process-wide permit for native inference.
///
/// **Not** a counter that could disagree with reality: it is set immediately
/// before a call and cleared immediately after, and a worker that cannot take
/// it *waits* rather than proceeding. That is what keeps a detached worker
/// still inside its call from overlapping with a fresh worker's first call.
///
/// The wait is bounded by the caller's gate, not by time: the acquiring loop
/// re-reads that gate on every pass and gives up when the worker has been shut
/// down. There is no timeout that could release the permit while a call is
/// still running.
#[cfg(feature = "semantic-search")]
static NATIVE_CALL_PERMIT: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Held for the duration of one native call; releases the permit on drop,
/// including on panic.
#[cfg(feature = "semantic-search")]
struct NativeCallPermit;

#[cfg(feature = "semantic-search")]
impl NativeCallPermit {
    /// Take the permit, waiting while another call holds it.
    ///
    /// Returns `None` when `gate` was closed first, so a shutdown never waits
    /// behind a call it has already given up on.
    fn acquire(gate: &CallGate) -> Option<Self> {
        while NATIVE_CALL_PERMIT.compare_exchange(
            false,
            true,
            std::sync::atomic::Ordering::SeqCst,
            std::sync::atomic::Ordering::SeqCst,
        ) != Ok(false)
        {
            if gate.is_closed() {
                return None;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        Some(Self)
    }
}

#[cfg(feature = "semantic-search")]
impl Drop for NativeCallPermit {
    fn drop(&mut self) {
        NATIVE_CALL_PERMIT.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

/// One worker's admission state and its in-call state, as **one** atomic word.
///
/// They are one word because they are one decision, and separating them
/// reintroduced the race they were meant to settle: a shutdown that read
/// "not in a call" and then blocked on `join` would still be waiting on a call
/// the worker started in the window between that read and the join.
///
/// The two bits are independent, and both operations are single atomic RMWs, so
/// neither can read a state the other has already overtaken:
///
/// * shutdown's `fetch_or` lands first → the worker's `compare_exchange`
///   from `Idle` fails, so it never enters a call, and joining is bounded.
/// * the worker's exchange lands first → shutdown's `fetch_or` returns a
///   previous value with the in-call bit set, so it detaches rather than joins.
///
/// There is no third ordering, because there is only one word: a separate
/// "in flight" flag read before a join would leave exactly the window this
/// structure exists to close.
#[cfg(feature = "semantic-search")]
struct CallGate(std::sync::Arc<std::sync::atomic::AtomicU8>);

/// Not in a call, still admitting.
#[cfg(feature = "semantic-search")]
const GATE_IDLE: u8 = 0;
/// Inside a native call, still admitting.
#[cfg(feature = "semantic-search")]
const GATE_IN_CALL: u8 = 0b01;
/// Admission closed. The thread will not enter another call.
#[cfg(feature = "semantic-search")]
const GATE_CLOSED: u8 = 0b10;

#[cfg(feature = "semantic-search")]
impl CallGate {
    fn new() -> Self {
        Self(std::sync::Arc::new(std::sync::atomic::AtomicU8::new(
            GATE_IDLE,
        )))
    }

    fn is_closed(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::SeqCst) & GATE_CLOSED != 0
    }

    /// Whether a call is running right now.
    pub fn in_call(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::SeqCst) & GATE_IN_CALL != 0
    }

    /// Enter a call. `false` when the gate is closed, which is the worker's cue
    /// to leave.
    ///
    /// The exchange names the exact state it expects, so a worker cannot enter a
    /// call in the window after a shutdown closed admission.
    fn enter_call(&self) -> bool {
        self.0.compare_exchange(
            GATE_IDLE,
            GATE_IN_CALL,
            std::sync::atomic::Ordering::SeqCst,
            std::sync::atomic::Ordering::SeqCst,
        ) == Ok(GATE_IDLE)
    }

    /// Leave the call, clearing the in-call bit and keeping the closed bit —
    /// which is why it is a `fetch_and` and not a store: a store back to
    /// `GATE_IDLE` would reopen admission the shutdown had already closed.
    fn leave_call(&self) {
        self.0
            .fetch_and(!GATE_IN_CALL, std::sync::atomic::Ordering::SeqCst);
    }

    /// Close admission. Returns whether a call was in flight at the moment
    /// admission closed — the fact that decides join versus detach.
    ///
    /// `fetch_or` rather than a compare-exchange: setting the closed bit is
    /// idempotent and does not disturb the in-call bit, so the previous value
    /// is exactly the state the worker was in when admission shut.
    fn close(&self) -> bool {
        self.0
            .fetch_or(GATE_CLOSED, std::sync::atomic::Ordering::SeqCst)
            & GATE_IN_CALL
            != 0
    }
}

#[cfg(feature = "semantic-search")]
#[derive(PartialEq, Eq)]
struct QueryEngineKey {
    cache_dir: std::path::PathBuf,
    model_name: String,
    profile_id: Option<String>,
    body_prefix_chars: usize,
}

#[cfg(feature = "semantic-search")]
struct QueryRequest {
    key: QueryEngineKey,
    text: String,
    gate: CallGate,
    reply: tokio::sync::oneshot::Sender<Result<(String, Vec<f32>), ConstellationError>>,
}

#[cfg(feature = "semantic-search")]
struct CloseQueryOnDrop(CallGate);

#[cfg(feature = "semantic-search")]
impl Drop for CloseQueryOnDrop {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// Embed a query on one cached-only, process-wide dedicated thread.
///
/// Shares the maintenance inference permit. Cancelling the response closes
/// admission but does not release a running call's permit or block process exit.
#[cfg(feature = "semantic-search")]
pub async fn cached_query_embedding(
    model_name: &str,
    profile_id: Option<&str>,
    body_prefix_chars: usize,
    text: &str,
) -> Result<(String, Vec<f32>), ConstellationError> {
    static WORKER: std::sync::LazyLock<Result<std::sync::mpsc::SyncSender<QueryRequest>, String>> =
        std::sync::LazyLock::new(|| {
            let (sender, requests) = std::sync::mpsc::sync_channel::<QueryRequest>(1);
            std::thread::Builder::new()
                .name("forgeplan-query-inference".to_string())
                .spawn(move || {
                    let mut cached: Option<(QueryEngineKey, super::jobs::CachedQueryEngine)> = None;
                    while let Ok(request) = requests.recv() {
                        if request.reply.is_closed() {
                            continue;
                        }
                        let Some(_permit) = NativeCallPermit::acquire(&request.gate) else {
                            continue;
                        };
                        if !request.gate.enter_call() {
                            continue;
                        }
                        // The CallGate permit has been taken and the worker is
                        // about to enter the native encode. The gate stays
                        // occupied until this request returns or the call
                        // completes, which is what makes a busy-gate
                        // observation a real one rather than a modelled
                        // future that never ran.
                        //
                        // This is the helper-controlled stall point. It is
                        // **not** evidence that the ONNX library hangs: a real
                        // native stall is proved separately, by a production
                        // build doing a real encode.
                        crate::constellation::fault_barrier_if_selected("native_call_entered");
                        if cached.as_ref().is_none_or(|(key, _)| key != &request.key) {
                            match super::jobs::open_cached_query_engine_in(
                                &request.key.cache_dir,
                                &request.key.model_name,
                                request.key.profile_id.as_deref(),
                                request.key.body_prefix_chars,
                            ) {
                                Ok(engine) => cached = Some((request.key, engine)),
                                Err(error) => {
                                    request.gate.leave_call();
                                    let _ = request.reply.send(Err(error));
                                    continue;
                                }
                            }
                        }
                        let (_, engine) = cached.as_mut().expect("a matching engine was loaded");
                        // Observation only, same as the maintenance worker: two
                        // relaxed stores and one clock read around the existing
                        // encode. Admission, the permit and the response
                        // deadline are untouched, and the vector is returned
                        // exactly as computed.
                        let native_call = NativeCallInFlight::enter(request.text.as_str(), "query");
                        let result = engine
                            .embed(&request.text)
                            .map(|vector| (engine.profile_id.clone(), vector));
                        native_call.exited(result.is_ok());
                        request.gate.leave_call();
                        let _ = request.reply.send(result);
                    }
                })
                .map(|_| sender)
                .map_err(|error| error.to_string())
        });
    let unavailable = |detail: String| ConstellationError::ModelUnavailable { detail };
    let sender = WORKER
        .as_ref()
        .map_err(|error| unavailable(format!("cannot start cached query worker: {error}")))?;
    let gate = CallGate::new();
    let _close = CloseQueryOnDrop(CallGate(std::sync::Arc::clone(&gate.0)));
    let (reply, response) = tokio::sync::oneshot::channel();
    sender
        .try_send(QueryRequest {
            key: QueryEngineKey {
                cache_dir: crate::embed::resolve_cache_dir(),
                model_name: model_name.to_string(),
                profile_id: profile_id.map(str::to_string),
                body_prefix_chars,
            },
            text: text.to_string(),
            gate,
            reply,
        })
        .map_err(|error| unavailable(format!("cached query worker unavailable: {error}")))?;
    tokio::time::timeout(
        std::time::Duration::from_millis(INFERENCE_SOFT_DEADLINE_MS),
        response,
    )
    .await
    .map_err(|_| unavailable("cached query inference exceeded its response deadline".to_string()))?
    .map_err(|_| unavailable("cached query worker stopped without a result".to_string()))?
}

#[cfg(all(test, feature = "semantic-search"))]
mod cached_query_tests {
    #[tokio::test(flavor = "current_thread")]
    async fn an_unsupported_query_model_reports_unavailability_without_downloading() {
        let error = super::cached_query_embedding(
            "unsupported-query-model",
            None,
            super::super::jobs::DEFAULT_BODY_PREFIX_CHARS,
            "query",
        )
        .await
        .expect_err("unsupported models must not become usable query engines");
        assert_eq!(error.code(), super::DiagnosticCode::ModelUnavailable);
    }
}

/// Set when the worker refuses to construct, or could not construct its engine.
///
/// Reported, never panicked: a missing model cache is `unavailable`, which is a
/// state a caller can carry and report, not a crash.
pub fn refuse_without_semantic_search() -> ConstellationError {
    ConstellationError::ModelUnavailable {
        detail: "this build was compiled without the `semantic-search` feature; no inference \
                 worker can be constructed and no thread is spawned."
            .to_string(),
    }
}

#[cfg(feature = "semantic-search")]
mod imp {
    use std::sync::mpsc::{Receiver, SyncSender, TryRecvError, TrySendError};

    use super::*;
    use crate::embed::Embedder;

    /// Slots for jobs handed to the worker thread.
    ///
    /// The same number as the ready queue, because the two bound the same
    /// thing: what one process may be holding in memory on behalf of an
    /// embedding pass. **Unbounded here would be the same defect as an
    /// unbounded pending map** — the memory would simply move from disk to the
    /// heap, where nothing survives a restart to give it a second chance.
    const JOB_CHANNEL_CAPACITY: usize = READY_QUEUE_CAPACITY;

    /// Slots for finished vectors on the way back.
    ///
    /// A worker that could not hand back a vector would block, and a blocked
    /// worker is a worker that cannot be shut down. So the channel is bounded
    /// and the sender never blocks: see [`Self::try_result`].
    const RESULT_CHANNEL_CAPACITY: usize = READY_QUEUE_CAPACITY;

    /// Slots for reported failures. Bounded for the same reason as the rest:
    /// an unbounded channel on an error path is still a memory path.
    const FAILURE_CHANNEL_CAPACITY: usize = 8;

    /// One queued job, stamped with the batch that issued it.
    ///
    /// The stamp is what makes a late answer **discardable**. Without it, a
    /// vector computed for an abandoned batch is indistinguishable from one
    /// computed for the batch now running, and the caller — which did not
    /// issue the job it is holding — is right to treat that as an error. With
    /// it, the answer is simply expired and is dropped where it is recognised.
    struct QueuedJob {
        batch: BatchToken,
        job: InferenceJob,
    }

    /// One finished vector, stamped with the batch that issued its job.
    struct StampedResult {
        batch: BatchToken,
        result: InferenceResult,
    }

    /// A handle to the single inference thread.
    ///
    /// Owns the thread and the sender that keeps it fed. Dropping the handle
    /// without calling [`Self::shutdown`] detaches the thread: the sender drops,
    /// the receiver disconnects, and the thread ends after the job in flight.
    ///
    /// [`Self::shutdown`] joins **only when joining is bounded** and detaches
    /// otherwise, reporting which it did in a [`ShutdownOutcome`]. It never
    /// blocks on a call it cannot cancel.
    pub struct InferenceWorker {
        jobs: SyncSender<QueuedJob>,
        results: Receiver<StampedResult>,
        failures: Receiver<String>,
        handle: Option<std::thread::JoinHandle<Result<(), String>>>,
        /// Admission and in-call state as one atomic word, so "should I join?"
        /// is a decision the worker and the shutdown make against the same
        /// value rather than against two flags that can be read out of step.
        /// See [`CallGate`].
        gate: CallGate,
        /// The batch any submission made now belongs to.
        batch: std::sync::Arc<std::sync::atomic::AtomicU64>,
        /// Set by the worker thread as it returns, including on panic. It is
        /// what tells a handle whose thread has already exited from one still
        /// running — an exited thread can never answer again.
        stopped: std::sync::Arc<std::sync::atomic::AtomicBool>,
        control: Option<crate::embed::ModelWorkerControl>,
        isolated_binding: Option<(
            crate::constellation::jobs::EmbeddingProfile,
            String,
            std::path::PathBuf,
            String,
            std::time::Instant,
        )>,
        #[cfg(test)]
        injected_test: bool,
    }

    /// Whether the channel has something, is merely empty, or is gone.
    ///
    /// The distinction matters and is **not** collapsed: "no work has
    /// finished yet" and "the worker has stopped" are different states, and
    /// a caller that cannot tell them apart reads a dead worker as a slow
    /// one. `Disconnected` is how a thread that failed is observed without
    /// polling `try_failure` to find out why.
    #[derive(Debug, PartialEq, Eq)]
    pub enum Poll<T> {
        Ready(T),
        Empty,
        Disconnected,
    }

    /// The worker's shared state, so the spawn paths do not each assemble their
    /// own set.
    struct Flags {
        gate: CallGate,
        batch: std::sync::Arc<std::sync::atomic::AtomicU64>,
        stopped: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    impl Flags {
        fn new() -> Self {
            Self {
                gate: CallGate::new(),
                batch: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(1)),
                stopped: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            }
        }
    }

    /// Marks the thread finished on **every** exit, including a panic.
    ///
    /// Without this, a panicking worker leaves `stopped` false, so the flag
    /// would report a live thread after none exists.
    struct StoppedOnExit(std::sync::Arc<std::sync::atomic::AtomicBool>);

    impl Drop for StoppedOnExit {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    impl InferenceWorker {
        /// Spawn the worker, constructing the engine **on the worker thread**.
        ///
        /// Construction is on-thread so the engine is created, used and dropped
        /// in the same place and never appears on any other thread's stack. It
        /// is `Send`, so moving one in is also possible; doing it here keeps the
        /// engine's lifetime identical to the thread's.
        ///
        /// **This is the explicit path and it may download.** `Embedder::new()`
        /// fetches weights on first use. Only a command whose whole purpose is
        /// to obtain vectors — `forgeplan embed`, `forgeplan index
        /// `--embed-profile` — may call it. Every automatic caller wants
        /// [`Self::spawn_resolved`], which cannot.
        ///
        /// An engine that cannot be built is returned as
        /// [`ConstellationError::ModelUnavailable`].
        pub fn spawn() -> Result<Self, ConstellationError> {
            Self::spawn_with(Embedder::new)
        }

        /// Spawn a worker that will **never** download.
        ///
        /// The constructor every automatic path — watch, serve, the git hooks
        /// — must use. [`Self::spawn`] calls `Embedder::new()`, which fetches
        /// weights on first use; a watch event firing that would turn every
        /// filesystem notification into a multi-gigabyte download. Here a
        /// missing cache is `unavailable` and the rows stay `pending`, which is
        /// the honest state.
        pub fn spawn_cached(model_name: &str) -> Result<Self, ConstellationError> {
            let model_name = model_name.to_string();
            Self::spawn_with(move || Embedder::with_cached_model(&model_name))
        }

        /// Spawn a worker from a profile that has **already** been resolved.
        ///
        /// This is the constructor every automatic path uses.
        /// [`Self::spawn_cached`] looks the snapshot up for itself, and the
        /// caller that resolved a profile has already looked it up once — so
        /// between the two reads `refs/main` can move, and the caller would
        /// advertise one revision while the encoder loaded another. Both are
        /// 1024 unit-length float vectors; nothing downstream would notice.
        ///
        /// Here the root is the one the profile's checksums were measured from,
        /// by construction: there is exactly one lookup, and the engine opens
        /// the directory the caller already proved complete.
        ///
        /// It still cannot download — [`crate::embed::Embedder::from_snapshot`]
        /// opens files that `ResolvedProfile::open` already hashed.
        ///
        /// A root whose files no longer load does not fail here — the engine is
        /// built lazily on the first job, so the failure is reported through
        /// the worker's failure channel and stops its thread, exactly as it
        /// does for [`Self::spawn`]. The job row stays `pending`; a vector is
        /// never published against an engine that failed to open.
        pub fn spawn_resolved(
            model_name: &str,
            resolved: &crate::constellation::jobs::ResolvedProfile,
        ) -> Result<Self, ConstellationError> {
            let snapshot_root = resolved.snapshot_root.clone();
            let model_name = model_name.to_string();
            Self::spawn_with(move || Embedder::from_snapshot(&snapshot_root, &model_name))
        }

        /// Open the verified snapshot in a deadline-contained child process.
        pub fn spawn_isolated_resolved(
            model_name: &str,
            resolved: &crate::constellation::jobs::ResolvedProfile,
            deadline: std::time::Instant,
        ) -> Result<Self, ConstellationError> {
            if std::time::Instant::now() >= deadline {
                return Err(ConstellationError::IndexBusy {
                    detail: "inference deadline expired before worker creation".into(),
                });
            }
            if crate::embed::resolve_repo(model_name) != Some(resolved.profile.model_repo.as_str())
            {
                return Err(ConstellationError::ModelUnavailable {
                    detail: "worker model does not match its profile repository".into(),
                });
            }
            let verified = crate::constellation::jobs::ResolvedProfile::open(
                &crate::embed::resolve_cache_dir(),
                &resolved.profile.model_repo,
                &resolved.profile.engine_version,
                resolved.profile.body_prefix_chars,
            )?;
            if verified.profile != resolved.profile
                || verified.snapshot_root != resolved.snapshot_root
                || verified.snapshot_id != resolved.snapshot_id
            {
                return Err(ConstellationError::ModelUnavailable {
                    detail: "worker snapshot does not match its verified profile".into(),
                });
            }
            let snapshot_root = resolved.snapshot_root.clone();
            let binding = (
                resolved.profile.clone(),
                model_name.to_string(),
                snapshot_root.clone(),
                resolved.snapshot_id.clone(),
                deadline,
            );
            let model_name = model_name.to_string();
            let control = crate::embed::ModelWorkerControl::new();
            let worker_control = control.clone();
            let mut worker = Self::spawn_with(move || {
                Embedder::isolated_from_snapshot_controlled(
                    &snapshot_root,
                    &model_name,
                    deadline,
                    &worker_control,
                )
            })?;
            worker.control = Some(control);
            worker.isolated_binding = Some(binding);
            Ok(worker)
        }

        /// Spawn the thread around one engine constructor.
        ///
        /// The engine is built lazily on the first job so `spawn` reports
        /// thread-creation success; a construction failure is reported through
        /// the failure channel and stops the thread, rather than being panicked
        /// on or silently retried in a loop.
        fn spawn_with<F>(build: F) -> Result<Self, ConstellationError>
        where
            F: FnOnce() -> anyhow::Result<Embedder> + Send + 'static,
        {
            let mut build = Some(build);
            let mut engine: Option<Embedder> = None;
            Self::spawn_thread("forgeplan-inference", move |job| {
                // The engine exists only inside this closure, which lives only
                // inside the worker thread: it is created, used and dropped in
                // the same place and never appears on another thread's stack.
                // The closure is `FnMut`, so holding it across calls needs no
                // interior mutability and no `thread_local`.
                if engine.is_none() {
                    // Built on first use; a failure is reported and stops the
                    // thread rather than spinning on a model that cannot load.
                    match build.take().expect("one engine per thread")() {
                        Ok(e) => engine = Some(e),
                        Err(e) => {
                            return Err(format!(
                                "the inference engine could not be constructed: {e}"
                            ));
                        }
                    }
                }
                let engine = engine.as_mut().expect("engine constructed above");
                engine
                    .embed(&job.input_text)
                    .map_err(|e| format!("inference failed for {}: {e}", job.job.canonical_key))
            })
        }

        /// Spawn the thread around one compute callable.
        ///
        /// **One implementation, two constructors.** [`Self::spawn`] /
        /// [`Self::spawn_cached`] supply an engine; [`Self::spawn_with_engine`]
        /// supplies a closure. Everything that carries a security property — the
        /// bounded channels, the batch stamping, the process-wide call permit,
        /// the stopped flag — lives *here*, so a second thread body could not
        /// implement those properties differently from the first. Two copies of
        /// a concurrency protocol is one more copy than there should be.
        fn spawn_thread<F>(name: &str, mut compute: F) -> Result<Self, ConstellationError>
        where
            F: FnMut(&InferenceJob) -> Result<Vec<f32>, String> + Send + 'static,
        {
            let (jobs_tx, jobs_rx) =
                std::sync::mpsc::sync_channel::<QueuedJob>(JOB_CHANNEL_CAPACITY);
            let (result_tx, result_rx) =
                std::sync::mpsc::sync_channel::<StampedResult>(RESULT_CHANNEL_CAPACITY);
            let (fail_tx, fail_rx) =
                std::sync::mpsc::sync_channel::<String>(FAILURE_CHANNEL_CAPACITY);
            let flags = Flags::new();
            let thread_gate = CallGate(std::sync::Arc::clone(&flags.gate.0));
            let thread_batch = std::sync::Arc::clone(&flags.batch);
            let thread_stopped = std::sync::Arc::clone(&flags.stopped);

            let handle = std::thread::Builder::new()
                .name(name.to_string())
                .spawn(move || -> Result<(), String> {
                    // Set on every exit, including a panic: a worker that
                    // panicked has no thread left to join, and the flag must
                    // not report a live thread after none exists.
                    let _stopped = StoppedOnExit(thread_stopped);
                    let gate = thread_gate;
                    while let Ok(queued) = jobs_rx.recv() {
                        // A job from an abandoned batch is not run. Its caller
                        // stopped waiting, so a vector computed now could only
                        // be thrown away — and running it would keep the native
                        // permit busy for work nobody wants.
                        if queued.batch.0 != thread_batch.load(std::sync::atomic::Ordering::SeqCst)
                        {
                            continue;
                        }
                        // Waiting for the process-wide permit is not a native
                        // call. Shutdown may close this gate and join the waiter.
                        let Some(permit) = NativeCallPermit::acquire(&gate) else {
                            break;
                        };
                        if queued.batch.0 != thread_batch.load(std::sync::atomic::Ordering::SeqCst)
                        {
                            drop(permit);
                            continue;
                        }
                        // Only native-call entry competes with shutdown's
                        // atomic close; a close that wins prevents computation.
                        if !gate.enter_call() {
                            drop(permit);
                            break;
                        }
                        // Observation only. This records that a real native
                        // encode started and how long the stage took; it does
                        // not gate, time out, cancel or alter anything. The
                        // permit, the gate and the deadline are untouched, and
                        // a production build with no subscriber pays two
                        // relaxed stores and one instant read.
                        let native_call = NativeCallInFlight::enter(
                            queued.job.job.canonical_key.as_str(),
                            "inference",
                        );
                        let computed = {
                            let _permit = permit;
                            let computed = compute(&queued.job);
                            native_call.exited(computed.is_ok());
                            computed
                        };
                        gate.leave_call();
                        match computed {
                            Ok(vector) => {
                                // `try_send`, never `send`: this thread must
                                // stay joinable. A worker blocked handing back
                                // a vector nobody wants is a worker whose
                                // shutdown cannot finish.
                                let stamped = StampedResult {
                                    batch: queued.batch,
                                    result: InferenceResult {
                                        job: queued.job.job,
                                        vector,
                                    },
                                };
                                match result_tx.try_send(stamped) {
                                    Ok(()) => {}
                                    Err(TrySendError::Full(_)) => {
                                        // Every slot is taken and the owner is
                                        // gone. The work is not lost — the job
                                        // stays durably pending and the next
                                        // scan re-admits it — so this is a stop,
                                        // not a retry loop against a full
                                        // channel nobody is draining.
                                        break;
                                    }
                                    Err(TrySendError::Disconnected(_)) => break,
                                }
                            }
                            Err(detail) => {
                                // Report and stop. Returning would close the
                                // channel with no explanation; silently
                                // continuing would spin on a model that cannot
                                // load.
                                let _ = fail_tx.try_send(detail);
                                return Ok(());
                            }
                        }
                    }
                    Ok(())
                })
                .map_err(|e| ConstellationError::ModelUnavailable {
                    detail: format!("the inference thread could not be spawned: {e}"),
                })?;

            Ok(Self {
                jobs: jobs_tx,
                results: result_rx,
                failures: fail_rx,
                handle: Some(handle),
                gate: flags.gate,
                batch: flags.batch,
                stopped: flags.stopped,
                control: None,
                isolated_binding: None,
                #[cfg(test)]
                injected_test: false,
            })
        }

        /// Open a new batch and abandon the previous one.
        ///
        /// Call this when a wait ends without the caller getting what it
        /// asked for — a soft deadline, or a worker that stopped. Everything
        /// still queued under the old batch will be skipped by the worker, and
        /// any vector that arrives for it is **dropped here instead of being
        /// handed to a caller that never issued it**.
        ///
        /// That is the difference between this and the previous behaviour, where
        /// a timed-out drain left its jobs queued, the next drain submitted
        /// more, and the first late answer arrived carrying a token the new
        /// caller had never seen — which it then had to treat as a fatal
        /// integrity error. A late answer is not an integrity error. It is an
        /// answer to a question nobody is asking any more.
        ///
        /// Returns the new batch's token, which the caller may keep for
        /// diagnostics; submission does not require it.
        pub fn begin_batch(&self) -> BatchToken {
            let next = self.batch.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            BatchToken(next)
        }

        /// The batch submissions made now belong to.
        pub fn current_batch(&self) -> BatchToken {
            BatchToken(self.batch.load(std::sync::atomic::Ordering::SeqCst))
        }

        /// Take the next finished vector, if one is ready. Never blocks.
        ///
        /// A vector belonging to an **abandoned** batch is discarded rather
        /// than returned. Discarding it is not hiding anything: the caller that
        /// wanted it stopped waiting, the job it was computed for is still
        /// durably pending, and the next pass recomputes it from the canonical
        /// capture. Returning it would hand a caller a result for a job it
        /// never issued, which is the failure this discards.
        pub fn try_result(&self) -> Poll<InferenceResult> {
            let current = self.batch.load(std::sync::atomic::Ordering::SeqCst);
            loop {
                match self.results.try_recv() {
                    Ok(stamped) if stamped.batch.0 != current => continue,
                    Ok(stamped) => return Poll::Ready(stamped.result),
                    Err(TryRecvError::Empty) => return Poll::Empty,
                    Err(TryRecvError::Disconnected) => return Poll::Disconnected,
                }
            }
        }

        /// Take the next reported failure, if any. Never blocks.
        ///
        /// An engine that cannot be constructed, or an `embed` that errors, is
        /// **reported here and the thread stops**. It does not panic, and it
        /// does not drop the job silently: a caller that read only
        /// [`Self::try_result`] would otherwise see an empty channel and
        /// conclude nothing had been submitted.
        pub fn try_failure(&self) -> Poll<String> {
            match self.failures.try_recv() {
                Ok(d) => Poll::Ready(d),
                Err(TryRecvError::Empty) => Poll::Empty,
                Err(TryRecvError::Disconnected) => Poll::Disconnected,
            }
        }

        /// Whether this worker's thread has returned.
        ///
        /// A stopped worker cannot answer anything: every submission comes
        /// back [`SubmitOutcome::WorkerStopped`]. This is the check that
        /// tells a slow worker from a dead one.
        pub fn is_stopped(&self) -> bool {
            self.stopped.load(std::sync::atomic::Ordering::SeqCst)
        }

        /// Whether a native call is running right now on this worker's thread.
        pub fn is_in_call(&self) -> bool {
            self.gate.in_call()
        }

        /// Queue one inference. Does not wait, and never blocks.
        ///
        /// Reports what happened to the job. The previous signature returned
        /// nothing and threw the channel's error away, so a worker whose thread
        /// had already exited was indistinguishable from one that had accepted
        /// the job — and the caller's only symptom was a drain that ran to its
        /// deadline with nothing to show.
        pub fn submit(&self, job: InferenceJob) -> SubmitOutcome {
            let batch = BatchToken(self.batch.load(std::sync::atomic::Ordering::SeqCst));
            match self.jobs.try_send(QueuedJob { batch, job }) {
                Ok(()) => SubmitOutcome::Queued,
                // Not a loss: the job stays durably pending in the manifest and
                // the next full scan re-admits it. This is the same bargain
                // `ReadyQueue::admit` makes, on the same bound.
                Err(TrySendError::Full(_)) => SubmitOutcome::QueueFull,
                Err(TrySendError::Disconnected(_)) => SubmitOutcome::WorkerStopped,
            }
        }

        /// A worker whose "engine" is a closure under test.
        ///
        /// Available to unit tests or an explicit `test-helpers` build, never
        /// to an ordinary production binary. This is a second constructor, not
        /// a flag threaded through [`Self::spawn`].
        ///
        /// The bounds are enforced by the signature alone — `FnMut` because a
        /// real engine mutates during inference, `Send + 'static` because the
        /// closure moves onto the worker thread.
        #[cfg(any(test, feature = "test-helpers"))]
        pub fn spawn_with_engine<F>(engine: F) -> Result<Self, ConstellationError>
        where
            F: FnMut(&str) -> Result<Vec<f32>, String> + Send + 'static,
        {
            let mut engine = engine;
            let worker = Self::spawn_thread("forgeplan-inference-test", move |job| {
                engine(&job.input_text)
                    .map_err(|e| format!("inference failed for {}: {e}", job.job.canonical_key))
            })?;
            #[cfg(test)]
            let worker = {
                let mut worker = worker;
                worker.injected_test = true;
                worker
            };
            Ok(worker)
        }

        #[cfg(test)]
        pub(crate) fn is_injected_test_worker(&self) -> bool {
            self.injected_test
        }

        /// Check the controlled worker belongs to this exact verified profile
        /// and cannot outlive the caller's invocation deadline.
        pub fn verify_isolated_binding(
            &self,
            profile: &crate::constellation::jobs::EmbeddingProfile,
            deadline: std::time::Instant,
        ) -> Result<(), ConstellationError> {
            let Some((bound_profile, _, snapshot, _, worker_deadline)) = &self.isolated_binding
            else {
                return Err(ConstellationError::ModelUnavailable {
                    detail: "inference worker has no isolated verified snapshot".into(),
                });
            };
            if self.control.is_none()
                || bound_profile != profile
                || snapshot.as_os_str().is_empty()
                || *worker_deadline != deadline
                || std::time::Instant::now() >= *worker_deadline
            {
                return Err(ConstellationError::ModelUnavailable {
                    detail: "inference worker profile or deadline does not match".into(),
                });
            }
            Ok(())
        }

        /// Close admission, fence outstanding results, reap the owned child,
        /// then join the now-unblocked compute thread.
        pub fn cancel_and_join(&mut self) -> Result<(), ConstellationError> {
            self.begin_batch();
            self.gate.close();
            let (dead_tx, dead_rx) = std::sync::mpsc::sync_channel::<QueuedJob>(0);
            drop(dead_rx);
            self.jobs = dead_tx;
            #[cfg(test)]
            if self.injected_test {
                return Ok(());
            }
            let control =
                self.control
                    .as_ref()
                    .ok_or_else(|| ConstellationError::ModelUnavailable {
                        detail: "inference worker is not backed by a controllable child".into(),
                    })?;
            control
                .cancel_and_reap()
                .map_err(|error| ConstellationError::ModelUnavailable {
                    detail: format!("cannot cancel and reap inference child: {error}"),
                })?;
            if let Some(handle) = self.handle.take() {
                match handle.join() {
                    Ok(Ok(())) => {}
                    Ok(Err(detail)) => {
                        tracing::warn!("inference thread ended after reporting failure: {detail}")
                    }
                    Err(_) => {
                        return Err(ConstellationError::ModelUnavailable {
                            detail: "inference thread panicked".into(),
                        });
                    }
                }
            }
            Ok(())
        }
        /// Restart the same verified snapshot after a recorded transient failure.
        pub fn restart_isolated(
            &mut self,
            profile: &crate::constellation::jobs::EmbeddingProfile,
            deadline: std::time::Instant,
        ) -> Result<(), ConstellationError> {
            self.verify_isolated_binding(profile, deadline)?;
            let (bound, model, snapshot, snapshot_id, original_deadline) = self
                .isolated_binding
                .clone()
                .ok_or_else(|| ConstellationError::ModelUnavailable {
                    detail: "inference worker has no restart binding".into(),
                })?;
            self.cancel_and_join()?;
            let resolved = crate::constellation::jobs::ResolvedProfile {
                profile: bound,
                snapshot_root: snapshot,
                snapshot_id,
            };
            *self = Self::spawn_isolated_resolved(&model, &resolved, original_deadline)?;
            Ok(())
        }

        /// Stop admission, drop the sender so the receiver disconnects, and
        /// then either **join** or **detach** — decided by whether a native call
        /// is actually in flight.
        ///
        /// # Why the decision is made here rather than by the caller
        ///
        /// `JoinHandle::join` blocks for exactly as long as the call does. A
        /// caller that knows its call finished may join; a caller that cannot
        /// know that — a watcher whose model call hung, an index command whose
        /// deadline expired — cannot, and joining anyway makes process shutdown
        /// unbounded. That was the whole defect: the join was unconditional, so
        /// the guarantee it offered ("this call is finished") was one the
        /// shutdown could not afford to wait for.
        ///
        /// The worker thread is the only party that knows whether it is between
        /// calls or inside one, and it says so through [`CallGate`] — the same
        /// atomic word admission closes through, so the two cannot disagree.
        /// Reading a separate "in flight" flag and then joining would leave a
        /// window in which the worker starts a call after the read. There is no
        /// timer anywhere in this path: a deadline that could expire mid-join
        /// would reintroduce the same unbounded wait by a different route.
        ///
        /// # What a detached thread provably cannot do
        ///
        /// It cannot publish. Detachment happens after supervised storage
        /// commits have finished, so nothing is left that the thread could
        /// write to, and dropping this handle drops the channels it would report
        /// on — its next send fails and it stops. It also cannot start another
        /// call: admission is closed, and [`NATIVE_CALL_PERMIT`] is
        /// process-wide, so even a caller that immediately constructs a fresh
        /// worker gets a worker that *waits* rather than a second concurrent
        /// native call.
        pub fn shutdown(mut self) -> Result<ShutdownOutcome, ConstellationError> {
            if self.control.is_some() {
                self.cancel_and_join()?;
                return Ok(ShutdownOutcome::Joined);
            }
            // Closing admission and learning whether a call was in flight are
            // one atomic step, so the answer cannot be overtaken by a worker
            // entering a call in between. That is what makes the join below
            // bounded: if `in_flight` is false, the worker provably will not
            // start another call, and leaving is all it has left to do.
            let in_flight = self.gate.close();
            // Replaced with a sender whose receiver is already dropped: the old
            // sender goes with it, so the worker's `recv` disconnects and an
            // idle thread leaves without waiting to be told.
            let (dead_tx, dead_rx) = std::sync::mpsc::sync_channel::<QueuedJob>(0);
            drop(dead_rx);
            self.jobs = dead_tx;
            let Some(handle) = self.handle.take() else {
                return Ok(ShutdownOutcome::Joined);
            };
            if in_flight {
                // Dropping the handle detaches. The thread finishes its call,
                // fails to send the vector anywhere, and ends.
                drop(handle);
                return Ok(ShutdownOutcome::Detached);
            }
            match handle.join() {
                Ok(Ok(())) => Ok(ShutdownOutcome::Joined),
                Ok(Err(detail)) => Err(ConstellationError::ModelUnavailable { detail }),
                Err(_) => Err(ConstellationError::ModelUnavailable {
                    detail: "the inference thread panicked".to_string(),
                }),
            }
        }
    }

    impl Drop for InferenceWorker {
        fn drop(&mut self) {
            if self.control.is_some()
                && self.handle.is_some()
                && let Err(error) = self.cancel_and_join()
            {
                tracing::error!("cannot cancel owned inference worker on drop: {error}");
            }
        }
    }
}

/// The non-semantic build: a worker that cannot exist.
#[cfg(not(feature = "semantic-search"))]
mod imp {
    use super::*;

    pub struct InferenceWorker;

    impl InferenceWorker {
        /// Refuses **before** any thread is spawned — there is no engine to
        /// construct, so there is nothing a thread could do.
        pub fn spawn() -> Result<Self, ConstellationError> {
            Err(refuse_without_semantic_search())
        }

        /// Never observable: no worker of this kind is ever constructed.
        pub fn is_stopped(&self) -> bool {
            true
        }

        /// Never observable: no worker of this kind is ever constructed.
        pub fn is_in_call(&self) -> bool {
            false
        }

        /// Never observable: no worker of this kind is ever constructed.
        pub fn begin_batch(&self) -> BatchToken {
            BatchToken(1)
        }

        /// Never observable: no worker of this kind is ever constructed.
        pub fn current_batch(&self) -> BatchToken {
            BatchToken(1)
        }

        /// Never observable: no worker of this kind is ever constructed.
        pub fn submit(&self, _job: InferenceJob) -> SubmitOutcome {
            SubmitOutcome::WorkerStopped
        }

        /// Never observable: no worker of this kind is ever constructed.
        pub fn shutdown(self) -> Result<ShutdownOutcome, ConstellationError> {
            Ok(ShutdownOutcome::Joined)
        }
    }
}

/// The in-memory ready queue: distinct canonical keys, newest input per key.
///
/// # Why coalescing is structural, not timed
///
/// Membership is a **set of keys with a payload**, not a list of events. A
/// second notification for a key already present overwrites that key's input
/// and changes nothing else — so N rapid saves of one artifact admit one job
/// with the last body, and no number of events can grow the queue past the
/// number of distinct keys. Coalescing is a property of the data structure; a
/// timer is not involved and cannot be defeated by timing.
///
/// # Why overflow is not loss
///
/// [`Self::admit`] drops the newest key when the queue is full. That looks like
/// loss and is not: **the durable pending set lives in the manifest**, not
/// here. This queue is an accelerator over state that survives a crash, so a
/// key it declines is picked up by the next full scan. Nothing that reaches
/// admission is forgotten; nothing is double-queued.
///
/// # Not a permit
///
/// [`Self::admit`] never starts work and never releases anything. The worker
/// permit belongs to the `embed` call's return path — see the module docs.
#[derive(Debug, Clone)]
pub struct ReadyQueue {
    order: Vec<String>,
    inputs: std::collections::HashMap<String, std::sync::Arc<str>>,
    capacity: usize,
}

impl ReadyQueue {
    /// A queue of `capacity` distinct keys.
    pub fn new(capacity: usize) -> Self {
        Self {
            order: Vec::new(),
            inputs: std::collections::HashMap::new(),
            capacity,
        }
    }

    /// Admit `canonical_key` with `input_text`, coalescing with any earlier
    /// notification for the same key.
    ///
    /// Returns `true` if this key is now queued, `false` if the queue was full
    /// and declined it. A `false` is not a lost job: the manifest's durable
    /// pending still names the key.
    ///
    /// The text is `Arc<str>`, not `String`: a queued input is handed to an
    /// inference thread, and cloning the corpus once per queued job would make
    /// the queue's memory a function of the corpus rather than of the queue.
    pub fn admit(
        &mut self,
        canonical_key: impl Into<String>,
        input_text: impl Into<std::sync::Arc<str>>,
    ) -> bool {
        let key = canonical_key.into();
        let text = input_text.into();

        match self.inputs.get_mut(&key) {
            Some(existing) => {
                // Already queued: replace the stale input, keep the position.
                // This is the coalescing — the key is not re-appended, so the
                // queue does not grow on a repeat notification.
                *existing = text;
                true
            }
            None => {
                if self.order.len() >= self.capacity {
                    return false;
                }
                self.order.push(key.clone());
                self.inputs.insert(key, text);
                true
            }
        }
    }

    /// Take the next key and its current input, removing it from the queue.
    ///
    /// This is the **only** way work leaves the queue, so a key is admitted
    /// once per admission and runs once with the input it held at that moment.
    pub fn take_next(&mut self) -> Option<(String, std::sync::Arc<str>)> {
        let key = self.order.first()?.clone();
        let text = self.inputs.remove(&key)?;
        self.order.remove(0);
        Some((key, text))
    }

    /// Number of distinct keys held. This is bounded by `capacity` and by the
    /// number of distinct keys ever admitted — never by the number of events.
    pub fn len(&self) -> usize {
        self.order.len()
    }

    pub fn is_empty(&self) -> bool {
        self.order.is_empty()
    }

    /// Whether `canonical_key` is currently queued.
    pub fn contains(&self, canonical_key: &str) -> bool {
        self.inputs.contains_key(canonical_key)
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }
}

/// Signal an already-live runtime that something changed.
///
/// A live runtime observes the change and schedules its own capture. With no
/// runtime live this **persists nothing and returns `false`**: the canonical
/// Markdown is the durable truth, and the next capture finds the change
/// regardless. A dropped notification is therefore not lost work, which is
/// exactly why watchers need no durable queue of their own.
///
/// It takes no lock, opens no store, starts no thread, and starts no runtime.
/// A short CLI call to this is a no-op with a truthful meaning, not a daemon
/// kick-off.
///
/// # What it can and cannot reach
///
/// The registry is **process-local**. A mutation in another process — a CLI
/// command, a git hook, an editor — cannot signal a watcher, and this does not
/// pretend otherwise: what the watcher could miss, the
/// [`FULL_SCAN_PERIOD_MS`] clock finds.
///
/// Within one process, the reach depends entirely on whether a supervisor was
/// registered for that index, and today exactly one caller registers one:
/// `forgeplan watch --constellation`. `serve --auto-index` runs a single pass
/// and registers no runtime, and no MCP write handler calls this — so calling
/// it from an MCP handler today would return `false` and change nothing. That
/// is why the in-tree caller is the watcher's filesystem event, where a
/// supervisor provably exists. Anyone adding a second caller has to register
/// the supervisor for it to mean anything; the `false` return is what says so
/// rather than leaving it to be assumed.
///
/// The return value is the honest answer to "did anything receive this", not a
/// promise that the change was applied. A `false` means nobody was listening,
/// and the caller must not read it as "nothing changed".
pub fn mark_dirty(workspace: &std::path::Path) -> bool {
    let key = index_key(workspace);
    let Ok(registered) = registry().lock() else {
        // A poisoned registry mutex means another thread panicked while
        // registering. Reporting `false` is the truthful answer: this signal
        // reached nobody.
        return false;
    };
    match registered.get(&key).and_then(std::sync::Weak::upgrade) {
        Some(state) => {
            state.dirty.store(true, std::sync::atomic::Ordering::SeqCst);
            true
        }
        None => false,
    }
}

/// The key a workspace is registered under: its canonical physical index
/// root.
///
/// The **index**, not the workspace, because the index is what the owner lock
/// serialises. Two spellings that reach one physical index — a symlinked
/// checkout, a `.forgeplan` reached by two parents — are one index, and two
/// supervisors for it would be two publishers racing for one lock.
///
/// The workspace is canonicalised and the index directory joined onto it,
/// rather than the index directory being canonicalised: `lance/` does not
/// exist until the first bootstrap, so canonicalising it would make the key
/// depend on whether this index has been built yet, and `mark_dirty` would
/// then miss a workspace whose runtime is registered.
fn index_key(workspace: &std::path::Path) -> std::path::PathBuf {
    let workspace = workspace
        .canonicalize()
        .unwrap_or_else(|_| workspace.to_path_buf());
    workspace.join(super::facade::MaintainCapability::INDEX_DIR)
}

/// Registered runtimes, keyed by [`index_key`].
///
/// `Weak`, so a dropped supervisor deregisters itself rather than pinning a
/// runtime nobody can reach — and so [`MaintenanceSupervisor::registered`]
/// cannot resurrect a stopped one. The mutex is only ever held for a map
/// lookup and a flag store; no pass, capture or lock acquisition happens
/// inside it.
fn registry() -> &'static std::sync::Mutex<
    std::collections::BTreeMap<std::path::PathBuf, std::sync::Weak<SupervisorState>>,
> {
    static REGISTRY: std::sync::LazyLock<
        std::sync::Mutex<
            std::collections::BTreeMap<std::path::PathBuf, std::sync::Weak<SupervisorState>>,
        >,
    > = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::BTreeMap::new()));
    &REGISTRY
}

/// Immutable source and profile identity the requester wants the driver to
/// prove, captured before it asks for a new pass.
#[cfg(feature = "semantic-search")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadinessTarget {
    pub workspace_identity: String,
    pub source_digest: String,
    pub config_digest: String,
    pub profile_id: String,
}

/// Describe the held source in the digest and profile domain of its index.
#[cfg(feature = "semantic-search")]
pub async fn semantic_readiness_target(
    authorization: &super::authority::AuthorizedWorkspace,
    census: &super::capture::CanonicalSourceCapture,
    deadline: std::time::Instant,
) -> Result<ReadinessTarget, ConstellationError> {
    semantic_readiness_target_with_control(authorization, census, deadline, &DrainControl::never())
        .await
}

#[cfg(feature = "semantic-search")]
async fn semantic_readiness_target_with_control(
    authorization: &super::authority::AuthorizedWorkspace,
    census: &super::capture::CanonicalSourceCapture,
    deadline: std::time::Instant,
    control: &DrainControl,
) -> Result<ReadinessTarget, ConstellationError> {
    use super::capture::CaptureBudget;
    use super::read_selection::{DerivedIndexClass, classify_derived_index_at};
    let capability = authorization.maintenance_capability();
    let root = capability.opened_root()?;
    if !census.is_complete() || !census.matches_root(root) {
        return Err(ConstellationError::SourceUnavailable {
            detail: "readiness target does not match the authorized source".into(),
        });
    }
    let class = classify_derived_index_at(
        root,
        capability.workspace(),
        &CaptureBudget::until(deadline),
    )?;
    let (config_digest, source_digest, profile_id) = match class {
        DerivedIndexClass::Managed | DerivedIndexClass::Missing => {
            let resolved =
                resolve_authorized_profile_controlled(authorization, deadline, control).await?;
            let (config, source) =
                census.managed_digests(&resolved.profile.section_layout_fingerprint);
            (config, source, resolved.profile.profile_id())
        }
        DerivedIndexClass::LegacyV5 => {
            let source =
                crate::db::migrate::identity_v5_source_from_capture(census).map_err(|error| {
                    ConstellationError::SourceUnavailable {
                        detail: format!("v5 readiness source unavailable: {error}"),
                    }
                })?;
            let profile = crate::db::migrate::resolve_identity_profile_controlled(
                authorization.model_policy(),
                capability.workspace(),
                deadline,
                control,
            )
            .await
            .map_err(|error| {
                error
                    .downcast::<ConstellationError>()
                    .unwrap_or_else(|error| ConstellationError::ModelUnavailable {
                        detail: format!("v5 readiness profile unavailable: {error}"),
                    })
            })?;
            (
                census.config_digest().to_owned(),
                source.source_digest,
                profile.profile_digest,
            )
        }
        DerivedIndexClass::LegacyPreV5 => {
            return Err(ConstellationError::IndexProtocolMismatch {
                detail: "pre-v5 legacy index requires separately authorized migration".into(),
            });
        }
    };
    Ok(ReadinessTarget {
        workspace_identity: authorization.workspace_identity().to_owned(),
        source_digest,
        config_digest,
        profile_id,
    })
}

#[cfg(feature = "semantic-search")]
struct ReadyRequest {
    sequence: u64,
    authorization: super::authority::AuthorizedWorkspace,
    target: ReadinessTarget,
    deadline: std::time::Instant,
    reply: tokio::sync::oneshot::Sender<Result<SemanticSettle, ConstellationError>>,
}

/// One driver's acknowledgment for one accepted request, never an older pass.
#[cfg(feature = "semantic-search")]
pub struct ReadinessTicket {
    pub sequence: u64,
    deadline: std::time::Instant,
    reply: tokio::sync::oneshot::Receiver<Result<SemanticSettle, ConstellationError>>,
}

#[cfg(feature = "semantic-search")]
impl ReadinessTicket {
    pub async fn wait(self) -> Result<SemanticSettle, ConstellationError> {
        tokio::time::timeout_at(self.deadline.into(), self.reply)
            .await
            .map_err(|_| ConstellationError::IndexBusy {
                detail: "readiness ticket deadline expired".into(),
            })?
            .map_err(|_| ConstellationError::IndexBusy {
                detail: "readiness driver stopped".into(),
            })?
    }
}

#[cfg(feature = "semantic-search")]
fn readiness_matches(target: &ReadinessTarget, proof: &SemanticSettle) -> bool {
    match proof {
        SemanticSettle::Managed(proof) => {
            proof.workspace_identity == target.workspace_identity
                && proof.source_set_digest == target.source_digest
                && proof.config_digest == target.config_digest
                && proof.profile_id == target.profile_id
        }
        SemanticSettle::LegacyV5(proof) => {
            proof.workspace_identity() == target.workspace_identity
                && proof.source_digest() == target.source_digest
                && proof.config_digest() == target.config_digest
                && proof.profile_digest() == target.profile_id
        }
    }
}

/// One live runtime's mutable state, shared by every handle to it.
struct SupervisorState {
    /// The dirty bit [`mark_dirty`] sets and a pass clears.
    dirty: std::sync::atomic::AtomicBool,
    /// When the last pass ran. `None` until one has — a runtime that has never
    /// captured is immediately due for its first full scan.
    last_full_scan: std::sync::Mutex<Option<std::time::Instant>>,
    /// Bounded, coalescing work list. See [`ReadyQueue`] for why a decline
    /// here is not a loss.
    queue: std::sync::Mutex<ReadyQueue>,
    /// Until when the model is known unavailable. Re-probing a missing cache
    /// on every event turns a clear `unavailable` into a busy loop.
    #[cfg_attr(not(feature = "semantic-search"), allow(dead_code))]
    model_unavailable_until: std::sync::Mutex<Option<std::time::Instant>>,
    /// Held for the length of one drain. Set when a drain claims admission and
    /// cleared when it ends — including on cancellation — so "one inference at
    /// a time on this index" is a property of this flag rather than a comment.
    #[cfg(feature = "semantic-search")]
    draining: std::sync::atomic::AtomicBool,
    /// Serialises passes for this index, so a debounce batch, a 30-second
    /// timer and a signal cannot run two captures at once.
    pass_lock: tokio::sync::Mutex<()>,
    #[cfg(feature = "semantic-search")]
    tickets: std::sync::Mutex<std::collections::VecDeque<ReadyRequest>>,
    #[cfg(feature = "semantic-search")]
    ticket_sequence: std::sync::atomic::AtomicU64,
    #[cfg(feature = "semantic-search")]
    ticket_notify: tokio::sync::Notify,
    #[cfg(feature = "semantic-search")]
    driver_alive: std::sync::atomic::AtomicBool,
    #[cfg(feature = "semantic-search")]
    driver_identity: std::sync::Mutex<Option<String>>,
}

impl SupervisorState {
    fn new() -> Self {
        Self {
            dirty: std::sync::atomic::AtomicBool::new(false),
            last_full_scan: std::sync::Mutex::new(None),
            queue: std::sync::Mutex::new(ReadyQueue::new(READY_QUEUE_CAPACITY)),
            model_unavailable_until: std::sync::Mutex::new(None),
            #[cfg(feature = "semantic-search")]
            draining: std::sync::atomic::AtomicBool::new(false),
            pass_lock: tokio::sync::Mutex::new(()),
            #[cfg(feature = "semantic-search")]
            tickets: std::sync::Mutex::new(std::collections::VecDeque::new()),
            #[cfg(feature = "semantic-search")]
            ticket_sequence: std::sync::atomic::AtomicU64::new(0),
            #[cfg(feature = "semantic-search")]
            ticket_notify: tokio::sync::Notify::new(),
            #[cfg(feature = "semantic-search")]
            driver_alive: std::sync::atomic::AtomicBool::new(false),
            #[cfg(feature = "semantic-search")]
            driver_identity: std::sync::Mutex::new(None),
        }
    }
}

#[cfg(feature = "semantic-search")]
struct ReadinessDriverLease(std::sync::Arc<SupervisorState>);

#[cfg(feature = "semantic-search")]
impl Drop for ReadinessDriverLease {
    fn drop(&mut self) {
        self.0
            .driver_alive
            .store(false, std::sync::atomic::Ordering::Release);
        if let Ok(mut requests) = self.0.tickets.lock() {
            for request in requests.drain(..) {
                let _ = request.reply.send(Err(ConstellationError::IndexBusy {
                    detail: format!(
                        "readiness driver stopped before request {}",
                        request.sequence
                    ),
                }));
            }
        }
    }
}

/// What made a pass run, when it ran at all.
///
/// The distinction a caller needs: a **signalled** pass follows an observed
/// change and may legitimately be followed by an inference drain, while a
/// **full-scan** pass is the ceiling on how long a missed event can hide one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassTrigger {
    /// A change was signalled — [`mark_dirty`] or an explicit
    /// [`MaintenanceSupervisor::signal`].
    Signalled,
    /// [`FULL_SCAN_PERIOD_MS`] elapsed since the last pass.
    FullScan,
}

/// What one supervisor pass did.
#[derive(Debug, Clone, Default)]
pub struct SupervisorPass {
    /// `false` when nothing was due: no signal and no full scan elapsed. Every
    /// other field is then meaningless rather than zero, which is why `ran` is
    /// the first thing a caller checks.
    pub ran: bool,
    pub trigger: Option<PassTrigger>,
    /// The generation the pass published, or the one already published when
    /// it had nothing to commit.
    pub generation_id: String,
    pub commits: usize,
    /// Keys admitted into the ready queue by this pass.
    pub queued: usize,
    /// Keys the bounded queue declined. Not lost — the durable pending set in
    /// the manifest names them and the next full scan picks them up.
    pub declined: usize,
    /// Pending work recovery could not judge.
    pub gaps: Vec<(String, RecoveryGap)>,
}

/// A registered maintenance runtime for one physical index.
///
/// # What registering does and does not start
///
/// It publishes a signal other code in this process can reach, and it holds
/// the state a pass needs. It does **not** spawn a thread, does not construct
/// an engine, and does not begin capturing. The inference worker is created
/// lazily by [`Self::drain_inference`], and only when there is work to submit
/// — which is what keeps a short CLI call to [`mark_dirty`] a no-op rather
/// than a daemon kick-off.
///
/// # One per physical index
///
/// [`Self::register`] is idempotent: a second call for the same index returns
/// a handle onto the same state. Two supervisors for one index would be two
/// publishers racing for one owner lock, and the second would lose every pass
/// to `index_busy` for no gain.
#[derive(Clone)]
pub struct MaintenanceSupervisor {
    key: std::path::PathBuf,
    workspace: std::path::PathBuf,
    state: std::sync::Arc<SupervisorState>,
}

impl MaintenanceSupervisor {
    /// Register — or join — the runtime for `workspace`'s index.
    pub fn register(workspace: &std::path::Path) -> Self {
        let key = index_key(workspace);
        let workspace = workspace
            .canonicalize()
            .unwrap_or_else(|_| workspace.to_path_buf());
        let Ok(mut registered) = registry().lock() else {
            // A poisoned registry must not stop a watcher from running. This
            // supervisor is simply not reachable by `mark_dirty`, which is the
            // honest cost, not a reason to refuse to maintain.
            return Self {
                key,
                workspace,
                state: std::sync::Arc::new(SupervisorState::new()),
            };
        };
        if let Some(existing) = registered.get(&key).and_then(std::sync::Weak::upgrade) {
            return Self {
                key,
                workspace,
                state: existing,
            };
        }
        let state = std::sync::Arc::new(SupervisorState::new());
        registered.insert(key.clone(), std::sync::Arc::downgrade(&state));
        Self {
            key,
            workspace,
            state,
        }
    }

    /// The runtime already registered for `workspace`, if any.
    ///
    /// The lookup a caller that only wants to *use* a live runtime makes. It
    /// never registers: asking whether someone is listening must not be a way
    /// to start listening.
    pub fn registered(workspace: &std::path::Path) -> Option<Self> {
        let key = index_key(workspace);
        let registered = registry().lock().ok()?;
        let state = registered.get(&key).and_then(std::sync::Weak::upgrade)?;
        let workspace = workspace
            .canonicalize()
            .unwrap_or_else(|_| workspace.to_path_buf());
        Some(Self {
            key,
            workspace,
            state,
        })
    }

    /// Enqueue a new, bounded readiness request for this live driver.
    #[cfg(feature = "semantic-search")]
    pub fn request_ready(
        &self,
        authorization: super::authority::AuthorizedWorkspace,
        target: ReadinessTarget,
        deadline: std::time::Instant,
    ) -> Result<ReadinessTicket, ConstellationError> {
        use std::sync::atomic::Ordering;
        if std::time::Instant::now() >= deadline {
            return Err(ConstellationError::IndexBusy {
                detail: "readiness request deadline expired".into(),
            });
        }
        authorization
            .authorize(super::authority::Operation::CachedMaintenance)
            .map_err(|error| ConstellationError::SourceUnavailable {
                detail: error.to_string(),
            })?;
        if authorization.maintenance_capability().workspace() != self.workspace
            || authorization.workspace_identity() != target.workspace_identity
            || target.source_digest.is_empty()
            || target.config_digest.is_empty()
            || target.profile_id.is_empty()
        {
            return Err(ConstellationError::SourceUnavailable {
                detail: "readiness target does not match the authorized workspace".into(),
            });
        }
        let identity = self
            .state
            .driver_identity
            .lock()
            .map_err(|_| ConstellationError::Io {
                detail: "readiness driver identity lock poisoned".into(),
            })?;
        if identity.as_deref() != Some(target.workspace_identity.as_str()) {
            return Err(ConstellationError::SourceUnavailable {
                detail: "readiness driver has a different physical workspace".into(),
            });
        }
        let mut requests = self
            .state
            .tickets
            .lock()
            .map_err(|_| ConstellationError::Io {
                detail: "readiness request queue poisoned".into(),
            })?;
        if !self.state.driver_alive.load(Ordering::Acquire) {
            return Err(ConstellationError::IndexBusy {
                detail: "readiness driver is not running".into(),
            });
        }
        requests.retain(|request| !request.reply.is_closed());
        if requests.len() >= 64 {
            return Err(ConstellationError::IndexBusy {
                detail: "readiness request queue is full".into(),
            });
        }
        let sequence = self
            .state
            .ticket_sequence
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |value| {
                value.checked_add(1)
            })
            .map_err(|_| ConstellationError::IndexBusy {
                detail: "readiness sequence exhausted".into(),
            })?
            + 1;
        let (reply, receiver) = tokio::sync::oneshot::channel();
        requests.push_back(ReadyRequest {
            sequence,
            authorization,
            target,
            deadline,
            reply,
        });
        drop(requests);
        drop(identity);
        self.state.ticket_notify.notify_one();
        Ok(ReadinessTicket {
            sequence,
            deadline,
            reply: receiver,
        })
    }

    /// The workspace this runtime maintains.
    pub fn workspace(&self) -> &std::path::Path {
        &self.workspace
    }

    /// The physical index root this runtime is registered under.
    pub fn index_key(&self) -> &std::path::Path {
        &self.key
    }

    /// Whether a change has been signalled since the last pass consumed one.
    pub fn is_dirty(&self) -> bool {
        self.state.dirty.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Signal this runtime directly, for a caller already holding a handle.
    ///
    /// [`mark_dirty`] is the same operation through the registry; this is the
    /// in-handle form a watcher uses after registering.
    pub fn signal(&self) {
        self.state
            .dirty
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Whether the full-scan period has elapsed. A runtime that has never
    /// captured is due immediately.
    pub fn full_scan_due(&self) -> bool {
        let Ok(last) = self.state.last_full_scan.lock() else {
            return true;
        };
        match *last {
            None => true,
            Some(at) => {
                std::time::Instant::now().saturating_duration_since(at)
                    >= std::time::Duration::from_millis(FULL_SCAN_PERIOD_MS)
            }
        }
    }

    /// Distinct keys this runtime currently has queued.
    pub fn queued(&self) -> usize {
        self.state.queue.lock().map(|q| q.len()).unwrap_or(0)
    }

    /// Whether the model is inside its post-failure cooldown.
    pub fn model_in_cooldown(&self) -> bool {
        let Ok(until) = self.state.model_unavailable_until.lock() else {
            return false;
        };
        until.is_some_and(|at| std::time::Instant::now() < at)
    }

    /// Remove this runtime from the registry.
    ///
    /// Idempotent, and it only removes an entry that is still this runtime's:
    /// a handle to an old state cannot evict the runtime that replaced it.
    /// There is no parked worker here to stop — each drain spawns its own
    /// isolated worker and joins it before returning.
    pub fn unregister(&self) {
        let Ok(mut registered) = registry().lock() else {
            return;
        };
        if registered.get(&self.key).is_some_and(|weak| {
            weak.upgrade()
                .is_some_and(|s| std::sync::Arc::ptr_eq(&s, &self.state))
        }) {
            registered.remove(&self.key);
        }
    }

    /// Stop being reachable.
    ///
    /// The registry entry goes first, so a concurrent [`mark_dirty`] cannot
    /// hand work to a runtime that is stopping.
    ///
    /// The supervisor parks no worker between drains — each drain owns its
    /// isolated worker for the length of that drain and cancels and joins it
    /// before returning — so there is nothing here left to join or detach,
    /// and the outcome is always [`ShutdownOutcome::Joined`].
    #[cfg(feature = "semantic-search")]
    pub fn shutdown(self) -> Result<ShutdownOutcome, ConstellationError> {
        self.unregister();
        Ok(ShutdownOutcome::Joined)
    }

    /// Stop being reachable. Feature-off has no worker to join.
    #[cfg(not(feature = "semantic-search"))]
    pub fn shutdown(self) -> Result<ShutdownOutcome, ConstellationError> {
        self.unregister();
        Ok(ShutdownOutcome::Joined)
    }

    /// Wait until no capture pass owns this runtime's storage commits.
    ///
    /// The wait is on the same per-runtime lock [`Self::capture_pass`] takes,
    /// so it is exact: when this returns, either no pass had started, or the
    /// one that had has published and released its commits.
    ///
    /// # Why shutdown needs it
    ///
    /// [`Self::shutdown`] removes the registry entry. Doing that while a pass
    /// is between "stage written" and "CURRENT replaced" releases publication
    /// ownership underneath a writer: the next process can take the owner
    /// lock and publish from the same index root while this pass is still
    /// committing. That is the split-brain the owner protocol exists to
    /// prevent, and it is invisible — both publishers succeed and the last
    /// one wins.
    ///
    /// It is `async` because the wait has to suspend: blocking a runtime thread
    /// on a `tokio::sync::Mutex` is how a shutdown deadlocks its own executor.
    /// It is **not** a timeout. A pass that hangs must be waited on rather than
    /// abandoned — abandoning it is exactly the ownership release above — and
    /// the caller's own bounded scope (the process exiting) is what bounds the
    /// wait from the outside.
    pub async fn pass_finished(&self) {
        let _pass = self.state.pass_lock.lock().await;
    }

    /// One maintenance pass, if one is due.
    ///
    /// Runs [`super::facade::maintain_index`] and then re-derives the work
    /// list from what a previous process left behind
    /// ([`recover_pending`]), admitting it into the bounded queue.
    ///
    /// # Why it can decline to run
    ///
    /// Not dirty and not due returns immediately with `ran: false`. That is
    /// what makes it safe to call on every watcher tick: the alternative — a
    /// capture per tick — would capture the whole corpus several times a
    /// second to notice nothing.
    ///
    /// # Lock discipline
    ///
    /// The owner and the workspace lock are taken and released by
    /// `maintain_index` exactly as they are everywhere else. This function
    /// holds neither; its own lock is per-runtime and serialises passes for
    /// this index so a signal, a timer and a debounce batch cannot overlap.
    pub async fn capture_pass(
        &self,
        capability: &super::facade::MaintainCapability,
        capture_limits: super::capture::CaptureLimits,
        deadline: std::time::Instant,
    ) -> Result<SupervisorPass, ConstellationError> {
        let _pass = self.state.pass_lock.lock().await;

        let signalled = self
            .state
            .dirty
            .swap(false, std::sync::atomic::Ordering::SeqCst);
        let due = self.full_scan_due();
        if !signalled && !due {
            return Ok(SupervisorPass::default());
        }
        let trigger = if signalled {
            PassTrigger::Signalled
        } else {
            PassTrigger::FullScan
        };

        let (view, outcome) =
            super::facade::maintain_index(capability, capture_limits, deadline).await?;

        // The clock moves on success only. A failed pass leaves the runtime
        // due, so the next tick retries rather than waiting a full period for
        // a failure that may already be over.
        if let Ok(mut last) = self.state.last_full_scan.lock() {
            *last = Some(std::time::Instant::now());
        }

        let (queued, declined, gaps) = self.recover(capability, deadline).await?;

        Ok(SupervisorPass {
            ran: true,
            trigger: Some(trigger),
            generation_id: view.manifest.generation_id.clone(),
            commits: outcome.commits.len(),
            queued,
            declined,
            gaps,
        })
    }

    /// Re-derive the durable work list and admit it into the queue.
    ///
    /// Returns `(queued, declined, gaps)`. The gaps are **reported, never
    /// dropped**: a pending job whose eligibility cannot be decided is a fact
    /// about the index, and a caller that showed only the admitted list would
    /// be presenting a partial answer as a complete one.
    async fn recover(
        &self,
        capability: &super::facade::MaintainCapability,
        deadline: std::time::Instant,
    ) -> Result<(usize, usize, Vec<(String, RecoveryGap)>), ConstellationError> {
        use super::capture::{
            CaptureBudget, CaptureLimits, CaptureRequest, FilesystemSupport,
            capture_source_at_with_budget,
        };
        use super::publisher::RootedIndexPublisher;
        let remaining = deadline
            .checked_duration_since(std::time::Instant::now())
            .ok_or_else(|| ConstellationError::IndexBusy {
                detail: "pending recovery deadline expired".into(),
            })?;
        let root = capability.opened_root()?;
        let owner = RootedIndexPublisher::acquire(root, capability.workspace(), remaining)?;
        let guard = crate::workspace::lock::acquire_rooted_workspace_lock(&owner, deadline)
            .await
            .map_err(|error| ConstellationError::Io {
                detail: error.to_string(),
            })?;
        let Some((descriptor, manifest)) = owner.current()? else {
            return Ok((0, 0, Vec::new()));
        };
        manifest.require_addressable()?;
        if manifest.pending_jobs.is_empty() {
            return Ok((0, 0, Vec::new()));
        }
        let manifest = std::sync::Arc::new(manifest);
        let request =
            CaptureRequest::new(capability.workspace()).with_published_manifest(manifest.clone());
        let captured = capture_source_at_with_budget(
            &request,
            CaptureLimits::default(),
            &mut CaptureBudget::until(deadline),
            root,
            &descriptor.checkout_id,
            descriptor.index_epoch,
            FilesystemSupport::Supported,
        )
        .await?;
        if !captured.is_complete()
            || captured.source_set_digest != descriptor.source_set_digest
            || captured.config_digest != descriptor.config_digest
            || owner.current()?.as_ref().map(|(current, _)| current) != Some(&descriptor)
        {
            return Err(ConstellationError::SourceUnavailable {
                detail: "pending recovery capture does not match CURRENT".into(),
            });
        }
        let (jobs, gaps) = recover_pending(&manifest, &captured, captured.body_prefix_chars);
        drop(guard);

        let mut queued = 0usize;
        let mut declined = 0usize;
        {
            let Ok(mut queue) = self.state.queue.lock() else {
                return Err(ConstellationError::Io {
                    detail: "the runtime ready queue is poisoned; the work list cannot be updated"
                        .to_string(),
                });
            };
            for job in jobs {
                if queue.admit(job.job.canonical_key.clone(), job.input_text) {
                    queued += 1;
                } else {
                    declined += 1;
                }
            }
        }
        Ok((queued, declined, gaps))
    }

    /// Drain the queued work through admission → worker → completion.
    ///
    /// Returns `Ok(None)` when the drain was skipped without an error: the
    /// model is inside its post-failure cooldown. `Ok(None)` is not a failure
    /// and not a silent success — the caller reports "no drain" and the next
    /// pass tries again.
    ///
    /// # Why this does not gate on an empty queue
    ///
    /// The queue records what **recovery** found outstanding; the drain's own
    /// first phase re-derives eligibility from the captured rows and mints jobs
    /// for anything still owed. A runtime whose queue is empty can therefore
    /// still have work — a workspace that has never been embedded has none of
    /// either. Gating on the queue would make the first embedding in a
    /// workspace unreachable, which is the whole reason the caller asks.
    /// Deciding *when* to call is the caller's job, and the caller's evidence
    /// (a signal, or recovered work) is what this reports back.
    ///
    /// # The model is never fetched here
    ///
    /// The worker is [`InferenceWorker::spawn_resolved`] over a profile the
    /// caller already resolved from the cache, so a cache that is not there is
    /// `ModelUnavailable` and the cooldown starts. A watch event, a serve tick
    /// and a git hook therefore never begin a download, and they do not
    /// re-probe for one every [`MODEL_UNAVAILABLE_COOLDOWN_MS`] either.
    ///
    /// # One worker, one call
    ///
    /// Each drain spawns its own isolated worker for this invocation's
    /// deadline and cancels and joins it before returning; nothing is parked
    /// between drains. A drain that arrives while another is running finds
    /// the `draining` flag set and skips — which is what makes "one inference
    /// at a time on this index" a property of the flag rather than a comment.
    ///
    /// # `control`
    ///
    /// The host's authority over this drain's waiting. A stop or a due control
    /// scan ends the drain through [`DrainControl`]; the batch is abandoned,
    /// the outstanding jobs stay durably pending, and nothing is recorded
    /// failed. A caller with no loop to serve passes [`DrainControl::never`]
    /// and is bounded by `deadline` alone.
    #[cfg(feature = "semantic-search")]
    pub async fn drain_inference(
        &self,
        capability: &super::facade::MaintainCapability,
        model_name: &str,
        resolved: &super::jobs::ResolvedProfile,
        deadline: std::time::Instant,
        control: &DrainControl,
    ) -> Result<Option<super::facade::EmbeddingQueueOutcome>, ConstellationError> {
        if self.model_in_cooldown() {
            return Ok(None);
        }
        // The permit is the flag, not a counter that could disagree with
        // reality: a second caller that arrives mid-drain finds it set and
        // returns instead of building a second engine to run beside the first.
        if self
            .state
            .draining
            .compare_exchange(
                false,
                true,
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
            )
            .is_err()
        {
            return Ok(None);
        }
        // Cancellation drops this future without reaching its normal epilogue.
        // Release admission on every exit, including unwind and cancellation.
        struct DrainReset<'a>(&'a std::sync::atomic::AtomicBool);
        impl Drop for DrainReset<'_> {
            fn drop(&mut self) {
                self.0.store(false, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let _drain_reset = DrainReset(&self.state.draining);
        let mut worker = InferenceWorker::spawn_isolated_resolved(model_name, resolved, deadline)?;
        let result = super::facade::drain_embedding_queue(
            capability,
            &resolved.profile,
            &mut worker,
            deadline,
            control,
        )
        .await;
        match &result {
            // Whatever the drain managed, the in-memory list is now stale: the
            // durable pending set in the manifest is what the next pass reads.
            // Keeping it would re-submit keys that already published.
            Ok(_) | Err(ConstellationError::ModelUnavailable { .. }) => self.clear_queue(),
            _ => {}
        }
        if matches!(result, Err(ConstellationError::ModelUnavailable { .. })) {
            self.note_model_unavailable();
        }
        worker.cancel_and_join()?;
        result.map(Some)
    }

    /// Start the post-failure cooldown.
    #[cfg(feature = "semantic-search")]
    fn note_model_unavailable(&self) {
        if let Ok(mut until) = self.state.model_unavailable_until.lock() {
            *until = Some(
                std::time::Instant::now()
                    + std::time::Duration::from_millis(MODEL_UNAVAILABLE_COOLDOWN_MS),
            );
        }
    }

    /// Drop the in-memory work list. The durable pending set is unaffected.
    #[cfg(feature = "semantic-search")]
    fn clear_queue(&self) {
        if let Ok(mut queue) = self.state.queue.lock() {
            *queue = ReadyQueue::new(READY_QUEUE_CAPACITY);
        }
    }
}

#[cfg(test)]
mod queue_tests {
    use super::ReadyQueue;
    use crate::constellation::runtime::READY_QUEUE_CAPACITY;
    fn rooted_test_capability(
        workspace: &std::path::Path,
    ) -> crate::constellation::facade::MaintainCapability {
        let canonical = workspace.canonicalize().unwrap();
        let mut budget = crate::constellation::capture::CaptureBudget::default();
        let opened = crate::constellation::source_root::OpenedSourceRoot::open_registered(
            &canonical,
            &mut budget,
        )
        .unwrap();
        crate::constellation::facade::MaintainCapability::from_opened_root(canonical, opened)
            .unwrap()
    }

    /// L14 — five notifications for one key admit **once**.
    ///
    /// Breaks if coalescing is by timing rather than structure: a
    /// timer-driven design admits five. Breaks if a repeat appends to the
    /// order vector: `len()` becomes 5.
    #[test]
    fn five_notifications_for_one_key_admit_once_with_the_newest_input() {
        let mut q = ReadyQueue::new(READY_QUEUE_CAPACITY);
        for i in 0..5 {
            assert!(
                q.admit("PRD-001", format!("body {i}")),
                "admission {i} must succeed"
            );
        }
        assert_eq!(q.len(), 1, "five events for one key must leave one entry");

        let (key, text) = q.take_next().expect("the key must be queued exactly once");
        assert_eq!(key, "PRD-001");
        assert_eq!(
            text.as_ref(),
            "body 4",
            "the queued input must be the newest one, not the first"
        );
        assert!(q.is_empty(), "taking the only key must empty the queue");
    }

    /// The queue is O(distinct keys), never O(events).
    ///
    /// Breaks if any notification appends: 100 events would leave 100 entries.
    #[test]
    fn a_hundred_notifications_over_ten_keys_leave_at_most_ten_entries() {
        let mut q = ReadyQueue::new(READY_QUEUE_CAPACITY);
        for i in 0..100 {
            let key = format!("PRD-{:03}", i % 10);
            assert!(q.admit(key, format!("revision {i}")));
        }
        assert_eq!(
            q.len(),
            10,
            "queue size must track distinct keys, not notifications"
        );
    }

    /// Full queue: the newest key is declined, and everything already queued is
    /// intact and still drainable. **None is lost** — the declined key remains
    /// named in the durable manifest and is recovered by the next full scan.
    ///
    /// Breaks if admission overwrites or evicts an existing key: the first key
    /// would be missing from the drain.
    #[test]
    fn a_full_queue_declines_the_next_key_and_loses_nothing_already_queued() {
        let cap = 4;
        let mut q = ReadyQueue::new(cap);
        for i in 0..cap {
            assert!(q.admit(format!("PRD-{i}"), "body"));
        }
        assert_eq!(q.len(), cap);

        let admitted = q.admit("PRD-OVERFLOW", "body");
        assert!(!admitted, "a full queue must decline rather than grow");
        assert_eq!(
            q.len(),
            cap,
            "a declined admission must not change the size"
        );

        // Everything already queued drains, in order, unmodified.
        for i in 0..cap {
            let (key, text) = q.take_next().expect("a queued key must be drainable");
            assert_eq!(key, format!("PRD-{i}"), "queued keys keep their order");
            assert_eq!(text.as_ref(), "body");
        }
        assert!(q.is_empty());

        // The declined key is still admissible once there is room: nothing was
        // forgotten, only deferred.
        assert!(
            q.admit("PRD-OVERFLOW", "body"),
            "a declined key must be admissible later"
        );
    }

    /// Two keys interleave and coalesce independently.
    ///
    /// Breaks if the queue conflates keys, or if replacing one key's input
    /// disturbs another's.
    #[test]
    fn keys_coalesce_independently_and_keep_admission_order() {
        let mut q = ReadyQueue::new(READY_QUEUE_CAPACITY);
        assert!(q.admit("PRD-A", "a1"));
        assert!(q.admit("PRD-B", "b1"));
        assert!(q.admit("PRD-A", "a2"));
        assert!(q.contains("PRD-A"));
        assert_eq!(q.len(), 2);

        let (k1, t1) = q.take_next().unwrap();
        assert_eq!((k1.as_str(), &*t1), ("PRD-A", "a2"));
        let (k2, t2) = q.take_next().unwrap();
        assert_eq!((k2.as_str(), &*t2), ("PRD-B", "b1"));
    }

    /// `mark_dirty` with no live runtime persists nothing and starts nothing.
    ///
    /// Asserts the honest answer rather than a mock: nothing registered this
    /// workspace, so the truthful report is `false`, and a caller must not
    /// read it as work being scheduled.
    #[test]
    fn mark_dirty_with_no_live_runtime_reports_no_runtime() {
        let absent = tempfile::TempDir::new().unwrap();
        assert!(
            !crate::constellation::runtime::mark_dirty(absent.path()),
            "with no live runtime there is nothing to signal, and the report must say so"
        );
    }

    /// A registered runtime is reachable by name and only by its own index.
    ///
    /// The registry is the whole of what `mark_dirty` can reach, so this is the
    /// behaviour the "no automatic download / no phantom runtime" claim rests
    /// on: registration makes a signal land, unregistration makes it stop
    /// landing, and a different workspace is never reached.
    #[test]
    fn a_registered_runtime_receives_a_signal_and_stops_receiving_it_when_unregistered() {
        use crate::constellation::runtime::{MaintenanceSupervisor, mark_dirty};

        let mine = tempfile::TempDir::new().unwrap();
        let theirs = tempfile::TempDir::new().unwrap();

        assert!(
            !mark_dirty(mine.path()),
            "before registration nothing is reachable"
        );

        let supervisor = MaintenanceSupervisor::register(mine.path());
        assert!(
            mark_dirty(mine.path()),
            "a registered runtime must be reachable"
        );
        assert!(
            supervisor.is_dirty(),
            "the signal must land on the runtime that was registered"
        );
        assert!(
            !mark_dirty(theirs.path()),
            "one index's runtime must not receive another's signal"
        );

        // The lookup a caller that only wants to *use* a live runtime makes
        // finds it by name — and a neighbouring path is not it.
        assert!(
            MaintenanceSupervisor::registered(mine.path()).is_some(),
            "a registered runtime must be findable by name"
        );
        assert!(
            MaintenanceSupervisor::registered(&mine.path().join("nested-not-required")).is_none(),
            "an unregistered path must not resolve to a runtime by proximity"
        );

        supervisor.unregister();
        assert!(
            !mark_dirty(mine.path()),
            "an unregistered runtime must stop receiving signals"
        );
        assert!(
            MaintenanceSupervisor::registered(mine.path()).is_none(),
            "unregistration must remove the runtime, not just hide it"
        );
    }

    /// Two registrations for one index share one runtime.
    ///
    /// Breaks if `register` always constructs: the second handle would be a
    /// second publisher for one owner lock, and every pass would collide with
    /// the first as `index_busy`.
    #[test]
    fn registering_one_index_twice_yields_one_runtime() {
        use crate::constellation::runtime::MaintenanceSupervisor;

        let tmp = tempfile::TempDir::new().unwrap();
        let first = MaintenanceSupervisor::register(tmp.path());
        let second = MaintenanceSupervisor::register(tmp.path());
        assert_eq!(
            first.index_key(),
            second.index_key(),
            "both handles name the same physical index"
        );

        first.signal();
        assert!(
            second.is_dirty(),
            "a signal through one handle must be visible to the other — they are one runtime"
        );
        second.unregister();
    }

    /// The host maintains **the capability's** workspace, never a directory it
    /// inferred for itself.
    ///
    /// This is what makes an explicit `workspace: Y` work while the server runs
    /// in X: the host has no other source of truth to pick up, so there is no
    /// path by which it can end up watching X.
    #[tokio::test]
    async fn the_host_watches_the_capabilitys_workspace_and_not_a_directory_it_inferred() {
        use crate::constellation::runtime::{MaintenanceHost, ReportSink};

        // Another test in this binary may have stopped admission
        // process-wide; a startup pass that refused for that reason would look
        // exactly like a host defect.
        crate::constellation::facade::resume_admission();

        let (target, sibling) = two_workspaces();
        // Canonical, as every production caller spells it: `TempDir` lands
        // under the `/var` alias on macOS, and the assertion below is about
        // WHICH workspace the host watches, not about it rewriting the
        // spelling it was handed.
        let capability = rooted_test_capability(target.path());
        let host = MaintenanceHost::start(capability, ReportSink::Foreground)
            .await
            .expect("the target has artifact directories");

        assert_eq!(
            host.workspace(),
            target.path().canonicalize().unwrap(),
            "the host must watch the workspace its capability names"
        );
        assert_ne!(
            host.workspace(),
            sibling.path().canonicalize().unwrap(),
            "and must not have fallen back to the other workspace"
        );
        host.shutdown().await.expect("a clean shutdown");
    }

    /// Two hosts on one index are one runtime, not two publishers.
    ///
    /// The observable is the registry: a signal through either handle reaches
    /// the other. If it did not, the second host would capture and publish on
    /// its own schedule and the two would fight for one owner lock — the
    /// split-brain the single-supervisor registry exists to prevent.
    #[tokio::test]
    async fn two_hosts_for_one_index_share_one_supervisor() {
        use crate::constellation::runtime::{MaintenanceHost, MaintenanceSupervisor, ReportSink};

        crate::constellation::facade::resume_admission();

        let (target, _sibling) = two_workspaces();
        let capability = rooted_test_capability(target.path());
        let first = MaintenanceHost::start(capability.clone(), ReportSink::Foreground)
            .await
            .expect("the target has artifact directories");
        let second = MaintenanceHost::start(capability, ReportSink::Foreground)
            .await
            .expect("the target has artifact directories");

        let supervisor = MaintenanceSupervisor::registered(first.workspace())
            .expect("a running host keeps its runtime registered");
        supervisor.signal();
        assert!(
            supervisor.is_dirty(),
            "the signal must survive: one index, one runtime, one dirty bit"
        );

        first.shutdown().await.expect("clean");
        second.shutdown().await.expect("clean");
    }

    /// A workspace with no artifact directories gets **no** host.
    ///
    /// A host that started anyway would watch nothing, publish nothing, and
    /// report success — which reads exactly like "maintenance is running" while
    /// nothing keeps the index current.
    #[tokio::test]
    async fn a_workspace_with_no_artifact_directories_refuses_to_start_a_host() {
        use crate::constellation::runtime::{MaintenanceHost, ReportSink};

        let tmp = tempfile::TempDir::new().unwrap();
        let capability = rooted_test_capability(tmp.path());
        // Pattern-match rather than `expect_err`: a `Debug` bound on
        // `MaintenanceHost` would exist only to satisfy this assertion.
        let Err(err) = MaintenanceHost::start(capability, ReportSink::Foreground).await else {
            panic!("a workspace with no artifact directories must refuse to start a host");
        };
        assert!(
            err.to_string().contains("artifact directories"),
            "the refusal must name what is missing: {err}"
        );
    }

    /// `pass_finished` really waits: it cannot be acquired while a pass holds
    /// the runtime, and it is free once no pass does.
    ///
    /// This is the property shutdown depends on. If it returned immediately, a
    /// host could unregister its supervisor while a pass was between staging
    /// and publishing, and the next process's publisher would take the owner
    /// lock on an index this one was still committing to.
    #[tokio::test]
    async fn pass_finished_waits_for_a_pass_that_owns_storage_commits() {
        use crate::constellation::runtime::MaintenanceSupervisor;
        use std::sync::Arc;

        let tmp = tempfile::TempDir::new().unwrap();
        let supervisor = MaintenanceSupervisor::register(tmp.path());

        // Nothing running: the wait completes immediately.
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            supervisor.pass_finished(),
        )
        .await
        .expect("with no pass in flight the wait must not block");

        // A pass holding the runtime blocks it, and the block is released when
        // the pass lets go.
        //
        // The lock held here is the supervisor's OWN `pass_lock` — the one
        // `capture_pass` takes and `pass_finished` waits on. A stand-in mutex
        // would let the assertion pass for the wrong reason: the wait would
        // be unblocked immediately, so "the waiter is blocked" would be testing
        // nothing.
        let held = Arc::clone(&supervisor.state);
        let pass = tokio::spawn(async move {
            let _guard = held.pass_lock.lock().await;
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        });
        // Give the task a moment to take the lock the pass models.
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;

        let waiter = {
            let supervisor = supervisor.clone();
            tokio::spawn(async move { supervisor.pass_finished().await })
        };
        // The waiter must still be blocked: the pass owns the runtime. Poll the
        // task rather than handing the handle to `timeout` — a timeout that
        // expires still consumed it, and the second await below needs it.
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert!(
            !waiter.is_finished(),
            "shutdown must not be able to proceed while a pass owns the commits"
        );
        let _ = pass.await;
        tokio::time::timeout(std::time::Duration::from_secs(5), waiter)
            .await
            .expect("the wait must complete once the pass releases")
            .expect("the waiter task must not panic");

        supervisor.unregister();
    }

    /// Two real workspaces, both with artifact directories, so a test can
    /// prove which one a host picked.
    fn two_workspaces() -> (tempfile::TempDir, tempfile::TempDir) {
        let make = || {
            let tmp = tempfile::TempDir::new().unwrap();
            // `/var` is a symlink to `/private/var` on macOS; a host minted a
            // capability for the alias would refuse its own index root.
            let root = tmp.path().canonicalize().unwrap();
            for dir in crate::workspace::ARTIFACT_DIRS {
                std::fs::create_dir_all(root.join(dir)).unwrap();
            }
            std::fs::write(
                root.join("prds").join("PRD-001-auth.md"),
                "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Auth\n---\n\nBody.\n",
            )
            .unwrap();
            tmp
        };
        (make(), make())
    }

    /// A runtime that has never captured is immediately due, and a signal is
    /// what makes the *next* pass a signalled one rather than a scan.
    ///
    /// This is the coalescing the full-scan clock exists to complement: many
    /// signals before a pass still produce one signalled pass.
    #[tokio::test]
    async fn an_unchanged_runtime_skips_its_pass_and_a_signalled_one_runs() {
        use crate::constellation::runtime::{MaintenanceSupervisor, PassTrigger};

        // Another test in this binary may have exercised the shutdown path,
        // which stops admission process-wide; a pass that refused for that
        // reason would look exactly like a supervisor defect.
        crate::constellation::facade::resume_admission();

        let tmp = tempfile::TempDir::new().unwrap();
        // Canonicalised for the same reason `two_workspaces` is: `/var` is an
        // alias on macOS and the durability barrier refuses it.
        let root = tmp.path().canonicalize().unwrap();
        for dir in crate::workspace::ARTIFACT_DIRS {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(
            root.join("prds").join("PRD-001-auth.md"),
            "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Auth\n---\n\nBody.\n",
        )
        .unwrap();
        let supervisor = MaintenanceSupervisor::register(&root);
        let capability = rooted_test_capability(&root);
        let deadline = || std::time::Instant::now() + std::time::Duration::from_secs(120);

        assert!(
            supervisor.full_scan_due(),
            "a runtime that has never captured must be due immediately"
        );

        // First pass bootstraps whatever is there and marks itself scanned.
        let first = supervisor
            .capture_pass(
                &capability,
                crate::constellation::capture::CaptureLimits::default(),
                deadline(),
            )
            .await
            .expect("the first pass must run");
        assert!(first.ran);
        assert_eq!(first.trigger, Some(PassTrigger::FullScan));
        assert!(
            !supervisor.full_scan_due(),
            "a runtime that just captured is not due again until the period elapses"
        );

        // Nothing signalled, nothing due: the pass declines rather than
        // re-capturing the corpus on every watcher tick.
        let quiet = supervisor
            .capture_pass(
                &capability,
                crate::constellation::capture::CaptureLimits::default(),
                deadline(),
            )
            .await
            .expect("a declined pass is not an error");
        assert!(
            !quiet.ran,
            "an unchanged runtime must not capture again on the next tick"
        );

        // A signal produces exactly one signalled pass, no matter how many
        // signals arrived.
        supervisor.signal();
        supervisor.signal();
        supervisor.signal();
        assert!(supervisor.is_dirty());
        let signalled = supervisor
            .capture_pass(
                &capability,
                crate::constellation::capture::CaptureLimits::default(),
                deadline(),
            )
            .await
            .expect("a signalled pass must run");
        assert!(signalled.ran);
        assert_eq!(
            signalled.trigger,
            Some(PassTrigger::Signalled),
            "three signals coalesce into one signalled pass"
        );
        assert!(
            !supervisor.is_dirty(),
            "the pass must consume the signal it acted on"
        );

        // …and the one after that is quiet again.
        let after = supervisor
            .capture_pass(
                &capability,
                crate::constellation::capture::CaptureLimits::default(),
                deadline(),
            )
            .await
            .expect("a declined pass is not an error");
        assert!(!after.ran);

        supervisor.unregister();
    }
}

/// Why a pending job was **not** re-scheduled.
///
/// A gap is never a silent success. Each variant names what could not be
/// decided, so the caller can report it rather than presenting a shorter work
/// list as a complete one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecoveryGap {
    /// The job names a canonical key the fresh capture does not contain.
    ///
    /// The source was deleted, renamed, or its identity moved between the
    /// published generation and this capture. Reported as
    /// [`DiagnosticCode::SourceChanged`] rather than a bespoke "vanished"
    /// code: **the source changed under the job** is the accurate statement,
    /// and a new variant would encode a conclusion the data cannot support —
    /// nothing here distinguishes a tombstone from a rename.
    NoCaptureEntry { code: DiagnosticCode },
    /// The input cannot be rebuilt, or the captured binding no longer
    /// matches the durable job. Changed work needs a fresh admission.
    Unjudgeable { reason: String },
}

/// Re-schedule the pending work a previous process left behind, by
/// reconciling the published manifest against a **fresh capture**.
///
/// Returns the jobs to admit and the gaps that were not admitted.
///
/// # Why this is a reconciliation and not a replay
///
/// `GenerationManifest.pending_jobs` (`manifest.rs:84`) is a record of what
/// *may* have been outstanding, not a record of what was. Nothing in
/// [`super::jobs::EmbeddingJob`] says whether its result reached the index —
/// so a stored flag cannot be trusted even if one existed. Ready state lives on
/// the captured row (`capture.rs:198`), and eligibility is recomputed from
/// [`jobs::eligibility_for`] against the current capture.
///
/// That is what makes *"a killed in-flight job returns as pending, never
/// ready"* true **by construction**: an unpublished result cannot be mistaken
/// for a published one, because readiness is never read from the manifest.
///
/// - `Current` — already published. **Not admitted**; admitting would
///   resurrect a vector over newer content.
/// - `Eligible` with an identical binding — admitted with its original job,
///   subject to retry delay. A changed binding is reported as a gap.
/// - `CannotJudge` — **not admitted**, reported as [`RecoveryGap::Unjudgeable`].
pub fn recover_pending(
    manifest: &super::manifest::GenerationManifest,
    capture: &super::capture::CapturedSourceView,
    body_prefix_chars: usize,
) -> (Vec<InferenceJob>, Vec<(String, RecoveryGap)>) {
    let mut admitted = Vec::new();
    let mut gaps = Vec::new();

    if let Err(error) = manifest
        .validate_pending_jobs()
        .and_then(|()| manifest.validate_vector_repair())
    {
        let reason = format!("pending jobs or vector repair progress are malformed: {error}");
        for (parent_key, group) in &manifest.pending_jobs {
            if group.inputs.is_empty() {
                gaps.push((
                    parent_key.clone(),
                    RecoveryGap::Unjudgeable {
                        reason: reason.clone(),
                    },
                ));
            } else {
                for key in group.inputs.keys() {
                    gaps.push((
                        key.clone(),
                        RecoveryGap::Unjudgeable {
                            reason: reason.clone(),
                        },
                    ));
                }
            }
        }
        return (admitted, gaps);
    }

    for (parent_key, group) in &manifest.pending_jobs {
        let parent_key = parent_key.as_str();
        for (input_key, job) in &group.inputs {
            let key = input_key.as_str();
            if key == parent_key
                && manifest.vector_repair_v1.as_ref().is_some_and(|repair| {
                    repair.state == super::manifest::VectorRepairState::Quarantined
                        && repair.members.contains_key(key)
                })
            {
                gaps.push((
                    key.to_string(),
                    RecoveryGap::Unjudgeable {
                        reason: "vector repair members require the repair-scoped worker"
                            .to_string(),
                    },
                ));
                continue;
            }
            let input_text = if key == parent_key {
                let Some(artifact) = capture.artifact(key) else {
                    gaps.push((
                        key.to_string(),
                        RecoveryGap::NoCaptureEntry {
                            code: DiagnosticCode::SourceChanged,
                        },
                    ));
                    continue;
                };
                // `ParsedArtifact::embedding_input` (`capture.rs:179`) — the
                // accessor the facade and every other reader already use.
                artifact.embedding_input(body_prefix_chars)
            } else {
                let Some(section) = capture.section(key) else {
                    gaps.push((
                        key.to_string(),
                        RecoveryGap::NoCaptureEntry {
                            code: DiagnosticCode::SourceChanged,
                        },
                    ));
                    continue;
                };
                if section.parent_key != parent_key {
                    gaps.push((
                        key.to_string(),
                        RecoveryGap::Unjudgeable {
                            reason: format!(
                                "captured section `{key}` belongs to `{}`, not `{parent_key}`",
                                section.parent_key
                            ),
                        },
                    ));
                    continue;
                }
                // The shared builder uses this capture's layout; a section
                // input is never re-clipped by the artifact prefix budget.
                match capture.section_input(section) {
                    Ok(text) => text,
                    Err(error) => {
                        gaps.push((
                            key.to_string(),
                            RecoveryGap::Unjudgeable {
                                reason: format!(
                                    "the section input cannot be built under layout {}: {error}",
                                    capture.layout.fingerprint()
                                ),
                            },
                        ));
                        continue;
                    }
                }
            };

            // The binding is rebuilt from the fresh capture and the parent
            // recorded by the group. It is never read from the manifest.
            let Some(entry) = capture
                .entries
                .iter()
                .find(|entry| entry.canonical_key == parent_key)
            else {
                gaps.push((
                    key.to_string(),
                    RecoveryGap::NoCaptureEntry {
                        code: DiagnosticCode::SourceChanged,
                    },
                ));
                continue;
            };

            let captured_binding = if key != parent_key {
                let Some(section) = capture.section(key) else {
                    gaps.push((
                        key.to_string(),
                        RecoveryGap::NoCaptureEntry {
                            code: DiagnosticCode::SourceChanged,
                        },
                    ));
                    continue;
                };
                if section.parent_key != parent_key {
                    gaps.push((
                        key.to_string(),
                        RecoveryGap::Unjudgeable {
                            reason: format!(
                                "captured section `{key}` belongs to `{}`, not `{parent_key}`",
                                section.parent_key
                            ),
                        },
                    ));
                    continue;
                }
                match super::publisher::binding_for_section(section, entry, &job.profile_id) {
                    Ok(binding) => binding,
                    Err(_) => {
                        gaps.push((
                            key.to_string(),
                            RecoveryGap::Unjudgeable {
                                reason: format!(
                                    "the captured section `{key}` produced no binding, so \
                                     eligibility cannot be judged"
                                ),
                            },
                        ));
                        continue;
                    }
                }
            } else {
                match super::publisher::binding_for(entry, &job.profile_id) {
                    Ok(binding) => binding,
                    Err(_) => {
                        gaps.push((
                            key.to_string(),
                            RecoveryGap::Unjudgeable {
                                reason: format!(
                                    "the captured row for `{key}` carries no input digest, so no \
                                     binding can be built and eligibility cannot be judged"
                                ),
                            },
                        ));
                        continue;
                    }
                }
            };

            // The stored side is the job's own recorded binding — that is the
            // state the previous process was working against.
            let stored = super::jobs::StoredBinding {
                index_epoch: Some(job.index_epoch),
                checkout_id: Some(job.checkout_id.clone()),
                incarnation: Some(job.incarnation),
                row_revision: Some(job.row_revision),
                source_digest: Some(job.source_digest.clone()),
                input_digest: Some(job.input_digest.clone()),
                profile_id: Some(job.profile_id.clone()),
                semantic_state: Some(entry.semantic_state.as_str().to_string()),
            };

            if job.describes(&captured_binding)
                && super::sha256_hex(input_text.as_bytes()) == job.input_digest
            {
                match super::jobs::eligibility_for(&stored, &captured_binding) {
                    super::jobs::Eligibility::Eligible => {
                        // A key still inside its retry delay is not re-queued on
                        // restart; a crash must not bypass the recorded backoff.
                        if !job.retry_is_due(chrono::Utc::now()) {
                            continue;
                        }
                        // Recovery preserves the exact durable admission token.
                        admitted.push(InferenceJob {
                            job: job.clone(),
                            input_text,
                        });
                    }
                    super::jobs::Eligibility::Current => {
                        // Published. Not work.
                    }
                    super::jobs::Eligibility::CannotJudge { reason } => {
                        gaps.push((key.to_string(), RecoveryGap::Unjudgeable { reason }));
                    }
                }
            } else {
                gaps.push((
                    key.to_string(),
                    RecoveryGap::Unjudgeable {
                        reason: format!(
                            "captured binding for `{key}` differs from the durable admission"
                        ),
                    },
                ));
            }
        }
    }

    (admitted, gaps)
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "semantic-search")]
    use super::imp::Poll;
    use super::*;

    #[test]
    fn semantic_home_uses_existing_home_convention_without_creating_state() {
        match dirs::home_dir().as_deref().map(physical_semantic_home) {
            Some(Ok(home)) => assert_eq!(semantic_user_home().unwrap(), home),
            _ => assert!(semantic_user_home().is_err()),
        }
    }

    #[tokio::test]
    async fn repair_refuses_an_absent_generation_without_creating_current() {
        use super::super::capture::CaptureBudget;
        use super::super::facade::MaintainCapability;
        use super::super::source_root::OpenedSourceRoot;
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().canonicalize().unwrap().join(".forgeplan");
        std::fs::create_dir_all(workspace.join("lance")).unwrap();
        let root =
            OpenedSourceRoot::open_registered(&workspace, &mut CaptureBudget::default()).unwrap();
        let capability = MaintainCapability::from_opened_root(&workspace, root).unwrap();
        let result = repair_vectors(
            &capability,
            std::time::Instant::now() + std::time::Duration::from_secs(5),
        )
        .await;
        if cfg!(windows) {
            assert!(matches!(
                result,
                Err(ConstellationError::UnsupportedIndexFilesystem { .. })
            ));
        } else {
            assert!(matches!(
                result,
                Err(ConstellationError::IndexGenerationUnavailable { .. })
            ));
        }
        assert!(!workspace.join("lance/CURRENT.json").exists());
    }

    #[cfg(feature = "semantic-search")]
    #[tokio::test]
    async fn controlled_model_task_stop_waits_for_worker_completion() {
        let drain = DrainControl::never();
        drain.request_stop();
        let worker = crate::embed::ModelWorkerControl::new();
        let completed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let child_completed = completed.clone();
        let task = tokio::task::spawn_blocking(move || {
            std::thread::sleep(std::time::Duration::from_millis(20));
            child_completed.store(true, std::sync::atomic::Ordering::Release);
            Ok::<_, anyhow::Error>(())
        });
        let result = await_controlled_model_task(
            task,
            &worker,
            &drain,
            std::time::Instant::now() + std::time::Duration::from_secs(2),
            "test worker",
        )
        .await;
        assert!(matches!(result, Err(ConstellationError::IndexBusy { .. })));
        assert!(completed.load(std::sync::atomic::Ordering::Acquire));
        assert!(worker.is_cancelled());
    }
    #[cfg(feature = "semantic-search")]
    #[tokio::test]
    async fn dropping_a_blocked_profile_verification_kills_and_reaps_its_worker() {
        let temp = tempfile::tempdir().unwrap();
        let snapshot = temp.path().join("snapshot");
        std::fs::create_dir(&snapshot).unwrap();
        let worker =
            crate::embed::ModelWorkerControl::new().with_test_mode("blocked_snapshot_digest");
        let task_worker = worker.clone();
        let task_snapshot = snapshot.clone();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let task = tokio::task::spawn_blocking(move || {
            crate::embed::identity_snapshot_digest_controlled(
                &task_snapshot,
                deadline,
                &task_worker,
                &|| false,
            )
        });
        let drain = DrainControl::never();
        let wait_worker = worker.clone();
        let wait = tokio::spawn(async move {
            await_controlled_model_task(
                task,
                &wait_worker,
                &drain,
                deadline,
                "identity-v5 profile verification",
            )
            .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !snapshot.join("digest-admitted").is_file() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("actual snapshot verifier must reach its blocked read");
        wait.abort();
        let _ = wait.await;
        assert!(
            worker.is_cancelled(),
            "dropping the waiter cancels admission"
        );
        assert!(
            worker.was_reaped(),
            "dropping the waiter reaps the verifier child"
        );
    }
    #[cfg(feature = "tract-engine")]
    #[tokio::test]
    async fn semantic_setup_provisions_private_state_without_rewriting_workspace() {
        use super::super::authority::Operation;
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let checkout = base.join("checkout");
        let home = base.join("home");
        let workspace = checkout.join(".forgeplan");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir(&home).unwrap();
        let config = b"embedding:\n  model: bge-m3\n  chunk_size: 2400\n";
        std::fs::write(workspace.join("config.yaml"), config).unwrap();
        assert!(
            load_semantic_authority(
                &workspace,
                &home,
                Operation::CachedMaintenance,
                std::time::Instant::now() + std::time::Duration::from_secs(5)
            )
            .await
            .is_err()
        );
        assert!(
            load_optional_semantic_authority(
                &workspace,
                &home,
                Operation::CachedMaintenance,
                std::time::Instant::now() + std::time::Duration::from_secs(5)
            )
            .await
            .unwrap()
            .is_none()
        );
        assert!(!home.join(SEMANTIC_STATE_PARENT).exists());
        let authorization = setup_semantic_authority(
            &workspace,
            &home,
            std::time::Instant::now() + std::time::Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert!(
            load_optional_semantic_authority_for(
                authorization.maintenance_capability().clone(),
                &home,
                Operation::CachedMaintenance,
                std::time::Instant::now() + std::time::Duration::from_secs(5)
            )
            .await
            .unwrap()
            .is_some()
        );
        let loaded = load_semantic_authority(
            &workspace,
            &home,
            Operation::CachedMaintenance,
            std::time::Instant::now() + std::time::Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert!(
            load_optional_semantic_authority(
                &workspace,
                &home,
                Operation::CachedMaintenance,
                std::time::Instant::now() + std::time::Duration::from_secs(5)
            )
            .await
            .unwrap()
            .is_some()
        );
        assert_eq!(
            loaded.workspace_identity(),
            authorization.workspace_identity()
        );
        assert!(authorization.authorize(Operation::ModelObtain).is_ok());
        #[cfg(feature = "semantic-search")]
        assert!(matches!(
            resolve_authorized_profile(&authorization, std::time::Instant::now()),
            Err(ConstellationError::IndexBusy { .. })
        ));
        #[cfg(feature = "semantic-search")]
        assert!(matches!(
            resolve_authorized_profile_controlled(
                &authorization,
                std::time::Instant::now(),
                &DrainControl::never()
            )
            .await,
            Err(ConstellationError::IndexBusy { .. }),
        ));
        #[cfg(feature = "semantic-search")]
        {
            let stopped = DrainControl::never();
            stopped.request_stop();
            assert!(matches!(
                resolve_authorized_profile_controlled(
                    &authorization,
                    std::time::Instant::now() + std::time::Duration::from_secs(5),
                    &stopped,
                )
                .await,
                Err(ConstellationError::IndexBusy { .. }),
            ));
        }
        #[cfg(feature = "semantic-search")]
        assert!(matches!(
            verify_semantic_readiness(&authorization, std::time::Instant::now()).await,
            Err(ConstellationError::IndexBusy { .. })
        ));
        #[cfg(feature = "semantic-search")]
        assert!(matches!(
            settle_managed_semantics(&authorization, std::time::Instant::now()).await,
            Err(ConstellationError::IndexBusy { .. })
        ));
        #[cfg(feature = "semantic-search")]
        assert!(matches!(
            settle_semantics(&authorization, std::time::Instant::now()).await,
            Err(ConstellationError::IndexBusy { .. })
        ));
        #[cfg(feature = "semantic-search")]
        assert!(
            !resume_existing_vector_repair(
                &authorization,
                std::time::Instant::now() + std::time::Duration::from_secs(5),
                &DrainControl::never(),
            )
            .await
            .unwrap()
        );
        #[cfg(feature = "semantic-search")]
        {
            let stopped = DrainControl::never();
            stopped.request_stop();
            assert!(matches!(
                resume_existing_vector_repair(
                    &authorization,
                    std::time::Instant::now() + std::time::Duration::from_secs(5),
                    &stopped,
                )
                .await,
                Err(ConstellationError::IndexBusy { .. }),
            ));
        }
        #[cfg(feature = "semantic-search")]
        {
            let supervisor = MaintenanceSupervisor::register(&workspace);
            *supervisor.state.driver_identity.lock().unwrap() =
                Some(authorization.workspace_identity().to_owned());
            let target = ReadinessTarget {
                workspace_identity: authorization.workspace_identity().to_owned(),
                source_digest: "source".into(),
                config_digest: "config".into(),
                profile_id: "profile".into(),
            };
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            assert!(matches!(
                supervisor.request_ready(authorization.clone(), target.clone(), deadline),
                Err(ConstellationError::IndexBusy { .. })
            ));
            supervisor
                .state
                .driver_alive
                .store(true, std::sync::atomic::Ordering::Release);
            let lease = ReadinessDriverLease(supervisor.state.clone());
            let first = supervisor
                .request_ready(authorization.clone(), target.clone(), deadline)
                .unwrap();
            let second = supervisor
                .request_ready(authorization.clone(), target, deadline)
                .unwrap();
            assert!(second.sequence > first.sequence);
            drop(lease);
            assert!(matches!(
                first.wait().await,
                Err(ConstellationError::IndexBusy { .. })
            ));
            assert!(matches!(
                second.wait().await,
                Err(ConstellationError::IndexBusy { .. })
            ));
            supervisor.unregister();
        }
        assert!(authorization.authorize(Operation::LayoutMigration).is_err());
        assert_eq!(authorization.model_policy().chunk_size(), 2400);
        assert_eq!(
            std::fs::read(workspace.join("config.yaml")).unwrap(),
            config
        );
        assert!(!workspace.join("lance").exists());
        #[cfg(feature = "semantic-search")]
        {
            std::fs::create_dir_all(workspace.join("lance/artifacts.lance")).unwrap();
            let result = settle_semantics(
                &authorization,
                std::time::Instant::now() + std::time::Duration::from_secs(5),
            )
            .await;
            assert!(matches!(
                result,
                Err(ConstellationError::IndexProtocolMismatch { .. })
            ));
            assert!(workspace.join("lance/artifacts.lance").is_dir());
            assert!(!workspace.join("lance/CURRENT.json").exists());
        }
        assert!(home.join(SEMANTIC_STATE_PARENT).is_dir());
        assert!(
            setup_semantic_authority(
                &workspace,
                &checkout,
                std::time::Instant::now() + std::time::Duration::from_secs(5)
            )
            .await
            .is_err()
        );
        assert!(!checkout.join(SEMANTIC_STATE_PARENT).exists());
    }

    #[cfg(all(feature = "tract-engine", unix))]
    #[tokio::test]
    async fn semantic_setup_and_load_accept_a_home_ancestor_alias() {
        use super::super::authority::Operation;
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let checkout = base.join("checkout");
        let home = base.join("home");
        std::fs::create_dir(&checkout).unwrap();
        std::fs::create_dir(&home).unwrap();
        let workspace = crate::workspace::init::init_workspace(&checkout, "fixture").unwrap();
        let config = std::fs::read(workspace.join("config.yaml")).unwrap();
        let alias = base.join("alias");
        symlink(&base, &alias).unwrap();
        let aliased_home = alias.join("home");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);

        assert!(
            load_optional_semantic_authority(
                &workspace,
                &aliased_home,
                Operation::CachedMaintenance,
                deadline,
            )
            .await
            .unwrap()
            .is_none()
        );
        assert!(!home.join(SEMANTIC_STATE_PARENT).exists());
        let setup = setup_semantic_authority(&workspace, &aliased_home, deadline)
            .await
            .unwrap();
        let loaded =
            load_semantic_authority(&workspace, &aliased_home, Operation::ModelObtain, deadline)
                .await
                .unwrap();
        assert_eq!(setup.workspace_identity(), loaded.workspace_identity());
        assert!(loaded.authorize(Operation::CachedMaintenance).is_ok());
        assert!(loaded.authorize(Operation::LayoutMigration).is_err());
        assert!(home.join(SEMANTIC_STATE_PARENT).is_dir());
        assert_eq!(
            std::fs::read(workspace.join("config.yaml")).unwrap(),
            config
        );
        assert!(!workspace.join("lance").exists());
    }

    #[cfg(all(feature = "tract-engine", unix))]
    #[tokio::test]
    async fn semantic_setup_and_load_refuse_unsafe_home_or_state() {
        use super::super::authority::Operation;
        use std::os::unix::fs::{PermissionsExt, symlink};

        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let workspace = base.join("checkout/.forgeplan");
        std::fs::create_dir_all(&workspace).unwrap();
        let home = base.join("home");
        std::fs::create_dir(&home).unwrap();
        let linked_home = base.join("linked-home");
        symlink(&home, &linked_home).unwrap();
        let file_home = base.join("file-home");
        std::fs::write(&file_home, b"file").unwrap();
        let writable_home = base.join("writable-home");
        std::fs::create_dir(&writable_home).unwrap();
        std::fs::set_permissions(&writable_home, std::fs::Permissions::from_mode(0o777)).unwrap();
        let checkout = workspace.parent().unwrap();
        let checkout_home = checkout.join("home");
        std::fs::create_dir(&checkout_home).unwrap();
        let linked_checkout = base.join("linked-checkout");
        symlink(checkout, &linked_checkout).unwrap();
        let aliased_checkout_home = linked_checkout.join("home");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);

        for bad_home in [
            &linked_home,
            &file_home,
            &writable_home,
            &aliased_checkout_home,
        ] {
            assert!(
                setup_semantic_authority(&workspace, bad_home, deadline)
                    .await
                    .is_err()
            );
            assert!(
                load_optional_semantic_authority(
                    &workspace,
                    bad_home,
                    Operation::CachedMaintenance,
                    deadline,
                )
                .await
                .is_err()
            );
        }
        assert!(!home.join(SEMANTIC_STATE_PARENT).exists());
        assert!(!writable_home.join(SEMANTIC_STATE_PARENT).exists());
        assert!(!checkout_home.join(SEMANTIC_STATE_PARENT).exists());

        let foreign_state = base.join("foreign-state");
        std::fs::create_dir(&foreign_state).unwrap();
        std::fs::set_permissions(&foreign_state, std::fs::Permissions::from_mode(0o700)).unwrap();
        symlink(&foreign_state, home.join(SEMANTIC_STATE_PARENT)).unwrap();
        assert!(
            setup_semantic_authority(&workspace, &home, deadline)
                .await
                .is_err()
        );
        assert!(
            load_optional_semantic_authority(
                &workspace,
                &home,
                Operation::CachedMaintenance,
                deadline
            )
            .await
            .is_err()
        );
        assert_eq!(std::fs::read_dir(foreign_state).unwrap().count(), 0);
    }

    // -----------------------------------------------------------------------
    // Native-call observation.
    //
    // The production native encode is behind `semantic-search` and a live
    // cached model, so the observer cannot be exercised through it. What
    // these pin is the thing the runtime proof depends on and that is
    // observable without a model: that entering a native call produces a
    // **unique, strictly increasing** id drawn from an atomic rather than
    // from the observation mutex, and that the recorded trace transitions
    // from in-flight to returned with the encode's own outcome.
    //
    // Both statics are process-global. `NativeCallInFlight::enter` is only
    // reached from the two worker loops, which need `semantic-search` and a
    // cached model, so in a no-semantic run this is the only writer. Under a
    // semantic run another test could in principle enter a call between this
    // test's `enter` and its read of the single-slot `last_native_call`; the
    // assertions below tolerate exactly that and fail on everything else.
    // -----------------------------------------------------------------------

    #[test]
    fn entering_a_native_call_advances_the_sequence_by_exactly_one() {
        let before = native_call_sequence();
        let call = NativeCallInFlight::enter("PRD-001", "inference");
        let after = native_call_sequence();

        assert_eq!(
            after,
            before + 1,
            "one call entered, one increment: a counter that jumped would make `call_id` \
             unusable for pairing an entry with its return"
        );
        assert_eq!(
            call.call_id, after,
            "the guard must report the id the counter assigned it, not one derived locally"
        );
        assert!(call.call_id >= 1, "ids start at 1, so 0 is never a call");

        let trace = last_native_call();
        match trace {
            Some(trace) if trace.call_id == call.call_id => {
                assert_eq!(trace.op, "inference");
                assert_eq!(trace.canonical_key, "PRD-001");
                assert!(
                    !trace.returned,
                    "the entry record is in flight; a reader watching for a hang must see \
                     `returned = false` here or it would conclude the call finished instantly"
                );
                assert!(
                    !trace.ok && trace.elapsed_ms == 0,
                    "`ok` and `elapsed_ms` are meaningless until the call returns, and they must \
                     not read as a successful zero-duration call"
                );
            }
            // Another call took the single slot. Not a failure of this code.
            _ => {}
        }

        call.exited(true);
    }

    #[test]
    fn a_returned_native_call_is_recorded_as_returned_with_its_own_outcome() {
        let call = NativeCallInFlight::enter("PRD-002", "query");
        call.exited(false);
        match last_native_call() {
            Some(trace) if trace.call_id == call.call_id => {
                assert!(
                    trace.returned,
                    "after `exited` the record must say the call returned"
                );
                assert!(
                    !trace.ok,
                    "a failed encode must be recorded as failed: this is what stops a reader \
                     from treating a permanently failing model as healthy"
                );
                assert_eq!(
                    trace.op, "query",
                    "the op distinguishes the two admission paths"
                );
                assert_eq!(trace.canonical_key, "PRD-002");
            }
            _ => {}
        }

        let success = NativeCallInFlight::enter("PRD-003", "inference");
        success.exited(true);
        match last_native_call() {
            Some(trace) if trace.call_id == success.call_id => {
                assert!(trace.returned && trace.ok);
            }
            _ => {}
        }
    }

    /// The id must come from the atomic, not from the observation mutex.
    ///
    /// That is the design claim in `NativeCallInFlight::enter`: a poisoned
    /// observation mutex costs the *record*, never the identity. If ids came
    /// from the mutex, two concurrent calls could be handed the same id and a
    /// reader pairing entry with return would silently attribute one call's
    /// outcome to another.
    #[test]
    fn concurrent_native_calls_get_distinct_ids() {
        const THREADS: usize = 8;
        let handles: Vec<_> = (0..THREADS)
            .map(|index| {
                std::thread::spawn(move || {
                    let call = NativeCallInFlight::enter(&format!("PRD-{index:03}"), "inference");
                    let id = call.call_id;
                    call.exited(true);
                    id
                })
            })
            .collect();

        let ids: Vec<u64> = handles
            .into_iter()
            .map(|handle| handle.join().expect("the observer must not panic"))
            .collect();

        let mut unique = ids.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(
            unique.len(),
            THREADS,
            "every concurrent call needs its own id; a duplicate would make the entry and \
             return lines ambiguous"
        );
        assert!(
            native_call_sequence() >= THREADS as u64,
            "the counter must have advanced for every call"
        );
    }

    /// TEST 1 — a build without `semantic-search` refuses to construct, and
    /// constructs no engine.
    ///
    /// Fails if `spawn` succeeds, or returns anything other than
    /// `ModelUnavailable`: a non-semantic build that *could* spawn would have
    /// no engine and would accept jobs it can never run.
    ///
    /// The "spawns no thread" half is **not asserted** — there is no cheap,
    /// portable way to count threads in this crate, and I am not going to assert
    /// something I did not measure. See the module docs: the non-semantic
    /// `spawn` returns `Err` before any `Builder::spawn` is reached, which is
    /// what makes the claim true, but that is read from the source, not tested.
    #[cfg(not(feature = "semantic-search"))]
    #[test]
    fn a_build_without_semantic_search_refuses_and_reports_model_unavailable() {
        let err = match InferenceWorker::spawn() {
            Ok(_) => panic!("a non-semantic build must refuse to construct an inference worker"),
            Err(e) => e,
        };
        match err {
            ConstellationError::ModelUnavailable { detail } => {
                assert!(
                    detail.contains("semantic-search"),
                    "the report must name the missing feature, was: {detail}"
                );
            }
            other => panic!("expected ModelUnavailable, got: {other}"),
        }
    }

    /// Closing the result channel does not consume a queued failure.
    /// A consumer must still be able to account for the accepted job.
    #[cfg(feature = "semantic-search")]
    #[test]
    fn a_worker_failure_remains_observable_after_results_disconnect() {
        let worker = InferenceWorker::spawn_with_engine(|_text| {
            Err("deterministic engine failure".to_string())
        })
        .expect("worker thread");
        assert_eq!(worker.submit(test_job("PRD-001")), SubmitOutcome::Queued);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match worker.try_result() {
                Poll::Disconnected => break,
                Poll::Ready(_) => panic!("the failed computation must not publish a vector"),
                Poll::Empty => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "the failed computation did not close its result channel"
                    );
                    std::thread::yield_now();
                }
            }
        }
        let Poll::Ready(detail) = worker.try_failure() else {
            panic!("a disconnected result channel must not hide the accepted job's failure");
        };
        assert!(
            detail.contains("PRD-001"),
            "failure lost its job identity: {detail}"
        );
        assert!(
            detail.contains("deterministic engine failure"),
            "failure lost the engine cause: {detail}"
        );
        assert!(matches!(worker.try_failure(), Poll::Disconnected));
        assert_eq!(worker.shutdown().unwrap(), ShutdownOutcome::Joined);
    }

    /// A worker whose engine closure is a barrier this test controls.
    ///
    /// Every test in this module that needs a call to be *in flight* builds one
    /// of these. It is a channel handshake, never a sleep: the test knows the
    /// worker is inside the closure because the closure said so, and it knows
    /// the closure is still inside because it has not released it. A sleep
    /// would prove nothing about ordering, and the ordering is the whole
    /// claim.
    #[cfg(all(feature = "semantic-search", feature = "test-helpers"))]
    struct BlockingEngine {
        entered: std::sync::mpsc::Sender<String>,
        release: std::sync::mpsc::Receiver<()>,
        finished: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    #[cfg(all(feature = "semantic-search", feature = "test-helpers"))]
    impl BlockingEngine {
        fn new() -> (
            Self,
            std::sync::mpsc::Receiver<String>,
            std::sync::mpsc::Sender<()>,
            std::sync::Arc<std::sync::atomic::AtomicBool>,
        ) {
            let (entered_tx, entered_rx) = std::sync::mpsc::channel::<String>();
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            let finished = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let flag = std::sync::Arc::clone(&finished);
            let engine = Self {
                entered: entered_tx,
                release: release_rx,
                finished: flag,
            };
            (engine, entered_rx, release_tx, finished)
        }

        fn closure(self) -> impl FnMut(&str) -> Result<Vec<f32>, String> + Send + 'static {
            move |text: &str| {
                let _ = self.entered.send(text.to_string());
                // Blocks here until the test releases it. A receiver dropped
                // by an early return would also unblock, so the flag below is
                // the honest witness that the closure ran to its tail.
                let _ = self.release.recv();
                self.finished
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(vec![0.5f32; 4])
            }
        }
    }

    /// Whether the blocking call has run to its tail.
    ///
    /// A plain read of the flag the closure sets. Used to tell "still inside
    /// the call" from "the call returned and the vector is on its way back",
    /// which is the distinction a detach test has to make and cannot infer from
    /// the worker's own state — the handle that could report anything has
    /// already been consumed by `shutdown`.
    #[cfg(all(feature = "semantic-search", feature = "test-helpers"))]
    fn call_finished(flag: &std::sync::atomic::AtomicBool) -> bool {
        flag.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// The isolated worker honours its invocation deadline, refuses a profile
    /// it was not bound to, and joins when idle.
    ///
    /// Three facts a drain depends on, each asserted against a real worker:
    /// a deadline that has already passed refuses creation outright
    /// (`IndexBusy`), so no engine starts outside its invocation's budget; a
    /// worker with no isolated binding fails verification for any profile, so
    /// a drain can never publish through a worker opened for something else;
    /// and an idle worker's shutdown **joins**, so `Joined` still means the
    /// thread is gone.
    #[cfg(feature = "semantic-search")]
    #[test]
    fn an_expired_deadline_refuses_creation_an_unbound_worker_is_refused_and_shutdown_joins() {
        use crate::constellation::jobs::{
            DEFAULT_MAX_TOKENS, DEFAULT_MODEL_REPO, EmbeddingProfile, ResolvedProfile,
        };

        fn resolved(body_prefix_chars: usize, revision: &str) -> ResolvedProfile {
            ResolvedProfile {
                profile: EmbeddingProfile {
                    model_repo: DEFAULT_MODEL_REPO.to_string(),
                    weights_revision: revision.to_string(),
                    weights_checksums: vec!["0".repeat(64)],
                    tokenizer_checksum: "1".repeat(64),
                    tokenizer_config_checksum: "2".repeat(64),
                    dimensions: 1024,
                    engine_version: "test".to_string(),
                    pooling: "cls".to_string(),
                    normalization: "l2".to_string(),
                    query_prefix: String::new(),
                    document_prefix: String::new(),
                    body_prefix_chars,
                    max_tokens: DEFAULT_MAX_TOKENS,
                    padding: "none".to_string(),
                    truncation: "longest_first".to_string(),
                    section_layout_fingerprint: "layout-fixture".to_string(),
                },
                snapshot_root: std::path::PathBuf::from("/cache/snapshots").join(revision),
                snapshot_id: revision.to_string(),
            }
        }

        let base = resolved(512, "rev1");
        assert!(matches!(
            InferenceWorker::spawn_isolated_resolved("bge-m3", &base, std::time::Instant::now()),
            Err(ConstellationError::IndexBusy { .. })
        ));
        let fake = InferenceWorker::spawn_with_engine(|_| Ok(vec![1.0])).unwrap();
        assert!(
            fake.verify_isolated_binding(
                &base.profile,
                std::time::Instant::now() + std::time::Duration::from_secs(5)
            )
            .is_err()
        );
        assert!(matches!(fake.shutdown(), Ok(ShutdownOutcome::Joined)));
    }

    #[cfg(feature = "semantic-search")]
    fn test_job(key: &str) -> InferenceJob {
        InferenceJob {
            job: crate::constellation::jobs::EmbeddingJob {
                index_epoch: 1,
                checkout_id: "local-x".to_string(),
                canonical_key: key.to_string(),
                incarnation: 1,
                row_revision: 1,
                source_digest: "sd".to_string(),
                input_digest: "id".to_string(),
                profile_id: "pid".to_string(),
                captured_input_ref: format!("gen-1:{key}"),
                attempt: 0,
                retry_after: None,
            },
            input_text: format!("text for {key}"),
        }
    }

    /// The returned vector carries the key it was computed for, which is what
    /// lets a test tell two calls apart without a model.
    #[cfg(all(feature = "semantic-search", feature = "test-helpers"))]
    fn vector_for(text: &str) -> Vec<f32> {
        // The distinctive element is derived from the text, so a vector
        // arriving for the wrong job is visible rather than merely
        // present.
        let fill = text.bytes().fold(0.25f32, |acc, b| acc + b as f32 / 1024.0);
        vec![fill; 4]
    }

    /// Shutdown **joins** when no native call is in flight.
    ///
    /// This is the strong half of the contract and it must not be traded away:
    /// an idle worker leaves promptly once admission closes, so joining is
    /// bounded and it *proves* the thread is gone. Breaks if shutdown detaches
    /// unconditionally — a worker that has returned would then be left with a
    /// live `JoinHandle` nobody ever joins, and "joined" would stop meaning
    /// anything.
    #[cfg(all(feature = "semantic-search", feature = "test-helpers"))]
    #[test]
    fn shutdown_joins_an_idle_worker_because_joining_is_bounded_there() {
        let worker = InferenceWorker::spawn_with_engine(|_text: &str| Ok(vec![0.5f32; 4]))
            .expect("the test worker must spawn");
        // Nothing submitted, so the thread is parked in `recv` and no call can
        // be in flight: exactly the state in which a join is safe.
        assert!(
            !worker.is_in_call(),
            "an idle worker must not report a call in flight"
        );

        let outcome = worker.shutdown().expect("shutdown must not error");
        assert_eq!(
            outcome,
            ShutdownOutcome::Joined,
            "an idle worker has no call to wait for, so its thread must be joined \
             — otherwise `Joined` would stop meaning the thread is gone"
        );
    }

    /// Shutdown **detaches** while a native call is in flight, and returns.
    ///
    /// The defect this exists for: `join()` on a hung call blocks process exit
    /// for as long as the call hangs, which is unbounded. Here the call is
    /// released only *after* shutdown has returned, so a join-based
    /// implementation would deadlock and the test would fail on its timeout
    /// rather than on an assertion — which is the honest way for this failure
    /// to show up.
    ///
    /// The flip side is asserted too: the outcome is `Detached`, never `Joined`,
    /// so a caller is never told the call finished when it has not.
    #[cfg(all(feature = "semantic-search", feature = "test-helpers"))]
    #[test]
    fn shutdown_detaches_while_a_native_call_is_in_flight_and_says_so() {
        let (engine, entered, release, finished) = BlockingEngine::new();
        let worker = InferenceWorker::spawn_with_engine(engine.closure())
            .expect("the test worker must spawn");
        assert_eq!(worker.submit(test_job("PRD-001")), SubmitOutcome::Queued);

        entered
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("the worker must enter the call");

        // The release is held back until shutdown has returned, so a join here
        // is a deadlock rather than a slow pass.
        let outcome = worker
            .shutdown()
            .expect("shutdown must not error on a hung call");
        assert_eq!(
            outcome,
            ShutdownOutcome::Detached,
            "a call still in flight must be reported as detached, not joined — `Joined` here \
             would claim a call finished that has not"
        );
        assert!(
            !call_finished(&finished),
            "the detached call had not returned when shutdown reported on it"
        );

        // Release afterwards so the detached thread ends rather than lingering
        // for the rest of the test binary. Its send now fails — the handle that
        // owned the channel is gone — which is what stops it.
        release
            .send(())
            .expect("the release must reach the detached call");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !call_finished(&finished) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(
            call_finished(&finished),
            "the detached thread must finish its call once released"
        );
    }

    /// A job submitted to a worker whose thread has exited is **reported**,
    /// not silently dropped.
    ///
    /// The old signature returned nothing and discarded the channel error, so a
    /// stopped worker looked exactly like one that had accepted the job — and
    /// the caller's only symptom was a drain that ran to its deadline with
    /// nothing to show. Breaks if `submit` returns `Queued` for a dead worker.
    #[cfg(all(feature = "semantic-search", feature = "test-helpers"))]
    #[test]
    fn a_submission_to_a_stopped_worker_is_reported_not_swallowed() {
        let worker = InferenceWorker::spawn_with_engine(|_text: &str| {
            Err("the model cannot be loaded".to_string())
        })
        .expect("the test worker must spawn");

        assert_eq!(
            worker.submit(test_job("PRD-001")),
            SubmitOutcome::Queued,
            "the first submission is genuinely queued — the failure comes later"
        );

        // The thread reports the failure and returns.
        let detail = failed_channel_detail(&worker);
        assert!(
            detail.contains("PRD-001"),
            "a reported inference failure must name the key it failed on: {detail}"
        );

        // Wait for the thread to actually return — that is the state a caller
        // has to be able to recognise.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !worker.is_stopped() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(
            worker.is_stopped(),
            "the failing thread must report itself stopped — a caller that cannot see this \
             holds a dead handle that refuses every submission"
        );

        assert_eq!(
            worker.submit(test_job("PRD-002")),
            SubmitOutcome::WorkerStopped,
            "a submission to a stopped worker must be reported as such — the old signature \
             discarded this and the caller waited for a vector that could never arrive"
        );

        assert_eq!(
            worker.shutdown().expect("shutdown must not error"),
            ShutdownOutcome::Joined,
            "a thread that already returned is joined, and joining costs nothing"
        );
    }

    /// Read one reported failure, blocking up to a bound.
    #[cfg(all(feature = "semantic-search", feature = "test-helpers"))]
    fn failed_channel_detail(worker: &InferenceWorker) -> String {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            match worker.try_failure() {
                Poll::Ready(detail) => return detail,
                Poll::Disconnected => panic!("the failure channel closed without a detail"),
                Poll::Empty => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "a failing inference must report a failure within the budget"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            }
        }
    }

    /// A vector for an abandoned batch is **discarded**, not handed to the next
    /// caller.
    ///
    /// This is the resubmission-after-timeout defect. Batch A is submitted and
    /// the caller stops waiting; batch B is opened; A's vector finally arrives.
    /// Handing it to B would give B a result for a job B never issued, which B
    /// can only treat as a fatal integrity error — so a single timed-out drain
    /// would abort every drain after it.
    ///
    /// Breaks if `try_result` returns the stale vector: the assertion on the
    /// key sees `PRD-OLD` where it expects B's own `PRD-NEW`.
    #[cfg(all(feature = "semantic-search", feature = "test-helpers"))]
    #[test]
    fn a_late_vector_from_an_abandoned_batch_is_discarded_not_returned() {
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<String>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        // Gate the FIRST call only. Gating every call deadlocked the batch's
        // own successor: the channel carries one item, so `PRD-NEW`'s call
        // blocked forever on a `recv()` that would never be satisfied, and the
        // test ended in the 30 s budget rather than in an assertion. Only the
        // stale call needs holding — the ordering the test is about is "old
        // call running, new batch opened, old call returns".
        let gate_first = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let engine_gate = std::sync::Arc::clone(&gate_first);
        let engine_release = std::sync::Arc::new(std::sync::Mutex::new(release_rx));
        let worker = InferenceWorker::spawn_with_engine(move |text: &str| {
            let _ = entered_tx.send(text.to_string());
            if engine_gate.swap(false, std::sync::atomic::Ordering::SeqCst)
                && let Ok(gate) = engine_release.lock()
            {
                let _ = gate.recv_timeout(std::time::Duration::from_secs(30));
            }
            Ok(vector_for(text))
        })
        .expect("the test worker must spawn");

        // ---- batch A, submitted and then abandoned ----
        let batch_a = worker.current_batch();
        assert_eq!(worker.submit(test_job("PRD-OLD")), SubmitOutcome::Queued);
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("the worker must enter the first call");

        // The caller stops waiting and opens the next batch while A is still in
        // flight — the shape of a drain that hit its deadline.
        let batch_b = worker.begin_batch();
        assert!(
            batch_b > batch_a,
            "a new batch must be distinguishable from the one it abandoned"
        );

        // Let A finish, and queue one job under the new batch behind it. The
        // worker is single-threaded, so A's vector is sent before B's: reading
        // until `PRD-NEW` arrives observes A's answer first if it is delivered
        // at all. That is what makes the test terminate with an assertion
        // rather than with a timeout.
        release_tx
            .send(())
            .expect("the first call must be releasable");
        assert_eq!(
            worker.submit(test_job("PRD-NEW")),
            SubmitOutcome::Queued,
            "the new batch's job must be accepted — the batch that is being tested for is the \
             one that must not interfere with it"
        );

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let result = loop {
            match worker.try_result() {
                Poll::Ready(result) => {
                    assert_ne!(
                        result.canonical_key(),
                        "PRD-OLD",
                        "a vector for the abandoned batch was handed to the caller of batch \
                         `{}`, which never issued that job",
                        worker.current_batch().0
                    );
                    break result;
                }
                Poll::Disconnected => panic!("the worker must survive a discarded late vector"),
                Poll::Empty => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "the current batch's vector must arrive within the budget"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            }
        };

        assert_eq!(
            result.canonical_key(),
            "PRD-NEW",
            "the current batch's vector must still be delivered after a stale one was discarded"
        );
        worker.shutdown().expect("shutdown must not error");
    }

    /// A vector for the **current** batch is still delivered — the discard is
    /// not "throw everything away".
    ///
    /// Without this, a worker that discarded indiscriminately would pass the
    /// test above while publishing nothing at all. Breaks if `try_result` drops
    /// a current-batch result or if the batch comparison is inverted.
    #[cfg(all(feature = "semantic-search", feature = "test-helpers"))]
    #[test]
    fn a_vector_for_the_current_batch_is_delivered_with_its_own_job() {
        let worker = InferenceWorker::spawn_with_engine(|text: &str| Ok(vector_for(text)))
            .expect("the test worker must spawn");

        worker.begin_batch();
        assert_eq!(worker.submit(test_job("PRD-NEW")), SubmitOutcome::Queued);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let result = loop {
            match worker.try_result() {
                Poll::Ready(r) => break r,
                Poll::Disconnected => panic!("the worker must answer a current-batch job"),
                Poll::Empty => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "a current-batch vector must arrive within the budget"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            }
        };

        assert_eq!(
            result.canonical_key(),
            "PRD-NEW",
            "the delivered vector must be the one that was computed for"
        );
        assert_eq!(
            result.job.captured_input_ref, "gen-1:PRD-NEW",
            "the result must carry the job it was computed for, unchanged"
        );
        assert_eq!(
            result.vector,
            vector_for("text for PRD-NEW"),
            "the vector must be the one computed from that job's input"
        );
        // The vector has been taken and no other job is outstanding, so no call
        // is in flight and the shutdown joins rather than detaching.
        assert_eq!(
            worker.shutdown().expect("shutdown must not error"),
            ShutdownOutcome::Joined,
            "a drained worker must join: there is nothing left to wait for"
        );
    }

    /// A queued job from an abandoned batch is never **run**.
    ///
    /// The discard above covers a vector that was already computed. This covers
    /// the job that had not started yet: running it would keep the native
    /// permit busy for work nobody wants, and — since the permit is
    /// process-wide — it would delay every other index's inference too.
    ///
    /// The closure records every text it is asked for, so the assertion is on
    /// what the engine was actually called with rather than on a count.
    #[cfg(all(feature = "semantic-search", feature = "test-helpers"))]
    #[test]
    fn a_queued_job_from_an_abandoned_batch_is_never_computed() {
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<String>();
        // A second gate the test holds: the engine reports that it has been
        // entered and then BLOCKS. Without it the closure returned instantly,
        // so "entered" only proved the call had STARTED — the worker could
        // already be past it, and past PRD-SECOND, before `begin_batch()`
        // ran. That race made the two-call expectation below depend on
        // scheduling rather than on the behaviour under test.
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = std::sync::Arc::new(std::sync::Mutex::new(release_rx));
        let engine_release = std::sync::Arc::clone(&release_rx);
        let worker = InferenceWorker::spawn_with_engine(move |text: &str| {
            let _ = entered_tx.send(text.to_string());
            // Only the FIRST call blocks; later calls proceed, so the test
            // still observes the worker draining after the batch moved on.
            if text == "text for PRD-FIRST"
                && let Ok(gate) = engine_release.lock()
            {
                let _ = gate.recv_timeout(std::time::Duration::from_secs(30));
            }
            Ok(vector_for(text))
        })
        .expect("the test worker must spawn");

        // Fill the first slot and wait until the worker is provably inside it,
        // so the second job is certainly queued rather than running.
        assert_eq!(worker.submit(test_job("PRD-FIRST")), SubmitOutcome::Queued);
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("the worker must enter the first call");

        // Both of these are submitted under the batch that is about to be
        // abandoned.
        assert_eq!(worker.submit(test_job("PRD-SECOND")), SubmitOutcome::Queued);
        assert_eq!(worker.submit(test_job("PRD-THIRD")), SubmitOutcome::Queued);
        worker.begin_batch();
        // Release the first call only now that the batch has moved on.
        let _ = release_tx.send(());

        // Now submit one job under the new batch. Whatever the worker runs next
        // must be this one: the two abandoned jobs were never wanted.
        assert_eq!(
            worker.submit(test_job("PRD-CURRENT")),
            SubmitOutcome::Queued
        );

        // Observe every call the engine receives from here on. Per
        // `begin_batch`'s contract the in-flight FIRST job is DROPPED rather
        // than re-run, and the queued SECOND/THIRD jobs are skipped — so the
        // only call that may arrive is the current one.
        //
        // The earlier version waited for TWO calls and expected
        // `[FIRST, CURRENT]`. That was asking for a retry `begin_batch`
        // deliberately does not perform, and it had already consumed FIRST's
        // own entry in the entry handshake above — so the wait could only
        // ever end in a timeout, however correct the worker behaved.
        let mut seen = Vec::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            match entered_rx.recv_timeout(std::time::Duration::from_millis(200)) {
                Ok(text) => {
                    seen.push(text);
                    if seen.last().map(String::as_str) == Some("text for PRD-CURRENT") {
                        break;
                    }
                }
                Err(_) => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "the worker must reach the current batch's job; it only ran {seen:?}"
                    );
                }
            }
        }

        assert_eq!(
            seen,
            vec!["text for PRD-CURRENT".to_string()],
            "an abandoned batch's queued jobs must never reach the engine — they are work \
             nobody is waiting for, and running them would hold the process-wide native permit \
             away from the job that is wanted"
        );

        // Drain the current batch's vector so the shutdown below has no call in
        // flight, then close the worker.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            match worker.try_result() {
                Poll::Ready(_) => break,
                Poll::Disconnected => panic!("the worker must answer the current batch's job"),
                Poll::Empty => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "the current batch's vector must arrive"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            }
        }
        worker.shutdown().expect("shutdown must not error");
    }

    /// A second worker does not run a native call while the first is still
    /// inside one.
    ///
    /// The permit is process-wide precisely so a *fresh* worker cannot overlap
    /// with a *detached* one: the first worker here is detached mid-call, and
    /// the second is constructed afterwards. Two concurrent native calls on one
    /// process is the thing the dedicated-thread design exists to prevent, and
    /// a per-worker guarantee would not cover this case at all.
    ///
    /// Breaks if the second closure runs before the first is released: the
    /// assertion on the observed order fails.
    #[cfg(all(feature = "semantic-search", feature = "test-helpers"))]
    #[test]
    fn a_detached_calls_permit_stops_a_fresh_worker_from_running_concurrently() {
        let (first_tx, first_rx) = std::sync::mpsc::channel::<String>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let first = InferenceWorker::spawn_with_engine(move |text: &str| {
            let _ = first_tx.send(text.to_string());
            let _ = release_rx.recv();
            Ok(vector_for(text))
        })
        .expect("the first test worker must spawn");
        assert_eq!(
            first.submit(test_job("PRD-BLOCKING")),
            SubmitOutcome::Queued
        );
        first_rx
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("the first worker must enter its call");

        // Detach it mid-call: it stays inside native code with nobody waiting.
        assert_eq!(
            first.shutdown().expect("detach must not error"),
            ShutdownOutcome::Detached
        );

        // A fresh worker, constructed while the detached one is still inside
        // its call.
        let (second_tx, second_rx) = std::sync::mpsc::channel::<String>();
        let second = InferenceWorker::spawn_with_engine(move |text: &str| {
            let _ = second_tx.send(text.to_string());
            Ok(vector_for(text))
        })
        .expect("the second test worker must spawn");
        assert_eq!(second.submit(test_job("PRD-OTHER")), SubmitOutcome::Queued);

        // The second worker must still be waiting. A short bound is a bound on
        // the *defect*, not on correctness: if the permit were not held, the
        // second call would arrive here immediately. The closure not being
        // entered is the assertion — it is what "no concurrent native call"
        // means, and the flag alone would not show it, since a worker waiting
        // for the permit has committed to its call.
        assert!(
            second_rx
                .recv_timeout(std::time::Duration::from_millis(500))
                .is_err(),
            "the second worker ran a native call while a detached one was still inside its own — \
             two concurrent native calls on one process"
        );

        // Release the detached call; the second may then proceed.
        release_tx
            .send(())
            .expect("the detached call must be releasable");
        second_rx
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("the second worker must run once the permit is free");
        // Take the second worker's vector before stopping it, so the shutdown
        // below has no call in flight and joins rather than detaching.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            match second.try_result() {
                Poll::Ready(_) => break,
                Poll::Disconnected => panic!("the second worker must answer its job"),
                Poll::Empty => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "the second worker must deliver its vector"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            }
        }
        assert_eq!(
            second.shutdown().expect("the second worker must stop"),
            ShutdownOutcome::Joined,
            "with no call in flight the thread is joined, not detached"
        );
    }

    /// A bounded job channel: the worker cannot accumulate unbounded work, and
    /// the submission that does not fit is **reported**.
    ///
    /// The engine blocks, so nothing drains the channel and the bound is what is
    /// under test. Breaks if the channel is unbounded: every submission would
    /// come back `Queued`, and the retained input text would grow with the
    /// number of events rather than with the queue bound.
    #[cfg(all(feature = "semantic-search", feature = "test-helpers"))]
    #[test]
    fn the_job_channel_is_bounded_and_reports_the_submission_it_declines() {
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<String>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let worker = InferenceWorker::spawn_with_engine(move |text: &str| {
            let _ = entered_tx.send(text.to_string());
            // Block: nothing is drained, so the channel fills to its bound.
            let _ = release_rx.recv();
            Ok(vector_for(text))
        })
        .expect("the test worker must spawn");

        // The first job is taken by the worker and blocks inside the call.
        assert_eq!(worker.submit(test_job("PRD-000")), SubmitOutcome::Queued);
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("the worker must enter the call");

        // Exactly the bound is accepted; one more must be declined and reported.
        let mut queued = 0usize;
        let mut declined = 0usize;
        for i in 1..=READY_QUEUE_CAPACITY {
            match worker.submit(test_job(&format!("PRD-{i:03}"))) {
                SubmitOutcome::Queued => queued += 1,
                SubmitOutcome::QueueFull => declined += 1,
                other => panic!("unexpected submit outcome: {other:?}"),
            }
        }
        assert_eq!(
            queued, READY_QUEUE_CAPACITY,
            "the bounded channel must accept exactly its bound"
        );
        assert_eq!(
            declined, 0,
            "a bound-sized burst must fit without a decline"
        );
        assert_eq!(
            worker.submit(test_job("PRD-OVERFLOW")),
            SubmitOutcome::QueueFull,
            "beyond the bound the submission must be reported as declined, not silently accepted \
             — a declined job stays durably pending, so this is a deferral and not a loss"
        );

        // The declined job is still admissible once there is room, which is
        // what makes the bound a deferral rather than a drop: release the
        // blocked call so the worker drains the channel.
        release_tx
            .send(())
            .expect("the blocked call must be releasable");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let mut re_accepted = false;
        while std::time::Instant::now() < deadline {
            if worker.submit(test_job("PRD-OVERFLOW")) == SubmitOutcome::Queued {
                re_accepted = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(
            re_accepted,
            "a declined job must become admissible again once the channel drains — \
             it stays durably pending, so nothing was lost, only deferred"
        );
        worker.shutdown().expect("the worker must stop");
    }

    /// A pending section job recovers only while its exact durable binding
    /// remains current; changed section inputs are gaps, not rebound jobs.
    #[test]
    fn section_recovery_preserves_exact_jobs_and_gaps_changed_bindings() {
        use super::super::capture::{
            CapturedSection, CapturedSourceView, SourceEntry, UnusableSource,
        };
        use super::super::jobs::{DEFAULT_BODY_PREFIX_CHARS, EmbeddingJob};
        use super::super::manifest::{GenerationManifest, TableVersions};

        // A real tokenizer: worker recovery rebuilds the section input through
        // the capture's own layout, so a capture without one has nothing to
        // rebuild from and the test would pass by reporting a gap instead of
        // admitting the job.
        let (_tok_dir, tokenizer, budgets) =
            crate::embed::tokenizer::testing::fixture_tokenizer(512).unwrap();
        let tokenizer = std::sync::Arc::new(tokenizer);
        let section_content = "section body";
        let section = CapturedSection {
            canonical_key: "PRD-001#s1".to_string(),
            parent_key: "PRD-001".to_string(),
            ordinal: 1,
            byte_start: 0,
            byte_end: section_content.len(),
            heading: Some("Problem".to_string()),
            level: Some(2),
            content: super::super::capture::CapturedText::try_copy_from(section_content).unwrap(),
            input_digest: super::super::jobs::section_input_digest(
                &tokenizer,
                &budgets,
                "",
                Some("Problem"),
                section_content,
            )
            .unwrap(),
            parent_input_digest: "parent-input-digest".to_string(),
        };
        let entry = SourceEntry {
            canonical_key: "PRD-001".to_string(),
            relative_path: "prds/PRD-001.md".to_string(),
            checkout_id: "local-x".to_string(),
            index_epoch: 1,
            incarnation: 1,
            row_revision: 3,
            source_digest: "sd".to_string(),
            input_digest: Some("parent-input-digest".to_string()),
            profile_id: None,
            semantic_state: super::super::jobs::SemanticState::Pending,
            diagnostic_codes: Vec::new(),
            observed_at: "2026-10-17T00:00:00.000Z".to_string(),
        };
        let capture = CapturedSourceView {
            workspace: std::path::PathBuf::from("/tmp/ws/.forgeplan"),
            checkout_id: "local-x".to_string(),
            index_epoch: 1,
            snapshot_id: "snap".to_string(),
            evaluated_at: "2026-10-17T00:00:00.000Z".to_string(),
            source_set_digest: "ss".to_string(),
            config_digest: "cd".to_string(),
            config_disposition: super::super::capture::ConfigDisposition::Present,
            layout: tokenizer.layout().clone(),
            tokenizer: Some(std::sync::Arc::clone(&tokenizer)),
            body_prefix_chars: super::super::jobs::DEFAULT_BODY_PREFIX_CHARS,
            artifacts: Vec::new(),
            conflict_artifacts: Vec::new(),
            sections: vec![section.clone()],
            entries: vec![entry],
            unusable: Vec::<UnusableSource>::new(),
            enumerated_paths: vec!["prds/PRD-001.md".to_string()],
            coverage: super::super::capture::Coverage {
                expected: 1,
                read: 1,
                invalid: 0,
                unavailable: 0,
                excluded: 0,
            },
            diagnostics: Vec::new(),
            confirmed: true,
            filesystem_support: super::super::capture::FilesystemSupport::Supported,
            attempts: 1,
        };

        let mut manifest =
            GenerationManifest::from_capture(&capture, "gen-1", TableVersions::new(1, 1, 1));
        let durable_job = EmbeddingJob {
            index_epoch: 1,
            checkout_id: "local-x".to_string(),
            canonical_key: "PRD-001#s1".to_string(),
            incarnation: 1,
            row_revision: 3,
            source_digest: "sd".to_string(),
            input_digest: section.input_digest.clone(),
            profile_id: "pid".to_string(),
            captured_input_ref: "generation-7:PRD-001#s1".to_string(),
            attempt: 0,
            retry_after: None,
        };
        manifest
            .pending_jobs
            .entry("PRD-001".to_string())
            .or_default()
            .inputs
            .insert("PRD-001#s1".to_string(), durable_job.clone());

        // Generic restart recovery must not dispatch repair-cohort artifact
        // jobs to the ordinary worker, while unrelated section jobs survive.
        let mut repairing = manifest.clone();
        let mut artifact_job = durable_job.clone();
        artifact_job.canonical_key = "PRD-001".into();
        artifact_job.captured_input_ref = "repair-1:PRD-001".into();
        artifact_job.input_digest = "parent-input-digest".into();
        repairing
            .pending_jobs
            .get_mut("PRD-001")
            .unwrap()
            .inputs
            .insert("PRD-001".into(), artifact_job.clone());
        let baseline = super::super::manifest::CurrentDescriptor::for_manifest(
            &manifest,
            1,
            "generations/gen-1.json",
            "a".repeat(64),
            Some("pid"),
        );
        repairing.vector_repair_v1 = Some(super::super::manifest::VectorRepairRecord {
            version: 1,
            repair_id: "repair-1".into(),
            baseline,
            baseline_versions: TableVersions::new(1, 1, 1),
            state: super::super::manifest::VectorRepairState::Quarantined,
            members: [(
                "PRD-001".into(),
                super::super::manifest::VectorRepairMember {
                    observed: Default::default(),
                    state: super::super::manifest::VectorRepairMemberState::Pending,
                    job_token: Some(artifact_job.captured_input_ref),
                },
            )]
            .into_iter()
            .collect(),
        });
        let (repair_admitted, repair_gaps) =
            recover_pending(&repairing, &capture, DEFAULT_BODY_PREFIX_CHARS);
        assert_eq!(repair_admitted.len(), 1);
        assert_eq!(repair_admitted[0].job, durable_job);
        assert_eq!(repair_gaps.len(), 1);
        assert_eq!(repair_gaps[0].0, "PRD-001");

        let (admitted, gaps) = recover_pending(&manifest, &capture, DEFAULT_BODY_PREFIX_CHARS);
        assert!(gaps.is_empty(), "a resolvable section job is not a gap");
        assert_eq!(admitted.len(), 1);
        assert_eq!(admitted[0].job, durable_job, "recovery retains exact token");
        assert_eq!(admitted[0].canonical_key(), "PRD-001#s1");
        assert_eq!(
            admitted[0].input_text,
            capture.section_input(&section).unwrap()
        );

        // Same binding recorded as completed → `Current`, not re-admitted.
        let mut ready_capture = capture.clone();
        ready_capture.entries[0].semantic_state = super::super::jobs::SemanticState::Ready;
        let (admitted, gaps) =
            recover_pending(&manifest, &ready_capture, DEFAULT_BODY_PREFIX_CHARS);
        assert!(admitted.is_empty(), "a current section job is not work");
        assert!(gaps.is_empty());

        // A failed key still inside its retry delay is not re-queued on
        // restart — otherwise a crash-restart is the one path that ignores
        // the delay and a permanently failing model is re-attempted the
        // moment the process comes back.
        let current_job = manifest.pending_jobs["PRD-001"].inputs["PRD-001#s1"].clone();
        manifest
            .pending_jobs
            .get_mut("PRD-001")
            .unwrap()
            .inputs
            .insert(
                "PRD-001#s1".to_string(),
                EmbeddingJob {
                    attempt: 2,
                    retry_after: Some(super::super::jobs::retry_after_at(2, chrono::Utc::now())),
                    ..current_job
                },
            );
        let (admitted, gaps) = recover_pending(&manifest, &capture, DEFAULT_BODY_PREFIX_CHARS);
        assert!(
            admitted.is_empty(),
            "a key inside its retry delay must not be re-queued by recovery"
        );
        assert!(gaps.is_empty(), "a delayed key is not a gap, it is waiting");

        // Once the delay has passed, recovery returns the exact persisted job.
        let current_job = manifest.pending_jobs["PRD-001"].inputs["PRD-001#s1"].clone();
        manifest
            .pending_jobs
            .get_mut("PRD-001")
            .unwrap()
            .inputs
            .insert(
                "PRD-001#s1".to_string(),
                EmbeddingJob {
                    attempt: 2,
                    retry_after: Some("2020-01-01T00:00:00.000Z".to_string()),
                    ..current_job
                },
            );
        let durable_due_job = manifest.pending_jobs["PRD-001"].inputs["PRD-001#s1"].clone();
        let (admitted, gaps) = recover_pending(&manifest, &capture, DEFAULT_BODY_PREFIX_CHARS);
        assert_eq!(admitted.len(), 1, "a due key is work again");
        assert_eq!(admitted[0].job, durable_due_job);
        assert!(gaps.is_empty());

        // A different captured input is a gap rather than a token rebind.
        let mut changed_capture = capture.clone();
        changed_capture.sections[0] = CapturedSection {
            input_digest: "changed-section-digest".to_string(),
            content: super::super::capture::CapturedText::try_copy_from("changed section body")
                .unwrap(),
            ..section.clone()
        };
        let (admitted, gaps) =
            recover_pending(&manifest, &changed_capture, DEFAULT_BODY_PREFIX_CHARS);
        assert!(admitted.is_empty());
        assert!(gaps.iter().any(|(key, _)| key == "PRD-001#s1"));

        // A section job whose parent entry vanished is a named gap, never
        // silently dropped.
        manifest
            .section_bindings
            .push(super::super::manifest::SectionBinding {
                section_key: "GHOST#s0".to_string(),
                parent_key: "GHOST".to_string(),
                ordinal: 0,
                byte_start: 0,
                byte_end: 0,
                section_input_digest: "ghost-input".to_string(),
                parent_input_digest: "ghost-parent-input".to_string(),
                layout_fingerprint: capture.layout.fingerprint(),
                profile_id: None,
                semantic_state: super::super::jobs::SemanticState::Unavailable,
            });
        manifest
            .section_bindings
            .sort_by(|left, right| left.section_key.cmp(&right.section_key));
        let ghost_job = EmbeddingJob {
            canonical_key: "GHOST#s0".to_string(),
            ..manifest.pending_jobs["PRD-001"].inputs["PRD-001#s1"].clone()
        };
        manifest
            .pending_jobs
            .entry("GHOST".to_string())
            .or_default()
            .inputs
            .insert("GHOST#s0".to_string(), ghost_job);
        let (_admitted, gaps) = recover_pending(&manifest, &capture, DEFAULT_BODY_PREFIX_CHARS);
        assert!(
            gaps.iter().any(|(key, _)| key == "GHOST#s0"),
            "an unresolvable section job must be reported"
        );
        let mut malformed = manifest.clone();
        malformed.pending_jobs.insert(
            "EMPTY".to_string(),
            super::super::manifest::PendingArtifactJobs::default(),
        );
        let (_admitted, malformed_gaps) =
            recover_pending(&malformed, &capture, DEFAULT_BODY_PREFIX_CHARS);
        assert!(
            malformed_gaps.iter().any(|(key, _)| key == "EMPTY"),
            "an empty parent group must produce a named recovery gap"
        );
    }

    // -------------------------------------------------------------------
    // DrainControl — the loop's authority over a drain that is waiting
    // -------------------------------------------------------------------

    /// An unbounded control yields nothing on its own.
    ///
    /// This is what a one-shot CLI drain and a git hook pass: they have no
    /// loop to serve and no control scan to keep, so the soft deadline is the
    /// only bound they honour. A control that yielded on a scan nobody would
    /// ever run would turn one bound into two and neither would be a promise.
    #[test]
    fn an_unbounded_control_asks_a_drain_to_stop_for_nothing() {
        let control = DrainControl::never();
        assert_eq!(control.give_up(), None);
        assert!(!control.stop_requested());
        // Arming is what a host does; a caller that never arms is never due.
        control.arm_scan(std::time::Instant::now() + std::time::Duration::from_secs(3_600));
        assert_eq!(control.give_up(), None);
    }

    /// An armed scan yields at the drain's next poll, and disarming stops it.
    ///
    /// The instant is what the host computes from its own supervisor clock, so
    /// this is the whole "the control scan is not delayed by a hung encoder"
    /// contract with the clock factored out.
    #[tokio::test]
    async fn an_armed_scan_yields_exactly_once_it_is_owed() {
        let control = DrainControl::never();
        assert_eq!(
            control.give_up(),
            None,
            "an arming in the future is not a yield"
        );
        control.arm_scan(std::time::Instant::now() + std::time::Duration::from_millis(40));
        assert_eq!(control.give_up(), None, "the bound has not been reached");

        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while control.give_up().is_none() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("an armed bound must be reached");
        assert_eq!(control.give_up(), Some(DrainGiveUp::ScanDue));

        control.disarm_scan();
        assert_eq!(
            control.give_up(),
            None,
            "the next pass drains without an inherited bound"
        );
    }

    /// A stop outranks a due scan.
    ///
    /// Both can be true at once — a Ctrl-C arriving just as the scan comes
    /// due — and the answer must be the one that ends the process. Reporting
    /// `ScanDue` there would send the loop back for one more pass on the way
    /// down.
    #[tokio::test]
    async fn a_stop_outranks_a_due_scan_and_wakes_a_waiter_at_once() {
        let control = DrainControl::never();
        control.arm_scan(std::time::Instant::now() - std::time::Duration::from_secs(1));
        assert_eq!(control.give_up(), Some(DrainGiveUp::ScanDue));

        let woken = {
            let control = control.clone();
            tokio::spawn(async move { control.cancelled().await })
        };
        control.request_stop();
        tokio::time::timeout(std::time::Duration::from_secs(5), woken)
            .await
            .expect("a stop must wake the loop's wait, not wait for the next tick")
            .expect("the waiter must not panic");
        assert!(control.stop_requested());
        assert_eq!(
            control.give_up(),
            Some(DrainGiveUp::Stopping),
            "a stopping host has no scan left to run"
        );
    }

    /// A stop is idempotent and observable by a drain that is already waiting.
    #[tokio::test]
    async fn a_stop_is_idempotent_and_visible_to_another_task() {
        let control = DrainControl::never();
        assert!(!control.stop_requested());
        control.request_stop();
        control.request_stop();
        assert!(control.stop_requested());
        assert_eq!(control.give_up(), Some(DrainGiveUp::Stopping));
    }

    // -------------------------------------------------------------------
    // The same two yields, driven through a real blocked native call
    // -------------------------------------------------------------------

    /// A workspace whose index has published a generation, so a drain has
    /// rows to admit.
    #[cfg(all(feature = "semantic-search", feature = "test-helpers"))]
    async fn published_workspace() -> (tempfile::TempDir, super::super::facade::MaintainCapability)
    {
        crate::constellation::facade::resume_admission();
        let tmp = tempfile::TempDir::new().unwrap();
        for dir in crate::workspace::ARTIFACT_DIRS {
            std::fs::create_dir_all(tmp.path().join(dir)).unwrap();
        }
        std::fs::write(
            tmp.path().join("prds").join("PRD-001-auth.md"),
            "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Auth\n---\n\nBody.\n",
        )
        .unwrap();
        let workspace = tmp.path().canonicalize().unwrap();
        let root = super::super::source_root::OpenedSourceRoot::open_registered(
            &workspace,
            &mut super::super::capture::CaptureBudget::default(),
        )
        .unwrap();
        let capability =
            super::super::facade::MaintainCapability::from_opened_root(&workspace, root).unwrap();
        super::super::facade::maintain_index(
            &capability,
            super::super::capture::CaptureLimits::default(),
            std::time::Instant::now() + std::time::Duration::from_secs(120),
        )
        .await
        .expect("the first pass publishes a generation");
        (tmp, capability)
    }

    /// Bind the injected worker's profile to the real workspace layout without
    /// loading model weights.
    #[cfg(all(feature = "semantic-search", feature = "test-helpers"))]
    async fn synthetic_profile(
        capability: &super::super::facade::MaintainCapability,
    ) -> super::super::jobs::EmbeddingProfile {
        let workspace = capability.workspace();
        let guard = crate::workspace::lock::acquire_workspace_lock(workspace)
            .await
            .unwrap();
        let captured = super::super::facade::capture_full_workspace_with_permit(workspace, &guard)
            .await
            .unwrap();
        super::super::jobs::EmbeddingProfile {
            model_repo: super::super::jobs::DEFAULT_MODEL_REPO.to_string(),
            weights_revision: "test-revision".to_string(),
            weights_checksums: vec!["weights-sha256".to_string()],
            tokenizer_checksum: "tokenizer-sha256".to_string(),
            tokenizer_config_checksum: "tokenizer-config-sha256".to_string(),
            dimensions: super::super::lance_tables::EMBEDDING_DIM as u32,
            engine_version: super::super::facade::ENGINE_VERSION.to_string(),
            pooling: "mean".to_string(),
            normalization: "l2".to_string(),
            query_prefix: String::new(),
            document_prefix: String::new(),
            body_prefix_chars: captured.body_prefix_chars,
            max_tokens: 512,
            padding: "none".to_string(),
            truncation: "longest_first".to_string(),
            section_layout_fingerprint: captured.layout.fingerprint(),
        }
    }

    /// A drain blocked inside a native call observes a stop promptly, publishes
    /// nothing, and leaves the hung call detached with no write capability.
    ///
    /// The bound this test exists to prove is the one the soft deadline does
    /// **not** provide: the drain's deadline here is 120 s away, and the stop
    /// arrives while the encoder is inside its call. If the drain could not
    /// leave the wait, the assertion below would hold for two minutes and then
    /// fail.
    #[cfg(all(feature = "semantic-search", feature = "test-helpers"))]
    #[tokio::test]
    async fn a_stop_ends_a_drain_that_is_waiting_on_a_blocked_native_call() {
        use super::super::facade;
        let (_tmp, capability) = published_workspace().await;
        let profile = synthetic_profile(&capability).await;
        let (engine, entered, release, finished) = BlockingEngine::new();
        let mut worker = InferenceWorker::spawn_with_engine(engine.closure())
            .expect("the test worker must spawn");
        let control = DrainControl::never();

        // Scoped: the drain borrows the worker, and the assertion after it
        // consumes the worker.
        let outcome = {
            let drain = facade::drain_embedding_queue(
                &capability,
                &profile,
                &mut worker,
                std::time::Instant::now()
                    + std::time::Duration::from_millis(INFERENCE_SOFT_DEADLINE_MS),
                &control,
            );
            tokio::pin!(drain);

            // The worker tells the test it is inside the call. That is a
            // handshake, not a sleep: until the closure runs, a drain that
            // "returned early" would only mean it had not submitted anything.
            // The outer timeout is a bound on the fixture, not a wait for the
            // encoder — the encoder is released only after the assertions.
            tokio::time::timeout(std::time::Duration::from_secs(120), async {
                let entered = tokio::task::spawn_blocking(move || entered.recv());
                tokio::select! {
                    biased;
                    entered = entered => {
                        entered.expect("the entry waiter must finish")
                            .expect("the encoder must have received an input");
                        control.request_stop();
                    }
                    result = &mut drain => {
                        panic!("the drain finished before the encoder was entered: {result:?}");
                    }
                }
            })
            .await
            .expect("the drain must reach the worker and enter the native call");

            tokio::time::timeout(std::time::Duration::from_secs(30), drain)
                .await
                .expect("a stop must end the wait without waiting out the inference deadline")
                .expect_err("a drain that gave up must not report success")
        };
        match outcome {
            super::super::ConstellationError::IndexBusy { detail } => assert!(
                detail.contains("stopping"),
                "the drain must name why it stopped waiting: {detail}"
            ),
            other => panic!("expected an IndexBusy give-up, got: {other}"),
        }

        // Nothing was published from the abandoned batch: the rows are still
        // pending, not ready and not failed. A yield must never look like work
        // that finished, nor spend a retry attempt on a model that did not fail.
        let page = facade::list_pinned_documents(capability.index_root(), 0, 100)
            .await
            .unwrap();
        assert!(
            page.documents
                .iter()
                .all(|d| d.semantic_state.as_deref() != Some("ready")),
            "an abandoned batch must publish nothing: {:?}",
            page.documents
                .iter()
                .map(|d| (d.canonical_key.as_str(), d.semantic_state.as_deref()))
                .collect::<Vec<_>>()
        );
        assert!(
            page.documents
                .iter()
                .all(|d| d.semantic_state.as_deref() != Some("failed")),
            "a stop is not a model failure and must not burn a retry attempt"
        );

        // The hung call is detached, which is the state that says "it did not
        // finish" rather than pretending it did. Detachment is what makes the
        // late vector unreachable: nothing is left to hand it to.
        assert_eq!(
            worker
                .shutdown()
                .expect("a detached worker is not an error"),
            ShutdownOutcome::Detached,
            "a call still in flight must be reported as detached"
        );
        assert!(
            !call_finished(&finished),
            "the detached call had not returned when shutdown reported on it"
        );
        // Release afterwards so the detached thread ends rather than lingering
        // for the rest of the test binary.
        let _ = release.send(());
        let until = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !call_finished(&finished) && std::time::Instant::now() < until {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(
            call_finished(&finished),
            "the detached thread must finish its call once released — and its vector went \
             nowhere, because the drain abandoned that batch"
        );
    }

    /// A runner must stop its first drain before `run_until` installs a bridge.
    #[cfg(all(feature = "semantic-search", feature = "test-helpers"))]
    #[tokio::test]
    async fn runner_stop_reaches_a_drain_before_the_loop_starts() {
        use super::super::{facade, storage};
        let (_tmp, capability) = published_workspace().await;
        let initial = storage::read_current(capability.index_root())
            .unwrap()
            .unwrap();
        assert!(
            storage::read_manifest(capability.index_root(), &initial)
                .unwrap()
                .pending_jobs
                .is_empty(),
            "startup must discover work that has not been admitted"
        );
        let profile = synthetic_profile(&capability).await;
        let (engine, entered, release, finished) = BlockingEngine::new();
        let mut worker = InferenceWorker::spawn_with_engine(engine.closure()).unwrap();
        let control = DrainControl::never();
        let drain_control = control.clone();
        let drain_capability = capability.clone();
        let (result_tx, result_rx) = tokio::sync::oneshot::channel();
        // Deliberately no receiver-to-control bridge: startup precedes it.
        let (stop_tx, _stop_rx) = std::sync::mpsc::channel();
        let handle = tokio::spawn(async move {
            let result = facade::drain_embedding_queue(
                &drain_capability,
                &profile,
                &mut worker,
                std::time::Instant::now()
                    + std::time::Duration::from_millis(INFERENCE_SOFT_DEADLINE_MS),
                &drain_control,
            )
            .await;
            let shutdown = worker.shutdown();
            let _ = result_tx.send((result, shutdown));
        });
        let runner = MaintenanceRunner {
            stop_tx,
            handle,
            control: control.clone(),
            ready: None,
        };
        tokio::time::timeout(
            std::time::Duration::from_secs(120),
            tokio::task::spawn_blocking(move || entered.recv()),
        )
        .await
        .expect("the startup drain must reach the encoder")
        .expect("the entry waiter must finish")
        .expect("the encoder must have received an input");
        let admitted = storage::read_current(capability.index_root())
            .unwrap()
            .unwrap();
        let stopped = tokio::time::timeout(std::time::Duration::from_secs(5), runner.stop()).await;
        // Teardown also runs for the broken implementation: the timed-out
        // runner must not leave a native worker or publisher in another test.
        control.request_stop();
        let (result, shutdown) =
            tokio::time::timeout(std::time::Duration::from_secs(30), result_rx)
                .await
                .expect("teardown must stop the drain")
                .expect("the drain must report its outcome");
        assert!(matches!(
            result,
            Err(super::super::ConstellationError::IndexBusy { ref detail })
                if detail.contains("stopping")
        ));
        assert_eq!(shutdown.unwrap(), ShutdownOutcome::Detached);
        let _ = release.send(());
        let until = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !call_finished(&finished) && std::time::Instant::now() < until {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(call_finished(&finished), "the released encoder must finish");
        let after = storage::read_current(capability.index_root())
            .unwrap()
            .unwrap();
        assert_eq!(after.generation_id, admitted.generation_id);
        assert_eq!(after.manifest_sha256, admitted.manifest_sha256);
        assert!(
            stopped.is_ok(),
            "runner shutdown must reach startup inference without a loop bridge"
        );
    }

    /// The control scan is still owed while a drain waits, and the drain yields
    /// to it — publishing nothing and failing nothing.
    ///
    /// This is the second half of the same defect: the bound the host arms is
    /// [`FULL_SCAN_PERIOD_MS`], and a drain that ignored it would hold the loop
    /// out of the scan for as long as the encoder hangs.
    #[cfg(all(feature = "semantic-search", feature = "test-helpers"))]
    #[tokio::test]
    async fn a_due_control_scan_yields_a_drain_that_is_waiting_on_a_blocked_native_call() {
        use super::super::facade;
        let (_tmp, capability) = published_workspace().await;
        let profile = synthetic_profile(&capability).await;
        let (engine, entered, release, finished) = BlockingEngine::new();
        let mut worker = InferenceWorker::spawn_with_engine(engine.closure())
            .expect("the test worker must spawn");
        let control = DrainControl::never();

        let outcome = {
            let drain = facade::drain_embedding_queue(
                &capability,
                &profile,
                &mut worker,
                std::time::Instant::now()
                    + std::time::Duration::from_millis(INFERENCE_SOFT_DEADLINE_MS),
                &control,
            );
            tokio::pin!(drain);

            tokio::time::timeout(std::time::Duration::from_secs(120), async {
                let entered = tokio::task::spawn_blocking(move || entered.recv());
                tokio::select! {
                    biased;
                    entered = entered => {
                        entered.expect("the entry waiter must finish")
                            .expect("the encoder must have received an input");
                        // What `run_pass` arms once a pass has run.
                        control.arm_scan(std::time::Instant::now());
                    }
                    result = &mut drain => {
                        panic!("the drain finished before the encoder was entered: {result:?}");
                    }
                }
            })
            .await
            .expect("the drain must reach the worker and enter the native call");

            tokio::time::timeout(std::time::Duration::from_secs(30), drain)
                .await
                .expect("an owed scan must end the drain's wait")
                .expect_err("a drain that yielded must not report success")
        };
        match outcome {
            super::super::ConstellationError::IndexBusy { detail } => assert!(
                detail.contains("control scan is due"),
                "the drain must name why it stopped waiting: {detail}"
            ),
            other => panic!("expected an IndexBusy give-up, got: {other}"),
        }

        let page = facade::list_pinned_documents(capability.index_root(), 0, 100)
            .await
            .unwrap();
        assert!(
            page.documents
                .iter()
                .all(|d| !matches!(d.semantic_state.as_deref(), Some("ready") | Some("failed"))),
            "a scan-due yield leaves the rows exactly as they were — pending"
        );

        assert_eq!(
            worker
                .shutdown()
                .expect("a detached worker is not an error"),
            ShutdownOutcome::Detached
        );
        let _ = release.send(());
        let until = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !call_finished(&finished) && std::time::Instant::now() < until {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(call_finished(&finished));
    }
}

pub use imp::InferenceWorker;

#[cfg(feature = "semantic-search")]
pub use imp::Poll;

// ===========================================================================
// MaintenanceHost — the long-lived upkeep loop
// ===========================================================================
//
// # Why this lives here and not in the CLI
//
// `forgeplan serve`, `forgeplan watch --constellation` and the standalone
// `forgeplan-mcp` server all need the same thing: a watcher, a control-scan
// clock, a registered supervisor and a clean shutdown. The CLI cannot own it,
// because `forgeplan-mcp` depends on this crate and not the other way round —
// a host in the CLI would make the standalone server unable to keep its index
// current, and duplicating it there would produce exactly the two-publishers
// race this is meant to prevent.
//
// # What it owns, and what it does not
//
// It owns the pieces that must outlive any single request: the registered
// [`MaintenanceSupervisor`] (one per physical index, so two hosts on one index
// cannot be two publishers), the recursive debounced watcher, the coalesced
// dirty bit and the [`FULL_SCAN_PERIOD_MS`] control scan that covers a dropped
// or overflowed notification.
//
// It schedules nothing new. The queue bound, the debounce interval, the scan
// period and the inference deadline are the constants above, read rather than
// repeated.
//
// # Events are permission to look, never evidence
//
// A notification can be lost, coalesced away or overflowed, so an event only
// marks the index dirty; the answer always comes from a bounded capture. The
// control scan runs whether or not any event arrives, which is what makes a
// `git checkout`, a `git reset` or a rebase converge anyway.
//
// # The index's own writes are not events
//
// The watcher covers artifact directories only, and the index lives under
// `.forgeplan/lance/` beside the model cache and job state. A host that watched
// the workspace root would wake on its own publishes and feed itself: each
// pass would dirty the bit that scheduled the next pass.

/// Longest a single blocking wait for events lasts before the loop re-checks
/// its shutdown signal and the control scan.
///
/// Shorter than the control-scan period on purpose: the control scan is a
/// *floor* on how long a missed event can hide a change, and it can only be
/// that floor if the loop actually wakes up to notice the clock.
const HOST_TICK: std::time::Duration = std::time::Duration::from_millis(200);

/// How long a drain may hold the loop after a pass before the control scan is
/// owed again.
///
/// One [`FULL_SCAN_PERIOD_MS`] from the pass that just ran — which is the
/// supervisor's own clock, not a second one. The drain is therefore bounded by
/// the *earlier* of "the model is slow" and "the scan is due", and the scan
/// keeps its period whether or not a model is configured.
#[cfg(feature = "semantic-search")]
const SCAN_BOUND: std::time::Duration = std::time::Duration::from_millis(FULL_SCAN_PERIOD_MS);

/// Where a host reports what it did.
///
/// `serve` and the MCP server run behind a stdio protocol and their stderr is
/// a log; `watch` is a foreground command whose output a human is reading. The
/// passes are the same work, so the difference is presentation only, and it is
/// named rather than left to `println!` at four call sites.
///
/// stdout is never used by [`ReportSink::Background`]: on a stdio transport a
/// line on stdout is a corrupt protocol frame, not a log line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportSink {
    /// A foreground watcher: generation ids and gaps on stdout.
    Foreground,
    /// A server: the same facts on stderr, prefixed, never on stdout.
    Background { label: &'static str },
}

impl ReportSink {
    fn pass(&self, pass: &SupervisorPass) {
        match self {
            Self::Foreground => match pass.trigger {
                Some(PassTrigger::FullScan) => println!(
                    "SCAN {} — {} commit(s), full scan",
                    pass.generation_id, pass.commits
                ),
                _ => println!("INDEX {} — {} commit(s)", pass.generation_id, pass.commits),
            },
            Self::Background { label } => eprintln!(
                "{label}: {} {} — {} commit(s)",
                pass.generation_id,
                match pass.trigger {
                    Some(PassTrigger::FullScan) => "full scan",
                    Some(PassTrigger::Signalled) => "signalled",
                    None => "pass",
                },
                pass.commits
            ),
        }
    }

    fn problem(&self, message: &str) {
        match self {
            Self::Foreground => eprintln!("ERROR constellation maintenance: {message}"),
            Self::Background { label } => eprintln!("{label}: maintenance failed: {message}"),
        }
    }

    fn gap(&self, key: &str, gap: &RecoveryGap) {
        match self {
            Self::Foreground => eprintln!("WARN: {key} was not re-scheduled — {gap:?}"),
            Self::Background { label } => {
                eprintln!("{label}: {key} was not re-scheduled — {gap:?}")
            }
        }
    }

    fn note(&self, message: &str) {
        match self {
            Self::Foreground => eprintln!("{message}"),
            Self::Background { label } => eprintln!("{label}: {message}"),
        }
    }
}

/// What one turn of the loop decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tick {
    /// A capture pass ran and published.
    Passed,
    /// Nothing was due — no signal and no control scan elapsed.
    Idle,
}

/// A host running on its own task, and the handle that stops it.
pub struct MaintenanceRunner {
    stop_tx: std::sync::mpsc::Sender<()>,
    handle: tokio::task::JoinHandle<()>,
    // Also reachable before startup has installed the receiver bridge.
    control: DrainControl,
    ready: Option<tokio::sync::oneshot::Receiver<Result<(), String>>>,
}

impl MaintenanceRunner {
    /// Wait until watcher setup, startup settle, and the driver loop are live.
    pub async fn wait_ready(&mut self) -> Result<(), ConstellationError> {
        let receiver = self
            .ready
            .take()
            .ok_or_else(|| ConstellationError::IndexBusy {
                detail: "driver readiness has already been consumed".into(),
            })?;
        receiver
            .await
            .map_err(|_| ConstellationError::IndexBusy {
                detail: "maintenance driver stopped before startup".into(),
            })?
            .map_err(|detail| ConstellationError::IndexBusy { detail })
    }

    /// Ask the host to stop and wait for the task to finish.
    ///
    /// Bounded by what the host's own shutdown is bounded by: the watcher is
    /// dropped, the supervisor unregisters, and a native call still in flight
    /// is detached rather than waited on. A hung encoder therefore delays
    /// process exit by one *thread* the process is about to leave anyway, not
    /// indefinitely.
    pub async fn stop(mut self) {
        self.control.request_stop();
        let _ = self.stop_tx.send(());
        let _ = (&mut self.handle).await;
    }
}

impl Drop for MaintenanceRunner {
    fn drop(&mut self) {
        self.control.request_stop();
    }
}

/// A workspace's upkeep, held for as long as the process needs it.
///
/// Dropping a host is not a clean stop: the watcher and the registration go
/// with it, but a pass already running belongs to the supervisor and finishes
/// on its own. Call [`MaintenanceHost::shutdown`] when the process intends to
/// stop serving — it is the only path that reports what the pass did.
pub struct MaintenanceHost {
    workspace: std::path::PathBuf,
    capability: super::facade::MaintainCapability,
    supervisor: MaintenanceSupervisor,
    /// The stop request and the control-scan bound, shared with every drain
    /// this host runs.
    ///
    /// Held here rather than created per pass so a stop requested while a
    /// native call is in flight reaches the drain that is waiting on it. It is
    /// also the same object the loop watches, which is what makes "stop was
    /// requested" one fact rather than two independent signals that can
    /// disagree.
    control: DrainControl,
    /// Held for its lifetime: dropping the debouncer stops the OS watcher.
    debouncer: notify_debouncer_mini::Debouncer<notify::RecommendedWatcher>,
    events: std::sync::mpsc::Receiver<notify_debouncer_mini::DebounceEventResult>,
    watched: std::collections::BTreeSet<String>,
    sink: ReportSink,
}

impl MaintenanceHost {
    /// Start maintaining `capability`'s workspace, and capture once before
    /// returning.
    ///
    /// The caller supplies the capability; the host never mints one.
    ///
    /// # Why the capability is a parameter
    ///
    /// [`super::facade::MaintainCapability`] is the protocol's write token —
    /// the only way to reach `maintain_index` — and it is documented as issued
    /// by the resolver's Strict branch. A host that built its own would be a
    /// back door around exactly that: maintenance reached because a path could
    /// mint one, rather than because the caller was entitled to it.
    ///
    /// The caller therefore states *why* this workspace may be maintained, and
    /// the host serves the capability it is given. The workspace it watches is
    /// the capability's workspace, so the two cannot drift: a host started for
    /// an explicit `workspace: Y` watches Y, never the process's cwd.
    ///
    /// # Errors
    ///
    /// Propagated from watcher setup, and only from watcher setup. A host that
    /// started without watching the directories would silently never see the
    /// artifacts it was started for, so a partial start is not offered — but a
    /// *failed* startup pass is reported and the host still starts, because an
    /// index that could not be brought up to date is stale rather than broken,
    /// and a stale index still answers reads honestly.
    pub async fn start(
        capability: super::facade::MaintainCapability,
        sink: ReportSink,
    ) -> Result<Self, ConstellationError> {
        Self::start_with_control(capability, sink, DrainControl::never()).await
    }

    async fn start_with_control(
        capability: super::facade::MaintainCapability,
        sink: ReportSink,
        control: DrainControl,
    ) -> Result<Self, ConstellationError> {
        let workspace = capability.workspace().to_path_buf();
        // One supervisor per physical index. `register` is idempotent, so two
        // hosts that somehow reach the same index share state and serialise
        // their passes instead of racing for one owner lock.
        let supervisor = MaintenanceSupervisor::register(&workspace);

        let (tx, events) = std::sync::mpsc::channel();
        // The runtime's own debounce bound, not an arbitrary one: it is the
        // constant the maintenance protocol defines for folding a burst of
        // atomic saves into one capture.
        let mut debouncer =
            notify_debouncer_mini::new_debouncer(std::time::Duration::from_millis(DEBOUNCE_MS), tx)
                .map_err(|e| ConstellationError::Io {
                    detail: format!("cannot create the maintenance watcher: {e}"),
                })?;
        let mut watched = std::collections::BTreeSet::new();
        watch_artifact_dirs(&workspace, debouncer.watcher(), &mut watched)?;
        if watched.is_empty() {
            return Err(ConstellationError::Io {
                detail: format!(
                    "no artifact directories found under {} — run `forgeplan init` first",
                    workspace.display()
                ),
            });
        }

        let mut host = Self {
            workspace,
            capability,
            supervisor,
            control,
            debouncer,
            events,
            watched,
            sink,
        };
        if let Err(error) = host.run_pass("startup").await {
            host.supervisor.unregister();
            return Err(error);
        }
        #[cfg(feature = "semantic-search")]
        {
            let identity = host
                .capability
                .opened_root()?
                .persistent_identity()
                .map_err(|error| ConstellationError::SourceUnavailable {
                    detail: error.to_string(),
                })?;
            *host.supervisor.state.driver_identity.lock().map_err(|_| {
                ConstellationError::Io {
                    detail: "readiness driver identity lock poisoned".into(),
                }
            })? = Some(identity);
        }
        Ok(host)
    }

    /// The workspace this host maintains — the capability's, never the cwd.
    pub fn workspace(&self) -> &std::path::Path {
        &self.workspace
    }

    /// Drive this host on its own task until [`MaintenanceRunner::stop`].
    ///
    /// The join handle is returned rather than discarded on purpose. A
    /// detached task that outlived the server would keep a watcher and a
    /// registered supervisor alive after the process stopped serving, and the
    /// next process's publisher would then lose every pass to `index_busy`.
    pub fn drive(self) -> MaintenanceRunner {
        let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
        let control = self.control.clone();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let handle = tokio::spawn(async move {
            let mut host = self;
            #[cfg(feature = "semantic-search")]
            let _lease = {
                let state = host.supervisor.state.clone();
                if state
                    .driver_alive
                    .compare_exchange(
                        false,
                        true,
                        std::sync::atomic::Ordering::AcqRel,
                        std::sync::atomic::Ordering::Acquire,
                    )
                    .is_err()
                {
                    let _ = ready_tx.send(Err("a readiness driver is already active".into()));
                    return;
                }
                ReadinessDriverLease(state)
            };
            let _ = ready_tx.send(Ok(()));
            if let Err(e) = host.run_until(stop_rx).await {
                host.sink.problem(&e.to_string());
            }
            let sink = host.sink;
            if let Err(e) = host.shutdown().await {
                sink.note(&format!("maintenance host did not stop cleanly: {e}"));
            }
        });
        MaintenanceRunner {
            stop_tx,
            handle,
            control,
            ready: Some(ready_rx),
        }
    }

    /// Start the host **and** drive it on its own task.
    ///
    /// [`Self::start`] runs a startup capture, so awaiting it inline would make
    /// server startup wait for a full pass — the stdio transport would not open
    /// until the index had been reconciled, which is the opposite of what a
    /// read server should do. This spawns first and starts inside the task.
    ///
    /// The returned runner is the same handle [`Self::drive`] produces, so the
    /// caller still owns shutdown and nothing outlives it.
    ///
    /// # Errors
    ///
    /// Propagated from [`Self::start`] — watcher setup, or a workspace with no
    /// artifact directories. A caller that treats maintenance as optional can
    /// report and carry on; a caller that cannot must not pretend the host is
    /// running.
    pub async fn spawn(
        capability: super::facade::MaintainCapability,
        sink: ReportSink,
    ) -> Result<MaintenanceRunner, ConstellationError> {
        let host = Self::start_with_control(capability, sink, DrainControl::never()).await?;
        let mut runner = host.drive();
        runner.wait_ready().await?;
        Ok(runner)
    }

    /// Wait for work, then do at most one capture pass.
    ///
    /// Returns [`Tick::Idle`] when the supervisor says nothing is due — which
    /// is the common case, and the reason this is not "capture on every wake".
    pub async fn tick(&mut self) -> Result<Tick, ConstellationError> {
        self.absorb_events();
        // A directory created after startup has to be watched before the next
        // pass can see what is written into it. `forgeplan init` in a second
        // worktree, or a new artifact kind, both land this way.
        self.refresh_watches()?;
        self.run_pass("tick").await
    }

    /// Run the loop until `shutdown` fires, then shut down cleanly.
    ///
    /// The caller owns the signal because only it knows what "stop" means:
    /// Ctrl-C in a foreground watcher, a drained request in a server.
    ///
    /// # Stop is observed while a pass is in flight
    ///
    /// The signal arrives on a synchronous channel, so it cannot be awaited
    /// directly. It is bridged once, here, into [`DrainControl::cancelled`]:
    /// a blocking wait on the receiver flips the control's stop flag, and both
    /// the loop's wait and any drain already awaiting a native call observe
    /// the same flag.
    ///
    /// Without that bridge, a tick could not return before its drain finished —
    /// and a drain bounded only by the 120 s soft deadline makes a Ctrl-C wait
    /// up to two minutes while the encoder hangs. The give-up **abandons** the
    /// batch (the jobs stay durably pending, a late vector is discarded by its
    /// batch token) and never interrupts a storage commit: the completion of a
    /// batch is an `await` the give-up does not observe, so a commit that has
    /// started still runs to its end.
    pub async fn run_until(
        &mut self,
        shutdown: std::sync::mpsc::Receiver<()>,
    ) -> Result<(), ConstellationError> {
        let bridge = {
            let control = self.control.clone();
            // One blocking wait per host, not per tick: it ends when the
            // sender fires or drops, and it holds nothing else.
            tokio::task::spawn_blocking(move || {
                let _ = shutdown.recv();
                control.request_stop();
            })
        };
        loop {
            if self.control.stop_requested() {
                break;
            }
            // Waiting on a synchronous receiver here blocks the Tokio worker
            // and consumes the batch before tick can mark its source dirty.
            // Leave every notification queued for tick's nonblocking drain.
            //
            // The control is raced in so a stop does not wait for this tick to
            // finish: the pass observes the same flag from inside, and yields
            // within its result poll rather than at the 120 s deadline.
            let ticket_notification = async {
                #[cfg(feature = "semantic-search")]
                self.supervisor.state.ticket_notify.notified().await;
                #[cfg(not(feature = "semantic-search"))]
                std::future::pending::<()>().await;
            };
            tokio::select! {
                biased;
                () = self.control.cancelled() => {}
                () = ticket_notification => {}
                () = tokio::time::sleep(HOST_TICK) => {}
            }
            if self.control.stop_requested() {
                break;
            }
            #[cfg(feature = "semantic-search")]
            self.service_readiness_tickets().await?;
            if let Err(e) = self.tick().await {
                self.sink.problem(&e.to_string());
            }
        }
        // The bridge has already returned (it is what set the flag); joining it
        // keeps the blocking task's lifetime inside this call.
        let _ = bridge.await;
        Ok(())
    }

    /// Stop the host: stop signalling, let the in-flight pass finish, and
    /// unregister.
    ///
    /// # Four orders, all of them load-bearing
    ///
    /// 0. **A stop is requested first.** `DrainControl::request_stop` reaches
    ///    a drain that is already waiting on a native call, so `pass_finished`
    ///    below does not have to wait out the soft deadline to get the loop
    ///    back. Idempotent, so a `run_until` that already observed the signal
    ///    changes nothing.
    /// 1. **The watcher and the event channel go first.** They are fields of
    ///    `self`, dropped before this body runs, so no event can arrive at a
    ///    runtime that is stopping.
    /// 2. **An in-flight pass is awaited before the supervisor unregisters.**
    ///    [`MaintenanceSupervisor::shutdown`] is **synchronous** — it removes
    ///    the registry entry — and treating it as if it were `async` is how
    ///    "shutdown returned while a pass was still publishing" happens.
    ///    [`MaintenanceSupervisor::pass_finished`] is the explicit wait for a
    ///    pass that owns storage commits, so publication ownership is never
    ///    released underneath one.
    /// 3. **The registry entry goes first.** A concurrent `mark_dirty` cannot
    ///    hand work to a runtime nobody is driving.
    ///
    /// The supervisor owns no worker between drains: each drain spawns its
    /// isolated worker for that invocation's deadline and cancels and joins
    /// it before returning, so the supervisor's `ShutdownOutcome` is
    /// `Joined` and its shutdown never waits on a native call.
    pub async fn shutdown(self) -> Result<(), ConstellationError> {
        // (0). A stop requested here must reach a drain that is already
        // waiting on a native call, or `pass_finished` below would wait out
        // the soft deadline before the unregister that follows. Requesting it
        // is idempotent, so a `run_until` that already saw the signal changes
        // nothing.
        self.control.request_stop();
        // (1) and (2).
        self.supervisor.pass_finished().await;
        self.supervisor.shutdown()?;
        Ok(())
    }

    /// Fold every queued debounce batch into the dirty bit.
    fn absorb_events(&mut self) {
        while let Ok(batch) = self.events.try_recv() {
            let events = match batch {
                Ok(events) => events,
                Err(errors) => {
                    self.sink.problem(&format!("watch error: {errors:?}"));
                    mark_dirty(&self.workspace);
                    continue;
                }
            };
            if events.iter().any(|event| {
                event.kind == notify_debouncer_mini::DebouncedEventKind::Any
                    && (event
                        .path
                        .extension()
                        .is_some_and(|extension| extension == "md")
                        || event.path.file_name().is_some_and(|name| {
                            matches!(
                                name.to_str(),
                                Some("config.yaml" | ".forgeplanignore" | ".gitignore")
                            )
                        }))
            }) {
                // One bit, however many files the batch named. A burst of
                // atomic saves is one capture, not one capture per file.
                mark_dirty(&self.workspace);
            }
        }
    }

    #[cfg(feature = "semantic-search")]
    async fn service_readiness_tickets(&mut self) -> Result<(), ConstellationError> {
        loop {
            if self.control.stop_requested() {
                return Ok(());
            }
            let request = self
                .supervisor
                .state
                .tickets
                .lock()
                .map_err(|_| ConstellationError::Io {
                    detail: "readiness queue lock poisoned".into(),
                })?
                .pop_front();
            let Some(request) = request else {
                return Ok(());
            };
            if request.reply.is_closed() {
                continue;
            }
            let result = if std::time::Instant::now() >= request.deadline {
                Err(ConstellationError::IndexBusy {
                    detail: "readiness ticket expired".into(),
                })
            } else {
                let _pass = self.supervisor.state.pass_lock.lock().await;
                let mut target = request.target.clone();
                loop {
                    if self.control.stop_requested() {
                        break Err(ConstellationError::IndexBusy {
                            detail: "readiness ticket stopped".into(),
                        });
                    }
                    if std::time::Instant::now() >= request.deadline {
                        break Err(ConstellationError::IndexBusy {
                            detail: "readiness ticket expired".into(),
                        });
                    }
                    let proof = match settle_semantics_with_control(
                        &request.authorization,
                        request.deadline,
                        &self.control,
                    )
                    .await
                    {
                        Ok(proof) => proof,
                        Err(error) => break Err(error),
                    };
                    if readiness_matches(&target, &proof) {
                        break Ok(proof);
                    }
                    let capability = request.authorization.maintenance_capability();
                    let mut budget = super::capture::CaptureBudget::until(request.deadline);
                    let capture = match super::capture::capture_canonical_census_at_with_budget(
                        &super::capture::CaptureRequest::new(capability.workspace()),
                        super::capture::CaptureLimits::default(),
                        &mut budget,
                        capability.opened_root()?,
                    )
                    .await
                    {
                        Ok(capture) if capture.is_complete() => capture,
                        Ok(_) => {
                            break Err(ConstellationError::SourceUnavailable {
                                detail: "readiness ticket recapture is incomplete".into(),
                            });
                        }
                        Err(error) => break Err(error),
                    };
                    match proof.matches_capture(&request.authorization, &capture) {
                        Ok(true) => break Ok(proof),
                        Ok(false) => {}
                        Err(error) => break Err(error),
                    }
                    target = match semantic_readiness_target_with_control(
                        &request.authorization,
                        &capture,
                        request.deadline,
                        &self.control,
                    )
                    .await
                    {
                        Ok(target) => target,
                        Err(error) => break Err(error),
                    };
                }
            };
            let _ = request.reply.send(result);
        }
    }

    /// Watch artifact directories that appeared after startup.
    ///
    /// The set starts as what is already watched, so an unchanged directory is
    /// never re-watched: re-registering a watch on every tick would make the
    /// backend re-deliver its backlog each time and turn the control scan into
    /// a busy loop that looks like change.
    fn refresh_watches(&mut self) -> Result<(), ConstellationError> {
        let mut watched = std::mem::take(&mut self.watched);
        let result = watch_artifact_dirs(&self.workspace, self.debouncer.watcher(), &mut watched);
        self.watched = watched;
        result
    }

    /// One bounded capture pass, and the drain that follows it.
    ///
    /// The supervisor decides whether a pass is due; this only reacts to what
    /// it reports. A failed pass leaves the published generation untouched, so
    /// the index degrades to stale rather than to torn.
    async fn run_pass(&mut self, trigger_label: &str) -> Result<Tick, ConstellationError> {
        let deadline = std::time::Instant::now()
            + std::time::Duration::from_millis(INFERENCE_SOFT_DEADLINE_MS);
        let pass = match self
            .supervisor
            .capture_pass(
                &self.capability,
                super::capture::CaptureLimits::default(),
                deadline,
            )
            .await
        {
            Ok(pass) if pass.ran => pass,
            Ok(_) => return Ok(Tick::Idle),
            Err(error) => {
                self.supervisor
                    .state
                    .dirty
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                return Err(error);
            }
        };
        self.sink.pass(&pass);
        for (key, gap) in &pass.gaps {
            self.sink.gap(key, gap);
        }

        #[cfg(not(feature = "semantic-search"))]
        {
            let _ = trigger_label;
            self.sink.note(
                "structural index capture completed; semantic vectors remain pending without semantic-search",
            );
            Ok(Tick::Passed)
        }
        #[cfg(feature = "semantic-search")]
        {
            use std::sync::atomic::Ordering;

            let result = async {
                let home = semantic_user_home()?;
                let Some(authorization) = load_optional_semantic_authority_for(
                    self.capability.clone(),
                    &home,
                    super::authority::Operation::CachedMaintenance,
                    deadline,
                )
                .await?
                else {
                    self.sink
                        .note("structural index capture completed; semantic vectors remain pending without an existing grant");
                    return Ok(false);
                };

                self.control
                    .arm_scan(std::time::Instant::now() + SCAN_BOUND);
                settle_semantics_with_control(&authorization, deadline, &self.control).await?;
                Ok(true)
            }
            .await;
            self.control.disarm_scan();
            match result {
                Ok(true) => {
                    if let Ok(mut last) = self.supervisor.state.last_full_scan.lock() {
                        *last = Some(std::time::Instant::now());
                    }
                    self.sink
                        .note(&format!("{trigger_label}: semantic readiness verified"));
                    Ok(Tick::Passed)
                }
                Ok(false) => Ok(Tick::Passed),
                Err(error) => {
                    self.supervisor.state.dirty.store(true, Ordering::SeqCst);
                    Err(error)
                }
            }
        }
    }
}

/// A drain observation is not itself a proof of a fresh semantic view.
#[derive(Debug)]
pub enum DrainProgress {
    NoEligible {
        profile_id: String,
        eligibility: super::jobs::EligibilityReport,
    },
    Drained(super::facade::EmbeddingQueueOutcome),
}

/// Resolve a verified cached profile, obtaining its configured model only when
/// the workspace grant explicitly authorizes model acquisition.
#[cfg(feature = "semantic-search")]
pub fn resolve_authorized_profile(
    authorization: &super::authority::AuthorizedWorkspace,
    deadline: std::time::Instant,
) -> Result<super::jobs::ResolvedProfile, ConstellationError> {
    use super::facade;
    if std::time::Instant::now() >= deadline {
        return Err(ConstellationError::IndexBusy {
            detail: "deadline expired before model resolution".into(),
        });
    }
    authorization
        .authorize(super::authority::Operation::CachedMaintenance)
        .map_err(|error| ConstellationError::SourceUnavailable {
            detail: error.to_string(),
        })?;
    let policy = authorization.model_policy();
    let cache_dir = crate::embed::resolve_cache_dir();
    match resolve_cached_profile(
        &cache_dir,
        policy.repository(),
        facade::ENGINE_VERSION,
        policy.chunk_size(),
        deadline,
    ) {
        Ok(profile) => Ok(profile),
        Err(ConstellationError::ModelUnavailable { .. }) => {
            authorization
                .authorize(super::authority::Operation::ModelObtain)
                .map_err(|error| ConstellationError::ModelUnavailable {
                    detail: format!("model cache is missing and obtain is not authorized: {error}"),
                })?;
            if std::time::Instant::now() >= deadline {
                return Err(ConstellationError::IndexBusy {
                    detail: "deadline expired before model obtain".into(),
                });
            }
            crate::embed::obtain_model_until(policy.model(), deadline).map_err(|error| {
                ConstellationError::ModelUnavailable {
                    detail: format!("cannot obtain configured model: {error}"),
                }
            })?;
            if std::time::Instant::now() >= deadline {
                return Err(ConstellationError::IndexBusy {
                    detail: "deadline expired during model obtain".into(),
                });
            }
            resolve_cached_profile(
                &cache_dir,
                policy.repository(),
                facade::ENGINE_VERSION,
                policy.chunk_size(),
                deadline,
            )
        }
        Err(error) => Err(error),
    }
}

#[cfg(feature = "semantic-search")]
fn resolve_cached_profile(
    cache: &std::path::Path,
    repository: &str,
    engine: &str,
    body_prefix_chars: usize,
    deadline: std::time::Instant,
) -> Result<super::jobs::ResolvedProfile, ConstellationError> {
    if std::time::Instant::now() >= deadline {
        return Err(ConstellationError::IndexBusy {
            detail: "deadline expired before profile verification".into(),
        });
    }
    let control = crate::embed::ModelWorkerControl::new();
    crate::embed::resolve_profile_controlled(
        cache,
        repository,
        engine,
        body_prefix_chars,
        deadline,
        &control,
    )
    .map_err(|error| {
        if std::time::Instant::now() >= deadline {
            ConstellationError::IndexBusy {
                detail: "deadline expired during profile verification".into(),
            }
        } else {
            ConstellationError::ModelUnavailable {
                detail: format!("cached profile verification failed: {error:#}"),
            }
        }
    })
}

#[cfg(feature = "semantic-search")]
pub(crate) async fn await_controlled_model_task<T: Send + 'static>(
    mut task: tokio::task::JoinHandle<anyhow::Result<T>>,
    worker: &crate::embed::ModelWorkerControl,
    drain: &DrainControl,
    deadline: std::time::Instant,
    label: &str,
) -> Result<T, ConstellationError> {
    struct CancelWorkerOnDrop<'a>(&'a crate::embed::ModelWorkerControl);
    impl Drop for CancelWorkerOnDrop<'_> {
        fn drop(&mut self) {
            if let Err(error) = self.0.cancel_and_reap() {
                tracing::error!("failed to stop controlled model task on drop: {error}");
            }
        }
    }
    let _cancel_on_drop = CancelWorkerOnDrop(worker);
    loop {
        if let Some(reason) = drain.give_up() {
            worker
                .cancel_and_reap()
                .map_err(|error| ConstellationError::ModelUnavailable {
                    detail: format!("{label} worker could not be reaped: {error}"),
                })?;
            let _ = task.await;
            return Err(ConstellationError::IndexBusy {
                detail: format!("{label} interrupted: {}", DrainControl::describe(reason)),
            });
        }
        if std::time::Instant::now() >= deadline {
            worker
                .cancel_and_reap()
                .map_err(|error| ConstellationError::ModelUnavailable {
                    detail: format!("{label} worker could not be reaped: {error}"),
                })?;
            let _ = task.await;
            return Err(ConstellationError::IndexBusy {
                detail: format!("{label} deadline expired"),
            });
        }
        tokio::select! {
            result = &mut task => {
                if let Some(reason) = drain.give_up() {
                    worker.cancel_and_reap().map_err(|error| ConstellationError::ModelUnavailable {
                        detail: format!("{label} worker could not be reaped: {error}"),
                    })?;
                    return Err(ConstellationError::IndexBusy {
                        detail: format!("{label} interrupted: {}", DrainControl::describe(reason)),
                    });
                }
                return match result {
                    Ok(Ok(value)) if std::time::Instant::now() < deadline => Ok(value),
                    Ok(Ok(_)) =>
                        Err(ConstellationError::IndexBusy { detail: format!("{label} result arrived after deadline") }),
                    Ok(Err(error)) if std::time::Instant::now() >= deadline =>
                        Err(ConstellationError::IndexBusy { detail: format!("{label} deadline expired: {error}") }),
                    Ok(Err(error)) =>
                        Err(ConstellationError::ModelUnavailable { detail: format!("{label} failed: {error:#}") }),
                    Err(error) =>
                        Err(ConstellationError::ModelUnavailable { detail: format!("{label} task failed: {error}") }),
                };
            }
            _ = tokio::time::sleep(std::time::Duration::from_millis(20)) => {}
        }
    }
}

/// Resolve or explicitly obtain the authorized profile while the host stop and
/// control-scan signals remain able to kill and reap the active child.
#[cfg(feature = "semantic-search")]
pub async fn resolve_authorized_profile_controlled(
    authorization: &super::authority::AuthorizedWorkspace,
    deadline: std::time::Instant,
    drain: &DrainControl,
) -> Result<super::jobs::ResolvedProfile, ConstellationError> {
    use super::facade;
    authorization
        .authorize(super::authority::Operation::CachedMaintenance)
        .map_err(|error| ConstellationError::SourceUnavailable {
            detail: error.to_string(),
        })?;
    let policy = authorization.model_policy();
    let cache = crate::embed::resolve_cache_dir();
    let prefix = policy.chunk_size();
    let engine = facade::ENGINE_VERSION;
    let resolve = |control: &crate::embed::ModelWorkerControl| {
        let worker_control = control.clone();
        let cache = cache.clone();
        let repository = policy.repository().to_owned();
        tokio::task::spawn_blocking(move || {
            crate::embed::resolve_profile_controlled(
                &cache,
                &repository,
                engine,
                prefix,
                deadline,
                &worker_control,
            )
        })
    };
    let profile_control = crate::embed::ModelWorkerControl::new();
    match await_controlled_model_task(
        resolve(&profile_control),
        &profile_control,
        drain,
        deadline,
        "cached profile verification",
    )
    .await
    {
        Ok(profile) => Ok(profile),
        Err(ConstellationError::ModelUnavailable { .. }) => {
            authorization
                .authorize(super::authority::Operation::ModelObtain)
                .map_err(|error| ConstellationError::ModelUnavailable {
                    detail: format!("model cache is missing and obtain is not authorized: {error}"),
                })?;
            let obtain_control = crate::embed::ModelWorkerControl::new();
            let obtain_worker = obtain_control.clone();
            let model = policy.model().to_owned();
            let task = tokio::task::spawn_blocking(move || {
                crate::embed::obtain_model_until_controlled(&model, deadline, &obtain_worker)
            });
            await_controlled_model_task(
                task,
                &obtain_control,
                drain,
                deadline,
                "authorized model obtain",
            )
            .await?;
            let profile_control = crate::embed::ModelWorkerControl::new();
            await_controlled_model_task(
                resolve(&profile_control),
                &profile_control,
                drain,
                deadline,
                "cached profile verification",
            )
            .await
        }
        Err(error) => Err(error),
    }
}

/// The exact published generation and profile proven current at verification.
#[cfg(feature = "semantic-search")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemanticReadiness {
    pub generation_id: String,
    pub profile_id: String,
    pub(crate) section_layout_fingerprint: String,
    pub source_set_digest: String,
    pub workspace_identity: String,
    pub config_digest: String,
    pub manifest_sha256: String,
    pub artifacts_version: u64,
    pub relations_version: u64,
    pub sections_version: u64,
}

/// Verify readiness against confined pinned tables, not queue progress.
/// Callers must revalidate their read basis after this point.
#[cfg(feature = "semantic-search")]
pub async fn verify_semantic_readiness(
    authorization: &super::authority::AuthorizedWorkspace,
    deadline: std::time::Instant,
) -> Result<SemanticReadiness, ConstellationError> {
    verify_semantic_readiness_with_control(authorization, deadline, &DrainControl::never()).await
}

#[cfg(feature = "semantic-search")]
async fn verify_semantic_readiness_with_control(
    authorization: &super::authority::AuthorizedWorkspace,
    deadline: std::time::Instant,
    control: &DrainControl,
) -> Result<SemanticReadiness, ConstellationError> {
    use super::capture::{
        CaptureBudget, CaptureLimits, CaptureRequest, FilesystemSupport,
        capture_source_at_with_budget,
    };
    use super::lance_tables::{ConfinedReadTables, open_table_at_version_confined};
    use super::publisher::{
        RootedIndexPublisher, SectionsExpectation, VerificationRequest, verify_confined_pins,
    };
    use super::read_backend::{ConfinedReadBackend, ReadStage};
    use std::sync::Arc;
    use std::time::Instant;
    if control.give_up().is_some() {
        return Err(ConstellationError::IndexBusy {
            detail: "semantic readiness verification interrupted".into(),
        });
    }
    authorization
        .authorize(super::authority::Operation::CachedMaintenance)
        .map_err(|error| ConstellationError::SourceUnavailable {
            detail: error.to_string(),
        })?;
    let resolved = resolve_authorized_profile_controlled(authorization, deadline, control).await?;
    let profile_id = resolved.profile.profile_id();
    let capability = authorization.maintenance_capability();
    let root = capability.opened_root()?;
    let remaining = deadline
        .checked_duration_since(Instant::now())
        .ok_or_else(|| ConstellationError::IndexBusy {
            detail: "semantic readiness verification deadline expired".into(),
        })?;
    let owner = RootedIndexPublisher::acquire(root, capability.workspace(), remaining)?;
    let guard = crate::workspace::lock::acquire_rooted_workspace_lock(&owner, deadline)
        .await
        .map_err(|error| ConstellationError::Io {
            detail: error.to_string(),
        })?;
    let (descriptor, manifest) =
        owner
            .current()?
            .ok_or_else(|| ConstellationError::IndexGenerationUnavailable {
                detail: "semantic readiness requires a published generation".into(),
            })?;
    let marker = match owner.marker()? {
        super::storage::IndexProtocolState::Active(marker) => marker,
        _ => {
            return Err(ConstellationError::IndexGenerationUnavailable {
                detail: "semantic readiness requires an active marker".into(),
            });
        }
    };
    if marker.checkout_id != descriptor.checkout_id
        || marker.index_epoch != descriptor.index_epoch
        || descriptor.profile_id.as_deref() != Some(profile_id.as_str())
        || !manifest.pending_jobs.is_empty()
        || manifest
            .vector_repair_v1
            .as_ref()
            .is_some_and(|repair| repair.state != super::manifest::VectorRepairState::Completed)
    {
        return Err(ConstellationError::SourceUnavailable {
            detail: "published profile or durable semantic work is incomplete".into(),
        });
    }
    let manifest = Arc::new(manifest);
    let request =
        CaptureRequest::new(capability.workspace()).with_published_manifest(manifest.clone());
    let mut budget = CaptureBudget::until(deadline);
    let capture = capture_source_at_with_budget(
        &request,
        CaptureLimits::default(),
        &mut budget,
        root,
        &descriptor.checkout_id,
        descriptor.index_epoch,
        FilesystemSupport::Supported,
    )
    .await?;
    if !capture.is_complete()
        || capture.config_digest != descriptor.config_digest
        || capture.source_set_digest != descriptor.source_set_digest
        || resolved.profile.section_layout_fingerprint != capture.layout.fingerprint()
        || resolved.profile.body_prefix_chars != capture.body_prefix_chars
    {
        return Err(ConstellationError::SourceUnavailable {
            detail: "semantic capture does not match the published profile and generation".into(),
        });
    }
    let index = guard.index_dir().map_err(|error| ConstellationError::Io {
        detail: error.to_string(),
    })?;
    let read_index = index
        .as_read_dir()
        .map_err(|error| ConstellationError::Io {
            detail: error.to_string(),
        })?;
    let backend = Arc::new(ConfinedReadBackend::from_index(
        root,
        capability.workspace(),
        &read_index,
        Arc::new(ReadStage::new(deadline)),
    )?);
    let index_path = capability.workspace().join("lance");
    let versions = manifest.table_versions;
    let tables = ConfinedReadTables {
        artifacts: open_table_at_version_confined(
            &index_path,
            &marker,
            "artifacts",
            versions.artifacts,
            &backend,
        )
        .await?,
        relations: open_table_at_version_confined(
            &index_path,
            &marker,
            "relations",
            versions.relations,
            &backend,
        )
        .await?,
        sections: open_table_at_version_confined(
            &index_path,
            &marker,
            "sections",
            versions.sections,
            &backend,
        )
        .await?,
    };
    let expected: std::collections::BTreeMap<_, _> = capture
        .entries
        .iter()
        .map(|entry| (entry.canonical_key.clone(), entry.source_digest.clone()))
        .collect();
    if expected.len() != capture.entries.len() {
        return Err(ConstellationError::IndexGenerationUnavailable {
            detail: "duplicate captured artifact key".into(),
        });
    }
    let mut sections = std::collections::BTreeMap::new();
    for section in &capture.sections {
        let digest = expected.get(&section.parent_key).ok_or_else(|| {
            ConstellationError::IndexGenerationUnavailable {
                detail: "captured section has no parent".into(),
            }
        })?;
        if sections
            .insert(section.canonical_key.clone(), digest.clone())
            .is_some()
        {
            return Err(ConstellationError::IndexGenerationUnavailable {
                detail: "duplicate captured section key".into(),
            });
        }
    }
    let section_expectation = SectionsExpectation {
        version: versions.sections,
        digests: sections,
    };
    verify_confined_pins(
        &VerificationRequest {
            index_root: &index_path,
            marker: &marker,
            expected_version: versions.artifacts,
            expected: &expected,
            expected_relations_version: versions.relations,
            expected_edges: capture
                .artifacts
                .iter()
                .map(|artifact| artifact.outgoing.len())
                .sum(),
            expected_capture: Some(&capture),
            expected_sections: &section_expectation,
        },
        &tables,
        deadline,
    )
    .await
    .map_err(|error| match error {
        super::publisher::VerifyFailure::Deadline(error) => error,
        error => ConstellationError::IndexGenerationUnavailable {
            detail: format!("semantic pinned verification failed: {error}"),
        },
    })?;
    let eligibility = tables.semantic_eligibility(&capture, &profile_id).await?;
    let (eligible, unknown) = eligibility.outstanding_counts();
    if eligible != 0
        || unknown != 0
        || eligibility.current_keys().len() != capture.entries.len() + capture.sections.len()
    {
        return Err(ConstellationError::SourceUnavailable {
            detail: "pinned semantic rows are incomplete or unjudgeable".into(),
        });
    }
    let recheck = capture_source_at_with_budget(
        &request,
        CaptureLimits::default(),
        &mut budget,
        root,
        &descriptor.checkout_id,
        descriptor.index_epoch,
        FilesystemSupport::Supported,
    )
    .await?;
    let current_profile =
        resolve_authorized_profile_controlled(authorization, deadline, control).await?;
    if let Some(reason) = control.give_up() {
        return Err(ConstellationError::IndexBusy {
            detail: format!(
                "semantic readiness verification interrupted: {}",
                DrainControl::describe(reason)
            ),
        });
    }
    if !recheck.is_complete()
        || recheck.source_set_digest != capture.source_set_digest
        || recheck.config_digest != capture.config_digest
        || current_profile.profile != resolved.profile
        || current_profile.snapshot_root != resolved.snapshot_root
        || current_profile.snapshot_id != resolved.snapshot_id
        || owner.current()?.as_ref().map(|(current, _)| current) != Some(&descriptor)
        || owner.marker()?.marker() != Some(&marker)
    {
        return Err(ConstellationError::SourceUnavailable {
            detail: "semantic readiness basis changed during verification".into(),
        });
    }
    Ok(SemanticReadiness {
        generation_id: descriptor.generation_id,
        profile_id,
        section_layout_fingerprint: resolved.profile.section_layout_fingerprint,
        source_set_digest: descriptor.source_set_digest,
        workspace_identity: authorization.workspace_identity().to_owned(),
        config_digest: descriptor.config_digest,
        manifest_sha256: descriptor.manifest_sha256,
        artifacts_version: versions.artifacts,
        relations_version: versions.relations,
        sections_version: versions.sections,
    })
}

/// Readiness proof for the selected local index layout.
#[cfg(feature = "semantic-search")]
#[derive(Debug, Clone)]
pub enum SemanticSettle {
    Managed(SemanticReadiness),
    LegacyV5(Box<crate::db::store::IdentitySemanticReadiness>),
}

#[cfg(feature = "semantic-search")]
impl SemanticSettle {
    /// Match a fresh held census in the proof's own digest domain.
    /// Exact published tables are checked separately at selection.
    pub fn matches_capture(
        &self,
        authorization: &super::authority::AuthorizedWorkspace,
        census: &super::capture::CanonicalSourceCapture,
    ) -> Result<bool, ConstellationError> {
        let root = authorization.maintenance_capability().opened_root()?;
        if !census.is_complete() || !census.matches_root(root) {
            return Ok(false);
        }
        match self {
            Self::Managed(proof) => {
                let (config, source) = census.managed_digests(&proof.section_layout_fingerprint);
                Ok(
                    proof.workspace_identity == authorization.workspace_identity()
                        && proof.config_digest == config
                        && proof.source_set_digest == source,
                )
            }
            Self::LegacyV5(proof) => {
                if proof.workspace_identity() != authorization.workspace_identity() {
                    return Ok(false);
                }
                proof.matches_capture(census).map_err(|error| {
                    ConstellationError::SourceUnavailable {
                        detail: format!("v5 readiness source unavailable: {error}"),
                    }
                })
            }
        }
    }
}

/// Settle the authorized local layout without migrating it. Callers must
/// recapture using the returned proof and pin its exact versions before reads.
#[cfg(feature = "semantic-search")]
pub async fn settle_semantics(
    authorization: &super::authority::AuthorizedWorkspace,
    deadline: std::time::Instant,
) -> Result<SemanticSettle, ConstellationError> {
    settle_semantics_with_control(authorization, deadline, &DrainControl::never()).await
}

#[cfg(feature = "semantic-search")]
async fn settle_semantics_with_control(
    authorization: &super::authority::AuthorizedWorkspace,
    deadline: std::time::Instant,
    control: &DrainControl,
) -> Result<SemanticSettle, ConstellationError> {
    use super::capture::CaptureBudget;
    use super::read_selection::{DerivedIndexClass, classify_derived_index_at};
    if std::time::Instant::now() >= deadline {
        return Err(ConstellationError::IndexBusy {
            detail: "semantic settle deadline expired".into(),
        });
    }
    authorization
        .authorize(super::authority::Operation::CachedMaintenance)
        .map_err(|error| ConstellationError::SourceUnavailable {
            detail: error.to_string(),
        })?;
    let capability = authorization.maintenance_capability();
    let budget = CaptureBudget::until(deadline);
    let class =
        classify_derived_index_at(capability.opened_root()?, capability.workspace(), &budget)?;
    match class {
        DerivedIndexClass::Managed | DerivedIndexClass::Missing => {
            settle_managed_semantics_with_control(authorization, deadline, control)
                .await
                .map(SemanticSettle::Managed)
        }
        DerivedIndexClass::LegacyV5 => {
            crate::db::store::LanceStore::drain_identity_semantic_backlog_controlled(
                authorization,
                deadline,
                control,
            )
            .await
            .map_err(|error| {
                if control.give_up().is_some() || std::time::Instant::now() >= deadline {
                    ConstellationError::IndexBusy {
                        detail: format!("v5 semantic drain interrupted or expired: {error}"),
                    }
                } else {
                    ConstellationError::SourceUnavailable {
                        detail: format!("v5 semantic drain failed: {error}"),
                    }
                }
            })?;
            let proof = crate::db::store::LanceStore::verify_identity_semantic_ready(
                authorization,
                deadline,
            )
            .await
            .map_err(|error| ConstellationError::SourceUnavailable {
                detail: format!("v5 semantic readiness failed: {error}"),
            })?;
            Ok(SemanticSettle::LegacyV5(Box::new(proof)))
        }
        DerivedIndexClass::LegacyPreV5 => Err(ConstellationError::IndexProtocolMismatch {
            detail: "pre-v5 legacy index requires separately authorized migration".into(),
        }),
    }
}

/// Settle a caller-verified managed or missing-derived workspace in one
/// invocation. A v5 workspace must be routed through its own v5 maintainer.
#[cfg(all(feature = "semantic-search", test))]
pub(crate) async fn settle_managed_semantics(
    authorization: &super::authority::AuthorizedWorkspace,
    deadline: std::time::Instant,
) -> Result<SemanticReadiness, ConstellationError> {
    settle_managed_semantics_with_control(authorization, deadline, &DrainControl::never()).await
}

#[cfg(feature = "semantic-search")]
async fn settle_managed_semantics_with_control(
    authorization: &super::authority::AuthorizedWorkspace,
    deadline: std::time::Instant,
    control: &DrainControl,
) -> Result<SemanticReadiness, ConstellationError> {
    use super::capture::{
        CaptureBudget, CaptureLimits, CaptureRequest, capture_canonical_census_at_with_budget,
    };
    use std::time::{Duration, Instant};
    if Instant::now() >= deadline {
        return Err(ConstellationError::IndexBusy {
            detail: "semantic settle deadline expired".into(),
        });
    }
    authorization
        .authorize(super::authority::Operation::CachedMaintenance)
        .map_err(|error| ConstellationError::SourceUnavailable {
            detail: error.to_string(),
        })?;
    let profile = resolve_authorized_profile_controlled(authorization, deadline, control).await?;
    let capability = authorization.maintenance_capability();
    loop {
        if control.give_up().is_some() {
            return Err(ConstellationError::IndexBusy {
                detail: "semantic settle interrupted".into(),
            });
        }
        if Instant::now() >= deadline {
            return Err(ConstellationError::IndexBusy {
                detail: "semantic settle deadline expired".into(),
            });
        }
        let result = async {
            let census = capture_canonical_census_at_with_budget(
                &CaptureRequest::new(capability.workspace()),
                CaptureLimits::default(),
                &mut CaptureBudget::until(deadline),
                capability.opened_root()?,
            )
            .await?;
            let policy = super::authority::ModelPolicy::from_capture(&census).map_err(|error| {
                ConstellationError::SourceUnavailable {
                    detail: error.to_string(),
                }
            })?;
            if &policy != authorization.model_policy() {
                return Err(ConstellationError::SourceUnavailable {
                    detail: "configured model policy changed since authorization".into(),
                });
            }
            super::facade::maintain_index(capability, CaptureLimits::default(), deadline).await?;
            super::facade::claim_initial_embedding_profile(capability, &profile.profile, deadline)
                .await?;
            resume_existing_vector_repair(authorization, deadline, control).await?;
            drain_queue_if_configured(authorization, deadline, "semantic settle", control).await?;
            verify_semantic_readiness_with_control(authorization, deadline, control).await
        }
        .await;
        match result {
            Err(error)
                if matches!(
                    error.code(),
                    DiagnosticCode::IndexBusy | DiagnosticCode::SourceBusy
                ) =>
            {
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    return Err(ConstellationError::IndexBusy {
                        detail: "semantic settle deadline expired".into(),
                    });
                };
                if remaining.is_zero() {
                    return Err(ConstellationError::IndexBusy {
                        detail: "semantic settle deadline expired".into(),
                    });
                }
                tokio::time::sleep(remaining.min(Duration::from_millis(25))).await;
            }
            other => return other,
        }
    }
}

/// Drain the configured embedding queue under a verified local grant.
///
/// Missing model data may be obtained only when the same grant permits it.
/// Returned progress is not a fresh-view readiness proof; callers must still
/// select and verify the actual source/profile basis.
///
/// `label` prefixes the stderr report so `watch`, `serve`, `hook` and
/// `maintenance` lines are distinguishable.
///
/// `control` is the host's answer to "must this drain stop waiting now". A
/// caller with no loop to serve — a one-shot CLI drain, a git hook — passes
/// [`DrainControl::never`] and is bounded by `deadline` alone; a
/// [`MaintenanceHost`] passes its own, which yields the drain when the host is
/// stopping or when the control scan is owed, so neither is delayed by a hung
/// native call.
#[cfg(feature = "semantic-search")]
pub async fn drain_queue_if_configured(
    authorization: &super::authority::AuthorizedWorkspace,
    deadline: std::time::Instant,
    label: &str,
    control: &DrainControl,
) -> Result<DrainProgress, ConstellationError> {
    use super::facade;

    authorization
        .authorize(super::authority::Operation::CachedMaintenance)
        .map_err(|error| ConstellationError::SourceUnavailable {
            detail: format!("{label}: {error}"),
        })?;
    let capability = authorization.maintenance_capability();
    if control.stop_requested() {
        return Err(ConstellationError::IndexBusy {
            detail: format!("{label}: queue drain stopped before completion"),
        });
    }
    let model = authorization.model_policy().model();
    let resolved = resolve_authorized_profile_controlled(authorization, deadline, control).await?;
    let profile = resolved.profile.clone();
    // Admission and readiness inspect the held-root CURRENT under the owner.

    // Check stored eligibility before starting inference.
    // bindings admission uses before loading a model. Admission checks again
    // after model loading because the source may change while no owner is held.
    let eligibility =
        facade::tables_eligibility_report(capability, &profile.profile_id(), deadline).await?;
    if !eligibility.has_eligible() {
        let (_, unjudgeable) = eligibility.outstanding_counts();
        if unjudgeable > 0 {
            return Err(ConstellationError::SourceUnavailable {
                detail: format!(
                    "{label}: embedding eligibility cannot be judged for {unjudgeable} input(s)"
                ),
            });
        }
        return Ok(DrainProgress::NoEligible {
            profile_id: profile.profile_id(),
            eligibility,
        });
    }
    if control.stop_requested() {
        return Err(ConstellationError::IndexBusy {
            detail: format!("{label}: queue drain stopped before completion"),
        });
    }

    // A registered supervisor serializes drains. Wait for its current drain or
    // cooldown within this invocation rather than treating a skip as readiness.
    if let Some(supervisor) = MaintenanceSupervisor::registered(capability.workspace()) {
        loop {
            if let Some(outcome) = supervisor
                .drain_inference(capability, model, &resolved, deadline, control)
                .await?
            {
                report_drain_outcome(label, &outcome)?;
                return Ok(DrainProgress::Drained(outcome));
            }
            if control.give_up().is_some() {
                return Err(ConstellationError::IndexBusy {
                    detail: format!("{label}: semantic drain was interrupted"),
                });
            }
            let remaining = deadline
                .checked_duration_since(std::time::Instant::now())
                .ok_or_else(|| ConstellationError::IndexBusy {
                    detail: format!("{label}: semantic drain deadline expired"),
                })?;
            if remaining.is_zero() {
                return Err(ConstellationError::IndexBusy {
                    detail: format!("{label}: semantic drain deadline expired"),
                });
            }
            tokio::time::sleep(remaining.min(std::time::Duration::from_millis(25))).await;
        }
    }

    let mut worker = InferenceWorker::spawn_isolated_resolved(model, &resolved, deadline)?;
    let outcome =
        facade::drain_embedding_queue(capability, &profile, &mut worker, deadline, control).await;
    worker.cancel_and_join()?;
    let outcome = outcome?;
    report_drain_outcome(label, &outcome)?;
    Ok(DrainProgress::Drained(outcome))
}

#[cfg(feature = "semantic-search")]
fn report_drain_outcome(
    label: &str,
    outcome: &super::facade::EmbeddingQueueOutcome,
) -> Result<(), ConstellationError> {
    let (eligible, unjudgeable) = outcome.after.outstanding_counts();
    eprintln!(
        "{label}: queue progress — {} embedded, {} stale, {} failed, {} still eligible, {} unjudgeable",
        outcome.embedded, outcome.stale_completions, outcome.failed, eligible, unjudgeable,
    );
    if outcome.failed > 0 || eligible > 0 || unjudgeable > 0 {
        return Err(ConstellationError::SourceUnavailable {
            detail: format!("{label}: semantic queue remains incomplete"),
        });
    }
    Ok(())
}

#[cfg(all(test, feature = "semantic-search"))]
#[test]
fn drain_report_refuses_failed_and_unjudgeable_work() {
    use super::jobs::{Eligibility, EligibilityReport};
    let mut outcome = super::facade::EmbeddingQueueOutcome {
        generation_id: "gen-1".into(),
        profile_id: "profile".into(),
        before: EligibilityReport::default(),
        embedded: 0,
        stale_completions: 0,
        failed: 0,
        after: EligibilityReport::default(),
    };
    assert!(report_drain_outcome("test", &outcome).is_ok());
    outcome.failed = 1;
    assert!(report_drain_outcome("test", &outcome).is_err());
    outcome.failed = 0;
    outcome.after.record(
        "PRD-001",
        Eligibility::CannotJudge {
            reason: "missing digest".into(),
        },
    );
    assert!(report_drain_outcome("test", &outcome).is_err());
    outcome.after.record("PRD-001", Eligibility::Eligible);
    assert!(report_drain_outcome("test", &outcome).is_err());
}

/// A feature-off build cannot complete semantic work.
#[cfg(not(feature = "semantic-search"))]
pub async fn drain_queue_if_configured(
    _authorization: &super::authority::AuthorizedWorkspace,
    _deadline: std::time::Instant,
    label: &str,
    _control: &DrainControl,
) -> Result<DrainProgress, ConstellationError> {
    Err(semantic_build_unavailable(label))
}

#[cfg(not(feature = "semantic-search"))]
fn semantic_build_unavailable(label: &str) -> ConstellationError {
    ConstellationError::ModelUnavailable {
        detail: format!("{label}: this build has no semantic-search feature"),
    }
}

#[cfg(all(test, not(feature = "semantic-search")))]
#[test]
fn feature_off_drain_reports_unavailable_instead_of_ready() {
    let result = semantic_build_unavailable("test");
    assert!(matches!(
        result,
        ConstellationError::ModelUnavailable { .. }
    ));
}

/// Watch every artifact directory that exists, and only those.
///
/// The set is what makes this incremental: an already-watched directory is not
/// re-watched. Only artifact directories — never the index, the model cache or
/// any other output of the host itself, because a host that watches its own
/// writes wakes on every publish and schedules the next pass it will publish.
///
/// # Recursive, and why it has to be
///
/// `ARTIFACT_DIRS` names the *top-level* artifact directories, and everything
/// the index actually reads lives below them: `prds/PRD-074/PRD-074-auth.md`
/// is a supported layout, and so is a grouped `prds/by-status/…`. A
/// non-recursive watch sees the directory creation and nothing inside it, so
/// the file the query is about produces no event — the change then waits for
/// the next control scan, up to a full [`FULL_SCAN_PERIOD_MS`] later. That
/// turns "no longer than one control-scan period" from a guarantee into an
/// accident, and it is exactly what the control scan exists to make safe.
fn watch_artifact_dirs(
    workspace: &std::path::Path,
    watcher: &mut dyn notify::Watcher,
    watched: &mut std::collections::BTreeSet<String>,
) -> Result<(), ConstellationError> {
    for dir_name in crate::workspace::ARTIFACT_DIRS {
        if watched.contains(*dir_name) {
            continue;
        }
        let dir = workspace.join(dir_name);
        if dir.is_dir() {
            watcher
                .watch(&dir, notify::RecursiveMode::Recursive)
                .map_err(|e| ConstellationError::Io {
                    detail: format!("cannot watch {}: {e}", dir.display()),
                })?;
            watched.insert((*dir_name).to_string());
        }
    }
    Ok(())
}
