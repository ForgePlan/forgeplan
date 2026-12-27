//! Phase 2.4 — MCP server end-to-end integration tests.
//!
//! Why this file exists
//! --------------------
//! Pre-Phase-2.4 the `forgeplan-mcp` crate had three integration test files
//! totaling ~12 tests:
//!   * `server_capabilities.rs` — `get_info()`-only smoke tests.
//!   * `fpf_search_handler.rs`  — direct call into the `pub` FPF handler with
//!     no JSON-RPC wire involvement.
//!   * `soft_delete_integration.rs` — `forgeplan_core::undo` primitives, no
//!     MCP server in the loop.
//!
//! None of them booted the real `ForgeplanServer`, opened a JSON-RPC transport,
//! issued `initialize`, and exchanged `tools/call` requests. PR #268 (PROB-060
//! Phase 2 ID-assignment) added eight new tools and a brand new response shape
//! (`slug` + `predicted_number` + `assigned_number` + `id_canonical` +
//! `id_display` + `hint` triple) plus slug-aware methodology hints — none of
//! which were exercised end-to-end.
//!
//! These tests close that gap. They:
//!   1. Spin up a real `ForgeplanServer` rooted at a tempdir workspace.
//!   2. Pair it with an in-memory `tokio::io::duplex` JSON-RPC transport.
//!   3. Drive an `()`-handler client through the rmcp `ServiceExt` initialize
//!      handshake.
//!   4. Issue `peer.call_tool(...)` requests and parse the textual JSON
//!      payload returned in `CallToolResult.content[0]`.
//!
//! Test matrix (PROB-060 / SPEC-005 / ADR-012 Phase 2.4 — CD-2 / CD-5):
//!
//! | T#  | Tool                | Contract pinned                                 |
//! |-----|---------------------|-------------------------------------------------|
//! | T1  | forgeplan_new       | full identity triple in response                |
//! | T2  | forgeplan_get       | accepts slug input                              |
//! | T3  | forgeplan_get       | accepts display id input                        |
//! | T4  | forgeplan_list      | each item carries identity triple               |
//! | T5  | forgeplan_search    | each hit carries identity triple                |
//! | T6  | forgeplan_get       | pre-merge hint uses slug (assigned_number=null) |
//! | T7  | forgeplan_get       | post-merge hint uses display id                 |
//! | T8  | forgeplan_validate  | accepts display id (current contract)           |
//! | T9  | forgeplan_score     | returns R_eff for display id                    |
//! | T10 | forgeplan_link      | typed relation creates link via display ids     |
//! | T11 | forgeplan_health    | runs on a fresh workspace without panicking     |
//! | T12 | multi-tool flow     | new → validate → score → list chain             |
//! | T13 | legacy artifact     | no-slug body falls back to lowercased id        |
//!
//! Pre-merge / legacy fixtures (T6 + T13) are seeded via
//! `LanceStore::create_artifact_for_test` (gated by the `test-helpers`
//! feature) so we can write bodies the server itself would never emit
//! (`assigned_number: null`, missing slug).

use forgeplan_core::db::store::NewArtifact;
use serde_json::json;

mod common;
use common::{CallToolEnvelope, McpFixture};

fn opened_maintenance_capability(
    workspace: &std::path::Path,
    deadline: std::time::Instant,
) -> forgeplan_core::constellation::facade::MaintainCapability {
    let canonical = workspace.canonicalize().unwrap();
    let mut budget = forgeplan_core::constellation::capture::CaptureBudget::until(deadline);
    let root = forgeplan_core::constellation::source_root::OpenedSourceRoot::open_registered(
        &canonical,
        &mut budget,
    )
    .unwrap();
    forgeplan_core::constellation::facade::MaintainCapability::from_opened_root(canonical, root)
        .unwrap()
}

/// Build a frontmatter+body string with explicit `assigned_number: null`
/// — the Phase 2 "pre-merge" form that the CI bot will eventually mint.
/// `forgeplan_new` itself never emits this shape today (Phase 1.x sets
/// `assigned_number = predicted_number` immediately), so the only way to
/// land it in storage is via the `test-helpers` create path.
fn body_with_null_assigned(slug: &str, kind: &str, predicted: u32, title: &str) -> String {
    let display = format!("{}-{predicted}?", kind.to_uppercase());
    let stored_id = format!("{}-{predicted:03}", kind.to_uppercase());
    format!(
        "---\n\
id: {stored_id}\n\
slug: \"{slug}\"\n\
predicted_number: {predicted}\n\
assigned_number: null\n\
title: \"{title}\"\n\
status: draft\n\
---\n\
\n\
# {display}: {title}\n\
\n\
Body for the pre-merge fixture.\n"
    )
}

/// Build a body with no `slug` / `predicted_number` / `assigned_number`
/// fields at all — the "legacy" pre-Phase-2 shape. `identity_from_record`
/// must surface `slug = None` and `id_canonical = lowercased id`.
fn body_legacy(id: &str, title: &str) -> String {
    format!(
        "---\n\
id: {id}\n\
title: \"{title}\"\n\
status: active\n\
---\n\
\n\
# {id}: {title}\n\
\n\
Legacy body without identity fields.\n"
    )
}

// ── T1: forgeplan_new full identity triple ────────────────────────────

/// PROB-060 Phase 2 W1.A (CD-2 binding): a fresh artifact response carries
/// the slug + predicted + assigned + id_canonical + id_display triple in
/// addition to the legacy `id` field, plus a `hint` narrating which form
/// to put into commit `Refs:`.
#[tokio::test]
async fn t1_forgeplan_new_returns_full_identity_triple() {
    let fx = McpFixture::new().await;

    let resp = fx
        .call_tool_json("forgeplan_new", json!({"kind": "prd", "title": "Test PRD"}))
        .await
        .assert_ok()
        .clone();
    assert_eq!(resp["id"], "PRD-001");
    assert_eq!(resp["kind"], "prd");
    assert_eq!(resp["title"], "Test PRD");
    assert!(resp["filepath"].as_str().unwrap_or("").ends_with(".md"));

    let key = resp["canonical_key"].as_str().expect("canonical_key");
    assert!(!key.is_empty());
    assert_eq!(resp["slug"], key);
    assert_eq!(resp["id_canonical"], key);
    assert_eq!(resp["predicted_number"], 1);
    assert_eq!(resp["assigned_number"], 1);
    assert_eq!(resp["id_display"], "PRD-001");

    let get = fx
        .call_tool_json("forgeplan_get", json!({"id": key}))
        .await
        .assert_ok()
        .clone();
    assert_eq!(get["canonical_key"], key);
    assert_eq!(get["id"], resp["id"]);
}

// ── T2: forgeplan_get accepts slug ────────────────────────────────────

/// CD-2: `forgeplan_get` resolves a slug input via `LanceStore::resolve_id`
/// and returns the same record it would for the display id. Same identity
/// triple on the way out.
#[tokio::test]
async fn t2_forgeplan_get_accepts_slug() {
    let fx = McpFixture::new().await;
    let created = fx
        .call_tool_json("forgeplan_new", json!({"kind": "prd", "title": "Test PRD"}))
        .await
        .assert_ok()
        .clone();
    let key = created["canonical_key"].as_str().expect("canonical key");

    let resp = fx
        .call_tool_json("forgeplan_get", json!({"id": key}))
        .await
        .assert_ok()
        .clone();
    assert_eq!(resp["id"], "PRD-001");
    assert_eq!(resp["canonical_key"], key);
    assert_eq!(resp["slug"], key);
    assert_eq!(resp["id_canonical"], key);
    assert_eq!(resp["id_display"], "PRD-001");
    assert!(resp["body"].as_str().unwrap_or("").contains("Test PRD"));
}

// ── T3: forgeplan_get accepts display id ──────────────────────────────

/// CD-2 / ADR-012 invariant I-3: lookup accepts both forms and resolves to
/// the same canonical artifact.
#[tokio::test]
async fn t3_forgeplan_get_accepts_display_id() {
    let fx = McpFixture::new().await;
    let created = fx
        .call_tool_json(
            "forgeplan_new",
            json!({"kind": "rfc", "title": "Sample RFC"}),
        )
        .await
        .assert_ok()
        .clone();
    let key = created["canonical_key"].as_str().expect("canonical key");

    let resp = fx
        .call_tool_json("forgeplan_get", json!({"id": "rfc-001"}))
        .await
        .assert_ok()
        .clone();
    assert_eq!(resp["id"], "RFC-001");
    assert_eq!(resp["canonical_key"], key);
    assert_eq!(resp["slug"], key);
    assert_eq!(resp["id_display"], "RFC-001");

    let resp2 = fx
        .call_tool_json("forgeplan_get", json!({"id": "Rfc-1"}))
        .await
        .assert_ok()
        .clone();
    assert_eq!(resp2["canonical_key"], key);
}

// ── T4: forgeplan_list returns identity per item ──────────────────────

/// Each `ListResponse.artifacts` item carries the full identity triple so
/// agents can pick a hit and immediately use the slug in commit refs
/// without a second `forgeplan_get` round-trip.
#[tokio::test]
async fn t4_forgeplan_list_returns_identity_per_item() {
    let fx = McpFixture::new().await;

    for title in ["Auth System", "Billing Tile", "Search Page"] {
        fx.call_tool_json("forgeplan_new", json!({"kind": "prd", "title": title}))
            .await
            .assert_ok();
    }

    let env = fx
        .call_tool_json("forgeplan_list", json!({"kind": "prd"}))
        .await;
    let resp = env.assert_ok();

    let items = resp["artifacts"].as_array().expect("artifacts array");
    assert_eq!(items.len(), 3, "three PRDs created, three listed");
    assert_eq!(resp["total"], 3);

    let mut keys = std::collections::HashSet::new();
    for item in items {
        assert!(item["id"].is_string(), "display id present: {item}");
        let key = item["canonical_key"]
            .as_str()
            .expect("canonical key present in list");
        assert!(
            keys.insert(key.to_string()),
            "list identities are unique: {item}"
        );
        assert_eq!(item["slug"], key);
        assert_eq!(item["id_canonical"], key);
        assert_eq!(item["id_display"], item["id"]);

        let record = fx
            .call_tool_json("forgeplan_get", json!({"id": key}))
            .await
            .assert_ok()
            .clone();
        assert_eq!(record["canonical_key"], key);
        assert_eq!(record["id"], item["id"]);
        assert_eq!(record["title"], item["title"]);
    }
    assert_eq!(
        keys.len(),
        3,
        "three independent documents retain distinct keys"
    );
}

// ── T5: forgeplan_search returns identity per hit ─────────────────────

/// Search hits carry the identity triple so a follow-up tool call can use
/// the slug directly. Exercises both the smart-mode path (default) and
/// pins that the augmented frontmatter is reachable through search.
#[tokio::test]
async fn t5_forgeplan_search_returns_identity_per_hit() {
    let fx = McpFixture::new().await;

    fx.call_tool_json(
        "forgeplan_new",
        json!({"kind": "prd", "title": "Authentication Service"}),
    )
    .await
    .assert_ok();
    fx.call_tool_json(
        "forgeplan_new",
        json!({"kind": "prd", "title": "Billing Pipeline"}),
    )
    .await
    .assert_ok();

    // Smart mode (default) — should at minimum return our two artifacts.
    let env = fx
        .call_tool_json(
            "forgeplan_search",
            json!({"query": "Authentication", "limit": 5}),
        )
        .await;
    let resp = env.assert_ok();
    let results = resp["results"].as_array().expect("results array");
    assert!(
        !results.is_empty(),
        "smart search must surface at least one hit for `Authentication`: {resp}"
    );

    // Every hit carries identity fields. The schema is `Option<>` so legacy
    // hits would emit `slug = null` — for fresh artifacts we expect the
    // augmented form, but we assert on `id_canonical`/`id_display` which
    // are unconditionally populated.
    for hit in results {
        assert!(
            hit["id"].is_string() && !hit["id"].as_str().unwrap().is_empty(),
            "hit must carry id: {hit}"
        );
        assert!(
            hit["id_canonical"].is_string() && !hit["id_canonical"].as_str().unwrap().is_empty(),
            "hit must carry id_canonical: {hit}"
        );
        assert!(
            hit["id_display"].is_string() && !hit["id_display"].as_str().unwrap().is_empty(),
            "hit must carry id_display: {hit}"
        );
    }
}

// ── T6: pre-merge — slug-aware hint ───────────────────────────────────

/// W1.B / CD-5: when `assigned_number: null` (Phase-2 pre-merge form),
/// `forgeplan_get`'s `_next_action` hint must use the **slug**, not the
/// `?`-marked predicted display id, so that downstream agents stamp the
/// correct ref form into commit messages.
///
/// We seed the artifact directly via `create_artifact_for_test` because
/// the live MCP `forgeplan_new` path always sets `assigned_number` to the
/// predicted number in Phase 1.x; only the future CI-bot flow emits the
/// null shape.
#[tokio::test]
async fn t6_forgeplan_get_pre_merge_hint_uses_slug() {
    // Round 1 fix: use `new_with_seed` so seeding happens BEFORE server
    // opens its own LanceStore handle (which captures a versioned snapshot).
    // Post-init seeding via `forgeplan_list` refresh не работает на
    // current LanceStore caching layer — server's handle persists pre-seed
    // snapshot. The fixture's `new_with_seed` was designed для exactly
    // this case (см. fixture docstring).
    let fx = McpFixture::new_with_seed(|store, seed_guard| async move {
        let body = body_with_null_assigned("prd-pre-merge-feature", "prd", 7, "Pre Merge Feature");
        store
            .create_artifact_for_test(
                &seed_guard,
                &NewArtifact {
                    canonical_key: "prd-pre-merge-feature".into(),
                    id: "PRD-007".into(),
                    kind: "prd".into(),
                    status: "draft".into(),
                    title: "Pre Merge Feature".into(),
                    body,
                    depth: "standard".into(),
                    author: None,
                    parent_epic: None,
                    valid_until: None,
                    tags: Vec::new(),
                },
            )
            .await
            .expect("seed pre-merge artifact");
    })
    .await;

    let env = fx
        .call_tool_json("forgeplan_get", json!({"id": "PRD-007"}))
        .await;
    let resp = env.assert_ok();

    assert_eq!(resp["slug"], "prd-pre-merge-feature");
    assert!(
        resp["assigned_number"].is_null(),
        "fixture preserves explicit null: {}",
        resp["assigned_number"]
    );
    assert_eq!(
        resp["id_display"], "PRD-7?",
        "pre-merge display form carries `?` marker"
    );
    assert_eq!(resp["id_canonical"], "prd-pre-merge-feature");

    // CD-5: the next-action hint uses the slug, not `PRD-7?`. Otherwise
    // an agent would commit `Refs: PRD-7?` which is a broken pointer.
    let next = resp["_next_action"].as_str().expect("_next_action present");
    assert!(
        next.contains("prd-pre-merge-feature"),
        "pre-merge hint must reference the slug: {next}"
    );
    assert!(
        !next.contains("PRD-7?"),
        "pre-merge hint must NOT reference the predicted display id: {next}"
    );
}

