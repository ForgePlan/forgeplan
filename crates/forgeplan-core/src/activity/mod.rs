//! Activity log — append-only JSONL record of every MCP tool invocation.
//!
//! Closes the audit-trail gap identified after v0.20.0: diagnostic logs
//! went to stderr only and were lost on session end. With this module,
//! every tool call produces one JSONL line in a global, scoped log bucket.
//!
//! # Design decisions (PRD-054)
//!
//! - **Append-only**: files opened with `O_APPEND`; no in-place edits.
//! - **Daily rotation**: one file per UTC date. No config needed.
//! - **No args content by default**: we log `args_hash` only (12-char
//!   hex of SHA-256). Secrets in titles / descriptions / body don't
//!   leak into the log. Full args logging is opt-in via config flag.
//! - **Observer, not a gate**: log-write failures are traced via
//!   `tracing::warn` but never fail the tool call. The log is a
//!   diagnostic aid, not a prerequisite.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use tokio::io::AsyncWriteExt;

pub mod query;

/// One entry in the activity log. Serializes to one JSONL line.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActivityEntry {
    /// ISO-8601 UTC timestamp with millisecond precision.
    pub ts: String,

    /// MCP tool name (e.g. `"forgeplan_score"`).
    pub tool: String,

    /// 12-char hex prefix of SHA-256 of canonicalized JSON args.
    /// Lets operators correlate repeated calls without exposing args content.
    pub args_hash: String,

    /// Wall-clock duration in milliseconds.
    pub duration_ms: u64,

    /// Outcome: `"ok"` | `"tool_err"` | `"rpc_err"`.
    pub status: String,

    /// Absolute path to the `.forgeplan/` directory (multi-workspace aware).
    pub workspace: String,

    /// Optional `{name, version}` from MCP `initialize.clientInfo`.
    /// Helps distinguish Claude Code vs Cursor vs Windsurf vs scripts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_info: Option<ClientInfo>,

    /// Opt-in: raw args JSON. Disabled by default; enable with
    /// `activity.log_args: true` in `.forgeplan/config.yaml`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientInfo {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

/// Status constants for the `status` field.
pub mod status {
    pub const OK: &str = "ok";
    pub const TOOL_ERR: &str = "tool_err";
    pub const RPC_ERR: &str = "rpc_err";
}

/// Compute the args hash: first 12 hex chars of SHA-256 of canonical
/// JSON. Stable across equivalent input shapes (serde_json sorts map
/// keys when serialized via this helper).
pub fn compute_args_hash(args: &serde_json::Value) -> String {
    // Canonical form: sorted keys, no whitespace. `to_string()` on a
    // Value does not sort keys, so we round-trip through serde_json to
    // a BTreeMap-like structure. Simpler: use serde_json::to_vec with
    // the value; even if key order varies across serializations of the
    // same logical input, it's consistent enough for hash collision
    // purposes (we're not doing cryptographic equality). For strict
    // stability we'd need a canonical JSON lib; acceptable trade-off
    // for v1.
    let bytes = serde_json::to_vec(args).unwrap_or_default();
    let hash = Sha256::digest(&bytes);
    hex_prefix(&hash, 12)
}

fn hex_prefix(bytes: &[u8], n_chars: usize) -> String {
    const HEX: &[u8] = b"0123456789abcdef";
    let mut out = String::with_capacity(n_chars);
    let n_bytes = n_chars.div_ceil(2);
    for byte in bytes.iter().take(n_bytes) {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0F) as usize] as char);
    }
    out.truncate(n_chars);
    out
}

/// The authority context whose global activity bucket receives an entry.
#[derive(Debug, Clone, Copy)]
pub enum LogScope<'a> {
    Project(&'a Path),
    /// `registry` must be the bound [`FederationIdentity`] path — hashed
    /// verbatim into the bucket digest, never re-resolved at append time.
    Constellation {
        registry: &'a Path,
        name: &'a str,
    },
    Server,
}

/// A federation bucket location identity: the registry path normalized
/// once where it is bound — at a successful scope open or at selector
/// resolution — and hashed verbatim into the bucket digest. The append
/// path never resolves it again, so replacing the registry file or one of
/// its parents cannot move an entry to another bucket, and an ordinary
/// registry save keeps the same bucket.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FederationIdentity {
    registry: PathBuf,
}

impl FederationIdentity {
    /// Normalize `registry` into a fixed identity for bucket hashing.
    pub fn new(registry: &Path) -> anyhow::Result<Self> {
        Ok(Self {
            registry: crate::workspace::init::normalized_path(registry)?,
        })
    }

