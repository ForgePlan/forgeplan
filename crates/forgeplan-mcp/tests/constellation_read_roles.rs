//! E2E for the required/optional source-role contract on the
//! `constellation-read` MCP profile (`ConstellationReadServer`).
//!
//! The contract under test, over the real JSON-RPC transport (duplex
//! channel, same shape as `common::McpFixture` but bound to the read
//! profile server):
//!
//! * a scope whose **required** source is dead makes `constellation_search`
//!   / `constellation_get` answer a `{"error": "source_unavailable"}`
//!   envelope — the strict-read refusal, not a partial result that would
//!   read as complete;
//! * `strict: false` on the call (the MCP spelling of `--allow-partial`)
//!   demotes the dead source to a `failures` entry and the live source
//!   still answers;
//! * a scope whose dead source is **optional** answers `partial: true`
//!   under a default strict read;
//! * `constellation_open` reports each source's `role` so a caller can
//!   see which sources are load-bearing.
//!
//! HOME is pinned to a tempdir so `constellation_open` reads a hermetic
//! `~/.forgeplan/constellations.yaml`. Tests mutate process-global env —
//! serialized under `env_home` per this crate's convention.

use std::path::{Path, PathBuf};
use std::time::Duration;

use forgeplan_core::constellation::{federation, registry};
use forgeplan_core::workspace;
use rmcp::ServiceExt;
use rmcp::model::{CallToolRequestParams, CallToolResult};
use serde_json::Value;
use serial_test::serial;
use tempfile::TempDir;

mod common;
use common::{CallToolEnvelope, value_to_object};

/// The read-profile server paired with a `()`-handler client over a
/// `tokio::io::duplex` transport — `McpFixture`'s shape, minus the
/// workspace store this server never touches.
struct ReadFixture {
    client: rmcp::service::RunningService<rmcp::RoleClient, ()>,
    _server_task: tokio::task::JoinHandle<()>,
    _audit_dir: TempDir,
}

impl ReadFixture {
    async fn new() -> Self {
        let audit_dir = TempDir::new().unwrap();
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

/// A `.forgeplan` workspace with one artifact, through the real init path.
fn seeded_workspace(root: &Path) -> PathBuf {
    let fp = workspace::init_workspace(root, "roles-test").expect("init workspace");
    std::fs::write(
        fp.join("adrs/ADR-001-auth.md"),
        "---\nid: ADR-001\nkind: adr\nstatus: accepted\ntitle: Auth storage\n---\n\nBody about auth.\n",
    )
    .unwrap();
    fp
}

/// Write a `constellations.yaml` under `home` through the real atomic
/// `registry::save`, register `live` and `dead`, then delete `dead`'s
/// checkout so the registered path is stale — the outage the contract
/// exists for.
fn registry_with_dead_source(home: &Path, live: &Path, dead: &Path, dead_optional: bool) {
    let mut reg = registry::ConstellationRegistry::default();
    registry::create(&mut reg, "crew").unwrap();
    registry::add_source(&mut reg, "crew", live, registry::SourceRole::Required).unwrap();
    let role = if dead_optional {
        registry::SourceRole::Optional
    } else {
        registry::SourceRole::Required
    };
    registry::add_source(&mut reg, "crew", dead, role).unwrap();
    registry::save(&registry::registry_path(home), &reg).unwrap();
    // The checkout dies after registration — on purpose.
    std::fs::remove_dir_all(dead.parent().unwrap()).unwrap();
}

fn pin_home(home: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(home, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    // SAFETY-free in practice: every test here is `#[serial(env_home)]`.
    unsafe {
        std::env::set_var("HOME", home);
        std::env::set_var("USERPROFILE", home);
        std::env::set_var("XDG_DATA_HOME", home);
    }
}
#[derive(Debug, PartialEq, Eq)]
enum ImageEntry {
    Directory,
    File(Vec<u8>),
    Symlink(PathBuf),
}

fn workspace_image(root: &Path) -> std::collections::BTreeMap<PathBuf, ImageEntry> {
    fn visit(
        root: &Path,
        path: &Path,
        image: &mut std::collections::BTreeMap<PathBuf, ImageEntry>,
    ) {
        let metadata = match std::fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(error) => panic!("cannot inspect {}: {error}", path.display()),
        };
        let relative = path.strip_prefix(root).unwrap().to_path_buf();
        let kind = metadata.file_type();
        if kind.is_symlink() {
            image.insert(
                relative,
                ImageEntry::Symlink(std::fs::read_link(path).unwrap()),
            );
        } else if kind.is_dir() {
            image.insert(relative, ImageEntry::Directory);
            for entry in std::fs::read_dir(path).unwrap() {
                visit(root, &entry.unwrap().path(), image);
            }
        } else if kind.is_file() {
            image.insert(relative, ImageEntry::File(std::fs::read(path).unwrap()));
        } else {
            panic!("unsupported image entry: {}", path.display());
        }
    }
    let mut image = std::collections::BTreeMap::new();
    visit(root, root, &mut image);
    image
}

#[tokio::test]
#[serial(env_home)]
async fn dead_required_source_fails_strict_reads_and_strict_false_recovers() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let ws_live = tmp.path().join("ws-live");
    let ws_dead = tmp.path().join("ws-dead");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&ws_live).unwrap();
    std::fs::create_dir_all(&ws_dead).unwrap();
    pin_home(&home);

    let live_fp = seeded_workspace(&ws_live);
    let dead_fp = seeded_workspace(&ws_dead);
    registry_with_dead_source(&home, &live_fp, &dead_fp, false);

    let fixture = ReadFixture::new().await;
    let opened = fixture
        .call("constellation_open", serde_json::json!({}))
        .await;
    let opened = opened.assert_ok();
    let scope = opened["scope_handle"].as_str().unwrap().to_string();
    // `open` reports each source's role — the caller can see which are
    // load-bearing before a read ever runs.
    let roles: Vec<&str> = opened["sources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, vec!["required", "required"], "{opened}");

    // Strict by default: the dead required source aborts the read.
    for (tool, args) in [
        (
            "constellation_search",
            serde_json::json!({"query": "auth", "scope_handle": scope}),
        ),
        (
            "constellation_get",
            serde_json::json!({"id": "ADR-001", "scope_handle": scope}),
        ),
        (
            "constellation_pack",
            serde_json::json!({"task": "auth storage", "scope_handle": scope}),
        ),
        (
            "constellation_graph",
            serde_json::json!({"scope_handle": scope}),
        ),
        (
            "constellation_impact",
            serde_json::json!({"id": "ADR-001", "scope_handle": scope}),
        ),
        (
            "constellation_impact",
            serde_json::json!({"id": "ADR-001@ws-live", "scope_handle": scope}),
        ),
    ] {
        let env = fixture.call(tool, args).await;
        let json = env.assert_ok();
        assert_eq!(
            json["error"].as_str().unwrap_or(""),
            "source_unavailable",
            "{tool} must refuse a strict read over a dead required source: {}",
            env.raw_text
        );
    }

    // `strict: false` — the caller accepts a partial answer; the live
    // source responds and the dead one is a named failure.
    let env = fixture
        .call(
            "constellation_search",
            serde_json::json!({"query": "auth", "scope_handle": scope, "strict": false}),
        )
        .await;
    let json = env.assert_ok();
    assert_eq!(json["partial"], true, "{}", env.raw_text);
    assert_eq!(json["failures"].as_array().unwrap().len(), 1);
    assert_eq!(json["hits"].as_array().unwrap().len(), 1);
    assert_eq!(json["hits"][0]["source"]["path"], ".");
    assert!(!env.raw_text.contains(tmp.path().to_str().unwrap()));

    let env = fixture
        .call(
            "constellation_get",
            serde_json::json!({"id": "ADR-001", "scope_handle": scope, "strict": false}),
        )
        .await;
    let json = env.assert_ok();
    assert_eq!(json["result"], "found", "{}", env.raw_text);

    let impact = fixture
        .call(
            "constellation_impact",
            serde_json::json!({"id": "ADR-001@ws-live", "scope_handle": scope, "strict": false}),
        )
        .await;
    let report = impact.assert_ok();
    assert_eq!(report["changed"], "ADR-001@ws-live");
    assert_eq!(report["sources"].as_array().unwrap().len(), 1);
    assert_eq!(report["failures"].as_array().unwrap().len(), 1);
    assert_eq!(report["failures"][0]["path"], ".");
    assert!(!impact.raw_text.contains(tmp.path().to_str().unwrap()));
}

#[tokio::test]
#[serial(env_home)]
async fn dead_optional_source_is_partial_not_fatal() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let ws_live = tmp.path().join("ws-live");
    let ws_dead = tmp.path().join("ws-dead");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&ws_live).unwrap();
    std::fs::create_dir_all(&ws_dead).unwrap();
    pin_home(&home);

    let live_fp = seeded_workspace(&ws_live);
    let dead_fp = seeded_workspace(&ws_dead);
    registry_with_dead_source(&home, &live_fp, &dead_fp, true);

    let fixture = ReadFixture::new().await;
    let opened = fixture
        .call("constellation_open", serde_json::json!({}))
        .await;
    let opened = opened.assert_ok();
    let scope = opened["scope_handle"].as_str().unwrap().to_string();
    let roles: Vec<&str> = opened["sources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, vec!["required", "optional"], "{opened}");

    // Default strict read: the optional outage is `partial`, not an
    // error — the live source's hit still arrives.
    let env = fixture
        .call(
            "constellation_search",
            serde_json::json!({"query": "auth", "scope_handle": scope}),
        )
        .await;
    let json = env.assert_ok();
    assert_eq!(json["partial"], true, "{}", env.raw_text);
    assert_eq!(json["failures"].as_array().unwrap().len(), 1);
    assert_eq!(json["hits"].as_array().unwrap().len(), 1);
    assert_eq!(json["hits"][0]["canonical_key"], "ADR-001");
    assert_eq!(json["hits"][0]["source"]["path"], ".");
    assert!(!env.raw_text.contains(tmp.path().to_str().unwrap()));

    let env = fixture
        .call(
            "constellation_get",
            serde_json::json!({"id": "ADR-001", "scope_handle": scope}),
        )
        .await;
    let json = env.assert_ok();
    assert_eq!(json["result"], "found", "{}", env.raw_text);

    let impact = fixture
        .call(
            "constellation_impact",
            serde_json::json!({"id": "ADR-001@ws-live", "scope_handle": scope}),
        )
        .await;
    let report = impact.assert_ok();
    assert_eq!(report["changed"], "ADR-001@ws-live");
    assert_eq!(report["sources"].as_array().unwrap().len(), 1);
    assert_eq!(report["failures"].as_array().unwrap().len(), 1);
    assert_eq!(report["failures"][0]["path"], ".");
    assert!(!impact.raw_text.contains(tmp.path().to_str().unwrap()));
}

fn registry_for_source(home: &Path, source: &Path) {
    let mut reg = registry::ConstellationRegistry::default();
    registry::create(&mut reg, "crew").unwrap();
    registry::add_source(&mut reg, "crew", source, registry::SourceRole::Required).unwrap();
    registry::save(&registry::registry_path(home), &reg).unwrap();
}

