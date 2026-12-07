//! The trigram side-index: Microsoft's `tgrep-core` bound to a published
//! generation.
//!
//! # What it is for
//!
//! `search_pinned_lexical` on its own scans every row of the pinned
//! artifacts table. On a small workspace that is fine; on a large one it is
//! a full-table body read per query. A trigram index answers the same
//! question by consulting postings — and, because the corpus is the
//! markdown sources themselves, it extends the channel to regular
//! expressions and to content the artifact table does not carry.
//!
//! # The binding that keeps it honest
//!
//! A trigram index built from disk is a view of *files*, while the
//! Constellation contract answers from a *pinned generation*. The two agree
//! only if the index was built from exactly the bytes the generation
//! pinned. So this module binds an index to a generation the same way the
//! publish path validates itself: build, then **re-hash every source file
//! and compare against the captured `source_digest`s**. A single drifted
//! file means the index is written as stale — never tagged with a
//! generation it does not faithfully represent.
//!
//! The sidecar `.forgeplan/tgrep/generation.json` records
//! `(generation_id, source_set_digest)`; readers accept the index only when
//! both equal the manifest's values. A tgrep index without a matching
//! sidecar is just files on disk — the caller falls back to the pinned
//! scan, which is slow and never wrong.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::ConstellationError;
use super::capture::SourceEntry;

/// Directory under `.forgeplan/` that holds the trigram index.
pub const LEXICAL_INDEX_DIR: &str = "tgrep";

/// Sidecar binding the index to a generation.
const SIDECAR: &str = "generation.json";

/// What the sidecar records: which generation this index was verified
/// against, and the source-set digest that generation pinned.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct LexicalTag {
    generation_id: String,
    source_set_digest: String,
    built_at: String,
}

/// The state of the trigram index relative to a manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LexicalBinding {
    /// The index was built from the bytes this generation pinned.
    Bound,
    /// An index exists but was bound to a different generation or digest —
    /// it answers about files that are not what the manifest claims.
    Stale,
    /// No index or no readable sidecar.
    Missing,
}

/// What one rebuild produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LexicalRebind {
    /// Built, verified byte-for-byte against the captured digests, tagged.
    Bound { files_indexed: usize },
    /// Built, but at least one source file changed between capture and the
    /// re-hash — the index is left untagged so reads fall back.
    Drifted { key: String },
    /// No source files to index.
    Empty,
}

pub fn index_dir(workspace: &Path) -> PathBuf {
    workspace.join(LEXICAL_INDEX_DIR)
}

fn tag_path(workspace: &Path) -> PathBuf {
    index_dir(workspace).join(SIDECAR)
}

fn rooted_io(error: impl std::fmt::Display) -> ConstellationError {
    ConstellationError::Io {
        detail: format!("rooted lexical index: {error}"),
    }
}

fn lexical_deadline(deadline: std::time::Instant) -> Result<(), ConstellationError> {
    if std::time::Instant::now() >= deadline {
        return Err(ConstellationError::IndexBusy {
            detail: "lexical rebuild deadline expired".into(),
        });
    }
    Ok(())
}

fn replace_rooted_file(
    directory: &super::source_root::WriteDir,
    name: &str,
    mut source: impl std::io::Read,
    deadline: std::time::Instant,
) -> Result<(), ConstellationError> {
    use std::ffi::OsStr;
    use std::io::Write;
    lexical_deadline(deadline)?;
    let temporary = format!(".{name}-{:032x}.tmp", rand::random::<u128>());
    let mut file = directory
        .create_file_new(OsStr::new(&temporary))
        .map_err(rooted_io)?;
    let result = (|| {
        let mut buffer = [0u8; 64 * 1024];
        loop {
            lexical_deadline(deadline)?;
            let count = source.read(&mut buffer).map_err(rooted_io)?;
            if count == 0 {
                break;
            }
            file.write_all(&buffer[..count]).map_err(rooted_io)?;
        }
        file.sync_all().map_err(rooted_io)?;
        lexical_deadline(deadline)?;
        directory
            .rename_to(OsStr::new(&temporary), directory, OsStr::new(name), true)
            .map_err(rooted_io)?;
        directory.sync().map_err(rooted_io)
    })();
    if result.is_err() {
        let _ = directory.remove_file(OsStr::new(&temporary));
    }
    result
}

