//! Validation and gap reports must keep their legacy contracts after index migration.
//! Both layouts contain the same complete bodies and edges; only the read source differs.

use std::path::{Path, PathBuf};
use std::process::Output;

use assert_cmd::Command;
use forgeplan_core::artifact::frontmatter::{links_from_frontmatter, parse_frontmatter};
use forgeplan_core::db::store::{LanceStore, NewArtifact};
use forgeplan_core::projection::{self, MutationContext};
use forgeplan_core::session::{Phase, SessionState};
use serde_json::Value;
use tempfile::TempDir;

const VALIDATION_ARTIFACTS: &[(&str, &str)] = &[
    (
        "notes/NOTE-001-linked-note.md",
        "---\nid: NOTE-001\nkind: note\nstatus: active\ntitle: Linked note\n\
         slug: note-linked-check\npredicted_number: 1\nassigned_number: null\n\
         depth: tactical\nlinks:\n  - target: NOTE-002\n    relation: based_on\n---\n\n\
         ## Summary\n\nThe note records the chosen publication format.\n\n\
         ## Related Artifacts\n\n| Artifact | Role |\n| --- | --- |\n\
         | NOTE-002 | Publication decision |\n| NOTE-003 | Missing outgoing edge |\n\
         | NOTE-001 | Self reference |\n| FR-1 | Functional requirement |\n| I-3 | Invariant |\n",
    ),
    (
        "notes/NOTE-002-ordinary-note.md",
        "---\nid: NOTE-002\nkind: note\nstatus: stale\ntitle: Ordinary note\n\
         slug: note-ordinary-check\npredicted_number: 2\nassigned_number: 2\n\
         depth: tactical\n---\n\nThe publication format uses explicit identifiers.\n",
    ),
    (
        "notes/NOTE-003-draft-note.md",
        "---\nid: NOTE-003\nkind: note\nstatus: draft\ntitle: Draft note\ndepth: tactical\n---\n\n\
         TODO: specify the publication policy.\n\n\
         The review discusses publishing and the unresolved format decisions in detail. \
         We need to improve the publication policy.\n",
    ),
    (
        "prds/PRD-004-broken-proposal.md",
        "---\nid: PRD-004\nkind: prd\nstatus: draft\ntitle: Broken proposal\n\
         slug: prd-broken-check\npredicted_number: 4\nassigned_number: null\n\
         depth: deep\n---\n\n## Related Artifacts\n\n\
         | Artifact | Role |\n| --- | --- |\n| NOTE-001 | Input |\n",
    ),
    (
        "notes/NOTE-00005-padded-note.md",
        "---\nid: NOTE-00005\nkind: note\nstatus: draft\ntitle: Padded note\n\
         depth: tactical\n---\n\nThis historical identifier keeps its original padding.\n",
    ),
];

const CI_FAILURE_ARTIFACTS: &[(&str, &str)] = &[
    (
        "rfcs/RFC-006-active-proposal.md",
        "---\nid: RFC-006\nkind: rfc\nstatus: active\ntitle: Active proposal\n\
         depth: standard\n---\n\nAn active proposal with required sections absent.\n",
    ),
    (
        "rfcs/RFC-007-stale-proposal.md",
        "---\nid: RFC-007\nkind: rfc\nstatus: stale\ntitle: Stale proposal\n\
         depth: standard\n---\n\nA stale proposal with required sections absent.\n",
    ),
    (
        "rfcs/RFC-008-retired-proposal.md",
        "---\nid: RFC-008\nkind: rfc\nstatus: deprecated\ntitle: Retired proposal\n\
         depth: standard\n---\n\nA retired proposal is not selected by CI.\n",
    ),
];

const GAP_ARTIFACTS: &[(&str, &str)] = &[
    (
        "prds/PRD-101-missing-pipeline.md",
        "---\nid: PRD-101\nkind: prd\nstatus: active\ntitle: Missing pipeline\n\
         depth: deep\n---\n\nA decision without pipeline artifacts or evidence.\n",
    ),
    (
        "rfcs/RFC-102-refuted-direction.md",
        "---\nid: RFC-102\nkind: rfc\nstatus: active\ntitle: Refuted direction\n\
         depth: standard\n---\n\nA current pack refutes this direction.\n",
    ),
    (
        "evidence/EVID-102-refutation.md",
        "---\nid: EVID-102\nkind: evidence\nstatus: active\ntitle: Refutation\n\
         depth: tactical\nlinks:\n  - target: RFC-102\n    relation: informs\n---\n\n\
         verdict: refutes\ncongruence_level: 3\nevidence_type: test\n",
    ),
    (
        "rfcs/RFC-103-displaced-support.md",
        "---\nid: RFC-103\nkind: rfc\nstatus: active\ntitle: Displaced support\n\
         depth: standard\nlinks:\n  - target: EVID-103\n    relation: based_on\n---\n\n\
         Its sole evidence pack has been superseded.\n",
    ),
    (
        "evidence/EVID-103-displaced-pack.md",
        "---\nid: EVID-103\nkind: evidence\nstatus: superseded\ntitle: Displaced pack\n\
         depth: tactical\n---\n\nverdict: supports\ncongruence_level: 3\nevidence_type: test\n",
    ),
    (
        "prds/PRD-104-supported-pipeline.md",
        "---\nid: PRD-104\nkind: prd\nstatus: active\ntitle: Supported pipeline\n\
         depth: standard\nlinks:\n  - target: EVID-104\n    relation: based_on\n---\n\n\
         Its incoming RFC and outgoing evidence satisfy the pipeline.\n",
    ),
    (
        "evidence/EVID-104-support.md",
        "---\nid: EVID-104\nkind: evidence\nstatus: active\ntitle: Support\n\
         depth: tactical\n---\n\nverdict: supports\ncongruence_level: 3\nevidence_type: test\n",
    ),
    (
        "rfcs/RFC-105-implementation.md",
        "---\nid: RFC-105\nkind: rfc\nstatus: draft\ntitle: Implementation\n\
         created_at: 2999-01-01T00:00:00Z\ndepth: standard\n\
         links:\n  - target: PRD-104\n    relation: based_on\n---\n\nThe linked implementation.\n",
    ),
    (
        "prds/PRD-106-retired-pipeline.md",
        "---\nid: PRD-106\nkind: prd\nstatus: deprecated\ntitle: Retired pipeline\n\
         depth: deep\n---\n\nRetired decisions do not require new pipeline artifacts.\n",
    ),
    (
        "notes/NOTE-107-independent-note.md",
        "---\nid: NOTE-107\nkind: note\nstatus: draft\ntitle: Independent note\n\
         created_at: 2999-01-01T00:00:00Z\ndepth: tactical\n---\n\nStandalone notes are exempt.\n",
    ),
];

