//! S1 full-MCP process contracts on a genuinely migrated local workspace.
//!
//! Intended path: crates/forgeplan-mcp/tests/constellation_process_e2e.rs.
//! These tests use Cargo's standalone forgeplan-mcp binary and rmcp's actual
//! initialize/call_tool framing. They do not launch the CLI or a read profile.
//! HOME, USERPROFILE and cache overrides are applied to the child command only.
//!
//! The in-process migrated suites cover mutation/lifecycle permutations. This
//! suite covers the missing OS-process boundary: launch defaults, request-level
//! routing, the retained maintenance host, restart, and observable normal exit.
//! A successful get is checked against canonical Markdown bytes; a host pass
//! must additionally move CURRENT to a checksummed manifest of the new bytes.
//!
//! Prerequisites: the existing forgeplan-mcp dev-dependencies (rmcp 1.7 client /
//! transport-child-process, forgeplan-core/test-helpers, tempfile, serde_json).
//! No new dependency, external CLI, cached model, global environment mutation,
//! or test-only production API is required. The binary is mandatory: no PATH
//! fallback or missing-binary skip. These are not NTFS/readonly-mount or real
//! semantic-positive tests, and restart here means startup reconciliation, not
//! a claim that pending inference completed without a model.
//!
//! # One layout on both sides
//!
//! The fixture publishes and re-reads the workspace in this process; the host
//! under observation is a separate process with an isolated, empty model cache.
//! Both must resolve the same layout, or the fixture publishes section rows
//! the child's capture cannot describe and the child's own publication is
//! refused for rows it never wrote. Every test therefore pins this process's
//! layout resolution to the child's cache directory with
//! `forgeplan_core::embed::tokenizer::set_test_layout_cache` — a test-only
//! seam that reads no environment variable and needs no production change.
//!
//! That override is process-global, so tests in this file carry
//! `#[serial_test::serial(model_cache_layout)]`. The serial group is not
//! narrowed to the tests that install it: every test here publishes through
//! `maintain_index` and re-reads through `capture_source`, and both resolve a
//! layout, so a swap landing inside another test's capture would change its
//! layout identity mid-capture.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use forgeplan_core::artifact::frontmatter::parse_frontmatter;
use forgeplan_core::constellation::capture::{CaptureLimits, CaptureRequest, capture_source};
use forgeplan_core::constellation::facade::{
    MaintainCapability, maintain_index, workspace_is_migrated,
};
use forgeplan_core::constellation::manifest::CurrentDescriptor;
use forgeplan_core::constellation::storage::{read_current, read_manifest};
use rmcp::model::{CallToolRequestParams, ContentBlock};
use rmcp::service::{QuitReason, RunningService, RxJsonRpcMessage, TxJsonRpcMessage};
use rmcp::transport::{TokioChildProcess, Transport};
use rmcp::{RoleClient, ServiceExt};
use serde_json::{Value, json};
use tempfile::{NamedTempFile, TempDir};
use tokio::process::Command;
use tokio::sync::oneshot;
use tokio::time::{sleep, timeout};

const ARTIFACT_ID: &str = "PRD-901";
const ARTIFACT_PATH: &str = "prds/PRD-901-process-boundary.md";
const FIXTURE_TIMEOUT: Duration = Duration::from_secs(120);
const RPC_TIMEOUT: Duration = Duration::from_secs(30);
// The host's control scan is 30 s. This allows the scan plus publication I/O,
// rather than asserting a filesystem-specific notify latency.
const PUBLICATION_TIMEOUT: Duration = Duration::from_secs(45);
const CHILD_EXIT_TIMEOUT: Duration = Duration::from_secs(20);
const CLIENT_CLOSE_TIMEOUT: Duration = Duration::from_secs(30);
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);

struct MigratedWorkspace {
    root: PathBuf,
    workspace: PathBuf,
    artifact: PathBuf,
}

fn prd(body: &str, outgoing: &str) -> String {
    format!(
        "---\nid: {ARTIFACT_ID}\nkind: prd\nstatus: draft\ntitle: Process boundary\ndepth: standard\n{outgoing}---\n\n{body}"
    )
}

fn opened_maintenance_capability(
    workspace: &Path,
    deadline: std::time::Instant,
) -> MaintainCapability {
    let canonical = workspace.canonicalize().expect("canonical workspace");
    let mut budget = forgeplan_core::constellation::capture::CaptureBudget::until(deadline);
    let root = forgeplan_core::constellation::source_root::OpenedSourceRoot::open_registered(
        &canonical,
        &mut budget,
    )
    .expect("open fixture source root");
    MaintainCapability::from_opened_root(canonical, root).expect("bind fixture source root")
}

fn assert_no_legacy_tables(workspace: &Path) {
    for name in ["artifacts.lance", "relations.lance", "change_log.lance"] {
        let path = workspace.join("lance").join(name);
        assert!(
            !path.try_exists().expect("inspect a legacy table path"),
            "a migrated process must not recreate the retired table {}",
            path.display()
        );
    }
}

fn current(workspace: &Path) -> CurrentDescriptor {
    read_current(&workspace.join("lance"))
        .expect("read a valid CURRENT descriptor")
        .expect("the migrated fixture has a published generation")
}