#[tokio::test]
#[serial(env_home)]
async fn invalid_full_config_fails_mcp_read_without_workspace_or_registry_writes() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let project = tmp.path().join("project");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&project).unwrap();
    pin_home(&home);
    let workspace = seeded_workspace(&project);
    let config = b"version: not-a-number\n";
    std::fs::write(workspace.join("config.yaml"), config).unwrap();
    registry_for_source(&home, &workspace);
    let registry_path = registry::registry_path(&home);
    let registry_before = std::fs::read(&registry_path).unwrap();
    let artifact_path = workspace.join("adrs/ADR-001-auth.md");
    let artifact_before = std::fs::read(&artifact_path).unwrap();
    let fixture = ReadFixture::new().await;
    let open_response = fixture
        .call("constellation_open", serde_json::json!({}))
        .await;
    let opened = open_response.assert_ok();
    let scope = opened["scope_handle"].as_str().unwrap();

    let image_before = (
        workspace_image(&workspace),
        workspace_image(&home.join(".forgeplan")),
    );
    let result_response = fixture
        .call(
            "constellation_search",
            serde_json::json!({"query":"auth","scope_handle":scope}),
        )
        .await;
    assert_eq!(
        (
            workspace_image(&workspace),
            workspace_image(&home.join(".forgeplan"))
        ),
        image_before
    );
    let result = result_response.assert_ok();
    assert_eq!(result["error"], "source_unavailable", "{result}");
    assert_eq!(
        std::fs::read(workspace.join("config.yaml")).unwrap(),
        config
    );
    assert_eq!(std::fs::read(artifact_path).unwrap(), artifact_before);
    assert_eq!(std::fs::read(registry_path).unwrap(), registry_before);
    assert!(
        !workspace.join("lance").exists(),
        "read profile must not create an index"
    );
}

async fn open_live_scope(fixture: &ReadFixture) -> String {
    fixture
        .call("constellation_open", serde_json::json!({}))
        .await
        .assert_ok()["scope_handle"]
        .as_str()
        .unwrap()
        .to_string()
}