fn source_entry_matches_capture(captured: &SourceEntry, published: &SourceEntry) -> bool {
    let SourceEntry {
        canonical_key: captured_key,
        relative_path: captured_path,
        checkout_id: captured_checkout,
        index_epoch: captured_epoch,
        incarnation: captured_incarnation,
        row_revision: captured_revision,
        source_digest: captured_digest,
        input_digest: captured_input_digest,
        profile_id: captured_profile,
        semantic_state: captured_state,
        diagnostic_codes: captured_diagnostics,
        observed_at: _,
    } = captured;
    let SourceEntry {
        canonical_key: published_key,
        relative_path: published_path,
        checkout_id: published_checkout,
        index_epoch: published_epoch,
        incarnation: published_incarnation,
        row_revision: published_revision,
        source_digest: published_digest,
        input_digest: published_input_digest,
        profile_id: published_profile,
        semantic_state: published_state,
        diagnostic_codes: published_diagnostics,
        observed_at: _,
    } = published;

    captured_key == published_key
        && captured_path == published_path
        && captured_checkout == published_checkout
        && captured_epoch == published_epoch
        && captured_incarnation == published_incarnation
        && captured_revision == published_revision
        && captured_digest == published_digest
        && captured_input_digest == published_input_digest
        && captured_profile == published_profile
        && captured_state == published_state
        && captured_diagnostics == published_diagnostics
}

fn source_entries_match_capture(captured: &[SourceEntry], published: &[SourceEntry]) -> bool {
    captured.len() == published.len()
        && captured
            .iter()
            .zip(published)
            .all(|(captured, published)| source_entry_matches_capture(captured, published))
}

