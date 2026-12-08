//! Owner-scoped, recoverable publication of a repaired legacy index.
//!
//! The identity-repair journal remains the reader/writer barrier throughout
//! staging and publication. This module never obtains an ordinary store permit.

#[cfg(all(test, not(windows)))]
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

#[cfg(test)]
use crate::artifact::identity_repair::ValidatedLegacyRepair;
use crate::artifact::identity_repair::{self, JournalStatus};
use crate::db::{legacy_repair_rows, migrate};

const NAMES: [&str; 3] = [
    migrate::IDENTITY_V5_ARTIFACTS_TABLE,
    migrate::IDENTITY_V5_RELATIONS_TABLE,
    migrate::IDENTITY_V5_EVIDENCE_TABLE,
];

#[cfg(test)]
static REPAIR_FAILPOINTS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::BTreeMap<PathBuf, &'static str>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::BTreeMap::new()));

#[cfg(test)]
pub(crate) fn fail_repair_once(workspace: &Path, point: &'static str) {
    REPAIR_FAILPOINTS
        .lock()
        .unwrap()
        .insert(workspace.to_path_buf(), point);
}

#[cfg(test)]
pub(crate) fn repair_stage_path_for_test(workspace: &Path, journal_id: &str) -> Result<PathBuf> {
    let dir = current_plan_directory(workspace, journal_id)?;
    let plan: RepairIndexPlan = serde_json::from_slice(&read_regular(&dir.join("plan.json"))?)?;
    if !plan
        .stage_name
        .strip_prefix("stage-")
        .is_some_and(|suffix| {
            suffix.len() == 64
                && suffix
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        })
    {
        bail!("invalid repair stage name");
    }
    Ok(dir.join(plan.stage_name))
}

#[cfg(test)]
fn failpoint(workspace: &Path, point: &str) -> Result<()> {
    let mut pending = REPAIR_FAILPOINTS.lock().unwrap();
    if pending.get(workspace).copied() == Some(point) {
        pending.remove(workspace);
        bail!("injected repair interruption at {point}");
    }
    Ok(())
}

#[cfg(not(test))]
fn failpoint(_workspace: &Path, _point: &str) -> Result<()> {
    Ok(())
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TablePlan {
    name: String,
    before_digest: Option<String>,
    after_digest: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RepairIndexPlan {
    version: u32,
    workspace: PathBuf,
    journal_id: String,
    journal_digest: String,
    inventory_digest: String,
    source_digest: String,
    operation_time: String,
    stage_name: String,
    old_marker: Option<Vec<u8>>,
    original_table_digests: [String; 3],
    new_marker: migrate::IdentityV5Marker,
    tables: Vec<TablePlan>,
    digest: String,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RepairHeader {
    version: u32,
    workspace: PathBuf,
    journal_id: String,
    journal_digest: String,
    inventory_digest: String,
    operation_time: String,
}

fn plan_digest(plan: &RepairIndexPlan) -> Result<String> {
    let mut copy = plan.clone();
    copy.digest.clear();
    Ok(identity_repair::sha256_hex(&serde_json::to_vec(&copy)?))
}
fn random_component(prefix: &str) -> Result<String> {
    use rand::TryRngCore;
    let mut bytes = [0u8; 16];
    rand::rngs::OsRng
        .try_fill_bytes(&mut bytes)
        .map_err(|error| anyhow::anyhow!("cannot generate repair staging name: {error}"))?;
    Ok(format!("{prefix}{}", identity_repair::sha256_hex(&bytes)))
}

#[cfg(test)]
fn plan_directory(workspace: &Path, journal_id: &str) -> PathBuf {
    // Journal IDs are data, never filesystem components.
    workspace.join("lance").join(format!(
        "legacy-repair-{}",
        identity_repair::sha256_hex(journal_id.as_bytes())
    ))
}

#[cfg(test)]
fn revision_directory(
    workspace: &Path,
    journal_id: &str,
    journal_digest: &str,
    inventory_digest: &str,
) -> PathBuf {
    let revision =
        identity_repair::sha256_hex(format!("{journal_digest}:{inventory_digest}").as_bytes());
    workspace.join("lance").join(format!(
        "legacy-repair-{}-{revision}",
        identity_repair::sha256_hex(journal_id.as_bytes())
    ))
}

#[cfg(test)]
fn select_plan_directory(
    workspace: &Path,
    journal_id: &str,
    journal_digest: &str,
    inventory_digest: &str,
    status: JournalStatus,
) -> Result<PathBuf> {
    // Continue a pre-revision forward attempt in place. Never repurpose it
    // for rollback: it may contain the only backup of the original index.
    let legacy = plan_directory(workspace, journal_id);
    if status == JournalStatus::CanonicalCommittedIndexPending {
        match std::fs::symlink_metadata(&legacy) {
            Ok(_) => return Ok(legacy),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(revision_directory(
        workspace,
        journal_id,
        journal_digest,
        inventory_digest,
    ))
}

#[cfg(test)]
fn current_plan_directory(workspace: &Path, journal_id: &str) -> Result<PathBuf> {
    let digest = identity_repair::pending_repair_digest(workspace, journal_id)?;
    let source = identity_repair::census_workspace(workspace)?;
    let journal = identity_repair::inspect_repair_journal(workspace, journal_id)?;
    select_plan_directory(
        workspace,
        journal_id,
        &digest,
        &source.inventory_digest,
        journal.status,
    )
}
#[cfg(all(test, windows))]
fn ensure_repair_directory(path: &Path) -> Result<()> {
    let parent = path.parent().context("repair directory has no parent")?;
    let (_, barrier, diagnostic) =
        crate::constellation::durability::windows_ntfs_primitive_barrier(parent);
    let barrier =
        barrier.ok_or_else(|| anyhow::anyhow!("repair durability unavailable: {diagnostic:?}"))?;
    barrier.ensure_dir(path)?;
    real_directory(path)
}

#[cfg(all(test, windows))]
fn publish_repair_file(dir: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    let (_, barrier, diagnostic) =
        crate::constellation::durability::windows_ntfs_primitive_barrier(dir);
    let barrier =
        barrier.ok_or_else(|| anyhow::anyhow!("repair durability unavailable: {diagnostic:?}"))?;
    crate::constellation::durability::install_immutable_file(dir, name, bytes, barrier.as_ref())?;
    Ok(())
}

#[cfg(test)]
fn repair_operation_time(dir: &Path, proof: &ValidatedLegacyRepair<'_>) -> Result<String> {
    proof.revalidate(proof.workspace())?;
    let lance = proof.workspace().join("lance");
    real_directory(&lance)?;
    #[cfg(windows)]
    ensure_repair_directory(dir)?;
    #[cfg(not(windows))]
    match std::fs::create_dir(dir) {
        Ok(()) => std::fs::File::open(&lance)?.sync_all()?,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => real_directory(dir)?,
        Err(error) => return Err(error.into()),
    }
    let path = dir.join("header.json");
    if let Err(error) = std::fs::symlink_metadata(&path) {
        if error.kind() != std::io::ErrorKind::NotFound {
            return Err(error.into());
        }
        let header = RepairHeader {
            version: 1,
            workspace: proof.workspace().to_path_buf(),
            journal_id: proof.journal_id().to_owned(),
            journal_digest: proof.journal_digest().to_owned(),
            inventory_digest: proof.source_digest().to_owned(),
            operation_time: chrono::Utc::now().to_rfc3339(),
        };
        #[cfg(windows)]
        publish_repair_file(dir, "header.json", &serde_json::to_vec(&header)?)?;
        #[cfg(not(windows))]
        {
            let temporary = dir.join(random_component("header-tmp-")?);
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temporary)?;
            file.write_all(&serde_json::to_vec(&header)?)?;
            file.sync_all()?;
            std::fs::hard_link(&temporary, &path)?;
            std::fs::File::open(dir)?.sync_all()?;
            std::fs::remove_file(temporary)?;
            std::fs::File::open(dir)?.sync_all()?;
        }
    }
    let header: RepairHeader = serde_json::from_slice(&read_regular(&path)?)?;
    if header.version != 1
        || header.workspace.as_path() != proof.workspace()
        || header.journal_id != proof.journal_id()
        || header.journal_digest != proof.journal_digest()
        || header.inventory_digest != proof.source_digest()
        || chrono::DateTime::parse_from_rfc3339(&header.operation_time).is_err()
    {
        bail!("repair staging header is damaged or belongs to another journal");
    }
    proof.revalidate(proof.workspace())?;
    Ok(header.operation_time)
}

fn repair_operation_time_rooted(
    index: &crate::constellation::source_root::WriteDir,
    dir: &crate::constellation::source_root::WriteDir,
    proof: &identity_repair::RootedValidatedLegacyRepair<'_, '_>,
) -> Result<String> {
    use std::ffi::OsStr;
    use std::io::Write;
    proof.revalidate()?;
    let gate = crate::constellation::source_root::deadline_gate(proof.deadline());
    if dir
        .open_publication_read(OsStr::new("header.json"), false, &gate)?
        .is_absent()
    {
        let header = RepairHeader {
            version: 1,
            workspace: proof.workspace().to_path_buf(),
            journal_id: proof.journal_id().to_owned(),
            journal_digest: proof.journal_digest().to_owned(),
            inventory_digest: proof.source_digest().to_owned(),
            operation_time: chrono::Utc::now().to_rfc3339(),
        };
        let temporary = random_component("header-tmp-")?;
        let name = OsStr::new(&temporary);
        let mut file = dir.create_file_new(name)?;
        let published = (|| -> Result<()> {
            file.write_all(&serde_json::to_vec(&header)?)?;
            file.sync_all()?;
            proof.revalidate()?;
            dir.rename_to(name, dir, OsStr::new("header.json"), false)?;
            dir.sync()?;
            index.sync()?;
            Ok(())
        })();
        if published.is_err() {
            let _ = dir.remove_file(name);
        }
        published?;
    }
    let mut file = dir
        .open_publication_read(OsStr::new("header.json"), false, &gate)?
        .into_file()
        .ok_or_else(|| anyhow::anyhow!("repair header disappeared"))?;
    let bytes = crate::constellation::source_root::read_gated(&mut file, &gate)?;
    let header: RepairHeader = serde_json::from_slice(&bytes)?;
    if header.version != 1
        || header.workspace != proof.workspace()
        || header.journal_id != proof.journal_id()
        || header.journal_digest != proof.journal_digest()
        || header.inventory_digest != proof.source_digest()
        || chrono::DateTime::parse_from_rfc3339(&header.operation_time).is_err()
    {
        bail!("repair staging header is damaged or belongs to another journal");
    }
    proof.revalidate()?;
    Ok(header.operation_time)
}

#[cfg(test)]
fn real_directory(path: &Path) -> Result<()> {
    let meta = std::fs::symlink_metadata(path)?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            bail!(
                "repair transaction directory is a reparse point: {}",
                path.display()
            );
        }
    }
    if !meta.is_dir() || meta.file_type().is_symlink() {
        bail!(
            "repair transaction directory is not a real directory: {}",
            path.display()
        );
    }
    Ok(())
}

#[cfg(test)]
fn read_regular(path: &Path) -> Result<Vec<u8>> {
    use std::io::Read;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path)?;
    let meta = file.metadata()?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            bail!(
                "repair transaction file is a reparse point: {}",
                path.display()
            );
        }
    }
    if !meta.is_file() || meta.len() > 4 * 1024 * 1024 {
        bail!(
            "repair transaction file is not a bounded regular file: {}",
            path.display()
        );
    }
    let mut bytes = Vec::new();
    file.take(4 * 1024 * 1024 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > 4 * 1024 * 1024 {
        bail!("repair transaction file grew beyond the size limit");
    }
    Ok(bytes)
}