// ── T7: post-merge — display-id hint ──────────────────────────────────

/// Mirror of T6 for the post-merge case: when `assigned_number` is set to
/// a u32, the hint uses the zero-padded display id (`PRD-007`). This is
/// the Phase 1.x default, so the live `forgeplan_new` path produces it
/// without a fixture.
#[tokio::test]
async fn t7_forgeplan_get_post_merge_hint_uses_display_id() {
    let fx = McpFixture::new().await;

    fx.call_tool_json(
        "forgeplan_new",
        json!({"kind": "prd", "title": "Stable Feature"}),
    )
    .await
    .assert_ok();

    let env = fx
        .call_tool_json("forgeplan_get", json!({"id": "PRD-001"}))
        .await;
    let resp = env.assert_ok();

    assert_eq!(resp["assigned_number"], 1, "Phase 1.x auto-assigns");
    assert_eq!(resp["id_display"], "PRD-001");

    // For active/draft transitions the hint chains to validate; both
    // variants put the display id (post-merge ref form) into the command.
    let next = resp["_next_action"].as_str().expect("_next_action present");
    assert!(
        next.contains("PRD-001"),
        "post-merge hint must reference the display id: {next}"
    );
}

#[tokio::test]
async fn lifecycle_reporting_hints_use_resolved_tool_arguments() {
    let fx = McpFixture::new_with_seed(|store, lock| async move {
        for (id, canonical, kind, status, body) in [
            (
                "PRD-001",
                "prd-hint-broken",
                "prd",
                "draft",
                "A deliberately incomplete proposal.",
            ),
            (
                "EVID-001",
                "evid-active-support",
                "evidence",
                "active",
                "verdict: supports\ncongruence_level: 3\nevidence_type: test",
            ),
            (
                "EVID-002",
                "evid-active-weaken",
                "evidence",
                "active",
                "verdict: weakens\ncongruence_level: 3\nevidence_type: test",
            ),
            (
                "EVID-003",
                "evid-active-refute",
                "evidence",
                "active",
                "verdict: refutes\ncongruence_level: 3\nevidence_type: test",
            ),
            (
                "EVID-004",
                "evid-terminal-deprecated",
                "evidence",
                "deprecated",
                "verdict: supports\ncongruence_level: 3\nevidence_type: test",
            ),
            (
                "EVID-005",
                "evid-terminal-superseded",
                "evidence",
                "superseded",
                "verdict: supports\ncongruence_level: 3\nevidence_type: test",
            ),
            (
                "HYP-001",
                "hyp-hint-proposed",
                "hypothesis",
                "draft",
                "## Hypothesis\n\nThe release format preserves current client compatibility.",
            ),
        ] {
            let hypothesis_state = if kind == "hypothesis" {
                "hypothesis_state: inferred\n"
            } else {
                ""
            };
            let body = format!(
                "---\nid: {id}\nkind: {kind}\nstatus: {status}\ntitle: Hint fixture\n\
                 slug: {canonical}\n{hypothesis_state}depth: standard\n---\n\n{body}\n"
            );
            store
                .create_artifact_for_test(
                    &lock,
                    &NewArtifact {
                        id: id.into(),
                        canonical_key: canonical.into(),
                        kind: kind.into(),
                        status: status.into(),
                        title: "Hint fixture".into(),
                        body,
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
    })
    .await;

    let invalid_envelope = fx
        .call_tool_json("forgeplan_validate", json!({"id": "PRD-001"}))
        .await;
    let invalid = invalid_envelope.assert_ok();
    assert_eq!(
        invalid["_next_action"],
        "forgeplan_validate id=prd-hint-broken"
    );
    let invalid_review_envelope = fx
        .call_tool_json("forgeplan_review", json!({"id": "PRD-001"}))
        .await;
    let invalid_review = invalid_review_envelope.assert_ok();
    assert_eq!(
        invalid_review["_next_action"],
        "forgeplan_validate id=prd-hint-broken"
    );

    for (id, canonical) in [
        ("EVID-001", "evid-active-support"),
        ("EVID-002", "evid-active-weaken"),
        ("EVID-003", "evid-active-refute"),
        ("EVID-004", "evid-terminal-deprecated"),
        ("EVID-005", "evid-terminal-superseded"),
    ] {
        let validated_envelope = fx
            .call_tool_json("forgeplan_validate", json!({"id": id}))
            .await;
        let validated = validated_envelope.assert_ok();
        assert_eq!(
            validated["_next_action"],
            format!("forgeplan_get id={canonical}")
        );
        let reviewed_envelope = fx
            .call_tool_json("forgeplan_review", json!({"id": id}))
            .await;
        let reviewed = reviewed_envelope.assert_ok();
        assert_eq!(
            reviewed["_next_action"],
            format!("forgeplan_get id={canonical}")
        );
        let get_id = reviewed["_next_action"]
            .as_str()
            .unwrap()
            .strip_prefix("forgeplan_get id=")
            .unwrap();
        let followed_envelope = fx
            .call_tool_json("forgeplan_get", json!({"id": get_id}))
            .await;
        assert_eq!(followed_envelope.assert_ok()["canonical_key"], canonical);
        assert!(
            !reviewed["_next_action"]
                .as_str()
                .unwrap()
                .contains("activate")
        );
    }

    let explicit_workspace = fx.workspace_path.to_string_lossy();
    let explicit = fx
        .call_tool_json(
            "forgeplan_review",
            json!({"id": "EVID-001", "workspace": explicit_workspace}),
        )
        .await;
    assert_eq!(
        explicit.assert_ok()["_next_action"],
        format!(
            "forgeplan_get id=evid-active-support workspace=\"{}\"",
            fx.workspace_path.display()
        )
    );

    let grouped_envelope = fx.call_tool_json("forgeplan_validate", json!({})).await;
    let grouped = grouped_envelope.assert_ok();
    assert_eq!(grouped["_next_action"], "forgeplan_health");
    let explicit_workspace = fx.workspace_path.to_string_lossy();
    let grouped_explicit_envelope = fx
        .call_tool_json(
            "forgeplan_validate",
            json!({"workspace": explicit_workspace}),
        )
        .await;
    let grouped_explicit = grouped_explicit_envelope.assert_ok();
    assert_eq!(
        grouped_explicit["_next_action"],
        format!(
            "forgeplan_list workspace=\"{}\"",
            fx.workspace_path.display()
        )
    );

    let empty = McpFixture::new().await;
    let empty_envelope = empty.call_tool_json("forgeplan_validate", json!({})).await;
    let empty_result = empty_envelope.assert_ok();
    assert_eq!(empty_result["_next_action"], "forgeplan_health");
}

// ── T8: forgeplan_validate via resolved identity ──────────────────────

/// Validation accepts both display ids and canonical keys for the same
/// valid draft, and returns one stable primary action.
#[tokio::test]
async fn t8_forgeplan_validate_via_display_id() {
    let fx = McpFixture::new_with_seed(|store, lock| async move {
        let body = "---\nid: NOTE-001\nkind: note\nstatus: draft\n\
                    title: Validation Subject\nslug: note-validation-subject\n\
                    depth: tactical\n---\n\n## Summary\n\n\
                    A valid note records the selected publication format and rationale.\n";
        store
            .create_artifact_for_test(
                &lock,
                &NewArtifact {
                    id: "NOTE-001".into(),
                    canonical_key: "note-validation-subject".into(),
                    kind: "note".into(),
                    status: "draft".into(),
                    title: "Validation Subject".into(),
                    body: body.into(),
                    depth: "tactical".into(),
                    author: None,
                    parent_epic: None,
                    valid_until: None,
                    tags: Vec::new(),
                },
            )
            .await
            .unwrap();
    })
    .await;

    let env = fx
        .call_tool_json("forgeplan_validate", json!({"id": "NOTE-001"}))
        .await;
    let resp = env.assert_ok();
    assert_eq!(
        resp["_next_action"],
        "forgeplan_review id=note-validation-subject"
    );
    let next = resp["_next_action"].as_str().expect("primary action");
    let follow_id = next
        .strip_prefix("forgeplan_review id=")
        .expect("review tool arguments");
    let followed_envelope = fx
        .call_tool_json("forgeplan_review", json!({"id": follow_id}))
        .await;
    assert_eq!(followed_envelope.assert_ok()["artifact_id"], "NOTE-001");
    assert_eq!(resp["total_artifacts"], 1, "scoped to the requested id");
    let results = resp["results"].as_array().expect("results array");
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["artifact_id"], "NOTE-001");

    let slug_env = fx
        .call_tool_json(
            "forgeplan_validate",
            json!({"id": "note-validation-subject"}),
        )
        .await;
    let slug = slug_env.assert_ok();
    assert_eq!(slug["total_artifacts"], resp["total_artifacts"]);
    assert_eq!(
        slug["results"][0]["canonical_key"],
        "note-validation-subject"
    );
    assert_eq!(slug["results"][0]["artifact_id"], "NOTE-001");
    assert_eq!(slug["_next_action"], resp["_next_action"]);

    let workspace = fx.workspace_path.to_string_lossy();
    let explicit = fx
        .call_tool_json(
            "forgeplan_validate",
            json!({"id": "NOTE-001", "workspace": workspace}),
        )
        .await;
    let explicit = explicit.assert_ok();
    assert_eq!(
        explicit["_next_action"],
        format!(
            "forgeplan_review id=note-validation-subject workspace=\"{}\"",
            fx.workspace_path.display()
        )
    );
}

// ── T9: forgeplan_score returns R_eff for display id ──────────────────

/// `forgeplan_score` returns a numeric `r_eff` even when no evidence is
/// linked (R_eff defaults to 0.0 in that case). Pins that the score path
/// reaches the artifact and emits the F-G-R breakdown.
#[tokio::test]
async fn t9_forgeplan_score_returns_r_eff_for_display_id() {
    let fx = McpFixture::new().await;

    fx.call_tool_json(
        "forgeplan_new",
        json!({"kind": "prd", "title": "Scoring Subject"}),
    )
    .await
    .assert_ok();

    let env = fx
        .call_tool_json("forgeplan_score", json!({"id": "PRD-001"}))
        .await;
    let resp = env.assert_ok();
    assert_eq!(resp["id"], "PRD-001");
    assert!(
        resp["r_eff"].is_number(),
        "r_eff must be numeric: {}",
        resp["r_eff"]
    );
    assert!(
        resp["evidence"].is_array(),
        "evidence breakdown is always an array (possibly empty)"
    );
    // F-G-R fields must be present — they're part of the v0.10+ contract.
    for field in ["self_score", "formality", "granularity", "reliability"] {
        assert!(
            resp[field].is_number(),
            "F-G-R field `{field}` must be numeric: {}",
            resp[field]
        );
    }
    assert!(
        resp["overall_grade"].is_string(),
        "overall_grade letter must be present"
    );
}

// ── T10: forgeplan_link with typed relation ───────────────────────────

/// `forgeplan_link` resolves source and target and persists the typed relation.
#[tokio::test]
async fn t10_forgeplan_link_typed_relation() {
    let fx = McpFixture::new().await;
    let prd = fx
        .call_tool_json(
            "forgeplan_new",
            json!({"kind": "prd", "title": "Linkable PRD"}),
        )
        .await
        .assert_ok()
        .clone();
    let rfc = fx
        .call_tool_json(
            "forgeplan_new",
            json!({"kind": "rfc", "title": "Linkable RFC"}),
        )
        .await
        .assert_ok()
        .clone();

    fx.call_tool_json(
        "forgeplan_link",
        json!({
            "source": "PRD-001",
            "target": "RFC-001",
            "relation": "informs",
        }),
    )
    .await
    .assert_ok();
    let prd_key = prd["canonical_key"].as_str().expect("PRD canonical key");
    let rfc_key = rfc["canonical_key"].as_str().expect("RFC canonical key");
    let source =
        std::fs::read_to_string(prd["filepath"].as_str().expect("PRD source path")).unwrap();
    let (frontmatter, _) =
        forgeplan_core::artifact::frontmatter::parse_frontmatter(&source).unwrap();
    assert_eq!(frontmatter["slug"].as_str(), Some(prd_key));
    let links = frontmatter["links"]
        .as_sequence()
        .expect("persisted relations");
    assert!(
        links
            .iter()
            .any(|link| link["target"].as_str() == Some(rfc_key)
                && link["relation"].as_str() == Some("informs")),
        "the source document must persist the canonical directed relation"
    );
}

// ── T11: forgeplan_health on a fresh workspace ────────────────────────

/// `forgeplan_health` runs without panicking on a freshly initialized
/// workspace (no artifacts, no evidence). The current contract returns a
/// JSON object describing the workspace state — we don't pin specific
/// numbers (those evolve with new health checks) but we DO pin that the
/// call returns success.
#[tokio::test]
async fn t11_forgeplan_health_on_fresh_workspace() {
    let fx = McpFixture::new().await;

    let env = fx.call_tool_json("forgeplan_health", json!({})).await;
    // Health succeeded without a panic and returned some response body.
    assert!(
        !env.is_error,
        "fresh workspace must not yield a tool error from health: {}",
        env.raw_text
    );
    assert!(
        !env.raw_text.is_empty(),
        "health response must carry text content"
    );
}

// ── T12: multi-tool conversation flow ─────────────────────────────────

/// End-to-end chain: a single client connection issues new → validate →
/// score → list. Each step independently returns success and consults
/// state mutated by the previous step. This is the closest analogue to
/// what an LLM agent does in practice.
#[tokio::test]
async fn t12_multi_tool_flow_new_validate_score_list() {
    let fx = McpFixture::new().await;

    // Step 1 — create.
    let new_env = fx
        .call_tool_json(
            "forgeplan_new",
            json!({"kind": "prd", "title": "Multi Tool"}),
        )
        .await;
    let new_resp = new_env.assert_ok();
    assert_eq!(new_resp["id"], "PRD-001");

    // Step 2 — validate the freshly-created draft.
    let val_env = fx
        .call_tool_json("forgeplan_validate", json!({"id": "PRD-001"}))
        .await;
    let val_resp = val_env.assert_ok();
    assert_eq!(val_resp["total_artifacts"], 1);

    // Step 3 — score (no evidence yet, so r_eff is 0).
    let score_env = fx
        .call_tool_json("forgeplan_score", json!({"id": "PRD-001"}))
        .await;
    let score_resp = score_env.assert_ok();
    assert_eq!(score_resp["id"], "PRD-001");

    // Step 4 — list reflects all three tool calls before it.
    let list_env = fx.call_tool_json("forgeplan_list", json!({})).await;
    let list_resp = list_env.assert_ok();
    let items = list_resp["artifacts"].as_array().expect("artifacts array");
    assert!(
        items.iter().any(|a| a["id"] == "PRD-001"),
        "PRD-001 must be visible after the chain: {list_resp}"
    );
}

// ── T13: legacy artifact (no slug field) handled gracefully ───────────

/// CD-2 fallback rule: artifacts that pre-date Phase 1 frontmatter (no
/// `slug` / `predicted_number` / `assigned_number`) MUST surface as:
///   * `slug = None`               (omitted from JSON via skip_serializing_if)
///   * `id_canonical = lowercased display id` (legacy fallback)
///   * `id_display = original id`  (no `?`, no zero-padding)
/// so that downstream tools never null-pointer on missing fields.
#[tokio::test]
async fn t13_legacy_artifact_handled_gracefully() {
    // Round 1 fix: see T6 — seed BEFORE server boot via `new_with_seed`.
    let fx = McpFixture::new_with_seed(|store, seed_guard| async move {
        let legacy_body = body_legacy("PRD-099", "Legacy Artifact");
        store
            .create_artifact_for_test(
                &seed_guard,
                &NewArtifact {
                    canonical_key: "PRD-099".into(),
                    id: "PRD-099".into(),
                    kind: "prd".into(),
                    status: "active".into(),
                    title: "Legacy Artifact".into(),
                    body: legacy_body,
                    depth: "standard".into(),
                    author: None,
                    parent_epic: None,
                    valid_until: None,
                    tags: Vec::new(),
                },
            )
            .await
            .expect("seed legacy artifact");
    })
    .await;

    // forgeplan_get must surface the legacy fallback shape.
    let get_env = fx
        .call_tool_json("forgeplan_get", json!({"id": "PRD-099"}))
        .await;
    let get_resp = get_env.assert_ok();
    assert_eq!(get_resp["id"], "PRD-099");
    assert!(
        get_resp.get("slug").map(|v| v.is_null()).unwrap_or(true),
        "legacy artifact slug is None or absent: {get_resp}"
    );
    assert_eq!(
        get_resp["id_canonical"], "prd-099",
        "legacy fallback: lowercased display id"
    );
    assert_eq!(
        get_resp["id_display"], "PRD-099",
        "legacy fallback: verbatim display id"
    );

    // forgeplan_list must include the legacy artifact with the same fallback.
    let list_env = fx
        .call_tool_json("forgeplan_list", json!({"kind": "prd"}))
        .await;
    let list_resp = list_env.assert_ok();
    let items = list_resp["artifacts"].as_array().expect("artifacts");
    let legacy = items
        .iter()
        .find(|a| a["id"] == "PRD-099")
        .expect("legacy listed");
    assert!(
        legacy.get("slug").map(|v| v.is_null()).unwrap_or(true),
        "legacy slug is None or absent in list: {legacy}"
    );
    assert_eq!(legacy["id_canonical"], "prd-099");
    assert_eq!(legacy["id_display"], "PRD-099");
}

// ── MED-1: phase_mismatches dual-key emission on MCP surface ──────────

/// w4-security-audit MED-1 (inverse PROB-064): pre-fix MCP
/// `forgeplan_health` emitted only the canonical
/// `advisory_phase_mismatches` key; agents authored against legacy CLI
/// (which still carried `phase_mismatches`) saw `null` when port'ing
/// their branching logic to MCP. After the fix the MCP surface emits
/// the same payload under both names — sourced from a single binding
/// so drift between the two keys is impossible by construction.
///
/// Mirrors the symmetric CLI guard
/// `health_json_phase_mismatches_aliases_have_identical_payload` in
/// `crates/forgeplan-cli/tests/cli_integration_test.rs:3807-3846`. The
/// CLI test pins identity on the CLI's `--json` surface; this one pins
/// it on the MCP `forgeplan_health` surface. Both together form the
/// cross-surface contract.
///
/// We do not pin specific phase_mismatches content (depends on workspace
/// config + phase-advance heuristics that evolve); identity + presence
/// is sufficient for the regression contract.
#[tokio::test]
async fn health_response_emits_both_phase_mismatches_aliases_identical_payload() {
    let fx = McpFixture::new().await;

    // Add a couple of artifacts so the emitter executes the non-trivial
    // path (matches the CLI test which также seeds two artifacts).
    let _ = fx
        .call_tool_json(
            "forgeplan_new",
            json!({"kind": "prd", "title": "Aliasing Feature"}),
        )
        .await;
    let _ = fx
        .call_tool_json(
            "forgeplan_new",
            json!({"kind": "note", "title": "Aliasing Note"}),
        )
        .await;

    let env = fx.call_tool_json("forgeplan_health", json!({})).await;
    let resp = env.assert_ok();

    let legacy = &resp["phase_mismatches"];
    let canonical = &resp["advisory_phase_mismatches"];

    // PROB-064 (inverse): both keys MUST surface — pre-fix only the
    // canonical key existed and the legacy alias resolved to `null`,
    // exactly the failure mode the audit caught.
    assert!(
        !legacy.is_null(),
        "PROB-064 inverse: legacy `phase_mismatches` MUST be present on \
         MCP surface (was null pre-fix). response = {resp}"
    );
    assert!(
        !canonical.is_null(),
        "PROB-064: canonical `advisory_phase_mismatches` MUST remain \
         present. response = {resp}"
    );

    // PROB-064 alias contract (mirrors CLI assertion verbatim — see
    // cli_integration_test.rs:3841-3845).
    assert_eq!(
        legacy, canonical,
        "PROB-064: phase_mismatches and advisory_phase_mismatches must carry \
         identical payloads (alias contract). legacy = {legacy}, canonical = {canonical}"
    );

    // Type guard — consumers branch on `.length`; an empty workspace
    // gives `[]` but never `null` / object.
    assert!(
        legacy.is_array(),
        "phase_mismatches MUST be a JSON array, got: {legacy}"
    );
    assert!(
        canonical.is_array(),
        "advisory_phase_mismatches MUST be a JSON array, got: {canonical}"
    );
}

// ── housekeeping: workspace path discoverable ─────────────────────────

/// Sanity: the fixture's own `init_workspace` succeeded and produced a
/// `.forgeplan/` directory. This check defends against silent test-harness
/// rot (a future refactor that breaks `init_workspace` would otherwise
/// only show up as cascading failures across every other test).
#[tokio::test]
async fn fixture_workspace_is_initialized() {
    let fx = McpFixture::new().await;
    assert!(
        fx.workspace_path.exists(),
        "fixture workspace path must exist: {}",
        fx.workspace_path.display()
    );
    assert!(
        fx.workspace_path.join("config.yaml").exists(),
        "config.yaml landed in fresh workspace"
    );
}

// ─────────────────────────────────────────────────────────────────────
// Audit-r2 closure — MCP integration tests for issue closures #286 / #288 / #289.
// The CLAUDE.md red-line #5 ("Verify means: unit tests + REAL E2E each
// affected surface") was previously violated — the three new tools had
// pure-Rust unit tests but no MCP-transport round-trip coverage.
// ─────────────────────────────────────────────────────────────────────

/// Issue #286 — `forgeplan_link` with `replace: true` deletes the
/// existing edge with a different relation and emits the "Replaced"
/// message shape. End-to-end through the MCP transport, not just the
/// projection helper that the existing unit tests cover.
#[tokio::test]
async fn t30_forgeplan_link_replace_swaps_mistyped_based_on() {
    let fx = McpFixture::new().await;

    fx.call_tool_json("forgeplan_new", json!({"kind": "evidence", "title": "EV"}))
        .await
        .assert_ok();
    fx.call_tool_json("forgeplan_new", json!({"kind": "prd", "title": "P"}))
        .await
        .assert_ok();

    // First link with the wrong relation.
    fx.call_tool_json(
        "forgeplan_link",
        json!({"source": "EVID-001", "target": "PRD-001", "relation": "based_on"}),
    )
    .await
    .assert_ok();

    // Re-link with `replace: true` and the correct relation.
    let env = fx
        .call_tool_json(
            "forgeplan_link",
            json!({
                "source": "EVID-001",
                "target": "PRD-001",
                "relation": "informs",
                "replace": true,
            }),
        )
        .await;
    let resp = env.assert_ok();
    let msg = resp["message"].as_str().expect("message");
    assert!(
        msg.starts_with("Replaced:"),
        "replace upsert must surface 'Replaced:' message: got {msg}"
    );
    assert!(
        msg.contains("was: --based_on-->"),
        "replace message must cite the previous relation for audit trail: {msg}"
    );
}

/// Issue #286 — `forgeplan_unlink` removes the edge and a follow-up
/// unlink fails (idempotent error path covers the existence check).
#[tokio::test]
async fn t31_forgeplan_unlink_round_trip() {
    let fx = McpFixture::new().await;

    fx.call_tool_json("forgeplan_new", json!({"kind": "prd", "title": "P"}))
        .await
        .assert_ok();
    fx.call_tool_json("forgeplan_new", json!({"kind": "rfc", "title": "R"}))
        .await
        .assert_ok();
    fx.call_tool_json(
        "forgeplan_link",
        json!({"source": "PRD-001", "target": "RFC-001", "relation": "informs"}),
    )
    .await
    .assert_ok();

    // Unlink succeeds.
    let env = fx
        .call_tool_json(
            "forgeplan_unlink",
            json!({"source": "PRD-001", "target": "RFC-001", "relation": "informs"}),
        )
        .await;
    let resp = env.assert_ok();
    let msg = resp["message"].as_str().expect("message");
    assert!(
        msg.starts_with("Unlinked:"),
        "unlink success must produce 'Unlinked:' message: {msg}"
    );

    // Second unlink fails with a clear error (existence check fired).
    let env2 = fx
        .call_tool_json(
            "forgeplan_unlink",
            json!({"source": "PRD-001", "target": "RFC-001", "relation": "informs"}),
        )
        .await;
    assert!(
        env2.is_error,
        "double-unlink must surface an error, not silent success"
    );
}

/// Issue #288 — `auto_activate_source_if_complete: true` flips a
/// complete-but-still-draft EVID to `active` in the same call as the link.
#[tokio::test]
async fn t32_forgeplan_link_auto_activates_complete_evid() {
    let fx = McpFixture::new().await;

    fx.call_tool_json("forgeplan_new", json!({"kind": "prd", "title": "P"}))
        .await
        .assert_ok();
    let evidence = fx
        .call_tool_json("forgeplan_new", json!({"kind": "evidence", "title": "E"}))
        .await
        .assert_ok()
        .clone();
    let evidence_key = evidence["canonical_key"]
        .as_str()
        .expect("evidence canonical key");
    fx.call_tool_json(
        "forgeplan_update",
        json!({
            "id": "EVID-001",
            "body": "## Structured Fields\n\nverdict: supports\ncongruence_level: 3\nevidence_type: test\n",
        }),
    )
    .await
    .assert_ok();

    let resp = fx
        .call_tool_json(
            "forgeplan_link",
            json!({
                "source": "EVID-001",
                "target": "PRD-001",
                "relation": "informs",
                "auto_activate_source_if_complete": true,
            }),
        )
        .await
        .assert_ok()
        .clone();
    assert_eq!(resp["auto_activated"], evidence_key);
    let updated = fx
        .call_tool_json("forgeplan_get", json!({"id": evidence_key}))
        .await
        .assert_ok()
        .clone();
    assert_eq!(updated["canonical_key"], evidence_key);
    assert_eq!(
        updated["status"], "active",
        "complete evidence is activated"
    );
}

/// Issue #288 — without the flag, a complete evidence source remains draft.
#[tokio::test]
async fn t33_forgeplan_link_without_auto_activate_flag_keeps_draft() {
    let fx = McpFixture::new().await;
    fx.call_tool_json("forgeplan_new", json!({"kind": "prd", "title": "P"}))
        .await
        .assert_ok();
    let evidence = fx
        .call_tool_json("forgeplan_new", json!({"kind": "evidence", "title": "E"}))
        .await
        .assert_ok()
        .clone();
    let evidence_key = evidence["canonical_key"]
        .as_str()
        .expect("evidence canonical key");
    fx.call_tool_json(
        "forgeplan_update",
        json!({
            "id": "EVID-001",
            "body": "## Structured Fields\n\nverdict: supports\ncongruence_level: 3\nevidence_type: test\n",
        }),
    )
    .await
    .assert_ok();

    let resp = fx
        .call_tool_json(
            "forgeplan_link",
            json!({"source": "EVID-001", "target": "PRD-001", "relation": "informs"}),
        )
        .await
        .assert_ok()
        .clone();
    assert!(resp["auto_activated"].is_null());
    let current = fx
        .call_tool_json("forgeplan_get", json!({"id": evidence_key}))
        .await
        .assert_ok()
        .clone();
    assert_eq!(
        current["status"], "draft",
        "flag omission keeps evidence draft"
    );
}

/// A terminal-to-draft update with a title must fail before either field or
/// the canonical Markdown body changes.
#[tokio::test]
async fn update_refuses_terminal_to_draft_with_title_without_writing() {
    let fx = McpFixture::new_with_seed(|store, seed_guard| async move {
        let body = "---\n\
id: NOTE-901\n\
slug: note-terminal-update\n\
title: \"Terminal source title\"\n\
kind: note\n\
status: draft\n\
---\n\
\n\
## Deprecation\n\
\n\
Reason: terminal source reason\n\
\n\
Existing body marker.\n";
        store
            .create_artifact_for_test(
                &seed_guard,
                &NewArtifact {
                    canonical_key: "note-terminal-update".into(),
                    id: "NOTE-901".into(),
                    kind: "note".into(),
                    status: "draft".into(),
                    title: "Terminal source title".into(),
                    body: body.into(),
                    depth: "tactical".into(),
                    author: None,
                    parent_epic: None,
                    valid_until: None,
                    tags: Vec::new(),
                },
            )
            .await
            .expect("seed note");
    })
    .await;

    let note_dir = fx.workspace_path.join("notes");
    let path = std::fs::read_dir(&note_dir)
        .expect("read note directory")
        .flatten()
        .map(|entry| entry.path())
        .find(|path| {
            path.extension().and_then(|extension| extension.to_str()) == Some("md")
                && std::fs::read_to_string(path).is_ok_and(|body| body.contains("id: NOTE-901"))
        })
        .expect("find seeded canonical note");
    let indexed_body = std::fs::read_to_string(&path).expect("read seeded canonical note");
    assert!(indexed_body.contains("status: draft"));
    std::fs::write(
        &path,
        indexed_body.replacen("status: draft", "status: deprecated", 1),
    )
    .expect("change canonical status without updating the derived row");
    let canonical = std::fs::read_to_string(&path).expect("read canonical note");
    assert!(canonical.contains("status: deprecated"));
    assert!(canonical.contains("Terminal source title"));
    assert!(canonical.contains("terminal source reason"));

    let before = std::fs::read(&path).expect("read canonical note");

    let refusal = fx
        .call_tool_json(
            "forgeplan_update",
            json!({
                "id": "NOTE-901",
                "status": "draft",
                "title": "Must not be written",
            }),
        )
        .await;
    assert!(
        refusal.is_error,
        "terminal-to-draft update must fail: {refusal:?}"
    );
    assert!(
        refusal.raw_text.contains("deprecated → draft"),
        "refusal must identify the invalid transition: {}",
        refusal.raw_text
    );
    assert_eq!(
        std::fs::read(&path).expect("read canonical note after refusal"),
        before,
        "a refused update must leave the canonical Markdown byte-identical"
    );
}

/// Issue #289 — `forgeplan_anomalies` returns a structured report on an
/// empty workspace and the wire shape matches the `AnomalyReport`
/// contract.
#[tokio::test]
async fn t34_forgeplan_anomalies_empty_workspace_shape() {
    let fx = McpFixture::new().await;

    let env = fx.call_tool_json("forgeplan_anomalies", json!({})).await;
    let resp = env.assert_ok();

    // The MCP wrapper merges `_next_action` into the payload; the
    // underlying AnomalyReport carries `anomalies`, `total`, `by_severity`,
    // `by_tier`. Pin every field's presence.
    assert!(resp.get("anomalies").is_some(), "anomalies field missing");
    assert!(resp.get("total").is_some(), "total field missing");
    assert!(
        resp.get("by_severity").is_some(),
        "by_severity field missing"
    );
    assert!(resp.get("by_tier").is_some(), "by_tier field missing");
    assert!(
        resp.get("_next_action").is_some(),
        "_next_action hint chain missing"
    );

    // Empty workspace → zero anomalies.
    assert_eq!(
        resp["total"].as_u64(),
        Some(0),
        "empty workspace must report total=0: got {}",
        resp["total"]
    );
}

/// Issue #289 — invalid `kind` filter returns a clean error with a
/// guidance hint listing valid values, not a panic.
#[tokio::test]
async fn t35_forgeplan_anomalies_invalid_kind_filter_errors_cleanly() {
    let fx = McpFixture::new().await;

    let env = fx
        .call_tool_json("forgeplan_anomalies", json!({"kind": "not_a_real_kind"}))
        .await;
    assert!(
        env.is_error,
        "unknown anomaly kind must surface an error, not silent empty result"
    );
    let body = &env.raw_text;
    assert!(
        body.contains("stuck_draft") || body.contains("orphan_link"),
        "error hint must enumerate valid kinds for the agent to retry: {body}"
    );
}

// ─────────────────────────────────────────────────────────────────────
// Issue #287 Phase D — Hypothesis state machine + interview packet stubs.
// W3 brief pinned three integration contracts:
//
// 1. `forgeplan_hypothesis_promote` walks a fresh HYP- artifact one step
//    forward (`inferred → strong-inferred`), mutates frontmatter,
//    appends an audit line to `## Lifecycle State`, and returns a
//    cascade list (empty for a fresh artifact with no incoming relations).
// 2. `forgeplan_interview_packet_draft` returns `not_implemented` (stub).
// 3. `forgeplan_interview_packet_ingest` returns `not_implemented` (stub).
// ─────────────────────────────────────────────────────────────────────

/// Build a HYP-* fixture body with `hypothesis_state: inferred`. The
/// Phase A template sets the same state on create, but W2's MCP
/// `forgeplan_new` extension (which would teach the existing
/// `ArtifactKindArg` enum to accept `hypothesis`) is out of W3's scope.
/// Seeding directly via `create_artifact_for_test` lets W3's integration
/// test run independently of W2.
fn hypothesis_body_with_state(id: &str, slug: &str, title: &str, state: &str) -> String {
    format!(
        "---\n\
id: {id}\n\
slug: {slug}\n\
title: \"{title}\"\n\
kind: hypothesis\n\
tier: intent\n\
hypothesis_state: {state}\n\
status: draft\n\
---\n\
\n\
# {id}: {title}\n\
\n\
## Hypothesis\n\
A specific, falsifiable claim about how the system works.\n\
\n\
## Lifecycle State\n\
**Current**: `{state}`\n\
\n\
## Evidence For\n\
- (none yet)\n\
\n\
## Evidence Against\n\
- (none yet)\n\
\n\
## How To Verify\n\
Cross-check with an audit pull, against two independent sources.\n\
\n\
## Source\n\
Extraction pass over the auth module observed the cap on session length.\n"
    )
}

/// T36 — happy path: a fresh HYP- artifact promotes from `inferred`
/// (template default) to `strong-inferred`. Both the frontmatter field
/// and the body's `## Lifecycle State` section must reflect the change
/// after a follow-up `forgeplan_get` round-trip.
#[tokio::test]
async fn t36_forgeplan_hypothesis_promote_walks_one_step_forward() {
    // Seed: hand-craft a HYP-001 with `hypothesis_state: inferred` via the
    // test-helpers path. We bypass `forgeplan_new` here because the MCP
    // `ArtifactKindArg` enum hasn't yet been taught to accept `hypothesis`
    // (that's W2's territory in this Phase D sprint). Seeding directly
    // keeps W3 testable independent of W2's merge order.
    let fx = McpFixture::new_with_seed(|store, seed_guard| async move {
        let body = hypothesis_body_with_state(
            "HYP-001",
            "hyp-auth-tokens-expire-after-24h",
            "Auth tokens expire after 24h",
            "inferred",
        );
        store
            .create_artifact_for_test(
                &seed_guard,
                &NewArtifact {
                    canonical_key: "hyp-auth-tokens-expire-after-24h".into(),
                    id: "HYP-001".into(),
                    kind: "hypothesis".into(),
                    status: "draft".into(),
                    title: "Auth tokens expire after 24h".into(),
                    body,
                    depth: "standard".into(),
                    author: None,
                    parent_epic: None,
                    valid_until: None,
                    tags: Vec::new(),
                },
            )
            .await
            .expect("seed hypothesis artifact");
    })
    .await;

    let hyp_id = "HYP-001".to_string();

    // Promote: inferred → strong-inferred.
    let env = fx
        .call_tool_json(
            "forgeplan_hypothesis_promote",
            json!({
                "hypothesis_id": hyp_id,
                "new_state": "strong-inferred",
                "evidence_refs": ["EVID-001", "EVID-002"],
                "rationale": "two independent audit pulls confirm the cap",
            }),
        )
        .await;
    let resp = env.assert_ok();

    // Wire-shape contract.
    assert_eq!(resp["id"], hyp_id);
    assert_eq!(resp["old_state"], "inferred");
    assert_eq!(resp["new_state"], "strong-inferred");
    assert_eq!(
        resp["rationale"], "two independent audit pulls confirm the cap",
        "rationale echoed verbatim"
    );
    let evid = resp["evidence_refs"]
        .as_array()
        .expect("evidence_refs array");
    assert_eq!(evid.len(), 2);
    assert_eq!(evid[0], "EVID-001");
    assert_eq!(evid[1], "EVID-002");
    let cascade = resp["cascade"].as_array().expect("cascade array");
    assert!(
        cascade.is_empty(),
        "fresh hypothesis has no incoming relations: {cascade:?}"
    );
    let next = resp["_next_action"].as_str().expect("_next_action present");
    assert!(
        next.contains("forgeplan_score"),
        "next action chains to re-score downstream: {next}"
    );

    // File-first projection contract: re-read the artifact via the MCP
    // surface and assert BOTH the frontmatter field AND the body audit
    // line were persisted.
    let get_env = fx
        .call_tool_json("forgeplan_get", json!({"id": hyp_id}))
        .await;
    let get_resp = get_env.assert_ok();
    let body = get_resp["body"].as_str().expect("body present");
    assert!(
        body.contains("hypothesis_state: strong-inferred"),
        "frontmatter must reflect new state: {body}"
    );
    assert!(
        body.contains("inferred → strong-inferred"),
        "lifecycle audit line must include transition arrow: {body}"
    );
    assert!(
        body.contains("two independent audit pulls confirm the cap"),
        "rationale must land verbatim in the audit line: {body}"
    );
    assert!(
        body.contains("EVID-001") && body.contains("EVID-002"),
        "evidence refs must land in audit line: {body}"
    );

    // Sanity: same `forgeplan_hypothesis_promote` rejects an illegal
    // forward skip from strong-inferred → parked-then-verified path.
    // Pin one rejection here to keep the integration suite tight (the
    // full transition matrix is covered in `hypothesis::tests`).
    let illegal = fx
        .call_tool_json(
            "forgeplan_hypothesis_promote",
            json!({
                "hypothesis_id": hyp_id,
                "new_state": "inferred",
                "evidence_refs": [],
                "rationale": "trying to downgrade",
            }),
        )
        .await;
    assert!(
        illegal.is_error,
        "strong-inferred → inferred must reject (reverse-forward forbidden): {:?}",
        illegal.raw_text
    );
    assert!(
        illegal.raw_text.contains("illegal hypothesis transition")
            && illegal.raw_text.contains("Allowed next states"),
        "rejection text must list allowed-next states: {}",
        illegal.raw_text
    );
}

/// T37 — interview-packet draft stub. The plugin from marketplace issue
/// #79 will replace this with real packet authoring; until then the stub
/// returns a structured `not_implemented` envelope that agents can detect.
#[tokio::test]
async fn t37_forgeplan_interview_packet_draft_returns_not_implemented_stub() {
    let fx = McpFixture::new().await;

    let env = fx
        .call_tool_json(
            "forgeplan_interview_packet_draft",
            json!({
                "domain": "auth",
                "seed_ids": ["HYP-001"],
            }),
        )
        .await;
    let resp = env.assert_ok();

    assert_eq!(
        resp["status"], "not_implemented",
        "stub MUST surface not_implemented status verbatim: {resp}"
    );
    assert_eq!(
        resp["marketplace_issue"], 79,
        "stub MUST point at the marketplace issue tracking the real impl: {resp}"
    );
    let next = resp["_next_action"].as_str().expect("_next_action present");
    assert!(
        next.contains("forgeplan-brownfield-pack") || next.contains("#79"),
        "stub's _next_action must point at install path: {next}"
    );
}

/// T38 — interview-packet ingest stub. Same contract as T37.
#[tokio::test]
async fn t38_forgeplan_interview_packet_ingest_returns_not_implemented_stub() {
    let fx = McpFixture::new().await;

    let env = fx
        .call_tool_json(
            "forgeplan_interview_packet_ingest",
            json!({
                "transcript_path": "interviews/session-01.md",
            }),
        )
        .await;
    let resp = env.assert_ok();

    assert_eq!(resp["status"], "not_implemented");
    assert_eq!(resp["marketplace_issue"], 79);
    let msg = resp["message"]
        .as_str()
        .expect("stub message string present");
    assert!(
        msg.contains("forgeplan-brownfield-pack"),
        "stub message must name the plugin so agents know how to recover: {msg}"
    );
}

/// T39 — Issue #287 Phase F (W4): the `forgeplan_graph` MCP tool surfaces
/// brownfield-aware rendering when the workspace contains brownfield
/// artifacts. We seed:
///
///   * 1 PRD + 1 RFC linked via `informs` (pipeline edge).
///   * 1 UC + 1 INV + 1 SCEN + 1 HYP + 1 DM as brownfield artifacts.
///   * Edges: INV → SCEN (`covers`), HYP → UC (`triangulates`),
///     GLOS → UC (`references`).
///   * The HYP frontmatter carries `hypothesis_state: verified` so the
///     verified palette class fires.
///   * DM body's `## Composition` lists UC + INV + SCEN + HYP so the
///     subgraph block fires.
///
/// Then we issue two calls:
///   * `forgeplan_graph {}` — legacy default. Both pipeline + brownfield
///     edges in the mermaid; verified-style class on HYP; subgraph for DM.
///   * `forgeplan_graph {brownfield_only: true}` — pipeline edge filtered
///     out; brownfield edges + subgraph preserved.
#[tokio::test]
async fn t39_forgeplan_graph_brownfield_rendering_smoke() {
    let fx = McpFixture::new_with_seed(|store, seed_guard| async move {
        // Brownfield seeds with explicit body shapes so the MCP-side
        // parsing exercises both happy paths (HYP frontmatter, DM
        // composition section).
        let hyp_body = "---\n\
id: HYP-001\n\
slug: hyp-verified-claim\n\
title: \"verified claim\"\n\
kind: hypothesis\n\
tier: intent\n\
hypothesis_state: verified\n\
status: draft\n\
---\n\
\n\
# HYP-001: verified claim\n\
\n\
## Hypothesis\nVerified.\n\
\n\
## Lifecycle State\n**Current**: `verified`\n";
        let dm_body = "---\n\
id: DM-001\n\
slug: dm-auth\n\
title: \"auth domain\"\n\
kind: domain_model\n\
tier: factum\n\
status: draft\n\
---\n\
\n\
# DM-001: auth domain\n\
\n\
## Domain\n\
auth bounded context.\n\
\n\
## Composition\n\
- UC-001 — sign in capability\n\
- INV-001 — session ttl rule\n\
- SCEN-001 — happy login\n\
- HYP-001 — auth claim\n\
\n\
## Source\nDiscover Agent.\n";
        let uc_body = "---\nid: UC-001\nslug: uc-sign-in\ntitle: \"sign in\"\nkind: use_case\ntier: factum\nstatus: draft\n---\n\n# UC-001: sign in\n";
        let inv_body = "---\nid: INV-001\nslug: inv-session-ttl\ntitle: \"session ttl\"\nkind: invariant\ntier: factum\nstatus: draft\n---\n\n# INV-001: session ttl\n";
        let scen_body = "---\nid: SCEN-001\nslug: scen-happy-login\ntitle: \"happy login\"\nkind: scenario\ntier: factum\nstatus: draft\n---\n\n# SCEN-001: happy login\n";
        let glos_body = "---\nid: GLOS-001\nslug: glos-session\ntitle: \"session\"\nkind: glossary\ntier: factum\nstatus: draft\n---\n\n# GLOS-001: session\n";

        // Pipeline seeds: PRD + RFC with an `informs` relation. The
        // relation is established via `store.add_relation` after both
        // sides land in storage.
        let prd_body = "---\nid: PRD-001\nslug: prd-auth\ntitle: \"auth prd\"\nkind: prd\nstatus: draft\n---\n\n# PRD-001: auth prd\n";
        let rfc_body = "---\nid: RFC-001\nslug: rfc-auth\ntitle: \"auth rfc\"\nkind: rfc\nstatus: draft\n---\n\n# RFC-001: auth rfc\n";

        let mut canonical_keys = std::collections::HashMap::new();
        for (id, kind, title, body) in [
            ("UC-001", "use_case", "sign in", uc_body),
            ("INV-001", "invariant", "session ttl", inv_body),
            ("SCEN-001", "scenario", "happy login", scen_body),
            ("HYP-001", "hypothesis", "verified claim", hyp_body),
            ("GLOS-001", "glossary", "session", glos_body),
            ("DM-001", "domain_model", "auth domain", dm_body),
            ("PRD-001", "prd", "auth prd", prd_body),
            ("RFC-001", "rfc", "auth rfc", rfc_body),
        ] {
            let (frontmatter, _) =
                forgeplan_core::artifact::frontmatter::parse_frontmatter(body).unwrap();
            let canonical_key = forgeplan_core::artifact::frontmatter::slug_from_frontmatter(&frontmatter)
                .expect("seed declares its canonical slug")
                .to_owned();
            canonical_keys.insert(id, canonical_key.clone());
            store
                .create_artifact_for_test(&seed_guard, &NewArtifact {
                    canonical_key,
                    id: id.into(),
                    kind: kind.into(),
                    status: "draft".into(),
                    title: title.into(),
                    body: body.into(),
                    depth: "standard".into(),
                    author: None,
                    parent_epic: None,
                    valid_until: None,
                    tags: Vec::new(),
                })
                .await
                .unwrap_or_else(|e| panic!("seed {id} ({kind}): {e}"));
        }

        // Link relations into Lance. The graph builder uses
        // `get_all_relations`, so explicit links must land via the
        // store side rather than be encoded in body frontmatter alone.
        for (from, to, relation) in [
            ("INV-001", "SCEN-001", "covers"),
            ("HYP-001", "UC-001", "triangulates"),
            ("GLOS-001", "UC-001", "references"),
            ("PRD-001", "RFC-001", "informs"),
        ] {
            store
                .add_relation_for_test(
                    &seed_guard,
                    &canonical_keys[from],
                    &canonical_keys[to],
                    relation,
                )
                .await
                .unwrap_or_else(|e| panic!("link {from} -> {to} ({relation}): {e}"));
        }
    })
    .await;

    // Call 1: default (no brownfield filter). Pipeline + brownfield
    // edges all present, with HYP-001 in the verified palette and a
    // DM-001 subgraph block.
    let env = fx.call_tool_json("forgeplan_graph", json!({})).await;
    let resp = env.assert_ok();
    let mermaid = resp["mermaid"].as_str().expect("mermaid string");
    let node_id = |label: &str| {
        mermaid
            .lines()
            .find_map(|line| {
                let (node, rendered_label) = line.split_once("[\"")?;
                rendered_label
                    .starts_with(label)
                    .then(|| node.trim().to_string())
            })
            .unwrap_or_else(|| panic!("graph node label {label:?} missing: {mermaid}"))
    };
    let prd = node_id("PRD-001 · auth prd");
    let rfc = node_id("RFC-001 · auth rfc");
    let inv = node_id("INV-001 · session ttl");
    let scen = node_id("SCEN-001 · happy login");
    let hyp = node_id("HYP-001 · verified claim");
    let uc = node_id("UC-001 · sign in");
    let glos = node_id("GLOS-001 · session");

    assert!(mermaid.contains(&format!("{prd} -->|informs| {rfc}")));
    assert!(mermaid.contains(&format!("{inv} -->|covers| {scen}")));
    assert!(mermaid.contains(&format!("{hyp} -->|triangulates| {uc}")));
    assert!(mermaid.contains(&format!("{glos} -.->|references| {uc}")));
    assert!(mermaid.contains(&format!("class {hyp} hypothesisVerifiedStyle")));
    // Both pipeline classDefs land.
    assert!(mermaid.contains("classDef prdStyle"));
    assert!(mermaid.contains("classDef rfcStyle"));
    assert!(mermaid.contains("subgraph "));

    // Call 2: brownfield_only=true. Pipeline edges drop; brownfield
    // edges + subgraph survive.
    let env_bf = fx
        .call_tool_json("forgeplan_graph", json!({"brownfield_only": true}))
        .await;
    let resp_bf = env_bf.assert_ok();
    let mermaid_bf = resp_bf["mermaid"].as_str().expect("mermaid string (bf)");

    assert!(!mermaid_bf.contains("auth prd"));
    assert!(!mermaid_bf.contains("auth rfc"));
    assert!(mermaid_bf.contains("|covers|"));
    assert!(mermaid_bf.contains("|triangulates|"));
    assert!(mermaid_bf.contains("auth domain"));
    assert!(mermaid_bf.contains("subgraph "));
}

/// T40 — Audit-r4 TEST-G1 closure: wire-shape coverage for the 4
/// read-only brownfield inspectors. Previously they had only pure-Rust
/// unit tests on inner functions; regression in `hinted_result` or
/// `serde(rename)` would have passed the unit-test gate.
///
/// This pins:
///   * empty workspace returns the expected envelope (not a 500),
///   * `_next_action` is present and is a non-empty string,
///   * the `_next_action` carries a PRD-071 marker prefix (`Done.`|`Next:`|`Fix:`),
///   * `forgeplan_coverage_business` with a non-existent DM id returns
///     a structured error (not a panic / not a silent success).
#[tokio::test]
async fn t40_brownfield_inspectors_wire_shape_on_empty_workspace() {
    let fx = McpFixture::new().await;

    for tool in [
        "forgeplan_hypothesis_status",
        "forgeplan_contradictions",
        "forgeplan_orphans",
    ] {
        let env = fx.call_tool_json(tool, json!({})).await;
        let resp = env.assert_ok();
        let next = resp["_next_action"]
            .as_str()
            .unwrap_or_else(|| panic!("{tool} must return string `_next_action`"));
        assert!(
            next.starts_with("Done.") || next.starts_with("Next:") || next.starts_with("Fix:"),
            "{tool} _next_action must carry a PRD-071 hint marker, got: {next}"
        );
    }

    // forgeplan_coverage_business with a non-existent DM id — must
    // surface an artifact-not-found-style error envelope.
    let env = fx
        .call_tool_json(
            "forgeplan_coverage_business",
            json!({"domain_model_id": "DM-NONEXISTENT-9999"}),
        )
        .await;
    assert!(
        env.is_error,
        "coverage_business with missing DM id must surface an error envelope"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn brownfield_reports_use_resolved_captured_edges_and_display_labels() {
    use forgeplan_core::constellation::capture::CaptureLimits;
    use forgeplan_core::constellation::facade::maintain_index;

    let tmp = tempfile::TempDir::new().unwrap();
    let ws = forgeplan_core::workspace::init_workspace(tmp.path(), "brownfield").unwrap();
    for (dir, name, text) in [
        (
            "domain_models",
            "dm.md",
            "---\nid: DM-001\nkind: domain_model\ntitle: Domain\nslug: dm-domain\n---\n\n## Composition\n- UC-001\n- INV-001\n- SCEN-001\n",
        ),
        (
            "use_cases",
            "legacy.md",
            "---\nid: UC-001\nkind: use_case\ntitle: Legacy\n---\n\nLegacy.\n",
        ),
        (
            "use_cases",
            "slug.md",
            "---\nid: UC-001\nkind: use_case\ntitle: Slug\nslug: uc-slug\n---\n\nSlug.\n",
        ),
        (
            "invariants",
            "inv.md",
            "---\nid: INV-001\nkind: invariant\ntitle: Total\nslug: inv-total\n---\n\nTotal.\n",
        ),
        (
            "scenarios",
            "scenario.md",
            "---\nid: SCEN-001\nkind: scenario\ntitle: Example\nslug: scen-example\nlinks:\n  - target: UC-001\n    relation: demonstrates\n  - target: inv-total\n    relation: contradicts\n---\n\nExample.\n",
        ),
    ] {
        std::fs::create_dir_all(ws.join(dir)).unwrap();
        std::fs::write(ws.join(dir).join(name), text).unwrap();
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    let capability = opened_maintenance_capability(&ws, deadline);
    maintain_index(&capability, CaptureLimits::default(), deadline)
        .await
        .unwrap();
    let fx = McpFixture::new_rooted(tmp.path().to_path_buf()).await;
    let coverage = fx
        .call_tool_json(
            "forgeplan_coverage_business",
            json!({"domain_model_id": "dm-domain"}),
        )
        .await;
    assert_eq!(coverage.assert_ok()["scenarios"]["coverage_rate"], 0.0);
    let orphans = fx.call_tool_json("forgeplan_orphans", json!({})).await;
    assert_eq!(
        orphans.assert_ok()["uncovered_use_cases"],
        json!(["UC-001", "UC-001"])
    );
    assert_eq!(
        orphans.assert_ok()["unverified_invariants"],
        json!(["INV-001"])
    );
    let anomalies = fx.call_tool_json("forgeplan_anomalies", json!({})).await;
    let items = anomalies.assert_ok()["anomalies"].as_array().unwrap();
    let slug = items
        .iter()
        .find(|a| {
            a["kind"] == "uncovered_use_case" && a["suggested_resolution"]["target"] == "uc-slug"
        })
        .unwrap();
    assert_eq!(slug["evidence"]["id"], "UC-001");
    assert_eq!(slug["evidence"]["title"], "Slug");
    let inv = items
        .iter()
        .find(|a| a["kind"] == "unverified_invariant")
        .unwrap();
    assert_eq!(inv["evidence"]["id"], "INV-001");
    assert_eq!(inv["suggested_resolution"]["target"], "inv-total");

    std::fs::write(ws.join("use_cases/slug.md"), "---\nid: UC-001\nkind: use_case\ntitle: Slug\nslug: uc-slug\nlinks:\n  - target: scen-example\n    relation: demonstrates\n---\n\nSlug.\n").unwrap();
    std::fs::write(ws.join("invariants/inv.md"), "---\nid: INV-001\nkind: invariant\ntitle: Total\nslug: inv-total\nlinks:\n  - target: scen-example\n    relation: covers\n---\n\nTotal.\n").unwrap();
    let covered = fx
        .call_tool_json(
            "forgeplan_coverage_business",
            json!({"domain_model_id": "dm-domain"}),
        )
        .await;
    assert_eq!(covered.assert_ok()["scenarios"]["coverage_rate"], 0.5);
    let covered_orphans = fx.call_tool_json("forgeplan_orphans", json!({})).await;
    assert_eq!(
        covered_orphans.assert_ok()["uncovered_use_cases"],
        json!(["UC-001"])
    );
    assert_eq!(
        covered_orphans.assert_ok()["unverified_invariants"],
        json!([])
    );
    let covered_anomalies = fx.call_tool_json("forgeplan_anomalies", json!({})).await;
    let covered_items = covered_anomalies.assert_ok()["anomalies"]
        .as_array()
        .unwrap();
    assert!(
        !covered_items.iter().any(|item| {
            item["kind"] == "uncovered_use_case"
                && item["affected"]
                    .as_array()
                    .is_some_and(|affected| affected.iter().any(|key| key == "uc-slug"))
        }),
        "the canonically linked use case must not remain anomalous: {covered_items:?}"
    );
    assert!(
        !covered_items.iter().any(|item| {
            item["kind"] == "unverified_invariant"
                && item["affected"]
                    .as_array()
                    .is_some_and(|affected| affected.iter().any(|key| key == "inv-total"))
        }),
        "the canonically linked invariant must not remain anomalous: {covered_items:?}"
    );
    assert!(
        covered_items.iter().any(|item| {
            item["kind"] == "uncovered_use_case"
                && item["affected"]
                    .as_array()
                    .is_some_and(|affected| affected.iter().any(|key| key == "UC-001"))
        }),
        "the genuinely unlinked duplicate-display sibling must remain anomalous: {covered_items:?}"
    );
    std::fs::write(ws.join("use_cases/slug.md"), "---\nid: UC-001\nkind: use_case\ntitle: Slug\nslug: uc-slug\nlinks:\n  - target: scen-example\n    relation: contradicts\n---\n\nSlug.\n").unwrap();
    let no_positive_edge = fx
        .call_tool_json(
            "forgeplan_coverage_business",
            json!({"domain_model_id": "dm-domain"}),
        )
        .await;
    assert_eq!(
        no_positive_edge.assert_ok()["scenarios"]["coverage_rate"],
        0.0
    );
    let covered_score = covered.assert_ok()["extract_score"].as_f64().unwrap();
    let no_positive_edge_score = no_positive_edge.assert_ok()["extract_score"]
        .as_f64()
        .unwrap();
    assert!(
        (covered_score - no_positive_edge_score - 0.10).abs() < f64::EPSILON,
        "the MCP weighted score must reflect the 0.5-to-0.0 scenario coverage delta: {covered_score} vs {no_positive_edge_score}"
    );
}

#[tokio::test]
async fn legacy_v5_forward_edge_is_resolved_for_mcp_brownfield_reports() {
    let fx = McpFixture::new_with_seed(|store, guard| async move {
        let scenario = NewArtifact {
            canonical_key: "scen-example".into(), id: "SCEN-001".into(),
            kind: "scenario".into(), status: "draft".into(), title: "Example".into(),
            body: "---\nid: SCEN-001\nkind: scenario\ntitle: Example\nslug: scen-example\n---\n\nExample.\n".into(),
            ..Default::default()
        };
        store.create_artifact_for_test(&guard, &scenario).await.unwrap();
        store.add_relation_for_test(&guard, "scen-example", "UC-001", "demonstrates").await.unwrap();
        let uc = NewArtifact {
            canonical_key: "uc-checkout".into(), id: "UC-001".into(),
            kind: "use_case".into(), status: "draft".into(), title: "Checkout".into(),
            body: "---\nid: UC-001\nkind: use_case\ntitle: Checkout\nslug: uc-checkout\n---\n\nCheckout.\n".into(),
            ..Default::default()
        };
        let dm = NewArtifact {
            canonical_key: "dm-domain".into(), id: "DM-001".into(),
            kind: "domain_model".into(), status: "draft".into(), title: "Domain".into(),
            body: "---\nid: DM-001\nkind: domain_model\ntitle: Domain\nslug: dm-domain\n---\n\n## Composition\n- UC-001\n- SCEN-001\n".into(),
            ..Default::default()
        };
        store.create_artifact_for_test(&guard, &uc).await.unwrap();
        store.create_artifact_for_test(&guard, &dm).await.unwrap();
    }).await;
    let coverage = fx
        .call_tool_json(
            "forgeplan_coverage_business",
            json!({"domain_model_id": "dm-domain"}),
        )
        .await;
    assert_eq!(coverage.assert_ok()["scenarios"]["coverage_rate"], 1.0);
    let orphans = fx.call_tool_json("forgeplan_orphans", json!({})).await;
    assert_eq!(orphans.assert_ok()["uncovered_use_cases"], json!([]));
    let anomalies = fx.call_tool_json("forgeplan_anomalies", json!({})).await;
    assert!(
        !anomalies.assert_ok()["anomalies"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["kind"] == "uncovered_use_case")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn real_stdio_coverage_distinguishes_duplicate_domain_model_aliases() {
    use forgeplan_core::constellation::capture::CaptureLimits;
    use forgeplan_core::constellation::facade::maintain_index;
    use rmcp::ServiceExt;
    use rmcp::model::{CallToolRequestParams, ContentBlock};
    use std::time::Duration;

    let tmp = tempfile::TempDir::new().unwrap();
    let ws = forgeplan_core::workspace::init_workspace(tmp.path(), "duplicate-dm").unwrap();
    for (dir, file, contents) in [
        (
            "domain_models",
            "dm.md",
            "---\nid: DM-001\nkind: domain_model\nstatus: draft\ntitle: Domain\nslug: dm-domain\n---\n\n## Composition\n- UC-001\n- INV-001\n- SCEN-001\n",
        ),
        (
            "domain_models",
            "other.md",
            "---\nid: DM-001\nkind: domain_model\nstatus: draft\ntitle: Other\nslug: dm-other\n---\n\n## Composition\n- UC-001\n- UC-002\n- SCEN-001\n",
        ),
        (
            "use_cases",
            "legacy.md",
            "---\nid: UC-001\nkind: use_case\nstatus: draft\ntitle: Legacy\n---\n\nLegacy.\n",
        ),
        (
            "use_cases",
            "slug.md",
            "---\nid: UC-001\nkind: use_case\nstatus: draft\ntitle: Slug\nslug: uc-slug\nlinks:\n  - target: scen-example\n    relation: demonstrates\n---\n\nSlug.\n",
        ),
        (
            "invariants",
            "inv.md",
            "---\nid: INV-001\nkind: invariant\nstatus: draft\ntitle: Total\nslug: inv-total\nlinks:\n  - target: scen-example\n    relation: covers\n---\n\nTotal.\n",
        ),
        (
            "scenarios",
            "scenario.md",
            "---\nid: SCEN-001\nkind: scenario\nstatus: draft\ntitle: Example\nslug: scen-example\n---\n\nExample.\n",
        ),
    ] {
        std::fs::create_dir_all(ws.join(dir)).unwrap();
        std::fs::write(ws.join(dir).join(file), contents).unwrap();
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    let capability = opened_maintenance_capability(&ws, deadline);
    maintain_index(&capability, CaptureLimits::default(), deadline)
        .await
        .unwrap();
    let home = tempfile::TempDir::new().unwrap();
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_forgeplan-mcp"))
        .current_dir(tmp.path())
        .env_remove("FORGEPLAN_WORKSPACE")
        .env("HOME", home.path())
        .env("HF_HUB_OFFLINE", "1")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let stdin = child.stdin.take().unwrap();
    let mut worker = tokio::spawn(async move {
        let client = tokio::time::timeout(Duration::from_secs(10), ().serve((stdout, stdin)))
            .await
            .expect("MCP initialize timed out")
            .expect("MCP initialize failed");
        for (key, expected_ucs, expected_invariants) in [("dm-domain", 1, 1), ("dm-other", 2, 0)] {
            let request = CallToolRequestParams::new("forgeplan_coverage_business")
                .with_arguments(common::value_to_object(json!({"domain_model_id": key})));
            let result =
                tokio::time::timeout(Duration::from_secs(10), client.peer().call_tool(request))
                    .await
                    .expect("coverage RPC timed out")
                    .expect("coverage RPC failed");
            assert_ne!(result.is_error, Some(true));
            let ContentBlock::Text(text) = &result.content[0] else {
                panic!("expected JSON text")
            };
            let body: serde_json::Value = serde_json::from_str(&text.text).unwrap();
            assert_eq!(body["scenarios"]["coverage_rate"], 0.5);
            assert_eq!(body["use_cases"]["expected"], expected_ucs);
            assert_eq!(body["invariants"]["expected"], expected_invariants);
        }
        let request = CallToolRequestParams::new("forgeplan_coverage_business").with_arguments(
            common::value_to_object(json!({"domain_model_id": "DM-001"})),
        );
        let result =
            tokio::time::timeout(Duration::from_secs(10), client.peer().call_tool(request))
                .await
                .expect("ambiguity RPC timed out")
                .expect("ambiguity RPC failed");
        assert_eq!(result.is_error, Some(true));
        let ContentBlock::Text(text) = &result.content[0] else {
            panic!("expected typed JSON")
        };
        let body: serde_json::Value = serde_json::from_str(&text.text).unwrap();
        assert_eq!(body["code"], "ambiguous");
        assert_eq!(body["input"], "DM-001");
        let candidates = body["candidates"].as_array().unwrap();
        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates[0]["canonical_key"], "dm-domain");
        assert_eq!(candidates[0]["relative_path"], "domain_models/dm.md");
        assert_eq!(candidates[1]["canonical_key"], "dm-other");
        assert_eq!(candidates[1]["relative_path"], "domain_models/other.md");
        for (selector, expected) in [("DM-999", "not found"), ("inv-total", "kind=invariant")] {
            let request = CallToolRequestParams::new("forgeplan_coverage_business").with_arguments(
                common::value_to_object(json!({"domain_model_id": selector})),
            );
            let result =
                tokio::time::timeout(Duration::from_secs(10), client.peer().call_tool(request))
                    .await
                    .expect("negative RPC timed out")
                    .expect("negative RPC failed");
            assert_eq!(result.is_error, Some(true));
            let ContentBlock::Text(text) = &result.content[0] else {
                panic!("expected error text")
            };
            assert!(text.text.contains(expected), "{}", text.text);
        }
        tokio::time::timeout(Duration::from_secs(10), client.cancel())
            .await
            .expect("MCP cancellation timed out")
            .expect("MCP cancellation failed");
    });
    let result = tokio::time::timeout(Duration::from_secs(75), &mut worker).await;
    let aborted = if result.is_err() {
        worker.abort();
        Some(tokio::time::timeout(Duration::from_secs(5), &mut worker).await)
    } else {
        None
    };
    let shutdown = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
    let timed_out = shutdown.is_err();
    let status = if timed_out {
        tokio::time::timeout(Duration::from_secs(5), child.kill())
            .await
            .expect("child kill timed out")
            .expect("child kill failed");
        tokio::time::timeout(Duration::from_secs(5), child.wait())
            .await
            .expect("child reap timed out")
            .expect("child reap failed");
        None
    } else {
        Some(shutdown.unwrap().expect("child wait failed"))
    };
    if let Some(aborted) = aborted {
        assert!(
            aborted.expect("worker abort timed out").is_err(),
            "timed-out worker unexpectedly completed"
        );
    }
    assert!(!timed_out, "MCP child did not exit after client shutdown");
    result
        .expect("MCP worker timed out")
        .expect("MCP worker failed");
    assert!(
        status.expect("child was not reaped normally").success(),
        "MCP child exited unsuccessfully"
    );
    fn collect_logs(path: &std::path::Path, entries: &mut Vec<serde_json::Value>) {
        for item in std::fs::read_dir(path).unwrap() {
            let item = item.unwrap();
            if item.file_type().unwrap().is_dir() {
                collect_logs(&item.path(), entries);
            } else {
                let text = std::fs::read_to_string(item.path()).unwrap();
                entries.extend(text.lines().map(|line| serde_json::from_str(line).unwrap()));
            }
        }
    }
    let mut entries = Vec::new();
    collect_logs(&home.path().join(".forgeplan/logs"), &mut entries);
    let coverage: Vec<_> = entries
        .iter()
        .filter(|entry| entry["tool"] == "forgeplan_coverage_business")
        .collect();
    assert_eq!(coverage.len(), 5);
    assert!(coverage.iter().all(|entry| entry["args"].is_null()));
    assert_eq!(
        coverage
            .iter()
            .filter(|entry| entry["status"] == "ok")
            .count(),
        2
    );
    assert_eq!(
        coverage
            .iter()
            .filter(|entry| entry["status"] == "tool_err")
            .count(),
        3
    );
}

#[derive(Debug, PartialEq, Eq)]
enum DiskEntry {
    Directory,
    File(Vec<u8>),
    Symlink(std::path::PathBuf),
}

fn disk_snapshot(
    root: &std::path::Path,
) -> std::collections::BTreeMap<std::path::PathBuf, DiskEntry> {
    fn visit(
        root: &std::path::Path,
        path: &std::path::Path,
        files: &mut std::collections::BTreeMap<std::path::PathBuf, DiskEntry>,
    ) {
        let metadata = match std::fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(error) => panic!("cannot inspect {}: {error}", path.display()),
        };
        let relative = path.strip_prefix(root).unwrap().to_owned();
        let kind = metadata.file_type();
        if kind.is_symlink() {
            files.insert(
                relative,
                DiskEntry::Symlink(std::fs::read_link(path).unwrap()),
            );
        } else if kind.is_dir() {
            files.insert(relative, DiskEntry::Directory);
            for entry in std::fs::read_dir(path).unwrap() {
                visit(root, &entry.unwrap().path(), files);
            }
        } else if kind.is_file() {
            files.insert(relative, DiskEntry::File(std::fs::read(path).unwrap()));
        } else {
            panic!("unsupported image entry: {}", path.display());
        }
    }
    let mut files = std::collections::BTreeMap::new();
    visit(root, root, &mut files);
    files
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn brownfield_reports_reject_unreadable_census_not_shared_display_ids() {
    let tmp = tempfile::TempDir::new().unwrap();
    let ws = forgeplan_core::workspace::init_workspace(tmp.path(), "v4-brownfield").unwrap();
    std::fs::write(ws.join(".lock"), b"").unwrap();
    let ws = forgeplan_core::db::migrate::populated_identity_v4_workspace_for_test(tmp.path())
        .await
        .unwrap();
    std::fs::write(ws.join("prds/PRD-001-second.md"), "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Second\nslug: prd-second\n---\n\nSecond.\n").unwrap();
    let fx = McpFixture::new_rooted(tmp.path().to_path_buf()).await;
    for (tool, field) in [
        ("forgeplan_orphans", "uncovered_use_cases"),
        ("forgeplan_anomalies", "anomalies"),
    ] {
        let response = fx.call_tool_json(tool, json!({})).await;
        assert!(
            response.assert_ok()[field].is_array(),
            "{tool}: {}",
            response.raw_text
        );
    }
    let corrupt = ws.join("prds/PRD-999-corrupt.md");
    std::fs::write(&corrupt, b"---\nid: [\n").unwrap();
    let before = disk_snapshot(tmp.path());
    for tool in ["forgeplan_orphans", "forgeplan_anomalies"] {
        let response = fx.call_tool_json(tool, json!({})).await;
        assert!(response.is_error, "{tool}: {}", response.raw_text);
        let body = response
            .json
            .as_ref()
            .expect("typed incomplete-census error");
        assert_eq!(body["code"], "incomplete_capture");
        assert!(
            body["message"]
                .as_str()
                .unwrap()
                .contains("prds/PRD-999-corrupt.md")
        );
        assert_eq!(body["candidates"], json!([]));
        assert!(!response.raw_text.contains(ws.to_str().unwrap()));
        assert!(body.get("anomalies").is_none());
        assert!(body.get("uncovered_use_cases").is_none());
        assert_eq!(std::fs::read(&corrupt).unwrap(), b"---\nid: [\n");
    }
    assert_eq!(disk_snapshot(tmp.path()), before);
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn canonical_domain_model_keys_win_over_shared_alias_and_stale_v4_row() {
    let tmp = tempfile::TempDir::new().unwrap();
    let ws = forgeplan_core::workspace::init_workspace(tmp.path(), "v4-dm").unwrap();
    std::fs::write(ws.join(".lock"), b"").unwrap();
    let ws = forgeplan_core::db::migrate::populated_identity_v4_workspace_for_test(tmp.path())
        .await
        .unwrap();
    std::fs::create_dir_all(ws.join("domain_models")).unwrap();
    for (name, slug, composition) in [
        ("first.md", "dm-first", "- UC-001"),
        ("second.md", "dm-second", "- INV-001"),
    ] {
        std::fs::write(ws.join("domain_models").join(name), format!("---\nid: DM-001\nkind: domain_model\nstatus: draft\ntitle: {slug}\nslug: {slug}\n---\n\n## Composition\n{composition}\n")).unwrap();
    }
    {
        let lock = forgeplan_core::workspace::lock::acquire_workspace_lock(&ws)
            .await
            .unwrap();
        let store = forgeplan_core::db::store::LanceStore::open(&ws)
            .await
            .unwrap();
        let record = NewArtifact {
            canonical_key: "dm-first".into(),
            id: "DM-001".into(),
            kind: "domain_model".into(),
            status: "draft".into(),
            title: "First".into(),
            body: "## Composition\n- UC-001\n".into(),
            ..Default::default()
        };
        store
            .insert_v4_artifact_for_test(&lock, &record)
            .await
            .unwrap();
    }
    let fx = McpFixture::new_rooted(tmp.path().to_path_buf()).await;
    let before = disk_snapshot(tmp.path());
    for (key, use_cases, invariants) in [("dm-first", 1, 0), ("dm-second", 0, 1)] {
        let response = fx
            .call_tool_json(
                "forgeplan_coverage_business",
                json!({"domain_model_id": key}),
            )
            .await;
        let body = response.assert_ok();
        assert_eq!(body["use_cases"]["expected"], use_cases);
        assert_eq!(body["invariants"]["expected"], invariants);
    }
    assert_eq!(disk_snapshot(tmp.path()), before);
    let before = disk_snapshot(tmp.path());
    let response = fx
        .call_tool_json(
            "forgeplan_coverage_business",
            json!({"domain_model_id": "DM-001"}),
        )
        .await;
    assert!(response.is_error, "{}", response.raw_text);
    let body = response.json.as_ref().expect("typed error JSON");
    assert_eq!(body["code"], "ambiguous");
    assert_eq!(body["input"], "DM-001");
    let candidates = body["candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), 2);
    for (key, path) in [
        ("dm-first", "domain_models/first.md"),
        ("dm-second", "domain_models/second.md"),
    ] {
        assert!(
            candidates
                .iter()
                .any(|candidate| candidate["canonical_key"] == key
                    && candidate["relative_path"] == path),
            "{body}"
        );
    }
    assert_eq!(disk_snapshot(tmp.path()), before);
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn canonical_coverage_distinguishes_absence_from_unreadable_census() {
    let tmp = tempfile::TempDir::new().unwrap();
    let ws = forgeplan_core::workspace::init_workspace(tmp.path(), "v4-missing-dm").unwrap();
    std::fs::write(ws.join(".lock"), b"").unwrap();
    let ws = forgeplan_core::db::migrate::populated_identity_v4_workspace_for_test(tmp.path())
        .await
        .unwrap();
    std::fs::create_dir_all(ws.join("domain_models")).unwrap();
    let dm_path = ws.join("domain_models/DM-001.md");
    std::fs::write(&dm_path, "---\nid: DM-001\nkind: domain_model\nstatus: draft\ntitle: Domain\nslug: dm-domain\n---\n\n## Composition\n- UC-001\n").unwrap();
    {
        let lock = forgeplan_core::workspace::lock::acquire_workspace_lock(&ws)
            .await
            .unwrap();
        let store = forgeplan_core::db::store::LanceStore::open(&ws)
            .await
            .unwrap();
        let record = NewArtifact {
            canonical_key: "dm-domain".into(),
            id: "DM-001".into(),
            kind: "domain_model".into(),
            status: "draft".into(),
            title: "Domain".into(),
            body: "## Composition\n- UC-001\n".into(),
            ..Default::default()
        };
        store
            .insert_v4_artifact_for_test(&lock, &record)
            .await
            .unwrap();
    }
    let fx = McpFixture::new_rooted(tmp.path().to_path_buf()).await;
    let before = disk_snapshot(tmp.path());
    let present = fx
        .call_tool_json(
            "forgeplan_coverage_business",
            json!({"domain_model_id": "DM-001"}),
        )
        .await;
    assert!(!present.is_error, "{}", present.raw_text);
    let unknown = fx
        .call_tool_json(
            "forgeplan_coverage_business",
            json!({"domain_model_id": "DM-999"}),
        )
        .await;
    assert!(unknown.is_error);
    assert!(
        unknown.raw_text.contains("not found"),
        "{}",
        unknown.raw_text
    );
    assert!(!unknown.raw_text.contains("incomplete_capture"));
    assert_eq!(disk_snapshot(tmp.path()), before);
    std::fs::remove_file(&dm_path).unwrap();
    let before = disk_snapshot(tmp.path());
    let missing = fx
        .call_tool_json(
            "forgeplan_coverage_business",
            json!({"domain_model_id": "DM-001"}),
        )
        .await;
    assert!(missing.is_error, "{}", missing.raw_text);
    assert!(
        missing.raw_text.contains("not found"),
        "{}",
        missing.raw_text
    );
    assert!(!missing.raw_text.contains("incomplete_capture"));
    assert!(!dm_path.exists());
    assert_eq!(disk_snapshot(tmp.path()), before);
    let corrupt = ws.join("domain_models/DM-002-corrupt.md");
    std::fs::write(&corrupt, b"---\nid: [\n").unwrap();
    let before = disk_snapshot(tmp.path());
    let incomplete = fx
        .call_tool_json(
            "forgeplan_coverage_business",
            json!({"domain_model_id": "DM-999"}),
        )
        .await;
    assert!(incomplete.is_error, "{}", incomplete.raw_text);
    let body = incomplete
        .json
        .as_ref()
        .expect("typed incomplete-census error");
    assert_eq!(body["code"], "incomplete_capture");
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .contains("domain_models/DM-002-corrupt.md")
    );
    assert_eq!(body["candidates"], json!([]));
    assert!(!incomplete.raw_text.contains(ws.to_str().unwrap()));
    assert_eq!(std::fs::read(&corrupt).unwrap(), b"---\nid: [\n");
    assert_eq!(disk_snapshot(tmp.path()), before);
}

/// T41 — Audit-r7 F1 (CRITICAL) closure: after `forgeplan_hypothesis_promote`,
/// `forgeplan_get` must reflect BOTH the new `hypothesis_state` in body
/// AND the derived `status` in the LanceDB row. Previously `apply_transition_to_body`
/// wrote `status: active` into the body markdown only — the LanceDB column
/// stayed stale, breaking health/anomalies/release_notes/get-hint consumers.
#[tokio::test]
async fn t41_hypothesis_promote_to_verified_syncs_lancedb_status() {
    use forgeplan_core::db::store::NewArtifact;

    let fx = McpFixture::new_with_seed(|store, seed_guard| async move {
        // Seed a HYP at `strong-inferred` so we can take one step to verified.
        let body = "---\n\
id: HYP-001\n\
kind: hypothesis\n\
status: draft\n\
hypothesis_state: strong-inferred\n\
tier: intent\n\
title: Auth tokens expire after 24h\n\
---\n\n\
## Hypothesis\nClaim under test.\n\n\
## Lifecycle State\n**Current**: strong-inferred\n";
        store
            .create_artifact_for_test(
                &seed_guard,
                &NewArtifact {
                    canonical_key: "HYP-001".into(),
                    id: "HYP-001".into(),
                    kind: "hypothesis".into(),
                    status: "draft".into(),
                    title: "Auth tokens expire after 24h".into(),
                    body: body.into(),
                    depth: "standard".into(),
                    author: None,
                    parent_epic: None,
                    valid_until: None,
                    tags: Vec::new(),
                },
            )
            .await
            .expect("seed hypothesis");
        // Seed two real EVID artifacts so SEC-H1 (audit-r7) existence check passes.
        for evid in ["EVID-001", "EVID-002"] {
            store
                .create_artifact_for_test(&seed_guard, &NewArtifact {
                    canonical_key: evid.into(),
                    id: evid.into(),
                    kind: "evidence".into(),
                    status: "draft".into(),
                    title: format!("{evid} body"),
                    body: format!(
                        "---\nid: {evid}\nkind: evidence\nstatus: draft\n---\n\n## Method\nstub\n"
                    ),
                    depth: "tactical".into(),
                    author: None,
                    parent_epic: None,
                    valid_until: None,
                    tags: Vec::new(),
                })
                .await
                .expect("seed evidence");
        }
    })
    .await;

    let env = fx
        .call_tool_json(
            "forgeplan_hypothesis_promote",
            json!({
                "hypothesis_id": "HYP-001",
                "new_state": "verified",
                "evidence_refs": ["EVID-001", "EVID-002"],
                "rationale": "two independent audit pulls confirm",
            }),
        )
        .await;
    env.assert_ok();

    // Now read back via forgeplan_get (which reads from LanceDB row).
    let get_env = fx
        .call_tool_json("forgeplan_get", json!({"id": "HYP-001"}))
        .await;
    let resp = get_env.assert_ok();
    assert_eq!(
        resp["status"], "active",
        "F1: LanceDB status column must be synced to derived `active` after verified promote: {resp:?}"
    );
    let body = resp["body"].as_str().expect("body present");
    assert!(
        body.contains("hypothesis_state: verified"),
        "body frontmatter must also reflect new state: {body}"
    );
    assert!(
        body.contains("status: active"),
        "body frontmatter status must match LanceDB column: {body}"
    );
}

/// T42 — Audit-r7 SEC-H1 closure: promoting to `verified` with fake EVID
/// references (that don't exist in the store) must be rejected, preventing
/// the path where a hypothesis reaches `status: active` with R_eff=0 by
/// supplying valid-shape but non-existent evidence IDs.
#[tokio::test]
async fn t42_hypothesis_promote_to_verified_rejects_fake_evidence() {
    use forgeplan_core::db::store::NewArtifact;

    let fx = McpFixture::new_with_seed(|store, seed_guard| async move {
        let kind = "hypothesis"
            .parse::<forgeplan_core::artifact::types::ArtifactKind>()
            .expect("valid hypothesis kind");
        let key = forgeplan_core::artifact::canonical_key::mint_artifact_key(&kind, "Test")
            .expect("mint hypothesis key");
        let body = format!(
            "---\nid: HYP-001\n\
             kind: hypothesis\n\
             status: draft\n\
             hypothesis_state: strong-inferred\n\
             tier: intent\n\
             title: Test\n\
             slug: {key}\n\
             ---\n\n\
             ## Hypothesis\nClaim.\n\n\
             ## Lifecycle State\n**Current**: strong-inferred\n"
        );
        store
            .create_artifact_for_test(
                &seed_guard,
                &NewArtifact {
                    canonical_key: key,
                    id: "HYP-001".into(),
                    kind: "hypothesis".into(),
                    status: "draft".into(),
                    title: "Test".into(),
                    body,
                    depth: "standard".into(),
                    author: None,
                    parent_epic: None,
                    valid_until: None,
                    tags: Vec::new(),
                },
            )
            .await
            .expect("seed");
    })
    .await;

    let env = fx
        .call_tool_json(
            "forgeplan_hypothesis_promote",
            json!({
                "hypothesis_id": "HYP-001",
                "new_state": "verified",
                "evidence_refs": [],
                "rationale": "no evidence",
            }),
        )
        .await;
    assert!(
        env.is_error,
        "verified with empty evidence_refs must be rejected"
    );

    let env = fx
        .call_tool_json(
            "forgeplan_hypothesis_promote",
            json!({
                "hypothesis_id": "HYP-001",
                "new_state": "verified",
                "evidence_refs": ["EVID-999", "EVID-998"],
                "rationale": "valid-shaped absent evidence",
            }),
        )
        .await;
    assert!(
        env.is_error,
        "non-existent evidence references must be rejected"
    );
    assert!(
        env.raw_text.contains("does not exist") || env.raw_text.contains("not found"),
        "error identifies missing evidence: {}",
        env.raw_text
    );

    let resp = fx
        .call_tool_json("forgeplan_get", json!({"id": "HYP-001"}))
        .await
        .assert_ok()
        .clone();
    assert_eq!(
        resp["status"], "draft",
        "rejected promote must not mutate status"
    );
}

// ── T14: Issue #295 — forgeplan_new evidence parent_id auto-link ──────

/// Creating evidence with a parent persists the canonical-key relation.
#[tokio::test]
async fn t14_forgeplan_new_evidence_with_parent_id_auto_links() {
    let fx = McpFixture::new().await;
    let parent = fx
        .call_tool_json(
            "forgeplan_new",
            json!({"kind": "prd", "title": "Parent PRD"}),
        )
        .await
        .assert_ok()
        .clone();
    let parent_key = parent["canonical_key"]
        .as_str()
        .expect("parent canonical key");
    let evidence = fx
        .call_tool_json(
            "forgeplan_new",
            json!({
                "kind": "evidence",
                "title": "Auto-linked evidence",
                "parent_id": "PRD-001",
            }),
        )
        .await
        .assert_ok()
        .clone();
    assert_eq!(evidence["kind"], "evidence");
    let evidence_key = evidence["canonical_key"]
        .as_str()
        .expect("evidence canonical key");
    assert_eq!(evidence["auto_linked"], parent_key);

    let graph = fx
        .call_tool_json("forgeplan_graph", json!({}))
        .await
        .assert_ok()
        .clone();
    let mermaid = graph["mermaid"].as_str().expect("graph mermaid");
    let node_id = |label: &str| {
        mermaid
            .lines()
            .find_map(|line| {
                let (node, rendered_label) = line.split_once("[\"")?;
                rendered_label
                    .starts_with(label)
                    .then(|| node.trim().to_string())
            })
            .unwrap_or_else(|| panic!("graph node label {label:?} missing: {mermaid}"))
    };
    let evidence_node = node_id("EVID-001 · Auto-linked evidence");
    let parent_node = node_id("PRD-001 · Parent PRD");
    assert!(mermaid.contains(&format!("{evidence_node} -->|informs| {parent_node}")));
    let record = fx
        .call_tool_json("forgeplan_get", json!({"id": evidence_key}))
        .await
        .assert_ok()
        .clone();
    assert_eq!(record["canonical_key"], evidence_key);
}

/// A parent canonical key is accepted as the parent reference.
#[tokio::test]
async fn t14b_forgeplan_new_evidence_with_slug_parent_resolves() {
    let fx = McpFixture::new().await;
    let parent = fx
        .call_tool_json(
            "forgeplan_new",
            json!({"kind": "prd", "title": "Auth System"}),
        )
        .await
        .assert_ok()
        .clone();
    let parent_key = parent["canonical_key"]
        .as_str()
        .expect("parent canonical key");
    let evidence = fx
        .call_tool_json(
            "forgeplan_new",
            json!({
                "kind": "evidence",
                "title": "evidence via canonical key",
                "parent_id": parent_key,
            }),
        )
        .await
        .assert_ok()
        .clone();
    assert_eq!(evidence["auto_linked"], parent_key);
}

/// An absent but syntactically valid parent reference warns without blocking creation.
#[tokio::test]
async fn t14c_forgeplan_new_evidence_with_missing_parent_warns_but_creates() {
    let fx = McpFixture::new().await;
    let resp = fx
        .call_tool_json(
            "forgeplan_new",
            json!({
                "kind": "evidence",
                "title": "orphan evidence",
                "parent_id": "PRD-999",
            }),
        )
        .await
        .assert_ok()
        .clone();
    assert_eq!(resp["kind"], "evidence");
    assert!(resp["auto_linked"].is_null() || resp.get("auto_linked").is_none());
    assert!(!resp["auto_link_warnings"].as_array().unwrap().is_empty());
    let key = resp["canonical_key"]
        .as_str()
        .expect("created evidence key");
    let record = fx
        .call_tool_json("forgeplan_get", json!({"id": key}))
        .await
        .assert_ok()
        .clone();
    assert_eq!(record["canonical_key"], key);
}

/// parent_id with non-evidence kind is rejected with a clear error.
#[tokio::test]
async fn t14d_forgeplan_new_parent_id_rejected_for_non_evidence_kind() {
    let fx = McpFixture::new().await;

    fx.call_tool_json("forgeplan_new", json!({"kind": "prd", "title": "Parent"}))
        .await
        .assert_ok();

    let env = fx
        .call_tool_json(
            "forgeplan_new",
            json!({
                "kind": "rfc",
                "title": "RFC trying parent_id",
                "parent_id": "PRD-001",
            }),
        )
        .await;
    assert!(
        env.is_error,
        "parent_id with non-evidence kind must be rejected: {env:?}"
    );
}
#[tokio::test]
async fn hypothesis_promotion_keeps_canonical_keys_through_evidence_and_cascade() {
    let tmp = tempfile::TempDir::new().unwrap();
    let ws = forgeplan_core::workspace::init_workspace(tmp.path(), "promotion").unwrap();
    for dir in ["hypotheses", "evidence", "prds"] {
        std::fs::create_dir_all(ws.join(dir)).unwrap();
    }
    let first_hypothesis = ws.join("hypotheses/first.md");
    let second_hypothesis = ws.join("hypotheses/second.md");
    let first_evidence = ws.join("evidence/first.md");
    let second_evidence = ws.join("evidence/second.md");
    let parent = ws.join("prds/parent.md");
    std::fs::write(
        &first_hypothesis,
        "---\nid: HYP-001\nkind: hypothesis\nstatus: draft\ntitle: First\nslug: hyp-first\nhypothesis_state: strong-inferred\n---\n\nFirst hypothesis.\n",
    )
    .unwrap();
    std::fs::write(
        &second_hypothesis,
        "---\nid: HYP-001\nkind: hypothesis\nstatus: draft\ntitle: Second\nslug: hyp-second\nhypothesis_state: strong-inferred\n---\n\nSecond hypothesis.\n",
    )
    .unwrap();
    for (path, title, key) in [
        (&first_evidence, "First evidence", "evid-first"),
        (&second_evidence, "Second evidence", "evid-second"),
    ] {
        std::fs::write(
            path,
            format!(
                "---\nid: EVID-001\nkind: evidence\nstatus: active\ntitle: {title}\nslug: {key}\n---\n\nverdict: supports\ncongruence_level: 3\nevidence_type: measurement\n"
            ),
        )
        .unwrap();
    }
    std::fs::write(
        &parent,
        "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Parent\nslug: prd-parent\nlinks:\n  - target: hyp-first\n    relation: based_on\n---\n\nParent.\n",
    )
    .unwrap();
    let first_hypothesis_before = std::fs::read(&first_hypothesis).unwrap();
    let second_hypothesis_before = std::fs::read(&second_hypothesis).unwrap();
    let first_evidence_before = std::fs::read(&first_evidence).unwrap();
    let second_evidence_before = std::fs::read(&second_evidence).unwrap();
    let workspace = ws.canonicalize().unwrap();
    let opened = forgeplan_core::constellation::source_root::OpenedSourceRoot::open_registered(
        &workspace,
        &mut forgeplan_core::constellation::capture::CaptureBudget::default(),
    )
    .unwrap();
    let capability = forgeplan_core::constellation::facade::MaintainCapability::from_opened_root(
        &workspace, opened,
    )
    .unwrap();
    forgeplan_core::constellation::facade::maintain_index(
        &capability,
        forgeplan_core::constellation::capture::CaptureLimits::default(),
        std::time::Instant::now() + std::time::Duration::from_secs(120),
    )
    .await
    .unwrap();

    let fixture = McpFixture::new_rooted(tmp.path().to_path_buf()).await;
    let promoted = fixture
        .call_tool_json(
            "forgeplan_hypothesis_promote",
            json!({
                "hypothesis_id": "hyp-first",
                "new_state": "verified",
                "evidence_refs": ["evid-first"],
                "rationale": "validated exact evidence"
            }),
        )
        .await;
    let promoted = promoted.assert_ok();
    assert_eq!(promoted["canonical_key"], "hyp-first");
    assert_eq!(promoted["evidence_refs"], json!(["evid-first"]));
    assert_eq!(promoted["cascade"], json!(["prd-parent"]));
    let promoted_bytes = std::fs::read(&first_hypothesis).unwrap();
    assert_ne!(promoted_bytes, first_hypothesis_before);
    assert_eq!(
        std::fs::read(&second_hypothesis).unwrap(),
        second_hypothesis_before,
        "the duplicate-display-id sibling must remain byte-identical after the successful promotion"
    );
    let sibling_bytes = second_hypothesis_before;
    assert!(
        String::from_utf8_lossy(&promoted_bytes).contains("evid-first"),
        "lifecycle audit must retain the exact canonical evidence key"
    );
    assert_eq!(
        String::from_utf8_lossy(&promoted_bytes)
            .split("hypothesis_state: ")
            .nth(1)
            .unwrap()
            .lines()
            .next(),
        Some("verified")
    );

    for (hypothesis_id, evidence_refs, expected) in [
        ("HYP-001", json!(["evid-first"]), "ambiguous"),
        ("hyp-second", json!(["EVID-001"]), "ambiguous"),
        ("hyp-missing", json!(["evid-first"]), "not_found"),
        ("hyp-second", json!(["evid-missing"]), "not_found"),
    ] {
        let refused = fixture
            .call_tool_json(
                "forgeplan_hypothesis_promote",
                json!({
                    "hypothesis_id": hypothesis_id,
                    "new_state": "verified",
                    "evidence_refs": evidence_refs,
                    "rationale": "must not write"
                }),
            )
            .await;
        assert!(refused.is_error, "{}", refused.raw_text);
        assert!(
            refused.raw_text.contains(expected),
            "expected {expected} refusal: {}",
            refused.raw_text
        );
        if expected == "not_found" {
            let payload = refused
                .json
                .as_ref()
                .expect("typed missing selector response");
            assert_eq!(payload["code"], "not_found");
            assert_eq!(payload["candidates"], json!([]));
        }
        if expected == "ambiguous" {
            for candidate in ["hyp-first", "hyp-second", "evid-first", "evid-second"] {
                if refused.raw_text.contains(candidate) {
                    continue;
                }
                if hypothesis_id == "HYP-001" && candidate.starts_with("hyp-") {
                    panic!(
                        "missing hypothesis candidate {candidate}: {}",
                        refused.raw_text
                    );
                }
                if evidence_refs[0] == "EVID-001" && candidate.starts_with("evid-") {
                    panic!(
                        "missing evidence candidate {candidate}: {}",
                        refused.raw_text
                    );
                }
            }
        }
        assert_eq!(std::fs::read(&first_hypothesis).unwrap(), promoted_bytes);
        assert_eq!(std::fs::read(&second_hypothesis).unwrap(), sibling_bytes);
    }
    assert_eq!(
        std::fs::read(&first_evidence).unwrap(),
        first_evidence_before
    );
    assert_eq!(
        std::fs::read(&second_evidence).unwrap(),
        second_evidence_before
    );
}

#[tokio::test]
async fn approved_problem_filing_reuses_stable_key_and_stops_on_uncertain_lookup() {
    async fn problem_census(fx: &McpFixture) -> Vec<serde_json::Value> {
        fx.call_tool_json("forgeplan_list", json!({"kind": "problem"}))
            .await
            .assert_ok()["artifacts"]
            .as_array()
            .expect("problem census")
            .clone()
    }

    fn render_problem_payload(
        title: &str,
        stable_key: &str,
        source_path: &str,
        source_text: &str,
        private_ids: &[&str],
    ) -> serde_json::Value {
        let finding = json!({
            "dedup_key": stable_key,
            "source_path": source_path,
            "source_text": source_text,
            "source_artifact_ids": private_ids,
        });
        let input_render = finding.to_string();
        for sensitive in [source_path, source_text]
            .into_iter()
            .chain(private_ids.iter().copied())
        {
            assert!(
                input_render.contains(sensitive),
                "finding render input omitted {sensitive}"
            );
        }

        let safe_key = finding["dedup_key"].as_str().unwrap();
        let payload = json!({
            "kind": "problem",
            "title": title,
            "body": format!("Approved source finding key: {safe_key}."),
        });
        let wire_payload = payload.to_string();
        for sensitive in [source_path, source_text]
            .into_iter()
            .chain(private_ids.iter().copied())
        {
            assert!(!wire_payload.contains(sensitive));
        }
        payload
    }

    async fn approved_filing_decision(
        fx: &McpFixture,
        search_args: serde_json::Value,
        workspace: Option<&str>,
    ) -> Result<String, String> {
        let mut search_args = search_args;
        if let Some(workspace) = workspace {
            search_args["workspace"] = json!(workspace);
        }
        let search = fx
            .try_call_tool("forgeplan_search", search_args)
            .await
            .map(CallToolEnvelope::from)
            .map_err(|error| error.to_string())?;
        if search.is_error {
            return Err(search.raw_text);
        }
        let matches = search
            .json
            .as_ref()
            .and_then(|value| value["results"].as_array())
            .ok_or_else(|| "search returned no result list".to_owned())?;
        match matches.as_slice() {
            [candidate] => candidate["canonical_key"]
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| "search candidate has no canonical key".to_owned()),
            [] => Err("no approved canonical match; owner review is required".to_owned()),
            _ => Err(format!(
                "{} competing matches require owner review",
                matches.len()
            )),
        }
    }

    let fx = McpFixture::new().await;
    let stable_key = "source-finding-7c83f2";
    let original_source_text = "PRIVATE_ORIGINAL_SOURCE_TEXT";
    let absolute_source_path = "/private/worktree/customer/secret.md";
    let private_ids = ["PRIVATE_SOURCE_ID_ONE", "PRIVATE_SOURCE_ID_TWO"];

    // This is the separately owner-approved initial filing into a private,
    // disposable workspace. Follow-on submissions may reuse it, never create.
    let seeded_title = format!("Source mismatch finding [{stable_key}] source-revision-a");
    let seed_payload = render_problem_payload(
        &seeded_title,
        stable_key,
        absolute_source_path,
        original_source_text,
        &private_ids,
    );
    let submitted_payload = seed_payload.to_string();
    assert!(submitted_payload.contains(stable_key));
    for sensitive in [absolute_source_path, original_source_text]
        .into_iter()
        .chain(private_ids.iter().copied())
    {
        assert!(!submitted_payload.contains(sensitive));
    }
    let seeded = fx
        .call_tool_json("forgeplan_new", seed_payload)
        .await
        .assert_ok()
        .clone();
    let canonical_key = seeded["canonical_key"]
        .as_str()
        .expect("owner-approved finding canonical key")
        .to_owned();
    let stored = fx
        .call_tool_json("forgeplan_get", json!({"id": canonical_key}))
        .await
        .assert_ok()
        .clone();
    assert_eq!(stored["title"], seeded_title);
    let stored_payload = stored.to_string();
    for sensitive in [absolute_source_path, original_source_text]
        .into_iter()
        .chain(private_ids.iter().copied())
    {
        assert!(!stored_payload.contains(sensitive));
    }
    let stored_body = stored["body"].as_str().unwrap();
    for sensitive in [absolute_source_path, original_source_text]
        .into_iter()
        .chain(private_ids.iter().copied())
    {
        assert!(!stored_body.contains(sensitive));
    }

    for revision in ["source-revision-a", "source-revision-b"] {
        let proposal = render_problem_payload(
            &format!("Source mismatch finding [{stable_key}] {revision}"),
            stable_key,
            absolute_source_path,
            original_source_text,
            &private_ids,
        );
        assert_eq!(proposal["kind"], "problem");
        let selected = approved_filing_decision(
            &fx,
            json!({
                "query": stable_key,
                "kind": "problem",
                "mode": "keyword",
                "no_expand": true,
            }),
            None,
        )
        .await
        .unwrap();
        assert_eq!(selected, canonical_key);
        let reread = fx
            .call_tool_json("forgeplan_get", json!({"id": selected}))
            .await
            .assert_ok()
            .clone();
        assert_eq!(reread["canonical_key"], canonical_key);
        assert_eq!(reread["title"], seeded_title);
    }

    let filed = problem_census(&fx).await;
    assert_eq!(
        filed
            .iter()
            .filter(|item| item["canonical_key"] == canonical_key)
            .count(),
        1,
        "two separately approved submissions reuse exactly the seeded canonical finding"
    );

    let before_missing = problem_census(&fx).await;
    let no_match = approved_filing_decision(
        &fx,
        json!({
            "query": "source-finding-never-approved",
            "kind": "problem",
            "mode": "keyword",
            "no_expand": true,
        }),
        None,
    )
    .await;
    assert!(
        no_match.is_err(),
        "zero results stop for owner review; they never create"
    );
    assert_eq!(problem_census(&fx).await, before_missing);

    let lookup_failure =
        approved_filing_decision(&fx, json!({"query": stable_key, "mode": "invalid"}), None).await;
    assert!(lookup_failure.is_err(), "failed lookup stops filing");
    assert_eq!(problem_census(&fx).await, before_missing);

    let initialized_destination = tempfile::TempDir::new().unwrap();
    forgeplan_core::workspace::init_workspace(
        initialized_destination.path(),
        "unapproved destination",
    )
    .unwrap();
    let destination_path = initialized_destination
        .path()
        .to_string_lossy()
        .into_owned();
    let before_destination = disk_snapshot(initialized_destination.path());
    let refused_destination = approved_filing_decision(
        &fx,
        json!({
            "query": stable_key,
            "kind": "problem",
            "mode": "keyword",
            "no_expand": true,
        }),
        Some(&destination_path),
    )
    .await;
    assert!(
        refused_destination.is_err(),
        "unapproved destination stops filing"
    );
    assert_eq!(
        disk_snapshot(initialized_destination.path()),
        before_destination,
        "refusal preserves the complete initialized destination"
    );

    let competing_key = "source-finding-competing-45b2";
    for title in [
        format!("Source mismatch [{competing_key}] claimant A"),
        format!("Source mismatch [{competing_key}] claimant B"),
    ] {
        fx.call_tool_json("forgeplan_new", json!({"kind": "problem", "title": title}))
            .await
            .assert_ok();
    }
    let before_competing = problem_census(&fx).await;
    let competing = approved_filing_decision(
        &fx,
        json!({
            "query": competing_key,
            "kind": "problem",
            "mode": "keyword",
            "no_expand": true,
        }),
        None,
    )
    .await;
    assert!(
        competing.is_err(),
        "competing records stop for owner review"
    );
    assert_eq!(problem_census(&fx).await, before_competing);
}