#[tokio::test]
#[serial(env_home)]
async fn live_and_pinned_mcp_search_returns_exact_four_hits_with_provenance() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    pin_home(&home);
    let mut registry = registry::ConstellationRegistry::default();
    registry::create(&mut registry, "four").unwrap();

    let fixtures = [
        (
            "source-a",
            &[
                (
                    "adrs/ADR-101-first.md",
                    "---\nid: ADR-101\nslug: adr-shared\nkind: adr\nstatus: accepted\ntitle: First same-key claimant\n---\n\nfederatedneedle first payload.\n",
                ),
                (
                    "adrs/ADR-102-second.md",
                    "---\nid: ADR-102\nslug: adr-shared\nkind: adr\nstatus: accepted\ntitle: Second same-key claimant\n---\n\nfederatedneedle second payload.\n",
                ),
                (
                    "adrs/ADR-103-legacy.md",
                    "---\nid: ADR-103\nkind: adr\nstatus: accepted\ntitle: Same-source legacy-key match\n---\n\nfederatedneedle third payload.\n",
                ),
            ][..],
        ),
        (
            "source-b",
            &[(
                "adrs/ADR-103-overlap.md",
                "---\nid: ADR-103\nslug: adr-display-overlap\nkind: adr\nstatus: accepted\ntitle: Cross-project display overlap\n---\n\nfederatedneedle fourth payload.\n",
            )][..],
        ),
    ];
    let mut expected = std::collections::BTreeMap::new();
    for (project_name, documents) in fixtures {
        let project = tmp.path().join(project_name);
        std::fs::create_dir_all(&project).unwrap();
        let workspace = seeded_workspace(&project);
        for (relative, markdown) in documents {
            std::fs::write(workspace.join(relative), markdown).unwrap();
            expected.insert(relative.to_string(), project_name.to_string());
        }
        commit_snapshot_fixture(&project);
        registry::add_source(
            &mut registry,
            "four",
            &workspace,
            registry::SourceRole::Required,
        )
        .unwrap();
    }
    registry.current = Some("four".into());
    registry::save(&registry::registry_path(&home), &registry).unwrap();
    let source_paths = [
        tmp.path().join("source-a/.forgeplan"),
        tmp.path().join("source-b/.forgeplan"),
    ];
    let fixture = ReadFixture::new().await;
    let scope = open_live_scope(&fixture).await;
    let source_images = source_paths
        .iter()
        .map(|path| workspace_image(path))
        .collect::<Vec<_>>();
    let registry_path = home.join(".forgeplan");
    let registry_before = workspace_image(&registry_path);
    let live_response = fixture
        .call(
            "constellation_search",
            serde_json::json!({"query":"federatedneedle","scope_handle":scope,"limit":10}),
        )
        .await;
    let live_result = live_response.assert_ok();
    let assert_exact =
        |result: &serde_json::Value,
         channel: &str,
         pinned_oids: Option<&std::collections::BTreeMap<String, String>>| {
            let hits = result["hits"].as_array().unwrap();
            assert_eq!(hits.len(), 4, "{result}");
            let mut versions_by_source = std::collections::BTreeMap::new();
            let actual: std::collections::BTreeMap<_, _> = hits
                .iter()
                .map(|hit| {
                    assert_eq!(hit["source"]["path"], ".");
                    assert_eq!(hit["source"]["channel"], channel);
                    let relative_path = hit["relative_path"].as_str().unwrap();
                    let version = hit["source"]["version_key"].as_str().unwrap();
                    assert!(!version.is_empty());
                    let source_id = hit["source"]["source_id"].as_str().unwrap().to_string();
                    if let Some(previous) =
                        versions_by_source.insert(source_id.clone(), version.to_string())
                    {
                        assert_eq!(
                            previous, version,
                            "one source must report one frozen version"
                        );
                    }
                    if let Some(oids_by_path) = pinned_oids {
                        let expected_oid = &oids_by_path[relative_path];
                        assert!(
                            version.starts_with(&format!("{expected_oid}:")),
                            "{relative_path}: {version}"
                        );
                    }
                    (
                        relative_path.to_string(),
                        (
                            hit["canonical_key"].as_str().unwrap().to_string(),
                            hit["source"]["source_id"].as_str().unwrap().to_string(),
                            hit["display_id"].as_str().unwrap().to_string(),
                            hit["conflicting"].as_bool().unwrap(),
                        ),
                    )
                })
                .collect();
            assert_eq!(actual.len(), 4);
            assert_eq!(
                actual
                    .keys()
                    .cloned()
                    .collect::<std::collections::BTreeSet<_>>(),
                expected.keys().cloned().collect()
            );
            actual
        };
    let live = assert_exact(live_result, "markdown", None);
    assert_eq!(live["adrs/ADR-101-first.md"].0, "adr-shared");
    assert_eq!(live["adrs/ADR-102-second.md"].0, "adr-shared");
    assert_eq!(live["adrs/ADR-103-legacy.md"].0, "ADR-103");
    assert_eq!(live["adrs/ADR-103-overlap.md"].0, "adr-display-overlap");
    assert_eq!(live["adrs/ADR-101-first.md"].2, "ADR-101");
    assert_eq!(live["adrs/ADR-102-second.md"].2, "ADR-102");
    assert_eq!(live["adrs/ADR-103-legacy.md"].2, "ADR-103");
    assert_eq!(live["adrs/ADR-103-overlap.md"].2, "ADR-103");
    assert!(!live["adrs/ADR-103-legacy.md"].3);
    assert!(!live["adrs/ADR-103-overlap.md"].3);
    assert!(live["adrs/ADR-101-first.md"].3);
    assert!(live["adrs/ADR-102-second.md"].3);
    assert_ne!(
        live["adrs/ADR-101-first.md"].1,
        live["adrs/ADR-103-overlap.md"].1
    );

    let snapshot_response = fixture
        .call(
            "constellation_snapshot",
            serde_json::json!({"handle": scope}),
        )
        .await;
    let snapshot_result = snapshot_response.assert_ok();
    let snapshot_handle = snapshot_result["snapshot_handle"].as_str().unwrap();
    assert_eq!(snapshot_result["pinned"].as_array().unwrap().len(), 2);
    assert!(snapshot_result["skipped"].as_array().unwrap().is_empty());
    let pinned_oids = snapshot_result["pinned"]
        .as_array()
        .unwrap()
        .iter()
        .map(|source| source["git_oid"].as_str().unwrap().to_string())
        .collect::<Vec<_>>();
    let expected_oids = [
        snapshot_fixture_oid(source_paths[0].parent().unwrap()),
        snapshot_fixture_oid(source_paths[1].parent().unwrap()),
    ];
    assert_eq!(
        pinned_oids
            .iter()
            .collect::<std::collections::BTreeSet<_>>(),
        expected_oids
            .iter()
            .collect::<std::collections::BTreeSet<_>>(),
    );
    let pinned_response = fixture
        .call(
            "constellation_search",
            serde_json::json!({"query":"federatedneedle","snapshot_handle":snapshot_handle,"limit":10}),
        )
        .await;
    let pinned_result = pinned_response.assert_ok();
    let pinned_oids_by_path: std::collections::BTreeMap<_, _> = expected
        .iter()
        .map(|(path, project)| {
            let oid = if project == "source-a" {
                expected_oids[0].clone()
            } else {
                expected_oids[1].clone()
            };
            (path.clone(), oid)
        })
        .collect();
    let pinned = assert_exact(pinned_result, "pinned_git", Some(&pinned_oids_by_path));
    for path in expected.keys() {
        assert_eq!(pinned[path].0, live[path].0);
        assert_eq!(pinned[path].2, live[path].2);
        assert_eq!(pinned[path].3, live[path].3);
    }
    assert_ne!(
        pinned["adrs/ADR-101-first.md"].1,
        pinned["adrs/ADR-103-overlap.md"].1,
    );

    for snapshot_mode in [false, true] {
        let handle_args = if snapshot_mode {
            serde_json::json!({"snapshot_handle": snapshot_handle})
        } else {
            serde_json::json!({"scope_handle": scope})
        };
        for (query, expected_hits) in [("federatedneedle", 1usize), ("no-such-result", 0usize)] {
            let mut args = handle_args.clone();
            args["query"] = serde_json::json!(query);
            args["limit"] = serde_json::json!(1);
            let search_response = fixture.call("constellation_search", args).await;
            let response = search_response.assert_ok();
            assert_eq!(
                response["hits"].as_array().unwrap().len(),
                expected_hits,
                "{response}"
            );
            let diagnostics = response["diagnostics"]["sources"].as_array().unwrap();
            let conflicted = diagnostics
                .iter()
                .find(|source| source["observed_group_count"] == 1)
                .expect("collision diagnostic must survive hit selection");
            assert_eq!(conflicted["coverage"], "complete");
            assert!(
                conflicted["diagnostics"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|diagnostic| diagnostic["class"] == "canonical_collision"
                        && diagnostic["claimants"].as_array().unwrap().len() == 2)
            );
        }
    }
    assert_eq!(
        source_paths
            .iter()
            .map(|path| workspace_image(path))
            .collect::<Vec<_>>(),
        source_images,
    );
    assert_eq!(workspace_image(&registry_path), registry_before);
    std::fs::write(
        source_paths[0].join("adrs/ADR-101-first.md"),
        "---\nid: ADR-101\nslug: adr-shared\nkind: adr\nstatus: accepted\ntitle: Changed claimant\n---\n\nchanged after pin\n",
    ).unwrap();
    let changed_images = source_paths
        .iter()
        .map(|path| workspace_image(path))
        .collect::<Vec<_>>();
    let changed_registry = workspace_image(&registry_path);
    let pinned_after_worktree_change_response = fixture.call(
        "constellation_search",
        serde_json::json!({"query":"federatedneedle","snapshot_handle":snapshot_handle,"limit":10}),
    ).await;
    let pinned_after_worktree_change = pinned_after_worktree_change_response.assert_ok();
    assert_eq!(
        assert_exact(
            pinned_after_worktree_change,
            "pinned_git",
            Some(&pinned_oids_by_path)
        ),
        pinned,
        "pinned search must remain at the captured Git revisions",
    );
    let fresh_scope = open_live_scope(&fixture).await;
    let live_after_change_response = fixture
        .call(
            "constellation_search",
            serde_json::json!({"query":"federatedneedle","scope_handle":fresh_scope,"limit":10}),
        )
        .await;
    let live_after_change = live_after_change_response.assert_ok();
    let live_paths = live_after_change["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| hit["relative_path"].as_str().unwrap())
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(live_paths.len(), 3);
    assert!(!live_paths.contains("adrs/ADR-101-first.md"));
    assert_eq!(
        source_paths
            .iter()
            .map(|path| workspace_image(path))
            .collect::<Vec<_>>(),
        changed_images
    );
    assert_eq!(workspace_image(&registry_path), changed_registry);

    let second_pin = &pinned_result["hits"]
        .as_array()
        .unwrap()
        .iter()
        .find(|hit| hit["relative_path"] == "adrs/ADR-103-overlap.md")
        .unwrap()["source"];
    let first_diagnostics = pinned_result["diagnostics"]["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["observed_group_count"] == 1)
        .expect("the first pin reported its collision");
    std::fs::remove_dir_all(&source_paths[1]).unwrap();
    let removed_images = source_paths
        .iter()
        .map(|path| workspace_image(path))
        .collect::<Vec<_>>();
    let removed_registry = workspace_image(&registry_path);
    let strict_snapshot = fixture.call(
        "constellation_search",
        serde_json::json!({"query":"federatedneedle","snapshot_handle":snapshot_handle,"limit":10}),
    ).await;
    assert!(!strict_snapshot.is_error);
    assert!(strict_snapshot.json.as_ref().unwrap()["hits"].is_null());
    assert_eq!(
        strict_snapshot.json.as_ref().unwrap()["error"],
        "source_unavailable"
    );
    assert!(!strict_snapshot.raw_text.contains("source-b"));
    for (query, expected_hits) in [("federatedneedle", 3), ("no-such-result", 0)] {
        let response = fixture
            .call(
                "constellation_search",
                serde_json::json!({
                    "query": query,
                    "snapshot_handle": snapshot_handle,
                    "limit": 10,
                    "strict": false,
                }),
            )
            .await;
        let result = response.assert_ok();
        assert_eq!(result["partial"], true);
        assert_eq!(result["hits"].as_array().unwrap().len(), expected_hits);
        assert_eq!(result["sources"].as_array().unwrap().len(), 1);
        assert_eq!(
            result["failures"],
            serde_json::json!([{"path": ".", "reason": "source unavailable"}])
        );
        assert!(
            !response.raw_text.contains("source-b"),
            "{}",
            response.raw_text
        );
        assert_eq!(result["diagnostics"]["version"], 1);
        let entries = result["diagnostics"]["sources"].as_array().unwrap();
        assert_eq!(entries.len(), 2);
        assert!(entries.contains(first_diagnostics));
        let missing = entries
            .iter()
            .find(|entry| entry["coverage"] == "unavailable")
            .expect("outage is not a miss or an unpinned source");
        assert_eq!(
            *missing,
            serde_json::json!({
                "source_id": &second_pin["source_id"],
                "version": &second_pin["version_key"],
                "coverage": "unavailable",
                "observed_group_count": 0,
                "details_complete": false,
                "diagnostics": [{
                    "class": "incomplete_content",
                    "relative_path": null,
                    "detail": "source unavailable",
                }],
            })
        );
    }
    assert_eq!(
        source_paths
            .iter()
            .map(|path| workspace_image(path))
            .collect::<Vec<_>>(),
        removed_images
    );
    assert_eq!(workspace_image(&registry_path), removed_registry);
}
#[tokio::test]
#[serial(env_home)]
async fn live_and_pinned_reads_keep_link_and_identity_diagnostics_when_coverage_is_partial() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let required_root = tmp.path().join("required");
    let optional_root = tmp.path().join("optional");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&required_root).unwrap();
    std::fs::create_dir_all(&optional_root).unwrap();
    pin_home(&home);

    let required = seeded_workspace(&required_root);
    for (path, contents) in [
        (
            "prds/PRD-001-first.md",
            "---\nid: PRD-001\nslug: prd-shared-key\nkind: prd\nstatus: draft\ntitle: First claimant\n---\n\nclaimantneedle first\n",
        ),
        (
            "prds/PRD-002-second.md",
            "---\nid: PRD-002\nslug: prd-shared-key\nkind: prd\nstatus: draft\ntitle: Second claimant\n---\n\nclaimantneedle second\n",
        ),
        (
            "prds/PRD-003-links.md",
            "---\nid: PRD-003\nkind: prd\nstatus: draft\ntitle: Links warning\nlinks: invalid\n---\n\ndiagnosticneedle remains searchable\n",
        ),
    ] {
        std::fs::write(required.join(path), contents).unwrap();
    }
    std::fs::write(required.join("prds/PRD-004-corrupt.md"), b"---\nid: [\n").unwrap();
    commit_snapshot_fixture(&required_root);
    let optional = seeded_workspace(&optional_root);

    let mut reg = registry::ConstellationRegistry::default();
    registry::create(&mut reg, "coverage").unwrap();
    registry::add_source(
        &mut reg,
        "coverage",
        &required,
        registry::SourceRole::Required,
    )
    .unwrap();
    registry::add_source(
        &mut reg,
        "coverage",
        &optional,
        registry::SourceRole::Optional,
    )
    .unwrap();
    reg.current = Some("coverage".into());
    let registry_path = registry::registry_path(&home);
    registry::save(&registry_path, &reg).unwrap();
    let fixture = ReadFixture::new().await;
    let scope = open_live_scope(&fixture).await;
    let required_before = workspace_image(&required);
    let optional_before = workspace_image(&optional);
    let registry_before = workspace_image(&home.join(".forgeplan"));
    let strict_live = fixture
        .call(
            "constellation_search",
            serde_json::json!({"query":"diagnosticneedle","scope_handle":scope,"strict":true}),
        )
        .await;
    assert!(!strict_live.is_error);
    assert!(strict_live.json.as_ref().unwrap()["hits"].is_null());
    assert_eq!(
        strict_live.json.as_ref().unwrap()["error"],
        "source_unavailable"
    );
    let partial_live_response = fixture
        .call(
            "constellation_search",
            serde_json::json!({"query":"diagnosticneedle","scope_handle":scope,"strict":false}),
        )
        .await;
    let partial_live = partial_live_response.assert_ok();
    assert_eq!(partial_live["partial"], true);
    assert_eq!(partial_live["hits"].as_array().unwrap().len(), 1);
    assert_eq!(
        partial_live["hits"][0]["relative_path"],
        "prds/PRD-003-links.md"
    );
    let live_diagnostics = partial_live["diagnostics"]["sources"].as_array().unwrap();
    let live_required = live_diagnostics
        .iter()
        .find(|source| {
            source["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .any(|diagnostic| diagnostic["class"] == "invalid_links")
        })
        .unwrap();
    assert_eq!(live_required["coverage"], "partial");
    assert!(
        live_required["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|diagnostic| diagnostic["class"] == "incomplete_content")
    );
    assert!(
        live_required["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|diagnostic| diagnostic["class"] == "canonical_collision"
                && diagnostic["claimants"].as_array().unwrap().len() == 2)
    );

    let snapshot_response = fixture
        .call(
            "constellation_snapshot",
            serde_json::json!({"handle": scope}),
        )
        .await;
    let snapshot = snapshot_response.assert_ok();
    assert_eq!(snapshot["pinned"].as_array().unwrap().len(), 1);
    assert_eq!(snapshot["skipped"].as_array().unwrap().len(), 1);
    let snapshot_handle = snapshot["snapshot_handle"].as_str().unwrap();
    let strict_pinned = fixture.call(
        "constellation_search",
        serde_json::json!({"query":"diagnosticneedle","snapshot_handle":snapshot_handle,"strict":true}),
    ).await;
    assert!(!strict_pinned.is_error);
    assert!(strict_pinned.json.as_ref().unwrap()["hits"].is_null());
    assert_eq!(
        strict_pinned.json.as_ref().unwrap()["error"],
        "source_unavailable"
    );
    for handle in [
        serde_json::json!({"scope_handle": scope}),
        serde_json::json!({"snapshot_handle": snapshot_handle}),
    ] {
        let mut args = handle;
        args["query"] = serde_json::json!("no-such-result");
        args["strict"] = serde_json::json!(false);
        let response = fixture.call("constellation_search", args).await;
        let response = response.assert_ok();
        assert_eq!(response["partial"], true);
        assert!(response["hits"].as_array().unwrap().is_empty());
        assert!(
            response["failures"]
                .as_array()
                .unwrap()
                .iter()
                .any(|failure| failure["path"] == "." && failure["reason"] == "source unavailable"),
            "{response}"
        );
        assert!(
            response["diagnostics"]["sources"]
                .as_array()
                .unwrap()
                .iter()
                .any(|source| source["coverage"] == "partial")
        );
    }
    let partial_pinned_response = fixture.call(
        "constellation_search",
        serde_json::json!({"query":"diagnosticneedle","snapshot_handle":snapshot_handle,"strict":false}),
    ).await;
    let partial_pinned = partial_pinned_response.assert_ok();
    assert_eq!(partial_pinned["partial"], true);
    assert_eq!(partial_pinned["hits"].as_array().unwrap().len(), 1);
    assert_eq!(
        partial_pinned["hits"][0]["relative_path"],
        "prds/PRD-003-links.md"
    );
    let pinned_diagnostics = partial_pinned["diagnostics"]["sources"].as_array().unwrap();
    let pinned_required = pinned_diagnostics
        .iter()
        .find(|source| {
            source["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .any(|diagnostic| diagnostic["class"] == "invalid_links")
        })
        .unwrap();
    assert!(
        pinned_required["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|diagnostic| diagnostic["class"] == "incomplete_content")
    );
    assert!(
        pinned_required["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|diagnostic| diagnostic["class"] == "canonical_collision"
                && diagnostic["claimants"].as_array().unwrap().len() == 2)
    );
    let skipped = pinned_diagnostics
        .iter()
        .find(|source| source["coverage"] == "skipped")
        .unwrap();
    assert_eq!(skipped.get("version"), Some(&Value::Null));

    assert_eq!(workspace_image(&required), required_before);
    assert_eq!(workspace_image(&optional), optional_before);
    assert_eq!(workspace_image(&home.join(".forgeplan")), registry_before);
}

#[tokio::test]
#[serial(env_home)]
async fn graph_reports_only_links_declared_in_captured_frontmatter() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let project = tmp.path().join("project");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&project).unwrap();
    pin_home(&home);
    let workspace = seeded_workspace(&project);
    std::fs::write(
        workspace.join("prds/PRD-001-auth.md"),
        "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Auth flow\nlinks:\n  - target: ADR-001\n    relation: based_on\n---\n\nBody mentions ADR-999 but does not declare it as a link.\n",
    )
    .unwrap();
    registry_for_source(&home, &workspace);
    let fixture = ReadFixture::new().await;
    let scope = open_live_scope(&fixture).await;
    let graph_response = fixture
        .call(
            "constellation_graph",
            serde_json::json!({"scope_handle":scope}),
        )
        .await;
    let graph = graph_response.assert_ok();

    assert_eq!(graph["nodes"].as_array().unwrap().len(), 2, "{graph}");
    let edges = graph["edges"].as_array().unwrap();
    assert_eq!(edges.len(), 1, "{graph}");
    assert_eq!(edges[0]["from"], "PRD-001");
    assert_eq!(edges[0]["target"], "ADR-001");
    assert_eq!(edges[0]["relation"], "based_on");
    assert_eq!(edges[0]["resolved"], "ADR-001");
    assert_eq!(edges[0]["declared_in"], "prds/PRD-001-auth.md");
    assert_eq!(
        edges[0]["source_id"],
        graph["nodes"][1]["source"]["source_id"]
    );
    assert!(graph["edges"].to_string().find("ADR-999").is_none());
}

#[tokio::test]
#[serial(env_home)]
async fn graph_does_not_bind_an_unqualified_ambiguous_target() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let first_project = tmp.path().join("first");
    let second_project = tmp.path().join("second");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&first_project).unwrap();
    std::fs::create_dir_all(&second_project).unwrap();
    pin_home(&home);
    let first = seeded_workspace(&first_project);
    let second = seeded_workspace(&second_project);
    // Bare references resolve within the declaring source. Create two
    // distinct canonical keys with the same local display alias.
    std::fs::write(
        first.join("adrs/ADR-001-auth.md"),
        "---\nid: ADR-001\nslug: adr-first-auth\nkind: adr\nstatus: accepted\ntitle: First auth\n---\n\nBody.\n",
    )
    .unwrap();
    std::fs::write(
        first.join("adrs/ADR-001-other.md"),
        "---\nid: ADR-001\nslug: adr-second-auth\nkind: adr\nstatus: accepted\ntitle: Second auth\n---\n\nBody.\n",
    )
    .unwrap();
    std::fs::write(
        first.join("prds/PRD-001-auth.md"),
        "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Auth flow\nlinks:\n  - target: ADR-001\n    relation: based_on\n---\n\nBody.\n",
    )
    .unwrap();
    let mut reg = registry::ConstellationRegistry::default();
    registry::create(&mut reg, "crew").unwrap();
    registry::add_source(&mut reg, "crew", &first, registry::SourceRole::Required).unwrap();
    registry::add_source(&mut reg, "crew", &second, registry::SourceRole::Required).unwrap();
    reg.current = Some("crew".into());
    registry::save(&registry::registry_path(&home), &reg).unwrap();
    let fixture = ReadFixture::new().await;
    let scope = open_live_scope(&fixture).await;
    let graph_response = fixture
        .call(
            "constellation_graph",
            serde_json::json!({"scope_handle":scope}),
        )
        .await;
    let graph = graph_response.assert_ok();

    assert_eq!(graph["nodes"].as_array().unwrap().len(), 4, "{graph}");
    let edges = graph["edges"].as_array().unwrap();
    assert_eq!(edges.len(), 1, "{graph}");
    assert_eq!(edges[0]["from"], "PRD-001");
    assert_eq!(edges[0]["target"], "ADR-001");
    assert!(edges[0]["resolved"].is_null(), "{graph}");
    assert!(edges[0]["resolved_source_id"].is_null(), "{graph}");
    assert_eq!(edges[0]["unresolved_reason"], "missing_or_ambiguous");
}