async fn migrated_workspace(root: &Path, body: &str) -> MigratedWorkspace {
    std::fs::create_dir_all(root).expect("create project root");
    let root = root.canonicalize().expect("canonical project root");
    let workspace = forgeplan_core::workspace::init_workspace(&root, "s1-process-e2e")
        .expect("initialize canonical workspace directories");
    let artifact = workspace.join(ARTIFACT_PATH);
    std::fs::write(&artifact, prd(body, "")).expect("write canonical fixture artifact");

    // This is the existing migrated fixture recipe. Never initialize or open
    // LanceStore: that would create the very legacy tables under observation.
    let deadline = std::time::Instant::now() + FIXTURE_TIMEOUT;
    let capability = opened_maintenance_capability(&workspace, deadline);
    timeout(
        FIXTURE_TIMEOUT,
        maintain_index(&capability, CaptureLimits::default(), deadline),
    )
    .await
    .expect("fixture bootstrap deadline")
    .expect("publish the actual Constellation index");
    assert!(workspace_is_migrated(&workspace));
    assert_no_legacy_tables(&workspace);
    let descriptor = current(&workspace);
    let manifest =
        read_manifest(&workspace.join("lance"), &descriptor).expect("fixture manifest checksum");
    assert_eq!(manifest.source_entries.len(), 1);
    assert_eq!(manifest.source_entries[0].canonical_key, ARTIFACT_ID);

    MigratedWorkspace {
        root,
        workspace,
        artifact,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(model_cache_layout)]
async fn dispatch_prerequisites_cross_real_stdio() {
    let tmp = TempDir::new().expect("isolated dispatch fixture");
    let home = isolated_home(tmp.path());
    let _layout = LayoutOverride::install(home.join("models"));
    let fixture =
        migrated_workspace(&tmp.path().join("project"), "Dispatch process fixture.\n").await;

    let artifacts = [
        (
            "RFC-001",
            "rfc",
            "draft",
            "Cycle alpha",
            "  - target: RFC-002\n    relation: based_on\n",
        ),
        (
            "RFC-002",
            "rfc",
            "draft",
            "Cycle beta",
            "  - target: RFC-001\n    relation: based_on\n",
        ),
        (
            "RFC-003",
            "rfc",
            "draft",
            "Mixed parents",
            "  - target: PRD-001\n    relation: based_on\n  - target: PRD-002\n    relation: refines\n  - target: PRD-003\n    relation: supersedes\n",
        ),
        ("RFC-004", "rfc", "draft", "Runnable control", ""),
        (
            "RFC-005",
            "rfc",
            "draft",
            "Self loop",
            "  - target: RFC-005\n    relation: based_on\n",
        ),
        ("PRD-001", "prd", "active", "Resolved parent", ""),
        ("PRD-002", "prd", "draft", "Unresolved parent one", ""),
        ("PRD-003", "prd", "draft", "Unresolved parent two", ""),
    ];
    for (id, kind, status, title, links) in artifacts {
        let directory = if kind == "rfc" { "rfcs" } else { "prds" };
        let path = fixture.workspace.join(directory).join(format!("{id}.md"));
        std::fs::write(
            path,
            format!(
                "---\nid: {id}\nkind: {kind}\nstatus: {status}\ntitle: {title}\ndepth: tactical\naffected_files: [src/{id}.rs]\n{}---\n\nDispatch process fixture.\n",
                if links.is_empty() { String::new() } else { format!("links:\n{links}") }
            ),
        )
        .expect("write dispatch canonical fixture");
    }
    let deadline = std::time::Instant::now() + FIXTURE_TIMEOUT;
    let capability = opened_maintenance_capability(&fixture.workspace, deadline);
    timeout(
        FIXTURE_TIMEOUT,
        maintain_index(&capability, CaptureLimits::default(), deadline),
    )
    .await
    .expect("dispatch fixture publication deadline")
    .expect("publish dispatch fixture");
    assert!(workspace_is_migrated(&fixture.workspace));

    let process =
        McpProcess::start(&fixture.root, None, None, &home, "dispatch-prerequisites").await;
    let result = process
        .call("forgeplan_dispatch", json!({"agents": 1, "kind": "rfc"}))
        .await;
    assert_eq!(result["candidate_count"], 1);
    assert_eq!(result["blocked_count"], 4);
    assert_eq!(result["buckets"], json!([["RFC-004"]]));
    let serial = result["serial_queue"].as_array().expect("serial queue");
    assert_eq!(serial.len(), 4);
    for (id, reason) in [
        ("RFC-001", "blocked by dependencies: RFC-002"),
        ("RFC-002", "blocked by dependencies: RFC-001"),
        ("RFC-003", "blocked by dependencies: PRD-002, PRD-003"),
        ("RFC-005", "blocked by dependencies: RFC-005"),
    ] {
        assert!(
            serial
                .iter()
                .any(|entry| entry["id"] == id && entry["reason"] == reason),
            "missing exact serial reason for {id}: {serial:?}"
        );
    }
    process.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(model_cache_layout)]
async fn legacy_dispatch_prerequisites_cross_real_stdio() {
    let tmp = TempDir::new().expect("isolated legacy dispatch fixture");
    let home = isolated_home(tmp.path());
    let _layout = LayoutOverride::install(home.join("models"));
    let root = tmp.path().join("legacy project");
    std::fs::create_dir_all(&root).expect("create project root");
    let root = root.canonicalize().expect("canonical project root");
    let workspace = forgeplan_core::workspace::init_workspace(&root, "legacy-dispatch-process")
        .expect("initialize legacy workspace");
    let lock = forgeplan_core::workspace::acquire_workspace_lock(&workspace)
        .await
        .expect("acquire seed lock");
    let store = forgeplan_core::db::store::LanceStore::init_new(&workspace, &lock)
        .await
        .expect("initialize legacy store");

    let artifacts = [
        ("RFC-001", "rfc", "draft", "Cycle alpha"),
        ("RFC-002", "rfc", "draft", "Cycle beta"),
        ("RFC-003", "rfc", "draft", "Mixed parents"),
        ("RFC-004", "rfc", "draft", "Runnable control"),
        ("PRD-001", "prd", "active", "Resolved parent"),
        ("PRD-002", "prd", "draft", "Unresolved parent one"),
        ("PRD-003", "prd", "draft", "Unresolved parent two"),
    ];
    for (id, kind, status, title) in artifacts {
        let directory = if kind == "rfc" { "rfcs" } else { "prds" };
        let links = match id {
            "RFC-001" => "links:\n  - target: RFC-002\n    relation: based_on\n",
            "RFC-002" => "links:\n  - target: RFC-001\n    relation: based_on\n",
            "RFC-003" => {
                "links:\n  - target: PRD-001\n    relation: based_on\n  - target: PRD-002\n    relation: refines\n  - target: PRD-003\n    relation: supersedes\n"
            }
            _ => "",
        };
        let content = format!(
            "---\nid: {id}\nkind: {kind}\nstatus: {status}\ntitle: {title}\ndepth: tactical\naffected_files: [src/{id}.rs]\n{links}---\n\nLegacy dispatch fixture.\n"
        );
        std::fs::write(workspace.join(directory).join(format!("{id}.md")), &content)
            .expect("write legacy artifact Markdown");
        store
            .create_artifact_for_test(
                &lock,
                &forgeplan_core::db::store::NewArtifact {
                    canonical_key: id.to_string(),
                    id: id.to_string(),
                    kind: kind.to_string(),
                    status: status.to_string(),
                    title: title.to_string(),
                    body: content,
                    depth: "tactical".to_string(),
                    author: None,
                    parent_epic: None,
                    valid_until: None,
                    tags: Vec::new(),
                },
            )
            .await
            .expect("seed legacy artifact row");
    }
    for (source, target, relation) in [
        ("RFC-001", "RFC-002", "based_on"),
        ("RFC-002", "RFC-001", "based_on"),
        ("RFC-003", "PRD-001", "based_on"),
        ("RFC-003", "PRD-002", "refines"),
        ("RFC-003", "PRD-003", "supersedes"),
    ] {
        store
            .add_relation_for_test(&lock, source, target, relation)
            .await
            .expect("seed legacy prerequisite");
    }
    drop(store);
    drop(lock);

    assert!(!workspace_is_migrated(&workspace));
    let process =
        McpProcess::start(&root, None, None, &home, "legacy-dispatch-prerequisites").await;
    let result = process
        .call("forgeplan_dispatch", json!({"agents": 1, "kind": "rfc"}))
        .await;
    assert_eq!(result["candidate_count"], 1);
    assert_eq!(result["blocked_count"], 3);
    assert_eq!(result["claimed_count"], 0);
    assert_eq!(result["skipped_parse_errors"], 0);
    assert_eq!(result["buckets"], json!([["RFC-004"]]));
    let serial = result["serial_queue"].as_array().expect("serial queue");
    assert_eq!(serial.len(), 3);
    for (id, reason) in [
        ("RFC-001", "blocked by dependencies: RFC-002"),
        ("RFC-002", "blocked by dependencies: RFC-001"),
        ("RFC-003", "blocked by dependencies: PRD-002, PRD-003"),
    ] {
        assert!(
            serial
                .iter()
                .any(|entry| entry["id"] == id && entry["reason"] == reason),
            "missing exact serial reason for {id}: {serial:?}"
        );
    }
    process.close().await;
}

fn isolated_home(root: &Path) -> PathBuf {
    let home = root.join("child home");
    for relative in ["", "config", "data", "cache", "models"] {
        std::fs::create_dir_all(home.join(relative)).expect("create isolated child home/cache");
    }
    home.canonicalize().expect("canonical isolated child home")
}

/// Pin this process's layout resolution to the cache directory the child
/// process is configured with.
///
/// The fixture publishes and re-reads the workspace *in this process*, while
/// the host under observation is a separate process with its own isolated,
/// empty model cache. Both sides must resolve the same layout. A fixture
/// published under whatever this machine happens to have downloaded carries
/// section rows that the child's capture cannot describe, and the child's own
/// publication is then refused for rows it never wrote.
///
/// The override is process-global, so every test that installs it is
/// serialised. The directory is empty and the child runs offline, so both
/// sides resolve the same "semantic unavailable" layout - and its identity
/// names that directory, so both sides must name the same one.
struct LayoutOverride {
    previous: Option<PathBuf>,
}

impl LayoutOverride {
    fn install(cache_dir: PathBuf) -> Self {
        let previous = forgeplan_core::embed::tokenizer::set_test_layout_cache(Some(cache_dir));
        Self { previous }
    }
}

impl Drop for LayoutOverride {
    fn drop(&mut self) {
        forgeplan_core::embed::tokenizer::set_test_layout_cache(self.previous.take());
    }
}

fn canonical_prose(path: &Path) -> String {
    let raw = std::fs::read_to_string(path).expect("read canonical UTF-8 Markdown");
    parse_frontmatter(&raw)
        .expect("canonical document has valid YAML frontmatter")
        .1
}
fn markdown_snapshot(workspace: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn collect(workspace: &Path, directory: &Path, snapshot: &mut BTreeMap<PathBuf, Vec<u8>>) {
        if !directory.exists() {
            return;
        }
        for entry in std::fs::read_dir(directory).expect("read canonical artifact directory") {
            let path = entry.expect("read canonical artifact entry").path();
            if path.is_dir() {
                collect(workspace, &path, snapshot);
            } else if path.extension().is_some_and(|extension| extension == "md") {
                snapshot.insert(
                    path.strip_prefix(workspace)
                        .expect("artifact path belongs to workspace")
                        .to_path_buf(),
                    std::fs::read(&path).expect("read canonical Markdown bytes"),
                );
            }
        }
    }

    let mut snapshot = BTreeMap::new();
    for name in forgeplan_core::workspace::ARTIFACT_DIRS {
        collect(workspace, &workspace.join(*name), &mut snapshot);
    }
    snapshot
}

#[test]
fn markdown_snapshot_tracks_discovery_add_change_and_remove() {
    let tmp = TempDir::new().expect("isolated discovery snapshot oracle");
    let workspace = tmp.path().join(".forgeplan");
    let baseline = markdown_snapshot(&workspace);
    assert!(
        baseline.is_empty(),
        "fresh oracle workspace has no artifacts"
    );

    let relative_path = Path::new("discovery/snapshot-control.md");
    let path = workspace.join(relative_path);
    let initial = b"---\nid: DISCOVERY-001\nkind: discovery\ntitle: Snapshot control\n---\n\nInitial bytes.\n";
    std::fs::create_dir_all(workspace.join("discovery")).expect("create isolated discovery dir");
    std::fs::write(&path, initial).expect("add isolated discovery Markdown");

    let added = markdown_snapshot(&workspace);
    assert_eq!(
        added.get(relative_path).map(Vec::as_slice),
        Some(initial.as_slice()),
        "snapshot includes added discovery Markdown bytes"
    );
    assert_ne!(
        added, baseline,
        "adding discovery Markdown changes the snapshot"
    );

    let changed_bytes =
        b"---\nid: DISCOVERY-001\nkind: discovery\ntitle: Snapshot control\n---\n\nChanged bytes.\n";
    std::fs::write(&path, changed_bytes).expect("change isolated discovery Markdown");
    let changed = markdown_snapshot(&workspace);
    assert_eq!(
        changed.get(relative_path).map(Vec::as_slice),
        Some(changed_bytes.as_slice()),
        "snapshot includes changed discovery Markdown bytes"
    );
    assert_ne!(
        changed, added,
        "changing discovery Markdown changes the snapshot"
    );

    std::fs::remove_file(&path).expect("remove isolated discovery Markdown");
    let removed = markdown_snapshot(&workspace);
    assert_eq!(
        removed, baseline,
        "removing discovery Markdown restores the baseline snapshot"
    );
}

async fn assert_legacy_write_unchanged(
    workspace: &Path,
    markdown_before: &BTreeMap<PathBuf, Vec<u8>>,
    table_versions_before: &BTreeMap<String, u64>,
    evidence_ledger_before: &Option<Vec<u8>>,
) {
    assert_eq!(
        &markdown_snapshot(workspace),
        markdown_before,
        "a refused migration must not change or add canonical Markdown"
    );
    let table_versions_after =
        forgeplan_core::db::migrate::legacy_table_versions_for_test(&workspace.join("lance"))
            .await
            .expect("read legacy table names and versions");
    assert_eq!(
        &table_versions_after, table_versions_before,
        "a refused migration must not change legacy tables or stage v5 tables"
    );
    let evidence_ledger = forgeplan_core::artifact::id_alloc::id_ledger_path(
        workspace,
        &forgeplan_core::artifact::types::ArtifactKind::EvidencePack,
    );
    let evidence_ledger_after = std::fs::read(evidence_ledger).ok();
    assert_eq!(
        evidence_ledger_after.as_ref(),
        evidence_ledger_before.as_ref(),
        "a refused forgeplan_new must not reserve an evidence id"
    );
    assert!(
        forgeplan_core::db::migrate::read_identity_v5_marker(&workspace.join("lance"))
            .expect("inspect identity-v5 marker")
            .is_none()
    );
    assert!(
        !workspace.join("lance/CURRENT.json").exists(),
        "a refused migration must not publish CURRENT.json"
    );
}

fn atomic_save(path: &Path, contents: &str) {
    let mut replacement = NamedTempFile::new_in(path.parent().expect("artifact parent"))
        .expect("create same-directory editor save");
    replacement
        .write_all(contents.as_bytes())
        .expect("write complete replacement bytes");
    replacement.as_file().sync_all().expect("sync editor save");
    replacement
        .persist(path)
        .expect("atomically replace canonical Markdown");
}

/// Keep rmcp's wire transport, but observe a real exit status on close.
///
/// rmcp 1.7 TokioChildProcess::graceful_shutdown can kill after its internal
/// timeout and still return Ok(()). That is cleanup, not proof of orderly host
/// shutdown. into_inner drops the transport's pipes, delivering EOF, while this
/// adapter retains the child and requires a normal successful exit. Emergency
/// killing is bounded and always reported as a failed close, never as success.
struct ExitCheckedTransport {
    inner: Option<TokioChildProcess>,
    exited: Option<oneshot::Sender<Result<ExitStatus, String>>>,
}

impl Transport<RoleClient> for ExitCheckedTransport {
    type Error = io::Error;

    fn send(
        &mut self,
        item: TxJsonRpcMessage<RoleClient>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        self.inner
            .as_mut()
            .expect("transport remains open")
            .send(item)
    }

    fn receive(&mut self) -> impl Future<Output = Option<RxJsonRpcMessage<RoleClient>>> + Send {
        self.inner
            .as_mut()
            .expect("transport remains open")
            .receive()
    }

    fn close(&mut self) -> impl Future<Output = Result<(), Self::Error>> + Send {
        let transport = self.inner.take();
        let exited = self.exited.take();
        async move {
            let Some(transport) = transport else {
                return Ok(());
            };
            let outcome = match transport.into_inner() {
                Some(mut child) => {
                    let waited = timeout(CHILD_EXIT_TIMEOUT, child.wait()).await;
                    match waited {
                        Ok(Ok(status)) if status.success() => Ok(status),
                        Ok(Ok(status)) => {
                            Err(format!("forgeplan-mcp exited unsuccessfully: {status}"))
                        }
                        waited => {
                            let wait_detail = format!("{waited:?}");
                            let cleanup =
                                timeout(CLEANUP_TIMEOUT, Box::into_pin(child.kill())).await;
                            Err(format!(
                                "forgeplan-mcp did not exit normally after stdin EOF: \
                                 {wait_detail}; emergency kill/reap: {cleanup:?}"
                            ))
                        }
                    }
                }
                None => Err("rmcp lost ownership of the child before shutdown".to_string()),
            };
            let result = match &outcome {
                Ok(_) => Ok(()),
                Err(detail) => Err(io::Error::other(detail.clone())),
            };
            if let Some(exited) = exited {
                // A dropped receiver can only mean the test already failed.
                // The normal close path below requires this report to arrive.
                let _ = exited.send(outcome);
            }
            result
        }
    }
}

struct McpProcess {
    client: RunningService<RoleClient, ()>,
    exited: oneshot::Receiver<Result<ExitStatus, String>>,
    stderr: PathBuf,
}

fn stderr_text(path: &Path) -> String {
    std::fs::read_to_string(path)
        .unwrap_or_else(|error| format!("cannot read child stderr {}: {error}", path.display()))
}

impl McpProcess {
    async fn start(
        cwd: &Path,
        explicit_workspace: Option<&Path>,
        env_workspace: Option<&Path>,
        home: &Path,
        label: &str,
    ) -> Self {
        let binary = Path::new(env!("CARGO_BIN_EXE_forgeplan-mcp"));
        assert!(
            binary.is_file(),
            "required Cargo-built standalone MCP binary is missing: {}",
            binary.display()
        );
        let stderr = home.join(format!("{label}.stderr.log"));
        let log = std::fs::File::create(&stderr).expect("create child stderr log");
        let mut command = Command::new(binary);
        command
            .current_dir(cwd)
            .kill_on_drop(true)
            .env_remove("FORGEPLAN_WORKSPACE")
            .env_remove("FORGEPLAN_DISABLE_WORKTREE_DETECT")
            .env_remove("FORGEPLAN_EMBEDDING_MODEL")
            // Unix: `dirs::home_dir()` reads `$HOME` before the password
            // database, so these two lines redirect the child's global home
            // (activity journal, registry, config) into the fixture.
            // Windows: `dirs-sys` 0.5 resolves the profile with
            // `SHGetKnownFolderPath(FOLDERID_Profile)` and ignores both
            // variables, so the redirect does NOT isolate the child there.
            // That platform gap is reported, not hidden behind a production
            // home override (forbidden) or a skipped test.
            .env("HOME", home)
            .env("USERPROFILE", home)
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env("XDG_DATA_HOME", home.join("data"))
            .env("XDG_CACHE_HOME", home.join("cache"))
            .env("FORGEPLAN_MODEL_CACHE", home.join("models"))
            .env("HF_HOME", home.join("cache/huggingface"))
            .env("HF_HUB_OFFLINE", "1")
            .env("TRANSFORMERS_OFFLINE", "1")
            .env("RUST_LOG", "warn");
        if let Some(workspace) = env_workspace {
            command.env("FORGEPLAN_WORKSPACE", workspace);
        }
        if let Some(workspace) = explicit_workspace {
            // Supported by the standalone entrypoint. No --profile flags are
            // passed: this process is the full MCP server, not the CLI.
            command.arg("--workspace").arg(workspace);
        }
        let (transport, _) = TokioChildProcess::builder(command)
            .stderr(Stdio::from(log))
            .spawn()
            .unwrap_or_else(|error| {
                panic!(
                    "spawn {}: {error}; stderr={}",
                    binary.display(),
                    stderr_text(&stderr)
                )
            });
        let (exited_tx, exited) = oneshot::channel();
        let transport = ExitCheckedTransport {
            inner: Some(transport),
            exited: Some(exited_tx),
        };
        let initialized = match timeout(RPC_TIMEOUT, ().serve(transport)).await {
            Ok(initialized) => initialized,
            Err(error) => panic!(
                "initialize deadline: {error}; stderr={}",
                stderr_text(&stderr)
            ),
        };
        let client = initialized.unwrap_or_else(|error| {
            panic!(
                "MCP initialize failed: {error}; stderr={}",
                stderr_text(&stderr)
            )
        });
        Self {
            client,
            exited,
            stderr,
        }
    }

    async fn call_raw(&self, name: &'static str, arguments: Value) -> rmcp::model::CallToolResult {
        let arguments = arguments
            .as_object()
            .expect("object tool arguments")
            .clone();
        timeout(
            RPC_TIMEOUT,
            self.client
                .peer()
                .call_tool(CallToolRequestParams::new(name).with_arguments(arguments)),
        )
        .await
        .expect("tool call deadline")
        .expect("tool RPC")
    }

    async fn call(&self, name: &'static str, arguments: Value) -> Value {
        let result = self.call_raw(name, arguments).await;
        let texts: Vec<&str> = result
            .content
            .iter()
            .filter_map(|content| match content {
                ContentBlock::Text(text) => Some(text.text.as_str()),
                _ => None,
            })
            .collect();
        assert_ne!(
            result.is_error,
            Some(true),
            "{name} returned a tool error: {texts:?}; stderr={}",
            stderr_text(&self.stderr)
        );
        assert_eq!(
            texts.len(),
            1,
            "{name} must return one JSON text DTO, got {result:?}; stderr={}",
            stderr_text(&self.stderr)
        );
        let payload: Value = serde_json::from_str(texts[0]).unwrap_or_else(|error| {
            panic!(
                "{name} returned invalid JSON: {error}; text={:?}; stderr={}",
                texts[0],
                stderr_text(&self.stderr)
            )
        });
        assert!(
            payload.is_object(),
            "{name} response must be a JSON object: {payload}"
        );
        payload
    }

    async fn assert_get_matches_file(&self, artifact: &Path, workspace: Option<&Path>) -> Value {
        self.assert_get_matches_file_for_id(ARTIFACT_ID, artifact, workspace)
            .await
    }

    async fn assert_get_matches_file_for_id(
        &self,
        id: &str,
        artifact: &Path,
        workspace: Option<&Path>,
    ) -> Value {
        let mut arguments = json!({ "id": id });
        if let Some(workspace) = workspace {
            arguments["workspace"] = json!(workspace);
        }
        let payload = self.call("forgeplan_get", arguments).await;
        let raw =
            std::fs::read_to_string(artifact).expect("read canonical bytes after the response");
        let (_, expected_body) = forgeplan_core::artifact::frontmatter::parse_frontmatter(&raw)
            .expect("parse the canonical document body");
        assert_eq!(payload["id"], id);
        assert_eq!(
            payload.get("maintenance_pending"),
            None,
            "a normal persisted read must not claim maintenance is pending: {payload}"
        );
        assert_eq!(
            payload["body"].as_str(),
            Some(expected_body.as_str()),
            "the real MCP get must return the canonical body, not an older \
             projection; payload={payload}; stderr={}",
            stderr_text(&self.stderr)
        );
        payload
    }

    async fn close(self) {
        let Self {
            client,
            exited,
            stderr,
        } = self;
        let reason = timeout(CLIENT_CLOSE_TIMEOUT, client.cancel())
            .await
            .unwrap_or_else(|error| {
                panic!(
                    "MCP client close deadline: {error}; stderr={}",
                    stderr_text(&stderr)
                )
            })
            .unwrap_or_else(|error| {
                panic!(
                    "MCP client task failed on close: {error}; stderr={}",
                    stderr_text(&stderr)
                )
            });
        assert!(
            matches!(reason, QuitReason::Cancelled),
            "the live client must close by cancellation, not an earlier transport failure: \
             {reason:?}; stderr={}",
            stderr_text(&stderr)
        );
        let status = timeout(CLEANUP_TIMEOUT, exited)
            .await
            .unwrap_or_else(|error| {
                panic!(
                    "no child exit report before deadline: {error}; stderr={}",
                    stderr_text(&stderr)
                )
            })
            .unwrap_or_else(|error| {
                panic!(
                    "child exit report was lost: {error}; stderr={}",
                    stderr_text(&stderr)
                )
            })
            .unwrap_or_else(|error| {
                panic!(
                    "child did not shut down orderly: {error}; stderr={}",
                    stderr_text(&stderr)
                )
            });
        assert_eq!(
            status.code(),
            Some(0),
            "child stderr={}",
            stderr_text(&stderr)
        );
    }
}

#[derive(Debug)]
struct ExpectedPublication {
    source_set_digest: String,
    config_digest: String,
    // Only source identity/digests are compared. A fresh read-only capture
    // deliberately does not invent the publisher's incarnation/job counters.
    sources: Vec<(String, String, String)>,
}

async fn expected_publication(workspace: &Path) -> ExpectedPublication {
    let captured = timeout(
        FIXTURE_TIMEOUT,
        capture_source(&CaptureRequest::new(workspace), CaptureLimits::default()),
    )
    .await
    .expect("read-only expected capture deadline")
    .expect("capture exact canonical bytes without publishing");
    assert!(captured.confirmed && captured.coverage.is_complete());
    let mut sources: Vec<_> = captured
        .entries
        .iter()
        .map(|entry| {
            (
                entry.canonical_key.clone(),
                entry.relative_path.clone(),
                entry.source_digest.clone(),
            )
        })
        .collect();
    sources.sort();
    ExpectedPublication {
        source_set_digest: captured.source_set_digest,
        config_digest: captured.config_digest,
        sources,
    }
}

async fn wait_for_publication(
    process: &McpProcess,
    workspace: &Path,
    expected: &ExpectedPublication,
) -> CurrentDescriptor {
    let index_root = workspace.join("lance");
    let mut last = None;
    let published = timeout(PUBLICATION_TIMEOUT, async {
        loop {
            let descriptor = read_current(&index_root).unwrap_or_else(|error| {
                panic!(
                    "host published an unreadable CURRENT: {error}; stderr={}",
                    stderr_text(&process.stderr)
                )
            });
            last = descriptor.clone();
            if let Some(descriptor) = descriptor
                && descriptor.source_set_digest == expected.source_set_digest
                && descriptor.config_digest == expected.config_digest
            {
                let manifest = read_manifest(&index_root, &descriptor).unwrap_or_else(|error| {
                    panic!(
                        "host publication has no valid checksummed manifest: {error}; stderr={}",
                        stderr_text(&process.stderr)
                    )
                });
                assert_eq!(manifest.generation_id, descriptor.generation_id);
                assert_eq!(manifest.source_set_digest, expected.source_set_digest);
                assert_eq!(manifest.config_digest, expected.config_digest);
                assert!(manifest.coverage.is_complete());
                let mut actual: Vec<_> = manifest
                    .source_entries
                    .into_iter()
                    .map(|entry| {
                        (
                            entry.canonical_key,
                            entry.relative_path,
                            entry.source_digest,
                        )
                    })
                    .collect();
                actual.sort();
                assert_eq!(
                    actual, expected.sources,
                    "manifest must describe the new canonical bytes"
                );
                assert_no_legacy_tables(workspace);
                return descriptor;
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await;
    published.unwrap_or_else(|error| {
        panic!(
            "the retained host did not publish the expected canonical source set: \
             {error}; expected={expected:?}; last_CURRENT={last:?}; stderr={}",
            stderr_text(&process.stderr)
        )
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(model_cache_layout)]
async fn migrated_update_get_crosses_real_stdio_and_survives_orderly_process_restart() {
    let tmp = TempDir::new().expect("isolated process fixture");
    let home = isolated_home(tmp.path());
    let _layout = LayoutOverride::install(home.join("models"));
    let fixture = migrated_workspace(&tmp.path().join("project"), "Original process body.\n").await;
    let before = current(&fixture.workspace);
    let process = McpProcess::start(&fixture.root, None, None, &home, "update-first").await;
    process
        .assert_get_matches_file(&fixture.artifact, None)
        .await;
    let replacement =
        "## Summary\n\nS1 STDIO canonical marker: кириллица, \"quotes\", and \\slashes.\n";

    let updated = process
        .call(
            "forgeplan_update",
            json!({
                "id": ARTIFACT_ID,
                "body": replacement,
            }),
        )
        .await;
    assert_eq!(updated["id"], ARTIFACT_ID);
    assert_eq!(updated["status"], "draft");
    assert_eq!(
        updated["index_pending"], true,
        "an unacknowledged runtime handoff is still pending: {updated}"
    );
    assert_eq!(canonical_prose(&fixture.artifact), replacement);
    process
        .assert_get_matches_file(&fixture.artifact, None)
        .await;
    assert_no_legacy_tables(&fixture.workspace);

    // A fresh get alone could use an ephemeral capture while a dropped host
    // never publishes. CURRENT must independently converge to the new bytes.
    let expected = expected_publication(&fixture.workspace).await;
    assert_ne!(before.source_set_digest, expected.source_set_digest);
    let after = wait_for_publication(&process, &fixture.workspace, &expected).await;
    assert_ne!(before.generation_id, after.generation_id);
    process.close().await;
    assert_no_legacy_tables(&fixture.workspace);
    let canonical = std::fs::read(&fixture.artifact).expect("committed canonical bytes");

    let restarted = McpProcess::start(&fixture.root, None, None, &home, "update-restarted").await;
    restarted
        .assert_get_matches_file(&fixture.artifact, None)
        .await;
    wait_for_publication(&restarted, &fixture.workspace, &expected).await;
    restarted.close().await;
    assert_eq!(
        std::fs::read(&fixture.artifact).expect("canonical bytes after restart"),
        canonical
    );
    assert_no_legacy_tables(&fixture.workspace);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(model_cache_layout)]
async fn update_assignment_conflict_with_title_is_atomic_over_real_stdio() {
    let tmp = TempDir::new().expect("isolated assignment update fixture");
    let home = isolated_home(tmp.path());
    let _layout = LayoutOverride::install(home.join("models"));
    let fixture = migrated_workspace(&tmp.path().join("project"), "Original body.\n").await;
    let process = McpProcess::start(&fixture.root, None, None, &home, "assignment-conflict").await;

    let document_with_inner_assignment = prd(
        "---\nassigned_number: 901\npredicted_number: 901\n---\n\nOriginal body.\n",
        "",
    );
    atomic_save(&fixture.artifact, &document_with_inner_assignment);
    let bytes_before = std::fs::read(&fixture.artifact).expect("read assigned canonical document");
    let markdown_before = markdown_snapshot(&fixture.workspace);
    let incoming = "---\nassigned_number: 902\npredicted_number: 902\n---\n\nRejected body.\n";

    let result = process
        .call_raw(
            "forgeplan_update",
            json!({
                "id": ARTIFACT_ID,
                "title": "Must not be committed",
                "body": incoming,
            }),
        )
        .await;
    assert_eq!(result.is_error, Some(true));
    let response = result
        .content
        .iter()
        .find_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .expect("assignment refusal text");
    assert!(response.contains("assigned_number"), "{response}");
    assert!(!response.contains("Rejected body."), "{response}");
    assert!(
        !response.contains(&fixture.workspace.display().to_string()),
        "{response}"
    );
    assert_eq!(
        std::fs::read(&fixture.artifact).expect("canonical bytes after refusal"),
        bytes_before,
        "combined title/body refusal must leave the canonical file unchanged"
    );
    assert_eq!(
        markdown_snapshot(&fixture.workspace),
        markdown_before,
        "combined title/body refusal must not rename or otherwise change Markdown files"
    );

    let exact_prose = "Exact owned prose survives both full-document updates.\n";
    let null_inner_block = format!(
        "---\ncontext: assignment-roundtrip\nassigned_number: null\npredicted_number: null\n---\n\n{exact_prose}"
    );
    let mut full_document = prd(
        &null_inner_block,
        "assigned_number: 74\npredicted_number: 74\n",
    );
    atomic_save(&fixture.artifact, &full_document);
    for round in 1..=2 {
        let updated = process
            .call(
                "forgeplan_update",
                json!({
                    "id": ARTIFACT_ID,
                    "body": full_document.as_str(),
                }),
            )
            .await;
        assert_eq!(updated["id"], ARTIFACT_ID, "roundtrip {round}: {updated}");

        let persisted =
            std::fs::read_to_string(&fixture.artifact).expect("read roundtripped canonical file");
        let (outer, body) = parse_frontmatter(&persisted).expect("parse outer metadata block");
        let (inner, prose) = parse_frontmatter(&body).expect("parse physical inner metadata block");
        for field in ["assigned_number", "predicted_number"] {
            assert_eq!(
                outer.get(field).and_then(|value| value.as_i64()),
                Some(74),
                "roundtrip {round}: outer-owned {field} must stay concrete"
            );
            assert!(
                inner.get(field).is_some_and(|value| value.is_null()),
                "roundtrip {round}: inner-owned {field} must remain an explicit null"
            );
        }
        assert_eq!(
            inner.get("context").and_then(|value| value.as_str()),
            Some("assignment-roundtrip"),
            "roundtrip {round}: the inner block's context must stay with its owner"
        );
        assert_eq!(
            prose, exact_prose,
            "roundtrip {round} must preserve exact prose and contain no third metadata block"
        );
        full_document = persisted;
    }
    assert_no_legacy_tables(&fixture.workspace);
    process.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(model_cache_layout)]
async fn standalone_workspace_flag_routes_from_other_cwd_and_request_workspace_still_overrides() {
    let tmp = TempDir::new().expect("isolated routing fixture");
    let home = isolated_home(tmp.path());
    let _layout = LayoutOverride::install(home.join("models"));
    let x = migrated_workspace(&tmp.path().join("launch X"), "Only launch workspace X.\n").await;
    let y = migrated_workspace(
        &tmp.path().join("selected Y"),
        "Only selected workspace Y.\n",
    )
    .await;
    let x_before = std::fs::read(&x.artifact).expect("X canonical before startup");
    let x_generation = current(&x.workspace);
    let y_generation = current(&y.workspace);
    let process = McpProcess::start(&x.root, Some(&y.root), None, &home, "explicit-routing").await;

    process.assert_get_matches_file(&y.artifact, None).await;
    let y_body = "## Summary\n\nDefault requests commit to Y, not the launch cwd X.\n";
    let updated_y = process
        .call(
            "forgeplan_update",
            json!({
                "id": ARTIFACT_ID,
                "body": y_body,
            }),
        )
        .await;
    assert_eq!(updated_y["id"], ARTIFACT_ID);
    assert_eq!(canonical_prose(&y.artifact), y_body);
    process.assert_get_matches_file(&y.artifact, None).await;
    let expected_y = expected_publication(&y.workspace).await;
    let y_published = wait_for_publication(&process, &y.workspace, &expected_y).await;
    assert_ne!(y_published.generation_id, y_generation.generation_id);
    assert_eq!(
        std::fs::read(&x.artifact).expect("untouched X canonical"),
        x_before
    );
    assert_eq!(
        current(&x.workspace),
        x_generation,
        "the Y host must not publish into launch workspace X"
    );
    assert_no_legacy_tables(&x.workspace);
    assert_no_legacy_tables(&y.workspace);

    let y_before_override = std::fs::read(&y.artifact).expect("Y before explicit request");
    process
        .assert_get_matches_file(&x.artifact, Some(&x.root))
        .await;
    let x_body = "## Summary\n\nA request-level workspace explicitly selects X.\n";
    let updated_x = process
        .call(
            "forgeplan_update",
            json!({
                "id": ARTIFACT_ID,
                "body": x_body,
                "workspace": x.root,
            }),
        )
        .await;
    assert_eq!(updated_x["id"], ARTIFACT_ID);
    assert_eq!(canonical_prose(&x.artifact), x_body);
    process
        .assert_get_matches_file(&x.artifact, Some(&x.root))
        .await;
    let expected_x = expected_publication(&x.workspace).await;
    let x_published = wait_for_publication(&process, &x.workspace, &expected_x).await;
    assert_ne!(x_published.generation_id, x_generation.generation_id);
    assert_eq!(
        std::fs::read(&y.artifact).expect("Y after explicit request"),
        y_before_override
    );
    process.assert_get_matches_file(&y.artifact, None).await;
    process.close().await;
    assert_no_legacy_tables(&x.workspace);
    assert_no_legacy_tables(&y.workspace);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(model_cache_layout)]
async fn migrated_host_outlives_startup_publishes_editor_saves_and_reconciles_after_restart() {
    let tmp = TempDir::new().expect("isolated retained-host fixture");
    let home = isolated_home(tmp.path());
    let _layout = LayoutOverride::install(home.join("models"));
    let fixture =
        migrated_workspace(&tmp.path().join("project"), "Published before launch.\n").await;
    let original = current(&fixture.workspace);
    let notes = fixture.workspace.join("notes");
    std::fs::remove_file(notes.join(".gitkeep")).expect("remove fixture directory placeholder");
    std::fs::remove_dir(&notes).expect("the notes directory must not exist at server startup");

    // Startup must reconcile edits made while there was no server. Waiting on
    // CURRENT (not get) also establishes that the child host actually started.
    atomic_save(
        &fixture.artifact,
        &prd("Changed before server startup.\n", ""),
    );
    let startup_expected = expected_publication(&fixture.workspace).await;
    let process = McpProcess::start(&fixture.root, None, None, &home, "host-first").await;
    let startup = wait_for_publication(&process, &fixture.workspace, &startup_expected).await;
    assert_ne!(startup.generation_id, original.generation_id);

    // The host must discover an artifact directory created after startup,
    // not only edits to files in its initial watch set.
    let note = notes.join("NOTE-902-lagoon.md");
    std::fs::create_dir(&notes).expect("create a new artifact directory after startup");
    atomic_save(
        &note,
        "---\nid: NOTE-902\nkind: note\nstatus: draft\ntitle: Lagoon process observation\ndepth: tactical\n---\n\n## Observation\n\nlagoonuniquemarker is present only in the new note.\n",
    );
    atomic_save(
        &fixture.artifact,
        &prd(
            "## Summary\n\nEditor save after startup links the newly discovered observation.\n",
            "links:\n  - target: NOTE-902\n    relation: based_on\n",
        ),
    );
    let saved_expected = expected_publication(&fixture.workspace).await;
    assert_eq!(saved_expected.sources.len(), 2);
    let saved = wait_for_publication(&process, &fixture.workspace, &saved_expected).await;
    assert_ne!(saved.generation_id, startup.generation_id);
    let got = process
        .assert_get_matches_file(&fixture.artifact, None)
        .await;
    assert_eq!(
        got["links"]["outbound"],
        json!([
            { "target": "NOTE-902", "relation": "based_on" }
        ])
    );
    let note_got = process
        .call("forgeplan_get", json!({ "id": "NOTE-902" }))
        .await;
    let note_raw = std::fs::read_to_string(&note).expect("new note canonical bytes");
    let (_, note_body) = parse_frontmatter(&note_raw).expect("parse the note canonical body");
    assert_eq!(note_got["id"], "NOTE-902");
    assert_eq!(
        note_got["body"].as_str(),
        Some(note_body.as_str()),
        "the real MCP get must return the canonical note body, not an older projection; payload={note_got}"
    );

    // The child has its own empty model cache. A smart read must still return
    // the fresh lexical hit and state explicitly that semantics did not run.
    let searched = process
        .call(
            "forgeplan_search",
            json!({
                "query": "lagoonuniquemarker",
                "mode": "smart",
                "no_expand": true,
                "limit": 10,
            }),
        )
        .await;
    assert_eq!(searched["coverage"]["lexical"], true);
    assert_eq!(searched["coverage"]["semantic"], false);
    let hits = searched["results"].as_array().expect("search result array");
    assert_eq!(
        hits.len(),
        1,
        "only the new observation contains the lexical marker: {searched}"
    );
    assert_eq!(hits[0]["id"], "NOTE-902");
    assert_eq!(searched["total"], 1);
    process.close().await;
    assert_no_legacy_tables(&fixture.workspace);

    // With the OS process gone, a read-only capture can see offline edits but
    // cannot publish them. The NEXT server must perform startup reconciliation.
    let stopped = current(&fixture.workspace);
    atomic_save(
        &fixture.artifact,
        &prd("Saved while the server was stopped.\n", ""),
    );
    let offline_expected = expected_publication(&fixture.workspace).await;
    assert_ne!(
        offline_expected.source_set_digest,
        stopped.source_set_digest
    );
    assert_eq!(
        current(&fixture.workspace),
        stopped,
        "read-only capture must not secretly maintain an index"
    );
    let restarted = McpProcess::start(&fixture.root, None, None, &home, "host-restarted").await;
    let recovered = wait_for_publication(&restarted, &fixture.workspace, &offline_expected).await;
    assert_ne!(recovered.generation_id, stopped.generation_id);
    let got = restarted
        .assert_get_matches_file(&fixture.artifact, None)
        .await;
    assert_eq!(
        canonical_prose(&fixture.artifact),
        "Saved while the server was stopped.\n"
    );
    assert_eq!(
        got["links"]["outbound"],
        json!([]),
        "restart must not resurrect the old edge"
    );
    restarted.close().await;
    assert_no_legacy_tables(&fixture.workspace);
}

const MCP_LIFECYCLE_LOOKALIKE_BODY: &str =
    "---\nid: NOTE-001\nkind: note\nstatus: draft\n---\n\n# Repro\n\nBody via MCP.\n";
const MCP_SLUGLESS_LOOKALIKE_BODY: &str =
    "---\nid: NOTE-002\nkind: note\nstatus: draft\n---\n\n# Slugless control.\n";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(model_cache_layout)]
async fn body_replacement_cannot_change_lifecycle_from_leading_yaml_over_stdio() {
    let tmp = TempDir::new().expect("isolated lifecycle update fixtures");
    let home = isolated_home(tmp.path());
    let _layout = LayoutOverride::install(home.join("models"));

    let migrated_root = tmp.path().join("migrated");
    std::fs::create_dir_all(&migrated_root).expect("create migrated project root");
    let migrated_root = migrated_root
        .canonicalize()
        .expect("canonical migrated root");
    let migrated_workspace =
        forgeplan_core::workspace::init_workspace(&migrated_root, "s1-lifecycle-regression")
            .expect("initialize migrated lifecycle fixture");
    let migrated_artifact = migrated_workspace.join("notes/NOTE-001-repro.md");
    let migrated_source = "---\nid: NOTE-001\nkind: note\nstatus: active\ntitle: Repro note\ndepth: tactical\nslug: note-repro\n---\n\nOriginal body.\n";
    std::fs::write(&migrated_artifact, migrated_source).expect("write active slugged note");
    let slugless_artifact = migrated_workspace.join("notes/NOTE-002-slugless.md");
    let slugless_source = "---\nid: NOTE-002\nkind: note\nstatus: active\ntitle: Slugless control\ndepth: tactical\n---\n\nOriginal slugless body.\n";
    std::fs::write(&slugless_artifact, slugless_source).expect("write active slugless note");
    let deadline = std::time::Instant::now() + FIXTURE_TIMEOUT;
    let capability = opened_maintenance_capability(&migrated_workspace, deadline);
    timeout(
        FIXTURE_TIMEOUT,
        maintain_index(&capability, CaptureLimits::default(), deadline),
    )
    .await
    .expect("publish active migrated fixture")
    .expect("publish active migrated fixture source");

    let migrated_process =
        McpProcess::start(&migrated_root, None, None, &home, "mcp-status-migrated").await;
    let migrated_update = migrated_process
        .call(
            "forgeplan_update",
            json!({ "id": "NOTE-001", "body": MCP_LIFECYCLE_LOOKALIKE_BODY }),
        )
        .await;
    assert_eq!(migrated_update["id"], "NOTE-001", "{migrated_update}");
    assert_eq!(migrated_update["status"], "active", "{migrated_update}");
    let migrated_saved =
        std::fs::read_to_string(&migrated_artifact).expect("read migrated updated note");
    let (migrated_outer, _) =
        parse_frontmatter(&migrated_saved).expect("parse migrated outer metadata");
    assert_eq!(
        migrated_outer
            .get("status")
            .and_then(serde_yaml::Value::as_str),
        Some("active"),
        "canonical outer status must remain active"
    );
    assert_eq!(
        canonical_prose(&migrated_artifact),
        MCP_LIFECYCLE_LOOKALIKE_BODY,
        "the exact issue payload must remain the literal body"
    );
    let migrated_fresh = migrated_process
        .assert_get_matches_file_for_id("NOTE-001", &migrated_artifact, None)
        .await;
    assert_eq!(migrated_fresh["status"], "active", "{migrated_fresh}");

    let slugless_update = migrated_process
        .call(
            "forgeplan_update",
            json!({ "id": "NOTE-002", "body": MCP_SLUGLESS_LOOKALIKE_BODY }),
        )
        .await;
    assert_eq!(slugless_update["id"], "NOTE-002", "{slugless_update}");
    assert_eq!(slugless_update["status"], "active", "{slugless_update}");
    let slugless_saved =
        std::fs::read_to_string(&slugless_artifact).expect("read updated slugless note");
    let (slugless_outer, _) =
        parse_frontmatter(&slugless_saved).expect("parse slugless outer metadata");
    assert_eq!(
        slugless_outer
            .get("status")
            .and_then(serde_yaml::Value::as_str),
        Some("active")
    );
    assert_eq!(
        canonical_prose(&slugless_artifact),
        MCP_SLUGLESS_LOOKALIKE_BODY,
        "bare lifecycle YAML on a slugless note remains literal body content"
    );
    let slugless_fresh = migrated_process
        .assert_get_matches_file_for_id("NOTE-002", &slugless_artifact, None)
        .await;
    assert_eq!(slugless_fresh["status"], "active", "{slugless_fresh}");
    migrated_process.close().await;

    let legacy_workspace = forgeplan_core::db::migrate::populated_identity_v4_workspace_for_test(
        &tmp.path().join("legacy"),
    )
    .await
    .expect("populate legacy fixture");
    let legacy_root = legacy_workspace.parent().expect("legacy project root");
    let seed_process =
        McpProcess::start(legacy_root, None, None, &home, "mcp-status-legacy-seed").await;
    let created = seed_process
        .call(
            "forgeplan_new",
            json!({ "kind": "note", "title": "Repro note" }),
        )
        .await;
    assert_eq!(created["id"], "NOTE-001", "{created}");
    seed_process.close().await;

    let legacy_artifact =
        forgeplan_core::artifact::store::resolve_artifact_path(&legacy_workspace, "NOTE-001")
            .await
            .expect("created legacy note exists");
    let legacy_lock = forgeplan_core::workspace::lock::acquire_workspace_lock(&legacy_workspace)
        .await
        .expect("lock legacy fixture");
    let legacy_store =
        forgeplan_core::db::store::LanceStore::open_for_write(&legacy_workspace, &legacy_lock)
            .await
            .expect("open legacy fixture store");
    let legacy_ctx = forgeplan_core::projection::MutationContext::new(
        &legacy_workspace,
        &legacy_lock,
        Some(&legacy_store),
    );
    forgeplan_core::projection::update_metadata_with_projection(
        &legacy_ctx,
        "NOTE-001",
        Some("active"),
        None,
    )
    .await
    .expect("set legacy note status");
    drop(legacy_store);
    drop(legacy_lock);
    let legacy_before = std::fs::read_to_string(&legacy_artifact).expect("read active legacy note");
    let (legacy_before_outer, _) =
        parse_frontmatter(&legacy_before).expect("parse active legacy metadata");

    let legacy_process =
        McpProcess::start(legacy_root, None, None, &home, "mcp-status-legacy-update").await;
    let legacy_update = legacy_process
        .call(
            "forgeplan_update",
            json!({ "id": "NOTE-001", "body": MCP_LIFECYCLE_LOOKALIKE_BODY }),
        )
        .await;
    assert_eq!(legacy_update["id"], "NOTE-001", "{legacy_update}");
    assert_eq!(legacy_update["status"], "active", "{legacy_update}");
    let legacy_saved = std::fs::read_to_string(&legacy_artifact).expect("read legacy updated note");
    let (legacy_outer, legacy_body) =
        parse_frontmatter(&legacy_saved).expect("parse legacy outer metadata");
    assert_eq!(
        legacy_outer
            .get("status")
            .and_then(serde_yaml::Value::as_str),
        Some("active"),
        "legacy canonical outer status must remain active"
    );
    for key in ["assigned_number", "predicted_number", "slug"] {
        assert_eq!(
            legacy_outer.get(key),
            legacy_before_outer.get(key),
            "legacy update must preserve outer {key}"
        );
    }
    let (_, legacy_prose) = parse_frontmatter(&legacy_body).expect("parse legacy body metadata");
    assert_eq!(
        legacy_prose, "# Repro\n\nBody via MCP.\n",
        "legacy update must preserve the exact user prose"
    );
    let legacy_fresh = legacy_process
        .assert_get_matches_file_for_id("NOTE-001", &legacy_artifact, None)
        .await;
    assert_eq!(legacy_fresh["status"], "active", "{legacy_fresh}");
    legacy_process.close().await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(model_cache_layout)]
async fn legacy_write_preparation_body_mismatch_surfaces_safe_diagnostic_over_stdio() {
    let tmp = TempDir::new().expect("isolated v4 legacy fixture");
    let home = isolated_home(tmp.path());
    let _layout = LayoutOverride::install(home.join("models"));
    let workspace =
        forgeplan_core::db::migrate::populated_identity_v4_workspace_for_test(tmp.path())
            .await
            .expect("populate real v4 tables");
    let root = workspace.parent().expect("project root");
    let rfc = workspace.join("rfcs/RFC-001-design.md");
    let changed = std::fs::read_to_string(&rfc)
        .expect("read seeded UTF-8 RFC")
        .replace("Design body.", "Canonical body secret marker.");
    std::fs::write(&rfc, changed.as_bytes()).expect("introduce source/index mismatch");
    let before_prd =
        std::fs::read(workspace.join("prds/PRD-001-auth.md")).expect("read unchanged PRD");
    let markdown_before = markdown_snapshot(&workspace);
    let table_versions_before =
        forgeplan_core::db::migrate::legacy_table_versions_for_test(&workspace.join("lance"))
            .await
            .expect("snapshot v4 table names and versions");
    assert_eq!(
        table_versions_before
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        vec!["artifacts", "evidence", "relations"]
    );
    let evidence_ledger = forgeplan_core::artifact::id_alloc::id_ledger_path(
        &workspace,
        &forgeplan_core::artifact::types::ArtifactKind::EvidencePack,
    );
    let ledger_before = std::fs::read(&evidence_ledger).ok();
    let process = McpProcess::start(root, None, None, &home, "legacy-mismatch").await;

    let listed = process
        .call("forgeplan_list", json!({ "kind": "rfc" }))
        .await;
    assert_eq!(listed["artifacts"][0]["id"], "RFC-001");
    let result = process
        .call_raw(
            "forgeplan_new",
            json!({
                "kind": "evidence",
                "title": "Diagnostic regression",
                "parent_id": "RFC-001",
                "workspace": root,
            }),
        )
        .await;
    assert_eq!(result.is_error, Some(true));
    let texts: Vec<_> = result
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(texts.len(), 1);
    let response = texts[0];
    assert!(response.contains("legacy_markdown_mismatch"), "{response}");
    assert!(response.contains("RFC-001"), "{response}");
    assert!(response.contains("body"), "{response}");
    assert!(response.contains("do not overwrite"), "{response}");
    assert!(
        !response.contains("Canonical body secret marker"),
        "{response}"
    );
    assert!(!response.contains("Design body."), "{response}");
    assert!(!response.contains(": :"), "{response}");
    assert_legacy_write_unchanged(
        &workspace,
        &markdown_before,
        &table_versions_before,
        &ledger_before,
    )
    .await;

    let score = process
        .call_raw(
            "forgeplan_score",
            json!({ "id": "PRD-001", "workspace": root }),
        )
        .await;
    assert_eq!(score.is_error, Some(true));
    let score_text = score
        .content
        .iter()
        .find_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .expect("score error text");
    assert!(score_text.contains("RFC-001"), "{score_text}");
    assert!(score_text.contains("body"), "{score_text}");
    assert!(!score_text.contains("PRD-001"), "{score_text}");
    assert_legacy_write_unchanged(
        &workspace,
        &markdown_before,
        &table_versions_before,
        &ledger_before,
    )
    .await;

    let import_data = json!({
        "artifacts": [{
            "id": "NOTE-002",
            "canonical_key": "note-import-diagnostic",
            "kind": "note",
            "title": "Import diagnostic",
            "body": "Must not import."
        }],
        "relations": []
    })
    .to_string();
    let import = process
        .call_raw(
            "forgeplan_import",
            json!({
                "data": import_data,
                "force": false,
                "workspace": root
            }),
        )
        .await;
    assert_eq!(import.is_error, Some(true));
    let import_text = import
        .content
        .iter()
        .find_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .expect("import error text");
    assert!(import_text.contains("RFC-001"), "{import_text}");
    assert!(import_text.contains("body"), "{import_text}");
    assert!(!import_text.contains("NOTE-002"), "{import_text}");
    assert_legacy_write_unchanged(
        &workspace,
        &markdown_before,
        &table_versions_before,
        &ledger_before,
    )
    .await;

    assert_eq!(
        std::fs::read(&rfc).expect("RFC remains unchanged after refusal"),
        changed.as_bytes()
    );
    assert_eq!(
        std::fs::read(workspace.join("prds/PRD-001-auth.md")).expect("PRD remains unchanged"),
        before_prd
    );
    assert!(
        forgeplan_core::db::migrate::read_identity_v5_marker(&workspace.join("lance"))
            .expect("inspect marker")
            .is_none()
    );
    assert!(!workspace.join("lance/CURRENT.json").exists());
    assert_eq!(std::fs::read(&evidence_ledger).ok(), ledger_before);
    assert!(!workspace.join("notes/note-import-diagnostic.md").exists());
    process.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(model_cache_layout)]
async fn legacy_write_preparation_untyped_relation_failure_hides_canonical_keys() {
    let tmp = TempDir::new().expect("isolated untyped-failure fixture");
    let home = isolated_home(tmp.path());
    let _layout = LayoutOverride::install(home.join("models"));
    let workspace =
        forgeplan_core::db::migrate::populated_identity_v4_workspace_for_test(tmp.path())
            .await
            .expect("populate real v4 tables");
    let root = workspace.parent().expect("project root");
    let prd = workspace.join("prds/PRD-001-auth.md");
    let original = std::fs::read_to_string(&prd).expect("read source PRD");
    let hostile_key = "prd-unique-secret-marker";
    let changed = original
        .replace("slug: prd-auth-system", &format!("slug: {hostile_key}"))
        .replace("links:\n  - target: RFC-001\n    relation: informs\n", "");
    assert_ne!(changed, original, "fixture edits must take effect");
    std::fs::write(&prd, &changed).expect("leave indexed relation absent from Markdown");
    let markdown_before = markdown_snapshot(&workspace);
    let table_versions_before =
        forgeplan_core::db::migrate::legacy_table_versions_for_test(&workspace.join("lance"))
            .await
            .expect("snapshot v4 table names and versions");
    let evidence_ledger = forgeplan_core::artifact::id_alloc::id_ledger_path(
        &workspace,
        &forgeplan_core::artifact::types::ArtifactKind::EvidencePack,
    );
    let ledger_before = std::fs::read(evidence_ledger).ok();
    let process = McpProcess::start(root, None, None, &home, "legacy-untyped-failure").await;
    let result = process
        .call_raw(
            "forgeplan_new",
            json!({
                "kind": "evidence",
                "title": "Untyped failure diagnostic",
                "parent_id": "RFC-001",
                "workspace": root,
            }),
        )
        .await;
    assert_eq!(result.is_error, Some(true));
    let text = result
        .content
        .iter()
        .find_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .expect("tool error text");
    assert!(
        text.contains("Legacy index write preparation failed"),
        "{text}"
    );
    assert!(!text.contains("legacy_markdown_mismatch"), "{text}");
    assert!(!text.contains(hostile_key), "{text}");
    assert!(!text.contains("RFC-001"), "{text}");
    assert!(!text.contains("legacy relation"), "{text}");
    assert!(!text.contains(&workspace.display().to_string()), "{text}");
    assert_legacy_write_unchanged(
        &workspace,
        &markdown_before,
        &table_versions_before,
        &ledger_before,
    )
    .await;
    process.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(model_cache_layout)]
async fn legacy_write_preparation_mixed_malformed_body_and_title_is_generic_and_non_mutating() {
    let tmp = TempDir::new().expect("isolated malformed-schema fixture");
    let home = isolated_home(tmp.path());
    let _layout = LayoutOverride::install(home.join("models"));
    let workspace =
        forgeplan_core::db::migrate::populated_identity_v4_workspace_for_test(tmp.path())
            .await
            .expect("populate real v4 tables");
    forgeplan_core::db::migrate::corrupt_identity_v4_body_type_for_test(&workspace)
        .await
        .expect("replace LargeUtf8 body with incompatible Utf8 schema");

    let rfc = workspace.join("rfcs/RFC-001-design.md");
    let original = std::fs::read_to_string(&rfc).expect("read source RFC");
    let changed = original.replace("title: Design\n", "title: Mixed title secret marker\n");
    assert_ne!(
        changed, original,
        "fixture title mismatch must be introduced"
    );
    std::fs::write(&rfc, &changed).expect("change Markdown title beside malformed body schema");

    let markdown_before = markdown_snapshot(&workspace);
    let table_versions_before =
        forgeplan_core::db::migrate::legacy_table_versions_for_test(&workspace.join("lance"))
            .await
            .expect("snapshot malformed legacy table names and versions");
    assert_eq!(
        table_versions_before
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        vec!["artifacts", "evidence", "relations"]
    );
    let evidence_ledger = forgeplan_core::artifact::id_alloc::id_ledger_path(
        &workspace,
        &forgeplan_core::artifact::types::ArtifactKind::EvidencePack,
    );
    let ledger_before = std::fs::read(evidence_ledger).ok();
    let root = workspace.parent().expect("project root");
    let process = McpProcess::start(root, None, None, &home, "malformed-legacy-schema").await;
    let result = process
        .call_raw(
            "forgeplan_new",
            json!({
                "kind": "evidence",
                "title": "Malformed schema diagnostic",
                "parent_id": "RFC-001",
                "workspace": root,
            }),
        )
        .await;
    assert_eq!(result.is_error, Some(true));
    let text = result
        .content
        .iter()
        .find_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .expect("tool error text");
    assert!(
        text.contains("Legacy index write preparation failed"),
        "{text}"
    );
    assert!(!text.contains("legacy_markdown_mismatch"), "{text}");
    assert!(!text.contains("RFC-001"), "{text}");
    assert!(!text.contains("title"), "{text}");
    assert!(!text.contains("Mixed title secret marker"), "{text}");
    assert!(!text.contains(&workspace.display().to_string()), "{text}");
    assert_legacy_write_unchanged(
        &workspace,
        &markdown_before,
        &table_versions_before,
        &ledger_before,
    )
    .await;
    process.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(model_cache_layout)]
async fn legacy_write_preparation_missing_transfer_column_precedes_title_mismatch() {
    let tmp = TempDir::new().expect("isolated missing-column fixture");
    let home = isolated_home(tmp.path());
    let _layout = LayoutOverride::install(home.join("models"));
    let workspace =
        forgeplan_core::db::migrate::populated_identity_v4_workspace_for_test(tmp.path())
            .await
            .expect("populate real v4 tables");
    forgeplan_core::db::migrate::remove_identity_v4_r_eff_score_for_test(&workspace)
        .await
        .expect("remove required transfer column from v4 artifacts table");

    let rfc = workspace.join("rfcs/RFC-001-design.md");
    let original = std::fs::read_to_string(&rfc).expect("read source RFC");
    assert!(original.contains("title: Design\n"));
    let changed = original.replace("title: Design\n", "title: Missing score title mismatch\n");
    assert_ne!(
        changed, original,
        "fixture title mismatch must be introduced"
    );
    std::fs::write(&rfc, &changed).expect("change source title beside missing transfer column");

    let markdown_before = markdown_snapshot(&workspace);
    let table_versions_before =
        forgeplan_core::db::migrate::legacy_table_versions_for_test(&workspace.join("lance"))
            .await
            .expect("snapshot incomplete legacy table versions");
    let evidence_ledger = forgeplan_core::artifact::id_alloc::id_ledger_path(
        &workspace,
        &forgeplan_core::artifact::types::ArtifactKind::EvidencePack,
    );
    let ledger_before = std::fs::read(&evidence_ledger).ok();
    let root = workspace.parent().expect("project root");
    let process = McpProcess::start(root, None, None, &home, "missing-transfer-column").await;
    let result = process
        .call_raw(
            "forgeplan_new",
            json!({
                "kind": "evidence",
                "title": "Missing transfer column diagnostic",
                "parent_id": "RFC-001",
                "workspace": root,
            }),
        )
        .await;
    assert_eq!(result.is_error, Some(true));
    let text = result
        .content
        .iter()
        .find_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .expect("tool error text");
    assert!(
        text.contains("Legacy index write preparation failed"),
        "{text}"
    );
    assert!(!text.contains("legacy_markdown_mismatch"), "{text}");
    assert!(!text.contains("RFC-001"), "{text}");
    assert!(!text.contains("title"), "{text}");
    assert!(!text.contains("Missing score title mismatch"), "{text}");
    assert!(!text.contains(&workspace.display().to_string()), "{text}");
    assert_legacy_write_unchanged(
        &workspace,
        &markdown_before,
        &table_versions_before,
        &ledger_before,
    )
    .await;
    process.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(model_cache_layout)]
async fn legacy_write_preparation_conflicting_key_precedes_title_mismatch() {
    let tmp = TempDir::new().expect("isolated conflicting-key fixture");
    let home = isolated_home(tmp.path());
    let _layout = LayoutOverride::install(home.join("models"));
    let workspace =
        forgeplan_core::db::migrate::populated_identity_v4_workspace_for_test(tmp.path())
            .await
            .expect("populate real v4 tables");
    forgeplan_core::db::migrate::conflict_identity_v4_canonical_key_for_test(&workspace)
        .await
        .expect("conflict the indexed RFC key with its uniquely matched Markdown identity");

    let rfc = workspace.join("rfcs/RFC-001-design.md");
    let original = std::fs::read_to_string(&rfc).expect("read source RFC");
    let changed = original.replace("title: Design\n", "title: Conflicting identity title\n");
    assert_ne!(
        changed, original,
        "fixture title mismatch must be introduced"
    );
    std::fs::write(&rfc, &changed).expect("create a concurrent title mismatch");
    let markdown_before = markdown_snapshot(&workspace);
    let table_versions_before =
        forgeplan_core::db::migrate::legacy_table_versions_for_test(&workspace.join("lance"))
            .await
            .expect("snapshot conflicting legacy table versions");
    let evidence_ledger = forgeplan_core::artifact::id_alloc::id_ledger_path(
        &workspace,
        &forgeplan_core::artifact::types::ArtifactKind::EvidencePack,
    );
    let ledger_before = std::fs::read(&evidence_ledger).ok();
    let root = workspace.parent().expect("project root");
    let process = McpProcess::start(root, None, None, &home, "conflicting-legacy-key").await;
    let result = process
        .call_raw(
            "forgeplan_new",
            json!({
                "kind": "evidence",
                "title": "Conflicting key diagnostic",
                "parent_id": "RFC-001",
                "workspace": root,
            }),
        )
        .await;
    assert_eq!(result.is_error, Some(true));
    let text = result
        .content
        .iter()
        .find_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .expect("tool error text");
    assert!(
        text.contains("Legacy index write preparation failed"),
        "{text}"
    );
    assert!(!text.contains("legacy_markdown_mismatch"), "{text}");
    assert!(!text.contains("RFC-001"), "{text}");
    assert!(!text.contains("title"), "{text}");
    assert!(!text.contains("Conflicting identity title"), "{text}");
    assert!(!text.contains("rfc-conflicting-key"), "{text}");
    assert!(!text.contains(&workspace.display().to_string()), "{text}");
    assert_legacy_write_unchanged(
        &workspace,
        &markdown_before,
        &table_versions_before,
        &ledger_before,
    )
    .await;
    process.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(model_cache_layout)]
async fn duplicate_legacy_rows_never_disclose_a_preceding_title_mismatch_over_stdio() {
    let tmp = TempDir::new().expect("isolated duplicate-row fixtures");
    let _layout = LayoutOverride::install(isolated_home(tmp.path()).join("models"));

    for conflicting_key_first in [false, true] {
        let case_root = tmp.path().join(if conflicting_key_first {
            "conflicting-key-first"
        } else {
            "missing-key-first"
        });
        std::fs::create_dir_all(&case_root).expect("create isolated case root");
        let home = isolated_home(&case_root);
        let workspace =
            forgeplan_core::db::migrate::populated_identity_v4_workspace_for_test(&case_root)
                .await
                .expect("populate real v4 tables");
        forgeplan_core::db::migrate::conflict_identity_v4_canonical_key_for_test(&workspace)
            .await
            .expect("install the conflicting canonical key");
        forgeplan_core::db::migrate::duplicate_identity_v4_rows_for_test(
            &workspace,
            conflicting_key_first,
        )
        .await
        .expect("install duplicate RFC rows in the selected order");
        std::fs::create_dir_all(workspace.join("notes")).expect("create notes directory");
        std::fs::write(
            workspace.join("notes/NOTE-999-unindexed.md"),
            "---\nid: NOTE-999\nkind: note\nstatus: draft\ntitle: Unindexed note\n---\n\nNo legacy row.\n",
        )
        .expect("add a unique Markdown document without a legacy row");
        let rfc = workspace.join("rfcs/RFC-001-design.md");
        let original = std::fs::read_to_string(&rfc).expect("read source RFC");
        let changed = original.replace("title: Design\n", "title: Conflicting identity title\n");
        assert_ne!(
            changed, original,
            "fixture title mismatch must be introduced"
        );
        std::fs::write(&rfc, &changed).expect("create a concurrent title mismatch");
        let markdown_before = markdown_snapshot(&workspace);
        assert!(
            markdown_before.contains_key(Path::new("notes/NOTE-999-unindexed.md")),
            "the valid third Markdown note must be included in the production artifact snapshot"
        );
        let table_versions_before =
            forgeplan_core::db::migrate::legacy_table_versions_for_test(&workspace.join("lance"))
                .await
                .expect("snapshot duplicate legacy table versions");
        let evidence_ledger = forgeplan_core::artifact::id_alloc::id_ledger_path(
            &workspace,
            &forgeplan_core::artifact::types::ArtifactKind::EvidencePack,
        );
        let ledger_before = std::fs::read(&evidence_ledger).ok();
        let root = workspace.parent().expect("project root");
        let process =
            McpProcess::start(root, None, None, &home, "duplicate-legacy-identities").await;
        let result = process
            .call_raw(
                "forgeplan_new",
                json!({
                "kind": "evidence",
                "title": "Duplicate identity diagnostic",
                "workspace": root,
                }),
            )
            .await;
        assert_eq!(result.is_error, Some(true));
        let text = result
            .content
            .iter()
            .find_map(|block| match block {
                ContentBlock::Text(text) => Some(text.text.as_str()),
                _ => None,
            })
            .expect("tool error text");
        assert!(
            text.contains("Legacy index write preparation failed"),
            "{text}"
        );
        assert!(!text.contains("legacy_markdown_mismatch"), "{text}");
        assert!(!text.contains("RFC-001"), "{text}");
        assert!(!text.contains("title"), "{text}");
        assert!(!text.contains("Conflicting identity title"), "{text}");
        assert!(!text.contains("rfc-conflicting-key"), "{text}");
        assert!(!text.contains(&workspace.display().to_string()), "{text}");
        assert_legacy_write_unchanged(
            &workspace,
            &markdown_before,
            &table_versions_before,
            &ledger_before,
        )
        .await;
        process.close().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(model_cache_layout)]
async fn legacy_write_preparation_clean_v4_control_creates_linked_evidence() {
    let tmp = TempDir::new().expect("isolated clean v4 fixture");
    let home = isolated_home(tmp.path());
    let _layout = LayoutOverride::install(home.join("models"));
    let workspace =
        forgeplan_core::db::migrate::populated_identity_v4_workspace_for_test(tmp.path())
            .await
            .expect("populate real v4 tables");
    let root = workspace.parent().expect("project root");
    let process = McpProcess::start(root, None, None, &home, "legacy-clean-control").await;
    let created = process
        .call(
            "forgeplan_new",
            json!({
                "kind": "evidence",
                "title": "Clean migration control",
                "parent_id": "RFC-001",
                "workspace": root,
            }),
        )
        .await;
    let id = created["id"].as_str().expect("created evidence id");
    let fetched = process
        .call("forgeplan_get", json!({ "id": id, "workspace": root }))
        .await;
    assert_eq!(fetched["id"], id);
    let links = &fetched["links"]["outbound"];
    assert!(
        links.as_array().is_some_and(|items| items
            .iter()
            .any(|item| { item["target"] == "RFC-001" && item["relation"] == "informs" })),
        "evidence must be linked to its RFC parent: {fetched}"
    );
    let canonical_key = created["id_canonical"]
        .as_str()
        .expect("canonical key in creation response");
    let markdown = workspace
        .join("evidence")
        .join(format!("{canonical_key}.md"));
    let raw = std::fs::read_to_string(&markdown).expect("canonical-key evidence Markdown file");
    let (frontmatter, _) = parse_frontmatter(&raw).expect("parse created evidence frontmatter");
    assert_eq!(frontmatter["id"].as_str(), Some(id));
    let markdown_links = frontmatter["links"]
        .as_sequence()
        .expect("created evidence frontmatter links");
    assert_eq!(markdown_links.len(), 1);
    assert_eq!(markdown_links[0]["target"].as_str(), Some("RFC-001"));
    assert_eq!(markdown_links[0]["relation"].as_str(), Some("informs"));
    process.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(model_cache_layout)]
async fn environment_workspace_routes_requests_and_maintenance_to_the_same_source() {
    let tmp = TempDir::new().expect("isolated environment-routing fixture");
    let home = isolated_home(tmp.path());
    let _layout = LayoutOverride::install(home.join("models"));
    let x_root = tmp.path().join("launch X");
    std::fs::create_dir_all(&x_root).unwrap();
    let x_root = x_root.canonicalize().unwrap();
    let x_workspace =
        forgeplan_core::workspace::init_workspace(&x_root, "legacy-launch-X").unwrap();
    let lock = forgeplan_core::workspace::acquire_workspace_lock(&x_workspace)
        .await
        .unwrap();
    drop(
        forgeplan_core::db::store::LanceStore::init_new(&x_workspace, &lock)
            .await
            .unwrap(),
    );
    drop(lock);
    let x = MigratedWorkspace {
        artifact: x_workspace.join(ARTIFACT_PATH),
        root: x_root,
        workspace: x_workspace,
    };
    std::fs::write(&x.artifact, prd("Launch workspace X.\n", "")).unwrap();
    let change_log = x.workspace.join("lance/change_log.lance");
    assert!(change_log.exists());
    std::fs::remove_dir_all(&change_log).unwrap();
    let y = migrated_workspace(
        &tmp.path().join("environment Y"),
        "Environment workspace Y.\n",
    )
    .await;
    let x_bytes = std::fs::read(&x.artifact).expect("X canonical bytes");
    assert!(!workspace_is_migrated(&x.workspace));
    let process =
        McpProcess::start(&x.root, None, Some(&y.root), &home, "environment-routing").await;
    process.assert_get_matches_file(&y.artifact, None).await;

    atomic_save(
        &y.artifact,
        &prd("External save in the environment-selected workspace.\n", ""),
    );
    let expected = expected_publication(&y.workspace).await;
    wait_for_publication(&process, &y.workspace, &expected).await;
    process.assert_get_matches_file(&y.artifact, None).await;
    process.close().await;
    assert_eq!(
        std::fs::read(&x.artifact).expect("X remains untouched"),
        x_bytes
    );
    assert!(
        !workspace_is_migrated(&x.workspace),
        "startup must not migrate launch workspace X"
    );
    assert!(
        !change_log.exists(),
        "startup must not open or migrate the legacy store in X"
    );
    assert_no_legacy_tables(&y.workspace);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(model_cache_layout)]
async fn persisted_stdio_reads_do_not_claim_maintenance_is_pending() {
    let tmp = TempDir::new().expect("isolated persisted-read fixture");
    let home = isolated_home(tmp.path());
    let _layout = LayoutOverride::install(home.join("models"));
    let fixture =
        migrated_workspace(&tmp.path().join("project"), "Persisted canonical body.\n").await;
    let process =
        McpProcess::start(&fixture.root, None, None, &home, "persisted-read-control").await;

    let get = process
        .assert_get_matches_file(&fixture.artifact, None)
        .await;
    assert_eq!(get.get("maintenance_pending"), None);

    let constellation_get = process
        .call("forgeplan_constellation_get", json!({ "key": ARTIFACT_ID }))
        .await;
    assert_eq!(constellation_get["found"], true);
    assert_eq!(constellation_get.get("maintenance_pending"), None);

    let status = process
        .call("forgeplan_constellation_status", json!({}))
        .await;
    assert_eq!(status["present"], true);
    assert_eq!(status.get("maintenance_pending"), None);

    let health = process.call("forgeplan_health", json!({})).await;
    assert_eq!(health.get("maintenance_pending"), None);
    process.close().await;
    assert_no_legacy_tables(&fixture.workspace);
}