fn command(root: &Path, args: &[&str]) -> Output {
    let parent = root.parent().unwrap();
    let home = parent.join("home");
    Command::cargo_bin("forgeplan")
        .unwrap()
        .args(args)
        .current_dir(root)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", &home)
        .env("FORGEPLAN_MODEL_CACHE", parent.join("models"))
        .env("NO_COLOR", "1")
        .env("CLICOLOR", "0")
        .env("HF_HUB_OFFLINE", "1")
        .output()
        .unwrap()
}

fn assert_code(out: &Output, expected: i32) {
    assert_eq!(
        out.status.code(),
        Some(expected),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn table_names(workspace: &Path) -> Vec<String> {
    let mut names: Vec<_> = std::fs::read_dir(workspace.join("lance"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".lance"))
        .collect();
    names.sort();
    names
}

struct Fixture {
    _temp: TempDir,
    root: PathBuf,
    current: Option<Vec<u8>>,
    tables: Vec<String>,
    sources: Vec<(PathBuf, String)>,
}

impl Fixture {
    fn run(&self, args: &[&str]) -> Output {
        command(&self.root, args)
    }

    fn workspace(&self) -> PathBuf {
        self.root.join(".forgeplan")
    }

    fn assert_read_only(&self) {
        assert_eq!(table_names(&self.workspace()), self.tables);
        if let Some(current) = &self.current {
            assert_eq!(
                std::fs::read(self.workspace().join("lance/CURRENT.json")).unwrap(),
                *current,
                "a report must not publish a new index generation"
            );
        }
        for (path, content) in &self.sources {
            assert_eq!(std::fs::read_to_string(path).unwrap(), *content);
        }
    }
}

async fn fixture(migrated: bool, sources: &[(&str, &str)]) -> Fixture {
    let temp = TempDir::new().unwrap();
    let root = temp.path().join("project");
    for path in [
        &root,
        &temp.path().join("home/.config"),
        &temp.path().join("models"),
    ] {
        std::fs::create_dir_all(path).unwrap();
    }
    assert_code(&command(&root, &["init", "-y"]), 0);
    let workspace = root.join(".forgeplan");
    let guard = forgeplan_core::workspace::acquire_workspace_lock(&workspace)
        .await
        .unwrap();
    let store = LanceStore::open(&workspace).await.unwrap();
    let mut source_bytes = Vec::new();
    // Seed real legacy records with complete source bytes, not reindex's
    // post-frontmatter body, so canonical references resolve from frontmatter.
    for (relative, content) in sources {
        let path = workspace.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, content).unwrap();
        let (fm, _) = parse_frontmatter(content).unwrap();
        let field = |name: &str| fm.get(name).and_then(|value| value.as_str()).unwrap();
        projection::sync_artifact_from_file(
            &MutationContext::new(&workspace, &guard, Some(&store)),
            &NewArtifact {
                // The document's canonical key is the slug it declares; the
                // display id is only the alias. A fixture that seeds the row
                // with the id makes the document unreachable by its key.
                canonical_key: fm
                    .get("slug")
                    .and_then(|value| value.as_str())
                    .unwrap_or_else(|| field("id"))
                    .to_string(),
                id: field("id").into(),
                kind: field("kind").into(),
                status: field("status").into(),
                title: field("title").into(),
                body: (*content).into(),
                depth: field("depth").into(),
                author: None,
                parent_epic: None,
                valid_until: None,
                tags: Vec::new(),
            },
        )
        .await
        .unwrap();
        source_bytes.push((path, (*content).to_string()));
    }
    for (_, content) in sources {
        let (fm, _) = parse_frontmatter(content).unwrap();
        let id = fm["id"].as_str().unwrap();
        for (target, relation) in links_from_frontmatter(&fm) {
            projection::sync_relation_from_file(
                &MutationContext::new(&workspace, &guard, Some(&store)),
                id,
                &target,
                &relation,
            )
            .await
            .unwrap();
        }
    }
    assert_eq!(
        store.list_records(&guard, None).await.unwrap().len(),
        sources.len()
    );
    drop(store);
    drop(guard);
    let current = if migrated {
        assert_code(&command(&root, &["index"]), 0);
        let bytes = std::fs::read(workspace.join("lance/CURRENT.json")).unwrap();
        assert!(!workspace.join("lance/artifacts.lance").exists());
        assert!(!workspace.join("lance/relations.lance").exists());
        Some(bytes)
    } else {
        assert!(!workspace.join("lance/CURRENT.json").exists());
        None
    };
    Fixture {
        _temp: temp,
        tables: table_names(&workspace),
        current,
        sources: source_bytes,
        root,
    }
}

async fn paired(sources: &[(&str, &str)]) -> [Fixture; 2] {
    [fixture(false, sources).await, fixture(true, sources).await]
}

fn payload(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|error| {
        panic!(
            "not validation JSON: {error}: {}",
            String::from_utf8_lossy(&out.stdout)
        )
    })
}