/// Build from immutable captured bytes and install through the held workspace.
///
/// The third-party encoder writes only into a private temporary directory.
/// Its exact path/posting output is independently read back before any held
/// destination is changed. The tag is invalidated first and installed last;
/// existing readers keep their ordinary stale-tag fallback semantics.
pub(super) fn rebuild_rooted_for_generation(
    publisher: &super::publisher::RootedIndexPublisher,
    guard: &crate::workspace::lock::RootedIndexWorkspaceLock<'_>,
    manifest: &super::manifest::GenerationManifest,
    captured: &super::capture::CapturedSourceView,
    deadline: std::time::Instant,
) -> Result<Option<LexicalRebind>, ConstellationError> {
    use std::ffi::OsStr;
    use std::io::Read;
    use tgrep_core::PostingEntry;
    guard.validate_for(publisher).map_err(rooted_io)?;
    lexical_deadline(deadline)?;
    if publisher.current()?.as_ref().map(|(_, current)| current) != Some(manifest) {
        return Err(ConstellationError::IndexGenerationUnavailable {
            detail: "lexical publication does not name the owner's exact current manifest".into(),
        });
    }
    if !captured.is_complete()
        || captured.source_set_digest != manifest.source_set_digest
        || captured.config_digest != manifest.config_digest
        || !source_entries_match_capture(&captured.entries, &manifest.source_entries)
    {
        return Err(ConstellationError::SourceUnavailable {
            detail: "lexical rebuild does not describe the published capture".into(),
        });
    }
    if captured.entries.is_empty() {
        return Ok(Some(LexicalRebind::Empty));
    }
    let workspace = publisher.opened_root().write_dir().map_err(rooted_io)?;
    let destination = workspace
        .create_dir(OsStr::new(LEXICAL_INDEX_DIR))
        .map_err(rooted_io)?;
    if let Some(file) = destination
        .open_file(OsStr::new(SIDECAR), false)
        .map_err(rooted_io)?
    {
        let mut bytes = Vec::new();
        file.take(16 * 1024 + 1)
            .read_to_end(&mut bytes)
            .map_err(rooted_io)?;
        if bytes.len() <= 16 * 1024
            && let Ok(tag) = serde_json::from_slice::<LexicalTag>(&bytes)
            && tag.generation_id == manifest.generation_id
            && tag.source_set_digest == manifest.source_set_digest
        {
            return Ok(None);
        }
    }
    let artifacts: std::collections::BTreeMap<_, _> = captured
        .artifacts
        .iter()
        .map(|artifact| (artifact.canonical_key.as_str(), artifact))
        .collect();
    let mut paths = Vec::with_capacity(captured.entries.len());
    let mut inverted: std::collections::HashMap<u32, Vec<PostingEntry>> =
        std::collections::HashMap::new();
    for entry in &captured.entries {
        lexical_deadline(deadline)?;
        let artifact = artifacts
            .get(entry.canonical_key.as_str())
            .ok_or_else(|| rooted_io("captured artifact is absent"))?;
        if artifact.relative_path != entry.relative_path
            || super::sha256_hex(&artifact.raw_bytes) != entry.source_digest
        {
            return Err(ConstellationError::SourceUnavailable {
                detail: "lexical input bytes differ from their captured digest".into(),
            });
        }
        let file_id = u32::try_from(paths.len()).map_err(rooted_io)?;
        paths.push(entry.relative_path.clone());
        for (trigram, masks) in tgrep_core::trigram::extract_merged_masks(&artifact.raw_bytes) {
            inverted.entry(trigram).or_default().push(PostingEntry {
                file_id,
                loc_mask: masks.loc_mask,
                next_mask: masks.next_mask,
            });
        }
    }
    lexical_deadline(deadline)?;
    let temporary = tempfile::tempdir().map_err(rooted_io)?;
    tgrep_core::builder::write_index_from_snapshot(
        temporary.path(),
        temporary.path(),
        &paths,
        &inverted,
        true,
    )
    .map_err(|error| ConstellationError::Io {
        detail: format!(
            "rooted trigram encoder failed in {} for {} captured files: {error}",
            temporary.path().display(),
            paths.len(),
        ),
    })?;
    // The encoder canonicalizes its metadata root. Replace only that metadata
    // value with the already-bound logical workspace, never reopen the source.
    let meta_path = temporary.path().join("meta.json");
    let mut meta: tgrep_core::meta::IndexMeta =
        serde_json::from_reader(std::fs::File::open(&meta_path).map_err(rooted_io)?)
            .map_err(rooted_io)?;
    meta.root_path = publisher.workspace().to_string_lossy().into_owned();
    serde_json::to_writer(std::fs::File::create(&meta_path).map_err(rooted_io)?, &meta)
        .map_err(rooted_io)?;
    let mut reader = tgrep_core::reader::IndexReader::open(temporary.path()).map_err(rooted_io)?;
    if reader.all_paths() != paths.as_slice() || reader.num_trigrams() != inverted.len() {
        return Err(rooted_io(
            "encoded trigram membership differs from captured inputs",
        ));
    }
    for (trigram, expected) in &inverted {
        lexical_deadline(deadline)?;
        let observed = reader.lookup_trigram_with_masks(*trigram);
        if observed.len() != expected.len()
            || observed.iter().zip(expected).any(|(left, right)| {
                (left.file_id, left.loc_mask, left.next_mask)
                    != (right.file_id, right.loc_mask, right.next_mask)
            })
        {
            return Err(rooted_io(
                "encoded trigram postings differ from captured inputs",
            ));
        }
    }
    reader.close();
    guard.validate_for(publisher).map_err(rooted_io)?;
    let invalid = LexicalTag {
        generation_id: String::new(),
        source_set_digest: String::new(),
        built_at: super::rfc3339_now(),
    };
    replace_rooted_file(
        &destination,
        SIDECAR,
        serde_json::to_vec(&invalid).map_err(rooted_io)?.as_slice(),
        deadline,
    )?;
    for name in ["index.bin", "lookup.bin", "files.bin", "meta.json"] {
        replace_rooted_file(
            &destination,
            name,
            std::fs::File::open(temporary.path().join(name)).map_err(rooted_io)?,
            deadline,
        )?;
    }
    guard.validate_for(publisher).map_err(rooted_io)?;
    let current = workspace
        .open_dir(OsStr::new(LEXICAL_INDEX_DIR))
        .map_err(rooted_io)?
        .ok_or_else(|| rooted_io("lexical namespace disappeared during publication"))?;
    if current.identity().map_err(rooted_io)? != destination.identity().map_err(rooted_io)? {
        return Err(rooted_io("lexical namespace changed during publication"));
    }
    let tag = LexicalTag {
        generation_id: manifest.generation_id.clone(),
        source_set_digest: manifest.source_set_digest.clone(),
        built_at: super::rfc3339_now(),
    };
    replace_rooted_file(
        &destination,
        SIDECAR,
        serde_json::to_vec(&tag).map_err(rooted_io)?.as_slice(),
        deadline,
    )?;
    Ok(Some(LexicalRebind::Bound {
        files_indexed: paths.len(),
    }))
}

