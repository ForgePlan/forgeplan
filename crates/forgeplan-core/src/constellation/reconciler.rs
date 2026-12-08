//! Pure reconcile planning: what a confirmed capture means against the
//! generation that is published right now.
//!
//! This module computes the delta and nothing else. It opens no store, takes
//! no lock and writes nothing — the publisher in P2 turns a [`ReconcilePlan`]
//! into staged table commits under the owner lock. Keeping the decision pure
//! is what makes "a failed scan never deletes" testable without a database:
//! the law lives in [`plan_reconcile`], not in a side effect.
//!
//! # The delete law
//!
//! A `Delete` is emitted for a published entry only when the capture that
//! observed its absence was **complete**. An unreadable file, an invalid
//! frontmatter, an identity collision, or a capture that ran out of budget
//! all leave the previous row `Retain`ed. A scan that could not look is not
//! evidence of absence — treating it as one is precisely how a transient
//! `EACCES` destroys a row that was fine a second earlier.

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

use super::capture::{CapturedSourceView, Coverage};
// Defined at the `constellation` root; `capture`'s import of it is private.
use super::SourceDiagnostic;
use super::jobs::SemanticState;
use super::manifest::{GenerationManifest, Tombstone};

/// What publishing a capture would do to one canonical key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeltaAction {
    /// Not present in the published generation.
    Create,
    /// Present, but the captured bytes differ from the published ones.
    Update,
    /// Published and captured digests agree; nothing to stage.
    Unchanged,
    /// Published, and a complete capture proved the source is gone.
    Delete,
    /// Published, but this capture could not prove anything about it — keep
    /// the row and report why.
    Retain,
    /// Enumerated but unusable (invalid, unreadable, colliding). Never staged
    /// from this capture; never deleted either.
    Exclude,
}

/// Per-artifact decision of one reconcile plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactDelta {
    pub canonical_key: Option<String>,
    /// The canonical key the **published** row at this path carried, when it
    /// differs from the captured one — an Update that is also a re-key (a
    /// slug or display-id edit, not a move). `None` on every other delta
    /// shape, including an Update whose key survived.
    ///
    /// Deltas match by `relative_path`, so this is the only place the
    /// outgoing key is still visible: the merge batch and the changed-keys
    /// set both name the *new* key, and without it the old key's row and its
    /// outgoing edges survive the pass — the leak that made a re-keyed
    /// artifact fail post-commit verification forever.
    #[serde(default)]
    pub old_canonical_key: Option<String>,
    pub relative_path: String,
    pub action: DeltaAction,
    pub source_digest: Option<String>,
    pub input_digest: Option<String>,
    pub profile_id: Option<String>,
    pub semantic_state: SemanticState,
    pub row_revision: u64,
    pub incarnation: u64,
    pub diagnostic_codes: Vec<String>,
}

/// The complete decision for one reconcile pass.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReconcilePlan {
    pub deltas: Vec<ArtifactDelta>,
    pub tombstones: Vec<Tombstone>,
    pub coverage: Coverage,
    pub diagnostics: Vec<SourceDiagnostic>,
    /// Whether this plan may be staged at all. A partial capture produces a
    /// plan that is reportable but not publishable.
    pub publishable: bool,
}

impl ReconcilePlan {
    /// Count of deltas in one action.
    pub fn count(&self, action: DeltaAction) -> usize {
        self.deltas.iter().filter(|d| d.action == action).count()
    }

    /// The delta for one path, if the plan mentions it.
    pub fn for_path(&self, relative_path: &str) -> Option<&ArtifactDelta> {
        self.deltas
            .iter()
            .find(|d| d.relative_path == relative_path)
    }
}

/// Plan the delta between a confirmed capture and the published generation.
///
/// `previous` is the manifest that `CURRENT` currently selects. `None` means
/// the index is uninitialized, in which case everything captured is a
/// `Create` and nothing can be deleted.
pub fn plan_reconcile(
    captured: &CapturedSourceView,
    previous: Option<&GenerationManifest>,
) -> ReconcilePlan {
    let previous_entries = previous.map(|m| m.source_entries.as_slice()).unwrap_or(&[]);
    let same_interpretation = previous.is_some_and(|m| m.config_digest == captured.config_digest);

    let mut deltas: Vec<ArtifactDelta> = Vec::new();
    let mut tombstones: Vec<Tombstone> = Vec::new();

    // Enumerated paths that produced no current row. A path the previous
    // generation already published is *not* excluded here — the third loop
    // below retains that row, and emitting both deltas for one path would
    // leave the publisher two contradictory instructions for the same row.
    for unusable in &captured.unusable {
        if previous_entries
            .iter()
            .any(|e| e.relative_path == unusable.relative_path)
        {
            continue;
        }
        deltas.push(ArtifactDelta {
            canonical_key: unusable.canonical_key.clone(),
            old_canonical_key: None,
            relative_path: unusable.relative_path.clone(),
            action: DeltaAction::Exclude,
            source_digest: None,
            input_digest: None,
            profile_id: None,
            semantic_state: SemanticState::Unavailable,
            row_revision: 0,
            incarnation: 0,
            diagnostic_codes: vec![unusable.code.as_str().to_string()],
        });
    }

    for entry in &captured.entries {
        // Rows are matched by path, not by canonical key: a rename keeps the
        // key but must land as Delete(old path) + Create(new path) — matching
        // by key would report Unchanged and leave the old path alive forever.
        let previous_entry = previous_entries
            .iter()
            .find(|e| e.relative_path == entry.relative_path);
        let action = match previous_entry {
            None => DeltaAction::Create,
            Some(prev)
                if same_interpretation
                    && prev.source_digest == entry.source_digest
                    && prev.input_digest == entry.input_digest
                    && prev.canonical_key == entry.canonical_key =>
            {
                DeltaAction::Unchanged
            }
            Some(_) => DeltaAction::Update,
        };
        deltas.push(ArtifactDelta {
            canonical_key: Some(entry.canonical_key.clone()),
            // The key the row at this path answered to before the edit. A
            // re-key is only observable here — downstream, the batch row and
            // the changed-keys set both name the new key — so the outgoing
            // key's relations and sections can only be deleted by carrying
            // it forward on the delta.
            old_canonical_key: previous_entry
                .filter(|prev| prev.canonical_key != entry.canonical_key)
                .map(|prev| prev.canonical_key.clone()),
            relative_path: entry.relative_path.clone(),
            action,
            source_digest: Some(entry.source_digest.clone()),
            input_digest: entry.input_digest.clone(),
            profile_id: entry.profile_id.clone(),
            semantic_state: entry.semantic_state,
            row_revision: entry.row_revision,
            incarnation: entry.incarnation,
            diagnostic_codes: entry.diagnostic_codes.clone(),
        });
    }

    // Everything the last generation published that this capture neither
    // produced a row for nor enumerated at all.
    for prev in previous_entries {
        if captured
            .entries
            .iter()
            .any(|e| e.relative_path == prev.relative_path)
        {
            continue;
        }
        if captured.enumerated_paths.contains(&prev.relative_path) {
            // The path is still there but produced no row — unreadable,
            // invalid or colliding. Keeping it is the only safe answer.
            deltas.push(ArtifactDelta {
                canonical_key: Some(prev.canonical_key.clone()),
                old_canonical_key: None,
                relative_path: prev.relative_path.clone(),
                action: DeltaAction::Retain,
                source_digest: Some(prev.source_digest.clone()),
                input_digest: prev.input_digest.clone(),
                profile_id: prev.profile_id.clone(),
                semantic_state: prev.semantic_state,
                row_revision: prev.row_revision,
                incarnation: prev.incarnation,
                diagnostic_codes: captured
                    .unusable
                    .iter()
                    .find(|u| u.relative_path == prev.relative_path)
                    .map(|u| vec![u.code.as_str().to_string()])
                    .unwrap_or_default(),
            });
            continue;
        }
        if !captured.is_complete() {
            // The capture could not prove absence. Never delete on a
            // partial observation.
            deltas.push(ArtifactDelta {
                canonical_key: Some(prev.canonical_key.clone()),
                old_canonical_key: None,
                relative_path: prev.relative_path.clone(),
                action: DeltaAction::Retain,
                source_digest: Some(prev.source_digest.clone()),
                input_digest: prev.input_digest.clone(),
                profile_id: prev.profile_id.clone(),
                semantic_state: prev.semantic_state,
                row_revision: prev.row_revision,
                incarnation: prev.incarnation,
                diagnostic_codes: Vec::new(),
            });
            continue;
        }
        deltas.push(ArtifactDelta {
            canonical_key: Some(prev.canonical_key.clone()),
            old_canonical_key: None,
            relative_path: prev.relative_path.clone(),
            action: DeltaAction::Delete,
            source_digest: Some(prev.source_digest.clone()),
            input_digest: prev.input_digest.clone(),
            profile_id: prev.profile_id.clone(),
            semantic_state: prev.semantic_state,
            row_revision: prev.row_revision,
            incarnation: prev.incarnation,
            diagnostic_codes: Vec::new(),
        });
        tombstones.push(Tombstone {
            canonical_key: prev.canonical_key.clone(),
            relative_path: prev.relative_path.clone(),
            source_digest: prev.source_digest.clone(),
            // The retired row's own incarnation. A recreate that reuses it
            // would be indistinguishable from the row that was deleted.
            incarnation: prev.incarnation,
            observed_at: captured.evaluated_at.clone(),
        });
    }

    // Tombstone retention. A confirmed delete is not a one-generation fact:
    // the key may stay absent for many passes, and the recreate that finally
    // happens must still skip past the incarnation it retired. So a tombstone
    // survives every pass in which its key remains absent, and is dropped only
    // when the key is **back and usable** — at which point capture has already
    // minted an incarnation above it, so the record has done its job.
    //
    // "Usable" is the load-bearing word, and the set is built from
    // `captured.entries` alone. An **unusable** source still names a canonical
    // key, and counting that as presence retired the tombstone for a document
    // that had not come back: a file restored to disk with malformed
    // frontmatter, or colliding with another file's id, kept its key visible
    // while carrying no row at all. The next pass — the one where the file is
    // repaired — then found no tombstone, minted `incarnation: 1` from nothing,
    // and reproduced the retired document's identity exactly: its vector would
    // be preserved onto the replacement and its outstanding job would be
    // satisfied by a row that describes different bytes.
    //
    // Retaining through an unusable pass costs nothing and is the conservative
    // direction: one wasted incarnation increment on the repair, against a
    // reused identity if the tombstone were dropped.
    //
    // A partial capture retires nothing (`tombstones` is empty above) but must
    // not *lose* what was already retired either: absence it could not prove
    // is not evidence that the delete was undone.
    let present: BTreeSet<&str> = captured
        .entries
        .iter()
        .map(|entry| entry.canonical_key.as_str())
        .collect();
    if let Some(previous) = previous {
        let mut carried: Vec<Tombstone> = previous
            .tombstones
            .iter()
            .filter(|tombstone| !present.contains(tombstone.canonical_key.as_str()))
            .cloned()
            .collect();
        carried.append(&mut tombstones);
        tombstones = carried;
    }

    deltas.sort_by(|a, b| a.relative_path.as_bytes().cmp(b.relative_path.as_bytes()));
    tombstones.sort_by(|a, b| a.relative_path.as_bytes().cmp(b.relative_path.as_bytes()));

    ReconcilePlan {
        deltas,
        tombstones,
        coverage: captured.coverage,
        diagnostics: captured.diagnostics.clone(),
        publishable: captured.is_complete(),
    }
}