// CI JSON output contains one complete JSON object with no textual suffix.
fn ci_payload(out: &Output) -> (Value, &str) {
    let stdout = std::str::from_utf8(&out.stdout).unwrap();
    let mut stream = serde_json::Deserializer::from_str(stdout).into_iter::<Value>();
    let value = stream.next().expect("CI JSON result").unwrap();
    (value, stdout[stream.byte_offset()..].trim())
}

fn result_ids(value: &Value) -> Vec<&str> {
    value["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|result| result["artifact_id"].as_str().unwrap())
        .collect()
}

fn assert_finding(result: &Value, rule: &str, severity: &str) {
    assert!(
        result["findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|finding| {
                finding["rule_id"] == rule
                    && finding["severity"] == severity
                    && finding["message"]
                        .as_str()
                        .is_some_and(|text| !text.is_empty())
                    && finding.get("section").is_some()
            }),
        "missing {rule} ({severity}): {result}"
    );
}

#[tokio::test]
async fn validate_resolves_ids_slugs_and_uppercase_fallback() {
    let fixtures = paired(VALIDATION_ARTIFACTS).await;
    for fixture in &fixtures {
        for reference in ["NOTE-001", "note-1", "note-linked-check"] {
            let out = fixture.run(&["validate", reference, "--json"]);
            assert_code(&out, 0);
            let value = payload(&out);
            assert_eq!(result_ids(&value), ["NOTE-001"]);
            let findings = value["results"][0]["findings"]
                .as_array()
                .expect("findings");
            assert_eq!(findings.len(), 1, "{findings:?}");
            assert_eq!(findings[0]["rule_id"], "body-links-drift");
            assert_eq!(findings[0]["severity"], "Should");
            assert!(
                findings[0]["message"]
                    .as_str()
                    .unwrap()
                    .contains("NOTE-003")
            );
            assert_eq!(value["results"][0]["errors"], 0);
            assert_eq!(value["results"][0]["passed"], true);
            assert_eq!(
                SessionState::load(&fixture.workspace()).phase,
                Phase::Coding
            );
        }
        // Actual 0.38 accepts lowercase slugs, not uppercase slug spellings.
        // This is separate from the display-id uppercase fallback below.
        let out = fixture.run(&["validate", "NOTE-LINKED-CHECK", "--json"]);
        assert_code(&out, 1);

        // Normalizing the display shape yields NOTE-005, which does not exist.
        // Validation must retain the historical uppercase fallback to NOTE-00005.
        let out = fixture.run(&["validate", "note-00005", "--json"]);
        assert_code(&out, 0);
        let value = payload(&out);
        assert_eq!(result_ids(&value), ["NOTE-00005"]);

        let out = fixture.run(&["validate", "note-ordinary-check"]);
        assert_code(&out, 0);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("NOTE-002") && stdout.contains("PASS"));
        fixture.assert_read_only();
    }
}

