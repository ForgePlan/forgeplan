//! C12/C03 — the documented read handlers on a migrated workspace.
//!
//! Two properties are pinned here, and both are about what a read *does not*
//! do:
//!
//! 1. **No legacy tables.** `forgeplan_get` / `list` / `search` on a
//!    workspace that has been cut over to Constellation must not create
//!    `.forgeplan/lance/artifacts.lance`. Opening a `LanceStore` runs schema
//!    migrations and those migrations create tables — so "the read opened a
//!    store" and "the read created a table" are the same event. This test
//!    watches for it on disk instead of trusting the return value: a handler
//!    that answered correctly *and* migrated a legacy table would still fail.
//! 2. **Explicit workspace routing survives the branch.** A query with
//!    `workspace: Y` while the server's own default is X must read only Y. The
//!    source branch is keyed on the *resolved* workspace, so a resolver that
//!    inspected the default's index state would answer from X while claiming Y
//!    — and X's corpus is deliberately different, so that mistake is visible.
//!
//! Every test drives the real handlers over the real JSON-RPC transport. The
//! migrated fixture is built with `maintain_index`, so `CURRENT.json` and
//! `PROTOCOL.json` genuinely exist and the workspace is on the Constellation
//! side of the branch rather than merely declared so.

use std::path::{Path, PathBuf};
#[cfg(not(windows))]
use std::time::Duration;

#[cfg(not(windows))]
use forgeplan_core::constellation::capture::CaptureLimits;
#[cfg(not(windows))]
use forgeplan_core::constellation::facade::MaintainCapability;
use serde_json::json;
use tempfile::TempDir;

mod common;
use common::McpFixture;

/// The legacy tables a read must never bring into existence.
///
/// Named exactly as `LanceStore::init` names them, so the check is "did the
/// read create a table the protocol does not own" rather than "did some file
/// appear under `lance/`".
#[cfg(not(windows))]
fn legacy_tables(ws: &Path) -> Vec<String> {
    let lance = ws.join("lance");
    ["artifacts.lance", "relations.lance", "change_log.lance"]
        .into_iter()
        .filter(|name| lance.join(name).exists())
        .map(str::to_string)
        .collect()
}
#[cfg(not(windows))]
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

fn workspace_snapshot(workspace: &Path) -> std::collections::BTreeMap<PathBuf, Option<Vec<u8>>> {
    let mut files = std::collections::BTreeMap::new();
    let mut dirs = vec![workspace.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let relative = path.strip_prefix(workspace).unwrap().to_path_buf();
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                files.insert(relative, None);
                dirs.push(path);
            } else {
                assert!(kind.is_file(), "unexpected fixture entry: {path:?}");
                files.insert(relative, Some(std::fs::read(path).unwrap()));
            }
        }
    }
    files
}

#[cfg(not(windows))]
fn assert_incomplete_capture(
    result: &common::CallToolEnvelope,
    workspace: &Path,
    relative_path: &str,
) {
    assert!(result.is_error, "{}", result.raw_text);
    let body = result.json.as_ref().expect("typed incomplete-census error");
    assert_eq!(body["error"], "incomplete_capture");
    assert_eq!(body["code"], "incomplete_capture");
    assert_eq!(body["input"], "");
    assert_eq!(body["candidates"], json!([]));
    assert_eq!(body["candidates_text"], "");
    assert!(body["_next_action"].is_string());
    assert!(
        body["message"].as_str().unwrap().contains(relative_path),
        "{body}"
    );
    assert!(!result.raw_text.contains(workspace.to_str().unwrap()));
}

fn write_artifact(ws: &Path, dir: &str, name: &str, contents: &str) {
    let path = ws.join(dir).join(name);
    std::fs::create_dir_all(path.parent().expect("artifact dir")).expect("create dir");
    std::fs::write(path, contents).expect("write artifact");
}

/// A workspace published through `maintain_index` — genuinely migrated.
///
/// `title_token` is a per-workspace string that appears in one artifact's body
/// and nowhere else, so a cross-workspace read is detectable from the response
/// rather than from a path assertion.
#[cfg(not(windows))]
async fn publish_workspace(root: &Path, title_token: &str) -> PathBuf {
    let ws =
        forgeplan_core::workspace::init_workspace(root, "migrated-read").expect("init workspace");
    write_artifact(
        &ws,
        "prds",
        "PRD-001-auth.md",
        &format!(
            "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Auth rewrite\ndepth: standard\n---\n\n## Summary\n\n{title_token}\n"
        ),
    );
    write_artifact(
        &ws,
        "evidence",
        "EVID-001-stress.md",
        "---\nid: EVID-001\nkind: evidence\nstatus: active\ntitle: Stress run\ndepth: standard\nlinks:\n  - target: PRD-001\n    relation: informs\n---\n\nverdict: supports\ncongruence_level: 3\nevidence_type: measurement\n",
    );

    let deadline = std::time::Instant::now() + Duration::from_secs(120);
    let capability = opened_maintenance_capability(&ws, deadline);
    forgeplan_core::constellation::facade::maintain_index(
        &capability,
        CaptureLimits::default(),
        deadline,
    )
    .await
    .expect("bootstrap the Constellation index");

    assert!(
        forgeplan_core::constellation::facade::workspace_is_migrated(&ws),
        "fixture precondition: a published workspace must report as migrated, \
         otherwise this test would silently exercise the legacy branch"
    );
    ws
}

/// An MCP server rooted at `root`, over the real transport.
async fn server_at(root: &Path) -> McpFixture {
    McpFixture::new_rooted(root.to_path_buf()).await
}

