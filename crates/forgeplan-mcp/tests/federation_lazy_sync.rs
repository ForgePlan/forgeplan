//! Opening a read-profile scope must not publish a foreign index.
//! The scope token must nevertheless reflect a fresh canonical edit.

use std::path::{Path, PathBuf};
use std::time::Duration;

use forgeplan_core::constellation::{capture::CaptureLimits, facade, registry};
use forgeplan_core::workspace;
use rmcp::ServiceExt;
use rmcp::model::{CallToolRequestParams, CallToolResult};
use serde_json::Value;
use serial_test::serial;
use tempfile::TempDir;

mod common;
use common::{CallToolEnvelope, value_to_object};

/// The read-profile server paired with a `()`-handler client over a
/// `tokio::io::duplex` transport — same shape as the fixture in
/// `constellation_read_roles.rs`.
struct ReadFixture {
    client: rmcp::service::RunningService<rmcp::RoleClient, ()>,
    _server_task: tokio::task::JoinHandle<()>,
    _audit_dir: tempfile::TempDir,
}

impl ReadFixture {
    async fn new() -> Self {
        let audit_dir = tempfile::TempDir::new().unwrap();
        let audit_home = forgeplan_core::activity::LogHome::for_home(audit_dir.path()).unwrap();
        let server = forgeplan_mcp::constellation_read::ConstellationReadServer::new()
            .with_audit_home(audit_home);
        let (server_io, client_io) = tokio::io::duplex(64 * 1024);
        let server_task = tokio::spawn(async move {
            if let Ok(running) = server.serve(server_io).await {
                let _ = running.waiting().await;
            }
        });
        let client = ().serve(client_io).await.expect("client handshake");
        Self {
            client,
            _server_task: server_task,
            _audit_dir: audit_dir,
        }
    }

    async fn call(&self, name: &'static str, args: Value) -> CallToolEnvelope {
        let params = CallToolRequestParams::new(name).with_arguments(value_to_object(args));
        let result: CallToolResult = tokio::time::timeout(
            Duration::from_secs(15),
            self.client.peer().call_tool(params),
        )
        .await
        .unwrap_or_else(|_| panic!("tool `{name}` timed out (15s)"))
        .unwrap_or_else(|e| panic!("tool `{name}` rpc error: {e}"));
        CallToolEnvelope::from(result)
    }
}
fn opened_maintenance_capability(
    workspace: &Path,
    deadline: std::time::Instant,
) -> facade::MaintainCapability {
    let canonical = workspace.canonicalize().unwrap();
    let mut budget = forgeplan_core::constellation::capture::CaptureBudget::until(deadline);
    let root = forgeplan_core::constellation::source_root::OpenedSourceRoot::open_registered(
        &canonical,
        &mut budget,
    )
    .unwrap();
    facade::MaintainCapability::from_opened_root(canonical, root).unwrap()
}

/// A `.forgeplan` workspace with one artifact, through the real init path.
fn seeded_workspace(root: &Path) -> PathBuf {
    let fp = workspace::init_workspace(root, "federation-lazy-sync").expect("init workspace");
    std::fs::write(
        fp.join("adrs/ADR-001-auth.md"),
        "---\nid: ADR-001\nkind: adr\nstatus: accepted\ntitle: Auth storage\n---\n\nBody about auth.\n",
    )
    .unwrap();
    fp
}

fn directory_contents(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    fn visit(root: &Path, dir: &Path, files: &mut Vec<(PathBuf, Vec<u8>)>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                visit(root, &path, files);
            } else {
                files.push((
                    path.strip_prefix(root).unwrap().to_path_buf(),
                    std::fs::read(&path).unwrap(),
                ));
            }
        }
    }
    let mut files = Vec::new();
    visit(root, root, &mut files);
    files.sort_by(|a, b| a.0.cmp(&b.0));
    files
}

fn pin_home(home: &Path) {
    // SAFETY-free in practice: every test here is `#[serial(env_home)]`.
    unsafe {
        std::env::set_var("HOME", home);
        std::env::set_var("USERPROFILE", home);
        std::env::set_var("XDG_DATA_HOME", home);
    }
}

#[tokio::test]
#[serial(env_home)]
async fn scope_reopen_after_md_edit_pins_new_version() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let ws_live = tmp.path().join("ws-live");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&ws_live).unwrap();
    pin_home(&home);

    // Step 1: seed the workspace.
    let fp = seeded_workspace(&ws_live);

    // Step 2: migrate the source onto constellation via maintain_index.
    let fp_canonical = fp.canonicalize().unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(120);
    let capability = opened_maintenance_capability(&fp_canonical, deadline);
    facade::maintain_index(&capability, CaptureLimits::default(), deadline)
        .await
        .unwrap();

    // Verify CURRENT.json exists under ws-live/.forgeplan/lance.
    let lance_dir = fp_canonical.join("lance");
    assert!(
        lance_dir.join("CURRENT.json").exists(),
        "CURRENT.json must exist under {lance_dir:?} after maintain_index"
    );

    // Step 3: register constellation "crew" with the live source.
    let mut reg = registry::ConstellationRegistry::default();
    registry::create(&mut reg, "crew").unwrap();
    registry::add_source(
        &mut reg,
        "crew",
        &fp_canonical,
        registry::SourceRole::Required,
    )
    .unwrap();
    registry::save(&registry::registry_path(&home), &reg).unwrap();

    // Step 4: open the scope and capture the source version.
    let fixture = ReadFixture::new().await;
    let opened = fixture
        .call("constellation_open", serde_json::json!({}))
        .await;
    let opened = opened.assert_ok();
    let _scope = opened["scope_handle"].as_str().unwrap().to_string();
    let initial_version = opened["sources"][0]["version"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        !initial_version.is_empty(),
        "version must be non-empty: {opened}"
    );

    // Step 5: edit the .md file (append a line).
    let adr_path = fp_canonical.join("adrs/ADR-001-auth.md");
    let original = std::fs::read_to_string(&adr_path).unwrap();
    std::fs::write(
        &adr_path,
        format!("{original}\nEdited line for federation test.\n"),
    )
    .unwrap();
    let index_before = directory_contents(&lance_dir);
    let registry_before = std::fs::read(registry::registry_path(&home)).unwrap();
    let artifact_before = std::fs::read(&adr_path).unwrap();

    // Step 6: reopen the scope and assert the version changed.
    let reopened = fixture
        .call("constellation_open", serde_json::json!({}))
        .await;
    assert_eq!(
        directory_contents(&lance_dir),
        index_before,
        "opening a read scope must not modify the foreign index"
    );
    assert_eq!(
        std::fs::read(registry::registry_path(&home)).unwrap(),
        registry_before
    );
    assert_eq!(std::fs::read(&adr_path).unwrap(), artifact_before);
    let reopened = reopened.assert_ok();
    let new_version = reopened["sources"][0]["version"]
        .as_str()
        .unwrap()
        .to_string();

    assert_ne!(
        initial_version, new_version,
        "the new scope must reflect the canonical edit without publishing it"
    );
}