pub(super) type VectorRepairPlan = (
    super::manifest::VectorRepairRecord,
    std::collections::BTreeMap<String, super::manifest::PendingArtifactJobs>,
    Vec<super::lance_tables::ObservedVectorRow>,
);

/// Build the artifact-only quarantine cohort from the exact pinned rows.
/// This performs no writes; the caller must hold the publisher owner and
/// publish the result together with the conditional row updates.
#[cfg(test)]
pub(super) fn plan_vector_repair(
    capture: &CapturedSourceView,
    previous: &GenerationManifest,
    descriptor: &super::manifest::CurrentDescriptor,
    rows: &[super::lance_tables::ObservedVectorRow],
    repair_id: &str,
) -> Result<VectorRepairPlan, super::ConstellationError> {
    use super::manifest::{
        VectorRepairMember, VectorRepairMemberState, VectorRepairRecord, VectorRepairState,
    };
    let invalid = |detail: &str| super::ConstellationError::IndexGenerationUnavailable {
        detail: format!("vector repair baseline: {detail}"),
    };
    if repair_id.is_empty()
        || !capture.is_complete()
        || capture.source_set_digest != previous.source_set_digest
        || capture.config_digest != previous.config_digest
        || capture.checkout_id != previous.checkout_id
        || capture.index_epoch != previous.index_epoch
        || descriptor.generation_id != previous.generation_id
        || descriptor.checkout_id != previous.checkout_id
        || descriptor.index_epoch != previous.index_epoch
        || descriptor.source_set_digest != previous.source_set_digest
        || descriptor.config_digest != previous.config_digest
        || previous.vector_repair_v1.is_some()
        || rows.len() > 2048
    {
        return Err(invalid("incomplete, moved, or oversized capture"));
    }
    let mut entries = std::collections::BTreeMap::new();
    for entry in &capture.entries {
        if entries
            .insert(entry.canonical_key.as_str(), entry)
            .is_some()
        {
            return Err(invalid("duplicate captured key"));
        }
    }
    let mut seen = BTreeSet::new();
    let mut members = std::collections::BTreeMap::new();
    let mut jobs = previous.pending_jobs.clone();
    let mut selected = Vec::new();
    for row in rows {
        if !seen.insert(row.key.as_str()) {
            return Err(invalid("duplicate physical row"));
        }
        let entry = entries
            .get(row.key.as_str())
            .ok_or_else(|| invalid("row absent from capture"))?;
        let old_job = previous
            .pending_jobs
            .get(&row.key)
            .and_then(|group| group.inputs.get(&row.key));
        if row.binding.semantic_state.as_deref() == Some("unavailable")
            && row.binding.profile_id.is_none()
            && !row.has_vector
            && old_job.is_none()
        {
            continue;
        }
        if let Some(group) = jobs.get_mut(&row.key) {
            group.inputs.remove(&row.key);
            if group.inputs.is_empty() {
                jobs.remove(&row.key);
            }
        }
        let binding = descriptor
            .profile_id
            .as_deref()
            .and_then(|profile| super::publisher::binding_for(entry, profile).ok());
        let observed = &row.binding;
        let matches_capture = observed.index_epoch == Some(entry.index_epoch)
            && entry.index_epoch != 0
            && !entry.checkout_id.is_empty()
            && entry.incarnation != 0
            && entry.row_revision != 0
            && !entry.source_digest.is_empty()
            && observed.checkout_id.as_deref() == Some(entry.checkout_id.as_str())
            && observed.incarnation == Some(entry.incarnation)
            && observed.row_revision == Some(entry.row_revision)
            && observed.source_digest.as_deref() == Some(entry.source_digest.as_str())
            && observed.input_digest.as_deref() == entry.input_digest.as_deref()
            && entry.input_digest.as_ref().is_some_and(|digest| {
                capture.artifact(&row.key).is_some_and(|artifact| {
                    super::jobs::embedding_input_digest(
                        &artifact.title,
                        &artifact.body,
                        capture.body_prefix_chars,
                    ) == *digest
                })
            });
        let mut token = None;
        if matches_capture
            && let Some(binding) = binding
            && observed.profile_id.as_deref() == Some(binding.profile_id.as_str())
        {
            let job = super::jobs::EmbeddingJob::for_binding(&binding, repair_id)?;
            if old_job.is_some_and(|old| old.captured_input_ref == job.captured_input_ref) {
                return Err(invalid("repair admission token repeats an existing job"));
            }
            token = Some(job.captured_input_ref.clone());
            jobs.entry(row.key.clone())
                .or_default()
                .inputs
                .insert(row.key.clone(), job);
        }
        members.insert(
            row.key.clone(),
            VectorRepairMember {
                observed: row.binding.clone(),
                state: if matches_capture {
                    VectorRepairMemberState::Pending
                } else {
                    VectorRepairMemberState::Unresolved
                },
                job_token: token,
            },
        );
        selected.push(row.clone());
    }
    if seen.len() != entries.len()
        || previous.source_entries.len() != entries.len()
        || previous.source_entries.iter().any(|old| {
            entries.get(old.canonical_key.as_str()).is_none_or(|entry| {
                old.relative_path != entry.relative_path
                    || old.checkout_id != entry.checkout_id
                    || old.index_epoch != entry.index_epoch
                    || old.incarnation != entry.incarnation
                    || old.row_revision != entry.row_revision
                    || old.source_digest != entry.source_digest
                    || old.input_digest != entry.input_digest
            })
        })
    {
        return Err(invalid("physical and captured membership differ"));
    }
    let state = if members.is_empty() {
        VectorRepairState::Completed
    } else {
        VectorRepairState::Quarantined
    };
    Ok((
        VectorRepairRecord {
            version: 1,
            repair_id: repair_id.to_owned(),
            baseline: descriptor.clone(),
            baseline_versions: previous.table_versions,
            state,
            members,
        },
        jobs,
        selected,
    ))
}