#[tokio::test]
#[cfg(not(windows))]
async fn migrated_get_returns_the_capture_and_creates_no_legacy_tables() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = publish_workspace(tmp.path(), "auth-rewrite-marker").await;

    assert!(
        legacy_tables(&ws).is_empty(),
        "precondition: a freshly published workspace holds no legacy tables, found {:?}",
        legacy_tables(&ws)
    );

    let server = server_at(tmp.path()).await;
    let got = server
        .call_tool_json("forgeplan_get", json!({ "id": "PRD-001" }))
        .await;
    let payload = got.assert_ok();

    assert_eq!(
        payload["id"], "PRD-001",
        "the read answers from the capture, got {}",
        got.raw_text
    );
    assert!(
        legacy_tables(&ws).is_empty(),
        "a migrated read must not create legacy tables, found {:?}",
        legacy_tables(&ws)
    );
}

#[tokio::test]
#[cfg(not(windows))]
async fn full_mcp_get_and_list_publish_stale_managed_sources_before_answering() {
    use forgeplan_core::constellation::{facade, storage};

    let tmp = TempDir::new().unwrap();
    let ws = publish_workspace(tmp.path(), "before direct edit").await;
    let lance = ws.join("lance");
    let initial = storage::read_current(&lance).unwrap().unwrap();
    let server = server_at(tmp.path()).await;
    let artifact = ws.join("prds/PRD-001-auth.md");
    let edited = std::fs::read_to_string(&artifact)
        .unwrap()
        .replace("before direct edit", "after direct edit");
    std::fs::write(&artifact, edited).unwrap();

    let missing = server
        .call_tool_json("forgeplan_get", json!({"id": "PRD-999"}))
        .await;
    assert!(missing.is_error, "{}", missing.raw_text);
    assert_eq!(storage::read_current(&lance).unwrap().unwrap(), initial);

    let got = server
        .call_tool_json("forgeplan_get", json!({"id": "PRD-001"}))
        .await;
    assert!(
        got.assert_ok()["body"]
            .as_str()
            .unwrap()
            .contains("after direct edit")
    );
    let observed = facade::open_rooted_canonical_read(&ws, CaptureLimits::default())
        .await
        .unwrap();
    assert!(
        observed.is_persisted(),
        "get answered without publishing the edited census"
    );
    assert_ne!(observed.descriptor(), Some(&initial));
    drop(observed);

    let after_get = storage::read_current(&lance).unwrap().unwrap();
    let unchanged = server
        .call_tool_json("forgeplan_get", json!({"id": "PRD-001"}))
        .await;
    unchanged.assert_ok();
    assert_eq!(storage::read_current(&lance).unwrap().unwrap(), after_get);

    write_artifact(
        &ws,
        "notes",
        "NOTE-001-new.md",
        "---\nid: NOTE-001\nkind: note\nstatus: draft\ntitle: Local addition\n---\n\nAdded outside MCP.\n",
    );
    std::fs::remove_file(artifact).unwrap();
    let listed = server.call_tool_json("forgeplan_list", json!({})).await;
    let records = listed.assert_ok()["artifacts"].as_array().unwrap();
    assert!(records.iter().any(|row| row["id"] == "NOTE-001"));
    assert!(!records.iter().any(|row| row["id"] == "PRD-001"));
    let observed = facade::open_rooted_canonical_read(&ws, CaptureLimits::default())
        .await
        .unwrap();
    assert!(
        observed.is_persisted(),
        "list answered without publishing additions and removals"
    );
    assert_ne!(observed.descriptor(), Some(&after_get));
    assert!(legacy_tables(&ws).is_empty());
}

#[tokio::test]
#[cfg(not(windows))]
async fn migrated_list_and_search_answer_and_create_no_legacy_tables() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = publish_workspace(tmp.path(), "auth-rewrite-marker").await;

    let server = server_at(tmp.path()).await;

    let listed = server.call_tool_json("forgeplan_list", json!({})).await;
    assert_eq!(
        listed.assert_ok()["total"],
        2,
        "both captured artifacts are listed"
    );

    let searched = server
        .call_tool_json("forgeplan_search", json!({ "query": "auth rewrite" }))
        .await;
    let hits = searched.assert_ok()["total"]
        .as_u64()
        .expect("numeric total");
    assert!(
        hits >= 1,
        "the migrated read answers the query from the capture, got {}",
        searched.raw_text
    );
    assert_eq!(searched.assert_ok()["coverage"]["semantic"], false);

    assert!(
        legacy_tables(&ws).is_empty(),
        "a migrated read must not create legacy tables, found {:?}",
        legacy_tables(&ws)
    );
}

#[tokio::test]
#[cfg(not(windows))]
async fn migrated_graph_and_validate_answer_and_create_no_legacy_tables() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = publish_workspace(tmp.path(), "auth-rewrite-marker").await;

    let server = server_at(tmp.path()).await;

    let graphed = server.call_tool_json("forgeplan_graph", json!({})).await;
    let mermaid = graphed.assert_ok()["mermaid"]
        .as_str()
        .expect("mermaid render")
        .to_string();
    assert!(
        mermaid.contains("PRD-001") && mermaid.contains("EVID-001"),
        "the migrated graph must render the declared evidence link, got {mermaid:?}"
    );

    let validated = server
        .call_tool_json("forgeplan_validate", json!({ "id": "PRD-001" }))
        .await;
    assert_eq!(validated.assert_ok()["total_artifacts"], 1);
    let all = server.call_tool_json("forgeplan_validate", json!({})).await;
    assert_eq!(all.assert_ok()["total_artifacts"], 2);

    assert!(
        legacy_tables(&ws).is_empty(),
        "a migrated read must not create legacy tables, found {:?}",
        legacy_tables(&ws)
    );
}