#[tokio::test]
async fn lifecycle_reporting_hints_follow_resolved_artifact_status() {
    let fixtures = paired(&VALIDATION_ARTIFACTS[..4]).await;
    for fixture in &fixtures {
        for (reference, expected_action) in [
            ("NOTE-001", "forgeplan get note-linked-check"),
            ("note-linked-check", "forgeplan get note-linked-check"),
            ("NOTE-003", "forgeplan review NOTE-003"),
            ("PRD-004", "forgeplan validate prd-broken-check"),
        ] {
            let output = fixture.run(&["validate", reference]);
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(
                output.status.code(),
                Some(if reference == "PRD-004" { 1 } else { 0 })
            );
            assert_eq!(
                stdout.matches("Next:").count()
                    + stdout.matches("Fix:").count()
                    + stderr.matches("Next:").count()
                    + stderr.matches("Fix:").count(),
                1,
                "expected exactly one primary marker, got stdout={stdout:?}, stderr={stderr:?}"
            );
            assert!(
                stdout.contains(&format!("Next: {expected_action}"))
                    || stdout.contains(&format!("Fix: {expected_action}"))
                    || stderr.contains(&format!("Next: {expected_action}"))
                    || stderr.contains(&format!("Fix: {expected_action}")),
                "expected {expected_action}, got stdout={stdout:?}, stderr={stderr:?}"
            );
            if reference == "NOTE-001" {
                assert!(!stdout.contains("Next: forgeplan activate"));
            }
            fixture.assert_read_only();

            let json = fixture.run(&["validate", reference, "--json"]);
            assert_eq!(
                json.status.code(),
                Some(if reference == "PRD-004" { 1 } else { 0 })
            );
            assert_eq!(payload(&json)["_next_action"], expected_action);
        }

        for (reference, status, expected_reference) in [
            ("NOTE-001", "active", "note-linked-check"),
            ("NOTE-002", "stale", "note-ordinary-check"),
        ] {
            let output = fixture.run(&["review", reference]);
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.success());
            assert!(
                stdout.contains(&format!("Next: forgeplan get {expected_reference}")),
                "status={status}: {stdout}"
            );
            assert!(!stdout.contains("Next: forgeplan activate"));
            assert!(!stdout.contains("EVID-NNN"));
        }
    }

    for fixture in paired(&[]).await {
        let output = fixture.run(&["validate"]);
        assert!(String::from_utf8_lossy(&output.stdout).contains("Next: forgeplan health"));
        let json = fixture.run(&["validate", "--json"]);
        assert_eq!(payload(&json)["_next_action"], "forgeplan health");
    }

    let terminal_sources = [
        (
            "notes/NOTE-301-superseded.md",
            "---\nid: NOTE-301\nkind: note\nstatus: superseded\ntitle: Superseded\n\
             depth: tactical\n---\n\nA superseded note with enough context for review.\n",
        ),
        (
            "notes/NOTE-302-deprecated.md",
            "---\nid: NOTE-302\nkind: note\nstatus: deprecated\ntitle: Deprecated\n\
             depth: tactical\n---\n\nA deprecated note with enough context for review.\n",
        ),
    ];
    for fixture in paired(&terminal_sources).await {
        for (reference, expected_reference) in [("NOTE-301", "NOTE-301"), ("NOTE-302", "NOTE-302")]
        {
            let output = fixture.run(&["review", reference]);
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.success());
            assert!(stdout.contains(&format!("Next: forgeplan get {expected_reference}")));
            assert_eq!(stdout.matches("Next:").count(), 1);
            assert!(!stdout.contains("activate"));
        }
    }
}

#[tokio::test]
async fn review_hints_respect_evidence_and_lifecycle_kind() {
    let artifacts = [
        (
            "notes/NOTE-801-ready.md",
            "---\nid: NOTE-801\nkind: note\nstatus: draft\ntitle: Ready draft\n\
             slug: note-ready-check\ndepth: tactical\n---\n\n\
             ## Summary\n\nThis note records the selected release format and explains why it fits the release. \
             The team compared the supported formats, checked their compatibility with existing clients, \
             and selected the option that preserves the current integration contract.\n",
        ),
        (
            "prds/PRD-802-no-evidence.md",
            "---\nid: PRD-802\nkind: prd\nstatus: draft\ntitle: Draft decision\n\
             slug: prd-no-evidence-check\ndepth: standard\n---\n\n\
             ## Problem\n\nA release needs a documented format decision.\n\n\
             ## Goals\n\nChoose a format that preserves compatibility with current clients.\n\n\
             ## Non-Goals\n\nDo not change the client integration protocol.\n\n\
             ## Target Users\n\nRelease engineers maintaining existing integrations.\n\n\
             ## Functional Requirements\n\n| ID | Category | Priority | Requirement | Journey |\n\
             |----|----------|----------|-------------|---------|\n\
             | FR-001 | Core | Must | Preserve existing client compatibility | Release |\n\n\
             ## Implementation Phases\n\n- [ ] **1.1** Verify compatibility\n\n\
             ## Related Artifacts\n\nNo related artifacts are required.\n",
        ),
        (
            "prds/PRD-803-active-no-evidence.md",
            "---\nid: PRD-803\nkind: prd\nstatus: active\ntitle: Active decision\n\
             slug: prd-active-no-evidence\ndepth: standard\n---\n\n\
             ## Problem\n\nA release needs a documented format decision.\n\n\
             ## Goals\n\nChoose a format that preserves compatibility with current clients.\n\n\
             ## Non-Goals\n\nDo not change the client integration protocol.\n\n\
             ## Target Users\n\nRelease engineers maintaining existing integrations.\n\n\
             ## Functional Requirements\n\n| ID | Category | Priority | Requirement | Journey |\n\
             |----|----------|----------|-------------|---------|\n\
             | FR-001 | Core | Must | Preserve existing client compatibility | Release |\n\n\
             ## Implementation Phases\n\n- [ ] **1.1** Verify compatibility\n\n\
             ## Related Artifacts\n\nNo related artifacts are required.\n",
        ),
        (
            "prds/PRD-805-short-active.md",
            "---\nid: PRD-805\nkind: prd\nstatus: active\ntitle: Short active decision\n\
             slug: prd-short-active-evidence\ndepth: standard\n---\n\n\
             A short active PRD body.\n",
        ),
        (
            "evidence/EVID-805-support.md",
            "---\nid: EVID-805\nkind: evidence\nstatus: active\ntitle: Supporting evidence\n\
             slug: evid-short-active-support\ndepth: standard\nlinks:\n  - target: PRD-805\n    relation: informs\n---\n\n\
             verdict: supports\ncongruence_level: 3\nevidence_type: test\n",
        ),
        (
            "hypotheses/HYP-804-proposed.md",
            "---\nid: HYP-804\nkind: hypothesis\nstatus: draft\ntitle: Proposed hypothesis\n\
             slug: hyp-proposed-check\nhypothesis_state: inferred\ntier: intent\ndepth: standard\n---\n\n\
             ## Hypothesis\n\nThe selected release format preserves current client compatibility.\n\n\
             ## Lifecycle State\n\ninferred\n\n\
             ## Evidence For\n\nNo evidence has been collected yet; this is an initial compatibility hypothesis.\n\n\
             ## Evidence Against\n\nNo counterexample has been observed in the current client behavior.\n\n\
             ## How To Verify\n\nRun the compatibility checks against an existing client and compare the results with the prior release contract.\n\n\
             ## Source\n\nThe claim follows from the current release specification and the existing integration contract used by supported clients.\n",
        ),
    ];
    for fixture in paired(&artifacts).await {
        for (reference, expected_action) in [
            ("note-ready-check", "forgeplan activate note-ready-check"),
            (
                "prd-no-evidence-check",
                "forgeplan get prd-no-evidence-check",
            ),
            (
                "prd-active-no-evidence",
                "forgeplan get prd-active-no-evidence",
            ),
            ("hyp-proposed-check", "forgeplan get hyp-proposed-check"),
            (
                "prd-short-active-evidence",
                "forgeplan get prd-short-active-evidence",
            ),
        ] {
            let output = fixture.run(&["review", reference]);
            assert_code(&output, 0);
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                stdout.contains(&format!("Next: {expected_action}")),
                "{stdout}"
            );
            assert_eq!(stdout.matches("Next:").count(), 1);
            assert!(!stdout.contains("EVID-NNN"));
            if reference == "prd-active-no-evidence" {
                assert!(stdout.contains("Artifact status: active"), "{stdout}");
                assert!(
                    stdout.contains("No evidence linked — create evidence and link it"),
                    "{stdout}"
                );
                assert!(!stdout.to_lowercase().contains("before activating"));
                assert!(!stdout.contains("Ready to activate"));
            }
            if reference == "prd-short-active-evidence" {
                assert!(stdout.contains("Artifact status: active"), "{stdout}");
                assert!(stdout.contains("Body too short ("), "{stdout}");
                assert!(stdout.contains("chars, need 100+"), "{stdout}");
                assert!(!stdout.contains("No evidence linked"), "{stdout}");
                assert!(!stdout.to_lowercase().contains("activate"), "{stdout}");
            }
            if reference == "hyp-proposed-check" {
                assert!(stdout.contains("Review PASSED"), "{stdout}");
                assert!(
                    stdout.contains("Next: forgeplan get hyp-proposed-check"),
                    "{stdout}"
                );
                assert!(!stdout.to_lowercase().contains("activate"), "{stdout}");
            }
        }
    }
}