/// Plan quarantine from confirmed canonical bytes without opening a tokenizer.
/// If the old layout cannot be authenticated, retain every cohort member as
/// unresolved rather than minting a job against an unproved configuration.
pub(super) fn plan_canonical_vector_repair(
    capture: &super::capture::CanonicalSourceCapture,
    previous: &GenerationManifest,
    descriptor: &super::manifest::CurrentDescriptor,
    rows: &[super::lance_tables::ObservedVectorRow],
    repair_id: &str,
) -> Result<VectorRepairPlan, super::ConstellationError> {
    use super::manifest::{
        VectorRepairMember, VectorRepairMemberState, VectorRepairRecord, VectorRepairState,
    };
    let invalid = |detail: &str| super::ConstellationError::IndexGenerationUnavailable {
        detail: format!("canonical vector repair: {detail}"),
    };
    if !capture.is_complete()
        || repair_id.is_empty()
        || rows.len() > 2048
        || previous.vector_repair_v1.is_some()
        || descriptor.generation_id != previous.generation_id
        || descriptor.checkout_id != previous.checkout_id
        || descriptor.index_epoch != previous.index_epoch
        || descriptor.source_set_digest != previous.source_set_digest
        || descriptor.config_digest != previous.config_digest
    {
        return Err(invalid("incomplete capture or moved baseline"));
    }
    let fingerprint = previous
        .section_bindings
        .first()
        .map(|section| section.layout_fingerprint.as_str());
    if let Some(fingerprint) = fingerprint {
        if fingerprint.is_empty()
            || previous
                .section_bindings
                .iter()
                .any(|section| section.layout_fingerprint != fingerprint)
        {
            return Err(invalid("published section layouts are inconsistent"));
        }
        let (config, source) = capture.managed_digests(fingerprint);
        if config != previous.config_digest || source != previous.source_set_digest {
            return Err(invalid(
                "canonical bytes do not match the published layout-bound baseline",
            ));
        }
    }
    let prefix = match capture.config_bytes() {
        Some(bytes) => crate::workspace::init::decode_config(bytes)
            .map_err(|error| invalid(&format!("invalid captured config: {error}")))?
            .embedding
            .map(|embedding| embedding.chunk_size)
            .unwrap_or(super::jobs::DEFAULT_BODY_PREFIX_CHARS),
        None => super::jobs::DEFAULT_BODY_PREFIX_CHARS,
    };
    let mut entries = std::collections::BTreeMap::new();
    for entry in &previous.source_entries {
        let artifact = capture
            .artifact(&entry.canonical_key)
            .ok_or_else(|| invalid("published artifact is absent from capture"))?;
        if artifact.relative_path != entry.relative_path
            || artifact.source_digest != entry.source_digest
            || entries
                .insert(entry.canonical_key.as_str(), entry)
                .is_some()
        {
            return Err(invalid("published artifacts differ from canonical bytes"));
        }
    }
    if capture.artifacts().len() != entries.len() || rows.len() != entries.len() {
        return Err(invalid(
            "physical, published and canonical membership differ",
        ));
    }
    let mut members = std::collections::BTreeMap::new();
    let mut jobs = previous.pending_jobs.clone();
    let mut selected = Vec::new();
    let mut seen = BTreeSet::new();
    for row in rows {
        if !seen.insert(row.key.as_str()) {
            return Err(invalid("duplicate physical artifact"));
        }
        let entry = entries
            .get(row.key.as_str())
            .ok_or_else(|| invalid("physical artifact is absent from manifest"))?;
        let old_job = previous
            .pending_jobs
            .get(&row.key)
            .and_then(|group| group.inputs.get(&row.key));
        if row.binding.semantic_state.as_deref() == Some("unavailable")
            && row.binding.profile_id.is_none()
            && !row.has_vector
            && old_job.is_none()
        {
            continue;
        }
        if let Some(group) = jobs.get_mut(&row.key) {
            group.inputs.remove(&row.key);
            if group.inputs.is_empty() {
                jobs.remove(&row.key);
            }
        }
        let observed = &row.binding;
        let artifact = capture
            .artifact(&row.key)
            .ok_or_else(|| invalid("missing captured artifact"))?;
        let judgeable = fingerprint.is_some()
            && observed.index_epoch == Some(entry.index_epoch)
            && entry.index_epoch != 0
            && observed.checkout_id.as_deref() == Some(entry.checkout_id.as_str())
            && !entry.checkout_id.is_empty()
            && observed.incarnation == Some(entry.incarnation)
            && entry.incarnation != 0
            && observed.row_revision == Some(entry.row_revision)
            && entry.row_revision != 0
            && observed.source_digest.as_deref() == Some(entry.source_digest.as_str())
            && observed.input_digest.as_deref() == entry.input_digest.as_deref()
            && entry.input_digest.as_deref().is_some_and(|digest| {
                super::jobs::embedding_input_digest(&artifact.title, &artifact.body, prefix)
                    == digest
            });
        let mut token = None;
        if judgeable
            && let Some(profile) = descriptor.profile_id.as_deref()
            && observed.profile_id.as_deref() == Some(profile)
        {
            let binding = super::publisher::binding_for(entry, profile)?;
            let job = super::jobs::EmbeddingJob::for_binding(&binding, repair_id)?;
            if old_job.is_some_and(|old| old.captured_input_ref == job.captured_input_ref) {
                return Err(invalid("repair token repeats an existing job"));
            }
            token = Some(job.captured_input_ref.clone());
            jobs.entry(row.key.clone())
                .or_default()
                .inputs
                .insert(row.key.clone(), job);
        }
        members.insert(
            row.key.clone(),
            VectorRepairMember {
                observed: row.binding.clone(),
                state: if judgeable {
                    VectorRepairMemberState::Pending
                } else {
                    VectorRepairMemberState::Unresolved
                },
                job_token: token,
            },
        );
        selected.push(row.clone());
    }
    if fingerprint.is_none() && members.is_empty() {
        return Err(invalid(
            "historical layout is unknown and no cohort can represent that uncertainty",
        ));
    }
    let state = if members.is_empty() {
        VectorRepairState::Completed
    } else {
        VectorRepairState::Quarantined
    };
    Ok((
        VectorRepairRecord {
            version: 1,
            repair_id: repair_id.to_owned(),
            baseline: descriptor.clone(),
            baseline_versions: previous.table_versions,
            state,
            members,
        },
        jobs,
        selected,
    ))
}