async fn assert_live_reads_expired(fixture: &ReadFixture, scope: &str) {
    for (tool, args) in [
        (
            "constellation_search",
            serde_json::json!({"query": "auth", "scope_handle": scope}),
        ),
        (
            "constellation_get",
            serde_json::json!({"id": "ADR-001", "scope_handle": scope}),
        ),
        (
            "constellation_graph",
            serde_json::json!({"scope_handle": scope}),
        ),
        (
            "constellation_impact",
            serde_json::json!({"id": "ADR-001", "scope_handle": scope}),
        ),
        (
            "constellation_pack",
            serde_json::json!({"task": "auth", "scope_handle": scope}),
        ),
    ] {
        let env = fixture.call(tool, args).await;
        let result = env.assert_ok();
        assert_eq!(
            result["error"], "snapshot_expired",
            "{tool} served a changed source through an old scope: {}",
            env.raw_text
        );
    }
}

#[tokio::test]
#[serial(env_home)]
async fn live_scope_accepts_stable_reads_across_all_four_handlers() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let workspace = tmp.path().join("workspace");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&workspace).unwrap();
    pin_home(&home);
    let fp = seeded_workspace(&workspace);
    registry_for_source(&home, &fp);

    let fixture = ReadFixture::new().await;
    let opened_env = fixture
        .call("constellation_open", serde_json::json!({}))
        .await;
    let opened = opened_env.assert_ok();
    let scope = opened["scope_handle"].as_str().unwrap().to_string();
    let version = opened["sources"][0]["version"].as_str().unwrap();
    let search_env = fixture
        .call(
            "constellation_search",
            serde_json::json!({"query": "auth", "scope_handle": scope}),
        )
        .await;
    let search = search_env.assert_ok();
    assert_eq!(search["hits"][0]["canonical_key"], "ADR-001");
    assert_eq!(search["sources"][0]["version_key"], version);
    let get_env = fixture
        .call(
            "constellation_get",
            serde_json::json!({"id": "ADR-001", "scope_handle": scope}),
        )
        .await;
    let get = get_env.assert_ok();
    assert_eq!(get["result"], "found");
    assert!(get["body"].as_str().unwrap().contains("Body about auth."));
    assert_eq!(get["source"]["version_key"], version);
    let graph_env = fixture
        .call(
            "constellation_graph",
            serde_json::json!({"scope_handle": scope}),
        )
        .await;
    let graph = graph_env.assert_ok();
    assert_eq!(graph["nodes"][0]["canonical_key"], "ADR-001");
    assert_eq!(graph["nodes"][0]["source"]["version_key"], version);
    let impact_env = fixture
        .call(
            "constellation_impact",
            serde_json::json!({"id": "ADR-001", "scope_handle": scope}),
        )
        .await;
    let impact = impact_env.assert_ok();
    assert_eq!(impact["changed"], "ADR-001");
    assert!(impact["absent_in"].as_array().unwrap().is_empty());
    assert_eq!(impact["sources"][0]["version_key"], version);
    let empty_search_env = fixture
        .call(
            "constellation_search",
            serde_json::json!({"query": "no-such-term", "scope_handle": scope}),
        )
        .await;
    let empty_search = empty_search_env.assert_ok();
    assert!(empty_search["hits"].as_array().unwrap().is_empty());
    assert_eq!(empty_search["sources"][0]["version_key"], version);
    let miss_env = fixture
        .call(
            "constellation_get",
            serde_json::json!({"id": "ADR-999", "scope_handle": scope}),
        )
        .await;
    let miss = miss_env.assert_ok();
    assert_eq!(miss["result"], "not_found");
    assert_eq!(miss["sources"][0]["version_key"], version);
}