#[tokio::test]
async fn review_hint_uses_canonical_key_when_display_alias_is_contested() {
    let artifacts = [
        (
            "notes/NOTE-701-first.md",
            "---\nid: NOTE-701\nkind: note\nstatus: active\ntitle: First claimant\n\
             slug: note-first-claimant\ndepth: tactical\n---\n\n\
             ## Summary\n\nFirst claimant for a duplicated display id.\n",
        ),
        (
            "notes/NOTE-701-second.md",
            "---\nid: NOTE-701\nkind: note\nstatus: active\ntitle: Second claimant\n\
             slug: note-second-claimant\ndepth: tactical\n---\n\n\
             ## Summary\n\nSecond claimant for a duplicated display id.\n",
        ),
    ];
    for fixture in paired(&artifacts).await {
        let output = fixture.run(&["review", "note-first-claimant"]);
        assert_code(&output, 0);
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains("Next: forgeplan get note-first-claimant"),
            "{stdout}"
        );
        assert_eq!(stdout.matches("Next:").count(), 1);
    }
}

#[tokio::test]
async fn leaf_evidence_score_hints_match_on_both_workspace_layouts() {
    let artifacts = [
        (
            "evidence/EVID-101-refutes.md",
            "---\nid: EVID-101\nkind: evidence\nstatus: active\ntitle: Refuting evidence\n\
             slug: evid-refuting-leaf\ndepth: standard\n---\n\n\
             verdict: refutes\ncongruence_level: 3\nevidence_type: test\n",
            "EVID-101",
            0.0,
            None,
        ),
        (
            "evidence/EVID-102-cl0.md",
            "---\nid: EVID-102\nkind: evidence\nstatus: active\ntitle: CL0 evidence\n\
             slug: evid-cl0-leaf\ndepth: standard\n---\n\n\
             verdict: supports\ncongruence_level: 0\nevidence_type: test\n",
            "EVID-102",
            0.1,
            None,
        ),
        (
            "evidence/EVID-103-expired.md",
            "---\nid: EVID-103\nkind: evidence\nstatus: active\ntitle: Expired evidence\n\
             slug: evid-expired-leaf\ndepth: standard\nvalid_until: 2000-01-01\n---\n\n\
             verdict: supports\ncongruence_level: 3\nevidence_type: test\n",
            "EVID-103",
            0.1,
            None,
        ),
        (
            "evidence/EVID-104-incomplete.md",
            "---\nid: EVID-104\nkind: evidence\nstatus: active\ntitle: Incomplete evidence\n\
             slug: evid-incomplete-leaf\ndepth: standard\n---\n\n\
             congruence_level: 0\nevidence_type: test\n",
            "EVID-104",
            0.1,
            Some("forgeplan get evid-incomplete-leaf"),
        ),
    ];
    let sources: Vec<_> = artifacts
        .iter()
        .map(|(path, body, _, _, _)| (*path, *body))
        .collect();

    for fixture in paired(&sources).await {
        for (_, _, id, expected_score, expected_action) in &artifacts {
            let output = fixture.run(&["score", *id]);
            assert_code(&output, 0);
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                stdout.contains(&format!("R_eff = {expected_score:.2}")),
                "expected score {expected_score:.2} for {id}, got {stdout}"
            );
            assert!(!stdout.contains("Add evidence with `forgeplan new evidence`"));
            assert!(!stdout.contains("Add more FR checkboxes"));
            assert_eq!(
                stdout.contains("Next:"),
                expected_action.is_some(),
                "unexpected primary hint for {id}: {stdout}"
            );
            if let Some(action) = expected_action {
                assert!(stdout.contains(*action), "{id}: {stdout}");
            }

            let json = fixture.run(&["score", *id, "--json"]);
            assert_code(&json, 0);
            let value = payload(&json);
            let actual_score = value["r_eff"].as_f64().expect("numeric R_eff");
            assert!(
                (actual_score - expected_score).abs() < 1e-12,
                "{id}: expected {expected_score}, got {actual_score}"
            );
            assert_eq!(value["_next_action"].as_str(), *expected_action, "{id}");
        }
    }
}