/// Carry repair progress through a normal reconcile without losing unrelated
/// jobs. A changed or deleted member is superseded only by this complete
/// source-backed publication, never by an inference result.
pub(super) fn advance_vector_repair(
    previous: &GenerationManifest,
    next: &mut GenerationManifest,
    capture: &CapturedSourceView,
) -> Result<(), super::ConstellationError> {
    use super::manifest::{VectorRepairMemberState, VectorRepairState};
    let Some(old) = &previous.vector_repair_v1 else {
        return Ok(());
    };
    previous.validate_vector_repair()?;
    if !capture.is_complete()
        || capture.checkout_id != previous.checkout_id
        || capture.index_epoch != previous.index_epoch
        || next.checkout_id != capture.checkout_id
        || next.index_epoch != capture.index_epoch
        || next.source_set_digest != capture.source_set_digest
        || next.config_digest != capture.config_digest
    {
        return Err(super::ConstellationError::IndexGenerationUnavailable {
            detail: "repair supersession requires the exact complete reconcile capture".into(),
        });
    }
    let mut repair = old.clone();
    for (key, member) in &mut repair.members {
        if !matches!(
            member.state,
            VectorRepairMemberState::Pending | VectorRepairMemberState::Unresolved
        ) {
            continue;
        }
        let before = previous
            .source_entries
            .iter()
            .find(|entry| entry.canonical_key == *key);
        let after = capture
            .entries
            .iter()
            .find(|entry| entry.canonical_key == *key);
        let unchanged = previous.config_digest == capture.config_digest
            && match (before, after) {
                (Some(before), Some(after)) => {
                    before.relative_path == after.relative_path
                        && before.checkout_id == after.checkout_id
                        && before.index_epoch == after.index_epoch
                        && before.incarnation == after.incarnation
                        && before.row_revision == after.row_revision
                        && before.source_digest == after.source_digest
                        && before.input_digest == after.input_digest
                }
                _ => false,
            };
        if !unchanged {
            if let Some(token) = member.job_token.as_deref()
                && let Some(group) = next.pending_jobs.get_mut(key)
            {
                if group
                    .inputs
                    .get(key)
                    .is_some_and(|job| job.captured_input_ref == token)
                {
                    group.inputs.remove(key);
                }
                if group.inputs.is_empty() {
                    next.pending_jobs.remove(key);
                }
            }
            member.state = VectorRepairMemberState::Superseded;
            member.job_token = None;
        } else if let Some(token) = member.job_token.as_deref() {
            let job = previous
                .pending_jobs
                .get(key)
                .and_then(|group| group.inputs.get(key))
                .filter(|job| job.captured_input_ref == token)
                .ok_or_else(|| super::ConstellationError::IndexProtocolMismatch {
                    detail: "repair job disappeared before reconcile".into(),
                })?;
            let group = next.pending_jobs.entry(key.clone()).or_default();
            if group.inputs.get(key).is_some_and(|current| current != job) {
                return Err(super::ConstellationError::IndexProtocolMismatch {
                    detail: "reconcile replaced an unchanged repair job".into(),
                });
            }
            group.inputs.insert(key.clone(), job.clone());
        }
    }
    if repair.members.values().all(|member| {
        matches!(
            member.state,
            VectorRepairMemberState::Done | VectorRepairMemberState::Superseded
        )
    }) {
        repair.state = VectorRepairState::Completed;
    }
    next.vector_repair_v1 = Some(repair);
    next.validate_vector_repair()?;
    next.validate_repair_continuity(previous)
}

/// Verify the whole artifact census after staging, not just update counts.
pub(super) fn verify_vector_quarantine(
    before: &[super::lance_tables::ObservedVectorRow],
    after: &[super::lance_tables::ObservedVectorRow],
    selected: &[super::lance_tables::ObservedVectorRow],
) -> Result<(), super::ConstellationError> {
    let invalid = || super::ConstellationError::IndexGenerationUnavailable {
        detail: "staged vector quarantine does not match its exact census".into(),
    };
    let selected_keys: BTreeSet<&str> = selected.iter().map(|row| row.key.as_str()).collect();
    if selected_keys.len() != selected.len() || before.len() != after.len() {
        return Err(invalid());
    }
    let mut observed = std::collections::BTreeMap::new();
    for row in after {
        if observed.insert(row.key.as_str(), row).is_some() {
            return Err(invalid());
        }
    }
    let mut seen = BTreeSet::new();
    for row in before {
        if !seen.insert(row.key.as_str()) {
            return Err(invalid());
        }
        let actual = observed.get(row.key.as_str()).ok_or_else(invalid)?;
        let mut expected = row.binding.clone();
        if selected_keys.contains(row.key.as_str()) {
            expected.semantic_state = Some("pending".into());
        }
        if actual.binding != expected || actual.has_vector != row.has_vector {
            return Err(invalid());
        }
    }
    if !selected_keys.is_subset(&seen) {
        return Err(invalid());
    }
    Ok(())
}

/// Prepared cohort work and members that cannot run in this attempt.
#[cfg(any(test, feature = "semantic-search"))]
pub(super) struct RepairInputPlan {
    pub inputs: Vec<super::jobs::PreparedEmbeddingInput>,
    pub deferred: Vec<(String, String)>,
    pub unbound: Vec<String>,
    pub remaining_due: usize,
}