#[tokio::test]
#[serial(env_home)]
async fn live_scope_accepts_stable_ambiguous_get_with_both_witnesses() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let first = tmp.path().join("first");
    let second = tmp.path().join("second");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&first).unwrap();
    std::fs::create_dir_all(&second).unwrap();
    pin_home(&home);
    let first_fp = seeded_workspace(&first);
    let second_fp = seeded_workspace(&second);
    let mut reg = registry::ConstellationRegistry::default();
    registry::create(&mut reg, "crew").unwrap();
    registry::add_source(&mut reg, "crew", &first_fp, registry::SourceRole::Required).unwrap();
    registry::add_source(&mut reg, "crew", &second_fp, registry::SourceRole::Required).unwrap();
    registry::save(&registry::registry_path(&home), &reg).unwrap();

    let fixture = ReadFixture::new().await;
    let opened_env = fixture
        .call("constellation_open", serde_json::json!({}))
        .await;
    let opened = opened_env.assert_ok();
    let scope = opened["scope_handle"].as_str().unwrap().to_string();
    let mut versions: Vec<_> = opened["sources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|source| source["version"].as_str().unwrap().to_string())
        .collect();
    versions.sort();
    let env = fixture
        .call(
            "constellation_get",
            serde_json::json!({"id": "ADR-001", "scope_handle": scope}),
        )
        .await;
    let result = env.assert_ok();
    assert_eq!(result["result"], "ambiguous", "{}", env.raw_text);
    assert_eq!(result["claimers"].as_array().unwrap().len(), 2);
    assert_eq!(result["sources"].as_array().unwrap().len(), 2);
    assert_ne!(
        result["claimers"][0]["source_id"],
        result["claimers"][1]["source_id"]
    );
    let mut served_versions: Vec<_> = result["sources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|source| source["version_key"].as_str().unwrap().to_string())
        .collect();
    served_versions.sort();
    assert_eq!(served_versions, versions);
}

#[tokio::test]
#[serial(env_home)]
async fn stable_multisource_conflict_keeps_identity_error_after_full_scan() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let conflicted_dir = tmp.path().join("conflicted");
    let healthy_dir = tmp.path().join("healthy");
    for dir in [&home, &conflicted_dir, &healthy_dir] {
        std::fs::create_dir_all(dir).unwrap();
    }
    pin_home(&home);
    let conflicted = seeded_workspace(&conflicted_dir);
    std::fs::write(
        conflicted.join("adrs/ADR-001-copy.md"),
        "---\nid: ADR-001\nkind: adr\nstatus: accepted\ntitle: Alternate auth storage\n---\n\nAlternate body.\n",
    )
    .unwrap();
    let healthy = seeded_workspace(&healthy_dir);
    std::fs::write(
        healthy.join("adrs/ADR-002-needle.md"),
        "---\nid: ADR-002\nkind: adr\nstatus: accepted\ntitle: Needle result\n---\n\nneedle-token appears here.\n",
    )
    .unwrap();
    let mut reg = registry::ConstellationRegistry::default();
    registry::create(&mut reg, "crew").unwrap();
    registry::add_source(
        &mut reg,
        "crew",
        &conflicted,
        registry::SourceRole::Required,
    )
    .unwrap();
    registry::add_source(&mut reg, "crew", &healthy, registry::SourceRole::Required).unwrap();
    registry::save(&registry::registry_path(&home), &reg).unwrap();

    let fixture = ReadFixture::new().await;
    let scope = open_live_scope(&fixture).await;
    for query in ["needle-token", "no-such-result"] {
        let search = fixture
            .call(
                "constellation_search",
                serde_json::json!({"query": query, "scope_handle": scope, "limit": 1}),
            )
            .await;
        let response = search.assert_ok();
        let sources = response["diagnostics"]["sources"].as_array().unwrap();
        let conflict = sources
            .iter()
            .find(|source| source["observed_group_count"] == 1)
            .unwrap();
        assert_eq!(conflict["coverage"], "complete");
        assert!(
            conflict["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .any(|d| d["class"] == "canonical_collision"
                    && d["claimants"].as_array().unwrap().len() == 2)
        );
        if query == "needle-token" {
            assert_eq!(response["hits"].as_array().unwrap().len(), 1);
            assert_eq!(response["hits"][0]["canonical_key"], "ADR-002");
            assert_eq!(
                response["hits"][0]["relative_path"],
                "adrs/ADR-002-needle.md"
            );
            assert_eq!(response["hits"][0]["conflicting"], false);
            assert_eq!(response["hits"][0]["source"]["path"], ".");
        } else {
            assert!(response["hits"].as_array().unwrap().is_empty());
        }
        assert!(!search.raw_text.contains(tmp.path().to_str().unwrap()));
    }
    let env = fixture
        .call(
            "constellation_get",
            serde_json::json!({"id": "ADR-001", "scope_handle": scope}),
        )
        .await;
    assert!(env.is_error, "{}", env.raw_text);
    let result = env.json.as_ref().unwrap();
    assert_eq!(
        result["error"], "conflicting_canonical_key",
        "{}",
        env.raw_text
    );
    let titles: Vec<_> = result["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|candidate| candidate["title"].as_str().unwrap())
        .collect();
    assert!(titles.contains(&"Auth storage"));
    assert!(titles.contains(&"Alternate auth storage"));

    std::fs::write(
        conflicted.join("adrs/ADR-001-copy.md"),
        "---\nid: ADR-001\nkind: adr\nstatus: accepted\ntitle: Alternate auth storage\n---\n\nChanged after scope open.\n",
    )
    .unwrap();
    let changed = fixture
        .call(
            "constellation_get",
            serde_json::json!({"id": "ADR-001", "scope_handle": scope}),
        )
        .await;
    assert_eq!(changed.assert_ok()["error"], "snapshot_expired");
}

fn cross_source_workspaces(home: &Path, shared: &Path, hub: &Path) -> (PathBuf, PathBuf) {
    for dir in [home, shared, hub] {
        std::fs::create_dir_all(dir).unwrap();
    }
    pin_home(home);
    let shared_fp = seeded_workspace(shared);
    let hub_fp = seeded_workspace(hub);
    std::fs::write(
        hub_fp.join("prds/PRD-002-dependent.md"),
        "---\nid: PRD-002\nkind: prd\nstatus: draft\ntitle: Hub dependent\nlinks:\n- target: ADR-001@shared\n  relation: based_on\n---\n\nDepends on Shared auth.\n",
    )
    .unwrap();
    std::fs::write(
        hub_fp.join("prds/PRD-003-transitive.md"),
        "---\nid: PRD-003\nkind: prd\nstatus: draft\ntitle: Hub transitive\nlinks:\n- target: PRD-002\n  relation: based_on\n---\n\nDepends on Hub dependent.\n",
    )
    .unwrap();
    let mut reg = registry::ConstellationRegistry::default();
    registry::create(&mut reg, "crew").unwrap();
    registry::add_source(&mut reg, "crew", &shared_fp, registry::SourceRole::Required).unwrap();
    registry::add_source(&mut reg, "crew", &hub_fp, registry::SourceRole::Required).unwrap();
    registry::save(&registry::registry_path(home), &reg).unwrap();
    (shared_fp, hub_fp)
}

fn assert_cross_source_impact(report: &Value, shared: &Path, hub: &Path, count: usize) {
    assert_eq!(report["changed"], "ADR-001@shared");
    let sources = report["sources"].as_array().unwrap();
    assert_eq!(sources.len(), 2);
    let shared_id = federation::spec_source_id(&federation::SourceSpec::new(shared)).unwrap();
    let hub_id = federation::spec_source_id(&federation::SourceSpec::new(hub)).unwrap();
    let find_source = |id: &str, root: &Path| {
        sources
            .iter()
            .find(|source| {
                source["source_id"] == id
                    || (source["channel"] == "pinned_git"
                        && source["version_key"].as_str().is_some_and(|version| {
                            version.starts_with(&format!(
                                "{}:",
                                snapshot_fixture_oid(root.parent().unwrap())
                            ))
                        }))
            })
            .unwrap()
    };
    let shared_source = find_source(&shared_id, shared);
    let hub_source = find_source(&hub_id, hub);
    assert_ne!(shared_source["source_id"], hub_source["source_id"]);
    assert!(report["failures"].as_array().unwrap().is_empty());
    let impacted = report["impacted"].as_array().unwrap();
    assert_eq!(impacted.len(), count, "{report}");
    let direct = impacted
        .iter()
        .find(|node| node["canonical_key"] == "PRD-002")
        .unwrap();
    assert_eq!(direct["source"]["source_id"], hub_source["source_id"]);
    assert_eq!(direct["severity"], "direct");
    assert_eq!(direct["depth"], 1);
    assert_eq!(direct["path"][0]["dependent"], "PRD-002");
    assert_eq!(direct["path"][0]["source_id"], hub_source["source_id"]);
    assert_eq!(direct["path"][0]["relation"], "based_on");
    let transitive = impacted
        .iter()
        .find(|node| node["canonical_key"] == "PRD-003")
        .unwrap();
    assert_eq!(transitive["source"]["source_id"], hub_source["source_id"]);
    assert_eq!(transitive["severity"], "transitive");
    assert_eq!(transitive["depth"], 2);
    assert_eq!(transitive["path"][0]["dependent"], "PRD-002");
    assert_eq!(transitive["path"][1]["dependent"], "PRD-003");
    assert_eq!(transitive["path"][0]["source_id"], hub_source["source_id"]);
    assert_eq!(transitive["path"][1]["source_id"], hub_source["source_id"]);
    assert!(
        impacted
            .iter()
            .all(|node| node["canonical_key"] != "ADR-001")
    );
}

#[tokio::test]
#[serial(env_home)]
async fn qualified_impact_tracks_all_sources_and_reopens_on_new_incoming_dependency() {
    let tmp = TempDir::new().unwrap();
    let (shared, hub) = cross_source_workspaces(
        &tmp.path().join("home"),
        &tmp.path().join("shared"),
        &tmp.path().join("hub"),
    );
    let fixture = ReadFixture::new().await;
    let scope = open_live_scope(&fixture).await;
    let initial = fixture
        .call(
            "constellation_impact",
            serde_json::json!({"id": "ADR-001@shared", "scope_handle": scope}),
        )
        .await;
    assert_cross_source_impact(initial.assert_ok(), &shared, &hub, 2);
    let missing = fixture
        .call(
            "constellation_impact",
            serde_json::json!({"id": "ADR-001@no-such-source", "scope_handle": scope}),
        )
        .await;
    assert_eq!(missing.assert_ok()["error"], "source_unavailable");
    let hub_id = federation::spec_source_id(&federation::SourceSpec::new(&hub)).unwrap();
    let old_hub_version = initial.assert_ok()["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|source| source["source_id"] == hub_id)
        .unwrap()["version_key"]
        .clone();

    std::fs::write(
        hub.join("prds/PRD-004-new-dependent.md"),
        "---\nid: PRD-004\nkind: prd\nstatus: draft\ntitle: New dependency\nlinks:\n- target: ADR-001@shared\n  relation: based_on\n---\n\nAdded after opening the scope.\n",
    )
    .unwrap();
    let stale = fixture
        .call(
            "constellation_impact",
            serde_json::json!({"id": "ADR-001@shared", "scope_handle": scope}),
        )
        .await;
    assert_eq!(stale.assert_ok()["error"], "snapshot_expired");
    let stale_error = fixture
        .call(
            "constellation_impact",
            serde_json::json!({"id": "ADR-001@no-such-source", "scope_handle": scope}),
        )
        .await;
    assert_eq!(stale_error.assert_ok()["error"], "snapshot_expired");

    let fresh_scope = open_live_scope(&fixture).await;
    let fresh = fixture
        .call(
            "constellation_impact",
            serde_json::json!({"id": "ADR-001@shared", "scope_handle": fresh_scope}),
        )
        .await;
    let report = fresh.assert_ok();
    assert_cross_source_impact(report, &shared, &hub, 3);
    let new_hub = report["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|source| source["source_id"] == hub_id)
        .unwrap();
    assert_ne!(new_hub["version_key"], old_hub_version);
    let added = report["impacted"]
        .as_array()
        .unwrap()
        .iter()
        .find(|node| node["canonical_key"] == "PRD-004")
        .unwrap();
    assert_eq!(added["source"]["source_id"], new_hub["source_id"]);
    assert_eq!(added["severity"], "direct");
    assert_eq!(added["path"][0]["dependent"], "PRD-004");
    assert_eq!(added["path"][0]["source_id"], new_hub["source_id"]);
    assert_eq!(added["path"][0]["relation"], "based_on");
}

fn snapshot_fixture_oid(root: &Path) -> String {
    let output = std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(root)
        .output()
        .expect("git must be available for the snapshot consumer test");
    assert!(
        output.status.success(),
        "git rev-parse HEAD: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}
fn commit_snapshot_fixture(root: &Path) {
    for args in [
        &["init", "-q"][..],
        &["add", "-f", ".forgeplan"][..],
        &["commit", "-q", "-m", "snapshot fixture"][..],
    ] {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(root)
            .env("GIT_AUTHOR_NAME", "Eli Rum")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_NAME", "Eli Rum")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            .output()
            .expect("git must be available for the snapshot consumer test");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[tokio::test]
#[serial(env_home)]
async fn qualified_impact_snapshot_uses_pinned_cross_source_dependency() {
    let tmp = TempDir::new().unwrap();
    let shared_root = tmp.path().join("shared");
    let hub_root = tmp.path().join("hub");
    let (shared, hub) = cross_source_workspaces(&tmp.path().join("home"), &shared_root, &hub_root);
    commit_snapshot_fixture(&shared_root);
    commit_snapshot_fixture(&hub_root);
    let fixture = ReadFixture::new().await;
    let scope = open_live_scope(&fixture).await;
    let live = fixture
        .call(
            "constellation_impact",
            serde_json::json!({"id": "ADR-001@shared", "scope_handle": scope}),
        )
        .await;
    assert_cross_source_impact(live.assert_ok(), &shared, &hub, 2);
    let snapshot = fixture
        .call(
            "constellation_snapshot",
            serde_json::json!({"handle": scope}),
        )
        .await;
    let snapshot_result = snapshot.assert_ok();
    assert_eq!(snapshot_result["pinned"].as_array().unwrap().len(), 2);
    assert!(snapshot_result["skipped"].as_array().unwrap().is_empty());
    let snapshot_handle = snapshot_result["snapshot_handle"].as_str().unwrap();

    std::fs::write(
        hub.join("prds/PRD-002-dependent.md"),
        "---\nid: PRD-002\nkind: prd\nstatus: draft\ntitle: Hub dependent\n---\n\nDependency removed in working tree.\n",
    )
    .unwrap();
    let expired = fixture
        .call(
            "constellation_impact",
            serde_json::json!({"id": "ADR-001@shared", "scope_handle": scope}),
        )
        .await;
    assert_eq!(expired.assert_ok()["error"], "snapshot_expired");
    let pinned = fixture
        .call(
            "constellation_impact",
            serde_json::json!({"id": "ADR-001@shared", "snapshot_handle": snapshot_handle}),
        )
        .await;
    let report = pinned.assert_ok();
    assert_cross_source_impact(report, &shared, &hub, 2);
    assert!(
        report["sources"]
            .as_array()
            .unwrap()
            .iter()
            .all(|source| source["channel"] == "pinned_git")
    );
    let new_scope = open_live_scope(&fixture).await;
    let current = fixture
        .call(
            "constellation_impact",
            serde_json::json!({"id": "ADR-001@shared", "scope_handle": new_scope}),
        )
        .await;
    assert!(
        current.assert_ok()["impacted"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

fn assert_impact_ambiguity(env: &CallToolEnvelope, expected_alpha_title: &str) {
    assert!(env.is_error, "{}", env.raw_text);
    let response = env.json.as_ref().unwrap();
    assert_eq!(response["error"], "ambiguous", "{}", env.raw_text);
    assert_eq!(response["input"], "ADR-101@shared");
    let candidates = response["candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), 2, "{}", env.raw_text);
    for (key, title, file) in [
        ("adr-choice-alpha", expected_alpha_title, "ADR-101-alpha.md"),
        ("adr-choice-beta", "Beta choice", "ADR-101-beta.md"),
    ] {
        let candidate = candidates
            .iter()
            .find(|candidate| candidate["canonical_key"] == key)
            .unwrap();
        assert_eq!(candidate["display_id"], "ADR-101");
        assert_eq!(candidate["title"], title);
        let path = candidate["relative_path"].as_str().unwrap();
        assert!(path.starts_with("src:"), "{path}");
        assert!(path.ends_with(&format!("adrs/{file}")), "{path}");
    }
}

#[tokio::test]
#[serial(env_home)]
async fn ambiguous_impact_checks_live_witnesses_and_preserves_snapshot_candidates() {
    let tmp = TempDir::new().unwrap();
    let shared_root = tmp.path().join("shared");
    let hub_root = tmp.path().join("hub");
    let (shared, hub) = cross_source_workspaces(&tmp.path().join("home"), &shared_root, &hub_root);
    let alpha = shared.join("adrs/ADR-101-alpha.md");
    std::fs::write(
        &alpha,
        "---\nid: ADR-101\nslug: adr-choice-alpha\nkind: adr\nstatus: accepted\ntitle: Alpha choice\n---\n\nFirst choice.\n",
    )
    .unwrap();
    std::fs::write(
        shared.join("adrs/ADR-101-beta.md"),
        "---\nid: ADR-101\nslug: adr-choice-beta\nkind: adr\nstatus: accepted\ntitle: Beta choice\n---\n\nSecond choice.\n",
    )
    .unwrap();
    commit_snapshot_fixture(&shared_root);
    commit_snapshot_fixture(&hub_root);
    let fixture = ReadFixture::new().await;
    let scope = open_live_scope(&fixture).await;
    let snapshot = fixture
        .call(
            "constellation_snapshot",
            serde_json::json!({"handle": scope}),
        )
        .await;
    let pinned = snapshot.assert_ok();
    assert_eq!(pinned["pinned"].as_array().unwrap().len(), 2);
    assert!(pinned["skipped"].as_array().unwrap().is_empty());
    let snapshot_handle = pinned["snapshot_handle"].as_str().unwrap();
    let image = || {
        (
            workspace_image(&shared),
            workspace_image(&hub),
            workspace_image(&tmp.path().join("home/.forgeplan")),
        )
    };
    let before = image();
    let original = fixture
        .call(
            "constellation_impact",
            serde_json::json!({"id": "ADR-101@shared", "scope_handle": scope}),
        )
        .await;
    assert_impact_ambiguity(&original, "Alpha choice");
    assert_eq!(image(), before);

    std::fs::write(
        hub.join("adrs/ADR-001-auth.md"),
        "---\nid: ADR-001\nkind: adr\nstatus: accepted\ntitle: Hub auth changed\n---\n\nNew hub basis.\n",
    )
    .unwrap();
    let before = image();
    let stale_hub = fixture
        .call(
            "constellation_impact",
            serde_json::json!({"id": "ADR-101@shared", "scope_handle": scope}),
        )
        .await;
    let stale_hub = stale_hub.assert_ok();
    assert_eq!(stale_hub["error"], "snapshot_expired");
    assert!(stale_hub.get("candidates").is_none());

    let reopened = open_live_scope(&fixture).await;
    let stable = fixture
        .call(
            "constellation_impact",
            serde_json::json!({"id": "ADR-101@shared", "scope_handle": reopened}),
        )
        .await;
    assert_impact_ambiguity(&stable, "Alpha choice");
    assert_eq!(image(), before);
    std::fs::write(
        &alpha,
        "---\nid: ADR-101\nslug: adr-choice-alpha\nkind: adr\nstatus: accepted\ntitle: Alpha revised\n---\n\nRevised choice.\n",
    )
    .unwrap();
    let before = image();
    let stale_shared = fixture
        .call(
            "constellation_impact",
            serde_json::json!({"id": "ADR-101@shared", "scope_handle": reopened}),
        )
        .await;
    let stale_shared = stale_shared.assert_ok();
    assert_eq!(stale_shared["error"], "snapshot_expired");
    assert!(stale_shared.get("candidates").is_none());
    let fresh_scope = open_live_scope(&fixture).await;
    let fresh = fixture
        .call(
            "constellation_impact",
            serde_json::json!({"id": "ADR-101@shared", "scope_handle": fresh_scope}),
        )
        .await;
    assert_impact_ambiguity(&fresh, "Alpha revised");
    let frozen = fixture
        .call(
            "constellation_impact",
            serde_json::json!({"id": "ADR-101@shared", "snapshot_handle": snapshot_handle}),
        )
        .await;
    assert_impact_ambiguity(&frozen, "Alpha choice");
    assert_eq!(image(), before);
}

#[tokio::test]
#[serial(env_home)]
async fn recovered_optional_source_requires_a_new_scope_before_pack() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let live = tmp.path().join("live");
    let recovering = tmp.path().join("recovering");
    for dir in [&home, &live, &recovering] {
        std::fs::create_dir_all(dir).unwrap();
    }
    pin_home(&home);
    let live_fp = seeded_workspace(&live);
    let recovering_fp = seeded_workspace(&recovering);
    let mut reg = registry::ConstellationRegistry::default();
    registry::create(&mut reg, "crew").unwrap();
    registry::add_source(&mut reg, "crew", &live_fp, registry::SourceRole::Required).unwrap();
    registry::add_source(
        &mut reg,
        "crew",
        &recovering_fp,
        registry::SourceRole::Optional,
    )
    .unwrap();
    registry::save(&registry::registry_path(&home), &reg).unwrap();
    let config = std::fs::read(recovering_fp.join("config.yaml")).unwrap();
    std::fs::write(
        recovering_fp.join("config.yaml"),
        b"version: not-a-number\n",
    )
    .unwrap();
    let fixture = ReadFixture::new().await;
    let opened_env = fixture
        .call("constellation_open", serde_json::json!({}))
        .await;
    let opened = opened_env.assert_ok();
    assert!(
        opened["sources"]
            .as_array()
            .unwrap()
            .iter()
            .any(|source| { source["role"] == "optional" && source["version"].is_null() }),
        "recovery source must open without a content witness"
    );
    let old_scope = opened["scope_handle"].as_str().unwrap();
    let restored = recovering_fp;
    std::fs::write(restored.join("config.yaml"), config).unwrap();
    std::fs::write(
        restored.join("adrs/ADR-001-auth.md"),
        "---\nid: ADR-001\nkind: adr\nstatus: accepted\ntitle: Recovered storage\n---\n\nRecovered source constraint.\n",
    )
    .unwrap();
    let image = || {
        (
            workspace_image(&live_fp),
            workspace_image(&restored),
            workspace_image(&home.join(".forgeplan")),
        )
    };
    let before = image();
    let expired = fixture
        .call(
            "constellation_pack",
            serde_json::json!({
                "task": "recovered storage", "scope_handle": old_scope,
                "seeds": ["ADR-001@recovering"]
            }),
        )
        .await;
    assert_eq!(expired.assert_ok()["error"], "snapshot_expired");
    let new_scope = open_live_scope(&fixture).await;
    let fresh = fixture
        .call(
            "constellation_pack",
            serde_json::json!({
                "task": "recovered storage", "scope_handle": new_scope,
                "seeds": ["ADR-001@recovering"]
            }),
        )
        .await;
    let pack = fresh.assert_ok();
    assert!(pack["failures"].as_array().unwrap().is_empty());
    let restored_id = federation::spec_source_id(&federation::SourceSpec::new(&restored)).unwrap();
    assert!(pack["units"].as_array().unwrap().iter().any(|unit| {
        unit["source"]["path"] == "."
            && unit["source"]["source_id"] == restored_id
            && unit["excerpt"]
                .as_str()
                .is_some_and(|text| text.contains("Recovered source constraint."))
    }));
    assert_eq!(image(), before);
}

async fn publish_diagnostic_collision(workspace: &Path) {
    use forgeplan_core::artifact::identity_repair::{
        apply_repair_plan, build_repair_plan, census_workspace, rollback_repair,
    };
    use forgeplan_core::constellation::{
        capture::CaptureBudget,
        facade::{MaintainCapability, reconcile_identity_repair},
        source_root::OpenedSourceRoot,
    };
    let census = census_workspace(workspace).unwrap();
    let plan = build_repair_plan(workspace, &census, &[]).unwrap();
    let applied = apply_repair_plan(workspace, &plan).unwrap();
    rollback_repair(workspace, &applied.transaction_id).unwrap();
    let mut budget = CaptureBudget::default();
    let opened = OpenedSourceRoot::open_registered(workspace, &mut budget).unwrap();
    let capability = MaintainCapability::from_opened_root(workspace.to_path_buf(), opened).unwrap();
    reconcile_identity_repair(
        &capability,
        &applied.transaction_id,
        None,
        std::time::Instant::now() + Duration::from_secs(120),
    )
    .await
    .unwrap();
}

#[tokio::test]
#[serial(env_home)]
async fn published_conflict_scope_tracks_source_digest_not_generation() {
    use forgeplan_core::constellation::{capture::CaptureLimits, facade};
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let root = tmp.path().join("published");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&root).unwrap();
    pin_home(&home);
    let fp = seeded_workspace(&root).canonicalize().unwrap();
    let mut budget = forgeplan_core::constellation::capture::CaptureBudget::default();
    let opened = forgeplan_core::constellation::source_root::OpenedSourceRoot::open_registered(
        &fp,
        &mut budget,
    )
    .unwrap();
    let capability = facade::MaintainCapability::from_opened_root(fp.clone(), opened).unwrap();
    facade::maintain_index(
        &capability,
        CaptureLimits::default(),
        std::time::Instant::now() + Duration::from_secs(120),
    )
    .await
    .unwrap();
    std::fs::write(
        fp.join("adrs/ADR-001-copy.md"),
        "---\nid: ADR-001\nkind: adr\nstatus: accepted\ntitle: Alternate auth storage\n---\n\nAlternate body.\n",
    )
    .unwrap();
    publish_diagnostic_collision(&fp).await;
    // The ordinary selector cannot represent a diagnostic generation, even
    // though the federation reader can enumerate all captured claimants.
    let mut ordinary_budget = forgeplan_core::constellation::capture::CaptureBudget::default();
    let ordinary_root =
        forgeplan_core::constellation::source_root::OpenedSourceRoot::open_registered(
            &fp,
            &mut ordinary_budget,
        )
        .unwrap();
    let census = forgeplan_core::constellation::capture::capture_canonical_census_at_with_budget(
        &forgeplan_core::constellation::capture::CaptureRequest::new(&fp),
        CaptureLimits::default(),
        &mut ordinary_budget,
        &ordinary_root,
    )
    .await
    .unwrap();
    assert_eq!(census.conflict_artifacts().len(), 2);
    assert!(
        forgeplan_core::constellation::read_selection::select_source_basis_at(
            &ordinary_root,
            std::sync::Arc::new(census),
            &mut ordinary_budget,
        )
        .await
        .is_err()
    );
    registry_for_source(&home, &fp);
    let fixture = ReadFixture::new().await;
    let scope = open_live_scope(&fixture).await;
    for republish_same_bytes in [false, true] {
        if republish_same_bytes {
            publish_diagnostic_collision(&fp).await;
        }
        let before = (
            workspace_image(&fp),
            workspace_image(&home.join(".forgeplan")),
        );
        let env = fixture
            .call(
                "constellation_get",
                serde_json::json!({"id": "ADR-001", "scope_handle": scope}),
            )
            .await;
        assert!(env.is_error, "{}", env.raw_text);
        let response = env.json.as_ref().unwrap();
        assert_eq!(response["error"], "conflicting_canonical_key");
        let candidates = response["candidates"].as_array().unwrap();
        let titles: Vec<_> = candidates
            .iter()
            .map(|c| c["title"].as_str().unwrap())
            .collect();
        assert_eq!(candidates.len(), 2);
        assert!(titles.contains(&"Auth storage"));
        assert!(titles.contains(&"Alternate auth storage"));
        assert_eq!(
            (
                workspace_image(&fp),
                workspace_image(&home.join(".forgeplan"))
            ),
            before
        );
    }
    std::fs::write(
        fp.join("adrs/ADR-002-new.md"),
        "---\nid: ADR-002\nkind: adr\nstatus: accepted\ntitle: New constraint\n---\n\nChanged source census.\n",
    )
    .unwrap();
    publish_diagnostic_collision(&fp).await;
    let before = (
        workspace_image(&fp),
        workspace_image(&home.join(".forgeplan")),
    );
    let changed = fixture
        .call(
            "constellation_get",
            serde_json::json!({"id": "ADR-001", "scope_handle": scope}),
        )
        .await;
    assert_eq!(changed.assert_ok()["error"], "snapshot_expired");
    assert_eq!(
        (
            workspace_image(&fp),
            workspace_image(&home.join(".forgeplan"))
        ),
        before
    );
    let index = fp.join("lance");
    let current: Value =
        serde_json::from_slice(&std::fs::read(index.join("CURRENT.json")).unwrap()).unwrap();
    let manifest_path = index.join(current["manifest_path"].as_str().unwrap());
    let mut manifest = std::fs::read(&manifest_path).unwrap();
    manifest.push(b' ');
    std::fs::write(&manifest_path, &manifest).unwrap();
    let broken_scope = open_live_scope(&fixture).await;
    let before = (
        workspace_image(&fp),
        workspace_image(&home.join(".forgeplan")),
    );
    let refused = fixture
        .call(
            "constellation_get",
            serde_json::json!({"id": "ADR-001", "scope_handle": broken_scope}),
        )
        .await;
    assert_eq!(refused.assert_ok()["error"], "source_unavailable");
    assert_eq!(std::fs::read(manifest_path).unwrap(), manifest);
    assert_eq!(
        (
            workspace_image(&fp),
            workspace_image(&home.join(".forgeplan"))
        ),
        before
    );
}

#[tokio::test]
#[serial(env_home)]
async fn unchanged_missing_required_source_remains_source_unavailable() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let live = tmp.path().join("live");
    let dead = tmp.path().join("dead");
    for dir in [&home, &live, &dead] {
        std::fs::create_dir_all(dir).unwrap();
    }
    pin_home(&home);
    let live_fp = seeded_workspace(&live);
    let dead_fp = seeded_workspace(&dead);
    registry_with_dead_source(&home, &live_fp, &dead_fp, false);

    let fixture = ReadFixture::new().await;
    let scope = open_live_scope(&fixture).await;
    let env = fixture
        .call(
            "constellation_search",
            serde_json::json!({"query": "auth", "scope_handle": scope}),
        )
        .await;
    let result = env.assert_ok();
    assert_eq!(result["error"], "source_unavailable", "{}", env.raw_text);
}

/// Five independent required Markdown roots open with stable sources and
/// versions, and a live search returns one hit from each real root — no
/// index publication, no git, no sleeps, no installed dependencies.
#[tokio::test]
#[serial(env_home)]
async fn five_required_markdown_roots_open_stable_and_search_hits_every_root() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    pin_home(&home);
    let mut registry = registry::ConstellationRegistry::default();
    registry::create(&mut registry, "five").unwrap();
    for n in 0..5 {
        let project = tmp.path().join(format!("source-{n}"));
        std::fs::create_dir_all(&project).unwrap();
        let workspace = seeded_workspace(&project);
        std::fs::write(
            workspace.join(format!("adrs/ADR-2{n}-needle.md")),
            format!(
                "---\nid: ADR-2{n}\nkind: adr\nstatus: accepted\ntitle: Needle {n}\n---\n\nfiveneedle payload {n}.\n"
            ),
        )
        .unwrap();
        registry::add_source(
            &mut registry,
            "five",
            &workspace,
            registry::SourceRole::Required,
        )
        .unwrap();
    }
    registry.current = Some("five".into());
    registry::save(&registry::registry_path(&home), &registry).unwrap();

    let fixture = ReadFixture::new().await;
    let opened = fixture
        .call("constellation_open", serde_json::json!({}))
        .await;
    let opened = opened.assert_ok();
    let scope = opened["scope_handle"].as_str().unwrap().to_string();
    let sources = opened["sources"].as_array().unwrap();
    assert_eq!(sources.len(), 5, "{opened}");
    let mut versions = std::collections::BTreeMap::new();
    for source in sources {
        assert_eq!(source["role"], "required", "{opened}");
        let source_id = source["source_id"].as_str().unwrap().to_string();
        let version = source["version"].as_str().unwrap();
        assert!(!version.is_empty(), "stable version at open: {opened}");
        assert!(source.get("error").is_none(), "healthy source: {opened}");
        assert!(
            versions.insert(source_id, version.to_string()).is_none(),
            "{opened}"
        );
    }
    assert_eq!(versions.len(), 5, "{opened}");

    // A second open over the same corpus reports the same sources at the
    // same versions.
    let reopened = fixture
        .call("constellation_open", serde_json::json!({}))
        .await;
    let reopened = reopened.assert_ok();
    let repeated: std::collections::BTreeMap<String, String> = reopened["sources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|source| {
            (
                source["source_id"].as_str().unwrap().to_string(),
                source["version"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    assert_eq!(repeated, versions, "{reopened}");

    let env = fixture
        .call(
            "constellation_search",
            serde_json::json!({"query": "fiveneedle", "scope_handle": scope, "limit": 10}),
        )
        .await;
    let result = env.assert_ok();
    assert_eq!(result["partial"], false, "{}", env.raw_text);
    assert_eq!(
        result["sources"].as_array().unwrap().len(),
        5,
        "{}",
        env.raw_text
    );
    let hits = result["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 5, "one hit per root: {}", env.raw_text);
    let mut hit_versions = std::collections::BTreeMap::new();
    for hit in hits {
        assert_eq!(hit["source"]["path"], ".", "{}", env.raw_text);
        let source_id = hit["source"]["source_id"].as_str().unwrap().to_string();
        let version = hit["source"]["version_key"].as_str().unwrap();
        let opened_version = versions.get(&source_id).unwrap_or_else(|| {
            panic!("hit from a source outside the scope: {source_id}: {result}")
        });
        assert_eq!(
            version, opened_version,
            "hit version must equal the open version: {}",
            env.raw_text
        );
        assert!(
            hit_versions
                .insert(source_id, version.to_string())
                .is_none(),
            "one hit per distinct root: {}",
            env.raw_text
        );
    }
    assert_eq!(hit_versions.len(), 5, "{}", env.raw_text);
    assert!(
        !env.raw_text.contains(tmp.path().to_str().unwrap()),
        "{}",
        env.raw_text
    );
}

#[tokio::test]
#[serial(env_home)]
async fn stable_incomplete_required_source_keeps_strict_and_partial_contracts() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let incomplete_root = tmp.path().join("incomplete");
    let healthy_root = tmp.path().join("healthy");
    for root in [&home, &incomplete_root, &healthy_root] {
        std::fs::create_dir_all(root).unwrap();
    }
    pin_home(&home);
    let incomplete = seeded_workspace(&incomplete_root);
    std::fs::write(incomplete.join("prds/PRD-099-broken.md"), b"---\nid: [\n").unwrap();
    let healthy = seeded_workspace(&healthy_root);
    std::fs::remove_file(healthy.join("adrs/ADR-001-auth.md")).unwrap();
    std::fs::write(
        healthy.join("adrs/ADR-002-auth.md"),
        "---\nid: ADR-002\nkind: adr\nstatus: accepted\ntitle: Healthy auth\n---\n\nHealthy auth source.\n",
    )
    .unwrap();
    std::fs::write(
        healthy.join("prds/PRD-002-dependent.md"),
        "---\nid: PRD-002\nkind: prd\nstatus: draft\ntitle: Dependent PRD\nlinks:\n- target: ADR-002\n  relation: based_on\n---\n\nA healthy dependent artifact.\n",
    )
    .unwrap();
    let mut reg = registry::ConstellationRegistry::default();
    registry::create(&mut reg, "crew").unwrap();
    registry::add_source(
        &mut reg,
        "crew",
        &incomplete,
        registry::SourceRole::Required,
    )
    .unwrap();
    registry::add_source(&mut reg, "crew", &healthy, registry::SourceRole::Required).unwrap();
    registry::save(&registry::registry_path(&home), &reg).unwrap();
    let incomplete_id =
        federation::spec_source_id(&federation::SourceSpec::new(&incomplete)).unwrap();
    let healthy_id = federation::spec_source_id(&federation::SourceSpec::new(&healthy)).unwrap();
    let fixture = ReadFixture::new().await;
    let scope = open_live_scope(&fixture).await;

    for (tool, args) in [
        ("constellation_search", serde_json::json!({"query":"auth"})),
        ("constellation_get", serde_json::json!({"id":"ADR-002"})),
        ("constellation_graph", serde_json::json!({})),
        ("constellation_impact", serde_json::json!({"id":"ADR-002"})),
        (
            "constellation_pack",
            serde_json::json!({"task":"auth","seeds":["ADR-002"]}),
        ),
    ] {
        let mut strict_args = args.clone();
        strict_args["scope_handle"] = serde_json::json!(scope);
        strict_args["strict"] = serde_json::json!(true);
        let strict = fixture.call(tool, strict_args).await;
        assert_eq!(
            strict.assert_ok()["error"],
            "source_unavailable",
            "{tool} must keep the strict refusal when malformed source is first"
        );

        let mut partial_args = args;
        partial_args["scope_handle"] = serde_json::json!(scope);
        partial_args["strict"] = serde_json::json!(false);
        let partial_env = fixture.call(tool, partial_args).await;
        let partial = partial_env.assert_ok();
        assert!(
            partial["failures"]
                .as_array()
                .is_some_and(|failures| failures.iter().any(|failure| {
                    failure["path"] == "." && failure["reason"] == "source unavailable"
                })),
            "{tool}: {partial}"
        );
        match tool {
            "constellation_search" => {
                let hits = partial["hits"].as_array().unwrap();
                assert!(
                    hits.iter()
                        .any(|hit| hit["source"]["source_id"] == incomplete_id)
                );
                assert!(
                    hits.iter()
                        .any(|hit| hit["source"]["source_id"] == healthy_id)
                );
                assert!(
                    partial["diagnostics"]["sources"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|source| source["source_id"] == incomplete_id
                            && source["coverage"] == "partial")
                );
            }
            "constellation_get" => {
                assert_eq!(partial["result"], "found");
                assert_eq!(partial["source"]["source_id"], healthy_id);
                assert!(
                    partial["body"]
                        .as_str()
                        .unwrap()
                        .contains("Healthy auth source.")
                );
                assert_eq!(partial["sources"].as_array().unwrap().len(), 1);
            }
            "constellation_graph" => {
                let nodes = partial["nodes"].as_array().unwrap();
                assert!(!nodes.is_empty());
                assert!(
                    nodes
                        .iter()
                        .all(|node| node["source"]["source_id"] == healthy_id)
                );
                assert_eq!(partial["sources"].as_array().unwrap().len(), 1);
            }
            "constellation_impact" => {
                let impacted = partial["impacted"].as_array().unwrap();
                assert!(!impacted.is_empty());
                assert!(
                    impacted
                        .iter()
                        .all(|node| node["source"]["source_id"] == healthy_id)
                );
                assert_eq!(partial["sources"].as_array().unwrap().len(), 1);
            }
            "constellation_pack" => {
                let units = partial["units"].as_array().unwrap();
                assert!(!units.is_empty());
                assert!(
                    units
                        .iter()
                        .all(|unit| unit["source"]["source_id"] == healthy_id)
                );
                assert_eq!(partial["sources"].as_array().unwrap().len(), 1);
                assert_eq!(partial["source_complete"], false);
            }
            _ => unreachable!(),
        }
    }

    std::fs::write(incomplete.join("prds/PRD-099-broken.md"), b"---\nid: {\n").unwrap();
    let changed_env = fixture
        .call(
            "constellation_search",
            serde_json::json!({"query":"auth","scope_handle":scope,"strict":false}),
        )
        .await;
    let changed = changed_env.assert_ok();
    assert_eq!(changed["error"], "snapshot_expired");
}

#[tokio::test]
#[serial(env_home)]
async fn stable_incomplete_optional_source_is_allowed_by_default_strict_reads() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let required_root = tmp.path().join("required");
    let optional_root = tmp.path().join("optional");
    for root in [&home, &required_root, &optional_root] {
        std::fs::create_dir_all(root).unwrap();
    }
    pin_home(&home);
    let required = seeded_workspace(&required_root);
    std::fs::remove_file(required.join("adrs/ADR-001-auth.md")).unwrap();
    std::fs::write(
        required.join("adrs/ADR-002-auth.md"),
        "---\nid: ADR-002\nkind: adr\nstatus: accepted\ntitle: Healthy auth\n---\n\nHealthy auth source.\n",
    )
    .unwrap();
    std::fs::write(
        required.join("prds/PRD-002-dependent.md"),
        "---\nid: PRD-002\nkind: prd\nstatus: draft\ntitle: Dependent PRD\nlinks:\n- target: ADR-002\n  relation: based_on\n---\n\nA healthy dependent artifact.\n",
    )
    .unwrap();
    let optional = seeded_workspace(&optional_root);
    std::fs::remove_file(optional.join("adrs/ADR-001-auth.md")).unwrap();
    std::fs::write(
        optional.join("adrs/ADR-003-optional.md"),
        "---\nid: ADR-003\nkind: adr\nstatus: accepted\ntitle: Optional auth\n---\n\nOptional auth source.\n",
    )
    .unwrap();
    std::fs::write(optional.join("prds/PRD-099-broken.md"), b"---\nid: [\n").unwrap();
    let mut reg = registry::ConstellationRegistry::default();
    registry::create(&mut reg, "crew").unwrap();
    registry::add_source(&mut reg, "crew", &required, registry::SourceRole::Required).unwrap();
    registry::add_source(&mut reg, "crew", &optional, registry::SourceRole::Optional).unwrap();
    registry::save(&registry::registry_path(&home), &reg).unwrap();
    let required_id = federation::spec_source_id(&federation::SourceSpec::new(&required)).unwrap();
    let optional_id = federation::spec_source_id(&federation::SourceSpec::new(&optional)).unwrap();
    let fixture = ReadFixture::new().await;
    let scope = open_live_scope(&fixture).await;

    for (tool, args) in [
        ("constellation_search", serde_json::json!({"query":"auth"})),
        ("constellation_get", serde_json::json!({"id":"ADR-002"})),
        ("constellation_graph", serde_json::json!({})),
        ("constellation_impact", serde_json::json!({"id":"ADR-002"})),
        (
            "constellation_pack",
            serde_json::json!({"task":"auth","seeds":["ADR-002"]}),
        ),
    ] {
        let mut args = args;
        args["scope_handle"] = serde_json::json!(scope);
        let result_env = fixture.call(tool, args).await;
        let result = result_env.assert_ok();
        assert!(
            result["failures"]
                .as_array()
                .is_some_and(|failures| failures.iter().any(|failure| {
                    failure["path"] == "." && failure["reason"] == "source unavailable"
                })),
            "{tool}: {result}"
        );
        match tool {
            "constellation_search" => {
                let hits = result["hits"].as_array().unwrap();
                assert!(
                    hits.iter()
                        .any(|hit| hit["source"]["source_id"] == required_id)
                );
                assert!(
                    hits.iter()
                        .any(|hit| hit["source"]["source_id"] == optional_id)
                );
                assert_eq!(result["partial"], true);
            }
            "constellation_get" => {
                assert_eq!(result["result"], "found");
                assert_eq!(result["source"]["source_id"], required_id);
                assert!(
                    result["body"]
                        .as_str()
                        .unwrap()
                        .contains("Healthy auth source.")
                );
                assert_eq!(result["sources"].as_array().unwrap().len(), 1);
            }
            "constellation_graph" => {
                let nodes = result["nodes"].as_array().unwrap();
                assert!(!nodes.is_empty());
                assert!(
                    nodes
                        .iter()
                        .all(|node| node["source"]["source_id"] == required_id)
                );
                assert_eq!(result["sources"].as_array().unwrap().len(), 1);
            }
            "constellation_impact" => {
                let impacted = result["impacted"].as_array().unwrap();
                assert!(!impacted.is_empty());
                assert!(
                    impacted
                        .iter()
                        .all(|node| node["source"]["source_id"] == required_id)
                );
                assert_eq!(result["sources"].as_array().unwrap().len(), 1);
            }
            "constellation_pack" => {
                let units = result["units"].as_array().unwrap();
                assert!(!units.is_empty());
                assert!(
                    units
                        .iter()
                        .all(|unit| unit["source"]["source_id"] == required_id)
                );
                assert_eq!(result["sources"].as_array().unwrap().len(), 1);
                assert_eq!(result["source_complete"], false);
            }
            _ => unreachable!(),
        }
    }
}

#[tokio::test]
#[serial(env_home)]
async fn duplicate_bound_sources_are_rejected_before_live_witness_selection() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let workspace_root = tmp.path().join("workspace");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&workspace_root).unwrap();
    pin_home(&home);
    let source = seeded_workspace(&workspace_root);
    let mut reg = registry::ConstellationRegistry::default();
    registry::create(&mut reg, "crew").unwrap();
    registry::add_source(&mut reg, "crew", &source, registry::SourceRole::Required).unwrap();
    let mut alias = reg.constellations["crew"].sources[0].clone();
    alias.path = format!("{}/.", alias.path.trim_end_matches('/'));
    reg.constellations
        .get_mut("crew")
        .unwrap()
        .sources
        .push(alias);
    registry::save(&registry::registry_path(&home), &reg).unwrap();

    let fixture = ReadFixture::new().await;
    let opened = fixture
        .call("constellation_open", serde_json::json!({}))
        .await;
    assert_eq!(opened.assert_ok()["error"], "no_scope");
}

#[tokio::test]
#[serial(env_home)]
async fn live_scope_rejects_content_change_after_open_for_all_four_handlers() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let workspace = tmp.path().join("workspace");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&workspace).unwrap();
    pin_home(&home);
    let fp = seeded_workspace(&workspace);
    registry_for_source(&home, &fp);

    let fixture = ReadFixture::new().await;
    let scope = open_live_scope(&fixture).await;
    std::fs::write(
        fp.join("adrs/ADR-001-auth.md"),
        "---\nid: ADR-001\nkind: adr\nstatus: accepted\ntitle: Auth storage\n---\n\nChanged body.\n",
    )
    .unwrap();
    assert_live_reads_expired(&fixture, &scope).await;
}

#[tokio::test]
#[serial(env_home)]
async fn live_scope_rejects_deleted_source_after_open_for_all_four_handlers() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let workspace = tmp.path().join("workspace");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&workspace).unwrap();
    pin_home(&home);
    let fp = seeded_workspace(&workspace);
    registry_for_source(&home, &fp);

    let fixture = ReadFixture::new().await;
    let scope = open_live_scope(&fixture).await;
    std::fs::remove_file(fp.join("adrs/ADR-001-auth.md")).unwrap();
    assert_live_reads_expired(&fixture, &scope).await;
}

#[tokio::test]
#[serial(env_home)]
async fn live_scope_rejects_new_ambiguity_after_open() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let workspace = tmp.path().join("workspace");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&workspace).unwrap();
    pin_home(&home);
    let fp = seeded_workspace(&workspace);
    registry_for_source(&home, &fp);

    let fixture = ReadFixture::new().await;
    let scope = open_live_scope(&fixture).await;
    std::fs::write(
        fp.join("adrs/ADR-001-copy.md"),
        "---\nid: ADR-001\nkind: adr\nstatus: accepted\ntitle: Alternate auth storage\n---\n\nAlternate body.\n",
    )
    .unwrap();
    assert_live_reads_expired(&fixture, &scope).await;
}

#[tokio::test]
#[serial(env_home)]
async fn pack_counts_the_serialized_tool_result_envelope() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let workspace = tmp.path().join("workspace");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&workspace).unwrap();
    pin_home(&home);
    let fp = seeded_workspace(&workspace);
    let mut reg = registry::ConstellationRegistry::default();
    registry::create(&mut reg, "crew").unwrap();
    registry::add_source(&mut reg, "crew", &fp, registry::SourceRole::Required).unwrap();
    registry::save(&registry::registry_path(&home), &reg).unwrap();
    let fixture = ReadFixture::new().await;
    let opened = fixture
        .call("constellation_open", serde_json::json!({}))
        .await;
    let scope = opened.assert_ok()["scope_handle"].as_str().unwrap();
    let args = serde_json::json!({"task": "auth \"雪\"", "scope_handle": scope, "byte_cap": 20000});
    let params =
        CallToolRequestParams::new("constellation_pack").with_arguments(value_to_object(args));
    let result = fixture.client.peer().call_tool(params).await.unwrap();
    let measured = serde_json::to_vec(&result).unwrap().len();
    let envelope = CallToolEnvelope::from(result);
    let pack = envelope.assert_ok();
    assert_eq!(
        pack["receipt"]["measured_bytes"].as_u64().unwrap() as usize,
        measured
    );
    assert!(measured <= 20000);
    assert!(
        pack["units"][0]["excerpt"]
            .as_str()
            .unwrap()
            .contains("Body about auth")
    );
}

