//! The shared resolution contract, seen from the MCP side.
//!
//! SPEC-009 freezes the resolution order and the error taxonomy; this file
//! pins the MCP half of it:
//!
//! * the refusal kinds stay apart — `not_found`, `ambiguous`,
//!   `conflicting_canonical_key`, `invalid_selector` and
//!   `incomplete_capture` are five different facts, and none of them
//!   collapses into "not found";
//! * an ambiguous reference reaches the agent as a tool error that carries
//!   a machine-readable code, the input and the candidates — and no
//!   absolute path;
//! * a source-qualified get names ONE source and returns that source's
//!   exact body, while an unqualified get over the same scope reports the
//!   ambiguity explicitly (SPEC-009 scenario V4).

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use forgeplan_core::artifact::canonical_key::ArtifactCandidate;
use forgeplan_core::constellation::registry;
use forgeplan_core::db::store::{LanceStore, NewArtifact};
use forgeplan_core::workspace;
use forgeplan_mcp::convert::{describe_candidates, resolution_code, resolve_reference};
use rmcp::ServiceExt;
use rmcp::model::{CallToolRequestParams, CallToolResult};
use serde_json::Value;
use tempfile::TempDir;

mod common;
use common::{CallToolEnvelope, McpFixture, value_to_object};

/// One document of the resolver's document set.
fn document(key: &str, display: &str, title: &str, path: &str) -> ArtifactCandidate {
    ArtifactCandidate {
        canonical_key: key.to_string(),
        display_id: display.to_string(),
        title: title.to_string(),
        relative_path: PathBuf::from(path),
    }
}

/// The refusal kinds stay apart.
///
/// An absence, an ambiguity, a contested key and an unusable reference are
/// four different facts. Collapsing them into "not found" is how a write
/// lands on the wrong document.
#[test]
fn the_refusal_kinds_stay_apart() {
    let documents = vec![
        document("prd-alpha", "PRD-001", "Alpha", "prds/PRD-001-alpha.md"),
        document("prd-beta", "PRD-002", "Beta", "prds/PRD-001-beta.md"),
    ];

    // No document carries the name.
    assert_eq!(
        resolution_code(&resolve_reference("PRD-404", &documents)),
        "not_found"
    );
    // The name is not a selector this resolver can honour.
    assert_eq!(
        resolution_code(&resolve_reference("prd-alpha@other-source", &documents)),
        "invalid_selector"
    );
    // Two documents answer to the alias.
    let contested_alias = vec![
        document("prd-alpha", "PRD-001", "Alpha", "prds/PRD-001-alpha.md"),
        document("prd-beta", "PRD-001", "Beta", "prds/PRD-001-beta.md"),
    ];
    assert_eq!(
        resolution_code(&resolve_reference("PRD-001", &contested_alias)),
        "ambiguous"
    );
    // Two documents claim one canonical key.
    let contested_key = vec![
        document("prd-alpha", "PRD-001", "Alpha", "prds/PRD-001-alpha.md"),
        document(
            "prd-alpha",
            "PRD-002",
            "Alpha again",
            "prds/PRD-002-alpha.md",
        ),
    ];
    assert_eq!(
        resolution_code(&resolve_reference("prd-alpha", &contested_key)),
        "conflicting_canonical_key"
    );
}

/// The candidates of an ambiguity are named by their canonical key, their
/// title and their workspace-relative path — never by an absolute path.
#[test]
fn the_candidates_are_named_by_key_title_and_relative_path() {
    let candidates = vec![
        document("prd-alpha", "PRD-001", "Alpha", "prds/PRD-001-alpha.md"),
        document("prd-beta", "PRD-001", "Beta", "prds/PRD-001-beta.md"),
    ];
    let described = describe_candidates(&candidates);

    assert_eq!(described.len(), 2, "every claimant must be named");
    assert!(described[0].contains("prd-alpha"), "{}", described[0]);
    assert!(described[0].contains("Alpha"), "{}", described[0]);
    assert!(
        described[0].contains("prds/PRD-001-alpha.md"),
        "the workspace-relative path must be part of the description: {}",
        described[0]
    );
    for line in &described {
        assert!(
            !line.starts_with('/'),
            "an absolute path must never reach the output: {line}"
        );
    }
}

/// Seed two documents that carry the SAME display id.
///
/// Their canonical keys differ, so neither is an identity collision: the
/// display id is the alias they share, and it is the alias that must not
/// pick a winner.
async fn seed_two_prds_sharing_one_display_id(
    store: Arc<LanceStore>,
    seed_guard: Arc<forgeplan_core::workspace::lock::WorkspaceLock>,
) {
    for (key, title, body) in [
        ("prd-alpha", "Alpha", "Alpha body."),
        ("prd-beta", "Beta", "Beta body."),
    ] {
        store
            .create_artifact_for_test(
                &seed_guard,
                &NewArtifact {
                    canonical_key: key.to_string(),
                    id: "PRD-001".to_string(),
                    kind: "prd".to_string(),
                    status: "draft".to_string(),
                    title: title.to_string(),
                    body: body.to_string(),
                    depth: "standard".to_string(),
                    author: None,
                    parent_epic: None,
                    valid_until: None,
                    tags: Vec::new(),
                },
            )
            .await
            .expect("seed artifact");
    }
}

fn controlled_provider() -> (
    String,
    Arc<AtomicUsize>,
    mpsc::Receiver<Value>,
    thread::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let calls = Arc::new(AtomicUsize::new(0));
    let observed_calls = Arc::clone(&calls);
    let (sender, receiver) = mpsc::channel();
    let handle = std::thread::spawn(move || {
        for _ in 0..2 {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            let (mut stream, _) = loop {
                match listener.accept() {
                    Ok(connection) => break connection,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(
                            std::time::Instant::now() < deadline,
                            "controlled provider received too few calls"
                        );
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("provider accept failed: {error}"),
                }
            };
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = Vec::new();
            let mut byte = [0];
            while !request.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).unwrap();
                request.push(byte[0]);
            }
            let headers = String::from_utf8_lossy(&request);
            let content_length = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .expect("provider request carries content length");
            let mut body = vec![0; content_length];
            stream.read_exact(&mut body).unwrap();
            let payload: Value = serde_json::from_slice(&body).unwrap();
            observed_calls.fetch_add(1, Ordering::SeqCst);
            sender.send(payload).unwrap();
            let response = serde_json::json!({
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "content": "{\"hypotheses\":[],\"deductions\":[],\"evidence_needed\":[],\"recommendation\":\"fixture\",\"confidence\":\"High\"}"
                    }
                }]
            });
            let response = serde_json::to_vec(&response).unwrap();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                response.len()
            ).unwrap();
            stream.write_all(&response).unwrap();
        }
    });
    (base_url, calls, receiver, handle)
}

async fn seed_normalized_phase_aliases(
    store: Arc<LanceStore>,
    guard: Arc<forgeplan_core::workspace::lock::WorkspaceLock>,
) {
    for (key, id) in [
        ("prd-alpha-k11111111111111111111111111111111", "PRD-001"),
        ("prd-beta-k22222222222222222222222222222222", "PRD-1"),
    ] {
        store
            .create_artifact_for_test(
                &guard,
                &NewArtifact {
                    canonical_key: key.to_string(),
                    id: id.to_string(),
                    kind: "prd".to_string(),
                    status: "draft".to_string(),
                    title: key.to_string(),
                    body: "Phase alias regression.".to_string(),
                    depth: "standard".to_string(),
                    author: None,
                    parent_epic: None,
                    valid_until: None,
                    tags: Vec::new(),
                },
            )
            .await
            .unwrap();
    }
}

