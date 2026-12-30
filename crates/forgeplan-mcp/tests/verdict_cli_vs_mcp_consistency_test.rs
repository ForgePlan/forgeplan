//! Phase-aware MCP health regression. It seeds one unique active Evidence
//! artifact alongside non-Evidence controls and asserts the exact MCP
//! mismatch IDs, preserving PRD and PROB while omitting Evidence.
//!

use forgeplan_core::db::store::NewArtifact;

use forgeplan_core::phase::{Phase, store as phase_store};

mod common;
use common::McpFixture;

/// Same three records as the CLI regression: exact IDs, titles and phases.
const ACTIVE_ARTIFACTS: &[(&str, &str, &str, Phase)] = &[
    ("PRD-001", "prd", "Auth system PRD", Phase::Shape),
    ("PROB-001", "problem", "Slow startup PROB", Phase::Validate),
    (
        "EVID-007",
        "evidence",
        "Verification evidence",
        Phase::Validate,
    ),
];

/// MCP health must omit early-phase Evidence while retaining other kinds.
#[tokio::test]
async fn mcp_health_exempts_early_evidence_and_keeps_prd_prob_controls() {
    let fixture = McpFixture::new_with_seed(|store, seed_guard| async move {
        // Seed exactly the same three records as the CLI regression.
        for (id, kind, title, _phase) in ACTIVE_ARTIFACTS {
            let parsed_kind = kind
                .parse::<forgeplan_core::artifact::types::ArtifactKind>()
                .expect("valid fixture kind");
            let canonical_key =
                forgeplan_core::artifact::canonical_key::mint_artifact_key(&parsed_kind, title)
                    .expect("mint artifact key");
            let body = format!(
                "---\nid: {id}\nkind: {kind}\nstatus: active\ntitle: {title}\nslug: {canonical_key}\n---\n\n\
                 ## Summary\nShared CLI/MCP phase advisory fixture.\n\
                 ## Structured Fields\n\
                 verdict: supports\n\
                 congruence_level: 3\n\
                 evidence_type: test\n"
            );
            store
                .create_artifact_for_test(
                    &seed_guard,
                    &NewArtifact {
                        canonical_key,
                        id: (*id).to_string(),
                        kind: (*kind).to_string(),
                        status: "active".to_string(),
                        title: (*title).to_string(),
                        body,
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
    })
    .await;

    let listed = fixture
        .call_tool_json("forgeplan_list", serde_json::json!({}))
        .await
        .assert_ok()
        .clone();
    let records = listed["artifacts"].as_array().expect("artifact list");
    assert_eq!(
        records
            .iter()
            .filter(|record| record["id"] == "EVID-007")
            .count(),
        1,
        "the Evidence control must be a unique artifact"
    );
    let key_for_id = |id: &str| {
        records
            .iter()
            .find(|record| record["id"] == id)
            .unwrap_or_else(|| panic!("missing seeded artifact {id}"))["canonical_key"]
            .as_str()
            .expect("canonical key")
            .to_string()
    };
    for (id, _kind, _title, phase) in ACTIVE_ARTIFACTS {
        let canonical_key = key_for_id(id);
        let phase_key = if *id == "PRD-001" {
            *id
        } else {
            &canonical_key
        };
        phase_store::initialize_phase(
            &fixture.workspace_path,
            phase_key,
            Some(format!("shared CLI/MCP phase fixture {phase:?}")),
        )
        .await
        .expect("init phase state");
        if *phase != Phase::Shape {
            phase_store::advance_phase(
                &fixture.workspace_path,
                phase_key,
                *phase,
                Some("seed L-H3 test advance".to_string()),
            )
            .await
            .expect("advance phase state");
        }
    }

    let expected_advisories = serde_json::json!([
        {
            "id": "PRD-001",
            "title": "Auth system PRD",
            "status": "active",
            "current_phase": "shape",
            "advisory": "status=active but phase is early-cycle — Code/Evidence likely skipped"
        },
        {
            "id": "PROB-001",
            "title": "Slow startup PROB",
            "status": "active",
            "current_phase": "validate",
            "advisory": "status=active but phase is early-cycle — Code/Evidence likely skipped"
        }
    ]);
    let sorted_advisories = |payload: &serde_json::Value, field: &str| {
        let mut records = payload[field].as_array().unwrap().clone();
        records.sort_by(|left, right| left["id"].as_str().cmp(&right["id"].as_str()));
        records
    };
    let expected_records = sorted_advisories(
        &serde_json::json!({"advisories": expected_advisories}),
        "advisories",
    );
    let run_health = || async {
        fixture
            .call_tool_json("forgeplan_health", serde_json::json!({}))
            .await
            .assert_ok()
            .clone()
    };

    let phase_state_paths: Vec<_> = ACTIVE_ARTIFACTS
        .iter()
        .map(|(id, _, _, _)| {
            let record_key = key_for_id(id);
            let phase_key = if *id == "PRD-001" { *id } else { &record_key };
            fixture
                .workspace_path
                .join(format!("state/{phase_key}.yaml"))
        })
        .collect();
    let history_before: Vec<_> = phase_state_paths
        .iter()
        .map(|path| std::fs::read(path).expect("phase sidecar"))
        .collect();

    let valid_payload = run_health().await;
    assert_eq!(
        valid_payload["phase_mismatches"], valid_payload["advisory_phase_mismatches"],
        "legacy MCP aliases must match before comparison normalization"
    );
    assert_eq!(
        sorted_advisories(&valid_payload, "phase_mismatches"),
        expected_records
    );
    assert_eq!(
        sorted_advisories(&valid_payload, "advisory_phase_mismatches"),
        expected_records
    );
    assert_eq!(valid_payload["phase_read_errors"], 0);
    for (path, history) in phase_state_paths.iter().zip(&history_before) {
        assert_eq!(
            std::fs::read(path)
                .expect("phase sidecar after health")
                .as_slice(),
            history.as_slice(),
            "health must not modify phase history"
        );
    }

    let evidence_key = key_for_id("EVID-007");
    let evidence_state = fixture
        .workspace_path
        .join(format!("state/{evidence_key}.yaml"));
    std::fs::write(&evidence_state, "current_phase: [malformed\n")
        .expect("corrupt Evidence phase sidecar");
    let malformed_history = std::fs::read(&evidence_state).expect("malformed sidecar");
    let malformed_payload = run_health().await;
    assert_eq!(
        malformed_payload["phase_mismatches"], malformed_payload["advisory_phase_mismatches"],
        "legacy MCP aliases must match before comparison normalization"
    );
    assert_eq!(
        sorted_advisories(&malformed_payload, "phase_mismatches"),
        expected_records
    );
    assert_eq!(
        sorted_advisories(&malformed_payload, "advisory_phase_mismatches"),
        expected_records
    );
    assert_eq!(malformed_payload["phase_read_errors"], 1);
    assert_eq!(
        std::fs::read(&evidence_state)
            .expect("malformed sidecar after health")
            .as_slice(),
        malformed_history.as_slice(),
        "health must not modify phase history"
    );
}