#[derive(Debug, Clone)]
struct VersionedPackClient(rmcp::model::ProtocolVersion);

impl rmcp::ClientHandler for VersionedPackClient {
    fn get_info(&self) -> rmcp::model::ClientConfig {
        let mut info = rmcp::model::ClientConfig::default();
        info.protocol_version = self.0.clone();
        info
    }
}

#[tokio::test]
#[serial(env_home)]
async fn pack_measurement_matches_both_negotiated_result_shapes() {
    use rmcp::model::{InitializeResult, ProtocolVersion};
    use rmcp::service::serve_directly;
    use rmcp::{ClientHandler, RoleClient, RoleServer};

    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let workspace = tmp.path().join("workspace");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&workspace).unwrap();
    pin_home(&home);
    let fp = seeded_workspace(&workspace);
    let mut reg = registry::ConstellationRegistry::default();
    registry::create(&mut reg, "crew").unwrap();
    registry::add_source(&mut reg, "crew", &fp, registry::SourceRole::Required).unwrap();
    registry::save(&registry::registry_path(&home), &reg).unwrap();
    let audit_dir = TempDir::new().unwrap();
    let audit_home = forgeplan_core::activity::LogHome::for_home(audit_dir.path()).unwrap();

    for version in [ProtocolVersion::V_2025_11_25, ProtocolVersion::V_2026_07_28] {
        let modern = version == ProtocolVersion::V_2026_07_28;
        let handler = VersionedPackClient(version.clone());
        let mut server_info = InitializeResult::default();
        server_info.protocol_version = version;
        let (server_io, client_io) = tokio::io::duplex(64 * 1024);
        let server = serve_directly::<RoleServer, _, _, _, _>(
            forgeplan_mcp::constellation_read::ConstellationReadServer::new()
                .with_audit_home(audit_home.clone()),
            server_io,
            Some(handler.get_info()),
        );
        let server_task = tokio::spawn(async move { server.waiting().await });
        let client =
            serve_directly::<RoleClient, _, _, _, _>(handler, client_io, Some(server_info.into()));
        let open = client
            .call_tool(
                CallToolRequestParams::new("constellation_open")
                    .with_arguments(value_to_object(serde_json::json!({}))),
            )
            .await
            .unwrap();
        let open = CallToolEnvelope::from(open);
        let scope = open.assert_ok()["scope_handle"].as_str().unwrap();
        let result = client
            .call_tool(
                CallToolRequestParams::new("constellation_pack").with_arguments(value_to_object(
                    serde_json::json!({"task":"auth \"雪\"","scope_handle":scope,"byte_cap":20000}),
                )),
            )
            .await
            .unwrap();
        assert_eq!(result.result_type.is_some(), modern);
        let bytes = serde_json::to_vec(&result).unwrap().len();
        let envelope = CallToolEnvelope::from(result);
        assert_eq!(
            envelope.assert_ok()["receipt"]["measured_bytes"]
                .as_u64()
                .unwrap() as usize,
            bytes
        );
        assert!(bytes <= 20000);
        client.cancel().await.unwrap();
        server_task.await.unwrap().unwrap();
    }
}