#[tokio::test]
async fn an_explicit_workspace_param_reads_that_workspace_not_the_default() {
    let default_tmp = TempDir::new().expect("tempdir for default");
    let target_tmp = TempDir::new().expect("tempdir for target");

    #[cfg(not(windows))]
    let (x, y) = {
        let x = publish_workspace(default_tmp.path(), "default-workspace-only-marker").await;
        let y = publish_workspace(target_tmp.path(), "target-workspace-only-marker").await;
        (x, y)
    };
    #[cfg(windows)]
    let (x, y) = {
        let x = forgeplan_core::workspace::init_workspace(default_tmp.path(), "raw-default")
            .expect("initialize default canonical workspace");
        let y = forgeplan_core::workspace::init_workspace(target_tmp.path(), "raw-target")
            .expect("initialize target canonical workspace");
        write_artifact(
            &x,
            "prds",
            "default.md",
            "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Default\n---\n\ndefault-workspace-only-marker\n",
        );
        write_artifact(
            &y,
            "prds",
            "target.md",
            "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Target\n---\n\ntarget-workspace-only-marker\n",
        );
        (x, y)
    };
    #[cfg(windows)]
    let before_x = workspace_snapshot(&x);
    #[cfg(windows)]
    let before_y = workspace_snapshot(&y);

    let server = server_at(default_tmp.path()).await;
    let got = server
        .call_tool_json(
            "forgeplan_get",
            json!({ "id": "PRD-001", "workspace": y.to_string_lossy() }),
        )
        .await;
    let payload = got.assert_ok();

    assert_eq!(payload["id"], "PRD-001");
    assert_eq!(payload["canonical_key"], "PRD-001");
    let body = payload["body"].as_str().unwrap_or_default();
    assert!(
        body.contains("target-workspace-only-marker"),
        "the read must come from Y, got body {body:?}"
    );
    assert!(
        !body.contains("default-workspace-only-marker"),
        "the read must not come from the server's default workspace X, got {body:?}"
    );

    #[cfg(not(windows))]
    {
        assert!(
            legacy_tables(&y).is_empty(),
            "reading Y through an explicit param must not create legacy tables in Y"
        );
        assert!(
            legacy_tables(&x).is_empty(),
            "reading Y must not touch the default workspace X's tables either"
        );
    }
    #[cfg(windows)]
    {
        assert_eq!(workspace_snapshot(&x), before_x);
        assert_eq!(workspace_snapshot(&y), before_y);
        assert!(!x.join("lance").exists());
        assert!(!y.join("lance").exists());
        assert!(!x.join("lance/CURRENT.json").exists());
        assert!(!y.join("lance/CURRENT.json").exists());
    }
}

#[tokio::test]
async fn an_explicit_workspace_param_searches_that_workspace_not_the_default() {
    let default_tmp = TempDir::new().expect("tempdir for default");
    let target_tmp = TempDir::new().expect("tempdir for target");

    #[cfg(not(windows))]
    let (x, y) = {
        let x = publish_workspace(default_tmp.path(), "originworkspacesentinel").await;
        let y = publish_workspace(target_tmp.path(), "targetworkspacesentinel").await;
        (x, y)
    };
    #[cfg(windows)]
    let (x, y) = {
        let x = forgeplan_core::workspace::init_workspace(default_tmp.path(), "raw-default")
            .expect("initialize default canonical workspace");
        let y = forgeplan_core::workspace::init_workspace(target_tmp.path(), "raw-target")
            .expect("initialize target canonical workspace");
        write_artifact(
            &x,
            "prds",
            "default.md",
            "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Default\n---\n\noriginworkspacesentinel\n",
        );
        write_artifact(
            &y,
            "prds",
            "target.md",
            "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Target\n---\n\ntargetworkspacesentinel\n",
        );
        (x, y)
    };
    #[cfg(windows)]
    let before_x = workspace_snapshot(&x);
    #[cfg(windows)]
    let before_y = workspace_snapshot(&y);
    let server = server_at(default_tmp.path()).await;
    // The Windows fixture is Markdown-only. This checks workspace isolation,
    // not access to the runner account's shared semantic model state.
    let mode = if cfg!(windows) { "keyword" } else { "smart" };
    let scoped = server
        .call_tool_json(
            "forgeplan_search",
            json!({ "query": "targetworkspacesentinel", "mode": mode, "workspace": y.to_string_lossy() }),
        )
        .await;
    let scoped_payload = scoped.assert_ok();
    assert!(scoped_payload["total"].as_u64().expect("numeric total") >= 1);
    assert!(
        scoped_payload["results"]
            .as_array()
            .unwrap()
            .iter()
            .any(|hit| hit["canonical_key"] == "PRD-001")
    );

    // The same query against X must not see Y's token — the branch reads the
    // resolved workspace's own index state, not the server's.
    let unscoped = server
        .call_tool_json(
            "forgeplan_search",
            json!({ "query": "targetworkspacesentinel", "mode": mode }),
        )
        .await;
    assert_eq!(
        unscoped.assert_ok()["total"],
        0,
        "a default-scoped search must not see the other workspace's artifact"
    );
    #[cfg(not(windows))]
    {
        assert!(legacy_tables(&x).is_empty());
        assert!(legacy_tables(&y).is_empty());
    }
    #[cfg(windows)]
    {
        assert_eq!(workspace_snapshot(&x), before_x);
        assert_eq!(workspace_snapshot(&y), before_y);
        assert!(!x.join("lance").exists());
        assert!(!y.join("lance").exists());
    }
}