#[tokio::test]
async fn evidence_less_prd_score_uses_canonical_primary_action() {
    let source = (
        "prds/PRD-811-evidence-less.md",
        "---\nid: PRD-811\nkind: prd\nstatus: draft\ntitle: Evidence-less decision\n\
         slug: prd-evidence-less-score\ndepth: standard\n---\n\n\
         ## Problem\n\nA release needs a documented format decision.\n\n\
         ## Goals\n\nChoose a format that preserves compatibility with current clients.\n\n\
         ## Non-Goals\n\nDo not change the client integration protocol.\n\n\
         ## Target Users\n\nRelease engineers maintaining existing integrations.\n\n\
         ## Functional Requirements\n\n| ID | Category | Priority | Requirement | Journey |\n\
         |----|----------|----------|-------------|---------|\n\
         | FR-001 | Core | Must | Preserve existing client compatibility | Release |\n\n\
         ## Implementation Phases\n\n- [ ] **1.1** Verify compatibility\n\n\
         ## Related Artifacts\n\nNo related artifacts are required.\n",
    );
    for fixture in paired(&[source]).await {
        let validation = fixture.run(&["validate", "prd-evidence-less-score"]);
        assert_code(&validation, 0);

        let text = fixture.run(&["score", "prd-evidence-less-score"]);
        assert_code(&text, 0);
        let stdout = String::from_utf8_lossy(&text.stdout);
        assert!(
            stdout.contains("Next: forgeplan get prd-evidence-less-score"),
            "{stdout}"
        );
        assert!(!stdout.contains("EVID-NNN"));

        let json = fixture.run(&["score", "prd-evidence-less-score", "--json"]);
        assert_code(&json, 0);
        let value = payload(&json);
        assert_eq!(value["r_eff"].as_f64(), Some(0.0));
        assert_eq!(
            value["_next_action"],
            "forgeplan get prd-evidence-less-score"
        );
        assert!(!value["_next_action"].as_str().unwrap().contains("EVID-NNN"));
    }
}

