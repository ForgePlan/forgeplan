//! Stage 3 — snapshots pinned to Git object ids.
//!
//! A snapshot freezes each source at a full Git OID and records the
//! lockfile evidence: the commit, the `.forgeplan` tree oid, and a
//! git-independent bytes digest over every artifact file. Reads then go
//! through `git show`/`git ls-tree` — pinned *object* reads. No checkout,
//! no stash, no fetch: the working tree may move however it likes, the
//! snapshot still answers the same bytes.
//!
//! A source that is not a git checkout cannot be pinned this way. It lands
//! in `skipped` with the reason — never silently read live under a
//! "snapshot" banner.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::federation::{
    FederatedHit, FederatedSearchOutcome, SearchDiagnostics, SearchSourceDiagnostics,
    SourceChannel, SourceFailure, SourceRef, source_id_for,
};
use super::{ConstellationError, sha256_hex};
use crate::artifact::canonical_key::{
    ArtifactCandidate, ResolveError, resolve_artifact, resolve_borrowed,
};

/// `formatVersion` of the snapshot lockfile.
pub const SNAPSHOT_FORMAT_VERSION: u32 = 1;

/// One source frozen at a commit.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotSourceEntry {
    /// Canonical `.forgeplan` path at capture time.
    pub source_path: String,
    pub checkout_root: String,
    pub git_oid: String,
    pub tree_oid: String,
    pub bytes_digest: String,
    pub files: usize,
    /// Versioned physical identity from the opened `.forgeplan` descriptor.
    /// Older lockfiles lack this binding and are refused on read.
    #[serde(default)]
    pub root_binding: Option<String>,
    /// Participation role frozen at capture. `None` is a legacy lockfile;
    /// strict search conservatively treats that source as required.
    #[serde(default)]
    pub role: Option<super::registry::SourceRole>,
}

/// A source that could not be pinned.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkippedSource {
    pub path: String,
    pub reason: String,
    /// Participation role frozen at capture; `None` denotes a legacy lockfile.
    #[serde(default)]
    pub role: Option<super::registry::SourceRole>,
}

/// The lockfile record `constellation snapshot` writes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConstellationSnapshot {
    pub version: u32,
    pub snapshot_id: String,
    pub taken_at: String,
    /// The constellation this snapshot was taken of, if any.
    pub constellation: Option<String>,
    pub sources: Vec<SnapshotSourceEntry>,
    #[serde(default)]
    pub skipped: Vec<SkippedSource>,
}

/// Where snapshots live: `~/.forgeplan/snapshots/<id>.yaml`.
pub fn snapshots_dir(home: &Path) -> PathBuf {
    home.join(".forgeplan").join("snapshots")
}

pub fn snapshot_path(home: &Path, snapshot_id: &str) -> PathBuf {
    snapshots_dir(home).join(format!("{snapshot_id}.yaml"))
}

/// Serialize and sync a sibling temporary file before atomically replacing the
/// destination. Readers see the old or new complete lockfile, never the staged
/// bytes. On Unix the parent directory is synced after replacement; failure
/// at that point means publication occurred but durability is uncertain.
/// Windows does not claim a parent-directory durability barrier.
pub fn write_snapshot(
    path: &Path,
    snapshot: &ConstellationSnapshot,
) -> Result<(), ConstellationError> {
    write_snapshot_using(path, snapshot, |file, bytes| {
        std::io::Write::write_all(file, bytes)
    })
}

fn write_snapshot_using(
    path: &Path,
    snapshot: &ConstellationSnapshot,
    write: impl FnOnce(&mut std::fs::File, &[u8]) -> std::io::Result<()>,
) -> Result<(), ConstellationError> {
    // On Windows this performs GetFullPathNameW normalization on the whole
    // ordinary path, without opening the leaf; verbatim paths remain literal.
    #[cfg(windows)]
    let absolute_path = std::path::absolute(path).map_err(|e| ConstellationError::Io {
        detail: format!("cannot resolve snapshot path {}: {e}", path.display()),
    })?;
    #[cfg(windows)]
    let path = absolute_path.as_path();
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        if matches!(path.as_os_str().encode_wide().last(), Some(47 | 92)) {
            return Err(ConstellationError::Io {
                detail: format!("snapshot destination {} names a directory", path.display()),
            });
        }
    }
    let parent = path.parent().ok_or_else(|| ConstellationError::Io {
        detail: format!("{} has no parent directory", path.display()),
    })?;
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    // Keep the separator: an intermediate directory ending in a space must
    // not become a separately normalized terminal path component.
    #[cfg(windows)]
    let directory_spelling = {
        let mut directory = parent.to_path_buf();
        directory.push("");
        directory
    };
    #[cfg(windows)]
    let parent = directory_spelling.as_path();
    std::fs::create_dir_all(parent).map_err(|e| ConstellationError::Io {
        detail: format!("cannot create {}: {e}", parent.display()),
    })?;
    // tempfile's Windows persistence uses Win32 paths directly, unlike
    // std::fs, so pass it the extended-length form of the existing parent.
    #[cfg(windows)]
    let normalized_parent = std::fs::canonicalize(parent).map_err(|e| ConstellationError::Io {
        detail: format!(
            "cannot resolve snapshot directory {}: {e}",
            parent.display()
        ),
    })?;
    #[cfg(windows)]
    let destination =
        normalized_parent.join(path.file_name().ok_or_else(|| ConstellationError::Io {
            detail: format!("{} has no filename", path.display()),
        })?);
    #[cfg(windows)]
    let parent = normalized_parent.as_path();
    #[cfg(windows)]
    let destination = destination.as_path();
    #[cfg(not(windows))]
    let destination = path;
    let body = serde_yaml::to_string(snapshot).map_err(|e| ConstellationError::Io {
        detail: format!("cannot serialize the snapshot: {e}"),
    })?;
    let mut temporary =
        tempfile::NamedTempFile::new_in(parent).map_err(|e| ConstellationError::Io {
            detail: format!("cannot stage snapshot in {}: {e}", parent.display()),
        })?;
    write(temporary.as_file_mut(), body.as_bytes()).map_err(|e| ConstellationError::Io {
        detail: format!("cannot write staged snapshot for {}: {e}", path.display()),
    })?;
    temporary
        .as_file()
        .sync_all()
        .map_err(|e| ConstellationError::Io {
            detail: format!("cannot sync staged snapshot for {}: {e}", path.display()),
        })?;
    temporary
        .persist(destination)
        .map_err(|e| ConstellationError::Io {
            detail: format!("cannot replace snapshot {}: {}", path.display(), e.error),
        })?;
    #[cfg(unix)]
    std::fs::File::open(parent)
        .and_then(|dir| dir.sync_all())
        .map_err(|e| ConstellationError::Io {
            detail: format!(
                "snapshot {} was published but parent directory sync failed; durability is uncertain: {e}",
                path.display()
            ),
        })?;
    Ok(())
}

pub fn load_snapshot(path: &Path) -> Result<ConstellationSnapshot, ConstellationError> {
    let bytes = std::fs::read(path).map_err(|e| ConstellationError::Io {
        detail: format!("cannot read snapshot {}: {e}", path.display()),
    })?;
    serde_yaml::from_slice(&bytes).map_err(|e| ConstellationError::Io {
        detail: format!("{} is not a valid snapshot lockfile: {e}", path.display()),
    })
}

// -- Git object reads -----------------------------------------------------------

/// Owns a Git child until it has exited or has been killed and reaped.
/// The watchdog uses the operation's absolute deadline, not a per-child timer.
struct BoundedGitChild {
    child: Arc<std::sync::Mutex<std::process::Child>>,
    stdout: Option<std::process::ChildStdout>,
    stop: Option<std::sync::mpsc::Sender<()>>,
    watchdog: Option<std::thread::JoinHandle<()>>,
    reaped: bool,
}

impl BoundedGitChild {
    fn spawn(
        root: &super::source_root::OpenedSourceRoot,
        budget: &super::capture::SnapshotSourceBudget<'_>,
        args: &[&str],
    ) -> Result<Self, ConstellationError> {
        budget.check_read_admission()?;
        let deadline = budget.deadline()?;
        let mut command = Command::new("git");
        command
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env_remove("GIT_CONFIG")
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env(
                "GIT_CONFIG_GLOBAL",
                if cfg!(windows) { "NUL" } else { "/dev/null" },
            )
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GIT_CONFIG_SYSTEM")
            .env_remove("GIT_NAMESPACE")
            .env_remove("GIT_REPLACE_REF_BASE")
            .env_remove("GIT_CEILING_DIRECTORIES")
            .env_remove("GIT_DISCOVERY_ACROSS_FILESYSTEM")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_COMMON_DIR")
            .env_remove("GIT_OBJECT_DIRECTORY")
            .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
            .env_remove("GIT_INDEX_FILE");
        for (name, _) in std::env::vars_os() {
            if name.to_str().is_some_and(|name| {
                name.starts_with("GIT_CONFIG_KEY_") || name.starts_with("GIT_CONFIG_VALUE_")
            }) {
                command.env_remove(name);
            }
        }
        root.configure_git_cwd(&mut command)?;
        budget.check_read_admission()?;
        let mut child = command.spawn().map_err(|error| ConstellationError::Io {
            detail: format!("cannot spawn Git: {error}"),
        })?;
        let stdout = child.stdout.take().expect("Git stdout was piped");
        let child = Arc::new(std::sync::Mutex::new(child));
        let watched = Arc::clone(&child);
        let (stop, receiver) = std::sync::mpsc::channel();
        let watchdog = match std::thread::Builder::new()
            .name("snapshot-git-deadline".into())
            .spawn(move || {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if matches!(
                    receiver.recv_timeout(remaining),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                ) && let Ok(mut child) = watched.lock()
                {
                    let _ = child.kill();
                }
            }) {
            Ok(watchdog) => watchdog,
            Err(error) => {
                if let Ok(mut child) = child.lock() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                return Err(ConstellationError::Io {
                    detail: format!("cannot start Git watchdog: {error}"),
                });
            }
        };
        let process = Self {
            child,
            stdout: Some(stdout),
            stop: Some(stop),
            watchdog: Some(watchdog),
            reaped: false,
        };
        budget.check_read_admission()?;
        Ok(process)
    }