#[tokio::test]
#[cfg(not(windows))]
async fn a_non_migrated_workspace_still_answers_from_the_legacy_store() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = forgeplan_core::workspace::init_workspace(tmp.path(), "legacy-read")
        .expect("init workspace");

    // A legacy workspace is one the store owns. Seed it the way the existing
    // fixture does so the branch under test is the source, not the data.
    let lock = forgeplan_core::workspace::acquire_workspace_lock(&ws)
        .await
        .unwrap();
    let store = forgeplan_core::db::store::LanceStore::init_new(&ws, &lock)
        .await
        .expect("init legacy store");
    store
        .create_artifact_for_test(
            &lock,
            &forgeplan_core::db::store::NewArtifact {
                canonical_key: "PRD-001".into(),
                id: "PRD-001".into(),
                kind: "prd".into(),
                status: "draft".into(),
                title: "Legacy artifact".into(),
                body: "## Summary\n\nLegacy body.\n".into(),
                depth: "standard".into(),
                author: None,
                parent_epic: None,
                valid_until: None,
                tags: Vec::new(),
            },
        )
        .await
        .expect("seed legacy row");
    std::fs::write(
        ws.join("prds/PRD-001-legacy-artifact.md"),
        "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Legacy artifact\n---\n\n## Summary\n\nLegacy body.\n",
    ).expect("seed the canonical legacy document");
    drop(lock);
    drop(store);

    assert!(
        !forgeplan_core::constellation::facade::workspace_is_migrated(&ws),
        "fixture precondition: an unindexed workspace is not migrated"
    );

    let server = server_at(tmp.path()).await;
    let got = server
        .call_tool_json("forgeplan_get", json!({ "id": "PRD-001" }))
        .await;
    assert_eq!(
        got.assert_ok()["id"],
        "PRD-001",
        "the legacy fallback still answers reads, got {}",
        got.raw_text
    );
    let phase = server
        .call_tool_json("forgeplan_phase", json!({"id": "PRD-001"}))
        .await;
    assert_eq!(phase.assert_ok()["current_phase"], "unknown");
    let targeted = server
        .call_tool_json("forgeplan_validate", json!({"id": "PRD-001"}))
        .await;
    assert_eq!(targeted.assert_ok()["total_artifacts"], 1);
    let all = server.call_tool_json("forgeplan_validate", json!({})).await;
    assert_eq!(all.assert_ok()["total_artifacts"], 1);
}

// ---------------------------------------------------------------------------
// forgeplan_score — the full AssuranceReport, computed from the capture
// ---------------------------------------------------------------------------

/// A published workspace whose graph is deep enough to score: two packs
/// inform PRD-001, PRD-001 is based on an ACTIVE ADR-001, and that ADR is
/// itself informed by a weaker pack.
///
/// The dependency is what separates a real recursive report from a scalar
/// recomputed from the artifact's own packs: ADR-001 is the weakest link,
/// and it is weaker than PRD-001's own evidence.
#[cfg(not(windows))]
async fn publish_scored_workspace(root: &Path, superseded_pack: bool) -> PathBuf {
    let ws =
        forgeplan_core::workspace::init_workspace(root, "migrated-score").expect("init workspace");
    write_artifact(
        &ws,
        "prds",
        "PRD-001-auth.md",
        "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Auth rewrite\ndepth: standard\nlinks:\n  - target: ADR-001\n    relation: based_on\n---\n\n## Summary\n\nRework the login flow.\n",
    );
    write_artifact(
        &ws,
        "adrs",
        "ADR-001-session.md",
        "---\nid: ADR-001\nkind: adr\nstatus: active\ntitle: Session strategy\ndepth: standard\n---\n\n## Decision\n\nRotate opaque sessions.\n",
    );
    write_artifact(
        &ws,
        "evidence",
        "EVID-001-loadtest.md",
        "---\nid: EVID-001\nkind: evidence\nstatus: active\ntitle: Load test run\ndepth: standard\nlinks:\n  - target: PRD-001\n    relation: informs\n---\n\n## Structured Fields\n\nverdict: supports\ncongruence_level: 3\nevidence_type: test\n",
    );
    // EVID-002 sits exactly on the pack-status boundary: the same pack either
    // counts (active) or is displaced from the min (superseded).
    write_artifact(
        &ws,
        "evidence",
        "EVID-002-benchmark.md",
        &format!(
            "---\nid: EVID-002\nkind: evidence\nstatus: {}\ntitle: Benchmark run\ndepth: standard\nlinks:\n  - target: PRD-001\n    relation: informs\n---\n\n## Structured Fields\n\nverdict: weakens\ncongruence_level: 3\nevidence_type: benchmark\n",
            if superseded_pack {
                "superseded"
            } else {
                "active"
            }
        ),
    );
    write_artifact(
        &ws,
        "evidence",
        "EVID-003-audit.md",
        "---\nid: EVID-003\nkind: evidence\nstatus: active\ntitle: External audit\ndepth: standard\nlinks:\n  - target: ADR-001\n    relation: informs\n---\n\n## Structured Fields\n\nverdict: weakens\ncongruence_level: 3\nevidence_type: audit\n",
    );

    let deadline = std::time::Instant::now() + Duration::from_secs(120);
    let capability = opened_maintenance_capability(&ws, deadline);
    forgeplan_core::constellation::facade::maintain_index(
        &capability,
        CaptureLimits::default(),
        deadline,
    )
    .await
    .expect("bootstrap the Constellation index");

    assert!(
        forgeplan_core::constellation::facade::workspace_is_migrated(&ws),
        "fixture precondition: a published workspace must report as migrated, \
         otherwise this test would silently exercise the legacy branch"
    );
    assert!(
        legacy_tables(&ws).is_empty(),
        "fixture precondition: a published workspace holds no legacy tables, found {:?}",
        legacy_tables(&ws)
    );
    ws
}

