//! Title safety at the CLI boundary. Updates reject unsafe input; search
//! sanitizes titles from canonical documents for the terminal but preserves
//! the stored text in JSON.

use assert_cmd::Command;
use tempfile::TempDir;

fn forgeplan() -> Command {
    let mut command =
        Command::cargo_bin("forgeplan").expect("forgeplan binary built by cargo test");
    command.env_remove("FORGEPLAN_JSON");
    command
}

fn init_fixture() -> TempDir {
    let tmp = TempDir::new().unwrap();
    forgeplan()
        .args(["init", "-y"])
        .current_dir(tmp.path())
        .assert()
        .success();
    tmp
}

/// Extract first id with given prefix from the workspace's artifact dir.
/// Mirrors helper in `cli_health_sanitize_test.rs`.
fn first_id_with_prefix(ws: &std::path::Path, subdir: &str, prefix: &str) -> String {
    let dir = ws.join(".forgeplan").join(subdir);
    // The file is named after the document's canonical key (ADR-030), so the
    // display id is read from the frontmatter the document declares.
    let mut ids: Vec<String> = Vec::new();
    for entry in std::fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("read_dir({}) failed: {e}", dir.display()))
        .filter_map(|e| e.ok())
    {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("md") {
            continue;
        }
        let text = std::fs::read_to_string(&path).expect("read the document");
        for line in text.lines().take(12) {
            let Some(value) = line.strip_prefix("id: ") else {
                continue;
            };
            let id = value
                .trim()
                .trim_matches('"')
                .trim_matches('\'')
                .to_string();
            if id.starts_with(prefix) {
                ids.push(id);
            }
            break;
        }
    }
    ids.sort();
    ids.first()
        .unwrap_or_else(|| panic!("no {prefix}* document in {}", dir.display()))
        .clone()
}

/// `forgeplan update --title <ANSI>` MUST reject control characters and
/// BIDI overrides at the input gate (validate_title in forgeplan-core).
/// Pre-Wave-9 SEC-C1, this path bypassed validation — an attacker could
/// plant a Trojan Source title that downstream CLI commands then rendered
/// raw. Now the gate fires before any artifact mutation lands.
///
/// Payload classes validate_title currently rejects (Wave 9 TIER 1 scope):
///   - ANSI escape sequences (ESC = U+001B, control class)
///   - Newline / carriage return / tab (control class)
///   - Bell, NUL, etc. (control class)
///   - BIDI override codepoints (U+202A..U+202E, U+2066..U+2069)
///
/// Not rejected by validate_title today (Cf "format" class, deferred to
/// v0.32.0 hardening — invisible chars are lower CVE class than control):
///   - Zero-width chars (U+200B..U+200F, U+FEFF, U+2060..U+2064)
///
/// Output sanitization is tested separately with a canonical-file fixture.
#[test]
fn update_title_rejects_adversarial_payloads_at_input_gate() {
    let tmp = init_fixture();
    forgeplan()
        .args(["new", "prd", "Innocent placeholder"])
        .current_dir(tmp.path())
        .assert()
        .success();
    let id = first_id_with_prefix(tmp.path(), "prds", "PRD-");

    // Each payload MUST be rejected — control class (`is_control()`) and
    // BIDI override class (explicit codepoint range check).
    let payloads: &[&str] = &[
        "\x1b[2Jpwn\x1b[H",         // ANSI clear  (control U+001B)
        "\u{202E}reversed\u{202C}", // bidi override + pop
        "\x07alert",                // bell (control U+0007)
        "foo\nbar",                 // newline injection (control U+000A)
        "tab\there",                // tab injection (control U+0009)
    ];

    for payload in payloads {
        let out = forgeplan()
            .args(["update", &id, "--title", payload])
            .current_dir(tmp.path())
            .output()
            .expect("spawn update");
        assert!(
            !out.status.success(),
            "update --title with adversarial payload {:?} must be REJECTED — got exit 0",
            payload
        );
        let stderr = String::from_utf8_lossy(&out.stderr).to_lowercase();
        assert!(
            stderr.contains("control") || stderr.contains("bidi"),
            "rejection stderr must name the issue for operator clarity; got: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn keyword_and_smart_search_sanitize_terminal_titles_but_preserve_json() {
    let tmp = init_fixture();
    let home = TempDir::new().unwrap();
    let title = "Search in\u{200B}vis\u{FEFF}ible title";
    std::fs::write(
        tmp.path().join(".forgeplan/prds/prd-title-safety.md"),
        format!(
            "---\nid: PRD-001\nslug: prd-title-safety\nkind: prd\nstatus: draft\n\
             title: {title}\n---\n\nSanitizationNeedle\n"
        ),
    )
    .unwrap();

    for (flag, mode) in [("--keyword", "keyword"), ("--no-expand", "smart")] {
        let search = |json: bool| {
            let mut command = forgeplan();
            command
                .args(["search", "SanitizationNeedle", flag])
                .current_dir(tmp.path())
                .env("HOME", home.path())
                .env("USERPROFILE", home.path())
                .env("XDG_DATA_HOME", home.path())
                .env("FORGEPLAN_MODEL_CACHE", home.path().join("models"))
                .env("HF_HUB_OFFLINE", "1")
                .env("NO_COLOR", "1");
            if json {
                command.arg("--json");
            }
            let output = command.output().unwrap();
            assert!(
                output.status.success(),
                "{mode} search: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap()
        };
        let text = search(false);
        assert!(text.contains("\"Search invisible title\""), "{text}");
        assert!(!text.contains(['\u{200B}', '\u{FEFF}']), "{text}");

        let json: serde_json::Value = serde_json::from_str(&search(true)).unwrap();
        let results = json["results"].as_array().unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["id"], "PRD-001");
        assert_eq!(results[0]["canonical_key"], "prd-title-safety");
        assert_eq!(results[0]["mode"], mode);
        assert_eq!(results[0]["title"], title);
    }
}