#[cfg(not(windows))]
#[tokio::test]
async fn phase_by_key_refuses_normalized_ambiguous_legacy_state() {
    let fixture = McpFixture::new_with_seed(seed_normalized_phase_aliases).await;
    let state = fixture.workspace_path.join("state");
    tokio::fs::create_dir_all(&state).await.unwrap();
    let legacy = state.join("PRD-001.yaml");
    let bytes = b"artifact_id: PRD-001\ncurrent_phase: shape\n";
    tokio::fs::write(&legacy, bytes).await.unwrap();
    for key in [
        "prd-alpha-k11111111111111111111111111111111",
        "prd-beta-k22222222222222222222222222222222",
    ] {
        for (tool, args) in [
            ("forgeplan_phase", serde_json::json!({"id": key})),
            (
                "forgeplan_phase_advance",
                serde_json::json!({"id": key, "to": "code"}),
            ),
        ] {
            let response = fixture.call_tool_json(tool, args).await;
            assert!(response.is_error, "{tool}: {}", response.raw_text);
            let payload = response.json.as_ref().expect("structured resolver error");
            assert_eq!(
                payload["code"], "ambiguous",
                "{tool}: {}",
                response.raw_text
            );
            let candidates = payload["candidates"].as_array().unwrap();
            assert_eq!(candidates.len(), 2);
            for expected in [
                "prd-alpha-k11111111111111111111111111111111",
                "prd-beta-k22222222222222222222222222222222",
            ] {
                assert!(
                    candidates
                        .iter()
                        .any(|candidate| candidate["canonical_key"] == expected),
                    "{tool}: {}",
                    response.raw_text
                );
            }
        }
        assert!(!state.join(format!("{key}.yaml")).exists());
    }
    assert_eq!(tokio::fs::read(&legacy).await.unwrap(), bytes);
}

/// An ambiguous reference reaches the agent as a tool error that carries
/// the code, the input and the candidates.
///
/// The body of neither document may reach the agent, and no absolute path
/// may either.
#[tokio::test]
#[cfg(not(windows))]
async fn an_ambiguous_reference_is_a_tool_error_that_names_every_candidate() {
    let fixture = McpFixture::new_with_seed(seed_two_prds_sharing_one_display_id).await;

    let envelope = fixture
        .call_tool_json("forgeplan_get", serde_json::json!({"id": "PRD-001"}))
        .await;

    assert!(
        envelope.is_error,
        "an ambiguous reference must be an error, not a document: {}",
        envelope.raw_text
    );
    // The code is the shared taxonomy's code for the same selector over the
    // same document set — not a second, private vocabulary.
    let expected_code = resolution_code(&resolve_reference(
        "PRD-001",
        &[
            document("prd-alpha", "PRD-001", "Alpha", "prds/PRD-001-alpha.md"),
            document("prd-beta", "PRD-001", "Beta", "prds/PRD-001-beta.md"),
        ],
    ));
    assert_eq!(expected_code, "ambiguous");
    assert!(
        envelope.raw_text.contains(expected_code),
        "the error must carry the machine-readable code ({expected_code}): {}",
        envelope.raw_text
    );
    assert!(
        envelope.raw_text.contains("PRD-001"),
        "the error must carry the input: {}",
        envelope.raw_text
    );
    for candidate in ["prd-alpha", "prd-beta"] {
        assert!(
            envelope.raw_text.contains(candidate),
            "the error must name every candidate ({candidate}): {}",
            envelope.raw_text
        );
    }
    assert!(
        !envelope.raw_text.contains("Alpha body.") && !envelope.raw_text.contains("Beta body."),
        "neither body may reach the agent: {}",
        envelope.raw_text
    );
    assert!(
        !envelope
            .raw_text
            .contains(fixture.workspace_path.to_string_lossy().as_ref()),
        "an absolute path must never reach the output: {}",
        envelope.raw_text
    );
}

/// The read-profile server paired with a `()`-handler client over the real
/// JSON-RPC transport.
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

/// A `.forgeplan` workspace holding one ADR, through the real init path.
fn seeded_workspace(root: &Path, dir: &str, body: &str) -> PathBuf {
    let fp = workspace::init_workspace(root, "qualified-get-test").expect("init workspace");
    std::fs::write(
        fp.join("adrs").join(format!("ADR-001-{dir}.md")),
        format!(
            "---\nid: ADR-001\nkind: adr\nstatus: accepted\ntitle: Auth storage\n---\n\n{body}\n"
        ),
    )
    .unwrap();
    fp
}

// Keep registry, grant and controlled-provider fixtures in a private child.
// The parent holds the home open until that child has exited.
fn private_home(test: &str) -> Option<PathBuf> {
    const CHILD: &str = "FORGEPLAN_IDENTITY_RESOLUTION_TEST_CHILD";
    if std::env::var(CHILD).ok().as_deref() == Some(test) {
        return Some(PathBuf::from(std::env::var_os("HOME").unwrap()));
    }

    let home = TempDir::new().unwrap();
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", test])
        .env(CHILD, test)
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env("XDG_DATA_HOME", home.path())
        .env("NO_PROXY", "127.0.0.1")
        .env("no_proxy", "127.0.0.1")
        .env_remove("FORGEPLAN_WORKSPACE")
        .env_remove("FORGEPLAN_TEST_UNUSED_API_KEY");
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("FORGEPLAN_LLM_") {
            command.env_remove(key);
        }
    }
    let output = command.output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("test result: ok. 1 passed;"),
        "{test} failed in its private home: {stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    None
}