#[cfg(not(windows))]
fn close(actual: f64, expected: f64) -> bool {
    (actual - expected).abs() < 1e-9
}

/// `forgeplan_score` returns the whole report on a migrated workspace:
/// weakest link, factor list, per-pack breakdown, F-G-R — and creates no
/// legacy table.
///
/// The tool used to refuse here, because `weakest_link` and the factor list
/// were only reachable through the legacy relation graph. The migrated
/// workspace has the same graph in its canonical Markdown, so the same
/// engine runs over the same capture.
#[tokio::test]
#[cfg(not(windows))]
async fn migrated_score_returns_the_full_assurance_report() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = publish_scored_workspace(tmp.path(), false).await;

    let server = server_at(tmp.path()).await;
    let scored = server
        .call_tool_json("forgeplan_score", json!({ "id": "PRD-001" }))
        .await;
    let payload = scored.assert_ok();

    // PRD-001's own packs: EVID-001 supports/test/CL3 → 1.0 and
    // EVID-002 weakens/benchmark/CL3 → 0.4. So self_score is 0.4.
    let self_score = payload["self_score"].as_f64().expect("numeric self_score");
    assert!(
        close(self_score, 0.4),
        "the weakest own pack must set the self score, got {self_score} in {payload}"
    );

    // ADR-001's own pack weakens/audit/CL3 → 0.3, less the CL2 `based_on`
    // penalty → ~0.2. That is BELOW PRD-001's own evidence, so a report that
    // never walked the graph would answer 0.4 here.
    let r_eff = payload["r_eff"].as_f64().expect("numeric r_eff");
    assert!(
        close(r_eff, 0.2),
        "the recursive dependency must constrain the final score, got {r_eff} in {payload}"
    );
    assert_eq!(
        payload["weakest_link"].as_str(),
        Some("ADR-001"),
        "the weakest link must be attributed, got {}",
        scored.raw_text
    );
    assert!(
        payload["factors"]
            .as_array()
            .expect("factors is a list")
            .iter()
            .filter_map(|f| f.as_str())
            .any(|f| f.contains("CL penalty applied for ADR-001 (relation: based_on)")),
        "the relation penalty must be reported, got {}",
        payload["factors"]
    );

    // The flat breakdown an agent reads: only PRD-001's own packs, in id
    // order, each with its own raw score and eligibility flag.
    let evidence = payload["evidence"].as_array().expect("evidence is a list");
    assert_eq!(
        evidence.len(),
        2,
        "ADR-001's own pack belongs to ADR-001's breakdown, got {evidence:?}"
    );
    assert_eq!(evidence[0]["id"], "EVID-001");
    assert_eq!(evidence[1]["id"], "EVID-002");
    assert_eq!(evidence[1]["verdict"], "Weakens");
    assert_eq!(evidence[0]["excluded"], json!(false));

    // The link count that F-G-R weighs is the count the CAPTURE saw, not a
    // store query: three edges touch PRD-001 (two packs in, one dependency
    // out). Holding r_eff and the workspace weights fixed, only the link
    // count can move reliability — so this pins `relation_link_count` on the
    // migrated branch.
    let weights = forgeplan_core::workspace::load_config(&ws)
        .ok()
        .and_then(|c| c.fpf.map(|f| f.weights));
    let expected_reliability =
        forgeplan_core::scoring::fgr::compute_reliability(r_eff, 3, false, weights.as_ref());
    let reliability = payload["reliability"]
        .as_f64()
        .expect("numeric reliability");
    assert!(
        close(reliability, expected_reliability),
        "F-G-R reliability must come from the captured link count (3), got {reliability}, \
         expected {expected_reliability}"
    );

    assert!(
        payload["overall_grade"].is_string(),
        "F-G-R must come from the same captured record, got {}",
        scored.raw_text
    );

    assert!(
        legacy_tables(&ws).is_empty(),
        "a migrated score must not create legacy tables, found {:?}",
        legacy_tables(&ws)
    );
}