#[cfg(test)]
fn marker_bytes(workspace: &Path) -> Result<Option<Vec<u8>>> {
    let path = workspace
        .join("lance")
        .join(migrate::IDENTITY_V5_MARKER_FILE);
    match std::fs::symlink_metadata(&path) {
        Ok(_) => Ok(Some(read_regular(&path)?)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
fn validate_plan(plan: &RepairIndexPlan, proof: &ValidatedLegacyRepair<'_>) -> Result<()> {
    proof.revalidate(proof.workspace())?;
    validate_plan_binding(
        plan,
        proof.workspace(),
        proof.journal_id(),
        proof.journal_digest(),
        proof.source_digest(),
        marker_bytes(proof.workspace())?.as_deref(),
    )
}

fn validate_plan_binding(
    plan: &RepairIndexPlan,
    workspace: &Path,
    journal_id: &str,
    journal_digest: &str,
    inventory_digest: &str,
    actual_marker: Option<&[u8]>,
) -> Result<()> {
    if plan.version != 1
        || plan.workspace.as_path() != workspace
        || plan.journal_id != journal_id
        || plan.journal_digest != journal_digest
        || plan.inventory_digest != inventory_digest
        || plan.tables.len() != NAMES.len()
        || !plan
            .stage_name
            .strip_prefix("stage-")
            .is_some_and(|suffix| {
                suffix.len() == 64
                    && suffix
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            })
        || plan
            .tables
            .iter()
            .zip(NAMES)
            .any(|(table, name)| table.name != name)
        || plan.new_marker.version != migrate::IDENTITY_V5_VERSION
        || !plan.new_marker.completed
        || plan.new_marker.artifacts_table != NAMES[0]
        || plan.new_marker.relations_table != NAMES[1]
        || plan.new_marker.evidence_table != NAMES[2]
        || plan.new_marker.source_digest != plan.source_digest
        || plan.digest != plan_digest(plan)?
    {
        bail!("repair index plan is damaged or belongs to another repair");
    }
    let semantic = plan
        .new_marker
        .semantic
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("repaired index has no semantic protocol"))?;
    if semantic.protocol != 1
        || semantic.active_profile_digest.as_deref()
            != plan
                .new_marker
                .embeddings
                .as_ref()
                .map(|profile| profile.profile_digest.as_str())
    {
        bail!("repaired index has inconsistent semantic protocol and profile");
    }
    let expected = serde_json::to_vec_pretty(&plan.new_marker)?;
    if actual_marker != plan.old_marker.as_deref() && actual_marker != Some(expected.as_slice()) {
        bail!("identity marker changed during repair index publication");
    }
    Ok(())
}

fn rooted_marker_bytes(
    index: &crate::constellation::source_root::WriteDir,
    deadline: std::time::Instant,
) -> Result<Option<Vec<u8>>> {
    let gate = crate::constellation::source_root::deadline_gate(deadline);
    let Some(mut file) = index
        .open_publication_read(
            std::ffi::OsStr::new(migrate::IDENTITY_V5_MARKER_FILE),
            false,
            &gate,
        )?
        .into_file()
    else {
        return Ok(None);
    };
    let bytes = crate::constellation::source_root::read_gated(&mut file, &gate)?;
    Ok(Some(bytes))
}

fn rooted_plan_name(
    index: &crate::constellation::source_root::WriteDir,
    proof: &identity_repair::RootedValidatedLegacyRepair<'_, '_>,
    status: JournalStatus,
) -> Result<String> {
    let journal = identity_repair::sha256_hex(proof.journal_id().as_bytes());
    let legacy = format!("legacy-repair-{journal}");
    if status == JournalStatus::CanonicalCommittedIndexPending
        && index.open_dir(std::ffi::OsStr::new(&legacy))?.is_some()
    {
        return Ok(legacy);
    }
    let revision = identity_repair::sha256_hex(
        format!("{}:{}", proof.journal_digest(), proof.source_digest()).as_bytes(),
    );
    Ok(format!("{legacy}-{revision}"))
}

fn load_plan_rooted(
    index: &crate::constellation::source_root::WriteDir,
    dir: &crate::constellation::source_root::WriteDir,
    proof: &identity_repair::RootedValidatedLegacyRepair<'_, '_>,
) -> Result<RepairIndexPlan> {
    proof.revalidate()?;
    let gate = crate::constellation::source_root::deadline_gate(proof.deadline());
    let mut file = dir
        .open_publication_read(std::ffi::OsStr::new("plan.json"), false, &gate)?
        .into_file()
        .ok_or_else(|| anyhow::anyhow!("repair index plan is missing"))?;
    let bytes = crate::constellation::source_root::read_gated(&mut file, &gate)?;
    let plan: RepairIndexPlan = serde_json::from_slice(&bytes)?;
    validate_plan_binding(
        &plan,
        proof.workspace(),
        proof.journal_id(),
        proof.journal_digest(),
        proof.source_digest(),
        rooted_marker_bytes(index, proof.deadline())?.as_deref(),
    )?;
    if dir.open_dir(std::ffi::OsStr::new("backup"))?.is_none()
        || dir
            .open_dir(std::ffi::OsStr::new(&plan.stage_name))?
            .is_none()
    {
        bail!("repair plan stage or backup is missing");
    }
    proof.revalidate()?;
    Ok(plan)
}

#[cfg(test)]
fn load_plan(dir: &Path, proof: &ValidatedLegacyRepair<'_>) -> Result<RepairIndexPlan> {
    real_directory(dir)?;
    real_directory(&dir.join("backup"))?;
    let plan: RepairIndexPlan = serde_json::from_slice(&read_regular(&dir.join("plan.json"))?)?;
    validate_plan(&plan, proof)?;
    real_directory(&dir.join(&plan.stage_name))?;
    Ok(plan)
}

#[cfg(test)]
fn validate_unchanged_plan(
    dir: &Path,
    proof: &ValidatedLegacyRepair<'_>,
    digest: &str,
) -> Result<()> {
    let current = load_plan(dir, proof)?;
    if current.digest != digest {
        bail!("repair index plan changed during publication");
    }
    Ok(())
}

#[cfg(test)]
async fn connection(root: &Path) -> Result<lancedb::connection::Connection> {
    Ok(
        lancedb::connect(root.to_str().context("non-UTF-8 Lance path")?)
            .execute()
            .await?,
    )
}

async fn pre_v5_connection_rooted(
    proof: &identity_repair::RootedValidatedLegacyRepair<'_, '_>,
    guard: &crate::workspace::lock::RootedIndexWorkspaceLock<'_>,
) -> Result<lancedb::connection::Connection> {
    let stage = std::sync::Arc::new(crate::constellation::read_backend::ReadStage::new(
        proof.deadline(),
    ));
    let backend = std::sync::Arc::new(
        crate::constellation::read_backend::ConfinedReadBackend::from_legacy_repair_pre_v5(
            proof, guard, stage,
        )?,
    );
    let url = reqwest::Url::from_directory_path(proof.workspace().join("lance"))
        .map_err(|_| anyhow::anyhow!("invalid pre-v5 index URL"))?;
    let suffix = url
        .as_str()
        .strip_prefix("file://")
        .ok_or_else(|| anyhow::anyhow!("invalid pre-v5 index URL"))?;
    let uri = format!("file-object-store://{suffix}");
    Ok(lancedb::connect(&uri)
        .session(backend.session())
        .execute()
        .await?)
}

#[cfg(test)]
async fn old_rows(
    workspace: &Path,
    plan: Option<&RepairIndexPlan>,
    dir: &Path,
    marker: Option<&migrate::IdentityV5Marker>,
) -> Result<[Vec<arrow_array::RecordBatch>; 3]> {
    let live = workspace.join("lance");
    let backup = dir.join("backup");
    let mut rows: [Vec<arrow_array::RecordBatch>; 3] = Default::default();
    for (index, out) in rows.iter_mut().enumerate() {
        if marker.is_none() {
            let name = ["artifacts", "relations", "evidence"][index];
            if let Some(plan) = plan {
                let actual =
                    migrate::semantic_rebuild_tree_digest(&live.join(format!("{name}.lance")))?;
                if actual != plan.original_table_digests[index] {
                    bail!("original {name} table changed during repair");
                }
            }
            let db = connection(&live).await?;
            *out = migrate::table_rows(&db, name).await?;
            continue;
        }
        let filename = format!("{}.lance", NAMES[index]);
        let saved = backup.join(&filename);
        let (root, path) = match std::fs::symlink_metadata(&saved) {
            Ok(_) => (&backup, saved),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                (&live, live.join(&filename))
            }
            Err(error) => return Err(error.into()),
        };
        if let Some(plan) = plan {
            let actual = migrate::semantic_rebuild_tree_digest(&path)?;
            if Some(actual.as_str()) != plan.tables[index].before_digest.as_deref() {
                bail!(
                    "original {} table no longer matches repair plan",
                    NAMES[index]
                );
            }
        }
        let db = connection(root).await?;
        *out = migrate::table_rows(&db, NAMES[index]).await?;
    }
    Ok(rows)
}

async fn old_rows_rooted(
    owner: &crate::constellation::publisher::RootedIndexPublisher,
    guard: &crate::workspace::lock::RootedIndexWorkspaceLock<'_>,
    proof: &identity_repair::RootedValidatedLegacyRepair<'_, '_>,
    plan_name: &str,
    dir: &crate::constellation::source_root::WriteDir,
    plan: Option<&RepairIndexPlan>,
    marker: Option<&migrate::IdentityV5Marker>,
) -> Result<[Vec<arrow_array::RecordBatch>; 3]> {
    use std::ffi::OsStr;
    proof.revalidate()?;
    guard.validate_legacy_repair_plan(owner, plan_name, proof.source_digest())?;
    let index = guard.index_dir()?;
    let read_index = index.as_read_dir()?;
    let backup = dir.open_dir(OsStr::new("backup"))?;
    let pre_v5 = if marker.is_none() {
        Some(pre_v5_connection_rooted(proof, guard).await?)
    } else {
        None
    };
    let mut rows: [Vec<arrow_array::RecordBatch>; 3] = Default::default();
    for (i, out) in rows.iter_mut().enumerate() {
        if let Some(db) = &pre_v5 {
            let name = ["artifacts", "relations", "evidence"][i];
            let tree = read_index
                .open_dir(OsStr::new(&format!("{name}.lance")))?
                .ok_or_else(|| anyhow::anyhow!("original legacy {name} table is missing"))?;
            if let Some(plan) = plan
                && migrate::semantic_rebuild_tree_digest_rooted(&tree, proof.deadline())?
                    != plan.original_table_digests[i]
            {
                bail!("original {name} table changed during repair");
            }
            *out = migrate::table_rows(db, name).await?;
            continue;
        }
        let filename = format!("{}.lance", NAMES[i]);
        let saved = match &backup {
            Some(backup) => backup.as_read_dir()?.open_dir(OsStr::new(&filename))?,
            None => None,
        };
        let from_backup = saved.is_some();
        let tree = match saved {
            Some(tree) => tree,
            None => read_index
                .open_dir(OsStr::new(&filename))?
                .ok_or_else(|| anyhow::anyhow!("original {} table is missing", NAMES[i]))?,
        };
        if let Some(plan) = plan {
            let actual = migrate::semantic_rebuild_tree_digest_rooted(&tree, proof.deadline())?;
            if Some(actual.as_str()) != plan.tables[i].before_digest.as_deref() {
                bail!("original {} table no longer matches repair plan", NAMES[i]);
            }
        }
        if from_backup {
            let backup = backup
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("repair backup disappeared"))?;
            let writer = owner
                .open_legacy_repair_tree_writer(
                    guard,
                    backup,
                    plan_name,
                    "backup",
                    proof.source_digest(),
                )
                .await?;
            *out = migrate::table_rows(writer.connection(guard)?, NAMES[i]).await?;
        } else {
            let writer = owner.open_legacy_writer(guard).await?;
            *out = migrate::table_rows(writer.connection(guard)?, NAMES[i]).await?;
        }
        let current = if from_backup {
            backup
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("repair backup disappeared"))?
                .as_read_dir()?
                .open_dir(OsStr::new(&filename))?
        } else {
            read_index.open_dir(OsStr::new(&filename))?
        }
        .ok_or_else(|| anyhow::anyhow!("original table disappeared during repair"))?;
        if current.identity()? != tree.identity()? {
            bail!("original table was replaced during repair");
        }
        proof.revalidate()?;
    }
    Ok(rows)
}