#[cfg(unix)]
#[tokio::test]
#[serial(env_home)]
async fn pack_refuses_symlink_replacement_after_unreadable_scope_open() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let source = tmp.path().join("source");
    let outside = tmp.path().join("outside");
    for dir in [&home, &source, &outside] {
        std::fs::create_dir_all(dir).unwrap();
    }
    pin_home(&home);
    let root = seeded_workspace(&source);
    let outside_root = seeded_workspace(&outside);
    let mut reg = registry::ConstellationRegistry::default();
    registry::create(&mut reg, "crew").unwrap();
    registry::add_source(&mut reg, "crew", &root, registry::SourceRole::Required).unwrap();
    registry::save(&registry::registry_path(&home), &reg).unwrap();
    std::fs::rename(&root, source.join("saved")).unwrap();
    let fixture = ReadFixture::new().await;
    let opened = fixture
        .call("constellation_open", serde_json::json!({}))
        .await;
    let scope = opened.assert_ok()["scope_handle"].as_str().unwrap();
    std::os::unix::fs::symlink(&outside_root, &root).unwrap();
    let strict = fixture
        .call(
            "constellation_pack",
            serde_json::json!({"task":"auth","scope_handle":scope}),
        )
        .await;
    assert_eq!(strict.assert_ok()["error"], "source_unavailable");
    let partial = fixture
        .call(
            "constellation_pack",
            serde_json::json!({"task":"auth","scope_handle":scope,"strict":false}),
        )
        .await;
    let result = partial.assert_ok();
    assert_eq!(result["source_complete"], false);
    assert!(result["units"].as_array().unwrap().is_empty());
    assert_eq!(result["failures"].as_array().unwrap().len(), 1);
    assert_eq!(result["failures"][0]["path"], ".");
    assert_eq!(result["failures"][0]["reason"], "source unavailable");
}