/// ADR-020 boundary on a migrated workspace: a superseded pack leaves the
/// weakest-link min, stays listed with `excluded: true`, and is named in the
/// factors — the same displacement the legacy path reports.
#[tokio::test]
#[cfg(not(windows))]
async fn a_superseded_pack_leaves_the_min_on_a_migrated_workspace() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = publish_scored_workspace(tmp.path(), true).await;

    let server = server_at(tmp.path()).await;

    // ADR-001 first: its own pack is the only one linked to it, so this
    // answers from a single-pack population and proves EVID-002 (linked to
    // PRD-001) did not leak in.
    let scored = server
        .call_tool_json("forgeplan_score", json!({ "id": "ADR-001" }))
        .await;
    let payload = scored.assert_ok();
    let evidence = payload["evidence"].as_array().expect("evidence is a list");
    assert_eq!(
        evidence.len(),
        1,
        "only the packs linked to ADR-001 belong here, got {}",
        scored.raw_text
    );
    assert_eq!(evidence[0]["id"], "EVID-003");
    let r_eff = payload["r_eff"].as_f64().expect("numeric r_eff");
    assert!(
        close(r_eff, 0.3),
        "weakens/audit/CL3 scores 0.5 - 0.2, got {r_eff} in {payload}"
    );

    // Two edges touch ADR-001 (EVID-003 informs in, PRD-001 based_on out) —
    // the count the capture saw. The earlier draft of this test asserted 1
    // (only EVID-003) and failed because `relation_link_count` counts every
    // edge whose source OR target matches, including PRD-001's based_on.
    let weights = forgeplan_core::workspace::load_config(&ws)
        .ok()
        .and_then(|c| c.fpf.map(|f| f.weights));
    let expected_reliability =
        forgeplan_core::scoring::fgr::compute_reliability(r_eff, 2, false, weights.as_ref());
    let reliability = payload["reliability"]
        .as_f64()
        .expect("numeric reliability");
    assert!(
        close(reliability, expected_reliability),
        "F-G-R reliability must come from the captured link count (2), got {reliability}, \
         expected {expected_reliability}"
    );

    // PRD-001, whose weaker pack was displaced: its own score rises to the
    // remaining active pack, and the displaced pack stays listed, marked, and
    // named in the factors.
    let prd = server
        .call_tool_json("forgeplan_score", json!({ "id": "PRD-001" }))
        .await;
    let prd_payload = prd.assert_ok();
    let prd_evidence = prd_payload["evidence"]
        .as_array()
        .expect("evidence is a list");
    assert_eq!(prd_evidence.len(), 2, "the displaced pack stays listed");
    let superseded = prd_evidence
        .iter()
        .find(|e| e["id"] == "EVID-002")
        .expect("EVID-002 is listed");
    assert_eq!(superseded["excluded"], json!(true));
    assert_eq!(superseded["status"], "superseded");
    assert!(
        prd_payload["factors"]
            .as_array()
            .expect("factors is a list")
            .iter()
            .filter_map(|f| f.as_str())
            .any(|f| f.contains("Skipped EVID-002 (status: superseded)")),
        "the displacement must be auditable, not silent, got {}",
        prd_payload["factors"]
    );
    let self_score = prd_payload["self_score"]
        .as_f64()
        .expect("numeric self_score");
    assert!(
        close(self_score, 1.0),
        "with the weakens pack displaced, only the supporting pack counts, got {self_score}"
    );

    assert!(
        legacy_tables(&ws).is_empty(),
        "a migrated score must not create legacy tables, found {:?}",
        legacy_tables(&ws)
    );
}

#[tokio::test]
#[cfg(not(windows))]
async fn migrated_get_uses_collision_inventory_but_list_and_search_refuse_it() {
    let tmp = TempDir::new().unwrap();
    let ws = publish_workspace(tmp.path(), "unique payload marker").await;
    write_artifact(
        &ws,
        "prds",
        "PRD-020-alpha.md",
        "---\nid: PRD-020\nkind: prd\nstatus: draft\ntitle: Alpha\nslug: prd-contested\n---\nAlpha body\n",
    );
    write_artifact(
        &ws,
        "prds",
        "PRD-021-beta.md",
        "---\nid: PRD-021\nkind: prd\nstatus: draft\ntitle: Beta\nslug: prd-contested\n---\nBeta body\n",
    );
    let server = server_at(tmp.path()).await;
    for selector in ["prd-contested", "PRD-020", "PRD-021"] {
        let result = server
            .call_tool_json("forgeplan_get", json!({"id": selector}))
            .await;
        assert!(result.is_error, "{}", result.raw_text);
        for expected in [
            "conflicting_canonical_key",
            "Alpha",
            "Beta",
            "PRD-020-alpha.md",
            "PRD-021-beta.md",
        ] {
            assert!(
                result.raw_text.contains(expected),
                "missing {expected}: {}",
                result.raw_text
            );
        }
    }
    let result = server
        .call_tool_json("forgeplan_get", json!({"id": "PRD-001"}))
        .await;
    assert!(
        result.assert_ok()["body"]
            .as_str()
            .unwrap()
            .contains("unique payload marker")
    );
    assert!(
        server
            .call_tool_json("forgeplan_list", json!({}))
            .await
            .is_error
    );
    assert!(
        server
            .call_tool_json("forgeplan_search", json!({"query": "unique"}))
            .await
            .is_error
    );
    write_artifact(&ws, "prds", "broken.md", "---\nid: [unclosed\n");
    let before = workspace_snapshot(&ws);
    for (tool, args) in [
        ("forgeplan_get", json!({"id": "PRD-001"})),
        ("forgeplan_get", json!({"id": "prd-contested"})),
        ("forgeplan_list", json!({})),
        (
            "forgeplan_search",
            json!({"query": "unique", "mode": "keyword"}),
        ),
        ("forgeplan_constellation_get", json!({"key": "PRD-001"})),
        ("forgeplan_constellation_status", json!({})),
        ("forgeplan_constellation_search", json!({"query": "unique"})),
    ] {
        let result = server.call_tool_json(tool, args).await;
        assert_incomplete_capture(&result, &ws, "prds/broken.md");
    }
    assert_eq!(workspace_snapshot(&ws), before);
}