/// Rebuild the trigram index from the current source files, verify it
/// against `entries` (the exact digests the generation pinned), and tag it.
///
/// Non-fatal by design: a failure returns `Err` for the caller to report,
/// but the pinned scan is always available, so a broken lexical index is a
/// performance loss, never a wrong answer.
pub fn rebuild_for_generation(
    workspace: &Path,
    generation_id: &str,
    source_set_digest: &str,
    entries: &[SourceEntry],
) -> Result<LexicalRebind, ConstellationError> {
    if entries.is_empty() {
        return Ok(LexicalRebind::Empty);
    }
    let index = index_dir(workspace);
    std::fs::create_dir_all(&index).map_err(|e| ConstellationError::Io {
        detail: format!("cannot create {}: {e}", index.display()),
    })?;

    // Invalidate the old binding before modifying the index. A reader that
    // checked the old tag must check again after the query before using rows.
    let invalid_tag = LexicalTag {
        generation_id: String::new(),
        source_set_digest: String::new(),
        built_at: super::rfc3339_now(),
    };
    let tag_file = tag_path(workspace);
    let tmp = tag_file.with_extension("json.tmp");
    std::fs::write(
        &tmp,
        serde_json::to_vec(&invalid_tag).map_err(|e| ConstellationError::Io {
            detail: format!("cannot encode invalidated lexical tag: {e}"),
        })?,
    )
    .map_err(|e| ConstellationError::Io {
        detail: format!("cannot invalidate {}: {e}", tag_file.display()),
    })?;
    std::fs::rename(&tmp, &tag_file).map_err(|e| ConstellationError::Io {
        detail: format!("cannot install invalidated tag {}: {e}", tag_file.display()),
    })?;

    // Index exactly the files the published capture claims. Walking the whole
    // workspace also includes config and scratch files, whose matches could
    // exhaust a bounded shortlist before a real artifact is reached.
    let files: Vec<PathBuf> = entries
        .iter()
        .map(|entry| workspace.join(&entry.relative_path))
        .collect();
    let outcome = tgrep_core::builder::build_index_for_files(
        workspace,
        &index,
        &files,
        tgrep_core::builder::DEFAULT_INDEX_BUFFER_BYTES,
    )
    .map_err(|e| ConstellationError::Io {
        detail: format!("trigram index build failed: {e}"),
    })?;
    if outcome.indexed != entries.len() {
        return Ok(LexicalRebind::Drifted {
            key: outcome
                .unreadable
                .first()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| "incomplete lexical coverage".to_string()),
        });
    }

    // The binding check: every source file re-hashed must equal the digest
    // the capture recorded. One drifted file means the index answers about
    // bytes this generation did not pin — write no tag and report it.
    for entry in entries {
        let path = workspace.join(&entry.relative_path);
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(_) => {
                return Ok(LexicalRebind::Drifted {
                    key: entry.canonical_key.clone(),
                });
            }
        };
        if super::sha256_hex(&bytes) != entry.source_digest {
            return Ok(LexicalRebind::Drifted {
                key: entry.canonical_key.clone(),
            });
        }
    }

    let tag = LexicalTag {
        generation_id: generation_id.to_string(),
        source_set_digest: source_set_digest.to_string(),
        built_at: super::rfc3339_now(),
    };
    let json = serde_json::to_string_pretty(&tag).map_err(|e| ConstellationError::Io {
        detail: format!("cannot serialise the lexical tag: {e}"),
    })?;
    let tmp = tag_file.with_extension("json.tmp");
    std::fs::write(&tmp, &json).map_err(|e| ConstellationError::Io {
        detail: format!("cannot write {}: {e}", tmp.display()),
    })?;
    // Temp + rename: a reader either sees the old tag or the new one, never
    // a torn JSON half-written mid-build.
    std::fs::rename(&tmp, &tag_file).map_err(|e| ConstellationError::Io {
        detail: format!("cannot publish {}: {e}", tag_file.display()),
    })?;

    Ok(LexicalRebind::Bound {
        files_indexed: outcome.indexed,
    })
}