/// Exact proof of the repair's published marker and fixed table trees.
pub(crate) struct RootedVerifiedLegacyIndex {
    journal_id: String,
    journal_digest: String,
    inventory_digest: String,
    marker: Vec<u8>,
    table_digests: [String; 3],
}

impl RootedVerifiedLegacyIndex {
    pub(crate) fn revalidate(
        &self,
        proof: &identity_repair::RootedValidatedLegacyRepair<'_, '_>,
        guard: &crate::workspace::lock::RootedIndexWorkspaceLock<'_>,
    ) -> Result<()> {
        proof.revalidate()?;
        guard.validate_repair(proof.root(), proof.journal_id(), proof.journal_digest())?;
        if self.journal_id != proof.journal_id()
            || self.journal_digest != proof.journal_digest()
            || self.inventory_digest != proof.source_digest()
        {
            bail!("verified legacy index belongs to another repair");
        }
        let index = guard.index_dir()?;
        if rooted_marker_bytes(&index, proof.deadline())?.as_deref() != Some(self.marker.as_slice())
        {
            bail!("verified legacy marker changed");
        }
        let read = index.as_read_dir()?;
        for (name, expected) in NAMES.iter().zip(&self.table_digests) {
            let filename = format!("{name}.lance");
            let tree = read
                .open_dir(std::ffi::OsStr::new(&filename))?
                .ok_or_else(|| anyhow::anyhow!("verified legacy table is missing"))?;
            if migrate::semantic_rebuild_tree_digest_rooted(&tree, proof.deadline())? != *expected {
                bail!("verified legacy table {name} changed");
            }
        }
        proof.revalidate()
    }
}

async fn verify_published_index_rooted(
    owner: &crate::constellation::publisher::RootedIndexPublisher,
    guard: &crate::workspace::lock::RootedIndexWorkspaceLock<'_>,
    proof: &identity_repair::RootedValidatedLegacyRepair<'_, '_>,
    plan: &RepairIndexPlan,
    rows: &[Vec<arrow_array::RecordBatch>; 3],
) -> Result<RootedVerifiedLegacyIndex> {
    proof.revalidate()?;
    guard.validate_for(owner)?;
    let marker = serde_json::to_vec_pretty(&plan.new_marker)?;
    let index = guard.index_dir()?;
    validate_plan_binding(
        plan,
        proof.workspace(),
        proof.journal_id(),
        proof.journal_digest(),
        proof.source_digest(),
        rooted_marker_bytes(&index, proof.deadline())?.as_deref(),
    )?;
    if rooted_marker_bytes(&index, proof.deadline())?.as_deref() != Some(marker.as_slice()) {
        bail!("published legacy marker differs from the repair plan");
    }
    let writer = owner.open_legacy_writer(guard).await?;
    migrate::verify_prepared_identity_v5_rows(writer.connection(guard)?, rows).await?;
    let table_digests: [String; 3] =
        std::array::from_fn(|index| plan.tables[index].after_digest.clone());
    let verified = RootedVerifiedLegacyIndex {
        journal_id: proof.journal_id().to_owned(),
        journal_digest: proof.journal_digest().to_owned(),
        inventory_digest: proof.source_digest().to_owned(),
        marker,
        table_digests,
    };
    verified.revalidate(proof, guard)?;
    Ok(verified)
}

/// A capability created only after exact row and fixed-table verification.
/// Its fields are private so a caller cannot assert publication by constructing it.
#[cfg(test)]
struct VerifiedLegacyIndex {
    workspace: PathBuf,
    journal_id: String,
    journal_digest: String,
    inventory_digest: String,
    marker: Vec<u8>,
    table_digests: [String; 3],
}

#[cfg(test)]
impl VerifiedLegacyIndex {
    fn matches_repair(&self, proof: &ValidatedLegacyRepair<'_>) -> bool {
        if self.workspace.as_path() != proof.workspace()
            || self.journal_id != proof.journal_id()
            || self.journal_digest != proof.journal_digest()
            || self.inventory_digest != proof.source_digest()
            || proof.revalidate(proof.workspace()).is_err()
            || marker_bytes(proof.workspace()).ok().flatten().as_deref()
                != Some(self.marker.as_slice())
        {
            return false;
        }
        NAMES
            .iter()
            .zip(&self.table_digests)
            .all(|(name, expected)| {
                migrate::semantic_rebuild_tree_digest(
                    &self.workspace.join("lance").join(format!("{name}.lance")),
                )
                .is_ok_and(|actual| &actual == expected)
            })
            && proof.revalidate(proof.workspace()).is_ok()
    }
}