#[tokio::test]
#[cfg(not(windows))]
async fn selector_get_checks_managed_index_integrity_before_success_or_absence() {
    use forgeplan_core::constellation::{manifest::TABLE_ARTIFACTS_V1, storage};
    for collision in [false, true] {
        for damage in ["current", "manifest", "table"] {
            let tmp = TempDir::new().unwrap();
            let ws = publish_workspace(tmp.path(), "integrity payload").await;
            if collision {
                write_artifact(
                    &ws,
                    "prds",
                    "PRD-020-alpha.md",
                    "---\nid: PRD-020\nkind: prd\nstatus: draft\ntitle: Alpha\nslug: prd-contested\n---\nAlpha\n",
                );
                write_artifact(
                    &ws,
                    "prds",
                    "PRD-021-beta.md",
                    "---\nid: PRD-021\nkind: prd\nstatus: draft\ntitle: Beta\nslug: prd-contested\n---\nBeta\n",
                );
            }
            let server = server_at(tmp.path()).await;
            let before = server
                .call_tool_json("forgeplan_get", json!({"id": "PRD-001"}))
                .await;
            assert!(
                before.assert_ok()["body"]
                    .as_str()
                    .unwrap()
                    .contains("integrity payload")
            );
            let root = ws.join("lance");
            let descriptor = storage::read_current(&root).unwrap().unwrap();
            match damage {
                "current" => std::fs::write(root.join("CURRENT.json"), b"{broken").unwrap(),
                "manifest" => {
                    std::fs::write(root.join(descriptor.manifest_path), b"{broken").unwrap()
                }
                "table" => {
                    std::fs::remove_dir_all(root.join(format!("{TABLE_ARTIFACTS_V1}.lance")))
                        .unwrap()
                }
                _ => unreachable!(),
            }
            let damaged = workspace_snapshot(&ws);
            let mut selectors = vec!["PRD-001", "PRD-999"];
            if collision {
                selectors.extend(["PRD-020", "prd-contested"]);
            }
            for selector in selectors {
                let result = server
                    .call_tool_json("forgeplan_get", json!({"id": selector}))
                    .await;
                assert!(
                    result.is_error && result.raw_text.contains("index_generation_unavailable"),
                    "{damage}, collision={collision}, {selector}: {}",
                    result.raw_text
                );
            }
            assert_eq!(workspace_snapshot(&ws), damaged);
        }
    }
}

#[tokio::test]
#[cfg(not(windows))]
async fn phase_and_targeted_validate_use_selector_capture_without_partial_writes() {
    let tmp = TempDir::new().unwrap();
    let ws = publish_workspace(tmp.path(), "unique").await;
    write_artifact(
        &ws,
        "notes",
        "NOTE-001-unique.md",
        "---\nid: NOTE-001\nkind: note\nstatus: draft\ntitle: Unique\nslug: note-unique\ndepth: tactical\n---\n\nA complete note.\n",
    );
    write_artifact(
        &ws,
        "notes",
        "NOTE-002-no-sidecar.md",
        "---\nid: NOTE-002\nkind: note\nstatus: draft\ntitle: No sidecar\nslug: note-no-sidecar\ndepth: tactical\n---\n\nA complete note.\n",
    );
    write_artifact(
        &ws,
        "prds",
        "PRD-020-alpha.md",
        "---\nid: PRD-020\nkind: prd\nstatus: draft\ntitle: Alpha\nslug: prd-contested\n---\nAlpha\n",
    );
    write_artifact(
        &ws,
        "prds",
        "PRD-021-beta.md",
        "---\nid: PRD-021\nkind: prd\nstatus: draft\ntitle: Beta\nslug: prd-contested\n---\nBeta\n",
    );
    for (name, slug) in [("PRD-030-one.md", "prd-one"), ("PRD-030-two.md", "prd-two")] {
        write_artifact(
            &ws,
            "prds",
            name,
            &format!(
                "---\nid: PRD-030\nkind: prd\nstatus: draft\ntitle: {slug}\nslug: {slug}\n---\nBody\n"
            ),
        );
    }
    let mut state = forgeplan_core::phase::initial_state("NOTE-001", None);
    state.canonical_key = Some("note-unique".into());
    forgeplan_core::phase::store::write_phase(&ws, &state)
        .await
        .unwrap();
    let state_path = forgeplan_core::phase::state_path(&ws, "note-unique");
    let before = std::fs::read(&state_path).unwrap();
    let server = server_at(tmp.path()).await;
    for tool in ["forgeplan_phase", "forgeplan_validate"] {
        for selector in ["prd-contested", "PRD-020", "PRD-021"] {
            let result = server.call_tool_json(tool, json!({"id": selector})).await;
            assert!(
                result.is_error && result.raw_text.contains("conflicting_canonical_key"),
                "{tool}: {}",
                result.raw_text
            );
        }
        let ambiguous = server.call_tool_json(tool, json!({"id": "PRD-030"})).await;
        assert!(
            ambiguous.is_error && ambiguous.raw_text.contains("ambiguous"),
            "{tool}: {}",
            ambiguous.raw_text
        );
    }
    let phase = server
        .call_tool_json("forgeplan_phase", json!({"id": "NOTE-001"}))
        .await;
    assert_eq!(phase.assert_ok()["current_phase"], "shape");
    let validation = server
        .call_tool_json("forgeplan_validate", json!({"id": "NOTE-001"}))
        .await;
    let result = validation.assert_ok();
    assert_eq!(result["total_passed"], 1);
    assert_eq!(result["results"][0]["canonical_key"], "note-unique");
    let fresh_sidecar = forgeplan_core::phase::state_path(&ws, "note-no-sidecar");
    let session_path = ws.join("session.yaml");
    let session_before = std::fs::read(&session_path).ok();
    let fresh = server
        .call_tool_json("forgeplan_validate", json!({"id": "NOTE-002"}))
        .await;
    assert_eq!(fresh.assert_ok()["total_passed"], 1);
    assert!(!fresh_sidecar.exists());
    assert_eq!(std::fs::read(session_path).ok(), session_before);
    assert_eq!(std::fs::read(&state_path).unwrap(), before);
    assert!(
        server
            .call_tool_json("forgeplan_validate", json!({}))
            .await
            .is_error
    );
    assert!(legacy_tables(&ws).is_empty());

    write_artifact(&ws, "prds", "broken.md", "---\nid: [unclosed\n");
    let incomplete = workspace_snapshot(&ws);
    for tool in ["forgeplan_phase", "forgeplan_validate"] {
        for selector in ["NOTE-001", "prd-contested", "PRD-030"] {
            let result = server.call_tool_json(tool, json!({"id": selector})).await;
            assert_incomplete_capture(&result, &ws, "prds/broken.md");
        }
    }
    assert_eq!(std::fs::read(state_path).unwrap(), before);
    assert_eq!(workspace_snapshot(&ws), incomplete);
}