/// Whether the trigram index faithfully represents `manifest`'s generation.
pub fn binding_for(
    workspace: &Path,
    manifest: &super::manifest::GenerationManifest,
) -> LexicalBinding {
    let Ok(json) = std::fs::read_to_string(tag_path(workspace)) else {
        return LexicalBinding::Missing;
    };
    let Ok(tag) = serde_json::from_str::<LexicalTag>(&json) else {
        return LexicalBinding::Missing;
    };
    if tag.generation_id == manifest.generation_id
        && tag.source_set_digest == manifest.source_set_digest
    {
        LexicalBinding::Bound
    } else {
        LexicalBinding::Stale
    }
}

/// The set of `relative_path`s matching `query` through the bound trigram
/// index. Returns `Ok(None)` when the index is missing, stale, or the query
/// cannot be planned — the caller then falls back to the pinned scan.
///
/// Only called once `binding_for` has returned `Bound`; rechecking inside
/// would read the manifest twice and let the two disagree.
pub fn query_paths(
    workspace: &Path,
    query: &str,
    limit: usize,
) -> Result<Option<Vec<String>>, ConstellationError> {
    let index = index_dir(workspace);
    // The public search is a literal substring search. Regex planning would
    // interpret `.` and `|` as operators and narrow on the wrong expression.
    let plan = tgrep_core::query::build_literal_plan(query, true);
    if plan.is_match_all() {
        return Ok(None);
    }
    let mut reader = match tgrep_core::reader::IndexReader::open(&index) {
        Ok(r) => r,
        Err(_) => return Ok(None),
    };

    let file_ids =
        tgrep_core::query::execute_plan(&plan, &|trigram| reader.lookup_trigram(trigram));

    let mut paths = Vec::with_capacity(file_ids.len().min(limit));
    for file_id in file_ids {
        if let Some(path) = reader.file_path(file_id) {
            // tgrep stores paths relative to the build root (the `.forgeplan`
            // dir) — the same shape `SourceEntry::relative_path` carries.
            paths.push(path.to_string());
            if paths.len() >= limit {
                break;
            }
        }
    }
    reader.close();
    Ok(Some(paths))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captured_entry_comparison_ignores_only_observation_time() {
        let mut published = SourceEntry {
            canonical_key: "PRD-001".into(),
            relative_path: "prds/PRD-001.md".into(),
            checkout_id: "checkout".into(),
            index_epoch: 1,
            incarnation: 2,
            row_revision: 3,
            source_digest: "source-digest".into(),
            input_digest: Some("input-digest".into()),
            profile_id: Some("profile".into()),
            semantic_state: crate::constellation::jobs::SemanticState::Ready,
            diagnostic_codes: Vec::new(),
            observed_at: "published observation".into(),
        };
        let mut recaptured = SourceEntry {
            canonical_key: "PRD-001".into(),
            relative_path: "prds/PRD-001.md".into(),
            checkout_id: "checkout".into(),
            index_epoch: 1,
            incarnation: 2,
            row_revision: 3,
            source_digest: "source-digest".into(),
            input_digest: Some("input-digest".into()),
            profile_id: Some("profile".into()),
            semantic_state: crate::constellation::jobs::SemanticState::Ready,
            diagnostic_codes: Vec::new(),
            observed_at: "recaptured observation".into(),
        };
        assert!(source_entry_matches_capture(&recaptured, &published));

        recaptured.source_digest = "changed-source-digest".into();
        assert!(!source_entry_matches_capture(&recaptured, &published));
        recaptured.source_digest = "source-digest".into();
        published.row_revision = 4;
        assert!(!source_entry_matches_capture(&recaptured, &published));
    }

    async fn rooted_fixture() -> (
        tempfile::TempDir,
        crate::constellation::facade::MaintainCapability,
        crate::constellation::facade::PublishedReadView,
        std::sync::Arc<crate::constellation::capture::CapturedSourceView>,
    ) {
        use crate::constellation::{capture, facade, source_root::OpenedSourceRoot};
        let temporary = tempfile::tempdir().unwrap();
        let workspace = temporary.path().canonicalize().unwrap();
        for directory in crate::workspace::ARTIFACT_DIRS {
            std::fs::create_dir(workspace.join(directory)).unwrap();
        }
        std::fs::write(
            workspace.join("prds/PRD-001.md"),
            "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Captured\n---\nuniquecapturedxyz\n",
        )
        .unwrap();
        let mut budget = capture::CaptureBudget::default();
        let root = OpenedSourceRoot::open_registered(&workspace, &mut budget).unwrap();
        let capability = facade::MaintainCapability::from_opened_root(&workspace, root).unwrap();
        facade::resume_admission();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        let (view, _) =
            facade::maintain_index(&capability, capture::CaptureLimits::default(), deadline)
                .await
                .unwrap();
        let mut budget = capture::CaptureBudget::default();
        let captured = capture::capture_source_at_with_budget(
            &capture::CaptureRequest::new(&workspace)
                .with_published_manifest(view.manifest.clone()),
            capture::CaptureLimits::default(),
            &mut budget,
            capability.opened_root().unwrap(),
            &view.manifest.checkout_id,
            view.manifest.index_epoch,
            capture::FilesystemSupport::Supported,
        )
        .await
        .unwrap();
        (temporary, capability, view, std::sync::Arc::new(captured))
    }

    #[tokio::test]
    async fn rooted_rebuild_indexes_retained_bytes_not_a_later_disk_read() {
        let (_temporary, capability, view, captured) = rooted_fixture().await;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        let publisher = crate::constellation::publisher::RootedIndexPublisher::acquire(
            capability.opened_root().unwrap(),
            capability.workspace(),
            std::time::Duration::from_secs(5),
        )
        .unwrap();
        let guard = crate::workspace::lock::acquire_rooted_workspace_lock(&publisher, deadline)
            .await
            .unwrap();
        // A deliberately non-cooperating external edit cannot alter what the
        // already-published immutable generation's cache is built from.
        let changed =
            "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Changed\n---\nzzchangedfreshqq\n";
        std::fs::write(capability.workspace().join("prds/PRD-001.md"), changed).unwrap();
        std::fs::write(tag_path(capability.workspace()), b"{}").unwrap();
        let rebuilt =
            rebuild_rooted_for_generation(&publisher, &guard, &view.manifest, &captured, deadline)
                .unwrap();
        assert_eq!(rebuilt, Some(LexicalRebind::Bound { files_indexed: 1 }));
        assert_eq!(
            binding_for(capability.workspace(), &view.manifest),
            LexicalBinding::Bound
        );
        assert_eq!(
            query_paths(capability.workspace(), "uniquecapturedxyz", 10)
                .unwrap()
                .unwrap(),
            ["prds/PRD-001.md"]
        );
        assert!(
            query_paths(capability.workspace(), "zzchangedfreshqq", 10)
                .unwrap()
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            std::fs::read_to_string(capability.workspace().join("prds/PRD-001.md")).unwrap(),
            changed
        );
    }

    #[tokio::test]
    async fn expired_rooted_rebuild_preserves_the_existing_binding() {
        let (_temporary, capability, view, captured) = rooted_fixture().await;
        let publisher = crate::constellation::publisher::RootedIndexPublisher::acquire(
            capability.opened_root().unwrap(),
            capability.workspace(),
            std::time::Duration::from_secs(5),
        )
        .unwrap();
        let guard = crate::workspace::lock::acquire_rooted_workspace_lock(
            &publisher,
            std::time::Instant::now() + std::time::Duration::from_secs(5),
        )
        .await
        .unwrap();
        let tag = std::fs::read(tag_path(capability.workspace())).unwrap();
        let error = rebuild_rooted_for_generation(
            &publisher,
            &guard,
            &view.manifest,
            &captured,
            std::time::Instant::now(),
        )
        .unwrap_err();
        assert!(matches!(error, ConstellationError::IndexBusy { .. }));
        assert_eq!(
            std::fs::read(tag_path(capability.workspace())).unwrap(),
            tag
        );
        assert_eq!(
            query_paths(capability.workspace(), "uniquecapturedxyz", 10)
                .unwrap()
                .unwrap(),
            ["prds/PRD-001.md"]
        );
    }

    /// Build a real trigram index over a temp corpus and query it — the
    /// seam that failed in production must first be proven here.
    #[test]
    fn query_paths_finds_indexed_file() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        std::fs::create_dir_all(ws.join("specs")).unwrap();
        std::fs::write(
            ws.join("specs/SPEC-001-cache.md"),
            "---\nid: SPEC-001\n---\n# cache invalidation\n",
        )
        .unwrap();
        std::fs::create_dir_all(ws.join("adrs")).unwrap();
        std::fs::write(
            ws.join("adrs/ADR-001-other.md"),
            "---\nid: ADR-001\n---\n# x\n",
        )
        .unwrap();

        let index = index_dir(ws);
        std::fs::create_dir_all(&index).unwrap();
        tgrep_core::builder::build_index_with_options(
            ws,
            Some(&index),
            &tgrep_core::builder::BuildOptions {
                include_hidden: true,
                no_require_git: true,
                exclude_dirs: vec!["tgrep".to_string(), ".git".to_string()],
                ..Default::default()
            },
        )
        .unwrap();

        let paths = query_paths(ws, "cache", 10).unwrap();
        assert_eq!(paths, Some(vec!["specs/SPEC-001-cache.md".to_string()]));

        // A nonexistent term finds nothing, and a 1-char pattern is
        // unplannable → None (caller falls back to the pinned scan).
        let none = query_paths(ws, "zzznotfound", 10).unwrap();
        assert_eq!(none, Some(vec![]));
        // A search term is literal. Regex-planning `cache.` would otherwise
        // shortlist `cache invalidation` even though it has no dot.
        let punctuation = query_paths(ws, "cache.", 10).unwrap();
        assert!(
            !punctuation
                .unwrap_or_default()
                .contains(&"specs/SPEC-001-cache.md".to_string())
        );
    }
}