#[tokio::test]
async fn validation_resolves_links_by_canonical_identity_without_hiding_missing_edges() {
    let fixtures = paired(VALIDATION_ARTIFACTS).await;
    for fixture in &fixtures {
        let selected = payload(&fixture.run(&["validate", "NOTE-001", "--json"]));
        let finding = selected["results"][0]["findings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|finding| finding["rule_id"] == "body-links-drift")
            .expect("the existing, truly missing outgoing edge remains visible");
        let message = finding["message"].as_str().unwrap();
        assert!(message.contains("NOTE-003"), "{message}");
        assert!(!message.contains("NOTE-001"), "{message}");
        assert!(!message.contains("NOTE-002"), "{message}");
        assert!(!message.contains("FR-1"), "{message}");
        assert!(!message.contains("I-3"), "{message}");
        assert!(
            message.contains("Suggested command: `forgeplan link note-linked-check NOTE-003"),
            "{message}"
        );

        let all = payload(&fixture.run(&["validate", "--json"]));
        let selected_result = all["results"]
            .as_array()
            .unwrap()
            .iter()
            .find(|result| result["id"] == "NOTE-001")
            .unwrap();
        let finding = selected_result["findings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|finding| finding["rule_id"] == "body-links-drift")
            .expect("all-artifact validation uses the same captured relation view");
        let message = finding["message"].as_str().unwrap();
        assert!(message.contains("NOTE-003"), "{message}");
        assert!(!message.contains("NOTE-001"), "{message}");
        assert!(!message.contains("NOTE-002"), "{message}");
        assert!(!message.contains("FR-1"), "{message}");
        assert!(!message.contains("I-3"), "{message}");
        assert!(
            message.contains("Suggested command: `forgeplan link note-linked-check NOTE-003"),
            "{message}"
        );

        let context = fixture.run(&["context", "NOTE-001", "--json"]);
        assert_code(&context, 0);
        let context = payload(&context);
        assert_eq!(context["validation"]["should_warnings"], 1, "{context}");
        fixture.assert_read_only();
    }
}

#[tokio::test]
async fn validation_must_findings_fail_with_existing_json_severities() {
    let fixtures = paired(VALIDATION_ARTIFACTS).await;
    for fixture in &fixtures {
        let out = fixture.run(&["validate", "prd-broken-check", "--json"]);
        assert_code(&out, 1);
        let value = payload(&out);
        assert_eq!(result_ids(&value), ["PRD-004"]);
        let result = &value["results"][0];
        assert_eq!(result["passed"], false);
        assert_eq!(result["kind"], "Prd");
        assert_eq!(result["depth"], "Deep");
        assert!(result["errors"].as_u64().unwrap() > 0);
        assert!(result["warnings"].as_u64().unwrap() > 0);
        assert_finding(result, "prd-problem-exists", "Must");
        assert_finding(result, "body-links-drift", "Should");

        let out = fixture.run(&["validate", "PRD-004"]);
        assert_code(&out, 1);
        assert_eq!(SessionState::load(&fixture.workspace()).phase, Phase::Idle);
        fixture.assert_read_only();
    }
}

#[tokio::test]
async fn validate_all_includes_drafts_and_ci_selects_active_and_stale_only() {
    let fixtures = paired(VALIDATION_ARTIFACTS).await;
    for fixture in &fixtures {
        let out = fixture.run(&["validate", "--json"]);
        assert_code(&out, 1);
        let value = payload(&out);
        assert_eq!(
            result_ids(&value),
            ["NOTE-00005", "NOTE-001", "NOTE-002", "NOTE-003", "PRD-004"]
        );
        let out = fixture.run(&["validate"]);
        assert_code(&out, 1);
        assert!(String::from_utf8_lossy(&out.stdout).contains("Summary: 5 artifact(s)"));

        let out = fixture.run(&["validate", "--ci", "--json"]);
        assert_code(&out, 0);
        let value = payload(&out);
        assert_eq!(result_ids(&value), ["NOTE-001", "NOTE-002"]);
        assert_eq!(SessionState::load(&fixture.workspace()).phase, Phase::Idle);
        fixture.assert_read_only();
    }
}

#[tokio::test]
async fn ci_failures_report_selected_active_and_stale_artifacts_and_exit_one() {
    let fixtures = paired(CI_FAILURE_ARTIFACTS).await;
    for fixture in &fixtures {
        let out = fixture.run(&["validate", "--ci", "--json"]);
        assert_code(&out, 1);
        let (value, suffix) = ci_payload(&out);
        assert_eq!(result_ids(&value), ["RFC-006", "RFC-007"]);
        assert!(
            value["results"]
                .as_array()
                .unwrap()
                .iter()
                .all(|r| r["passed"] == false)
        );
        assert_finding(&value["results"][0], "rfc-summary", "Must");
        assert!(suffix.is_empty());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("CI FAILED") && stderr.contains("in 2 artifact(s)"));
        assert_eq!(SessionState::load(&fixture.workspace()).phase, Phase::Idle);
        fixture.assert_read_only();
    }
}

#[tokio::test]
async fn an_explicit_ci_target_still_validates_a_draft_and_advances_only_on_pass() {
    let fixtures = paired(VALIDATION_ARTIFACTS).await;
    for fixture in &fixtures {
        let out = fixture.run(&["validate", "PRD-004", "--ci", "--json"]);
        assert_code(&out, 1);
        let (value, suffix) = ci_payload(&out);
        assert_eq!(result_ids(&value), ["PRD-004"]);
        assert!(suffix.is_empty());
        assert!(String::from_utf8_lossy(&out.stderr).contains("in 1 artifact(s)"));
        assert_eq!(SessionState::load(&fixture.workspace()).phase, Phase::Idle);

        let out = fixture.run(&["validate", "NOTE-003", "--ci", "--json"]);
        assert_code(&out, 0);
        let value = payload(&out);
        assert_eq!(result_ids(&value), ["NOTE-003"]);
        assert_finding(&value["results"][0], "no-placeholders", "Should");
        assert_eq!(value["results"][0]["passed"], true);
        assert_eq!(
            SessionState::load(&fixture.workspace()).phase,
            Phase::Coding
        );
        fixture.assert_read_only();
    }
}

#[tokio::test]
async fn adversarial_findings_keep_should_and_could_severities_without_hiding_must_errors() {
    let fixtures = paired(VALIDATION_ARTIFACTS).await;
    for (reference, code, rule, severity) in [
        ("PRD-004", 1, "adversarial-no-risks", "Should"),
        ("NOTE-003", 0, "adversarial-vague", "Should"),
        ("NOTE-001", 0, "adversarial-too-clean", "Could"),
    ] {
        for fixture in &fixtures {
            let out = fixture.run(&["validate", reference, "--adversarial", "--json"]);
            assert_code(&out, code);
            let value = payload(&out);
            assert_eq!(result_ids(&value), [reference]);
            assert_finding(&value["results"][0], rule, severity);
            if code == 1 {
                assert_finding(&value["results"][0], "prd-problem-exists", "Must");
            }
            fixture.assert_read_only();
        }
    }
}

#[tokio::test]
async fn a_missing_validation_target_exits_with_not_found_status() {
    for fixture in paired(VALIDATION_ARTIFACTS).await {
        let out = fixture.run(&["validate", "note-does-not-exist", "--json"]);
        assert_code(&out, 3);
        // P3 envelope: failed --json may emit {"ok":false,…} on stdout.
        if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&out.stdout) {
            assert_eq!(v["ok"], false);
        }
        assert_eq!(SessionState::load(&fixture.workspace()).phase, Phase::Idle);
        fixture.assert_read_only();
    }
}