#[tokio::test]
#[cfg(not(windows))]
async fn phase_resolves_legacy_alias_sidecar_without_moving_it() {
    let tmp = TempDir::new().unwrap();
    let ws = publish_workspace(tmp.path(), "unique").await;
    write_artifact(
        &ws,
        "notes",
        "NOTE-001-unique.md",
        "---\nid: NOTE-001\nkind: note\nstatus: draft\ntitle: Unique\nslug: note-unique\n---\n\nA note.\n",
    );
    let mut state = forgeplan_core::phase::initial_state("NOTE-001", None);
    state.canonical_key = None;
    forgeplan_core::phase::store::write_phase(&ws, &state)
        .await
        .unwrap();
    let alias_path = forgeplan_core::phase::state_path(&ws, "NOTE-001");
    let before = std::fs::read(&alias_path).unwrap();
    let server = server_at(tmp.path()).await;
    let phase = server
        .call_tool_json("forgeplan_phase", json!({"id": "note-unique"}))
        .await;
    assert_eq!(phase.assert_ok()["current_phase"], "shape");
    assert_eq!(std::fs::read(alias_path).unwrap(), before);
    assert!(!forgeplan_core::phase::state_path(&ws, "note-unique").exists());
}

#[tokio::test]
#[cfg(not(windows))]
async fn phase_and_validate_refuse_damaged_managed_indexes() {
    use forgeplan_core::constellation::{manifest::TABLE_ARTIFACTS_V1, storage};
    for (collision, damage) in [false, true].into_iter().flat_map(|collision| {
        ["current", "manifest", "table"]
            .into_iter()
            .map(move |damage| (collision, damage))
    }) {
        let tmp = TempDir::new().unwrap();
        let ws = publish_workspace(tmp.path(), "integrity").await;
        if collision {
            write_artifact(
                &ws,
                "prds",
                "PRD-020-alpha.md",
                "---\nid: PRD-020\nkind: prd\nstatus: draft\ntitle: Alpha\nslug: prd-contested\n---\nAlpha\n",
            );
            write_artifact(
                &ws,
                "prds",
                "PRD-021-beta.md",
                "---\nid: PRD-021\nkind: prd\nstatus: draft\ntitle: Beta\nslug: prd-contested\n---\nBeta\n",
            );
        }
        let server = server_at(tmp.path()).await;
        let state_dir = ws.join("state");
        let session = ws.join("session.yaml");
        let session_before = std::fs::read(&session).ok();
        for tool in ["forgeplan_phase", "forgeplan_validate"] {
            let missing = server.call_tool_json(tool, json!({"id": "PRD-999"})).await;
            assert!(
                missing.is_error && missing.raw_text.contains("not found"),
                "{tool}: {}",
                missing.raw_text
            );
            if collision {
                let contested = server.call_tool_json(tool, json!({"id": "PRD-020"})).await;
                assert!(
                    contested.is_error && contested.raw_text.contains("conflicting_canonical_key"),
                    "{tool}: {}",
                    contested.raw_text
                );
            }
        }
        let root = ws.join("lance");
        let descriptor = storage::read_current(&root).unwrap().unwrap();
        match damage {
            "current" => std::fs::write(root.join("CURRENT.json"), b"{broken").unwrap(),
            "manifest" => std::fs::write(root.join(descriptor.manifest_path), b"{broken").unwrap(),
            "table" => {
                std::fs::remove_dir_all(root.join(format!("{TABLE_ARTIFACTS_V1}.lance"))).unwrap()
            }
            _ => unreachable!(),
        }
        for tool in ["forgeplan_phase", "forgeplan_validate"] {
            for selector in ["PRD-001", "PRD-999"] {
                let result = server.call_tool_json(tool, json!({"id": selector})).await;
                assert!(
                    result.is_error && !result.raw_text.contains("not_found"),
                    "{damage}, {tool}: {}",
                    result.raw_text
                );
            }
        }
        assert!(!state_dir.join("PRD-001.yaml").exists());
        assert!(!state_dir.join("PRD-020.yaml").exists());
        assert!(!state_dir.join("prd-contested.yaml").exists());
        assert_eq!(std::fs::read(session).ok(), session_before);
    }
}