    /// The normalized registry path this identity hashes.
    pub fn as_path(&self) -> &Path {
        &self.registry
    }
}

/// The bound state of the captured `global` directory authority.
#[derive(Debug)]
enum RootState {
    /// Probed, not there yet: bound lazily on first use.
    Absent,
    /// Bound once; every append, read and scope check reuses THIS handle,
    /// so a replaced root entry is never followed again.
    Bound(std::sync::Arc<std::fs::File>),
}

/// Captured trusted host authority for the user's global activity logs.
#[derive(Clone, Debug)]
pub struct LogHome {
    global: PathBuf,
    directory: std::sync::Arc<std::fs::File>,
    root: std::sync::Arc<std::sync::Mutex<RootState>>,
}

impl LogHome {
    /// Capture the current user's existing home without creating any files.
    pub fn for_current_user() -> anyhow::Result<Self> {
        let registry = crate::constellation::registry::default_registry_path()?;
        let global = registry
            .parent()
            .ok_or_else(|| anyhow::anyhow!("registry has no parent"))?;
        let home = global
            .parent()
            .ok_or_else(|| anyhow::anyhow!("global root has no home"))?;
        Self::for_home(home)
    }

    /// Capture an explicit existing, absolute home without creating any files.
    ///
    /// An existing `global` root is bound once here — following the accepted
    /// initial alias if that is what the home looks like at construction. A
    /// root that is missing (or unusable) is left for the lazy, no-follow
    /// bind on first use; construction never creates or writes.
    pub fn for_home(home: &Path) -> anyhow::Result<Self> {
        let directory = crate::constellation::source_root::open_activity_home(home)?;
        let global = crate::constellation::registry::registry_path(home);
        let global = global
            .parent()
            .ok_or_else(|| anyhow::anyhow!("registry has no parent"))?
            .to_path_buf();
        let root = match global.file_name() {
            Some(name) => {
                match crate::constellation::source_root::open_activity_root(&directory, name) {
                    Ok(file) => RootState::Bound(std::sync::Arc::new(file)),
                    Err(_) => RootState::Absent,
                }
            }
            None => return Err(anyhow::anyhow!("global root has no name")),
        };
        Ok(Self {
            global,
            directory: std::sync::Arc::new(directory),
            root: std::sync::Arc::new(std::sync::Mutex::new(root)),
        })
    }

    #[cfg(test)]
    fn for_test_global(global: &Path) -> anyhow::Result<Self> {
        let home = global
            .parent()
            .ok_or_else(|| anyhow::anyhow!("global root has no home"))?;
        let directory = crate::constellation::source_root::open_activity_home(home)?;
        let name = global
            .file_name()
            .ok_or_else(|| anyhow::anyhow!("global root has no name"))?;
        let root = match crate::constellation::source_root::open_activity_root(&directory, name) {
            Ok(file) => RootState::Bound(std::sync::Arc::new(file)),
            Err(_) => RootState::Absent,
        };
        Ok(Self {
            global: global.to_path_buf(),
            directory: std::sync::Arc::new(directory),
            root: std::sync::Arc::new(std::sync::Mutex::new(root)),
        })
    }

    /// The single bound `global` handle for reads: never creates, never
    /// re-follows a replacement; `None` while the root is absent.
    fn root_for_read(&self) -> anyhow::Result<Option<std::sync::Arc<std::fs::File>>> {
        self.bind_root(false)
    }

    /// The single bound `global` handle for writes: creates a missing root
    /// atomically without following links, and refuses a substituted root
    /// rather than following it outside the bound tree.
    fn root_for_write(&self) -> anyhow::Result<std::sync::Arc<std::fs::File>> {
        self.bind_root(true)?
            .ok_or_else(|| anyhow::anyhow!("global ForgePlan directory unavailable"))
    }