/// Materialize only exact, due artifact-prefix jobs from a durable repair.
#[cfg(any(test, feature = "semantic-search"))]
pub(super) fn prepare_repair_inputs(
    manifest: &GenerationManifest,
    descriptor: &super::manifest::CurrentDescriptor,
    capture: &CapturedSourceView,
    verified_profile: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<RepairInputPlan, super::ConstellationError> {
    use super::manifest::{VectorRepairMemberState, VectorRepairState};
    let invalid = || super::ConstellationError::IndexGenerationUnavailable {
        detail: "repair work does not match its published capture and profile".into(),
    };
    manifest.validate_vector_repair()?;
    if !capture.is_complete()
        || descriptor.generation_id != manifest.generation_id
        || descriptor.profile_id.as_deref() != Some(verified_profile)
        || descriptor.checkout_id != capture.checkout_id
        || descriptor.index_epoch != capture.index_epoch
        || descriptor.config_digest != capture.config_digest
        || descriptor.source_set_digest != capture.source_set_digest
        || manifest.config_digest != capture.config_digest
        || manifest.source_set_digest != capture.source_set_digest
    {
        return Err(invalid());
    }
    let repair = manifest.vector_repair_v1.as_ref().ok_or_else(invalid)?;
    let mut plan = RepairInputPlan {
        inputs: Vec::new(),
        deferred: Vec::new(),
        unbound: Vec::new(),
        remaining_due: 0,
    };
    if repair.state == VectorRepairState::Completed {
        return Ok(plan);
    }
    for (key, member) in &repair.members {
        match member.state {
            VectorRepairMemberState::Done | VectorRepairMemberState::Superseded => continue,
            VectorRepairMemberState::Unresolved => {
                plan.unbound.push(key.clone());
                continue;
            }
            VectorRepairMemberState::Pending => {}
        }
        let Some(token) = member.job_token.as_deref() else {
            plan.unbound.push(key.clone());
            continue;
        };
        let job = manifest
            .pending_jobs
            .get(key)
            .and_then(|group| group.inputs.get(key))
            .ok_or_else(invalid)?;
        if job.captured_input_ref != token || job.profile_id != verified_profile {
            return Err(invalid());
        }
        if !job.retry_is_due(now) {
            plan.deferred
                .push((key.clone(), job.retry_after.clone().ok_or_else(invalid)?));
            continue;
        }
        if plan.inputs.len() == super::facade::MAX_PREPARED_BATCH {
            plan.remaining_due += 1;
            continue;
        }
        let entry = capture
            .entries
            .iter()
            .find(|entry| entry.canonical_key == *key)
            .ok_or_else(invalid)?;
        if !job.matches_binding(
            entry.index_epoch,
            &entry.checkout_id,
            key,
            entry.incarnation,
            entry.row_revision,
            &entry.source_digest,
            entry.input_digest.as_deref().ok_or_else(invalid)?,
            verified_profile,
        ) {
            return Err(invalid());
        }
        let artifact = capture.artifact(key).ok_or_else(invalid)?;
        let text = artifact.embedding_input(capture.body_prefix_chars);
        if super::sha256_hex(text.as_bytes()) != job.input_digest {
            return Err(invalid());
        }
        plan.inputs.push(super::jobs::PreparedEmbeddingInput {
            job: job.clone(),
            input_text: std::sync::Arc::from(text),
        });
    }
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::constellation::capture::SourceEntry;
    use crate::constellation::jobs::SemanticState;
    use crate::constellation::manifest::TableVersions;
    use std::path::PathBuf;

    fn view(
        entries: Vec<SourceEntry>,
        unusable_paths: &[&str],
        invalid: usize,
    ) -> CapturedSourceView {
        let enumerated_paths: Vec<String> = entries
            .iter()
            .map(|e| e.relative_path.clone())
            .chain(unusable_paths.iter().map(|p| (*p).to_string()))
            .collect();
        CapturedSourceView {
            workspace: PathBuf::from("/tmp/ws/.forgeplan"),
            checkout_id: "local-abc".to_string(),
            index_epoch: 1,
            snapshot_id: "snap".to_string(),
            evaluated_at: "2026-10-17T00:00:00.000Z".to_string(),
            source_set_digest: "srcset".to_string(),
            config_digest: "cfg".to_string(),
            config_disposition: super::super::capture::ConfigDisposition::Present,
            layout: crate::embed::tokenizer::SectionLayout::from_metadata(
                "tok".to_string(),
                "tokcfg".to_string(),
                "cfgjson".to_string(),
                Some(crate::embed::tokenizer::MAX_TOKENS_CEILING),
                2,
            ),
            tokenizer: None,
            body_prefix_chars: super::super::jobs::DEFAULT_BODY_PREFIX_CHARS,
            artifacts: Vec::new(),
            conflict_artifacts: Vec::new(),
            sections: Vec::new(),
            coverage: Coverage {
                expected: enumerated_paths.len(),
                read: entries.len(),
                invalid,
                unavailable: 0,
                excluded: 0,
            },
            entries,
            unusable: unusable_paths
                .iter()
                .map(|p| super::super::capture::UnusableSource {
                    relative_path: (*p).to_string(),
                    canonical_key: None,
                    code: super::super::DiagnosticCode::UnreadableSource,
                    detail: "test fixture".to_string(),
                })
                .collect(),
            enumerated_paths,
            diagnostics: Vec::new(),
            confirmed: true,
            filesystem_support: super::super::capture::FilesystemSupport::Supported,
            attempts: 1,
        }
    }

    fn complete(entries: Vec<SourceEntry>) -> CapturedSourceView {
        view(entries, &[], 0)
    }

    fn entry(key: &str, path: &str, digest: &str) -> SourceEntry {
        SourceEntry {
            canonical_key: key.to_string(),
            relative_path: path.to_string(),
            checkout_id: "local-abc".to_string(),
            index_epoch: 1,
            incarnation: 1,
            row_revision: 1,
            source_digest: digest.to_string(),
            input_digest: Some("id".to_string()),
            profile_id: None,
            semantic_state: SemanticState::Unavailable,
            diagnostic_codes: Vec::new(),
            observed_at: "2026-10-17T00:00:00.000Z".to_string(),
        }
    }

    fn manifest(entries: Vec<SourceEntry>) -> GenerationManifest {
        GenerationManifest::from_capture(&complete(entries), "gen-1", TableVersions::new(1, 1, 1))
    }

    #[test]
    fn quarantine_verification_checks_membership_state_and_unchanged_bindings() {
        use super::super::jobs::StoredBinding;
        use super::super::lance_tables::ObservedVectorRow;
        let original = ObservedVectorRow {
            key: "PRD-001".into(),
            binding: StoredBinding {
                semantic_state: Some("ready".into()),
                profile_id: None,
                ..Default::default()
            },
            has_vector: true,
        };
        let mut staged = original.clone();
        staged.binding.semantic_state = Some("pending".into());
        let original_rows = std::slice::from_ref(&original);
        assert!(
            verify_vector_quarantine(original_rows, std::slice::from_ref(&staged), original_rows)
                .is_ok()
        );
        assert!(verify_vector_quarantine(original_rows, original_rows, original_rows).is_err());
        staged.binding.profile_id = Some("changed".into());
        assert!(verify_vector_quarantine(original_rows, &[staged], original_rows).is_err());
        assert!(verify_vector_quarantine(original_rows, &[], original_rows).is_err());
    }

    #[tokio::test]
    async fn canonical_quarantine_uses_recorded_layout_or_keeps_unknown_unresolved() {
        use super::super::capture::{
            CaptureBudget, CaptureLimits, CaptureRequest, capture_canonical_census_at_with_budget,
        };
        use super::super::jobs::{
            DEFAULT_BODY_PREFIX_CHARS, StoredBinding, embedding_input_digest,
        };
        use super::super::lance_tables::ObservedVectorRow;
        use super::super::manifest::{CurrentDescriptor, SectionBinding, VectorRepairMemberState};
        use super::super::source_root::OpenedSourceRoot;
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().canonicalize().unwrap().join(".forgeplan");
        std::fs::create_dir_all(workspace.join("notes")).unwrap();
        std::fs::write(
            workspace.join("notes/note.md"),
            b"---\nid: NOTE-001\nkind: note\ntitle: test\n---\n\nbody\n",
        )
        .unwrap();
        let mut budget = CaptureBudget::default();
        let root = OpenedSourceRoot::open_registered(&workspace, &mut budget).unwrap();
        let canonical = capture_canonical_census_at_with_budget(
            &CaptureRequest::new(&workspace),
            CaptureLimits::default(),
            &mut budget,
            &root,
        )
        .await
        .unwrap();
        let artifact = &canonical.artifacts()[0];
        let mut source = entry(
            &artifact.canonical_key,
            &artifact.relative_path,
            &artifact.source_digest,
        );
        source.input_digest = Some(embedding_input_digest(
            &artifact.title,
            &artifact.body,
            DEFAULT_BODY_PREFIX_CHARS,
        ));
        let mut previous = manifest(vec![source.clone()]);
        let mut descriptor = CurrentDescriptor::for_manifest(
            &previous,
            1,
            "generations/gen-1.json",
            "a".repeat(64),
            Some("pid"),
        );
        let row = ObservedVectorRow {
            key: source.canonical_key.clone(),
            binding: StoredBinding {
                index_epoch: Some(1),
                checkout_id: Some("local-abc".into()),
                incarnation: Some(1),
                row_revision: Some(1),
                source_digest: Some(source.source_digest.clone()),
                input_digest: source.input_digest.clone(),
                profile_id: Some("pid".into()),
                semantic_state: Some("ready".into()),
            },
            has_vector: true,
        };
        let (unknown, jobs, _) = plan_canonical_vector_repair(
            &canonical,
            &previous,
            &descriptor,
            std::slice::from_ref(&row),
            "r1",
        )
        .unwrap();
        assert_eq!(
            unknown.members[&row.key].state,
            VectorRepairMemberState::Unresolved
        );
        assert!(jobs.is_empty());
        let fingerprint = "recorded-layout";
        (previous.config_digest, previous.source_set_digest) =
            canonical.managed_digests(fingerprint);
        previous.section_bindings.push(SectionBinding {
            section_key: format!("{}#s0", row.key),
            parent_key: row.key.clone(),
            ordinal: 0,
            byte_start: 0,
            byte_end: 1,
            section_input_digest: "section".into(),
            parent_input_digest: source.input_digest.clone().unwrap(),
            layout_fingerprint: fingerprint.into(),
            profile_id: Some("pid".into()),
            semantic_state: SemanticState::Ready,
        });
        descriptor = CurrentDescriptor::for_manifest(
            &previous,
            1,
            "generations/gen-1.json",
            "a".repeat(64),
            Some("pid"),
        );
        let (known, jobs, _) = plan_canonical_vector_repair(
            &canonical,
            &previous,
            &descriptor,
            std::slice::from_ref(&row),
            "r2",
        )
        .unwrap();
        assert_eq!(
            known.members[&row.key].state,
            VectorRepairMemberState::Pending
        );
        assert_eq!(
            jobs[&row.key].inputs[&row.key].captured_input_ref,
            format!("r2:{}", row.key)
        );
        previous.config_digest = "different".into();
        descriptor.config_digest = previous.config_digest.clone();
        assert!(
            plan_canonical_vector_repair(&canonical, &previous, &descriptor, &[row], "r3").is_err()
        );
    }

    #[test]
    fn vector_repair_keeps_null_binding_unresolved_and_rejects_duplicate_rows() {
        use super::super::jobs::StoredBinding;
        use super::super::lance_tables::ObservedVectorRow;
        use super::super::manifest::{CurrentDescriptor, VectorRepairMemberState};
        let capture = complete(vec![entry("PRD-001", "prds/a.md", "d1")]);
        let previous =
            GenerationManifest::from_capture(&capture, "gen-1", TableVersions::new(1, 1, 1));
        let descriptor = CurrentDescriptor::for_manifest(
            &previous,
            1,
            "generations/gen-1.json",
            "a".repeat(64),
            None,
        );
        let row = ObservedVectorRow {
            key: "PRD-001".into(),
            binding: StoredBinding {
                semantic_state: Some("ready".into()),
                ..Default::default()
            },
            has_vector: true,
        };
        let (record, jobs, selected) = plan_vector_repair(
            &capture,
            &previous,
            &descriptor,
            std::slice::from_ref(&row),
            "repair-1",
        )
        .unwrap();
        assert_eq!(
            record.members["PRD-001"].state,
            VectorRepairMemberState::Unresolved
        );
        assert!(jobs.is_empty());
        assert_eq!(selected.len(), 1);
        assert!(
            plan_vector_repair(
                &capture,
                &previous,
                &descriptor,
                &[row.clone(), row],
                "repair-1"
            )
            .is_err()
        );
    }

    #[test]
    fn vector_repair_replaces_only_artifact_job_and_preserves_section_job() {
        use super::super::jobs::{EmbeddingJob, StoredBinding};
        use super::super::lance_tables::ObservedVectorRow;
        use super::super::manifest::CurrentDescriptor;
        let mut capture = complete(vec![entry("PRD-001", "prds/a.md", "d1")]);
        let input_digest =
            super::super::jobs::embedding_input_digest("Title", "Body", capture.body_prefix_chars);
        capture.entries[0].input_digest = Some(input_digest.clone());
        capture
            .artifacts
            .push(std::sync::Arc::new(super::super::capture::ParsedArtifact {
                canonical_key: "PRD-001".into(),
                display_id: "PRD-001".into(),
                kind: "prd".into(),
                status: "draft".into(),
                title: "Title".into(),
                body: super::super::capture::CapturedText::try_copy_from("Body").unwrap(),
                depth: None,
                author: None,
                parent_epic: None,
                valid_until: None,
                created_at: None,
                updated_at: None,
                tags: vec![],
                identity: Default::default(),
                frontmatter: Default::default(),
                relative_path: "prds/a.md".into(),
                outgoing: Default::default(),
                raw_bytes: super::super::capture::CapturedBytes::try_copy_from(b"Body").unwrap(),
                source_digest: "d1".into(),
                input_digest: input_digest.clone(),
                profile_id: None,
                semantic_state: SemanticState::Unavailable,
                incarnation: 1,
                row_revision: 1,
                diagnostics: vec![],
            }));
        let mut previous =
            GenerationManifest::from_capture(&capture, "gen-1", TableVersions::new(1, 1, 1));
        let binding = super::super::publisher::binding_for(&capture.entries[0], "pid").unwrap();
        let old = EmbeddingJob::for_binding(&binding, "old").unwrap();
        let mut section = old.clone();
        section.canonical_key = "PRD-001#s0".into();
        section.captured_input_ref = "old:PRD-001#s0".into();
        previous
            .pending_jobs
            .entry("PRD-001".into())
            .or_default()
            .inputs
            .extend([
                ("PRD-001".into(), old.clone()),
                ("PRD-001#s0".into(), section.clone()),
            ]);
        let descriptor = CurrentDescriptor::for_manifest(
            &previous,
            1,
            "generations/gen-1.json",
            "a".repeat(64),
            Some("pid"),
        );
        let row = ObservedVectorRow {
            key: "PRD-001".into(),
            binding: StoredBinding {
                index_epoch: Some(1),
                checkout_id: Some("local-abc".into()),
                incarnation: Some(1),
                row_revision: Some(1),
                source_digest: Some("d1".into()),
                input_digest: Some(input_digest),
                profile_id: Some("pid".into()),
                semantic_state: Some("ready".into()),
            },
            has_vector: true,
        };
        let (record, jobs, selected) = plan_vector_repair(
            &capture,
            &previous,
            &descriptor,
            std::slice::from_ref(&row),
            "repair-1",
        )
        .unwrap();
        assert_eq!(selected.len(), 1);
        assert_eq!(jobs["PRD-001"].inputs["PRD-001#s0"], section);
        assert_ne!(
            jobs["PRD-001"].inputs["PRD-001"].captured_input_ref,
            old.captured_input_ref
        );
        assert_eq!(
            record.members["PRD-001"].job_token.as_deref(),
            Some("repair-1:PRD-001")
        );
        let mut published = previous.clone();
        published.vector_repair_v1 = Some(record.clone());
        published.pending_jobs = jobs.clone();
        let mut same =
            GenerationManifest::from_capture(&capture, "same", TableVersions::new(2, 2, 2));
        same.pending_jobs = jobs.clone();
        advance_vector_repair(&published, &mut same, &capture).unwrap();
        assert_eq!(same.vector_repair_v1.as_ref().unwrap(), &record);
        let mut changed_capture = capture.clone();
        changed_capture.entries[0].source_digest = "new-source".into();
        changed_capture.entries[0].row_revision += 1;
        changed_capture.source_set_digest = "new-source-set".into();
        let mut changed = GenerationManifest::from_capture(
            &changed_capture,
            "changed",
            TableVersions::new(3, 3, 3),
        );
        changed.pending_jobs = jobs.clone();
        advance_vector_repair(&published, &mut changed, &changed_capture).unwrap();
        assert_eq!(
            changed.vector_repair_v1.as_ref().unwrap().members["PRD-001"].state,
            super::super::manifest::VectorRepairMemberState::Superseded
        );
        assert!(
            !changed.pending_jobs["PRD-001"]
                .inputs
                .contains_key("PRD-001")
        );
        assert_eq!(
            changed.pending_jobs["PRD-001"].inputs["PRD-001#s0"],
            section
        );
        let plan =
            prepare_repair_inputs(&published, &descriptor, &capture, "pid", chrono::Utc::now())
                .unwrap();
        assert_eq!(plan.inputs.len(), 1);
        assert_eq!(plan.inputs[0].job.captured_input_ref, "repair-1:PRD-001");
        assert_eq!(plan.inputs[0].input_text.as_ref(), "Title Body");
        assert!(plan.deferred.is_empty() && plan.unbound.is_empty() && plan.remaining_due == 0);
        assert!(
            prepare_repair_inputs(
                &published,
                &descriptor,
                &capture,
                "other",
                chrono::Utc::now()
            )
            .is_err()
        );
        std::sync::Arc::make_mut(&mut capture.artifacts[0]).title = "changed".into();
        assert!(
            prepare_repair_inputs(&published, &descriptor, &capture, "pid", chrono::Utc::now())
                .is_err()
        );
        let (record, jobs, _) =
            plan_vector_repair(&capture, &previous, &descriptor, &[row], "repair-1").unwrap();
        assert_eq!(
            record.members["PRD-001"].state,
            super::super::manifest::VectorRepairMemberState::Unresolved
        );
        assert!(!jobs["PRD-001"].inputs.contains_key("PRD-001"));
        assert_eq!(jobs["PRD-001"].inputs["PRD-001#s0"], section);
    }

    #[test]
    fn first_publication_creates_everything_and_deletes_nothing() {
        let captured = complete(vec![entry("PRD-001", "prds/PRD-001-a.md", "d1")]);
        let plan = plan_reconcile(&captured, None);
        assert_eq!(plan.count(DeltaAction::Create), 1);
        assert_eq!(plan.count(DeltaAction::Delete), 0);
        assert!(plan.tombstones.is_empty());
        assert!(plan.publishable);
    }

    #[test]
    fn matching_digest_is_unchanged_and_a_new_digest_is_an_update() {
        let previous = manifest(vec![entry("PRD-001", "prds/PRD-001-a.md", "d1")]);

        let same = complete(vec![entry("PRD-001", "prds/PRD-001-a.md", "d1")]);
        assert_eq!(
            plan_reconcile(&same, Some(&previous)).count(DeltaAction::Unchanged),
            1
        );

        let changed = complete(vec![entry("PRD-001", "prds/PRD-001-a.md", "d2")]);
        let plan = plan_reconcile(&changed, Some(&previous));
        assert_eq!(plan.count(DeltaAction::Update), 1);
        assert_eq!(plan.count(DeltaAction::Unchanged), 0);
    }

    #[test]
    fn changed_interpretation_refreshes_rows_without_changing_source_or_embedding_input() {
        let previous = manifest(vec![entry("NOTE-001", "notes/NOTE-001-a.md", "same-bytes")]);
        let mut captured = complete(previous.source_entries.clone());
        captured.config_digest = "new-metadata-parser".to_string();

        let plan = plan_reconcile(&captured, Some(&previous));
        let delta = plan.for_path("notes/NOTE-001-a.md").unwrap();
        assert_eq!(delta.action, DeltaAction::Update);
        assert_eq!(delta.source_digest, Some("same-bytes".to_string()));
        assert_eq!(delta.input_digest, previous.source_entries[0].input_digest);
        assert_eq!(delta.profile_id, previous.source_entries[0].profile_id);
        assert!(plan.tombstones.is_empty());
        assert!(plan.publishable);
    }

    #[test]
    fn a_complete_capture_that_lost_a_path_deletes_it_once() {
        let previous = manifest(vec![
            entry("PRD-001", "prds/PRD-001-a.md", "d1"),
            entry("PRD-002", "prds/PRD-002-b.md", "d2"),
        ]);
        let captured = complete(vec![entry("PRD-001", "prds/PRD-001-a.md", "d1")]);
        let plan = plan_reconcile(&captured, Some(&previous));
        assert_eq!(plan.count(DeltaAction::Delete), 1);
        assert_eq!(plan.tombstones.len(), 1);
        assert_eq!(plan.tombstones[0].canonical_key, "PRD-002");
    }

    #[test]
    fn an_unreadable_path_is_retained_never_deleted() {
        let previous = manifest(vec![
            entry("PRD-001", "prds/PRD-001-a.md", "d1"),
            entry("PRD-002", "prds/PRD-002-b.md", "d2"),
        ]);
        // PRD-002 is still enumerated but unreadable: the capture is
        // incomplete, so its row must survive.
        let captured = view(
            vec![entry("PRD-001", "prds/PRD-001-a.md", "d1")],
            &["prds/PRD-002-b.md"],
            1,
        );
        let plan = plan_reconcile(&captured, Some(&previous));
        assert_eq!(plan.count(DeltaAction::Delete), 0);
        assert!(plan.tombstones.is_empty());
        assert!(!plan.publishable);
        let delta = plan
            .for_path("prds/PRD-002-b.md")
            .expect("the retained row must appear in the plan");
        assert_eq!(delta.action, DeltaAction::Retain);
        assert_eq!(
            delta.diagnostic_codes,
            vec!["unreadable_source".to_string()],
            "the retained row must say why it could not be judged"
        );
    }

    #[test]
    fn an_incomplete_capture_never_deletes_an_absent_path() {
        let previous = manifest(vec![
            entry("PRD-001", "prds/PRD-001-a.md", "d1"),
            entry("PRD-002", "prds/PRD-002-b.md", "d2"),
        ]);
        // PRD-002 is not enumerated at all and the scan is incomplete.
        let captured = view(
            vec![entry("PRD-001", "prds/PRD-001-a.md", "d1")],
            &["prds/PRD-003-c.md"],
            1,
        );
        let plan = plan_reconcile(&captured, Some(&previous));
        assert_eq!(plan.count(DeltaAction::Delete), 0);
        assert_eq!(plan.count(DeltaAction::Retain), 1);
        assert!(plan.tombstones.is_empty());
    }

    #[test]
    fn unusable_sources_are_excluded_and_never_staged() {
        let captured = view(vec![], &["prds/PRD-900-broken.md"], 1);
        let plan = plan_reconcile(&captured, None);
        assert_eq!(plan.count(DeltaAction::Exclude), 1);
        assert_eq!(plan.count(DeltaAction::Create), 0);
        assert!(!plan.publishable);
    }

    #[test]
    fn a_rekey_at_the_same_path_carries_the_outgoing_key() {
        let previous = manifest(vec![entry("prd-alpha", "prds/prd-alpha.md", "d1")]);
        let captured = complete(vec![entry("prd-alpha-v2", "prds/prd-alpha.md", "d2")]);
        let plan = plan_reconcile(&captured, Some(&previous));
        let delta = plan
            .for_path("prds/prd-alpha.md")
            .expect("the path produced a row, so it must have a delta");
        assert_eq!(delta.action, DeltaAction::Update);
        assert_eq!(
            delta.old_canonical_key.as_deref(),
            Some("prd-alpha"),
            "the old key's row, edges and sections are unreachable unless \
             the delta names it"
        );

        // A same-key update has no outgoing key to name.
        let same_key = complete(vec![entry("prd-alpha", "prds/prd-alpha.md", "d2")]);
        let delta = plan_reconcile(&same_key, Some(&previous))
            .for_path("prds/prd-alpha.md")
            .unwrap()
            .clone();
        assert_eq!(delta.action, DeltaAction::Update);
        assert_eq!(delta.old_canonical_key, None);
    }

    #[test]
    fn a_renamed_path_is_a_new_row_plus_a_confirmed_absence() {
        let previous = manifest(vec![entry("PRD-001", "prds/PRD-001-a.md", "d1")]);
        let captured = complete(vec![entry("PRD-001", "prds/PRD-001-renamed.md", "d1")]);
        let plan = plan_reconcile(&captured, Some(&previous));
        let actions: BTreeSet<DeltaAction> = plan.deltas.iter().map(|d| d.action).collect();
        assert_eq!(
            actions,
            BTreeSet::from([DeltaAction::Delete, DeltaAction::Create]),
            "a renamed path is never merged into the old row"
        );
        assert_eq!(plan.tombstones.len(), 1);
    }

    #[test]
    fn a_confirmed_delete_records_the_incarnation_it_retired() {
        let mut deleted = entry("PRD-001", "prds/PRD-001-a.md", "d1");
        deleted.incarnation = 4;
        let previous = manifest(vec![deleted]);

        let captured = complete(vec![]);
        let plan = plan_reconcile(&captured, Some(&previous));
        assert_eq!(plan.tombstones.len(), 1);
        assert_eq!(
            plan.tombstones[0].incarnation, 4,
            "the tombstone must name the incarnation the delete retired, so a \
             recreate skips past it instead of reproducing it"
        );
    }

    #[test]
    fn a_tombstone_survives_passes_in_which_its_key_stays_absent() {
        let previous = manifest(vec![entry("PRD-001", "prds/PRD-001-a.md", "d1")]);

        // Pass one confirms the delete.
        let first = plan_reconcile(&complete(vec![]), Some(&previous));
        assert_eq!(first.tombstones.len(), 1);

        // Pass two: the key is still absent, so nothing new is retired, but
        // the record must survive — the recreate may come much later.
        let mut generation = previous.clone();
        generation.source_entries = Vec::new();
        generation.tombstones = first.tombstones.clone();
        let second = plan_reconcile(&complete(vec![]), Some(&generation));
        assert_eq!(
            second.tombstones.len(),
            1,
            "a confirmed delete is not a one-generation fact"
        );
        assert_eq!(
            second.tombstones[0].incarnation, first.tombstones[0].incarnation,
            "the retired incarnation is carried forward verbatim"
        );
    }
    /// A file that is present but **unusable** is not a recreation.
    ///
    /// The sequence is a confirmed delete, then the same path back on disk with
    /// malformed frontmatter, then repaired. The middle pass names the canonical
    /// key (an unusable source carries one) without producing a row, so a
    /// tombstone keyed on mere presence was retired there — and the repair pass
    /// then minted `incarnation: 1`, reproducing the retired document's identity
    /// exactly. That identity is what `SemanticColumns::is_preserved_for` and an
    /// outstanding job's binding compare, so the recycled identity would carry the
    /// deleted document's vector onto the replacement.
    ///
    /// Breaks if the tombstone set is rebuilt from `unusable` as well as `entries`.
    #[test]
    fn an_unusable_source_does_not_retire_a_tombstone_it_never_recreated() {
        let mut deleted_row = entry("PRD-001", "prds/PRD-001-a.md", "d1");
        deleted_row.incarnation = 3;
        let previous = manifest(vec![deleted_row]);

        // Pass one: the file is gone, so the delete is confirmed.
        let first = plan_reconcile(&complete(vec![]), Some(&previous));
        assert_eq!(first.tombstones.len(), 1);
        assert_eq!(first.tombstones[0].incarnation, 3);

        let mut generation = previous.clone();
        generation.source_entries = Vec::new();
        generation.tombstones = first.tombstones.clone();

        // Pass two: the path is back, unreadable, and still exposes its
        // canonical key. Nothing has come back, so the tombstone must survive.
        let mut broken = view(vec![], &["prds/PRD-001-a.md"], 1);
        broken.unusable[0].canonical_key = Some("PRD-001".to_string());
        let second = plan_reconcile(&broken, Some(&generation));
        assert_eq!(
            second.tombstones.len(),
            1,
            "a file that is present but unusable has not recreated the document"
        );
        assert_eq!(second.tombstones[0].incarnation, 3);

        // Pass three: the file is repaired and usable again. The tombstone has
        // done its job and is retired — and capture, consulting it, has already
        // minted an incarnation above 3.
        let repaired = complete(vec![entry("PRD-001", "prds/PRD-001-a.md", "d2")]);
        let third = plan_reconcile(&repaired, Some(&generation));
        assert!(
            third.tombstones.is_empty(),
            "a confirmed usable recreation retires the tombstone"
        );
    }

    #[test]
    fn a_recreated_key_retires_its_tombstone() {
        let previous = manifest(vec![entry("PRD-001", "prds/PRD-001-a.md", "d1")]);
        let mut generation = previous.clone();
        generation.source_entries = Vec::new();
        generation.tombstones = vec![Tombstone {
            canonical_key: "PRD-001".to_string(),
            relative_path: "prds/PRD-001-a.md".to_string(),
            source_digest: "d1".to_string(),
            incarnation: 1,
            observed_at: "2026-10-17T00:00:00.000Z".to_string(),
        }];

        let captured = complete(vec![entry("PRD-001", "prds/PRD-001-a.md", "d1")]);
        let plan = plan_reconcile(&captured, Some(&generation));
        assert!(
            plan.tombstones.is_empty(),
            "the key is back and has an incarnation above the retired one; \
             keeping the tombstone would bump it again on every later pass"
        );
    }

    #[test]
    fn a_partial_capture_neither_retires_nor_forgets() {
        let mut previous = manifest(vec![
            entry("PRD-001", "prds/PRD-001-a.md", "d1"),
            entry("PRD-002", "prds/PRD-002-b.md", "d2"),
        ]);
        previous
            .source_entries
            .retain(|e| e.canonical_key == "PRD-001");
        previous.tombstones = vec![Tombstone {
            canonical_key: "PRD-002".to_string(),
            relative_path: "prds/PRD-002-b.md".to_string(),
            source_digest: "d2".to_string(),
            incarnation: 2,
            observed_at: "2026-10-17T00:00:00.000Z".to_string(),
        }];

        // PRD-002 is enumerated but unreadable: the capture cannot prove
        // absence, so it retires nothing — and must not forget the delete it
        // confirmed on an earlier pass either.
        let captured = view(
            vec![entry("PRD-001", "prds/PRD-001-a.md", "d1")],
            &["prds/PRD-002-b.md"],
            1,
        );
        let plan = plan_reconcile(&captured, Some(&previous));
        assert_eq!(plan.count(DeltaAction::Delete), 0);
        assert_eq!(
            plan.tombstones.len(),
            1,
            "an unreadable path is not evidence the delete was undone"
        );
        assert_eq!(plan.tombstones[0].incarnation, 2);
    }

    /// F11 (issue #538): changing ONE document must plan an incremental
    /// rebuild, not a full re-scan. Of three documents, exactly the edited
    /// one becomes an `Update` carrying the new digest; the other two keep
    /// their exact published digests as `Unchanged` — nothing about them is
    /// re-derived. The signal is per-path: captured `source_digest` against
    /// the published manifest's `source_entries` under an unchanged
    /// `config_digest` (mtime / size / HEAD are never identity here).
    #[test]
    fn changing_one_document_marks_only_it_as_an_update() {
        let previous = manifest(vec![
            entry("PRD-001", "prds/PRD-001-a.md", "d1"),
            entry("PRD-002", "prds/PRD-002-b.md", "d2"),
            entry("PRD-003", "prds/PRD-003-c.md", "d3"),
        ]);
        let captured = complete(vec![
            entry("PRD-001", "prds/PRD-001-a.md", "d1"),
            entry("PRD-002", "prds/PRD-002-b.md", "d2-changed"),
            entry("PRD-003", "prds/PRD-003-c.md", "d3"),
        ]);
        let plan = plan_reconcile(&captured, Some(&previous));

        assert_eq!(plan.count(DeltaAction::Update), 1);
        assert_eq!(plan.count(DeltaAction::Unchanged), 2);
        assert_eq!(plan.count(DeltaAction::Create), 0);
        assert_eq!(plan.count(DeltaAction::Delete), 0);
        assert!(plan.tombstones.is_empty());
        assert!(plan.publishable);

        let changed = plan
            .for_path("prds/PRD-002-b.md")
            .expect("the edited path must have a delta");
        assert_eq!(changed.action, DeltaAction::Update);
        assert_eq!(changed.source_digest.as_deref(), Some("d2-changed"));

        // The untouched rows keep their published digest verbatim — an
        // incremental plan re-scans nothing, re-derives nothing.
        let untouched = plan
            .for_path("prds/PRD-001-a.md")
            .expect("the untouched path must have a delta");
        assert_eq!(untouched.action, DeltaAction::Unchanged);
        assert_eq!(untouched.source_digest.as_deref(), Some("d1"));
    }
}