/// A qualified get names one source; an unqualified get over the same
/// scope says the name is ambiguous (SPEC-009 scenario V4).
///
/// The qualified read returns that source's exact body — and only that
/// source's body: no other source's data reaches the output.
#[tokio::test]
#[cfg(not(windows))]
async fn a_qualified_get_names_one_source_and_an_unqualified_get_reports_the_ambiguity() {
    let Some(home) = private_home(
        "a_qualified_get_names_one_source_and_an_unqualified_get_reports_the_ambiguity",
    ) else {
        return;
    };
    let registry_path = registry::default_registry_path().unwrap();
    assert_eq!(
        registry_path,
        registry::registry_path(&home),
        "the child must use its private registry"
    );
    let tmp = TempDir::new().unwrap();
    let ws_alpha = tmp.path().join("ws-alpha");
    let ws_beta = tmp.path().join("ws-beta");
    std::fs::create_dir_all(&ws_alpha).unwrap();
    std::fs::create_dir_all(&ws_beta).unwrap();

    let alpha = seeded_workspace(&ws_alpha, "alpha", "Alpha answer.");
    let beta = seeded_workspace(&ws_beta, "beta", "Beta answer.");

    let mut reg = registry::ConstellationRegistry::default();
    registry::create(&mut reg, "crew").unwrap();
    registry::add_source(&mut reg, "crew", &alpha, registry::SourceRole::Required).unwrap();
    registry::add_source(&mut reg, "crew", &beta, registry::SourceRole::Required).unwrap();
    registry::save(&registry_path, &reg).unwrap();

    let fixture = ReadFixture::new().await;
    let opened = fixture
        .call("constellation_open", serde_json::json!({}))
        .await;
    let opened = opened.assert_ok();
    let scope = opened["scope_handle"].as_str().unwrap().to_string();

    // Unqualified: both sources claim ADR-001 — the ambiguity is reported
    // explicitly, with every claimer named.
    let envelope = fixture
        .call(
            "constellation_get",
            serde_json::json!({"id": "ADR-001", "scope_handle": scope}),
        )
        .await;
    let payload = envelope.assert_ok();
    assert_eq!(
        payload["result"], "ambiguous",
        "an unqualified get over two claimants must report the ambiguity: {}",
        envelope.raw_text
    );
    assert_eq!(
        payload["claimers"].as_array().unwrap().len(),
        2,
        "every claimer must be named: {}",
        envelope.raw_text
    );

    // Qualified: the named source answers, with its exact body — and the
    // other source's body never appears.
    let envelope = fixture
        .call(
            "constellation_get",
            serde_json::json!({"id": "ADR-001@ws-alpha", "scope_handle": scope}),
        )
        .await;
    let payload = envelope.assert_ok();
    assert_eq!(
        payload["result"], "found",
        "a qualified get must answer: {}",
        envelope.raw_text
    );
    assert!(
        payload["body"].as_str().unwrap().contains("Alpha answer."),
        "the qualified get must return that source's exact body: {}",
        envelope.raw_text
    );
    assert!(
        !payload["body"].as_str().unwrap().contains("Beta answer."),
        "no other source's data may reach the output: {}",
        envelope.raw_text
    );
}

#[cfg(debug_assertions)]
#[tokio::test]
#[cfg(not(windows))]
async fn cached_v4_read_then_import_refreshes_same_server_after_migration() {
    let temp = tempfile::TempDir::new().unwrap();
    let workspace = workspace::init_workspace(temp.path(), "legacy-mcp-import").unwrap();
    std::fs::write(workspace.join(".lock"), b"").unwrap();
    let workspace =
        forgeplan_core::db::migrate::populated_identity_v4_workspace_for_test(temp.path())
            .await
            .expect("create populated schema-4 workspace");
    let old = LanceStore::open(&workspace).await.expect("open v4 store");
    assert!(!old.uses_identity_v5(), "fixture must really be schema 4");
    assert!(
        forgeplan_core::db::migrate::read_identity_v5_marker(&workspace.join("lance"))
            .unwrap()
            .is_none()
    );
    drop(old);
    let server = McpFixture::new_rooted(temp.path().to_path_buf()).await;
    let root = temp.path().to_str().unwrap();
    let first = server
        .call_tool_json(
            "forgeplan_get",
            serde_json::json!({
                "id": "PRD-001", "workspace": root,
            }),
        )
        .await;
    assert_eq!(first.assert_ok()["canonical_key"], "prd-auth-system");
    let bundle = serde_json::json!({
        "artifacts": [{
            "id": "NOTE-002",
            "canonical_key": "note-cache-refresh",
            "kind": "note",
            "title": "Cache refresh",
            "body": "New note after v4 migration."
        }],
        "relations": []
    });
    let imported = server
        .call_tool_json(
            "forgeplan_import",
            serde_json::json!({
                "data": bundle.to_string(), "force": false, "workspace": root,
            }),
        )
        .await;
    imported.assert_ok();
    assert!(
        forgeplan_core::db::migrate::read_identity_v5_marker(&workspace.join("lance"))
            .unwrap()
            .is_some()
    );
    let original = server
        .call_tool_json(
            "forgeplan_get",
            serde_json::json!({
                "id": "PRD-001", "workspace": root,
            }),
        )
        .await;
    assert_eq!(original.assert_ok()["canonical_key"], "prd-auth-system");
    let created = server
        .call_tool_json(
            "forgeplan_get",
            serde_json::json!({
                "id": "NOTE-002", "workspace": root,
            }),
        )
        .await;
    assert_eq!(created.assert_ok()["canonical_key"], "note-cache-refresh");
}

#[tokio::test]
#[cfg(not(windows))]
async fn validate_and_fpf_refuse_ambiguous_alias_and_validate_key() {
    let fixture = McpFixture::new_with_seed(seed_two_prds_sharing_one_display_id).await;
    for tool in ["forgeplan_validate", "forgeplan_fpf_check"] {
        let result = fixture
            .call_tool_json(tool, serde_json::json!({"id": "PRD-001"}))
            .await;
        assert!(result.is_error, "{tool}: {}", result.raw_text);
        for expected in ["ambiguous", "prd-alpha", "prd-beta"] {
            assert!(
                result.raw_text.contains(expected),
                "{tool}: {}",
                result.raw_text
            );
        }
    }
    assert!(
        forgeplan_core::phase::store::read_phase(&fixture.workspace_path, "prd-alpha")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        forgeplan_core::phase::store::read_phase(&fixture.workspace_path, "prd-beta")
            .await
            .unwrap()
            .is_none()
    );
    let invalid = fixture
        .call_tool_json(
            "forgeplan_fpf_check",
            serde_json::json!({"id": "prd-alpha@other"}),
        )
        .await;
    assert!(
        invalid.is_error && invalid.raw_text.contains("invalid_selector"),
        "{}",
        invalid.raw_text
    );
    let result = fixture
        .call_tool_json("forgeplan_validate", serde_json::json!({"id": "prd-alpha"}))
        .await;
    let value = result.assert_ok();
    assert_eq!(value["total_artifacts"], 1);
    assert_eq!(value["results"][0]["id"], "PRD-001");
    assert_eq!(value["results"][0]["canonical_key"], "prd-alpha");
}

#[tokio::test]
#[cfg(not(windows))]
async fn update_refuses_key_change_before_metadata_and_returns_both_identities() {
    let fixture = McpFixture::new_with_seed(seed_two_prds_sharing_one_display_id).await;
    let before = fixture
        .call_tool_json("forgeplan_get", serde_json::json!({"id": "prd-alpha"}))
        .await;
    let before = before.assert_ok().clone();
    let rejected = fixture
        .call_tool_json(
            "forgeplan_update",
            serde_json::json!({
                "id": "prd-alpha", "title": "Changed",
                "body": "---\nslug: prd-other\n---\n\nReplacement"
            }),
        )
        .await;
    assert!(rejected.is_error, "{}", rejected.raw_text);
    let after = fixture
        .call_tool_json("forgeplan_get", serde_json::json!({"id": "prd-alpha"}))
        .await;
    let after = after.assert_ok();
    assert_eq!(after["title"], before["title"]);
    assert_eq!(after["body"], before["body"]);
    let updated = fixture
        .call_tool_json(
            "forgeplan_update",
            serde_json::json!({
                "id": "prd-alpha", "title": "Changed"
            }),
        )
        .await;
    let updated = updated.assert_ok();
    assert_eq!(updated["id"], "PRD-001");
    assert_eq!(updated["canonical_key"], "prd-alpha");
}