    fn finish(
        mut self,
        budget: &super::capture::SnapshotSourceBudget<'_>,
    ) -> Result<(), ConstellationError> {
        drop(self.stdout.take());
        loop {
            budget.check_read_admission()?;
            let status = self
                .child
                .lock()
                .map_err(|_| ConstellationError::Io {
                    detail: "Git child lock poisoned".into(),
                })?
                .try_wait()
                .map_err(|error| ConstellationError::Io {
                    detail: format!("cannot wait for Git: {error}"),
                })?;
            if let Some(status) = status {
                self.reaped = true;
                budget.check_read_admission()?;
                return if status.success() {
                    Ok(())
                } else {
                    Err(ConstellationError::RevisionUnavailable {
                        detail: format!("pinned Git command failed: {status}"),
                    })
                };
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
}

impl Drop for BoundedGitChild {
    fn drop(&mut self) {
        drop(self.stdout.take());
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(watchdog) = self.watchdog.take() {
            let _ = watchdog.join();
        }
        if !self.reaped
            && let Ok(mut child) = self.child.lock()
        {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn bounded_git_auxiliary(
    root: &super::source_root::OpenedSourceRoot,
    budget: &mut super::capture::SnapshotSourceBudget<'_>,
    args: &[&str],
    max_bytes: usize,
) -> Result<Vec<u8>, ConstellationError> {
    use std::io::Read;
    budget.check_read_admission()?;
    let mut process = BoundedGitChild::spawn(root, budget, args)?;
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let allowed = budget
            .auxiliary_read_allowance(chunk.len())?
            .min(max_bytes.saturating_sub(bytes.len()).saturating_add(1));
        let count = process
            .stdout
            .as_mut()
            .expect("stdout is open")
            .read(&mut chunk[..allowed])
            .map_err(|error| ConstellationError::Io {
                detail: format!("cannot read Git output: {error}"),
            })?;
        budget.charge_auxiliary_io(count)?;
        if count == 0 {
            break;
        }
        if count > max_bytes.saturating_sub(bytes.len()) {
            return Err(ConstellationError::SourceUnavailable {
                detail: "Git metadata output limit exceeded".into(),
            });
        }
        bytes.extend_from_slice(&chunk[..count]);
    }
    process.finish(budget)?;
    Ok(bytes)
}

fn bounded_git_blob(
    root: &super::source_root::OpenedSourceRoot,
    budget: &mut super::capture::SnapshotSourceBudget<'_>,
    oid: &str,
    rel: &str,
    is_config: bool,
) -> Result<super::capture::CapturedBytes, ConstellationError> {
    budget.check_read_admission()?;
    let object = format!("{oid}:.forgeplan/{rel}");
    let mut process = BoundedGitChild::spawn(root, budget, &["show", &object])?;
    let bytes = budget.read_blob(process.stdout.as_mut().expect("stdout is open"), is_config)?;
    process.finish(budget)?;
    Ok(bytes)
}

fn git_text(
    root: &super::source_root::OpenedSourceRoot,
    budget: &mut super::capture::SnapshotSourceBudget<'_>,
    args: &[&str],
) -> Result<String, ConstellationError> {
    let bytes = bounded_git_auxiliary(root, budget, args, 64 * 1024)?;
    let text =
        String::from_utf8(bytes).map_err(|error| ConstellationError::RevisionUnavailable {
            detail: format!("Git returned invalid UTF-8: {error}"),
        })?;
    Ok(text.strip_suffix('\n').unwrap_or(&text).to_string())
}

fn is_full_oid(oid: &str) -> bool {
    matches!(oid.len(), 40 | 64) && oid.bytes().all(|b| b.is_ascii_hexdigit())
}

fn require_oid(oid: &str) -> Result<(), ConstellationError> {
    if !is_full_oid(oid) {
        return Err(ConstellationError::RevisionUnavailable {
            detail: "snapshot requires a full Git object id".into(),
        });
    }
    Ok(())
}

fn validate_checkout(
    root: &super::source_root::OpenedSourceRoot,
    budget: &mut super::capture::SnapshotSourceBudget<'_>,
    source: &Path,
) -> Result<PathBuf, ConstellationError> {
    let checkout = source
        .parent()
        .ok_or_else(|| ConstellationError::SourceUnavailable {
            detail: format!("{} has no checkout parent", source.display()),
        })?;
    if source.file_name() != Some(std::ffi::OsStr::new(".forgeplan")) {
        return Err(ConstellationError::SourceUnavailable {
            detail: format!("{} is not a checkout-root .forgeplan", source.display()),
        });
    }
    let top = git_text(root, budget, &["rev-parse", "--show-toplevel"])?;
    let actual =
        Path::new(&top)
            .canonicalize()
            .map_err(|error| ConstellationError::SourceUnavailable {
                detail: format!("cannot resolve Git checkout {top}: {error}"),
            })?;
    if actual != checkout {
        return Err(ConstellationError::SourceUnavailable {
            detail: format!("Git checkout {top} does not own {}", source.display()),
        });
    }
    Ok(checkout.to_path_buf())
}

pub(crate) fn open_snapshot_source(
    entry: &SnapshotSourceEntry,
    operation: &mut super::capture::CaptureBudget,
) -> Result<super::source_root::OpenedSourceRoot, ConstellationError> {
    require_oid(&entry.git_oid)?;
    require_oid(&entry.tree_oid)?;
    let source = Path::new(&entry.source_path);
    if source.parent() != Some(Path::new(&entry.checkout_root)) {
        return Err(ConstellationError::RevisionUnavailable {
            detail: "snapshot source and checkout do not match".into(),
        });
    }
    let root = super::source_root::OpenedSourceRoot::open_registered(source, operation)?;
    let expected =
        entry
            .root_binding
            .as_deref()
            .ok_or_else(|| ConstellationError::RevisionUnavailable {
                detail: "snapshot source has no physical-root binding".into(),
            })?;
    let actual =
        root.persistent_identity()
            .map_err(|error| ConstellationError::RevisionUnavailable {
                detail: format!("cannot identify snapshot source root: {error}"),
            })?;
    if actual != expected {
        return Err(ConstellationError::RevisionUnavailable {
            detail: "snapshot source root changed".into(),
        });
    }
    let mut budget = operation.snapshot_source();
    validate_checkout(&root, &mut budget, source)?;
    let actual_tree = git_text(
        &root,
        &mut budget,
        &[
            "rev-parse",
            "--verify",
            &format!("{}:.forgeplan", entry.git_oid),
        ],
    )?;
    if actual_tree != entry.tree_oid {
        return Err(ConstellationError::RevisionUnavailable {
            detail: "snapshot tree id no longer matches its pinned commit".into(),
        });
    }
    budget.finish()?;
    Ok(root)
}

/// Artifact files under `.forgeplan` at `oid`, as `git ls-tree` reports
/// them (`adrs/X.md`, `specs/Y.md`, ... under the `.forgeplan/` prefix).
pub(crate) fn list_files_at(
    root: &super::source_root::OpenedSourceRoot,
    budget: &mut super::capture::SnapshotSourceBudget<'_>,
    oid: &str,
) -> Result<Vec<String>, ConstellationError> {
    budget.check_read_admission()?;
    let raw = bounded_git_auxiliary(
        root,
        budget,
        &[
            "ls-tree",
            "-r",
            "-z",
            "--name-only",
            oid,
            "--",
            ".forgeplan/",
        ],
        16 * 1024 * 1024,
    )?;
    if !raw.is_empty() && raw.last() != Some(&0) {
        return Err(ConstellationError::RevisionUnavailable {
            detail: "Git returned a truncated tree listing".into(),
        });
    }
    let mut files = Vec::new();
    let mut has_config = false;
    for bytes in raw.split(|b| *b == 0).filter(|entry| !entry.is_empty()) {
        budget.check_read_admission()?;
        let Some(rel_bytes) = bytes.strip_prefix(b".forgeplan/") else {
            continue;
        };
        if rel_bytes.starts_with(b"config.yaml/") {
            return Err(ConstellationError::SourceUnavailable {
                detail: "pinned config.yaml is a directory".into(),
            });
        }
        if rel_bytes == b"config.yaml" {
            has_config = true;
            continue;
        }
        let dir = rel_bytes
            .split(|byte| *byte == b'/')
            .next()
            .unwrap_or_default();
        if crate::workspace::ARTIFACT_DIRS
            .iter()
            .any(|name| name.as_bytes() == dir)
            && rel_bytes.ends_with(b".md")
        {
            let rel = std::str::from_utf8(rel_bytes).map_err(|error| {
                ConstellationError::SourceUnavailable {
                    detail: format!("Git artifact path is not UTF-8: {error}"),
                }
            })?;
            if files.len() == 2048 {
                return Err(ConstellationError::SourceUnavailable {
                    detail: "snapshot source candidate limit exceeded".into(),
                });
            }
            files.push(rel.to_string());
        }
    }
    if has_config {
        let _config = bounded_git_blob(root, budget, oid, "config.yaml", true)?;
    }
    files.sort();
    Ok(files)
}

pub(crate) fn read_file_at(
    root: &super::source_root::OpenedSourceRoot,
    budget: &mut super::capture::SnapshotSourceBudget<'_>,
    oid: &str,
    rel: &str,
) -> Result<super::capture::CapturedBytes, ConstellationError> {
    bounded_git_blob(root, budget, oid, rel, false)
}

pub(crate) struct SnapshotDigest {
    hash: sha2::Sha256,
    count: usize,
}

impl SnapshotDigest {
    pub(crate) fn new() -> Self {
        use sha2::Digest;
        let mut hash = sha2::Sha256::new();
        hash.update(super::SOURCE_SET_DOMAIN.as_bytes());
        Self { hash, count: 0 }
    }

    pub(crate) fn observe(&mut self, rel: &str, bytes: &[u8]) {
        use sha2::Digest;
        self.hash.update(rel.len().to_le_bytes());
        self.hash.update(rel.as_bytes());
        self.hash.update(sha256_hex(bytes).as_bytes());
        self.count += 1;
    }

    fn finish(self) -> (String, usize) {
        use sha2::Digest;
        let digest = self.hash.finalize();
        let mut encoded = String::with_capacity(64);
        for byte in digest {
            use std::fmt::Write as _;
            write!(encoded, "{byte:02x}").expect("writing to a String cannot fail");
        }
        (encoded, self.count)
    }

    pub(crate) fn verify(self, entry: &SnapshotSourceEntry) -> Result<(), ConstellationError> {
        let (digest, count) = self.finish();
        if digest != entry.bytes_digest || count != entry.files {
            return Err(ConstellationError::RevisionUnavailable {
                detail: format!(
                    "snapshot bytes no longer match the recorded source digest for {}",
                    entry.source_path
                ),
            });
        }
        Ok(())
    }
}

// -- Capture ---------------------------------------------------------------------

/// Pin every source at its current HEAD and record the lockfile evidence.
///
/// Sources that are not git checkouts land in `skipped`. A source that is
/// a checkout but has no commits yet also skips — there is no OID to pin.
pub fn capture_snapshot(
    specs: &[super::federation::SourceSpec],
    constellation: Option<&str>,
) -> Result<ConstellationSnapshot, ConstellationError> {
    let mut budget = super::capture::CaptureBudget::default();
    capture_snapshot_with_origin(SnapshotSources::AdHoc(specs), constellation, &mut budget)
}

/// Pin the already-opened roots selected from a registry.
pub fn capture_registered_snapshot(
    sources: &super::federation::RegisteredSources,
    constellation: Option<&str>,
    budget: &mut super::capture::CaptureBudget,
) -> Result<ConstellationSnapshot, ConstellationError> {
    capture_snapshot_with_origin(SnapshotSources::Registered(sources), constellation, budget)
}

enum SnapshotSources<'a> {
    AdHoc(&'a [super::federation::SourceSpec]),
    Registered(&'a super::federation::RegisteredSources),
}

fn capture_snapshot_with_origin(
    inputs: SnapshotSources<'_>,
    constellation: Option<&str>,
    budget: &mut super::capture::CaptureBudget,
) -> Result<ConstellationSnapshot, ConstellationError> {
    let mut sources = Vec::new();
    let mut skipped = Vec::new();
    let count = match &inputs {
        SnapshotSources::AdHoc(specs) => specs.len(),
        SnapshotSources::Registered(sources) => sources.bindings.len(),
    };
    for index in 0..count {
        let (spec, opened) = match &inputs {
            SnapshotSources::AdHoc(specs) => {
                let spec = &specs[index];
                (
                    spec,
                    super::federation::open_ad_hoc_source_root(spec, budget),
                )
            }
            SnapshotSources::Registered(sources) => {
                let binding = &sources.bindings[index];
                (
                    &binding.spec,
                    binding
                        .root
                        .clone()
                        .map(|root| (binding.spec.path.clone(), root)),
                )
            }
        };
        let (canonical, root) = match opened {
            Ok(opened) => opened,
            Err(error) => {
                skipped.push(SkippedSource {
                    path: spec.path.display().to_string(),
                    reason: error.reason,
                    role: Some(spec.role),
                });
                continue;
            }
        };
        match pin_source(&canonical, &root, budget) {
            Ok(mut entry) => {
                entry.role = Some(spec.role);
                sources.push(entry);
            }
            Err(e) => skipped.push(SkippedSource {
                path: spec.path.display().to_string(),
                reason: format!("{e}"),
                role: Some(spec.role),
            }),
        }
    }
    let taken_at = chrono::Utc::now().to_rfc3339();
    // Snapshot identity also binds participation roles and skipped membership:
    // those determine whether a strict read may claim complete coverage.
    let mut buf = Vec::new();
    buf.extend_from_slice(super::SNAPSHOT_DOMAIN.as_bytes());
    for entry in &sources {
        buf.extend_from_slice(entry.checkout_root.as_bytes());
        buf.extend_from_slice(entry.git_oid.as_bytes());
        buf.extend_from_slice(entry.bytes_digest.as_bytes());
        buf.push(match entry.role {
            Some(super::registry::SourceRole::Required) => 1,
            Some(super::registry::SourceRole::Optional) => 2,
            None => 0,
        });
        buf.push(0);
    }
    for source in &skipped {
        buf.extend_from_slice(source.path.as_bytes());
        buf.push(match source.role {
            Some(super::registry::SourceRole::Required) => 1,
            Some(super::registry::SourceRole::Optional) => 2,
            None => 0,
        });
        buf.push(0);
    }
    let stamp = taken_at.replace([':', '-'], "").replace('.', "");
    let snapshot_id = format!("snap-{}-{}", &stamp[..19], &sha256_hex(&buf)[..16]);
    Ok(ConstellationSnapshot {
        version: SNAPSHOT_FORMAT_VERSION,
        snapshot_id,
        taken_at,
        constellation: constellation.map(str::to_string),
        sources,
        skipped,
    })
}

fn pin_source(
    canonical: &Path,
    root: &super::source_root::OpenedSourceRoot,
    operation: &mut super::capture::CaptureBudget,
) -> Result<SnapshotSourceEntry, ConstellationError> {
    let root_binding =
        root.persistent_identity()
            .map_err(|error| ConstellationError::SourceUnavailable {
                detail: format!("cannot identify snapshot source root: {error}"),
            })?;
    let mut budget = operation.snapshot_source();
    let checkout = validate_checkout(root, &mut budget, canonical)?;
    let oid = git_text(
        root,
        &mut budget,
        &["rev-parse", "--verify", "HEAD^{commit}"],
    )?;
    require_oid(&oid)?;
    let tree_oid = git_text(
        root,
        &mut budget,
        &["rev-parse", "--verify", &format!("{oid}:.forgeplan")],
    )?;
    require_oid(&tree_oid)?;
    let names = list_files_at(root, &mut budget, &oid)?;
    let mut digest = SnapshotDigest::new();
    for rel in &names {
        let bytes = read_file_at(root, &mut budget, &oid, rel)?;
        digest.observe(rel, &bytes);
    }
    let (bytes_digest, file_count) = digest.finish();
    budget.finish()?;
    Ok(SnapshotSourceEntry {
        source_path: canonical.display().to_string(),
        checkout_root: checkout.display().to_string(),
        git_oid: oid,
        tree_oid,
        bytes_digest,
        files: file_count,
        root_binding: Some(root_binding),
        role: None,
    })
}

// -- Pinned reads -----------------------------------------------------------------

/// Provenance is a property of the pin, not of successfully reading its objects.
fn pinned_source_id(entry: &SnapshotSourceEntry) -> String {
    format!(
        "src:{}",
        &sha256_hex(format!("{}@{}", entry.checkout_root, entry.git_oid).as_bytes())[..16]
    )
}

fn pinned_version(entry: &SnapshotSourceEntry) -> String {
    // The version key IS the pin: full commit + tree + bytes digest.
    format!(
        "{}:{}:{}",
        entry.git_oid, entry.tree_oid, entry.bytes_digest
    )
}

fn known_pinned_version(entry: &SnapshotSourceEntry) -> Option<String> {
    // A loaded lockfile may fail before Git and the digest can be checked.
    // Never publish arbitrary lockfile text as version provenance.
    (is_full_oid(&entry.git_oid)
        && is_full_oid(&entry.tree_oid)
        && entry.bytes_digest.len() == 64
        && entry.bytes_digest.bytes().all(|b| b.is_ascii_hexdigit()))
    .then(|| pinned_version(entry))
}

fn source_ref_for(entry: &SnapshotSourceEntry) -> SourceRef {
    SourceRef {
        source_id: pinned_source_id(entry),
        path: entry.source_path.clone(),
        channel: SourceChannel::PinnedGit,
        version_key: pinned_version(entry),
        source_set_digest: None,
    }
}

/// Search a snapshot — the same envelope as [`federated_search`], every hit
/// pinned at its source's commit.
///
/// A source whose checkout or objects are gone is a failure, never a
/// silent live-read: `git show` either returns the pinned bytes or errors,
/// and that is the whole guarantee stage 3 exists for.
pub fn snapshot_search(
    snapshot: &ConstellationSnapshot,
    query: &str,
    limit: usize,
    mode: super::federation::QueryMode,
) -> Result<FederatedSearchOutcome, ConstellationError> {
    if limit == 0 {
        return Err(ConstellationError::Io {
            detail: "a snapshot search with limit 0 cannot return anything".to_string(),
        });
    }
    let needle = query.to_lowercase();
    let mut sources = Vec::new();
    let mut failures: Vec<SourceFailure> = snapshot
        .skipped
        .iter()
        .map(|s| SourceFailure {
            path: s.path.clone(),
            reason: format!("source was not pinned: {}", s.reason),
        })
        .collect();
    let mut hits = Vec::new();
    let mut observed = Vec::new();
    let mut unavailable = Vec::new();
    let candidate_limit = limit.saturating_add(1);
    let mut budget = super::capture::CaptureBudget::default();
    for entry in &snapshot.sources {
        let remaining = candidate_limit.saturating_sub(hits.len());
        match search_one_source(entry, &needle, remaining, &mut budget) {
            Ok((source_hits, source_diagnostics, incomplete)) => {
                let source = source_ref_for(entry);
                observed.push(source_diagnostics);
                sources.push(source.clone());
                if incomplete {
                    failures.push(SourceFailure {
                        path: entry.source_path.clone(),
                        reason: "one or more pinned artifacts have unreadable lexical content"
                            .into(),
                    });
                }
                hits.extend(source_hits.into_iter().map(|h| FederatedHit {
                    source: source.clone(),
                    ..h
                }));
            }
            Err(e) => {
                unavailable.push(entry);
                failures.push(SourceFailure {
                    path: entry.source_path.clone(),
                    reason: format!("{e}"),
                });
            }
        }
    }
    let fatal = failures.iter().find(|failure| {
        let role = snapshot
            .sources
            .iter()
            .find(|entry| entry.source_path == failure.path)
            .and_then(|entry| entry.role)
            .or_else(|| {
                snapshot
                    .skipped
                    .iter()
                    .find(|skipped| skipped.path == failure.path)
                    .and_then(|skipped| skipped.role)
            });
        mode == super::federation::QueryMode::Strict
            && role != Some(super::registry::SourceRole::Optional)
    });
    if let Some(failure) = fatal {
        return Err(ConstellationError::SourceUnavailable {
            detail: format!(
                "required snapshot source {} is unavailable: {}",
                failure.path, failure.reason
            ),
        });
    }
    let truncated = hits.len() > limit;
    hits.truncate(limit);
    observed.extend(
        snapshot
            .skipped
            .iter()
            .map(|source| SearchSourceDiagnostics::skipped(source_id_for(Path::new(&source.path)))),
    );
    observed.extend(unavailable.into_iter().map(|entry| {
        SearchSourceDiagnostics::unavailable(pinned_source_id(entry), known_pinned_version(entry))
    }));
    Ok(FederatedSearchOutcome {
        partial: !failures.is_empty(),
        sources,
        failures,
        hits,
        diagnostics: SearchDiagnostics {
            version: 1,
            sources: observed,
        },
        truncated,
    })
}

fn search_one_source(
    entry: &SnapshotSourceEntry,
    needle: &str,
    remaining: usize,
    operation: &mut super::capture::CaptureBudget,
) -> Result<
    (
        Vec<FederatedHit>,
        super::federation::SearchSourceDiagnostics,
        bool,
    ),
    ConstellationError,
> {
    let root = open_snapshot_source(entry, operation)?;
    let mut budget = operation.snapshot_source();
    let names = list_files_at(&root, &mut budget, &entry.git_oid)?;
    let mut hits = Vec::new();
    let mut digest = SnapshotDigest::new();
    let mut groups =
        std::collections::BTreeMap::<String, Vec<super::federation::CollisionClaimant>>::new();
    let mut diagnostics = Vec::new();
    let mut incomplete = false;
    for rel in names {
        let bytes = read_file_at(&root, &mut budget, &entry.git_oid, &rel)?;
        digest.observe(&rel, &bytes);
        let relative_path = super::federation::checked_relative_path(&rel)?;
        let parsed = match super::capture::parse_read_captured_artifact(&rel, bytes) {
            Ok(parsed) => parsed,
            Err(_) => {
                incomplete = true;
                diagnostics.push(super::federation::SearchDiagnostic::IncompleteContent {
                    relative_path: Some(relative_path),
                    detail: "content unavailable".into(),
                });
                continue;
            }
        };
        let (canonical_key, display_id, title, kind, status, body, warnings, invalid_links) =
            match parsed {
                super::capture::CanonicalReadArtifact::Complete(a) => (
                    a.canonical_key,
                    a.display_id,
                    a.title,
                    a.kind,
                    a.status,
                    a.body,
                    a.diagnostics,
                    None,
                ),
                super::capture::CanonicalReadArtifact::InvalidLinks(a) => (
                    a.canonical_key,
                    a.display_id,
                    a.title,
                    a.kind,
                    a.status,
                    a.body,
                    a.diagnostics,
                    Some(a.link_diagnostic),
                ),
            };
        let mut unreadable = false;
        for diagnostic in warnings.into_iter().chain(invalid_links) {
            if diagnostic.code == super::DiagnosticCode::InvalidLinks {
                diagnostics.push(super::federation::SearchDiagnostic::InvalidLinks {
                    relative_path: relative_path.clone(),
                    detail: "invalid links".into(),
                });
            } else {
                unreadable = true;
                diagnostics.push(super::federation::SearchDiagnostic::IncompleteContent {
                    relative_path: Some(relative_path.clone()),
                    detail: "content unavailable".into(),
                });
            }
        }
        if unreadable {
            incomplete = true;
            continue;
        }
        groups.entry(canonical_key.clone()).or_default().push(
            super::federation::CollisionClaimant {
                relative_path: relative_path.clone(),
                display_id: display_id.clone(),
            },
        );
        if (canonical_key.to_lowercase().contains(needle)
            || display_id.to_lowercase().contains(needle)
            || title.to_lowercase().contains(needle)
            || body.to_lowercase().contains(needle))
            && hits.len() < remaining
        {
            hits.push(FederatedHit {
                source: source_ref_for(entry),
                canonical_key,
                relative_path,
                conflicting: false,
                display_id: Some(display_id),
                title,
                kind: Some(kind),
                status: Some(status),
                semantic_state: None,
            });
        }
    }
    digest.verify(entry)?;
    if !incomplete {
        budget.finish()?;
    }
    let source = source_ref_for(entry);
    let mut conflict_keys = std::collections::BTreeSet::new();
    for (key, claimants) in groups.into_iter().filter(|(_, claims)| claims.len() > 1) {
        conflict_keys.insert(key.clone());
        let stable_source = super::federation::source_id_for(Path::new(&entry.source_path));
        diagnostics.push(super::federation::collision_diagnostic(
            &stable_source,
            key,
            claimants,
        ));
    }
    for hit in &mut hits {
        hit.conflicting = conflict_keys.contains(&hit.canonical_key);
    }
    Ok((
        hits,
        super::federation::SearchSourceDiagnostics {
            source_id: source.source_id,
            version: Some(source.version_key),
            coverage: if incomplete {
                super::federation::SearchCoverage::Partial
            } else {
                super::federation::SearchCoverage::Complete
            },
            observed_group_count: conflict_keys.len(),
            details_complete: !incomplete,
            diagnostics,
        },
        incomplete,
    ))
}

/// The `KEY@qualifier` narrowing rule for a pinned entry — the same two
/// readings `federation::specs_matching` applies to live sources: a
/// fragment of the entry's stored path, or an exact/prefix match of its
/// `src:` id (which here hashes `checkout_root@git_oid`, so a qualifier
/// minted against a live `src:` id never collides with a pinned one).
pub(super) fn entry_matches_qualifier(entry: &SnapshotSourceEntry, qualifier: &str) -> bool {
    let source_id = source_ref_for(entry).source_id;
    entry.source_path.contains(qualifier)
        || source_id == qualifier
        || source_id.starts_with(qualifier)
}

/// Fetch one artifact at the pinned revision — `(relative_path, bytes)`.
///
/// Qualifiers narrow the source set before any pinned bytes are read.
/// Missing qualifiers are errors rather than a silent widening.
/// The complete selected source is parsed before using the shared resolver.
/// Parse failures and identity conflicts remain typed errors.
/// The complete pinned artifact set for every selected source is parsed before
/// resolution. This keeps ambiguity, duplicate canonical keys, numeric
/// normalization and incomplete-capture handling identical to the other
/// identity-aware read paths.
pub fn snapshot_get(
    snapshot: &ConstellationSnapshot,
    key_or_id: &str,
    qualifier: Option<&str>,
) -> Result<Vec<(SourceRef, String, super::capture::CapturedBytes)>, ConstellationError> {
    if let Err(error) = resolve_artifact(key_or_id, &[]) {
        return Err(ConstellationError::Resolve(error));
    }
    let unavailable: Vec<_> = snapshot
        .skipped
        .iter()
        .filter(|source| qualifier.is_none_or(|q| source.path.contains(q)))
        .map(|source| format!("{}: {}", source.path, source.reason))
        .collect();
    if !unavailable.is_empty() {
        return Err(ConstellationError::SourceUnavailable {
            detail: format!(
                "snapshot read is incomplete; sources were not pinned: {}",
                unavailable.join("; ")
            ),
        });
    }
    if let Some(q) = qualifier
        && !snapshot
            .sources
            .iter()
            .any(|entry| entry_matches_qualifier(entry, q))
    {
        return Err(ConstellationError::SourceUnavailable {
            detail: "qualifier matches no source pinned in this snapshot".into(),
        });
    }

    let mut found = Vec::new();
    let mut found_candidates = Vec::new();
    let mut resolve_errors = Vec::new();
    let mut operation = super::capture::CaptureBudget::default();
    for entry in &snapshot.sources {
        if qualifier.is_some_and(|q| !entry_matches_qualifier(entry, q)) {
            continue;
        }

        let root = open_snapshot_source(entry, &mut operation)?;
        let mut budget = operation.snapshot_source();
        let names = list_files_at(&root, &mut budget, &entry.git_oid)?;
        let source = source_ref_for(entry);
        let mut documents = Vec::with_capacity(names.len());
        let mut bytes_by_path = Vec::with_capacity(names.len());
        let mut digest = SnapshotDigest::new();
        for relative_path in names {
            let bytes = read_file_at(&root, &mut budget, &entry.git_oid, &relative_path)?;
            digest.observe(&relative_path, &bytes);
            let parsed =
                super::capture::parse_read_captured_artifact(&relative_path, bytes.clone())
                    .map_err(|error| {
                        ConstellationError::Resolve(ResolveError::IncompleteCapture {
                            message: format!(
                                "pinned source {} ({}) could not parse {}: {error}",
                                entry.source_path, source.source_id, relative_path
                            ),
                        })
                    })?;
            let (canonical_key, display_id, title, diagnostics) = match parsed {
                super::capture::CanonicalReadArtifact::Complete(a) => {
                    (a.canonical_key, a.display_id, a.title, a.diagnostics)
                }
                super::capture::CanonicalReadArtifact::InvalidLinks(a) => {
                    (a.canonical_key, a.display_id, a.title, a.diagnostics)
                }
            };
            if diagnostics
                .iter()
                .any(|d| d.code != super::DiagnosticCode::InvalidLinks)
            {
                return Err(ConstellationError::Resolve(
                    ResolveError::IncompleteCapture {
                        message: format!(
                            "pinned source {} ({}) has unreadable artifact content for {}: {:?}",
                            entry.source_path, source.source_id, relative_path, diagnostics
                        ),
                    },
                ));
            }
            documents.push(ArtifactCandidate {
                canonical_key,
                display_id,
                title,
                relative_path: relative_path.clone().into(),
            });
            bytes_by_path.push((relative_path, bytes));
        }
        digest.verify(entry)?;
        budget.finish()?;

        let resolved = match resolve_borrowed(key_or_id, documents.iter(), false) {
            Ok(resolved) => resolved,
            Err(error) => {
                resolve_errors.push(super::federation::qualify_resolve_candidates(
                    error,
                    &source.source_id,
                ));
                continue;
            }
        };
        if let Some(resolved) = resolved {
            let relative_path = resolved.relative_path.to_string_lossy();
            let index = bytes_by_path
                .iter()
                .position(|(path, _)| path.as_str() == relative_path.as_ref());
            if let Some(index) = index {
                found_candidates.push(documents.swap_remove(index));
                let (path, bytes) = bytes_by_path.swap_remove(index);
                found.push((source, path, bytes));
            }
        }
    }
    if let Some(error) = super::federation::merge_get_resolve_errors(
        resolve_errors,
        found_candidates
            .into_iter()
            .zip(&found)
            .map(|(mut candidate, (source, _, _))| {
                candidate.relative_path =
                    PathBuf::from(&source.source_id).join(candidate.relative_path);
                candidate
            }),
    ) {
        return Err(ConstellationError::Resolve(error));
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::ARTIFACT_DIRS;
    use tempfile::TempDir;

    fn writer_fixture(id: &str) -> ConstellationSnapshot {
        ConstellationSnapshot {
            version: SNAPSHOT_FORMAT_VERSION,
            snapshot_id: id.to_string(),
            taken_at: "2026-01-01T00:00:00Z".to_string(),
            constellation: Some("crew".to_string()),
            sources: vec![SnapshotSourceEntry {
                source_path: "/checkout/.forgeplan".to_string(),
                checkout_root: "/checkout".to_string(),
                git_oid: "a".repeat(40),
                tree_oid: "b".repeat(40),
                bytes_digest: "c".repeat(64),
                files: 1,
                root_binding: Some("v1:test-root".into()),
                role: Some(super::super::registry::SourceRole::Required),
            }],
            skipped: Vec::new(),
        }
    }

    #[test]
    fn snapshot_writer_creates_and_replaces_complete_lockfiles() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("snapshots/test.yaml");
        write_snapshot(&path, &writer_fixture("first")).unwrap();
        assert_eq!(load_snapshot(&path).unwrap().snapshot_id, "first");
        write_snapshot(&path, &writer_fixture("second")).unwrap();
        let loaded = load_snapshot(&path).unwrap();
        assert_eq!(loaded.snapshot_id, "second");
        assert_eq!(loaded.sources[0].source_path, "/checkout/.forgeplan");
        assert_eq!(loaded.sources[0].git_oid, "a".repeat(40));
        assert_eq!(loaded.sources[0].tree_oid, "b".repeat(40));
        assert_eq!(loaded.sources[0].bytes_digest, "c".repeat(64));
    }

    #[test]
    fn snapshot_writer_accepts_a_bare_relative_filename() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(
            tmp.path().join(".snapshot-writer-fixture"),
            b"private fixture",
        )
        .unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .current_dir(tmp.path())
            .env("FORGEPLAN_SNAPSHOT_WRITER_TEST_DIR", tmp.path())
            .args([
                "--ignored",
                "--exact",
                "constellation::snapshot::tests::snapshot_writer_bare_filename_child",
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "child failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "bare-filename child did not run exactly one test: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert_eq!(
            load_snapshot(&tmp.path().join("snapshot.yaml"))
                .unwrap()
                .snapshot_id,
            "second"
        );
    }

    #[test]
    fn snapshot_writer_child_without_fixture_marker_does_not_write() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("snapshot.yaml");
        std::fs::write(&path, b"unrelated file").unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .current_dir(tmp.path())
            .env_remove("FORGEPLAN_SNAPSHOT_WRITER_TEST_DIR")
            .args([
                "--ignored",
                "--exact",
                "constellation::snapshot::tests::snapshot_writer_bare_filename_child",
            ])
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        assert_eq!(std::fs::read(path).unwrap(), b"unrelated file");
    }

    // Run in a child with its own cwd, not in the parallel test process.
    #[test]
    #[ignore]
    fn snapshot_writer_bare_filename_child() {
        let Some(expected) = std::env::var_os("FORGEPLAN_SNAPSHOT_WRITER_TEST_DIR") else {
            return;
        };
        let expected = PathBuf::from(expected);
        let Ok(expected) = expected.canonicalize() else {
            return;
        };
        let Ok(actual) = std::env::current_dir().and_then(std::fs::canonicalize) else {
            return;
        };
        if actual != expected
            || std::fs::read(actual.join(".snapshot-writer-fixture"))
                .ok()
                .as_deref()
                != Some(b"private fixture".as_slice())
        {
            return;
        }
        let path = Path::new("snapshot.yaml");
        write_snapshot(path, &writer_fixture("first")).unwrap();
        assert_eq!(load_snapshot(path).unwrap().snapshot_id, "first");
        write_snapshot(path, &writer_fixture("second")).unwrap();
        assert_eq!(load_snapshot(path).unwrap().snapshot_id, "second");
    }

    #[cfg(windows)]
    #[test]
    fn snapshot_writer_accepts_a_long_non_verbatim_windows_path() {
        use std::os::windows::ffi::OsStrExt;

        let tmp = TempDir::new().unwrap();
        let mut parent = tmp.path().to_path_buf();
        for n in 0..8 {
            parent.push(format!("{n}-{}", "long-directory".repeat(3)));
        }
        std::fs::create_dir_all(&parent).unwrap();
        let path = parent.join("snapshot.yaml");
        assert!(path.as_os_str().encode_wide().count() > 260);
        assert!(!path.to_string_lossy().starts_with(r"\\?\"));
        write_snapshot(&path, &writer_fixture("first")).unwrap();
        assert_eq!(load_snapshot(&path).unwrap().snapshot_id, "first");
        write_snapshot(&path, &writer_fixture("second")).unwrap();
        assert_eq!(load_snapshot(&path).unwrap().snapshot_id, "second");
    }

    #[cfg(windows)]
    #[test]
    fn snapshot_writer_respects_normal_and_verbatim_leaf_spelling() {
        let tmp = TempDir::new().unwrap();
        for name in ["ordinary-dot.yaml.", "ordinary-space.yaml "] {
            let path = tmp.path().join(name);
            write_snapshot(&path, &writer_fixture("first")).unwrap();
            assert_eq!(load_snapshot(&path).unwrap().snapshot_id, "first");
            write_snapshot(&path, &writer_fixture("second")).unwrap();
            assert_eq!(load_snapshot(&path).unwrap().snapshot_id, "second");
        }
        let verbatim_parent = tmp.path().canonicalize().unwrap();
        for name in ["literal-dot.yaml.", "literal-space.yaml "] {
            let path = verbatim_parent.join(name);
            write_snapshot(&path, &writer_fixture("first")).unwrap();
            assert_eq!(load_snapshot(&path).unwrap().snapshot_id, "first");
            write_snapshot(&path, &writer_fixture("second")).unwrap();
            assert_eq!(load_snapshot(&path).unwrap().snapshot_id, "second");
        }
    }

    #[cfg(windows)]
    #[test]
    fn snapshot_writer_preserves_intermediate_directory_space() {
        let tmp = TempDir::new().unwrap();
        let ordinary_parent = tmp.path().join("slot");
        let spaced_parent = tmp.path().canonicalize().unwrap().join("slot ");
        std::fs::create_dir(&ordinary_parent).unwrap();
        std::fs::create_dir(&spaced_parent).unwrap();
        let wrong = ordinary_parent.join("snapshot.yaml");
        write_snapshot(&wrong, &writer_fixture("untouched")).unwrap();
        let wrong_before = std::fs::read(&wrong).unwrap();

        let requested = tmp.path().join("slot ").join("snapshot.yaml");
        write_snapshot(&requested, &writer_fixture("first")).unwrap();
        assert_eq!(load_snapshot(&requested).unwrap().snapshot_id, "first");
        write_snapshot(&requested, &writer_fixture("second")).unwrap();
        assert_eq!(load_snapshot(&requested).unwrap().snapshot_id, "second");
        assert_eq!(std::fs::read(&wrong).unwrap(), wrong_before);
    }

    #[cfg(windows)]
    #[test]
    fn snapshot_writer_refuses_directory_spelling_of_existing_file() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("snapshot.yaml");
        write_snapshot(&path, &writer_fixture("old")).unwrap();
        let before = std::fs::read(&path).unwrap();
        for file in [
            path.clone(),
            tmp.path().canonicalize().unwrap().join("snapshot.yaml"),
        ] {
            let mut spelling = file.into_os_string();
            spelling.push("\\");
            assert!(write_snapshot(Path::new(&spelling), &writer_fixture("new")).is_err());
            assert_eq!(std::fs::read(&path).unwrap(), before);
            assert_eq!(load_snapshot(&path).unwrap().snapshot_id, "old");
        }
    }

    #[test]
    fn snapshot_writer_partial_write_failure_preserves_old_or_absent_destination() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("snapshot.yaml");
        let fail = |file: &mut std::fs::File, bytes: &[u8]| {
            std::io::Write::write_all(file, &bytes[..bytes.len() / 2])?;
            Err(std::io::Error::other("injected partial write"))
        };
        assert!(write_snapshot_using(&path, &writer_fixture("new"), fail).is_err());
        assert!(!path.exists());
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);

        write_snapshot(&path, &writer_fixture("old")).unwrap();
        let old = std::fs::read(&path).unwrap();
        assert!(write_snapshot_using(&path, &writer_fixture("new"), fail).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), old);
        assert_eq!(load_snapshot(&path).unwrap().snapshot_id, "old");
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 1);
    }

    #[test]
    fn snapshot_reader_sees_old_bytes_until_staged_replacement_is_published() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("snapshot.yaml");
        write_snapshot(&path, &writer_fixture("old")).unwrap();
        let old = std::fs::read(&path).unwrap();
        let (staged_tx, staged_rx) = std::sync::mpsc::sync_channel(0);
        let (resume_tx, resume_rx) = std::sync::mpsc::sync_channel(0);
        std::thread::scope(|scope| {
            let worker_path = &path;
            let worker = scope.spawn(move || {
                write_snapshot_using(worker_path, &writer_fixture("new"), |file, bytes| {
                    std::io::Write::write_all(file, bytes)?;
                    staged_tx.send(()).unwrap();
                    resume_rx.recv().unwrap();
                    Ok(())
                })
            });
            staged_rx.recv().unwrap();
            let during = std::fs::read(&path);
            let during_id = load_snapshot(&path).map(|snapshot| snapshot.snapshot_id);
            resume_tx.send(()).unwrap();
            worker.join().unwrap().unwrap();
            assert_eq!(during.unwrap(), old);
            assert_eq!(during_id.unwrap(), "old");
        });
        assert_eq!(load_snapshot(&path).unwrap().snapshot_id, "new");
    }

    #[cfg(unix)]
    #[test]
    fn snapshot_writer_replaces_symlink_without_modifying_its_target() {
        let tmp = TempDir::new().unwrap();
        let foreign = tmp.path().join("foreign.yaml");
        let path = tmp.path().join("snapshot.yaml");
        std::fs::write(&foreign, b"foreign data").unwrap();
        std::os::unix::fs::symlink(&foreign, &path).unwrap();
        write_snapshot(&path, &writer_fixture("new")).unwrap();
        assert_eq!(std::fs::read(&foreign).unwrap(), b"foreign data");
        assert_eq!(load_snapshot(&path).unwrap().snapshot_id, "new");
    }

    fn git_in(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// A git repo whose `.forgeplan` carries the given artifact files.
    fn repo_with(files: &[(&str, &str)]) -> TempDir {
        let tmp = TempDir::new().unwrap();
        let fp = tmp.path().join(".forgeplan");
        for dir in ARTIFACT_DIRS {
            std::fs::create_dir_all(fp.join(dir)).unwrap();
        }
        for (rel, body) in files {
            std::fs::write(fp.join(rel), body).unwrap();
        }
        git_in(tmp.path(), &["init", "-q"]);
        git_in(tmp.path(), &["config", "user.email", "t@t"]);
        git_in(tmp.path(), &["config", "user.name", "t"]);
        git_in(tmp.path(), &["add", "-A"]);
        git_in(tmp.path(), &["commit", "-qm", "init"]);
        tmp
    }

    fn artifact(id: &str, body: &str) -> String {
        format!("---\nid: {id}\nkind: adr\nstatus: active\ntitle: T\n---\n\n{body}\n")
    }

    #[test]
    fn a_snapshot_reads_pinned_bytes_after_the_tree_moves() {
        let repo = repo_with(&[("adrs/ADR-001-a.md", &artifact("ADR-001", "alpha bytes"))]);
        let fp = repo.path().join(".forgeplan");
        let snapshot = capture_snapshot(
            &[super::super::federation::SourceSpec::new(&fp)],
            Some("demo"),
        )
        .unwrap();
        assert_eq!(snapshot.sources.len(), 1);
        assert_eq!(
            snapshot.sources[0].git_oid.len(),
            40,
            "full OID, never short"
        );

        // The working tree moves on: new commit with different bytes.
        std::fs::write(
            fp.join("adrs/ADR-001-a.md"),
            artifact("ADR-001", "beta bytes"),
        )
        .unwrap();
        git_in(repo.path(), &["add", "-A"]);
        git_in(repo.path(), &["commit", "-qm", "move"]);

        // The snapshot still answers alpha — the pinned object did not move.
        let outcome = snapshot_search(
            &snapshot,
            "bytes",
            10,
            super::super::federation::QueryMode::Strict,
        )
        .unwrap();
        assert_eq!(outcome.hits.len(), 1);
        assert_eq!(outcome.hits[0].source.channel, SourceChannel::PinnedGit);
        assert!(
            outcome.hits[0]
                .source
                .version_key
                .contains(&snapshot.sources[0].git_oid)
        );

        let found = snapshot_get(&snapshot, "ADR-001", None).unwrap();
        assert_eq!(found.len(), 1);
        assert!(String::from_utf8_lossy(&found[0].2).contains("alpha bytes"));
    }

    #[test]
    fn snapshot_reads_refuse_a_mismatched_recorded_content_identity() {
        let repo = repo_with(&[("adrs/ADR-001-a.md", &artifact("ADR-001", "healthy"))]);
        let fp = repo.path().join(".forgeplan");
        let original =
            capture_snapshot(&[super::super::federation::SourceSpec::new(&fp)], None).unwrap();
        for mismatch in 0..2 {
            let mut snapshot = original.clone();
            if mismatch == 0 {
                snapshot.sources[0].bytes_digest = "0".repeat(64);
            } else {
                snapshot.sources[0].files += 1;
            }
            assert!(snapshot_get(&snapshot, "ADR-001", None).is_err());
            let search = snapshot_search(
                &snapshot,
                "healthy",
                10,
                super::super::federation::QueryMode::AllowPartial,
            )
            .unwrap();
            assert!(search.partial);
            assert!(search.hits.is_empty());
            assert_eq!(search.failures.len(), 1);
        }
    }

    #[test]
    fn snapshot_capture_refuses_a_git_blob_above_the_artifact_limit() {
        let prefix = artifact("ADR-001", "");
        let mut content = prefix.clone();
        content.push_str(&"x".repeat(1024 * 1024 - prefix.len()));
        let repo = repo_with(&[("adrs/ADR-001-a.md", &content)]);
        let fp = repo.path().join(".forgeplan");
        let spec = super::super::federation::SourceSpec::new(&fp);
        let at_limit = capture_snapshot(std::slice::from_ref(&spec), None).unwrap();
        assert_eq!(at_limit.sources.len(), 1);
        assert!(at_limit.skipped.is_empty());

        content.push('x');
        std::fs::write(fp.join("adrs/ADR-001-a.md"), content).unwrap();
        git_in(repo.path(), &["add", "-A"]);
        git_in(repo.path(), &["commit", "-qm", "oversized"]);
        let oversized = capture_snapshot(&[spec], None).unwrap();
        assert!(oversized.sources.is_empty());
        assert_eq!(oversized.skipped.len(), 1);
        assert!(oversized.skipped[0].reason.contains("limit"));
    }

    #[test]
    fn snapshot_capture_enforces_the_pinned_config_size_limit() {
        let repo = repo_with(&[("adrs/ADR-001-a.md", &artifact("ADR-001", "healthy"))]);
        let fp = repo.path().join(".forgeplan");
        let mut config = String::from("{}\n#");
        config.push_str(&"x".repeat(64 * 1024 - config.len()));
        std::fs::write(fp.join("config.yaml"), &config).unwrap();
        git_in(repo.path(), &["add", "-A"]);
        git_in(repo.path(), &["commit", "-qm", "config at limit"]);
        let spec = super::super::federation::SourceSpec::new(&fp);
        let within = capture_snapshot(std::slice::from_ref(&spec), None).unwrap();
        assert_eq!(within.sources.len(), 1);
        config.push('x');
        std::fs::write(fp.join("config.yaml"), config).unwrap();
        git_in(repo.path(), &["add", "-A"]);
        git_in(repo.path(), &["commit", "-qm", "config over limit"]);
        let oversized = capture_snapshot(&[spec], None).unwrap();
        assert!(oversized.sources.is_empty());
        assert_eq!(oversized.skipped.len(), 1);
        assert!(oversized.skipped[0].reason.contains("limit"));
    }

    #[test]
    fn registered_snapshot_shares_one_candidate_budget_across_sources() {
        let first = repo_with(&[("adrs/ADR-001-a.md", &artifact("ADR-001", "first"))]);
        let second = repo_with(&[("adrs/ADR-002-b.md", &artifact("ADR-002", "second"))]);
        let mut registry = super::super::registry::ConstellationRegistry::default();
        super::super::registry::create(&mut registry, "scope").unwrap();
        for repo in [&first, &second] {
            super::super::registry::add_source(
                &mut registry,
                "scope",
                &repo.path().join(".forgeplan"),
                super::super::registry::SourceRole::Required,
            )
            .unwrap();
        }
        let mut budget = super::super::capture::CaptureBudget::for_fixture(
            1_000_000,
            1,
            std::time::Duration::from_secs(30),
        );
        let bound =
            super::super::registry::bind_named_sources(&registry, "scope", &mut budget).unwrap();
        let snapshot = capture_registered_snapshot(&bound, Some("scope"), &mut budget).unwrap();
        assert_eq!(snapshot.sources.len(), 1);
        assert_eq!(snapshot.skipped.len(), 1);
        assert!(snapshot.skipped[0].reason.contains("candidate limit"));
    }

    #[test]
    fn snapshot_capture_refuses_more_than_the_source_candidate_limit() {
        let repo = repo_with(&[("adrs/ADR-001-a.md", &artifact("ADR-001", "first"))]);
        let fp = repo.path().join(".forgeplan");
        for n in 2..=2049 {
            std::fs::write(
                fp.join(format!("adrs/ADR-{n:04}-item.md")),
                artifact(&format!("ADR-{n:04}"), "body"),
            )
            .unwrap();
        }
        git_in(repo.path(), &["add", "-A"]);
        git_in(repo.path(), &["commit", "-qm", "too many candidates"]);
        let snapshot =
            capture_snapshot(&[super::super::federation::SourceSpec::new(&fp)], None).unwrap();
        assert!(snapshot.sources.is_empty());
        assert_eq!(snapshot.skipped.len(), 1);
        assert!(snapshot.skipped[0].reason.contains("limit"));
    }

    #[cfg(unix)]
    #[test]
    fn dropping_an_early_git_reader_kills_and_reaps_the_child() {
        use std::io::Read;
        let body = "x".repeat(1024 * 1024);
        let repo = repo_with(&[("adrs/ADR-001-a.md", &artifact("ADR-001", &body))]);
        let spec = super::super::federation::SourceSpec::new(repo.path().join(".forgeplan"));
        let mut operation = super::super::capture::CaptureBudget::default();
        let (_, root) =
            super::super::federation::open_ad_hoc_source_root(&spec, &mut operation).unwrap();
        let budget = operation.snapshot_source();
        let mut child = BoundedGitChild::spawn(
            &root,
            &budget,
            &["show", "HEAD:.forgeplan/adrs/ADR-001-a.md"],
        )
        .unwrap();
        let pid = child.child.lock().unwrap().id() as libc::pid_t;
        let mut first = [0u8; 1];
        assert_eq!(child.stdout.as_mut().unwrap().read(&mut first).unwrap(), 1);
        drop(child);
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
    }

    #[cfg(unix)]
    #[test]
    fn snapshot_get_refuses_a_checkout_replaced_by_a_symlink() {
        let holder = TempDir::new().unwrap();
        let original = repo_with(&[("adrs/ADR-001-a.md", &artifact("ADR-001", "original"))]);
        let foreign = repo_with(&[("adrs/ADR-001-a.md", &artifact("ADR-001", "foreign"))]);
        let checkout = holder.path().join("checkout");
        std::fs::rename(original.path(), &checkout).unwrap();
        let fp = checkout.join(".forgeplan");
        let snapshot =
            capture_snapshot(&[super::super::federation::SourceSpec::new(&fp)], None).unwrap();
        assert_eq!(snapshot.sources.len(), 1);
        // The replacement also contains the original commit, so a failure
        // cannot be explained by Git merely missing the pinned object.
        git_in(
            foreign.path(),
            &["fetch", "-q", checkout.to_str().unwrap(), "HEAD"],
        );

        std::fs::rename(&checkout, holder.path().join("displaced")).unwrap();
        std::os::unix::fs::symlink(foreign.path(), &checkout).unwrap();
        assert!(snapshot_get(&snapshot, "ADR-001", None).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn registry_bound_snapshot_never_switches_to_a_replaced_checkout() {
        let holder = TempDir::new().unwrap();
        let original = repo_with(&[("adrs/ADR-001-a.md", &artifact("ADR-001", "original"))]);
        let foreign = repo_with(&[("adrs/ADR-001-a.md", &artifact("ADR-001", "foreign"))]);
        let checkout = holder.path().join("checkout");
        std::fs::rename(original.path(), &checkout).unwrap();
        let original_oid = git_in(&checkout, &["rev-parse", "HEAD"]);
        let foreign_oid = git_in(foreign.path(), &["rev-parse", "HEAD"]);
        assert_ne!(original_oid, foreign_oid);
        let mut registry = super::super::registry::ConstellationRegistry::default();
        super::super::registry::create(&mut registry, "scope").unwrap();
        super::super::registry::add_source(
            &mut registry,
            "scope",
            &checkout.join(".forgeplan"),
            super::super::registry::SourceRole::Required,
        )
        .unwrap();
        let mut budget = super::super::capture::CaptureBudget::default();
        let bound =
            super::super::registry::bind_named_sources(&registry, "scope", &mut budget).unwrap();
        std::fs::rename(&checkout, holder.path().join("displaced")).unwrap();
        std::os::unix::fs::symlink(foreign.path(), &checkout).unwrap();

        let snapshot = capture_registered_snapshot(&bound, Some("scope"), &mut budget).unwrap();
        assert!(
            snapshot
                .sources
                .iter()
                .all(|source| source.git_oid == original_oid)
        );
        assert!(
            snapshot
                .sources
                .iter()
                .all(|source| source.git_oid != foreign_oid)
        );
        assert_eq!(snapshot.sources.len() + snapshot.skipped.len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn snapshot_refuses_foreign_checkout_even_when_it_contains_the_pinned_oid() {
        let holder = TempDir::new().unwrap();
        let checkout = holder.path().canonicalize().unwrap().join("checkout");
        let foreign = holder.path().join("foreign");
        let original = repo_with(&[("adrs/ADR-001-a.md", &artifact("ADR-001", "pinned"))]);
        std::fs::rename(original.path(), &checkout).unwrap();
        let snapshot = capture_snapshot(
            &[super::super::federation::SourceSpec::new(
                checkout.join(".forgeplan"),
            )],
            None,
        )
        .unwrap();
        let oid = snapshot.sources[0].git_oid.clone();
        let clone = Command::new("git")
            .arg("clone")
            .arg("--no-hardlinks")
            .arg(&checkout)
            .arg(&foreign)
            .output()
            .unwrap();
        assert!(clone.status.success());
        assert_eq!(git_in(&foreign, &["rev-parse", "HEAD"]), oid);
        let blob = git_in(
            &checkout,
            &["rev-parse", "HEAD:.forgeplan/adrs/ADR-001-a.md"],
        );
        let displaced = holder.path().join("displaced");
        std::fs::rename(&checkout, &displaced).unwrap();
        std::fs::remove_file(
            displaced
                .join(".git/objects")
                .join(&blob[..2])
                .join(&blob[2..]),
        )
        .unwrap();
        std::os::unix::fs::symlink(&foreign, &checkout).unwrap();
        assert!(snapshot_get(&snapshot, "ADR-001", None).is_err());
    }

    #[test]
    fn snapshot_search_reports_unusable_pinned_artifacts_as_incomplete() {
        let cases: Vec<Vec<u8>> = vec![b"---\nid: [\n---\n".to_vec(), vec![0xff, 0xfe]];
        for bad in cases {
            let repo = repo_with(&[("adrs/ADR-001-a.md", &artifact("ADR-001", "healthy"))]);
            let fp = repo.path().join(".forgeplan");
            std::fs::write(fp.join("adrs/ADR-002-b.md"), bad).unwrap();
            git_in(repo.path(), &["add", "-A"]);
            git_in(repo.path(), &["commit", "-qm", "bad artifact"]);
            let snapshot =
                capture_snapshot(&[super::super::federation::SourceSpec::new(&fp)], None).unwrap();
            let outcome = snapshot_search(
                &snapshot,
                "healthy",
                10,
                super::super::federation::QueryMode::AllowPartial,
            )
            .unwrap();
            assert!(outcome.partial);
            assert_eq!(outcome.sources.len(), 1);
            assert_eq!(outcome.hits.len(), 1);
            assert_eq!(outcome.failures.len(), 1);
            assert!(matches!(
                outcome.diagnostics.sources[0].coverage,
                super::super::federation::SearchCoverage::Partial
            ));
            assert!(outcome.diagnostics.sources[0].diagnostics.iter().any(|diagnostic|
                matches!(diagnostic, super::super::federation::SearchDiagnostic::IncompleteContent { relative_path: Some(path), .. } if path == "adrs/ADR-002-b.md")));
            assert!(matches!(
                snapshot_search(
                    &snapshot,
                    "healthy",
                    10,
                    super::super::federation::QueryMode::Strict
                ),
                Err(ConstellationError::SourceUnavailable { .. })
            ));
        }
    }

    #[test]
    fn snapshot_reports_collisions_with_invalid_links_independent_of_hits_and_revision() {
        let valid = "---\nid: ADR-001\nslug: adr-shared\nkind: adr\nstatus: active\ntitle: Valid\n---\n\nneedle\n";
        let invalid = "---\nid: ADR-002\nslug: adr-shared\nkind: adr\nstatus: active\ntitle: Broken\nlinks: invalid\n---\n\nneedle\n";
        let dependent = "---\nid: ADR-004\nkind: adr\nstatus: active\ntitle: Dependent\nlinks:\n  - target: adr-shared\n    relation: based_on\n---\n\nbody\n";
        let repo = repo_with(&[
            ("adrs/a.md", valid),
            ("adrs/b.md", invalid),
            ("adrs/dependent.md", dependent),
        ]);
        let fp = repo.path().join(".forgeplan");
        let capture =
            || capture_snapshot(&[super::super::federation::SourceSpec::new(&fp)], None).unwrap();
        let first = capture();
        let hits = snapshot_search(
            &first,
            "needle",
            10,
            super::super::federation::QueryMode::Strict,
        )
        .unwrap();
        assert!(!hits.partial);
        assert_eq!(hits.hits.len(), 2);
        assert!(hits.hits.iter().all(|hit| hit.conflicting));
        assert!(hits.diagnostics.sources[0].diagnostics.iter().any(|d| matches!(d, super::super::federation::SearchDiagnostic::InvalidLinks { relative_path, .. } if relative_path == "adrs/b.md")));
        let collision = |outcome: &FederatedSearchOutcome| {
            outcome.diagnostics.sources[0]
                .diagnostics
                .iter()
                .find_map(|d| match d {
                    super::super::federation::SearchDiagnostic::CanonicalCollision {
                        claimants,
                        dedup_key,
                        ..
                    } => {
                        assert_eq!(claimants.len(), 2);
                        Some(dedup_key.clone())
                    }
                    _ => None,
                })
                .unwrap()
        };
        let key = collision(&hits);
        let no_hits = snapshot_search(
            &first,
            "no-such-result",
            1,
            super::super::federation::QueryMode::Strict,
        )
        .unwrap();
        assert!(no_hits.hits.is_empty());
        assert_eq!(collision(&no_hits), key);
        assert!(matches!(
            snapshot_get(&first, "adr-shared", None),
            Err(ConstellationError::Resolve(_))
        ));
        let graph = super::super::graph::graph_snapshot(
            &first,
            super::super::graph::GraphBounds::default(),
        )
        .unwrap();
        assert!(
            graph
                .edges
                .iter()
                .any(|edge| edge.target == "adr-shared" && edge.resolved.is_none())
        );
        std::fs::write(fp.join("adrs/other.md"), artifact("ADR-003", "other")).unwrap();
        git_in(repo.path(), &["add", "-A"]);
        git_in(repo.path(), &["commit", "-qm", "unrelated change"]);
        assert_eq!(
            collision(
                &snapshot_search(
                    &capture(),
                    "none",
                    1,
                    super::super::federation::QueryMode::Strict
                )
                .unwrap()
            ),
            key
        );
    }

    #[test]
    fn snapshot_get_refuses_unqualified_answers_when_a_source_was_skipped() {
        let repo = repo_with(&[("adrs/ADR-001-a.md", &artifact("ADR-001", "healthy"))]);
        let fp = repo.path().join(".forgeplan");
        let mut snapshot =
            capture_snapshot(&[super::super::federation::SourceSpec::new(&fp)], None).unwrap();
        snapshot.skipped.push(SkippedSource {
            path: "/unavailable-other-source".into(),
            reason: "not a checkout".into(),
            role: Some(super::super::registry::SourceRole::Required),
        });
        for selector in ["ADR-001", "ADR-099"] {
            let error = snapshot_get(&snapshot, selector, None).unwrap_err();
            assert!(matches!(
                error,
                ConstellationError::SourceUnavailable { .. }
            ));
            assert!(error.to_string().contains("/unavailable-other-source"));
        }
        let qualifier = snapshot.sources[0].source_path.clone();
        let found = snapshot_get(&snapshot, "ADR-001", Some(&qualifier)).unwrap();
        assert_eq!(found.len(), 1);
        assert!(String::from_utf8_lossy(&found[0].2).contains("healthy"));
    }

    #[test]
    fn snapshot_get_reports_an_unmatched_qualifier_before_opening_any_checkout() {
        let repo = repo_with(&[("adrs/ADR-001-a.md", &artifact("ADR-001", "healthy"))]);
        let fp = repo.path().join(".forgeplan");
        let snapshot =
            capture_snapshot(&[super::super::federation::SourceSpec::new(&fp)], None).unwrap();
        let pinned = pinned_source_id(&snapshot.sources[0]);
        drop(repo);

        assert!(snapshot_get(&snapshot, "ADR-001", Some(&pinned)).is_err());
        let miss = snapshot_get(&snapshot, "ADR-001", Some("/private/absent-source")).unwrap_err();
        assert_eq!(
            miss,
            ConstellationError::SourceUnavailable {
                detail: "qualifier matches no source pinned in this snapshot".into(),
            }
        );
    }

    #[test]
    fn the_same_revisions_give_the_same_refs_and_content() {
        // The stage-3 criterion: identical revision set → identical refs
        // and identical bytes, read twice.
        let repo = repo_with(&[("adrs/ADR-002-a.md", &artifact("ADR-002", "fixed"))]);
        let fp = repo.path().join(".forgeplan");
        let a = capture_snapshot(&[super::super::federation::SourceSpec::new(&fp)], None).unwrap();
        let first =
            snapshot_search(&a, "fixed", 10, super::super::federation::QueryMode::Strict).unwrap();
        let second =
            snapshot_search(&a, "fixed", 10, super::super::federation::QueryMode::Strict).unwrap();
        assert_eq!(first.hits.len(), second.hits.len());
        assert_eq!(
            first.hits[0].source.version_key,
            second.hits[0].source.version_key
        );
        // Re-capturing at the same HEAD pins the same digest.
        let b = capture_snapshot(&[super::super::federation::SourceSpec::new(&fp)], None).unwrap();
        assert_eq!(a.sources[0].bytes_digest, b.sources[0].bytes_digest);
        assert_eq!(a.sources[0].git_oid, b.sources[0].git_oid);
    }

    #[test]
    fn snapshot_capture_ignores_ambient_git_directory_overrides() {
        let own = repo_with(&[("adrs/ADR-001-a.md", &artifact("ADR-001", "own"))]);
        let foreign = repo_with(&[("adrs/ADR-001-a.md", &artifact("ADR-001", "foreign"))]);
        let expected = git_in(own.path(), &["rev-parse", "HEAD"]);
        let output = Command::new(std::env::current_exe().unwrap())
            .env("F_SNAPSHOT_TEST_SOURCE", own.path().join(".forgeplan"))
            .env("F_SNAPSHOT_TEST_OID", expected)
            .env("GIT_DIR", foreign.path().join(".git"))
            .env("GIT_WORK_TREE", foreign.path())
            .env("GIT_COMMON_DIR", foreign.path().join(".git"))
            .args([
                "--ignored",
                "--exact",
                "constellation::snapshot::tests::snapshot_capture_ambient_git_child",
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "child failed: {} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    #[ignore]
    fn snapshot_capture_ambient_git_child() {
        let (Some(source), Ok(expected)) = (
            std::env::var_os("F_SNAPSHOT_TEST_SOURCE"),
            std::env::var("F_SNAPSHOT_TEST_OID"),
        ) else {
            return;
        };
        let snapshot = capture_snapshot(
            &[super::super::federation::SourceSpec::new(PathBuf::from(
                source,
            ))],
            None,
        )
        .unwrap();
        assert_eq!(snapshot.sources.len(), 1);
        assert_eq!(snapshot.sources[0].git_oid, expected);
    }

    /// Files under `.git/objects` — loose objects and packs alike.
    fn object_file_count(repo: &Path) -> usize {
        fn walk(dir: &Path, n: &mut usize) {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(&path, n);
                } else {
                    *n += 1;
                }
            }
        }
        let mut n = 0;
        walk(&repo.join(".git/objects"), &mut n);
        n
    }

    /// A pinned read against a partial clone must error, not fetch: the
    /// clone serves commits and trees locally, but every blob lives behind
    /// the promisor remote. Reading a pinned blob without
    /// `GIT_NO_LAZY_FETCH` silently turns a local read into a network one.
    #[test]
    fn a_pinned_read_never_lazy_fetches() {
        // The source carries the promisor knobs a `file://` filter clone
        // needs before it will serve filtered packs or on-demand objects.
        let src = repo_with(&[("adrs/ADR-009-a.md", &artifact("ADR-009", "pinned bytes"))]);
        git_in(src.path(), &["config", "uploadpack.allowFilter", "true"]);
        git_in(
            src.path(),
            &["config", "uploadpack.allowAnySHA1InWant", "true"],
        );
        let fp = src.path().join(".forgeplan");
        let mut snapshot =
            capture_snapshot(&[super::super::federation::SourceSpec::new(&fp)], None).unwrap();
        assert_eq!(snapshot.sources.len(), 1);

        // `--no-checkout` keeps the clone blob-less: worktree materialisation
        // is the one step that would fetch upfront.
        let holder = TempDir::new().unwrap();
        let partial = holder.path().join("partial");
        let url = format!("file://{}", src.path().display());
        let out = Command::new("git")
            .args([
                "clone",
                "--no-local",
                "--filter=blob:none",
                "--no-checkout",
                &url,
            ])
            .arg(&partial)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "partial clone: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let partial = partial.canonicalize().unwrap();
        std::fs::create_dir_all(partial.join(".forgeplan/adrs")).unwrap();
        let objects_before = object_file_count(&partial);

        // Same pinned revision, read through the clone that lacks the blobs.
        snapshot.sources[0].checkout_root = partial.display().to_string();
        snapshot.sources[0].source_path = partial.join(".forgeplan").display().to_string();
        let err = snapshot_get(&snapshot, "ADR-009", None).unwrap_err();
        assert_eq!(
            err.code(),
            super::super::DiagnosticCode::RevisionUnavailable
        );
        assert_eq!(err.code().as_str(), "revision_unavailable");
        assert!(matches!(
            err,
            ConstellationError::RevisionUnavailable { .. }
        ));
        assert_eq!(
            object_file_count(&partial),
            objects_before,
            "a pinned read fetched objects from the promisor remote"
        );

        // Give HEAD a readable old blob so a fallback would return the wrong
        // document instead of coincidentally failing on the same missing blob.
        let artifact_path = fp.join("adrs/ADR-009-a.md");
        git_in(
            &partial,
            &["hash-object", "-w", artifact_path.to_str().unwrap()],
        );
        let head_before = git_in(&partial, &["rev-parse", "HEAD"]);
        std::fs::write(&artifact_path, artifact("ADR-009", "new pinned bytes")).unwrap();
        git_in(src.path(), &["add", "-A"]);
        git_in(src.path(), &["commit", "-qm", "new pinned revision"]);
        let mut missing =
            capture_snapshot(&[super::super::federation::SourceSpec::new(&fp)], None).unwrap();
        let oid = missing.sources[0].git_oid.clone();
        assert_ne!(oid, head_before);
        missing.sources[0].checkout_root = partial.display().to_string();
        missing.sources[0].source_path = partial.join(".forgeplan").display().to_string();

        for missing_tree in [false, true] {
            if missing_tree {
                // Admit only the commit object: its new tree is still absent.
                let object = PathBuf::from(".git/objects")
                    .join(&oid[..2])
                    .join(&oid[2..]);
                let destination = partial.join(&object);
                std::fs::create_dir_all(destination.parent().unwrap()).unwrap();
                std::fs::copy(src.path().join(object), destination).unwrap();
            }
            let objects_before = object_file_count(&partial);
            let error = snapshot_get(&missing, "ADR-009", None).unwrap_err();
            assert_eq!(error.code().as_str(), "revision_unavailable");
            assert_eq!(object_file_count(&partial), objects_before);
            assert_eq!(git_in(&partial, &["rev-parse", "HEAD"]), head_before);
        }
    }

    #[test]
    fn a_non_git_source_is_skipped_not_pinned_live() {
        let tmp = TempDir::new().unwrap();
        let fp = tmp.path().join(".forgeplan");
        for dir in ARTIFACT_DIRS {
            std::fs::create_dir_all(fp.join(dir)).unwrap();
        }
        std::fs::write(fp.join("adrs/ADR-003-a.md"), artifact("ADR-003", "x")).unwrap();
        let snapshot =
            capture_snapshot(&[super::super::federation::SourceSpec::new(&fp)], None).unwrap();
        assert!(snapshot.sources.is_empty());
        assert_eq!(snapshot.skipped.len(), 1);
        // Its hits surface as a failure, not as silently-fresh markdown.
        let outcome = snapshot_search(
            &snapshot,
            "x",
            10,
            super::super::federation::QueryMode::AllowPartial,
        )
        .unwrap();
        assert!(outcome.partial);
        assert_eq!(outcome.failures.len(), 1);
        assert!(matches!(
            snapshot_search(
                &snapshot,
                "x",
                10,
                super::super::federation::QueryMode::Strict
            ),
            Err(ConstellationError::SourceUnavailable { .. })
        ));
        let optional = capture_snapshot(
            &[super::super::federation::SourceSpec::new_optional(&fp)],
            None,
        )
        .unwrap();
        assert_eq!(
            optional.skipped[0].role,
            Some(super::super::registry::SourceRole::Optional),
        );
        let optional_result = snapshot_search(
            &optional,
            "x",
            10,
            super::super::federation::QueryMode::Strict,
        )
        .unwrap();
        assert!(optional_result.partial);
        assert_ne!(
            snapshot.snapshot_id, optional.snapshot_id,
            "participation policy is part of snapshot identity",
        );
        assert_eq!(optional_result.failures.len(), 1);
    }
    #[test]
    fn legacy_lockfile_without_roles_treats_unknown_membership_as_required() {
        let repo = repo_with(&[("adrs/ADR-001-a.md", &artifact("ADR-001", "legacy"))]);
        let fp = repo.path().join(".forgeplan");
        let snapshot =
            capture_snapshot(&[super::super::federation::SourceSpec::new(&fp)], None).unwrap();
        let mut encoded = serde_json::to_value(&snapshot).unwrap();
        encoded["sources"][0]
            .as_object_mut()
            .unwrap()
            .remove("role");
        let mut legacy: ConstellationSnapshot = serde_json::from_value(encoded).unwrap();
        assert_eq!(legacy.sources[0].role, None);
        legacy.sources[0].checkout_root = repo.path().join("removed").display().to_string();
        assert!(matches!(
            snapshot_search(
                &legacy,
                "legacy",
                10,
                super::super::federation::QueryMode::Strict
            ),
            Err(ConstellationError::SourceUnavailable { .. })
        ));
        let partial = snapshot_search(
            &legacy,
            "legacy",
            10,
            super::super::federation::QueryMode::AllowPartial,
        )
        .unwrap();
        assert!(partial.partial);
        assert!(partial.hits.is_empty());
    }
    #[test]
    fn snapshot_get_uses_the_shared_resolver_and_keeps_candidates_source_qualified() {
        let repo = repo_with(&[
            (
                "adrs/alpha.md",
                "---\nid: ADR-001\nslug: adr-alpha\nkind: adr\nstatus: active\ntitle: Alpha\n---\n\nalpha\n",
            ),
            (
                "adrs/beta.md",
                "---\nid: ADR-001\nslug: adr-beta\nkind: adr\nstatus: active\ntitle: Beta\n---\n\nbeta\n",
            ),
        ]);
        let fp = repo.path().join(".forgeplan");
        let snapshot =
            capture_snapshot(&[super::super::federation::SourceSpec::new(&fp)], None).unwrap();

        match snapshot_get(&snapshot, "ADR-001", None).unwrap_err() {
            ConstellationError::Resolve(ResolveError::Ambiguous { candidates, .. }) => {
                assert_eq!(candidates.len(), 2);
                assert!(candidates.iter().any(|candidate| {
                    candidate.canonical_key == "adr-alpha"
                        && candidate
                            .relative_path
                            .to_string_lossy()
                            .starts_with("src:")
                        && candidate.relative_path.ends_with("adrs/alpha.md")
                }));
                assert!(candidates.iter().any(|candidate| {
                    candidate.canonical_key == "adr-beta"
                        && candidate.relative_path.ends_with("adrs/beta.md")
                }));
            }
            other => panic!("expected typed alias ambiguity, got {other:?}"),
        }

        let normalized = snapshot_get(&snapshot, "adr-1", None).unwrap_err();
        assert!(matches!(
            normalized,
            ConstellationError::Resolve(ResolveError::Ambiguous { .. })
        ));
    }

    #[test]
    fn snapshot_get_rejects_duplicate_keys_and_incomplete_pinned_sources() {
        let duplicate = repo_with(&[
            (
                "adrs/first.md",
                "---\nid: ADR-001\nslug: adr-shared\nkind: adr\nstatus: active\ntitle: First\n---\n\nfirst\n",
            ),
            (
                "adrs/second.md",
                "---\nid: ADR-002\nslug: adr-shared\nkind: adr\nstatus: active\ntitle: Second\n---\n\nsecond\n",
            ),
        ]);
        let fp = duplicate.path().join(".forgeplan");
        let snapshot =
            capture_snapshot(&[super::super::federation::SourceSpec::new(&fp)], None).unwrap();
        match snapshot_get(&snapshot, "adr-shared", None).unwrap_err() {
            ConstellationError::Resolve(ResolveError::ConflictingCanonicalKey {
                candidates,
                ..
            }) => assert_eq!(candidates.len(), 2),
            other => panic!("expected duplicate-key conflict, got {other:?}"),
        }

        let malformed = repo_with(&[("adrs/broken.md", "---\nid: [\nkind: adr\n---\n")]);
        let malformed_fp = malformed.path().join(".forgeplan");
        let malformed_snapshot = capture_snapshot(
            &[super::super::federation::SourceSpec::new(&malformed_fp)],
            None,
        )
        .unwrap();
        assert!(matches!(
            snapshot_get(&malformed_snapshot, "ADR-001", None),
            Err(ConstellationError::Resolve(
                ResolveError::IncompleteCapture { .. }
            ))
        ));
    }

    #[test]
    fn snapshot_get_normalizes_display_ids_before_matching() {
        let repo = repo_with(&[("adrs/ADR-001-a.md", &artifact("ADR-001", "normalized"))]);
        let fp = repo.path().join(".forgeplan");
        let snapshot =
            capture_snapshot(&[super::super::federation::SourceSpec::new(&fp)], None).unwrap();
        let found = snapshot_get(&snapshot, "adr-1", None).unwrap();
        assert_eq!(found.len(), 1);
        assert!(String::from_utf8_lossy(&found[0].2).contains("normalized"));
    }
    #[test]
    fn snapshot_search_marks_truncation_when_it_finds_an_extra_pinned_match() {
        let repo = repo_with(&[
            ("adrs/ADR-001-a.md", &artifact("ADR-001", "needle first")),
            ("adrs/ADR-002-b.md", &artifact("ADR-002", "needle second")),
        ]);
        let fp = repo.path().join(".forgeplan");
        let snapshot =
            capture_snapshot(&[super::super::federation::SourceSpec::new(&fp)], None).unwrap();

        let outcome = snapshot_search(
            &snapshot,
            "needle",
            1,
            super::super::federation::QueryMode::Strict,
        )
        .unwrap();

        assert_eq!(outcome.hits.len(), 1);
        assert!(outcome.truncated);
        assert!(!outcome.partial);
        assert_eq!(outcome.hits[0].source.channel, SourceChannel::PinnedGit);
    }

    #[test]
    fn snapshot_search_reports_late_source_failure_after_reaching_the_limit() {
        let first = repo_with(&[("adrs/ADR-001-a.md", &artifact("ADR-001", "needle first"))]);
        let second = repo_with(&[("adrs/ADR-002-b.md", &artifact("ADR-002", "unrelated"))]);
        let first_fp = first.path().join(".forgeplan");
        let second_fp = second.path().join(".forgeplan");
        let mut snapshot = capture_snapshot(
            &[
                super::super::federation::SourceSpec::new(&first_fp),
                super::super::federation::SourceSpec::new(&second_fp),
            ],
            None,
        )
        .unwrap();
        snapshot.sources[1].checkout_root =
            second.path().join("missing-checkout").display().to_string();

        let outcome = snapshot_search(
            &snapshot,
            "needle",
            1,
            super::super::federation::QueryMode::AllowPartial,
        )
        .unwrap();

        assert_eq!(outcome.hits.len(), 1);
        assert!(outcome.partial);
        assert_eq!(outcome.failures.len(), 1);
        assert_eq!(outcome.failures[0].path, snapshot.sources[1].source_path);
        assert_eq!(outcome.hits[0].source.channel, SourceChannel::PinnedGit);
    }
}