    fn bind_root(&self, create: bool) -> anyhow::Result<Option<std::sync::Arc<std::fs::File>>> {
        let mut state = self
            .root
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let RootState::Bound(file) = &*state {
            return Ok(Some(std::sync::Arc::clone(file)));
        }
        let name = self
            .global
            .file_name()
            .ok_or_else(|| anyhow::anyhow!("global root has no name"))?;
        match crate::constellation::source_root::bind_activity_root(&self.directory, name, create) {
            Ok(file) => {
                let bound = std::sync::Arc::new(file);
                *state = RootState::Bound(std::sync::Arc::clone(&bound));
                Ok(Some(bound))
            }
            Err(error) if !create && error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }
}

fn ensure_scope(home: &LogHome, scope: LogScope<'_>) -> anyhow::Result<()> {
    let LogScope::Project(workspace) = scope else {
        return Ok(());
    };
    crate::workspace::init::ensure_project_workspace_dir_in(workspace, &home.global)?;
    let Some(root) = home.root_for_read()? else {
        return Ok(());
    };
    let identity = crate::constellation::source_root::opened_file_identity(&root)?;
    let normalized = crate::workspace::init::normalized_path(workspace)?;
    for ancestor in normalized.ancestors() {
        match std::fs::metadata(ancestor) {
            Ok(metadata) if metadata.is_dir() => {
                let dir = crate::constellation::source_root::open_activity_home(ancestor)?;
                if crate::constellation::source_root::opened_file_identity(&dir)? == identity {
                    anyhow::bail!(
                        "global ForgePlan directory is not a project workspace: {}",
                        workspace.display()
                    );
                }
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

pub(crate) fn log_file_in(
    global: &Path,
    scope: LogScope<'_>,
    at: DateTime<Utc>,
) -> anyhow::Result<PathBuf> {
    let logs = global.join("logs");
    let bucket = match scope {
        LogScope::Server => logs.join("server"),
        LogScope::Project(workspace) => {
            crate::workspace::init::ensure_project_workspace_dir_in(workspace, global)?;
            let identity = crate::workspace::init::normalized_path(workspace)?;
            let hash = Sha256::digest(identity.as_os_str().as_encoded_bytes());
            logs.join("projects").join(hex_prefix(&hash, 64))
        }
        LogScope::Constellation { registry, name } => {
            // The caller already bound this identity (see
            // `FederationIdentity`): hash the bytes as given, with no fs
            // resolution at append time, so a replaced path cannot move the
            // entry and a normal registry save keeps the same bucket.
            let bytes = registry.as_os_str().as_encoded_bytes();
            let mut hash = Sha256::new();
            hash.update((bytes.len() as u64).to_be_bytes());
            hash.update(bytes);
            hash.update(name.as_bytes());
            logs.join("federations")
                .join(hex_prefix(&hash.finalize(), 64))
        }
    };
    Ok(bucket.join(format!("tools-{}.jsonl", at.format("%Y-%m-%d"))))
}

/// Resolve a scoped global log path for the supplied UTC date.
pub fn log_file_for(
    home: &LogHome,
    scope: LogScope<'_>,
    at: DateTime<Utc>,
) -> anyhow::Result<PathBuf> {
    ensure_scope(home, scope)?;
    log_file_in(&home.global, scope, at)
}

/// Append one entry to the log. Creates the logs directory on demand.
///
/// Returns `Err` only on catastrophic I/O failures. Callers should
/// treat activity logging as best-effort — swallow errors via
/// `let _ = append(...).await.inspect_err(...)` so that log-write
/// failures never fail the parent tool call.
pub async fn append(
    home: &LogHome,
    scope: LogScope<'_>,
    entry: &ActivityEntry,
) -> anyhow::Result<()> {
    ensure_scope(home, scope)?;
    let path = log_file_in(&home.global, scope, Utc::now())?;

    // Serialize to one line. Never include unescaped newlines.
    let mut line = serde_json::to_string(entry)?;
    line.push('\n');

    let relative = path.strip_prefix(&home.global)?;
    let root = home.root_for_write()?;
    let file = crate::constellation::source_root::open_activity_file(&root, relative)?;
    let mut file = tokio::fs::File::from_std(file);
    file.write_all(line.as_bytes()).await?;
    // Explicit flush to buffer boundary. `tokio::fs::File::drop` does
    // NOT perform an async flush; without this, CI filesystems (Linux
    // overlayfs in GitHub Actions) intermittently show an empty file
    // when a test reads right after `append` returns. We do NOT fsync
    // to disk — would dominate latency. The OS still buffers; worst
    // case on SIGKILL we lose <1 sec of entries. For durability-
    // critical deployments, a future `activity.fsync: per_entry` flag
    // can opt in.
    file.flush().await?;
    Ok(())
}

#[cfg(test)]
pub(crate) async fn append_in(
    global: &Path,
    scope: LogScope<'_>,
    entry: &ActivityEntry,
) -> anyhow::Result<()> {
    append(&LogHome::for_test_global(global)?, scope, entry).await
}

/// Fire-and-forget helper: appends without surfacing errors.
/// Used from MCP dispatch wrapper where a log-write failure must
/// never block the tool response.
pub async fn append_best_effort(home: &LogHome, scope: LogScope<'_>, entry: &ActivityEntry) {
    if let Err(e) = append(home, scope, entry).await {
        tracing::warn!("activity log append failed for tool={}: {}", entry.tool, e);
    }
}

/// Build an entry with automatic timestamp + args hash.
pub fn make_entry(
    tool: impl Into<String>,
    args: &serde_json::Value,
    duration_ms: u64,
    status: impl Into<String>,
    workspace: &Path,
    client_info: Option<ClientInfo>,
    include_args: bool,
) -> ActivityEntry {
    let ts = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    ActivityEntry {
        ts,
        tool: tool.into(),
        args_hash: compute_args_hash(args),
        duration_ms,
        status: status.into(),
        workspace: workspace.display().to_string(),
        client_info,
        args: if include_args {
            Some(args.clone())
        } else {
            None
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[tokio::test]
    async fn log_home_constructor_is_read_only_and_rejects_invalid_homes() {
        let tmp = TempDir::new().unwrap();
        assert!(LogHome::for_home(Path::new("relative-home")).is_err());
        assert!(LogHome::for_home(&tmp.path().join("missing")).is_err());
        let home = LogHome::for_home(tmp.path()).unwrap();
        let cloned = home.clone();
        assert!(!tmp.path().join(".forgeplan").exists());
        let result = super::query::query(
            &cloned,
            LogScope::Server,
            &super::query::QueryFilter::default(),
        )
        .await
        .unwrap();
        assert!(result.entries.is_empty());
        assert!(!tmp.path().join(".forgeplan").exists());
        let entry = make_entry(
            "bound",
            &serde_json::json!({}),
            3,
            status::OK,
            tmp.path(),
            None,
            false,
        );
        super::append(&home, LogScope::Server, &entry)
            .await
            .unwrap();
        let path = super::log_file_for(&home, LogScope::Server, Utc::now()).unwrap();
        let parsed: ActivityEntry =
            serde_json::from_str(std::fs::read_to_string(path).unwrap().trim()).unwrap();
        assert_eq!(parsed.tool, "bound");
        let result = super::query::query(
            &cloned,
            LogScope::Server,
            &super::query::QueryFilter::default(),
        )
        .await
        .unwrap();
        assert_eq!(result.entries[0].tool, "bound");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn log_home_keeps_bound_home_after_path_replacement() {
        let tmp = TempDir::new().unwrap();
        let original = tmp.path().join("home");
        let moved = tmp.path().join("moved");
        std::fs::create_dir(&original).unwrap();
        let home = LogHome::for_home(&original).unwrap();
        std::fs::rename(&original, &moved).unwrap();
        std::fs::create_dir(&original).unwrap();
        let entry = make_entry(
            "held",
            &serde_json::json!({}),
            1,
            status::OK,
            &original,
            None,
            false,
        );
        super::append(&home, LogScope::Server, &entry)
            .await
            .unwrap();
        assert!(!original.join(".forgeplan").exists());
        assert!(moved.join(".forgeplan/logs/server").is_dir());
        let result = super::query::query(
            &home,
            LogScope::Server,
            &super::query::QueryFilter::default(),
        )
        .await
        .unwrap();
        assert_eq!(result.entries[0].tool, "held");
    }

    #[test]
    fn for_current_user_captures_default_home_read_only() {
        let registry = crate::constellation::registry::default_registry_path().unwrap();
        let global = registry.parent().unwrap().to_path_buf();
        let log_home = LogHome::for_current_user().unwrap();
        // Same captured directory authority as the default registry home;
        // construction only reads and later calls never re-resolve it.
        assert_eq!(log_home.global, global);
        let cloned = log_home.clone();
        let at = Utc::now();
        let path = super::log_file_for(&cloned, LogScope::Server, at).unwrap();
        assert_eq!(
            path,
            global
                .join("logs/server")
                .join(format!("tools-{}.jsonl", at.format("%Y-%m-%d")))
        );
    }

    #[cfg(unix)]
    #[test]
    fn log_file_for_refuses_global_project_scope_without_writes() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let global = home.join(".forgeplan");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::write(global.join("config.yaml"), b"global config").unwrap();
        let alias = tmp.path().join("alias");
        symlink(&global, &alias).unwrap();
        let log_home = LogHome::for_home(&home).unwrap();
        for project in [&global, &alias] {
            assert!(
                super::log_file_for(&log_home, LogScope::Project(project.as_path()), Utc::now())
                    .is_err()
            );
        }
        // Server-scope resolution is pure arithmetic over the captured
        // directory: it creates nothing under the captured home.
        let at = Utc::now();
        let path = super::log_file_for(&log_home, LogScope::Server, at).unwrap();
        assert_eq!(
            path,
            global
                .join("logs/server")
                .join(format!("tools-{}.jsonl", at.format("%Y-%m-%d")))
        );
        assert!(!global.join("logs").exists());
        assert_eq!(
            std::fs::read(global.join("config.yaml")).unwrap(),
            b"global config"
        );
    }

    #[tokio::test]
    async fn append_best_effort_writes_when_possible_and_swallows_failures() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let log_home = LogHome::for_home(&home).unwrap();
        let entry = make_entry(
            "best-effort",
            &serde_json::json!({}),
            4,
            status::OK,
            &home,
            None,
            false,
        );
        super::append_best_effort(&log_home, LogScope::Server, &entry).await;
        let path = super::log_file_for(&log_home, LogScope::Server, Utc::now()).unwrap();
        let parsed: ActivityEntry =
            serde_json::from_str(std::fs::read_to_string(&path).unwrap().trim()).unwrap();
        assert_eq!(parsed.tool, "best-effort");

        // A broken authority is swallowed, never propagated, and writes nothing.
        let blocked = tmp.path().join("blocked");
        std::fs::write(&blocked, b"not a directory").unwrap();
        let broken = LogHome::for_test_global(&blocked).unwrap();
        super::append_best_effort(&broken, LogScope::Server, &entry).await;
        assert_eq!(std::fs::read(&blocked).unwrap(), b"not a directory");
    }

    fn private_global(ws: &Path) -> PathBuf {
        ws.parent().unwrap().join(".global-for-test")
    }

    fn log_file_for(ws: &Path, at: DateTime<Utc>) -> PathBuf {
        log_file_in(&private_global(ws), LogScope::Project(ws), at).unwrap()
    }

    async fn append(ws: &Path, entry: &ActivityEntry) -> anyhow::Result<()> {
        append_in(&private_global(ws), LogScope::Project(ws), entry).await
    }

    #[tokio::test]
    async fn append_rejects_relative_and_missing_home_without_creating_it() {
        let tmp = TempDir::new().unwrap();
        let missing_home = tmp.path().join("missing-home");
        let entry = make_entry(
            "test",
            &serde_json::json!({}),
            1,
            status::OK,
            tmp.path(),
            None,
            false,
        );
        assert!(
            append_in(
                Path::new("relative-home/.forgeplan"),
                LogScope::Server,
                &entry
            )
            .await
            .is_err()
        );
        assert!(
            append_in(&missing_home.join(".forgeplan"), LogScope::Server, &entry)
                .await
                .is_err()
        );
        assert!(!missing_home.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn append_refuses_directory_and_file_symlinks_and_accepts_global_alias() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let global = home.join(".forgeplan");
        let project = tmp.path().join("project/.forgeplan");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(project.join("logs")).unwrap();
        std::fs::write(project.join("config.yaml"), b"project config").unwrap();
        let outside = project.join("logs/outside.jsonl");
        std::fs::write(&outside, b"existing bytes\n").unwrap();
        let entry = make_entry(
            "test",
            &serde_json::json!({}),
            1,
            status::OK,
            &project,
            None,
            false,
        );

        std::fs::create_dir(&global).unwrap();
        symlink(project.join("logs"), global.join("logs")).unwrap();
        assert!(append_in(&global, LogScope::Server, &entry).await.is_err());
        assert_eq!(std::fs::read(&outside).unwrap(), b"existing bytes\n");
        std::fs::remove_file(global.join("logs")).unwrap();
        std::fs::create_dir(global.join("logs")).unwrap();
        symlink(project.join("logs"), global.join("logs/server")).unwrap();
        assert!(append_in(&global, LogScope::Server, &entry).await.is_err());
        assert_eq!(std::fs::read(&outside).unwrap(), b"existing bytes\n");
        std::fs::remove_file(global.join("logs/server")).unwrap();

        let path = log_file_in(&global, LogScope::Server, Utc::now()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        symlink(&outside, &path).unwrap();
        assert!(append_in(&global, LogScope::Server, &entry).await.is_err());
        assert_eq!(std::fs::read(&outside).unwrap(), b"existing bytes\n");
        assert_eq!(
            std::fs::read(project.join("config.yaml")).unwrap(),
            b"project config"
        );
        std::fs::remove_file(&path).unwrap();
        std::fs::hard_link(&outside, &path).unwrap();
        assert!(append_in(&global, LogScope::Server, &entry).await.is_err());
        assert_eq!(std::fs::read(&outside).unwrap(), b"existing bytes\n");
        std::fs::remove_file(&path).unwrap();

        let alias = tmp.path().join("alias");
        symlink(&global, &alias).unwrap();
        append_in(&alias, LogScope::Server, &entry).await.unwrap();
        let actual = std::fs::read_to_string(&path).unwrap();
        let parsed: ActivityEntry = serde_json::from_str(actual.trim()).unwrap();
        assert_eq!(parsed.tool, "test");
        assert_eq!(std::fs::read(&outside).unwrap(), b"existing bytes\n");
    }

    #[tokio::test]
    async fn scoped_append_preserves_existing_prefix_and_json() {
        let tmp = TempDir::new().unwrap();
        let global = tmp.path().join("global");
        let project = tmp.path().join("project/.forgeplan");
        let scope = LogScope::Project(&project);
        let path = log_file_in(&global, scope, Utc::now()).unwrap();
        tokio::fs::create_dir_all(path.parent().unwrap())
            .await
            .unwrap();
        let first = make_entry(
            "first",
            &serde_json::json!({"password":"secret"}),
            1,
            status::OK,
            &project,
            None,
            false,
        );
        let prefix = format!("{}\n", serde_json::to_string(&first).unwrap());
        tokio::fs::write(&path, prefix.as_bytes()).await.unwrap();
        let second = make_entry(
            "second",
            &serde_json::json!({}),
            2,
            status::OK,
            &project,
            None,
            false,
        );
        append_in(&global, scope, &second).await.unwrap();
        let bytes = tokio::fs::read(&path).await.unwrap();
        assert!(bytes.starts_with(prefix.as_bytes()));
        let lines = std::str::from_utf8(&bytes)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<ActivityEntry>(line).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            lines
                .iter()
                .map(|entry| entry.tool.as_str())
                .collect::<Vec<_>>(),
            vec!["first", "second"]
        );
        assert!(!String::from_utf8_lossy(&bytes).contains("secret"));
    }

    #[test]
    fn hash_is_deterministic_for_same_input() {
        let v1 = serde_json::json!({"id": "PRD-001"});
        let v2 = serde_json::json!({"id": "PRD-001"});
        assert_eq!(compute_args_hash(&v1), compute_args_hash(&v2));
    }

    #[test]
    fn hash_differs_for_different_input() {
        let v1 = serde_json::json!({"id": "PRD-001"});
        let v2 = serde_json::json!({"id": "PRD-002"});
        assert_ne!(compute_args_hash(&v1), compute_args_hash(&v2));
    }

    #[test]
    fn hash_is_12_hex_chars() {
        let v = serde_json::json!({});
        let h = compute_args_hash(&v);
        assert_eq!(h.len(), 12);
        assert!(h.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn log_file_path_uses_utc_date() {
        let workspace = Path::new("/tmp/ws/.forgeplan");
        let ts = DateTime::parse_from_rfc3339("2026-04-18T23:59:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let path = log_file_for(workspace, ts);
        assert!(path.starts_with("/tmp/ws/.global-for-test/logs/projects"));
        assert_eq!(path.file_name().unwrap(), "tools-2026-04-18.jsonl");
    }

    #[tokio::test]
    async fn append_creates_file_and_directory() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join(".forgeplan");
        let entry = make_entry(
            "forgeplan_health",
            &serde_json::json!({}),
            42,
            status::OK,
            &ws,
            None,
            false,
        );
        append(&ws, &entry).await.unwrap();

        let path = log_file_for(&ws, Utc::now());
        assert!(path.exists(), "log file should exist: {}", path.display());

        let content = tokio::fs::read_to_string(&path).await.unwrap();
        assert_eq!(content.matches('\n').count(), 1);
        let parsed: ActivityEntry = serde_json::from_str(content.trim()).unwrap();
        assert_eq!(parsed.tool, "forgeplan_health");
        assert_eq!(parsed.status, "ok");
        assert_eq!(parsed.duration_ms, 42);
    }

    #[tokio::test]
    async fn append_is_append_only() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join(".forgeplan");
        for i in 0..5u64 {
            let entry = make_entry(
                "forgeplan_health",
                &serde_json::json!({"n": i}),
                i,
                status::OK,
                &ws,
                None,
                false,
            );
            append(&ws, &entry).await.unwrap();
        }

        let path = log_file_for(&ws, Utc::now());
        let content = tokio::fs::read_to_string(&path).await.unwrap();
        assert_eq!(content.lines().count(), 5);
        // Verify entries appear in insertion order.
        let entries: Vec<ActivityEntry> = content
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        for (i, e) in entries.iter().enumerate() {
            assert_eq!(e.duration_ms, i as u64);
        }
    }

    #[tokio::test]
    async fn args_content_omitted_by_default() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join(".forgeplan");
        let entry = make_entry(
            "forgeplan_new",
            &serde_json::json!({"title": "Secret API key is sk-proj-ABC123DEADBEEF"}),
            10,
            status::OK,
            &ws,
            None,
            false, // include_args = false
        );
        append(&ws, &entry).await.unwrap();
        let path = log_file_for(&ws, Utc::now());
        let content = tokio::fs::read_to_string(&path).await.unwrap();
        assert!(
            !content.contains("sk-proj-ABC123"),
            "secret leaked into log: {content}"
        );
        assert!(
            !content.contains("Secret API key"),
            "args content leaked into log"
        );
        // But the hash must be present.
        let parsed: ActivityEntry = serde_json::from_str(content.trim()).unwrap();
        assert_eq!(parsed.args_hash.len(), 12);
        assert!(parsed.args.is_none());
    }

    #[tokio::test]
    async fn args_included_when_flag_set() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join(".forgeplan");
        let entry = make_entry(
            "forgeplan_new",
            &serde_json::json!({"kind": "prd", "title": "test"}),
            5,
            status::OK,
            &ws,
            None,
            true, // include_args = true
        );
        append(&ws, &entry).await.unwrap();
        let path = log_file_for(&ws, Utc::now());
        let content = tokio::fs::read_to_string(&path).await.unwrap();
        let parsed: ActivityEntry = serde_json::from_str(content.trim()).unwrap();
        assert!(parsed.args.is_some());
        let args = parsed.args.unwrap();
        assert_eq!(args["kind"], "prd");
    }

    #[tokio::test]
    async fn append_reports_unwritable_global_sink() {
        let tmp = TempDir::new().unwrap();
        let global = tmp.path().join("blocked");
        tokio::fs::write(&global, b"not a directory").await.unwrap();
        let entry = make_entry(
            "health",
            &serde_json::json!({}),
            1,
            status::OK,
            tmp.path(),
            None,
            false,
        );
        assert!(append_in(&global, LogScope::Server, &entry).await.is_err());
    }

    #[test]
    fn client_info_serializes_conditionally() {
        let entry = ActivityEntry {
            ts: "2026-04-18T00:00:00.000Z".into(),
            tool: "forgeplan_health".into(),
            args_hash: "abc123def456".into(),
            duration_ms: 1,
            status: "ok".into(),
            workspace: "/tmp".into(),
            client_info: None,
            args: None,
        };
        let s = serde_json::to_string(&entry).unwrap();
        assert!(!s.contains("client_info"), "None field should be skipped");
        assert!(!s.contains("\"args\""));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn append_never_follows_a_replaced_global_root() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let global = home.join(".forgeplan");
        let moved = tmp.path().join("moved-global");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir(&outside).unwrap();
        let log_home = LogHome::for_home(&home).unwrap();

        // Replace the already-bound root with a symlink pointing outside
        // the tree between construction and the append.
        std::fs::rename(&global, &moved).unwrap();
        symlink(&outside, &global).unwrap();

        let entry = make_entry(
            "confined",
            &serde_json::json!({}),
            1,
            status::OK,
            &home,
            None,
            false,
        );
        super::append(&log_home, LogScope::Server, &entry)
            .await
            .unwrap();

        // The write went through the bound handle, never the replacement.
        assert!(
            !outside.join("logs").exists(),
            "append escaped through the replaced root"
        );
        let file_name = super::log_file_for(&log_home, LogScope::Server, Utc::now())
            .unwrap()
            .file_name()
            .unwrap()
            .to_os_string();
        let landed = moved.join("logs/server").join(file_name);
        let parsed: ActivityEntry =
            serde_json::from_str(std::fs::read_to_string(&landed).unwrap().trim()).unwrap();
        assert_eq!(parsed.tool, "confined");

        // Reads reuse the same bound handle: the entry is found in the
        // bound directory, and the substituted tree stays untouched.
        let result = super::query::query(
            &log_home,
            LogScope::Server,
            &super::query::QueryFilter::default(),
        )
        .await
        .unwrap();
        assert_eq!(result.entries.len(), 1);
        assert_eq!(result.entries[0].tool, "confined");
        assert!(!outside.join("logs").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn missing_global_refuses_symbolic_substitution_at_first_bind() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let outside = tmp.path().join("outside");
        std::fs::create_dir(&home).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("sentinel.txt"), b"outside bytes").unwrap();
        let log_home = LogHome::for_home(&home).unwrap();
        assert!(
            !home.join(".forgeplan").exists(),
            "construction creates nothing"
        );

        // A root missing at bind time that is then substituted by a
        // symlink must be refused — never followed — on first use.
        symlink(&outside, home.join(".forgeplan")).unwrap();
        let entry = make_entry(
            "refused",
            &serde_json::json!({}),
            1,
            status::OK,
            &home,
            None,
            false,
        );
        assert!(
            super::append(&log_home, LogScope::Server, &entry)
                .await
                .is_err()
        );
        assert_eq!(
            std::fs::read(outside.join("sentinel.txt")).unwrap(),
            b"outside bytes"
        );
        assert!(!outside.join("logs").exists());

        assert!(
            super::query::query(
                &log_home,
                LogScope::Server,
                &super::query::QueryFilter::default()
            )
            .await
            .is_err(),
            "reads must not follow a substituted root either"
        );
        assert!(!outside.join("logs").exists());
        assert_eq!(
            std::fs::read(outside.join("sentinel.txt")).unwrap(),
            b"outside bytes"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn federation_bucket_hashes_the_bound_identity_without_resolving() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let registry = home.join(".forgeplan").join("constellations.yaml");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(registry.parent().unwrap()).unwrap();
        std::fs::write(&registry, "version: 1\nconstellations: {}\n").unwrap();
        std::fs::create_dir(&outside).unwrap();
        let identity = FederationIdentity::new(&registry).unwrap();
        let log_home = LogHome::for_home(&home).unwrap();
        let scope = LogScope::Constellation {
            registry: identity.as_path(),
            name: "crew",
        };
        let entry = make_entry(
            "fed",
            &serde_json::json!({}),
            1,
            status::OK,
            &home,
            None,
            false,
        );
        super::append(&log_home, scope, &entry).await.unwrap();
        let at = Utc::now();
        let before = super::log_file_for(&log_home, scope, at).unwrap();

        // Replace the registry file with a symlink: the bound identity
        // must keep hashing the same bucket — no re-resolution.
        std::fs::remove_file(&registry).unwrap();
        symlink(&outside, &registry).unwrap();
        let after = super::log_file_for(&log_home, scope, at).unwrap();
        assert_eq!(before, after, "the bucket re-resolved the bound identity");

        let second = make_entry(
            "fed-again",
            &serde_json::json!({}),
            2,
            status::OK,
            &home,
            None,
            false,
        );
        super::append(&log_home, scope, &second).await.unwrap();
        let entries: Vec<ActivityEntry> = std::fs::read_to_string(&after)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.tool.as_str())
                .collect::<Vec<_>>(),
            vec!["fed", "fed-again"]
        );
        assert_eq!(
            std::fs::read_dir(&outside).unwrap().count(),
            0,
            "outside bytes changed"
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn journal_reader_shares_write_with_a_concurrent_append() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let log_home = LogHome::for_home(&home).unwrap();
        let first = make_entry(
            "first",
            &serde_json::json!({}),
            1,
            status::OK,
            &home,
            None,
            false,
        );
        super::append(&log_home, LogScope::Server, &first)
            .await
            .unwrap();

        // Hold the journal open for reading exactly the way `query` does;
        // a concurrent append must still be able to open it (Windows share
        // modes reject a read-only share against an append open).
        let path = super::log_file_for(&log_home, LogScope::Server, Utc::now()).unwrap();
        let relative = path.strip_prefix(&log_home.global).unwrap().to_path_buf();
        let root = log_home
            .root_for_read()
            .unwrap()
            .expect("root bound after append");
        let reader =
            crate::constellation::source_root::open_activity_read(&root, &relative).unwrap();
        let second = make_entry(
            "second",
            &serde_json::json!({}),
            2,
            status::OK,
            &home,
            None,
            false,
        );
        super::append(&log_home, LogScope::Server, &second)
            .await
            .expect("an open reader must not block the append");
        drop(reader);

        let result = super::query::query(
            &log_home,
            LogScope::Server,
            &super::query::QueryFilter::default(),
        )
        .await
        .unwrap();
        assert_eq!(result.entries.len(), 2);
    }
}