#[tokio::test]
#[cfg(not(windows))]
async fn get_surfaces_keyed_claim_and_phase_for_shared_alias() {
    let fixture = McpFixture::new_with_seed(seed_two_prds_sharing_one_display_id).await;
    let claims = forgeplan_core::claim::ClaimStore::new(&fixture.workspace_path);
    claims
        .claim_for(
            "prd-alpha",
            "PRD-001",
            "agent/1",
            chrono::Duration::minutes(10),
            None,
        )
        .await
        .expect("claim canonical document");
    forgeplan_core::phase::store::initialize_phase(&fixture.workspace_path, "prd-alpha", None)
        .await
        .expect("initialize canonical phase");
    let result = fixture
        .call_tool_json("forgeplan_get", serde_json::json!({"id": "prd-alpha"}))
        .await;
    assert!(!result.is_error, "{}", result.raw_text);
    assert!(result.raw_text.contains("agent/1"), "{}", result.raw_text);
    assert!(result.raw_text.contains("Phase:"), "{}", result.raw_text);
}

#[tokio::test]
#[cfg(not(windows))]
async fn search_rejects_bad_parameters_before_index_preparation() {
    let fixture = McpFixture::new_with_seed(seed_two_prds_sharing_one_display_id).await;
    let lance = fixture.workspace_path.join("lance");
    let before = forgeplan_core::db::migrate::read_identity_v5_marker(&lance).unwrap();
    for args in [
        serde_json::json!({"query": "alpha", "since": "not-a-date"}),
        serde_json::json!({"query": "alpha", "mode": "bogus"}),
    ] {
        let result = fixture.try_call_tool("forgeplan_search", args).await;
        assert!(result.is_err(), "invalid parameters must be rejected");
        assert_eq!(
            forgeplan_core::db::migrate::read_identity_v5_marker(&lance).unwrap(),
            before
        );
    }
}

/// A search is a query, not an opportunity to migrate or repair a legacy
/// index. The v4 marker and table generation must remain untouched.
#[cfg(debug_assertions)]
#[tokio::test]
#[cfg(not(windows))]
async fn smart_search_does_not_migrate_a_legacy_workspace() {
    let temp = TempDir::new().unwrap();
    let workspace = workspace::init_workspace(temp.path(), "legacy-mcp-search").unwrap();
    std::fs::write(workspace.join(".lock"), b"").unwrap();
    let workspace =
        forgeplan_core::db::migrate::populated_identity_v4_workspace_for_test(temp.path())
            .await
            .expect("create populated schema-4 workspace");
    let before = LanceStore::open(&workspace)
        .await
        .expect("open legacy index");
    assert!(!before.uses_identity_v5(), "fixture must start at schema 4");
    assert!(
        forgeplan_core::db::migrate::read_identity_v5_marker(&workspace.join("lance"))
            .unwrap()
            .is_none(),
        "fixture must have no identity-v5 readiness marker"
    );
    drop(before);

    let fixture = McpFixture::new_rooted(temp.path().to_path_buf()).await;
    let result = fixture
        .call_tool_json(
            "forgeplan_search",
            serde_json::json!({"query": "auth system", "mode": "smart"}),
        )
        .await;
    let response = result.assert_ok();
    assert!(
        response["results"]
            .as_array()
            .unwrap()
            .iter()
            .any(|hit| hit["canonical_key"] == "prd-auth-system"),
        "search must return the matching legacy artifact: {response}"
    );

    assert!(
        forgeplan_core::db::migrate::read_identity_v5_marker(&workspace.join("lance"))
            .unwrap()
            .is_none(),
        "a read must not publish an identity-v5 migration"
    );
    let after = LanceStore::open(&workspace)
        .await
        .expect("reopen legacy index");
    assert!(
        !after.uses_identity_v5(),
        "a read must leave the legacy index generation unchanged"
    );
}

#[tokio::test]
#[cfg(not(windows))]
async fn import_refuses_ambiguous_relation_before_writing_artifacts() {
    let fixture = McpFixture::new_with_seed(seed_two_prds_sharing_one_display_id).await;
    let before: Vec<_> =
        forgeplan_core::artifact::documents::workspace_candidates(&fixture.workspace_path)
            .await
            .unwrap()
            .into_iter()
            .map(|document| {
                (
                    document.canonical_key,
                    document.relative_path,
                    document.title,
                )
            })
            .collect();
    let bundle = serde_json::json!({
        "artifacts": [{
            "id": "NOTE-009",
            "canonical_key": "note-imported",
            "kind": "note",
            "title": "Must not be imported",
            "body": "Import payload."
        }],
        "relations": [{
            "source": "NOTE-009",
            "target": "PRD-001",
            "relation": "informs"
        }]
    });

    let result = fixture
        .call_tool_json(
            "forgeplan_import",
            serde_json::json!({"data": bundle.to_string()}),
        )
        .await;
    assert!(result.is_error, "{}", result.raw_text);
    assert!(result.raw_text.contains("ambiguous"), "{}", result.raw_text);
    assert!(result.raw_text.contains("prd-alpha"), "{}", result.raw_text);
    assert!(result.raw_text.contains("prd-beta"), "{}", result.raw_text);

    let after: Vec<_> =
        forgeplan_core::artifact::documents::workspace_candidates(&fixture.workspace_path)
            .await
            .unwrap()
            .into_iter()
            .map(|document| {
                (
                    document.canonical_key,
                    document.relative_path,
                    document.title,
                )
            })
            .collect();
    assert_eq!(
        after, before,
        "a refused relation selector must not import its artifact or alter the corpus"
    );
}