#[cfg(test)]
async fn stage_plan(
    workspace: &Path,
    dir: &Path,
    proof: &ValidatedLegacyRepair<'_>,
    source: &migrate::IdentityV5Source,
    operation_time: &str,
) -> Result<(
    RepairIndexPlan,
    Option<legacy_repair_rows::PreparedRepairRows>,
)> {
    let lance = workspace.join("lance");
    real_directory(&lance)?;
    // Pre-plan attempts stay intact; retries create fresh, exclusive stages.
    match std::fs::symlink_metadata(dir) {
        Ok(_) => {
            real_directory(dir)?;
            match std::fs::symlink_metadata(dir.join("plan.json")) {
                Ok(_) => return Ok((load_plan(dir, proof)?, None)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            let backup = dir.join("backup");
            match std::fs::symlink_metadata(&backup) {
                Ok(_) => {
                    real_directory(&backup)?;
                    if std::fs::read_dir(&backup)?.next().transpose()?.is_some() {
                        bail!("unpublished repair stage has a nonempty backup");
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    proof.revalidate(workspace)?;
    let original_marker = marker_bytes(workspace)?;
    let marker = migrate::read_identity_v5_marker(&lance)?;
    let original_names = if marker.is_some() {
        NAMES
    } else {
        ["artifacts", "relations", "evidence"]
    };
    // Pin the exact legacy table bytes before row attribution. The plan stores
    // these digests with the journal and source digests; publication and replay
    // recheck them before accepting the reconstructed rows.
    let mut original_table_digests = Vec::with_capacity(3);
    for name in original_names {
        original_table_digests.push(migrate::semantic_rebuild_tree_digest(
            &lance.join(format!("{name}.lance")),
        )?);
    }
    let old = old_rows(workspace, None, dir, marker.as_ref()).await?;
    let mut prepared =
        legacy_repair_rows::prepare(proof, &old, marker.as_ref(), source, operation_time).await?;
    migrate::prepare_semantic_rows_for_repair(
        workspace,
        proof,
        prepared.had_legacy_vectors,
        &mut prepared.rows,
        &mut prepared.marker,
    )
    .await?;
    proof.revalidate(workspace)?;
    if marker_bytes(workspace)? != original_marker {
        bail!("identity marker changed during repair preparation");
    }
    #[cfg(windows)]
    ensure_repair_directory(dir)?;
    #[cfg(not(windows))]
    match std::fs::create_dir(dir) {
        Ok(()) => std::fs::File::open(&lance)?.sync_all()?,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => real_directory(dir)?,
        Err(error) => return Err(error.into()),
    }
    let backup = dir.join("backup");
    #[cfg(windows)]
    ensure_repair_directory(&backup)?;
    #[cfg(not(windows))]
    match std::fs::create_dir(&backup) {
        Ok(()) => std::fs::File::open(dir)?.sync_all()?,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => real_directory(&backup)?,
        Err(error) => return Err(error.into()),
    }
    let stage_name = random_component("stage-")?;
    let staged = dir.join(&stage_name);
    #[cfg(windows)]
    ensure_repair_directory(&staged)?;
    #[cfg(not(windows))]
    std::fs::create_dir(&staged)?;
    migrate::write_prepared_identity_v5_rows(&staged, &prepared.rows).await?;
    let stage_db = connection(&staged).await?;
    migrate::verify_prepared_identity_v5_rows(&stage_db, &prepared.rows).await?;
    drop(stage_db);
    migrate::sync_rebuild_tree(&staged)?;
    proof.revalidate(workspace)?;
    for (index, name) in original_names.iter().enumerate() {
        if migrate::semantic_rebuild_tree_digest(&lance.join(format!("{name}.lance")))?
            != original_table_digests[index]
        {
            bail!("original {name} table changed during repair staging");
        }
    }
    let mut tables = Vec::with_capacity(3);
    for name in NAMES {
        let filename = format!("{name}.lance");
        let live = lance.join(&filename);
        let before_digest = match std::fs::symlink_metadata(&live) {
            Ok(_) => Some(migrate::semantic_rebuild_tree_digest(&live)?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        if marker.is_some() && before_digest.is_none() {
            bail!("published identity index is missing table '{name}'");
        }
        tables.push(TablePlan {
            name: name.to_string(),
            before_digest,
            after_digest: migrate::semantic_rebuild_tree_digest(&staged.join(filename))?,
        });
    }
    let mut plan = RepairIndexPlan {
        version: 1,
        workspace: proof.workspace().to_path_buf(),
        journal_id: proof.journal_id().to_owned(),
        journal_digest: proof.journal_digest().to_owned(),
        inventory_digest: proof.source_digest().to_owned(),
        source_digest: source.source_digest.clone(),
        operation_time: operation_time.to_owned(),
        stage_name,
        old_marker: original_marker,
        original_table_digests: original_table_digests
            .try_into()
            .map_err(|_| anyhow::anyhow!("invalid original table count"))?,
        new_marker: prepared.marker.clone(),
        tables,
        digest: String::new(),
    };
    plan.digest = plan_digest(&plan)?;
    validate_plan(&plan, proof)?;
    #[cfg(windows)]
    publish_repair_file(dir, "plan.json", &serde_json::to_vec(&plan)?)?;
    #[cfg(not(windows))]
    {
        let temporary = dir.join(random_component("plan-tmp-")?);
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        file.write_all(&serde_json::to_vec(&plan)?)?;
        file.sync_all()?;
        std::fs::File::open(&backup)?.sync_all()?;
        std::fs::File::open(dir)?.sync_all()?;
        // hard_link publishes a complete file without replacing an existing plan.
        std::fs::hard_link(&temporary, dir.join("plan.json"))?;
        std::fs::File::open(dir)?.sync_all()?;
        std::fs::remove_file(&temporary)?;
        std::fs::File::open(dir)?.sync_all()?;
        std::fs::File::open(&lance)?.sync_all()?;
    }
    Ok((plan, Some(prepared)))
}

async fn stage_plan_rooted(
    owner: &crate::constellation::publisher::RootedIndexPublisher,
    guard: &crate::workspace::lock::RootedIndexWorkspaceLock<'_>,
    proof: &identity_repair::RootedValidatedLegacyRepair<'_, '_>,
    authorized: Option<&crate::constellation::authority::AuthorizedWorkspace>,
    plan_name: &str,
    dir: &crate::constellation::source_root::WriteDir,
    source_and_time: (&migrate::IdentityV5Source, &str),
) -> Result<(
    RepairIndexPlan,
    Option<legacy_repair_rows::PreparedRepairRows>,
)> {
    use std::ffi::OsStr;
    use std::io::Write;
    let (source, operation_time) = source_and_time;
    proof.revalidate()?;
    guard.validate_legacy_repair_plan(owner, plan_name, proof.source_digest())?;
    let index = guard.index_dir()?;
    let gate = crate::constellation::source_root::deadline_gate(proof.deadline());
    if !dir
        .open_publication_read(OsStr::new("plan.json"), false, &gate)?
        .is_absent()
    {
        return Ok((load_plan_rooted(&index, dir, proof)?, None));
    }
    let backup = match dir.open_dir(OsStr::new("backup"))? {
        Some(backup) => {
            if backup.entries()?.next().transpose()?.is_some() {
                bail!("unpublished repair stage has a nonempty backup");
            }
            backup
        }
        None => {
            let backup = dir.create_dir(OsStr::new("backup"))?;
            dir.sync()?;
            backup
        }
    };
    let original_marker = rooted_marker_bytes(&index, proof.deadline())?;
    let marker = migrate::read_identity_v5_marker_rooted_gated(
        &index,
        &crate::constellation::source_root::deadline_gate(proof.deadline()),
    )?;
    let original_names = if marker.is_some() {
        NAMES
    } else {
        ["artifacts", "relations", "evidence"]
    };
    let read_index = index.as_read_dir()?;
    let mut originals = Vec::with_capacity(3);
    for name in original_names {
        let tree = read_index
            .open_dir(OsStr::new(&format!("{name}.lance")))?
            .ok_or_else(|| anyhow::anyhow!("original {name} table is missing"))?;
        originals.push(migrate::semantic_rebuild_tree_digest_rooted(
            &tree,
            proof.deadline(),
        )?);
    }
    let old = old_rows_rooted(owner, guard, proof, plan_name, dir, None, marker.as_ref()).await?;
    let mut prepared =
        legacy_repair_rows::prepare_rooted(proof, &old, marker.as_ref(), source, operation_time)
            .await?;
    migrate::prepare_semantic_rows_for_repair_rooted(
        proof,
        authorized,
        prepared.had_legacy_vectors,
        &mut prepared.rows,
        &mut prepared.marker,
    )
    .await?;
    proof.revalidate()?;
    if rooted_marker_bytes(&index, proof.deadline())? != original_marker {
        bail!("identity marker changed during repair preparation");
    }
    let stage_name = random_component("stage-")?;
    let stage = dir.create_dir(OsStr::new(&stage_name))?;
    dir.sync()?;
    let writer = owner
        .open_legacy_repair_tree_writer(
            guard,
            &stage,
            plan_name,
            &stage_name,
            proof.source_digest(),
        )
        .await?;
    migrate::write_prepared_identity_v5_rows_rooted(writer.connection(guard)?, &prepared.rows)
        .await?;
    migrate::verify_prepared_identity_v5_rows(writer.connection(guard)?, &prepared.rows).await?;
    writer.sync(guard)?;
    drop(writer);
    proof.revalidate()?;
    for (i, name) in original_names.iter().enumerate() {
        let tree = read_index
            .open_dir(OsStr::new(&format!("{name}.lance")))?
            .ok_or_else(|| anyhow::anyhow!("original {name} table disappeared"))?;
        if migrate::semantic_rebuild_tree_digest_rooted(&tree, proof.deadline())? != originals[i] {
            bail!("original {name} table changed during repair staging");
        }
    }
    let read_stage = stage.as_read_dir()?;
    let mut tables = Vec::with_capacity(3);
    for name in NAMES {
        let filename = format!("{name}.lance");
        let before = read_index
            .open_dir(OsStr::new(&filename))?
            .map(|tree| migrate::semantic_rebuild_tree_digest_rooted(&tree, proof.deadline()))
            .transpose()?;
        if marker.is_some() && before.is_none() {
            bail!("published identity index is missing table '{name}'");
        }
        let tree = read_stage
            .open_dir(OsStr::new(&filename))?
            .ok_or_else(|| anyhow::anyhow!("staged table missing"))?;
        tables.push(TablePlan {
            name: name.to_owned(),
            before_digest: before,
            after_digest: migrate::semantic_rebuild_tree_digest_rooted(&tree, proof.deadline())?,
        });
    }
    let mut plan = RepairIndexPlan {
        version: 1,
        workspace: proof.workspace().to_path_buf(),
        journal_id: proof.journal_id().to_owned(),
        journal_digest: proof.journal_digest().to_owned(),
        inventory_digest: proof.source_digest().to_owned(),
        source_digest: source.source_digest.clone(),
        operation_time: operation_time.to_owned(),
        stage_name,
        old_marker: original_marker,
        original_table_digests: originals
            .try_into()
            .map_err(|_| anyhow::anyhow!("invalid original table count"))?,
        new_marker: prepared.marker.clone(),
        tables,
        digest: String::new(),
    };
    plan.digest = plan_digest(&plan)?;
    validate_plan_binding(
        &plan,
        proof.workspace(),
        proof.journal_id(),
        proof.journal_digest(),
        proof.source_digest(),
        rooted_marker_bytes(&index, proof.deadline())?.as_deref(),
    )?;
    let temporary = random_component("plan-tmp-")?;
    let mut file = dir.create_file_new(OsStr::new(&temporary))?;
    let publish = (|| -> Result<()> {
        file.write_all(&serde_json::to_vec(&plan)?)?;
        file.sync_all()?;
        backup.sync()?;
        dir.sync()?;
        proof.revalidate()?;
        if rooted_marker_bytes(&index, proof.deadline())?.as_deref() != plan.old_marker.as_deref() {
            bail!("identity marker changed before repair plan publication");
        }
        dir.rename_to(OsStr::new(&temporary), dir, OsStr::new("plan.json"), false)?;
        dir.sync()?;
        index.sync()?;
        Ok(())
    })();
    if publish.is_err() {
        let _ = dir.remove_file(OsStr::new(&temporary));
    }
    publish?;
    Ok((plan, Some(prepared)))
}

async fn reconcile_locked_rooted(
    owner: &crate::constellation::publisher::RootedIndexPublisher,
    guard: &crate::workspace::lock::RootedIndexWorkspaceLock<'_>,
    proof: &identity_repair::RootedValidatedLegacyRepair<'_, '_>,
    authorized: Option<&crate::constellation::authority::AuthorizedWorkspace>,
    status: JournalStatus,
) -> Result<RootedVerifiedLegacyIndex> {
    use std::ffi::OsStr;
    proof.revalidate()?;
    let index = guard.index_dir()?;
    let plan_name = rooted_plan_name(&index, proof, status)?;
    guard.validate_legacy_repair_plan(owner, &plan_name, proof.source_digest())?;
    let dir = match index.open_dir(OsStr::new(&plan_name))? {
        Some(dir) => dir,
        None => {
            let dir = index.create_dir(OsStr::new(&plan_name))?;
            index.sync()?;
            dir
        }
    };
    let operation_time = repair_operation_time_rooted(&index, &dir, proof)?;
    let census = identity_repair::census_workspace_rooted(proof.root(), proof.deadline())?;
    if status == JournalStatus::RolledBackIndexPending
        && !identity_repair::collision_groups(&census).is_empty()
    {
        let diagnostic = crate::artifact::legacy_diagnostic::write_legacy_diagnostic_rooted(proof)?;
        identity_repair::finish_legacy_diagnostic_rooted(proof, &diagnostic, guard)?;
        bail!(
            "rollback restored conflicting canonical keys; diagnostic recorded and legacy index remains blocked"
        );
    }
    // Admission before staging: an incomplete or over-budget source set
    // refuses here, so no plan, stage or swap can be built from a partial
    // census. The header and plan directory above are the transaction's own
    // idempotent scaffolding, created in the same order the shipped chain
    // created them.
    let (capture, _) = migrate::capture_identity_v5_source_rooted(
        proof.root(),
        proof.workspace(),
        &mut crate::constellation::capture::CaptureBudget::until(proof.deadline()),
    )
    .await?;
    let source = migrate::identity_v5_source_from_capture_at(&capture, &operation_time)?;
    let (plan, initially_prepared) = stage_plan_rooted(
        owner,
        guard,
        proof,
        authorized,
        &plan_name,
        &dir,
        (&source, &operation_time),
    )
    .await?;
    failpoint(proof.workspace(), "after_stage")?;
    if plan.operation_time != operation_time || plan.source_digest != source.source_digest {
        bail!("repair source or operation timestamp changed since staging");
    }
    let prepared = if let Some(prepared) = initially_prepared {
        prepared
    } else {
        let old_marker: Option<migrate::IdentityV5Marker> = plan
            .old_marker
            .as_deref()
            .map(serde_json::from_slice)
            .transpose()?;
        let old = old_rows_rooted(
            owner,
            guard,
            proof,
            &plan_name,
            &dir,
            Some(&plan),
            old_marker.as_ref(),
        )
        .await?;
        legacy_repair_rows::prepare_rooted(
            proof,
            &old,
            old_marker.as_ref(),
            &source,
            &plan.operation_time,
        )
        .await?
    };
    if prepared.marker.version != plan.new_marker.version
        || prepared.marker.artifacts_table != plan.new_marker.artifacts_table
        || prepared.marker.relations_table != plan.new_marker.relations_table
        || prepared.marker.evidence_table != plan.new_marker.evidence_table
        || prepared.marker.source_digest != plan.new_marker.source_digest
        || prepared.marker.completed != plan.new_marker.completed
        || prepared.marker.document_count != source.documents.len()
    {
        bail!("reconstructed structural marker differs from durable plan");
    }
    let stage = dir
        .open_dir(OsStr::new(&plan.stage_name))?
        .ok_or_else(|| anyhow::anyhow!("repair stage disappeared"))?;
    let backup = dir
        .open_dir(OsStr::new("backup"))?
        .ok_or_else(|| anyhow::anyhow!("repair backup disappeared"))?;
    let mut replacements: [Vec<arrow_array::RecordBatch>; 3] = Default::default();
    for (i, name) in NAMES.iter().enumerate() {
        let filename = format!("{name}.lance");
        let staged = stage.as_read_dir()?.open_dir(OsStr::new(&filename))?;
        let tree = match &staged {
            Some(tree) => tree.try_clone()?,
            None => index
                .as_read_dir()?
                .open_dir(OsStr::new(&filename))?
                .ok_or_else(|| anyhow::anyhow!("repair replacement is missing"))?,
        };
        if migrate::semantic_rebuild_tree_digest_rooted(&tree, proof.deadline())?
            != plan.tables[i].after_digest
        {
            bail!("replacement {name} table changed since the durable plan");
        }
        if staged.is_some() {
            let writer = owner
                .open_legacy_repair_tree_writer(
                    guard,
                    &stage,
                    &plan_name,
                    &plan.stage_name,
                    proof.source_digest(),
                )
                .await?;
            replacements[i] = migrate::table_rows(writer.connection(guard)?, name).await?;
        } else {
            let writer = owner.open_legacy_writer(guard).await?;
            replacements[i] = migrate::table_rows(writer.connection(guard)?, name).await?;
        }
        proof.revalidate()?;
    }
    migrate::verify_semantic_rows_for_repair_rooted(
        proof,
        authorized,
        prepared.had_legacy_vectors,
        &prepared.rows,
        &replacements,
        &plan.new_marker,
    )
    .await?;
    let entries: Vec<_> = plan
        .tables
        .iter()
        .map(|table| migrate::FixedTableSwapEntry {
            name: table.name.clone(),
            before_digest: table.before_digest.clone(),
            after_digest: table.after_digest.clone(),
        })
        .collect();
    let revalidate = || -> Result<()> {
        guard.validate_legacy_repair_plan(owner, &plan_name, proof.source_digest())?;
        proof.revalidate()?;
        let current_dir = index
            .open_dir(OsStr::new(&plan_name))?
            .ok_or_else(|| anyhow::anyhow!("repair plan disappeared"))?;
        if current_dir.identity()? != dir.identity()?
            || current_dir
                .open_dir(OsStr::new(&plan.stage_name))?
                .ok_or_else(|| anyhow::anyhow!("repair stage disappeared"))?
                .identity()?
                != stage.identity()?
            || current_dir
                .open_dir(OsStr::new("backup"))?
                .ok_or_else(|| anyhow::anyhow!("repair backup disappeared"))?
                .identity()?
                != backup.identity()?
            || load_plan_rooted(&index, &current_dir, proof)?.digest != plan.digest
        {
            bail!("repair plan or directory changed during publication");
        }
        Ok(())
    };
    migrate::swap_fixed_tables_rooted(
        &index,
        &stage,
        &backup,
        &entries,
        proof.deadline(),
        revalidate,
    )?;
    failpoint(proof.workspace(), "after_swap")?;
    let writer = owner.open_legacy_writer(guard).await?;
    migrate::verify_prepared_identity_v5_rows(writer.connection(guard)?, &replacements).await?;
    drop(writer);
    proof.revalidate()?;
    if load_plan_rooted(&index, &dir, proof)?.digest != plan.digest {
        bail!("repair plan changed before marker publication");
    }
    let marker = serde_json::to_vec_pretty(&plan.new_marker)?;
    if rooted_marker_bytes(&index, proof.deadline())?.as_deref() != Some(marker.as_slice()) {
        migrate::publish_identity_v5_marker_rooted(
            guard,
            &plan.new_marker,
            &crate::constellation::source_root::deadline_gate(proof.deadline()),
        )?;
    }
    failpoint(proof.workspace(), "after_marker")?;
    verify_published_index_rooted(owner, guard, proof, &plan, &replacements).await
}

#[cfg(test)]
async fn reconcile_locked(
    workspace: &Path,
    proof: &ValidatedLegacyRepair<'_>,
    status: JournalStatus,
) -> Result<VerifiedLegacyIndex> {
    proof.revalidate(workspace)?;
    let dir = select_plan_directory(
        workspace,
        proof.journal_id(),
        proof.journal_digest(),
        proof.source_digest(),
        status,
    )?;
    let operation_time = repair_operation_time(&dir, proof)?;
    let source = migrate::read_identity_v5_source_at(workspace, &operation_time).await?;
    proof.revalidate(workspace)?;
    let report = migrate::verify_identity_v5_source(&source);
    if status == JournalStatus::RolledBackIndexPending && !report.duplicate_keys.is_empty() {
        let diagnostic = crate::artifact::legacy_diagnostic::write_legacy_diagnostic(proof).await?;
        identity_repair::finish_legacy_diagnostic(proof, workspace, &diagnostic).await?;
        bail!(
            "rollback restored conflicting canonical keys; diagnostic recorded and legacy index remains blocked"
        );
    }
    if report.is_blocked() {
        bail!("repair source contains conflicting or unmappable identities: {report:?}");
    }
    let (plan, initially_prepared) =
        stage_plan(workspace, &dir, proof, &source, &operation_time).await?;
    failpoint(workspace, "after_stage")?;
    if plan.operation_time != operation_time {
        bail!("repair staging header and index plan have different timestamps");
    }
    if source.source_digest != plan.source_digest {
        bail!("repair source changed since the index plan was staged");
    }
    let prepared = if let Some(prepared) = initially_prepared {
        prepared
    } else {
        let old_marker: Option<migrate::IdentityV5Marker> = plan
            .old_marker
            .as_deref()
            .map(serde_json::from_slice)
            .transpose()?;
        let old = old_rows(workspace, Some(&plan), &dir, old_marker.as_ref()).await?;
        legacy_repair_rows::prepare(
            proof,
            &old,
            old_marker.as_ref(),
            &source,
            &plan.operation_time,
        )
        .await?
    };
    if prepared.marker.version != plan.new_marker.version
        || prepared.marker.artifacts_table != plan.new_marker.artifacts_table
        || prepared.marker.relations_table != plan.new_marker.relations_table
        || prepared.marker.evidence_table != plan.new_marker.evidence_table
        || prepared.marker.source_digest != plan.new_marker.source_digest
        || prepared.marker.completed != plan.new_marker.completed
        || prepared.marker.document_count != source.documents.len()
    {
        bail!("reconstructed structural marker differs from durable plan");
    }
    // The semantic profile is finalized when the stage is first prepared.
    // Structural regeneration on replay must not start another embedding job.
    // On replay a table may already be live, so compare each staged-or-live
    // replacement with freshly reconstructed rows before any further swap.
    let mut replacement_rows: [Vec<arrow_array::RecordBatch>; 3] = Default::default();
    for (index, name) in NAMES.iter().enumerate() {
        let staged = dir.join(&plan.stage_name);
        let filename = format!("{name}.lance");
        let staged_table = staged.join(&filename);
        let root = match std::fs::symlink_metadata(&staged_table) {
            Ok(_) => staged,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => workspace.join("lance"),
            Err(error) => return Err(error.into()),
        };
        if migrate::semantic_rebuild_tree_digest(&root.join(&filename))?
            != plan.tables[index].after_digest
        {
            bail!("replacement {name} table changed since the durable plan");
        }
        let db = connection(&root).await?;
        replacement_rows[index] = migrate::table_rows(&db, name).await?;
    }
    migrate::verify_semantic_rows_for_repair(
        workspace,
        proof,
        prepared.had_legacy_vectors,
        &prepared.rows,
        &replacement_rows,
        &plan.new_marker,
    )?;
    validate_unchanged_plan(&dir, proof, &plan.digest)?;
    let entries: Vec<_> = plan
        .tables
        .iter()
        .map(|table| migrate::FixedTableSwapEntry {
            name: table.name.clone(),
            before_digest: table.before_digest.clone(),
            after_digest: table.after_digest.clone(),
        })
        .collect();
    migrate::complete_fixed_table_swap(
        workspace,
        &dir.join(&plan.stage_name),
        &dir.join("backup"),
        &entries,
        || validate_unchanged_plan(&dir, proof, &plan.digest),
    )?;
    failpoint(workspace, "after_swap")?;
    let live_db = connection(&workspace.join("lance")).await?;
    migrate::verify_prepared_identity_v5_rows(&live_db, &replacement_rows).await?;
    drop(live_db);
    proof.revalidate(workspace)?;
    if migrate::read_identity_v5_source_at(workspace, &operation_time)
        .await?
        .source_digest
        != plan.source_digest
    {
        bail!("repair source changed before index verification");
    }
    validate_unchanged_plan(&dir, proof, &plan.digest)?;
    let marker = serde_json::to_vec_pretty(&plan.new_marker)?;
    if marker_bytes(workspace)?.as_deref() != Some(marker.as_slice()) {
        if plan.old_marker.is_none() {
            migrate::publish_identity_v5_marker_new(&workspace.join("lance"), &plan.new_marker)?;
        } else {
            migrate::publish_identity_v5_marker(&workspace.join("lance"), &plan.new_marker)?;
        }
    }
    failpoint(workspace, "after_marker")?;
    if marker_bytes(workspace)?.as_deref() != Some(marker.as_slice()) {
        bail!("repair marker failed read-back verification");
    }
    let table_digests: [String; 3] = std::array::from_fn(|i| plan.tables[i].after_digest.clone());
    let verified = VerifiedLegacyIndex {
        workspace: proof.workspace().to_path_buf(),
        journal_id: proof.journal_id().to_owned(),
        journal_digest: proof.journal_digest().to_owned(),
        inventory_digest: proof.source_digest().to_owned(),
        marker,
        table_digests,
    };
    if !verified.matches_repair(proof) {
        bail!("published index changed after exact verification");
    }
    Ok(verified)
}

/// Resolve a grant only if this exact repair needs semantic work.
pub async fn semantic_authority_for_legacy_repair(
    capability: &crate::constellation::facade::MaintainCapability,
    journal_id: &str,
    user_config_parent: Option<&Path>,
    deadline: std::time::Instant,
) -> Result<Option<crate::constellation::authority::AuthorizedWorkspace>> {
    use crate::constellation::{
        authority::{Operation, load_grant},
        capture::{
            CaptureBudget, CaptureLimits, CaptureRequest, capture_canonical_census_at_with_budget,
        },
    };
    let root = capability.opened_root()?;
    let workspace = capability.workspace();
    let budget = deadline
        .checked_duration_since(std::time::Instant::now())
        .ok_or_else(|| anyhow::anyhow!("legacy repair deadline exceeded"))?;
    let owner =
        crate::constellation::publisher::RootedIndexPublisher::acquire(root, workspace, budget)?;
    let admission =
        crate::workspace::lock::begin_rooted_repair_index_admission(&owner, journal_id, deadline)
            .await?;
    let guard =
        crate::workspace::lock::acquire_rooted_repair_workspace_lock(&admission, deadline).await?;
    let status = crate::workspace::lock::rooted_repair_status(&admission, &guard)?;
    let proof = identity_repair::validate_legacy_repair_rooted(root, &guard, journal_id, deadline)?;
    let census = identity_repair::census_workspace_rooted(root, deadline)?;
    if status == JournalStatus::RolledBackIndexPending
        && !identity_repair::collision_groups(&census).is_empty()
    {
        return Ok(None);
    }
    let capture = capture_canonical_census_at_with_budget(
        &CaptureRequest::new(workspace),
        CaptureLimits::default(),
        &mut CaptureBudget::until(deadline),
        root,
    )
    .await?;
    let config = crate::workspace::init::decode_config(
        capture
            .config_bytes()
            .context("workspace config is missing")?,
    )?;
    let marker = migrate::read_identity_v5_marker_rooted_gated(
        &guard.index_dir()?,
        &crate::constellation::source_root::deadline_gate(deadline),
    )?;
    if config.embedding.is_none()
        && marker
            .as_ref()
            .and_then(|value| value.embeddings.as_ref())
            .is_none()
    {
        proof.revalidate()?;
        return Ok(None);
    }
    let parent =
        user_config_parent.context("semantic repair requires a user configuration directory")?;
    let authority = load_grant(
        &parent.join(crate::constellation::runtime::SEMANTIC_STATE_PARENT),
        capability.clone(),
        &capture,
        Operation::CachedMaintenance,
    )?;
    proof.revalidate()?;
    Ok(Some(authority))
}

pub async fn reconcile_legacy_repair(
    capability: &crate::constellation::facade::MaintainCapability,
    journal_id: &str,
    authorized: Option<&crate::constellation::authority::AuthorizedWorkspace>,
    deadline: std::time::Instant,
) -> Result<()> {
    let root = capability.opened_root()?;
    let workspace = capability.workspace();
    let budget = deadline
        .checked_duration_since(std::time::Instant::now())
        .ok_or_else(|| anyhow::anyhow!("legacy repair deadline exceeded"))?;
    let owner =
        crate::constellation::publisher::RootedIndexPublisher::acquire(root, workspace, budget)?;
    let admission =
        crate::workspace::lock::begin_rooted_repair_index_admission(&owner, journal_id, deadline)
            .await?;
    let guard =
        crate::workspace::lock::acquire_rooted_repair_workspace_lock(&admission, deadline).await?;
    let status = crate::workspace::lock::rooted_repair_status(&admission, &guard)?;
    let proof = identity_repair::validate_legacy_repair_rooted(root, &guard, journal_id, deadline)?;
    let verified = reconcile_locked_rooted(&owner, &guard, &proof, authorized, status).await?;
    identity_repair::finish_legacy_repair_rooted(&proof, &verified, &guard)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn rooted_marker_bytes_recovers_the_documented_two_name_publication() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().canonicalize().unwrap().join(".forgeplan");
        std::fs::create_dir_all(workspace.join("lance")).unwrap();
        let root = crate::constellation::source_root::OpenedSourceRoot::open_registered(
            &workspace,
            &mut crate::constellation::capture::CaptureBudget::default(),
        )
        .unwrap();
        let index = root
            .write_dir()
            .unwrap()
            .open_dir(std::ffi::OsStr::new("lance"))
            .unwrap()
            .unwrap();
        let payload = b"marker payload";
        let path = workspace
            .join("lance")
            .join(migrate::IDENTITY_V5_MARKER_FILE);
        std::fs::write(&path, payload).unwrap();
        let sibling = workspace.join("lance").join(format!(
            "{}.{}.tmp",
            migrate::IDENTITY_V5_MARKER_FILE,
            "ab".repeat(16)
        ));
        std::fs::hard_link(&path, &sibling).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        // Valid shipped named remnant recovery: both names keep their bytes.
        let recovered = rooted_marker_bytes(&index, deadline).unwrap();
        assert_eq!(recovered.as_deref(), Some(payload.as_slice()));
        assert_eq!(std::fs::read(&path).unwrap(), payload);
        assert_eq!(std::fs::read(&sibling).unwrap(), payload);
        // Refused state: a foreign second link is not admitted and no input
        // is changed.
        std::fs::remove_file(&path).unwrap();
        std::fs::remove_file(&sibling).unwrap();
        std::fs::write(&path, payload).unwrap();
        std::fs::hard_link(&path, workspace.join("lance/foreign")).unwrap();
        assert!(rooted_marker_bytes(&index, deadline).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), payload);
        assert_eq!(
            std::fs::read(workspace.join("lance/foreign")).unwrap(),
            payload
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rooted_repair_resumes_real_old_writer_publication_remnants() {
        use std::os::unix::fs::MetadataExt;

        for replace_marker in [true, false] {
            let root = tempfile::tempdir().unwrap();
            let workspace = migrate::populated_identity_v4_workspace_for_test(root.path())
                .await
                .unwrap()
                .canonicalize()
                .unwrap();
            std::fs::write(workspace.join("config.yaml"), "{}\n").unwrap();
            let lance = workspace.join("lance");
            if replace_marker {
                let lock = crate::workspace::lock::acquire_workspace_lock(&workspace)
                    .await
                    .unwrap();
                migrate::run_identity_v5_migration(&workspace, &lock)
                    .await
                    .unwrap();
            }
            let original_names = if replace_marker {
                NAMES
            } else {
                ["artifacts", "relations", "evidence"]
            };
            let table_digests = |root: &Path| {
                original_names.map(|name| {
                    migrate::semantic_rebuild_tree_digest(&root.join(format!("{name}.lance")))
                        .unwrap()
                })
            };
            let originals = table_digests(&lance);
            for (name, title) in [("PRD-002-a.md", "New A"), ("PRD-002-b.md", "New B")] {
                std::fs::write(
                    workspace.join("prds").join(name),
                    format!("---\nid: PRD-002\nkind: prd\nstatus: draft\ntitle: {title}\n---\n\n{title} body.\n"),
                )
                .unwrap();
            }
            let census = identity_repair::census_workspace(&workspace).unwrap();
            let repair = identity_repair::build_repair_plan(&workspace, &census, &[]).unwrap();
            let applied = identity_repair::apply_repair_plan(&workspace, &repair).unwrap();
            let id = &applied.transaction_id;
            let status = JournalStatus::CanonicalCommittedIndexPending;
            let point = if replace_marker {
                "after_stage"
            } else {
                "after_marker"
            };
            {
                let lock =
                    crate::workspace::lock::acquire_legacy_repair_workspace_lock(&workspace, id)
                        .await
                        .unwrap();
                let proof = identity_repair::validate_legacy_repair(&workspace, &lock, id).unwrap();
                fail_repair_once(&workspace, point);
                let error = reconcile_locked(&workspace, &proof, status)
                    .await
                    .err()
                    .unwrap();
                assert!(error.to_string().contains(point), "{error:#}");
            }

            // Reconstruct the link-before-unlink cuts on files emitted by
            // the parked writer, without synthesizing a header, plan or marker.
            let dir = current_plan_directory(&workspace, id).unwrap();
            let plan: RepairIndexPlan =
                serde_json::from_slice(&std::fs::read(dir.join("plan.json")).unwrap()).unwrap();
            let remnants = [("header.json", "header-tmp-"), ("plan.json", "plan-tmp-")].map(
                |(name, prefix)| {
                    let file = dir.join(name);
                    let link = dir.join(random_component(prefix).unwrap());
                    std::fs::hard_link(&file, &link).unwrap();
                    let bytes = std::fs::read(&file).unwrap();
                    let inode = std::fs::metadata(&file).unwrap().ino();
                    (file, link, bytes, inode)
                },
            );
            let marker = migrate::identity_v5_marker_path(&lance);
            let marker_bytes = std::fs::read(&marker).unwrap();
            let marker_inode = std::fs::metadata(&marker).unwrap().ino();
            let marker_link = lance.join(format!(
                "{}.{}.tmp",
                migrate::IDENTITY_V5_MARKER_FILE,
                "ab".repeat(16)
            ));
            let backup = dir.join("backup");
            if replace_marker {
                let foreign = lance.join("foreign-marker-link");
                std::fs::hard_link(&marker, &foreign).unwrap();
                let stage = dir.join(&plan.stage_name);
                let staged = migrate::semantic_rebuild_tree_digest(&stage).unwrap();
                let backed_up = migrate::semantic_rebuild_tree_digest(&backup).unwrap();
                assert!(
                    crate::db::store::test_reconcile_legacy_repair(&workspace, id)
                        .await
                        .is_err()
                );
                assert_eq!(
                    migrate::semantic_rebuild_tree_digest(&stage).unwrap(),
                    staged
                );
                assert_eq!(
                    migrate::semantic_rebuild_tree_digest(&backup).unwrap(),
                    backed_up
                );
                assert_eq!(table_digests(&lance), originals);
                assert_eq!(std::fs::read(&marker).unwrap(), marker_bytes);
                assert_eq!(std::fs::metadata(&marker).unwrap().ino(), marker_inode);
                assert_eq!(std::fs::metadata(&foreign).unwrap().ino(), marker_inode);
                std::fs::rename(&foreign, &marker_link).unwrap();

                fail_repair_once(&workspace, "after_marker");
                let error = crate::db::store::test_reconcile_legacy_repair(&workspace, id)
                    .await
                    .unwrap_err();
                assert!(error.to_string().contains("after_marker"), "{error:#}");
            } else {
                std::fs::hard_link(&marker, &marker_link).unwrap();
            }
            assert_eq!(
                identity_repair::inspect_repair_journal(&workspace, id)
                    .unwrap()
                    .status,
                status
            );

            crate::db::store::test_reconcile_legacy_repair(&workspace, id)
                .await
                .unwrap();
            assert_eq!(
                identity_repair::inspect_repair_journal(&workspace, id)
                    .unwrap()
                    .status,
                JournalStatus::CanonicalCommitted
            );
            for (file, link, bytes, inode) in remnants {
                assert_eq!(std::fs::read(&file).unwrap(), bytes);
                assert_eq!(std::fs::read(&link).unwrap(), bytes);
                assert_eq!(std::fs::metadata(&file).unwrap().ino(), inode);
                let metadata = std::fs::metadata(&link).unwrap();
                assert_eq!(metadata.ino(), inode);
                assert_eq!(metadata.nlink(), 2);
            }
            assert_eq!(std::fs::read(&marker_link).unwrap(), marker_bytes);
            let metadata = std::fs::metadata(&marker_link).unwrap();
            assert_eq!(metadata.ino(), marker_inode);
            assert_eq!(metadata.nlink(), if replace_marker { 1 } else { 2 });
            assert_eq!(
                std::fs::read(&marker).unwrap(),
                serde_json::to_vec_pretty(&plan.new_marker).unwrap()
            );
            assert_eq!(
                table_digests(if replace_marker { &backup } else { &lance }),
                originals
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_repair_manifest_reader_rejects_directories() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("manifest.json");
        std::fs::write(&file, b"manifest").unwrap();
        assert_eq!(read_regular(&file).unwrap(), b"manifest");
        assert!(read_regular(root.path()).is_err());
    }

    #[tokio::test]
    async fn missing_repair_journal_fails_without_creating_an_index() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join(".forgeplan");
        std::fs::create_dir(&workspace).unwrap();
        assert!(
            crate::db::store::test_reconcile_legacy_repair(&workspace, "missing")
                .await
                .is_err()
        );
        assert!(!workspace.join("lance").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn markerless_v4_stage_then_rollback_preserves_stage_and_blocks_ordinary_access() {
        let root = tempfile::tempdir().unwrap();
        let workspace = migrate::populated_identity_v4_workspace_for_test(root.path())
            .await
            .unwrap()
            .canonicalize()
            .unwrap();
        std::fs::write(workspace.join("config.yaml"), "{}\n").unwrap();
        for (name, title) in [
            ("PRD-002-a.md", "Unindexed A"),
            ("PRD-002-b.md", "Unindexed B"),
        ] {
            std::fs::write(workspace.join("prds").join(name), format!("---\nid: PRD-002\nkind: prd\nstatus: draft\ntitle: {title}\n---\n\n{title} body.\n")).unwrap();
        }
        let census = identity_repair::census_workspace(&workspace).unwrap();
        let plan = identity_repair::build_repair_plan(&workspace, &census, &[]).unwrap();
        let applied = identity_repair::apply_repair_plan(&workspace, &plan).unwrap();
        let id = &applied.transaction_id;
        assert!(
            !workspace
                .join("lance")
                .join(migrate::IDENTITY_V5_MARKER_FILE)
                .exists()
        );
        let evidence = workspace.join("lance/evidence.lance");
        let parked = workspace.join("lance/evidence.parked");
        std::fs::rename(&evidence, &parked).unwrap();
        assert!(
            crate::db::store::test_reconcile_legacy_repair(&workspace, id)
                .await
                .is_err()
        );
        std::fs::rename(&parked, &evidence).unwrap();
        assert!(
            crate::db::store::test_reconcile_legacy_repair(&workspace, "wrong-transaction")
                .await
                .is_err()
        );
        assert!(
            crate::workspace::lock::acquire_workspace_read_lock(&workspace)
                .await
                .is_err()
        );
        assert!(
            crate::workspace::lock::acquire_workspace_lock(&workspace)
                .await
                .is_err()
        );
        fail_repair_once(&workspace, "after_stage");
        assert!(
            crate::db::store::test_reconcile_legacy_repair(&workspace, id)
                .await
                .is_err()
        );
        let forward = current_plan_directory(&workspace, id).unwrap();
        let saved_plan = std::fs::read(forward.join("plan.json")).unwrap();
        let stage = repair_stage_path_for_test(&workspace, id).unwrap();
        let saved_stage = migrate::semantic_rebuild_tree_digest(&stage).unwrap();
        identity_repair::rollback_repair(&workspace, id).unwrap();
        let rollback = current_plan_directory(&workspace, id).unwrap();
        assert_ne!(forward, rollback);
        let error = crate::db::store::test_reconcile_legacy_repair(&workspace, id)
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("diagnostic recorded"));
        let journal = identity_repair::inspect_repair_journal(&workspace, id).unwrap();
        assert_eq!(journal.status, JournalStatus::RolledBackIndexBlocked);
        assert!(journal.legacy_diagnostic.is_some());
        assert_eq!(
            std::fs::read(forward.join("plan.json")).unwrap(),
            saved_plan
        );
        assert_eq!(
            migrate::semantic_rebuild_tree_digest(&stage).unwrap(),
            saved_stage
        );
        assert!(
            crate::workspace::lock::acquire_workspace_read_lock(&workspace)
                .await
                .is_err()
        );
        assert!(
            crate::workspace::lock::acquire_workspace_lock(&workspace)
                .await
                .is_err()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn linked_successor_rebuilds_index_from_exact_predecessor_postimages() {
        use crate::db::store;

        let root = tempfile::tempdir().unwrap();
        let workspace = migrate::populated_identity_v4_workspace_for_test(root.path())
            .await
            .unwrap()
            .canonicalize()
            .unwrap();
        std::fs::write(workspace.join("config.yaml"), "{}\n").unwrap();

        let sources = [
            (
                "prds/PRD-002-a.md",
                "Unindexed A",
                "Eli Rum",
                "A source body.\n",
            ),
            (
                "prds/PRD-002-b.md",
                "Unindexed B",
                "Eli Rum",
                "B source body.\n",
            ),
        ];
        let original_bytes: Vec<_> = sources
            .iter()
            .map(|(path, title, author, body)| {
                let content = format!(
                    "---\nid: PRD-002\nkind: prd\nstatus: draft\ntitle: {title}\nauthor: {author}\n---\n{body}"
                );
                let path = workspace.join(path);
                std::fs::write(&path, &content).unwrap();
                std::fs::read(path).unwrap()
            })
            .collect();

        let first_census = identity_repair::census_workspace(&workspace).unwrap();
        let first_plan =
            identity_repair::build_repair_plan(&workspace, &first_census, &[]).unwrap();
        let first_keys: std::collections::BTreeMap<_, _> = first_plan
            .sources
            .iter()
            .map(|source| (source.relative_path.clone(), source.new_key.clone()))
            .collect();
        let first = identity_repair::apply_repair_plan(&workspace, &first_plan).unwrap();
        crate::db::store::test_reconcile_legacy_repair(&workspace, &first.transaction_id)
            .await
            .unwrap();

        identity_repair::rollback_repair(&workspace, &first.transaction_id).unwrap();
        for ((path, _, _, _), expected) in sources.iter().zip(&original_bytes) {
            assert_eq!(std::fs::read(workspace.join(path)).unwrap(), *expected);
        }
        let blocked =
            crate::db::store::test_reconcile_legacy_repair(&workspace, &first.transaction_id)
                .await
                .unwrap_err();
        assert!(format!("{blocked:#}").contains("diagnostic recorded"));
        assert_eq!(
            identity_repair::inspect_repair_journal(&workspace, &first.transaction_id)
                .unwrap()
                .status,
            JournalStatus::RolledBackIndexBlocked
        );

        let successor_census = identity_repair::census_workspace(&workspace).unwrap();
        let successor_plan =
            identity_repair::build_repair_plan(&workspace, &successor_census, &[]).unwrap();
        for source in &successor_plan.sources {
            assert_ne!(first_keys.get(&source.relative_path), Some(&source.new_key));
        }
        let successor = identity_repair::apply_repair_plan_after_blocked(
            &workspace,
            &successor_plan,
            &first.transaction_id,
        )
        .await
        .unwrap();

        crate::db::store::test_reconcile_legacy_repair(&workspace, &successor.transaction_id)
            .await
            .unwrap();
        assert_eq!(
            identity_repair::inspect_repair_journal(&workspace, &successor.transaction_id)
                .unwrap()
                .status,
            JournalStatus::CanonicalCommitted
        );
        let db = connection(&workspace.join("lance")).await.unwrap();
        let indexed = migrate::table_rows(&db, NAMES[0]).await.unwrap();
        assert_eq!(indexed.len(), successor_census.documents.len());
        for source in &successor_plan.sources {
            let row = indexed
                .iter()
                .find(|row| {
                    store::record_string(row, "canonical_key", 0).as_deref()
                        == Some(source.new_key.as_str())
                })
                .unwrap();
            let text = std::fs::read_to_string(workspace.join(&source.relative_path)).unwrap();
            assert_eq!(
                store::record_large_string(row, "body", 0).as_deref(),
                Some(text.as_str())
            );
            assert_eq!(
                store::record_string(row, "author", 0).as_deref(),
                Some("Eli Rum")
            );
        }
    }

    #[test]
    fn journal_id_is_never_used_as_a_path_component() {
        let workspace = Path::new("/workspace");
        let path = plan_directory(workspace, "../../foreign/plan");
        assert_eq!(path.parent(), Some(workspace.join("lance").as_path()));
        assert!(
            path.file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("legacy-repair-")
        );
        assert!(!path.to_string_lossy().contains("foreign"));
    }

    #[test]
    fn revision_selection_keeps_legacy_staging_and_separates_rollback() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path();
        std::fs::create_dir(workspace.join("lance")).unwrap();
        let old = plan_directory(workspace, "repair-1");
        std::fs::create_dir(&old).unwrap();
        std::fs::write(old.join("backup"), b"original index").unwrap();
        let forward = select_plan_directory(
            workspace,
            "repair-1",
            "forward",
            "source-a",
            JournalStatus::CanonicalCommittedIndexPending,
        )
        .unwrap();
        let rollback = select_plan_directory(
            workspace,
            "repair-1",
            "rollback",
            "source-b",
            JournalStatus::RolledBackIndexPending,
        )
        .unwrap();
        assert_eq!(forward, old);
        assert_ne!(forward, rollback);
        assert_eq!(
            rollback,
            select_plan_directory(
                workspace,
                "repair-1",
                "rollback",
                "source-b",
                JournalStatus::RolledBackIndexPending
            )
            .unwrap()
        );
        assert_ne!(
            rollback,
            select_plan_directory(
                workspace,
                "repair-1",
                "rollback-revised",
                "source-b",
                JournalStatus::RolledBackIndexPending
            )
            .unwrap()
        );
        assert_eq!(
            std::fs::read(old.join("backup")).unwrap(),
            b"original index"
        );
    }

    #[cfg(unix)]
    #[test]
    fn partial_fixed_table_swap_resumes_without_losing_preimages() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path();
        let lance = workspace.join("lance");
        let staged = workspace.join("staged");
        let backup = workspace.join("backup");
        for path in [&lance, &staged, &backup] {
            std::fs::create_dir(path).unwrap();
        }
        let mut entries = Vec::new();
        for name in NAMES {
            let filename = format!("{name}.lance");
            let before = lance.join(&filename);
            let after = staged.join(&filename);
            std::fs::create_dir(&before).unwrap();
            std::fs::create_dir(&after).unwrap();
            std::fs::write(before.join("row"), format!("before-{name}")).unwrap();
            std::fs::write(after.join("row"), format!("after-{name}")).unwrap();
            entries.push(migrate::FixedTableSwapEntry {
                name: name.to_owned(),
                before_digest: Some(migrate::semantic_rebuild_tree_digest(&before).unwrap()),
                after_digest: migrate::semantic_rebuild_tree_digest(&after).unwrap(),
            });
        }
        let calls = std::cell::Cell::new(0);
        let error =
            migrate::complete_fixed_table_swap(workspace, &staged, &backup, &entries, || {
                calls.set(calls.get() + 1);
                if calls.get() == 4 {
                    bail!("injected interruption");
                }
                Ok(())
            })
            .unwrap_err();
        assert!(error.to_string().contains("injected interruption"));
        migrate::complete_fixed_table_swap(workspace, &staged, &backup, &entries, || Ok(()))
            .unwrap();
        for name in NAMES {
            let filename = format!("{name}.lance");
            assert_eq!(
                std::fs::read_to_string(lance.join(&filename).join("row")).unwrap(),
                format!("after-{name}")
            );
            assert_eq!(
                std::fs::read_to_string(backup.join(&filename).join("row")).unwrap(),
                format!("before-{name}")
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn transaction_manifest_symlink_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("outside");
        std::fs::write(&outside, b"untouched").unwrap();
        let link = tmp.path().join("plan.json");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        assert!(read_regular(&link).is_err());
        assert_eq!(std::fs::read(&outside).unwrap(), b"untouched");
    }
}

#[cfg(all(test, feature = "semantic-search"))]
#[path = "legacy_repair_tests.rs"]
mod legacy_repair_tests;