#[tokio::test]
async fn empty_workspaces_return_json_and_missing_selectors_fail() {
    for fixture in paired(&[]).await {
        for args in [
            vec!["validate", "--json"],
            vec!["validate", "--ci", "--json"],
        ] {
            let out = fixture.run(&args);
            assert_code(&out, 0);
            let value = payload(&out);
            assert!(value["results"].as_array().unwrap().is_empty());
        }
        let out = fixture.run(&["validate", "NOTE-999", "--json"]);
        assert_code(&out, 3);
        // P3 envelope: failed --json may emit {"ok":false,…} on stdout.
        if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&out.stdout) {
            assert_eq!(v["ok"], false);
        }
        let out = fixture.run(&["gaps"]);
        assert_code(&out, 0);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("No pipeline gaps found."));
        assert_eq!(SessionState::load(&fixture.workspace()).phase, Phase::Idle);
        fixture.assert_read_only();
    }
}

#[tokio::test]
async fn ci_with_only_a_draft_keeps_its_zero_selected_summary_without_advancing_session() {
    for fixture in paired(&VALIDATION_ARTIFACTS[3..4]).await {
        let out = fixture.run(&["validate", "--ci", "--json"]);
        assert_code(&out, 0);
        let value = payload(&out);
        assert!(result_ids(&value).is_empty());
        assert_eq!(SessionState::load(&fixture.workspace()).phase, Phase::Idle);
        fixture.assert_read_only();
    }
}

fn gap_entries(stdout: &str) -> Vec<(String, String)> {
    let mut severity = None;
    let mut entries = Vec::new();
    for line in stdout.lines() {
        match line.trim() {
            "MUST:" => severity = Some("MUST"),
            "SHOULD:" => severity = Some("SHOULD"),
            "COULD:" => severity = Some("COULD"),
            _ => {
                let mut words = line.split_whitespace();
                if matches!(words.next(), Some("!" | "~" | "?")) {
                    let id = words.next().expect("gap artifact id");
                    entries.push((
                        severity.expect("gap severity group").to_string(),
                        id.to_string(),
                    ));
                }
            }
        }
    }
    entries
}

#[tokio::test]
async fn gaps_keep_nonempty_depth_evidence_terminal_and_orphan_results_in_severity_order() {
    let fixtures = paired(GAP_ARTIFACTS).await;
    let expected: Vec<_> = [
        ("MUST", "PRD-101"),
        ("MUST", "PRD-101"),
        ("MUST", "RFC-103"),
        ("SHOULD", "PRD-101"),
        ("SHOULD", "PRD-101"),
        ("SHOULD", "RFC-102"),
        ("COULD", "PRD-101"),
        ("COULD", "PRD-106"),
    ]
    .into_iter()
    .map(|(severity, id)| (severity.to_string(), id.to_string()))
    .collect();
    for fixture in &fixtures {
        let out = fixture.run(&["gaps"]);
        assert_code(&out, 0);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(gap_entries(&stdout), expected);
        assert!(
            stdout.contains("3 MUST") && stdout.contains("3 SHOULD") && stdout.contains("2 COULD")
        );
        assert!(
            stdout.contains("no linked RFC")
                && stdout.contains("no linked Spec")
                && stdout.contains("no linked ADR")
        );
        assert!(stdout.contains("RFC-102 active but R_eff=0.00 (weak evidence)"));
        assert!(stdout.contains("RFC-103 active but R_eff=0 (no evidence)"));
        assert!(
            !stdout.contains("PRD-104")
                && !stdout.contains("RFC-105")
                && !stdout.contains("NOTE-107")
        );
        fixture.assert_read_only();
    }
}

#[tokio::test]
async fn a_nonempty_compliant_pipeline_reports_no_gaps() {
    for fixture in paired(&GAP_ARTIFACTS[5..8]).await {
        let out = fixture.run(&["gaps"]);
        assert_code(&out, 0);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("No pipeline gaps found."));
        fixture.assert_read_only();
    }
}

#[tokio::test]
async fn malformed_current_is_an_error_not_empty_validation_or_no_gaps_success() {
    let fixture = fixture(true, VALIDATION_ARTIFACTS).await;
    let pointer = fixture.workspace().join("lance/CURRENT.json");
    std::fs::write(&pointer, "{ not json").unwrap();
    for args in [
        vec!["validate", "NOTE-001", "--json"],
        vec!["validate", "--json"],
        vec!["validate", "--ci", "--json"],
        vec!["gaps"],
    ] {
        let out = fixture.run(&args);
        assert_code(&out, 1);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            !stdout.contains("No artifacts found.") && !stdout.contains("No pipeline gaps found.")
        );
        assert!(!stdout.contains("CI PASSED") && !out.stderr.is_empty());
        assert_eq!(std::fs::read(&pointer).unwrap(), b"{ not json");
        assert_eq!(table_names(&fixture.workspace()), fixture.tables);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn an_unreadable_captured_source_is_not_ignored_by_validation_or_gaps() {
    use std::os::unix::fs::symlink;

    let fixture = fixture(true, VALIDATION_ARTIFACTS).await;
    let path = fixture.workspace().join("notes/NOTE-999-loop.md");
    symlink("NOTE-999-loop.md", &path).unwrap();
    for args in [vec!["validate", "--json"], vec!["gaps"]] {
        let out = fixture.run(&args);
        assert_code(&out, 1);
        assert!(!out.stderr.is_empty());
        assert!(!String::from_utf8_lossy(&out.stdout).contains("No artifacts found."));
        fixture.assert_read_only();
    }
}