#[tokio::test]
#[cfg(not(windows))]
async fn ambiguous_update_and_link_leave_both_canonical_documents_unchanged() {
    let fixture = McpFixture::new_with_seed(seed_two_prds_sharing_one_display_id).await;

    let update = fixture
        .call_tool_json(
            "forgeplan_update",
            serde_json::json!({"id": "PRD-001", "title": "Wrong winner"}),
        )
        .await;
    assert!(update.is_error, "{}", update.raw_text);
    assert!(update.raw_text.contains("ambiguous"), "{}", update.raw_text);

    for (key, title, body) in [
        ("prd-alpha", "Alpha", "Alpha body."),
        ("prd-beta", "Beta", "Beta body."),
    ] {
        let result = fixture
            .call_tool_json("forgeplan_get", serde_json::json!({"id": key}))
            .await;
        let document = result.assert_ok();
        assert_eq!(document["title"], title);
        assert_eq!(document["body"].as_str().unwrap().trim(), body);
    }

    let link = fixture
        .call_tool_json(
            "forgeplan_link",
            serde_json::json!({
                "source": "prd-alpha",
                "target": "PRD-001",
                "relation": "informs"
            }),
        )
        .await;
    assert!(link.is_error, "{}", link.raw_text);
    assert!(link.raw_text.contains("ambiguous"), "{}", link.raw_text);

    let source = fixture
        .call_tool_json("forgeplan_get", serde_json::json!({"id": "prd-alpha"}))
        .await;
    assert_eq!(
        source.assert_ok()["links"]["outbound"],
        serde_json::json!([])
    );
}
#[tokio::test]
#[cfg(not(windows))]
async fn analysis_handlers_refuse_ambiguous_selectors_before_model_dispatch() {
    if private_home("analysis_handlers_refuse_ambiguous_selectors_before_model_dispatch").is_none()
    {
        return;
    }
    let fixture = McpFixture::new_with_seed(|store, guard| async move {
        seed_two_prds_sharing_one_display_id(Arc::clone(&store), Arc::clone(&guard)).await;
        for (key, title, composition) in [
            ("dm-alpha", "Alpha model", "- UC-001"),
            ("dm-beta", "Beta model", "- UC-001\n- UC-002"),
        ] {
            store.create_artifact_for_test(
                &guard,
                &NewArtifact {
                    canonical_key: key.into(),
                    id: "DM-001".into(),
                    kind: "domain_model".into(),
                    status: "draft".into(),
                    title: title.into(),
                    body: format!("---\nid: DM-001\nkind: domain_model\ntitle: {title}\nslug: {key}\n---\n\n## Composition\n{composition}\n"),
                    ..Default::default()
                },
            ).await.unwrap();
        }
    }).await;
    let alpha = fixture.workspace_path.join("prds/PRD-001-alpha.md");
    let mut alpha_file = std::fs::OpenOptions::new()
        .append(true)
        .open(alpha)
        .unwrap();
    writeln!(
        alpha_file,
        "\n\n## Functional Requirements\n\n\
         | FR-001 | Core | Must | Keep selected artifact identity while estimating | Journey 1 |"
    )
    .unwrap();
    drop(alpha_file);
    let (base_url, provider_calls, provider_requests, provider) = controlled_provider();
    let mut config = workspace::load_config(&fixture.workspace_path).unwrap();
    config.llm = Some(forgeplan_core::config::LlmConfig {
        provider: "openai".into(),
        model: "controlled-fixture".into(),
        api_key_env: Some("FORGEPLAN_TEST_UNUSED_API_KEY".into()),
        base_url: Some(base_url),
        timeout_seconds: 5,
        ..Default::default()
    });
    std::fs::write(
        fixture.workspace_path.join("config.yaml"),
        serde_yaml::to_string(&config).unwrap(),
    )
    .unwrap();

    for tool in [
        "forgeplan_reason",
        "forgeplan_decompose",
        "forgeplan_estimate",
    ] {
        let args = |id: &str| {
            if tool == "forgeplan_estimate" {
                serde_json::json!({"id": id, "llm_score": true})
            } else {
                serde_json::json!({"id": id})
            }
        };
        let ambiguous = fixture.call_tool_json(tool, args("PRD-001")).await;
        assert!(ambiguous.is_error, "{tool}: {}", ambiguous.raw_text);
        let payload = ambiguous.json.as_ref().expect("structured resolver error");
        assert_eq!(
            payload["code"], "ambiguous",
            "{tool}: {}",
            ambiguous.raw_text
        );
        for candidate in ["prd-alpha", "prd-beta"] {
            assert!(
                payload["candidates"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|entry| entry["canonical_key"] == candidate),
                "{tool} lost candidate {candidate}: {}",
                ambiguous.raw_text
            );
        }

        let missing = fixture.call_tool_json(tool, args("PRD-404")).await;
        assert!(missing.is_error, "{tool}: {}", missing.raw_text);
        let payload = missing
            .json
            .as_ref()
            .expect("structured missing resolver error");
        assert_eq!(payload["code"], "not_found", "{tool}: {}", missing.raw_text);
        assert_eq!(payload["input"], "PRD-404");
        assert_eq!(payload["candidates"], serde_json::json!([]));
        assert_eq!(payload["message"], "Artifact 'PRD-404' not found.");
    }
    for (selector, expected_code) in [("DM-001", "ambiguous"), ("DM-404", "not_found")] {
        let result = fixture
            .call_tool_json(
                "forgeplan_coverage_business",
                serde_json::json!({"domain_model_id": selector}),
            )
            .await;
        assert!(
            result.is_error,
            "coverage_business {selector}: {}",
            result.raw_text
        );
        assert_eq!(
            result.json.as_ref().expect("typed coverage resolver error")["code"],
            expected_code
        );
    }
    assert_eq!(
        provider_calls.load(Ordering::SeqCst),
        0,
        "all four ambiguous/missing analysis handlers must refuse before provider dispatch"
    );

    let exact_estimate = fixture
        .call_tool_json("forgeplan_estimate", serde_json::json!({"id": "prd-alpha"}))
        .await;
    let estimate = exact_estimate.assert_ok();
    assert_eq!(estimate["artifact_title"], "Alpha");
    assert_eq!(estimate["items"][0]["id"], "FR-001");
    assert_eq!(
        provider_calls.load(Ordering::SeqCst),
        0,
        "rule-based estimate must not call the provider"
    );

    for (tool, args) in [
        ("forgeplan_reason", serde_json::json!({"id": "prd-alpha"})),
        (
            "forgeplan_decompose",
            serde_json::json!({"id": "prd-alpha"}),
        ),
    ] {
        let exact = fixture.call_tool_json(tool, args).await;
        let response = exact.assert_ok();
        let title = if tool == "forgeplan_reason" {
            &response["artifact_title"]
        } else {
            &response["prd_title"]
        };
        assert_eq!(title, "Alpha", "{tool} selected the wrong duplicate");
        assert_eq!(response["provider"], "openai");
        assert_eq!(response["model"], "controlled-fixture");
    }
    assert_eq!(provider_calls.load(Ordering::SeqCst), 2);
    let requests = provider_requests.try_iter().collect::<Vec<_>>();
    assert_eq!(requests.len(), 2);
    for request in requests {
        let prompt = request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|message| message["content"].as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            prompt.contains("Alpha body."),
            "provider prompt omitted the selected body: {prompt}"
        );
        assert!(
            !prompt.contains("Beta body."),
            "provider prompt included the sibling body: {prompt}"
        );
    }
    provider.join().expect("controlled provider thread");
}
#[tokio::test]
#[cfg(not(windows))]
async fn legacy_coverage_business_uses_the_full_canonical_resolver() {
    let fixture = McpFixture::new_with_seed(|store, guard| async move {
        for (key, title, composition) in [
            ("dm-alpha", "Alpha", "- UC-001"),
            ("dm-beta", "Beta", "- UC-001\n- UC-002"),
        ] {
            store
                .create_artifact_for_test(
                    &guard,
                    &NewArtifact {
                        canonical_key: key.to_string(),
                        id: "DM-001".into(),
                        kind: "domain_model".into(),
                        status: "draft".into(),
                        title: title.into(),
                        body: format!(
                            "---\nid: DM-001\nkind: domain_model\ntitle: {title}\nslug: {key}\n---\n\n## Composition\n{composition}\n"
                        ),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
        }
    })
    .await;

    let ambiguous = fixture
        .call_tool_json(
            "forgeplan_coverage_business",
            serde_json::json!({"domain_model_id": "DM-001"}),
        )
        .await;
    assert!(ambiguous.is_error, "{}", ambiguous.raw_text);
    let payload = ambiguous
        .json
        .as_ref()
        .expect("structured resolver refusal");
    assert_eq!(payload["code"], "ambiguous");
    for key in ["dm-alpha", "dm-beta"] {
        assert!(
            payload["candidates"]
                .as_array()
                .unwrap()
                .iter()
                .any(|candidate| candidate["canonical_key"] == key),
            "{}",
            ambiguous.raw_text
        );
    }

    let missing = fixture
        .call_tool_json(
            "forgeplan_coverage_business",
            serde_json::json!({"domain_model_id": "DM-404"}),
        )
        .await;
    assert!(missing.is_error, "{}", missing.raw_text);
    let payload = missing
        .json
        .as_ref()
        .expect("structured missing resolver error");
    assert_eq!(payload["code"], "not_found");
    assert_eq!(payload["input"], "DM-404");
    assert_eq!(payload["candidates"], serde_json::json!([]));
    assert_eq!(payload["message"], "Artifact 'DM-404' not found.");

    for (selector, expected) in [("dm-alpha", 1), ("dm-beta", 2)] {
        let exact = fixture
            .call_tool_json(
                "forgeplan_coverage_business",
                serde_json::json!({"domain_model_id": selector}),
            )
            .await;
        assert_eq!(exact.assert_ok()["use_cases"]["expected"], expected);
    }
}

#[tokio::test]
#[cfg(not(windows))]
async fn semantic_mode_never_reports_lexical_results_as_semantic() {
    let fixture = McpFixture::new_with_seed(seed_two_prds_sharing_one_display_id).await;
    let result = fixture
        .call_tool_json(
            "forgeplan_search",
            serde_json::json!({
                "query": "Alpha body", "mode": "semantic",
                "workspace": fixture.workspace_path
            }),
        )
        .await;
    assert!(
        result.is_error,
        "semantic mode must refuse instead of returning lexical hits: {}",
        result.raw_text
    );
    #[cfg(feature = "semantic-search")]
    let expected = "semantic authorization required; run `forgeplan setup --semantic`";
    #[cfg(not(feature = "semantic-search"))]
    let expected = "semantic search is unavailable in this build";
    assert!(result.raw_text.contains(expected), "{}", result.raw_text);
}

#[cfg(all(feature = "semantic-search", debug_assertions))]
#[cfg(not(windows))]
#[tokio::test]
async fn semantic_search_filters_before_limit_and_returns_more_than_fifty() {
    let Some(home) =
        private_home("semantic_search_filters_before_limit_and_returns_more_than_fifty")
    else {
        return;
    };
    assert_eq!(
        forgeplan_core::constellation::runtime::semantic_user_home().unwrap(),
        home.canonicalize().unwrap(),
        "the MCP server must load its grant from the private home"
    );
    let fixture = McpFixture::new_with_seed(|store, guard| async move {
        for i in 0..71 {
            let low = i >= 65;
            let kind = if low { "note" } else { "prd" };
            let id = format!("{}-{:03}", kind.to_uppercase(), i + 1);
            let canonical_key = format!("{kind}-semantic-{i:03}");
            let title = if low {
                format!("lowrank {i}")
            } else {
                format!("highrank {i}")
            };
            let depth = if low { "deep" } else { "standard" };
            // The `since` filter reads the canonical document, not the
            // timestamp assigned by the legacy seed store.
            let body = format!(
                "---\nid: {id}\nslug: {canonical_key}\nkind: {kind}\nstatus: draft\n\
                 title: {title}\ndepth: {depth}\ncreated_at: 2021-01-01T00:00:00Z\n---\n\n\
                 semantic test body"
            );
            store
                .create_artifact_for_test(
                    &guard,
                    &NewArtifact {
                        canonical_key,
                        id,
                        kind: kind.into(),
                        status: "draft".into(),
                        title,
                        body,
                        depth: depth.into(),
                        author: None,
                        parent_epic: None,
                        valid_until: None,
                        tags: Vec::new(),
                    },
                )
                .await
                .expect("seed semantic candidate");
        }
    })
    .await;
    let config = fixture.workspace_path.join("config.yaml");
    let original = std::fs::read_to_string(&config).unwrap();
    std::fs::write(
        &config,
        format!("{original}\nembedding:\n  model: forgeplan-test\n  chunk_size: 2000\n"),
    )
    .unwrap();
    let backend = forgeplan_core::db::store::install_semantic_backend_for_test(
        &fixture.workspace_path,
        Arc::new(|text| {
            let mut vector = vec![0.0; forgeplan_core::db::schema::EMBEDDING_DIM as usize];
            if text.contains("lowrank") {
                vector[0] = 0.8;
                vector[1] = 0.6;
            } else {
                vector[0] = 1.0;
            }
            Ok(vector)
        }),
    )
    .expect("install scoped profile-bound test backend");
    let authorization = forgeplan_core::constellation::runtime::setup_semantic_authority(
        &fixture.workspace_path,
        &home,
        std::time::Instant::now() + Duration::from_secs(120),
    )
    .await
    .expect("explicitly authorize cached semantic maintenance for this workspace");
    forgeplan_core::db::store::LanceStore::drain_identity_semantic_backlog(
        &authorization,
        std::time::Instant::now() + Duration::from_secs(120),
    )
    .await
    .expect("writer setup must populate the configured semantic profile before reads");
    let filtered = fixture
        .call_tool_json(
            "forgeplan_search",
            serde_json::json!({
                "query": "rank-query", "mode": "semantic", "kind": "note",
                "status": "draft", "depth": "deep", "since": "2020-01-01",
                "no_evidence": true, "limit": 3, "no_expand": true
            }),
        )
        .await;
    let value = filtered.assert_ok();
    assert_eq!(value["total"], 3);
    assert_eq!(value["coverage"]["lexical"], false);
    for hit in value["results"].as_array().unwrap() {
        assert_eq!(hit["kind"], "note");
        assert!(
            hit["canonical_key"]
                .as_str()
                .unwrap()
                .starts_with("note-semantic-")
        );
    }
    let large = fixture
        .call_tool_json(
            "forgeplan_search",
            serde_json::json!({
                "query": "rank-query", "mode": "semantic", "limit": 60, "no_expand": true
            }),
        )
        .await;
    assert_eq!(large.assert_ok()["total"], 60);
    let smart_filtered = fixture
        .call_tool_json(
            "forgeplan_search",
            serde_json::json!({
                "query": "rank-query", "mode": "smart", "kind": "note",
                "status": "draft", "depth": "deep", "since": "2020-01-01",
                "no_evidence": true, "limit": 3, "no_expand": true
            }),
        )
        .await;
    let smart_value = smart_filtered.assert_ok();
    assert_eq!(smart_value["total"], 3, "{smart_value}");
    for hit in smart_value["results"].as_array().unwrap() {
        assert_eq!(hit["kind"], "note");
        assert!(
            hit["canonical_key"]
                .as_str()
                .unwrap()
                .starts_with("note-semantic-")
        );
    }
    drop(backend);
    let unavailable = fixture
        .try_call_tool(
            "forgeplan_search",
            serde_json::json!({
                "query": "rank-query", "mode": "semantic", "limit": 60
            }),
        )
        .await;
    match unavailable {
        Err(_) => {}
        Ok(result) => assert!(
            result.is_error.unwrap_or(false),
            "missing backend must not return lexical hits"
        ),
    }
}

async fn seed_dispatch_prds(
    store: Arc<LanceStore>,
    guard: Arc<forgeplan_core::workspace::lock::WorkspaceLock>,
) {
    for (key, id) in [("prd-claimed", "PRD-001"), ("prd-free", "PRD-002")] {
        store
            .create_artifact_for_test(
                &guard,
                &NewArtifact {
                    canonical_key: key.into(),
                    id: id.into(),
                    kind: "prd".into(),
                    status: "draft".into(),
                    title: key.into(),
                    body: format!(
                        "---\nid: {id}\nslug: {key}\nkind: prd\nstatus: draft\n\
                         title: {key}\ndepth: standard\naffected_files: [src/{key}.rs]\n---\n\nWork.\n"
                    ),
                    depth: "standard".into(),
                    author: None,
                    parent_epic: None,
                    valid_until: None,
                    tags: Vec::new(),
                },
            )
            .await
            .unwrap();
    }
}

fn legacy_dispatch_claim(workspace: &Path) -> PathBuf {
    let path = workspace.join("claims/PRD-001.yaml");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let now = chrono::Utc::now();
    let claim = forgeplan_core::claim::Claim {
        id: "PRD-001".into(),
        canonical_key: None,
        agent_id: "legacy-worker".into(),
        claimed_at: now,
        expires_at: now + chrono::Duration::hours(1),
        note: None,
    };
    std::fs::write(&path, serde_yaml::to_string(&claim).unwrap()).unwrap();
    path
}

#[cfg(not(windows))]
#[tokio::test]
async fn dispatch_excludes_a_legacy_claim_from_buckets_and_serial_queue_without_moving_it() {
    for blocked in [false, true] {
        let fixture = McpFixture::new_with_seed(move |store, guard| async move {
            seed_dispatch_prds(Arc::clone(&store), Arc::clone(&guard)).await;
            if blocked {
                store
                    .create_artifact_for_test(
                        &guard,
                        &NewArtifact {
                            canonical_key: "rfc-pending".into(),
                            id: "RFC-001".into(),
                            kind: "rfc".into(),
                            status: "draft".into(),
                            title: "Pending dependency".into(),
                            body: "Unfinished dependency.".into(),
                            depth: "standard".into(),
                            author: None,
                            parent_epic: None,
                            valid_until: None,
                            tags: Vec::new(),
                        },
                    )
                    .await
                    .unwrap();
                for key in ["prd-claimed", "prd-free"] {
                    store
                        .add_relation_for_test(&guard, key, "rfc-pending", "based_on")
                        .await
                        .unwrap();
                }
            }
        })
        .await;
        let claim_path = legacy_dispatch_claim(&fixture.workspace_path);
        let before = std::fs::read(&claim_path).unwrap();
        let sources = [
            fixture.workspace_path.join("prds/prd-claimed.md"),
            fixture.workspace_path.join("prds/prd-free.md"),
        ];
        let source_before = sources.each_ref().map(|path| std::fs::read(path).unwrap());
        let result = fixture
            .call_tool_json(
                "forgeplan_dispatch",
                serde_json::json!({"agents": 2, "kind": "prd"}),
            )
            .await;
        let payload = result.assert_ok();
        assert_eq!(payload["claimed_count"], 1);
        let planned: Vec<_> = payload["buckets"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|bucket| bucket.as_array().unwrap().iter())
            .map(|key| key.as_str().unwrap())
            .chain(
                payload["serial_queue"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|entry| entry["id"].as_str().unwrap()),
            )
            .collect();
        assert_eq!(planned, ["prd-free"], "{payload}");
        if blocked {
            assert!(
                payload["serial_queue"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|entry| entry["id"] == "prd-free"
                        && entry["reason"].as_str().unwrap().contains("rfc-pending")),
                "unclaimed blocked work must remain visible: {payload}"
            );
        }
        assert_eq!(std::fs::read(&claim_path).unwrap(), before);
        assert!(
            !fixture
                .workspace_path
                .join("claims/prd-claimed.yaml")
                .exists()
        );
        assert_eq!(
            sources.each_ref().map(|path| std::fs::read(path).unwrap()),
            source_before
        );
    }
}

#[cfg(not(windows))]
#[tokio::test]
async fn dispatch_refuses_an_ambiguous_legacy_claim_without_reassigning_it() {
    let fixture = McpFixture::new_with_seed(seed_two_prds_sharing_one_display_id).await;
    let claim_path = legacy_dispatch_claim(&fixture.workspace_path);
    let before = std::fs::read(&claim_path).unwrap();
    let result = fixture
        .call_tool_json("forgeplan_dispatch", serde_json::json!({"agents": 2}))
        .await;
    assert!(result.is_error, "{}", result.raw_text);
    let payload = result.json.as_ref().unwrap();
    assert_eq!(payload["code"], "ambiguous");
    let keys: Vec<_> = payload["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|candidate| candidate["canonical_key"].as_str().unwrap())
        .collect();
    assert_eq!(keys, ["prd-alpha", "prd-beta"]);
    assert_eq!(std::fs::read(&claim_path).unwrap(), before);
    for key in keys {
        assert!(
            !fixture
                .workspace_path
                .join(format!("claims/{key}.yaml"))
                .exists()
        );
    }
}

#[cfg(not(windows))]
#[tokio::test]
async fn dispatch_refuses_colliding_legacy_canonical_sources_instead_of_hydrating_the_first() {
    use forgeplan_core::constellation::{
        capture::{CaptureBudget, CaptureLimits},
        facade::{MaintainCapability, maintain_index},
        source_root::OpenedSourceRoot,
        storage,
    };
    use std::time::Instant;

    let fixture = McpFixture::new_with_seed(seed_dispatch_prds).await;
    let ws = fixture.workspace_path.canonicalize().unwrap();
    let first = ws.join("prds/prd-claimed.md");
    let conflict = ws.join("prds/second-claimant.md");
    let first_before = std::fs::read(&first).unwrap();
    let claim = legacy_dispatch_claim(&ws);
    let claim_before = std::fs::read(&claim).unwrap();
    let conflict_bytes =
        b"---\nid: PRD-003\nslug: prd-claimed\nkind: prd\nstatus: draft\ntitle: Other\n\
        affected_files: [src/other.rs]\ndomain: frontend\n---\n\nDifferent work.\n";
    let index = ws.join("lance");
    let current = index.join(storage::CURRENT_FILE_NAME);

    for migrated in [false, true] {
        if migrated {
            let deadline = Instant::now() + Duration::from_secs(120);
            let mut budget = CaptureBudget::until(deadline);
            let root = OpenedSourceRoot::open_registered(&ws, &mut budget).unwrap();
            let capability =
                MaintainCapability::from_opened_root_for_legacy_handoff(ws.clone(), root).unwrap();
            maintain_index(&capability, CaptureLimits::default(), deadline)
                .await
                .unwrap();
        }
        let before = storage::read_current(&index).unwrap();
        assert_eq!(before.is_some(), migrated);
        std::fs::write(&conflict, conflict_bytes).unwrap();
        let result = fixture
            .call_tool_json("forgeplan_dispatch", serde_json::json!({"agents": 2}))
            .await;
        assert!(result.is_error, "{}", result.raw_text);
        let payload = result.json.as_ref().unwrap();
        assert_eq!(payload["code"], "conflicting_canonical_key");
        assert_eq!(payload["input"], "prd-claimed");
        let candidates = payload["candidates"].as_array().unwrap();
        let paths: Vec<_> = candidates
            .iter()
            .map(|candidate| {
                assert_eq!(candidate["canonical_key"], "prd-claimed");
                candidate["relative_path"].as_str().unwrap()
            })
            .collect();
        assert_eq!(paths, ["prds/prd-claimed.md", "prds/second-claimant.md"]);
        assert_eq!(storage::read_current(&index).unwrap(), before);

        if migrated {
            let damaged = b"{broken";
            std::fs::write(&current, damaged).unwrap();
            let result = fixture
                .call_tool_json("forgeplan_dispatch", serde_json::json!({"agents": 2}))
                .await;
            assert!(result.is_error, "{}", result.raw_text);
            assert!(
                result.raw_text.contains("CURRENT.json"),
                "{}",
                result.raw_text
            );
            assert!(!result.raw_text.contains("conflicting_canonical_key"));
            assert_eq!(std::fs::read(&current).unwrap(), damaged);
        } else {
            let unreadable = ws.join("prds/PRD-999-unreadable.md");
            let malformed = b"---\nid: [\n";
            std::fs::write(&unreadable, malformed).unwrap();
            let result = fixture
                .call_tool_json("forgeplan_dispatch", serde_json::json!({"agents": 2}))
                .await;
            assert!(result.is_error, "{}", result.raw_text);
            let payload = result.json.as_ref().expect("structured incomplete census");
            assert_eq!(payload["code"], "incomplete_capture");
            assert_eq!(payload["candidates"], serde_json::json!([]));
            assert!(result.raw_text.contains("prds/PRD-999-unreadable.md"));
            assert_eq!(std::fs::read(&unreadable).unwrap(), malformed);
            assert_eq!(storage::read_current(&index).unwrap(), before);
            std::fs::remove_file(unreadable).unwrap();
        }
        assert_eq!(std::fs::read(&first).unwrap(), first_before);
        assert_eq!(std::fs::read(&conflict).unwrap(), conflict_bytes);
        assert_eq!(std::fs::read(&claim).unwrap(), claim_before);
        assert!(!ws.join("claims/prd-claimed.yaml").exists());
        if !migrated {
            std::fs::remove_file(&conflict).unwrap();
        }
    }
}

#[cfg(windows)]
#[tokio::test]
async fn native_windows_refuses_legacy_mcp_storage_initialization_without_mutation() {
    let temp = TempDir::new().unwrap();
    let ws = workspace::init_workspace(temp.path(), "windows-legacy-refusal")
        .expect("initialize canonical workspace");
    let guard = workspace::acquire_workspace_lock(&ws)
        .await
        .expect("acquire workspace lock");
    let before = std::fs::read_dir(&ws)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect::<std::collections::BTreeSet<_>>();
    let error = match LanceStore::init_new(&ws, &guard).await {
        Ok(_) => panic!("native Windows must refuse legacy identity initialization"),
        Err(error) => error,
    };
    assert!(
        error
            .to_string()
            .contains("legacy identity initialization is unavailable on Windows"),
        "{error:#}"
    );
    drop(guard);
    let after = std::fs::read_dir(&ws)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(after, before);
    assert!(!ws.join("lance").exists());
}
#[cfg(windows)]
#[tokio::test]
async fn native_windows_raw_capture_reads_and_refuses_ambiguous_alias_without_mutation() {
    let temp = TempDir::new().expect("private fixture directory");
    let ws = workspace::init_workspace(temp.path(), "windows-raw-capture")
        .expect("initialize canonical workspace");
    let alpha = ws.join("prds/alpha.md");
    let beta = ws.join("prds/beta.md");
    std::fs::create_dir_all(alpha.parent().unwrap()).unwrap();
    let alpha_bytes = b"---\nid: PRD-001\nslug: prd-alpha\nkind: prd\nstatus: draft\ntitle: Alpha\n---\n\nAlpha captured body.\n";
    let beta_bytes = b"---\nid: PRD-001\nslug: prd-beta\nkind: prd\nstatus: draft\ntitle: Beta\n---\n\nBeta captured body.\n";
    std::fs::write(&alpha, alpha_bytes).unwrap();
    std::fs::write(&beta, beta_bytes).unwrap();
    let server = McpFixture::new_rooted(temp.path().to_path_buf()).await;

    let claims = forgeplan_core::claim::ClaimStore::new(&ws);
    claims
        .claim_for(
            "prd-alpha",
            "PRD-001",
            "windows-fixture-agent",
            chrono::Duration::minutes(10),
            None,
        )
        .await
        .expect("write fixture advisory claim");
    forgeplan_core::phase::store::initialize_phase(&ws, "prd-alpha", None)
        .await
        .expect("write fixture phase sidecar");

    let alpha_response = server
        .call_tool_json("forgeplan_get", serde_json::json!({"id": "prd-alpha"}))
        .await;
    assert!(alpha_response.raw_text.contains("windows-fixture-agent"));
    assert!(alpha_response.raw_text.contains("Phase:"));
    let alpha_read = alpha_response.assert_ok();
    assert_eq!(alpha_read["canonical_key"], "prd-alpha");
    assert_eq!(alpha_read["title"], "Alpha");
    assert_eq!(
        alpha_read["body"].as_str().unwrap().trim(),
        "Alpha captured body."
    );
    let alias_get = server
        .call_tool_json("forgeplan_get", serde_json::json!({"id": "PRD-001"}))
        .await;
    assert!(alias_get.is_error, "{}", alias_get.raw_text);
    let alias_error = alias_get.json.as_ref().expect("typed alias refusal");
    assert_eq!(alias_error["code"], "ambiguous");
    let alias_candidates: Vec<_> = alias_error["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|candidate| candidate["canonical_key"].as_str().unwrap())
        .collect();
    assert_eq!(alias_candidates, ["prd-alpha", "prd-beta"]);

    let listed = server
        .call_tool_json("forgeplan_list", serde_json::json!({}))
        .await;
    let keys: Vec<_> = listed.assert_ok()["artifacts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|artifact| artifact["canonical_key"].as_str().unwrap())
        .collect();
    assert_eq!(keys, ["prd-alpha", "prd-beta"]);

    let search = server
        .call_tool_json(
            "forgeplan_search",
            serde_json::json!({"query": "Alpha captured body", "mode": "keyword"}),
        )
        .await;
    let results = search.assert_ok()["results"].as_array().unwrap().clone();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["canonical_key"], "prd-alpha");

    let validated = server
        .call_tool_json("forgeplan_validate", serde_json::json!({"id": "prd-alpha"}))
        .await
        .assert_ok()
        .clone();
    assert_eq!(validated["total_artifacts"], 1);
    assert_eq!(validated["results"][0]["canonical_key"], "prd-alpha");

    let invalid = server
        .call_tool_json("forgeplan_validate", serde_json::json!({"id": "PRD-001"}))
        .await;
    assert!(invalid.is_error, "{}", invalid.raw_text);
    assert_eq!(invalid.json.as_ref().unwrap()["code"], "ambiguous");

    let phase = server
        .call_tool_json("forgeplan_phase", serde_json::json!({"id": "prd-alpha"}))
        .await;
    let phase = phase.assert_ok();
    assert_eq!(phase["current_phase"], "shape");
    assert_eq!(phase["canonical_key"], "prd-alpha");

    assert_eq!(std::fs::read(&alpha).unwrap(), alpha_bytes);
    assert_eq!(std::fs::read(&beta).unwrap(), beta_bytes);
    assert!(!ws.join("lance").exists());
    assert!(!ws.join("CURRENT.json").exists());
}
