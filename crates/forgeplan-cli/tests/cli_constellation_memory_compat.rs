//! Memory artifacts keep the same CLI contract on both index layouts.
//! Reads exercise the binary and real canonical files, never a legacy-store
//! fallback on a Constellation-owned workspace.

use std::path::PathBuf;
use std::process::Output;

use assert_cmd::Command;
use serde_json::{Value, json};
use tempfile::TempDir;

const AUTHOR: &str = "Ada Lovelace <ada@example.invalid>";
const ALPHA: &str = "MEM-001";
const BETA: &str = "MEM-002";
const GAMMA: &str = "MEM-003";

struct Workspace {
    _temp: TempDir,
    root: PathBuf,
    home: PathBuf,
}

impl Workspace {
    fn new(migrated: bool) -> Self {
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("project");
        let home = temp.path().join("home");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let workspace = Self {
            _temp: temp,
            root,
            home,
        };
        workspace.ok(&["init", "-y"]);
        if migrated {
            workspace.migrate();
        }
        workspace
    }

    fn output(&self, args: &[&str]) -> Output {
        Command::cargo_bin("forgeplan")
            .unwrap()
            .args(args)
            .current_dir(&self.root)
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("XDG_DATA_HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.home)
            .env("XDG_CACHE_HOME", &self.home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Ada Lovelace")
            .env("GIT_AUTHOR_EMAIL", "ada@example.invalid")
            .env("NO_COLOR", "1")
            .env("CLICOLOR", "0")
            .output()
            .unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let output = self.output(args);
        assert!(
            output.status.success(),
            "forgeplan {args:?} failed: {}\nstdout: {}",
            String::from_utf8_lossy(&output.stderr),
            String::from_utf8_lossy(&output.stdout)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        let output = self.ok(args);
        serde_json::from_str(&output).unwrap_or_else(|error| {
            panic!("forgeplan {args:?} emitted invalid JSON: {error}: {output}")
        })
    }

    fn ws(&self) -> PathBuf {
        self.root.join(".forgeplan")
    }

    fn migrate(&self) {
        self.ok(&["index"]);
        assert!(self.ws().join("lance/CURRENT.json").is_file());
        assert!(!self.ws().join("lance/artifacts.lance").exists());
        assert!(!self.ws().join("lance/relations.lance").exists());
    }

    fn write(&self, relative: &str, content: &str) -> PathBuf {
        let path = self.ws().join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, content).unwrap();
        path
    }

    fn populated(migrated: bool) -> Self {
        let workspace = Self::new(false);
        workspace.ok(&[
            "remember",
            "Alpha PostgreSQL BodyNeedle",
            "--category",
            "convention",
        ]);
        workspace.ok(&["remember", "Beta SQLite BodyNeedle", "--category", "fact"]);
        workspace.ok(&["remember", "Gamma read-only", "--category", "insight"]);
        // A matching title in another kind must not leak into memory results.
        workspace.ok(&["new", "note", "BodyNeedle note"]);
        if migrated {
            workspace.migrate();
        }
        workspace
    }
}

fn table_inventory(workspace: &Workspace) -> Vec<String> {
    let mut names: Vec<_> = std::fs::read_dir(workspace.ws().join("lance"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn read_state(workspace: &Workspace) -> (Option<Vec<u8>>, Vec<String>) {
    let current = workspace.ws().join("lance/CURRENT.json");
    let current = match std::fs::read(current) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => panic!("could not read CURRENT.json: {error}"),
    };
    (current, table_inventory(workspace))
}
type MemoryDocumentSnapshot = Vec<(String, Vec<u8>)>;
type MemoryLayoutSnapshot = Option<(Option<Vec<u8>>, Vec<String>)>;
type AllocationStateSnapshot = (
    MemoryDocumentSnapshot,
    Option<Vec<u8>>,
    MemoryLayoutSnapshot,
);

fn read_allocation_state(workspace: &Workspace) -> AllocationStateSnapshot {
    let memory_dir = workspace.ws().join("memory");
    let mut documents = Vec::new();
    if memory_dir.exists() {
        for entry in std::fs::read_dir(memory_dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|ext| ext == "md") {
                documents.push((
                    path.file_name().unwrap().to_string_lossy().into_owned(),
                    std::fs::read(path).unwrap(),
                ));
            }
        }
        documents.sort_by(|left, right| left.0.cmp(&right.0));
    }
    let ledger = match std::fs::read(workspace.ws().join("id-MEM.json")) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => panic!("could not read memory ledger: {error}"),
    };
    let lance_dir = workspace.ws().join("lance");
    let layout = if lance_dir.exists() {
        let current = match std::fs::read(lance_dir.join("CURRENT.json")) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => panic!("could not read CURRENT.json: {error}"),
        };
        let mut inventory: Vec<_> = std::fs::read_dir(lance_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        inventory.sort();
        Some((current, inventory))
    } else {
        None
    };
    (documents, ledger, layout)
}

fn assert_migrated_reads_unchanged(workspace: &Workspace, before: &(Option<Vec<u8>>, Vec<String>)) {
    if before.0.is_some() {
        assert_eq!(read_state(workspace), *before);
        // Evidence/history may already exist from init; the exact inventory
        // comparison above catches resurrection without rejecting that baseline.
        assert!(!workspace.ws().join("lance/artifacts.lance").exists());
        assert!(!workspace.ws().join("lance/relations.lance").exists());
    }
}

fn assert_empty_recall(payload: &Value) {
    assert_eq!(payload["memories"], json!([]));
}

fn assert_memory_fields(memory: &Value) {
    let mut keys: Vec<_> = memory
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(keys, ["author", "category", "created_at", "id", "text"]);
    assert!(memory["created_at"].is_string());
}

fn without_timestamp(mut payload: Value) -> Value {
    for memory in payload["memories"].as_array_mut().unwrap() {
        memory.as_object_mut().unwrap().remove("created_at");
    }
    payload.as_object_mut().unwrap().remove("_next_action");
    payload
}

fn memory_ids(payload: &Value) -> Vec<&str> {
    payload["memories"]
        .as_array()
        .unwrap()
        .iter()
        .map(|memory| memory["id"].as_str().unwrap())
        .collect()
}

#[test]
fn empty_memory_reads_remain_empty_on_both_layouts() {
    for migrated in [false, true] {
        let workspace = Workspace::new(migrated);
        let before = read_state(&workspace);
        assert_empty_recall(&workspace.json(&["recall", "--json"]));
        workspace.ok(&["recall"]);
        workspace.ok(&["remember", "--list"]);
        assert_migrated_reads_unchanged(&workspace, &before);
    }
}

#[test]
fn recall_preserves_query_category_provenance_and_limit_contracts_on_both_layouts() {
    for migrated in [false, true] {
        let workspace = Workspace::populated(migrated);
        let before = read_state(&workspace);
        let convention =
            workspace.json(&["recall", "pOsTgReSqL", "--category", "CoNvEnTiOn", "--json"]);
        assert_memory_fields(&convention["memories"][0]);
        assert_eq!(
            without_timestamp(convention),
            json!({
                "memories": [{
                    "id": ALPHA,
                    "category": "convention",
                    "author": AUTHOR,
                    "text": "Alpha PostgreSQL BodyNeedle",
                }],
            })
        );
        let matches = workspace.json(&["recall", "bOdYnEeDlE", "--json"]);
        let mut ids = memory_ids(&matches);
        ids.sort_unstable();
        assert_eq!(ids, [ALPHA, BETA]);
        for memory in matches["memories"].as_array().unwrap() {
            assert_memory_fields(memory);
            assert_eq!(memory["author"], AUTHOR);
        }
        // Filtering precedes truncation, and the default category is not a
        // wildcard. These combinations must still select the same one memory.
        let limited = workspace.json(&[
            "recall",
            "bodyneedle",
            "--category",
            "FACT",
            "--limit",
            "1",
            "--json",
        ]);
        assert_eq!(memory_ids(&limited), [BETA]);
        assert_empty_recall(&workspace.json(&[
            "recall",
            "postgresql",
            "--category",
            "fact",
            "--json",
        ]));
        assert_empty_recall(&workspace.json(&["recall", "--category", "missing", "--json"]));
        assert_empty_recall(&workspace.json(&["recall", "--limit", "0", "--json"]));
        assert_eq!(
            workspace.json(&["recall", "--limit", "1", "--json"])["memories"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        if !migrated {
            let newest = workspace.json(&["recall", "--json"]);
            assert_eq!(memory_ids(&newest), [GAMMA, BETA, ALPHA]);
            for memory in newest["memories"].as_array().unwrap() {
                chrono::DateTime::parse_from_rfc3339(memory["created_at"].as_str().unwrap())
                    .expect("legacy creation timestamps remain available");
            }
        }
        assert_migrated_reads_unchanged(&workspace, &before);
    }
}

#[test]
fn remember_listing_keeps_id_order_columns_counts_and_author_shortening() {
    for migrated in [false, true] {
        let workspace = Workspace::populated(migrated);
        let before = read_state(&workspace);
        let listed = workspace.ok(&["remember", "--list"]);
        for column in ["ID", "Category", "Author", "Created", "Text"] {
            assert!(listed.lines().next().unwrap().contains(column), "{listed}");
        }
        let rows: Vec<_> = listed
            .lines()
            .filter(|line| line.starts_with("MEM-"))
            .collect();
        assert_eq!(rows.len(), 3, "{listed}");
        for (row, (id, category, text)) in rows.iter().zip([
            (ALPHA, "convention", "Alpha PostgreSQL BodyNeedle"),
            (BETA, "fact", "Beta SQLite BodyNeedle"),
            (GAMMA, "insight", "Gamma read-only"),
        ]) {
            assert!(row.starts_with(id), "{row}");
            assert!(row.contains(category), "{row}");
            assert!(row.contains("Ada Lovelace"), "{row}");
            assert!(row.ends_with(text), "{row}");
        }
        assert!(!listed.contains("ada@example.invalid"), "{listed}");
        assert!(!listed.contains("BodyNeedle note"), "{listed}");
        assert!(listed.contains("3 memory(ies) total"), "{listed}");
        let recalled = workspace.ok(&["recall", "postgresql"]);
        assert!(recalled.contains("[convention]"), "{recalled}");
        assert!(recalled.contains("Ada Lovelace"), "{recalled}");
        assert!(!recalled.contains("ada@example.invalid"), "{recalled}");
        assert_migrated_reads_unchanged(&workspace, &before);
    }
}

#[test]
fn remember_recall_forget_round_trip_keeps_literal_body_and_consumer_fields() {
    use forgeplan_core::artifact::{frontmatter::parse_frontmatter, identity_repair::sha256_hex};
    use forgeplan_core::constellation::storage;

    for migrated in [false, true] {
        let workspace = Workspace::new(migrated);
        let index = workspace.ws().join("lance");
        let published = || {
            let current = storage::read_current(&index).unwrap().unwrap();
            storage::read_manifest(&index, &current).unwrap()
        };
        // This fixture has no semantic grant for mutation-time reconciliation.
        // For a managed layout, recall must publish the changed canonical files.
        let text = "literal body round trip\n\nUnicode café tail  \n";
        workspace.ok(&["remember", text, "--category", "procedure"]);
        let before_recall = read_state(&workspace);
        let recalled = workspace.json(&["recall", "--json"]);
        assert_eq!(recalled["memories"].as_array().unwrap().len(), 1);
        let id = recalled["memories"][0]["id"].as_str().unwrap();
        assert!(id.starts_with("MEM-"), "{id}");
        let files: Vec<_> = std::fs::read_dir(workspace.ws().join("memory"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|extension| extension == "md"))
            .collect();
        assert_eq!(files.len(), 1);
        let canonical = std::fs::read_to_string(&files[0]).unwrap();
        // The supplied body is preserved byte for byte (creation no longer
        // appends a newline of its own), so the file ENDS with it.
        assert!(canonical.ends_with(text), "{canonical:?}");
        let (frontmatter, _) = parse_frontmatter(&canonical).unwrap();
        let created_at = frontmatter
            .get("created_at")
            .or_else(|| frontmatter.get("created"))
            .and_then(|value| value.as_str())
            .expect("remember records creation time in its source");
        assert_eq!(recalled["memories"][0]["created_at"], created_at);

        let before = read_state(&workspace);
        if migrated {
            assert_ne!(
                before.0, before_recall.0,
                "recall did not publish the memory"
            );
            let manifest = published();
            assert_eq!(manifest.source_entries.len(), 1);
            let entry = &manifest.source_entries[0];
            assert_eq!(entry.canonical_key, frontmatter["slug"].as_str().unwrap());
            assert_eq!(entry.source_digest, sha256_hex(canonical.as_bytes()));
        } else {
            assert_eq!(before, before_recall);
        }
        let recalled = workspace.json(&["recall", "cAfÉ", "--category", "PROCEDURE", "--json"]);
        assert_memory_fields(&recalled["memories"][0]);
        assert_eq!(recalled["memories"][0]["created_at"], created_at);
        assert_eq!(
            without_timestamp(recalled),
            json!({
                "memories": [{
                    "id": id,
                    "category": "procedure",
                    "author": AUTHOR,
                    "text": "literal body round trip  Unicode café tail",
                }],
            })
        );
        let listed = workspace.ok(&["remember", "--list"]);
        assert!(listed.contains(id), "{listed}");
        assert!(listed.contains("procedure"), "{listed}");
        let fetched = workspace.json(&["get", id, "--json"]);
        assert_eq!(fetched["id"], id);
        assert_eq!(fetched["kind"], "memory");
        assert_eq!(fetched["author"], AUTHOR);
        assert_eq!(fetched["created_at"], created_at);
        let fetched_body = fetched["body"].as_str().unwrap();
        let logical_body = if fetched_body.starts_with("---") {
            forgeplan_core::artifact::frontmatter::parse_frontmatter(fetched_body)
                .unwrap()
                .1
        } else {
            fetched_body.to_owned()
        };
        assert_eq!(logical_body, text);
        assert_eq!(std::fs::read_to_string(&files[0]).unwrap(), canonical);
        assert_eq!(read_state(&workspace), before);

        workspace.ok(&["remember", "--forget", id]);
        assert!(
            !files[0].exists(),
            "forget left the canonical memory behind"
        );
        let after_forget = read_state(&workspace);
        assert_empty_recall(&workspace.json(&["recall", "--json"]));
        let after_recall = read_state(&workspace);
        if migrated {
            assert_ne!(
                after_recall.0, after_forget.0,
                "recall did not publish deletion"
            );
            assert!(published().source_entries.is_empty());
        } else {
            assert_eq!(after_recall, after_forget);
        }
        workspace.ok(&["remember", "--list"]);
        if migrated {
            assert_migrated_reads_unchanged(&workspace, &after_recall);
        } else {
            assert_eq!(read_state(&workspace), after_recall);
        }
    }
}

#[test]
fn absent_category_author_and_legacy_timestamp_are_not_fabricated() {
    for migrated in [false, true] {
        let workspace = Workspace::new(false);
        let source = "---\nid: mem-anonymous\nkind: memory\nstatus: deprecated\n\
                      depth: tactical\ntitle: Anonymous memory\n---\n\nAnonymous   café memory.\n";
        let path = workspace.write("memory/mem-anonymous-anonymous-memory.md", source);
        let reindexed = workspace.ok(&["reindex"]);
        assert!(!reindexed.contains("create failed"), "{reindexed}");
        if migrated {
            workspace.migrate();
        }
        let before = read_state(&workspace);
        let recalled = workspace.json(&["recall", "anonymous", "--json"]);
        assert_eq!(memory_ids(&recalled), ["mem-anonymous"]);
        let memory = &recalled["memories"][0];
        assert_memory_fields(memory);
        assert_eq!(memory["author"], Value::Null);
        assert_eq!(memory["category"], "fact");
        assert_eq!(memory["text"], "Anonymous   café memory.");
        // Reindex creates a projection row, not a document creation date.
        // Both layouts read the file, which has no creation date.
        assert_eq!(memory["created_at"], "");
        let fetched = workspace.json(&["get", "mem-anonymous", "--json"]);
        assert_eq!(fetched["created_at"], "");
        assert_eq!(fetched["body"], "Anonymous   café memory.\n");
        // Display defaults do not change the existing explicit-category filter.
        assert_empty_recall(&workspace.json(&["recall", "--category", "fact", "--json"]));
        let listed = workspace.ok(&["remember", "--list"]);
        let row = listed
            .lines()
            .find(|line| line.starts_with("mem-anonymous"))
            .unwrap();
        assert!(row.contains("fact"), "{listed}");
        assert!(row.split_whitespace().any(|cell| cell == "-"), "{listed}");
        assert!(row.ends_with("Anonymous   café memory."), "{listed}");
        assert_eq!(std::fs::read_to_string(path).unwrap(), source);
        assert_eq!(read_state(&workspace), before);
    }
}

#[test]
fn captured_reads_sort_source_dates_and_observe_live_body_via_lazy_republish() {
    let workspace = Workspace::new(true);
    let generation = |current: &Option<Vec<u8>>| {
        let current = current.as_deref().expect("managed CURRENT.json is missing");
        serde_json::from_slice::<forgeplan_core::constellation::manifest::CurrentDescriptor>(
            current,
        )
        .expect("managed CURRENT.json must contain a valid descriptor")
        .generation_id
    };
    let source = |id: &str, date: Option<&str>, text: &str| {
        let date = date
            .map(|value| format!("created_at: {value}\n"))
            .unwrap_or_default();
        format!(
            "---\nid: {id}\nkind: memory\nstatus: active\ndepth: tactical\n\
             title: Shared title\ncategory: insight\nauthor: {AUTHOR}\n{date}---\n\n{text}"
        )
    };
    let alpha = source("mem-alpha", Some("2026-10-01T09:00:00Z"), "older body\n");
    let beta = source("mem-beta", Some("2026-10-03T09:00:00Z"), "latest body\n");
    let gamma = source("mem-gamma", Some("2026-10-03T09:00:00Z"), "tied body\n");
    let delta = source("mem-delta", None, "unknown time\n");
    let path = workspace.write("memory/mem-alpha.md", &alpha);
    workspace.write("memory/mem-beta.md", &beta);
    workspace.write("memory/mem-gamma.md", &gamma);
    workspace.write("memory/mem-delta.md", &delta);
    // The dirty read must publish before returning, not leave publication to a
    // later recall, list, or get.
    let before = read_state(&workspace);
    let recalled = workspace.json(&["recall", "--json"]);
    let settled = read_state(&workspace);
    assert_ne!(
        generation(&settled.0),
        generation(&before.0),
        "first recall did not publish the new memories"
    );
    assert_eq!(
        memory_ids(&recalled),
        ["mem-beta", "mem-gamma", "mem-alpha", "mem-delta"]
    );
    assert_eq!(
        recalled["memories"][0]["created_at"],
        "2026-10-03T09:00:00Z"
    );
    assert_eq!(recalled["memories"][3]["created_at"], "");
    assert_eq!(
        memory_ids(&workspace.json(&["recall", "--limit", "2", "--json"])),
        ["mem-beta", "mem-gamma"]
    );
    let title_match = workspace.json(&["recall", "SHARED TITLE", "--json"]);
    assert_eq!(memory_ids(&title_match), memory_ids(&recalled));
    let listed = workspace.ok(&["remember", "--list"]);
    let rows: Vec<_> = listed
        .lines()
        .filter(|line| line.starts_with("mem-"))
        .collect();
    assert_eq!(
        rows.iter()
            .map(|line| line.split_whitespace().next().unwrap())
            .collect::<Vec<_>>(),
        ["mem-alpha", "mem-beta", "mem-delta", "mem-gamma"]
    );
    assert!(rows[0].contains("2026-10-01"), "{listed}");
    assert!(rows[1].contains("2026-10-03"), "{listed}");
    assert_eq!(
        workspace.json(&["get", "mem-alpha", "--json"])["body"],
        "older body\n"
    );
    assert_migrated_reads_unchanged(&workspace, &settled);

    let edited = source(
        "mem-alpha",
        Some("2026-10-01T09:00:00Z"),
        "fresh   café body  \n",
    );
    std::fs::write(&path, &edited).unwrap();
    assert_empty_recall(&workspace.json(&["recall", "older body", "--json"]));
    let after = read_state(&workspace);
    assert_ne!(
        generation(&after.0),
        generation(&settled.0),
        "recall did not publish the offline edit"
    );
    let live = workspace.json(&["recall", "fresh", "--json"]);
    assert_eq!(memory_ids(&live), ["mem-alpha"]);
    assert_eq!(live["memories"][0]["text"], "fresh   café body");
    assert_eq!(
        workspace.json(&["get", "mem-alpha", "--json"])["body"],
        "fresh   café body  \n"
    );
    assert!(
        workspace
            .ok(&["remember", "--list"])
            .contains("fresh   café body")
    );
    assert_eq!(std::fs::read_to_string(path).unwrap(), edited);
    assert_migrated_reads_unchanged(&workspace, &after);
}

#[test]
fn corrupt_current_is_an_error_not_an_empty_memory_result() {
    let workspace = Workspace::populated(true);
    std::fs::write(workspace.ws().join("lance/CURRENT.json"), "{ not json").unwrap();
    let before = read_state(&workspace);
    for args in [&["recall", "--json"][..], &["remember", "--list"][..]] {
        let output = workspace.output(args);
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(!stdout.contains("No memories found"), "{stdout}");
        assert!(!stdout.contains("\"memories\": []"), "{stdout}");
        assert!(!output.stderr.is_empty(), "{args:?} failed silently");
    }
    assert_migrated_reads_unchanged(&workspace, &before);
}

#[test]
fn imported_historical_memory_keeps_identity_link_and_next_number_on_both_layouts() {
    for migrated in [false, true] {
        let source_workspace = Workspace::new(false);
        let seed = source_workspace._temp.path().join("seed.json");
        std::fs::write(
            &seed,
            serde_json::to_vec(&json!({
                "version": 1,
                "artifacts": [
                    {
                        "id": "mem-2024-review",
                        "kind": "memory",
                        "status": "active",
                        "title": "Historical review",
                        "body": "Keep this old record intact.",
                        "depth": "tactical",
                        "author": AUTHOR,
                        "tags": []
                    },
                    {
                        "id": "NOTE-001",
                        "kind": "note",
                        "status": "draft",
                        "title": "Target note",
                        "body": "A relation target.",
                        "depth": "tactical",
                        "tags": []
                    }
                ],
                "relations": [{
                    "source": "mem-2024-review",
                    "target": "NOTE-001",
                    "relation": "informs"
                }]
            }))
            .unwrap(),
        )
        .unwrap();
        source_workspace.ok(&["import", seed.to_str().unwrap()]);
        let bundle = source_workspace._temp.path().join("historical-export.json");
        source_workspace.ok(&["export", "--output", bundle.to_str().unwrap()]);

        let workspace = Workspace::new(migrated);
        workspace.ok(&["import", bundle.to_str().unwrap()]);
        let fetched = workspace.json(&["get", "mem-2024-review", "--json"]);
        assert_eq!(fetched["id"], "mem-2024-review");
        let canonical_key = fetched["canonical_key"].as_str().unwrap();
        let target_key = workspace.json(&["get", "NOTE-001", "--json"])["canonical_key"]
            .as_str()
            .unwrap()
            .to_owned();
        let historical = workspace
            .ws()
            .join("memory")
            .join(format!("{canonical_key}.md"));
        let before = std::fs::read_to_string(&historical).unwrap();

        let before_export = workspace._temp.path().join("before-remember.json");
        workspace.ok(&["export", "--output", before_export.to_str().unwrap()]);
        let prior_relations: Value =
            serde_json::from_slice(&std::fs::read(&before_export).unwrap()).unwrap();
        let prior_relations = prior_relations["relations"].clone();
        assert_eq!(
            prior_relations,
            json!([{
                "source": "mem-2024-review",
                "target": "NOTE-001",
                "relation": "informs",
                "source_key": canonical_key,
                "target_key": target_key
            }])
        );

        workspace.ok(&["remember", "New memory after imported slug"]);
        assert_eq!(std::fs::read_to_string(&historical).unwrap(), before);
        assert_eq!(
            workspace.json(&["recall", "--json"])["memories"][0]["id"],
            "MEM-001"
        );

        let after_export = workspace._temp.path().join("after-remember.json");
        workspace.ok(&["export", "--output", after_export.to_str().unwrap()]);
        let after: Value = serde_json::from_slice(&std::fs::read(&after_export).unwrap()).unwrap();
        assert_eq!(after["relations"], prior_relations);
    }
}

#[test]
fn numeric_historical_memory_ids_keep_allocator_floor_on_both_layouts() {
    for migrated in [false, true] {
        let workspace = Workspace::new(false);
        workspace.write(
            "memory/mem-2024-review.md",
            "---\nid: mem-2024-review\nkind: memory\nstatus: active\ndepth: tactical\ntitle: Review\n---\n\nOld slug.\n",
        );
        workspace.write(
            "memory/mem-001.md",
            "---\nid: mem-001\nkind: memory\nstatus: active\ndepth: tactical\ntitle: Numeric alias\n---\n\nOld number.\n",
        );
        workspace.ok(&["reindex"]);
        if migrated {
            workspace.migrate();
        }
        workspace.ok(&["remember", "next memory"]);
        assert_eq!(
            workspace.json(&["recall", "--json"])["memories"][0]["id"],
            "MEM-002"
        );
    }
}

#[test]
fn empty_historical_memory_id_is_refused_by_import_on_both_layouts() {
    for migrated in [false, true] {
        let workspace = Workspace::new(migrated);
        let bundle = workspace._temp.path().join("empty-suffix.json");
        std::fs::write(
            &bundle,
            serde_json::to_vec(&json!({
                "version": 1,
                "artifacts": [{
                    "id": "mem-",
                    "kind": "memory",
                    "status": "active",
                    "title": "Punctuation-only historical memory",
                    "body": "This ID came from the historical slugifier.",
                    "depth": "tactical",
                    "tags": []
                }],
                "relations": []
            }))
            .unwrap(),
        )
        .unwrap();
        let output = workspace.output(&["import", bundle.to_str().unwrap()]);
        assert_eq!(output.status.code(), Some(1));
        assert_empty_recall(&workspace.json(&["recall", "--json"]));
    }
}

#[test]
fn memory_ledger_floor_and_invalid_imports_fail_closed_on_both_layouts() {
    for migrated in [false, true] {
        let workspace = Workspace::new(false);
        workspace.write(
            "memory/mem-001.md",
            "---\nid: mem-001\nkind: memory\nstatus: active\ndepth: tactical\ntitle: Existing numbered memory\n---\n\nExisting.\n",
        );
        workspace.ok(&["reindex"]);
        if migrated {
            workspace.migrate();
        }
        workspace.write(
            "id-MEM.json",
            "{\n  \"schema_version\": 1,\n  \"high_watermark\": 7\n}\n",
        );
        workspace.ok(&["remember", "above documents and ledger"]);
        assert_eq!(
            workspace.json(&["recall", "--json"])["memories"][0]["id"],
            "MEM-008"
        );
        let ledger: Value =
            serde_json::from_slice(&std::fs::read(workspace.ws().join("id-MEM.json")).unwrap())
                .unwrap();
        assert_eq!(ledger["high_watermark"], 8);

        for (case, artifacts) in [
            (
                "overflow",
                vec![json!({
                    "id":"mem-4294967296", "kind":"memory", "status":"active",
                    "title":"Overflow", "body":"Overflow control", "depth":"tactical", "tags":[]
                })],
            ),
            (
                "malformed",
                vec![json!({
                    "id":"mem-foo--bar", "kind":"memory", "status":"active",
                    "title":"Malformed", "body":"Malformed control", "depth":"tactical", "tags":[]
                })],
            ),
            (
                "ambiguous",
                vec![
                    json!({
                        "id":"mem-001", "canonical_key":"mem-first",
                        "kind":"memory", "status":"active", "title":"First",
                        "body":"First duplicate", "depth":"tactical", "tags":[]
                    }),
                    json!({
                        "id":"mem-001", "canonical_key":"mem-second",
                        "kind":"memory", "status":"active", "title":"Second",
                        "body":"Second duplicate", "depth":"tactical", "tags":[]
                    }),
                ],
            ),
        ] {
            let invalid = Workspace::new(false);
            if migrated {
                invalid.migrate();
            }
            let bundle = invalid._temp.path().join(format!("{case}.json"));
            std::fs::write(
                &bundle,
                serde_json::to_vec(&json!({
                    "version": 1,
                    "artifacts": artifacts,
                    "relations": []
                }))
                .unwrap(),
            )
            .unwrap();
            let output = invalid.output(&["import", bundle.to_str().unwrap()]);
            if !output.status.success() {
                assert_eq!(
                    output.status.code(),
                    Some(1),
                    "{case}: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                assert_empty_recall(&invalid.json(&["recall", "--json"]));
                continue;
            }

            let memory_dir = invalid.ws().join("memory");
            let files_before_remember = std::fs::read_dir(&memory_dir)
                .map(|entries| {
                    entries
                        .filter_map(Result::ok)
                        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "md"))
                        .count()
                })
                .unwrap_or(0);
            let remember = invalid.output(&["remember", "must not allocate"]);
            assert_eq!(
                remember.status.code(),
                Some(1),
                "{case}: remember stdout={} stderr={} before_files={files_before_remember}",
                String::from_utf8_lossy(&remember.stdout),
                String::from_utf8_lossy(&remember.stderr)
            );
            let files_after_remember = std::fs::read_dir(&memory_dir)
                .map(|entries| {
                    entries
                        .filter_map(Result::ok)
                        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "md"))
                        .count()
                })
                .unwrap_or(0);
            assert_eq!(files_after_remember, files_before_remember, "{case}");
        }
    }
}

#[test]
fn remember_rejects_invalid_persisted_memory_ids_without_changes_on_both_layouts() {
    let cases = [
        (
            "parse-overflow",
            vec![(
                "mem-overflow.md",
                "---\nid: mem-4294967296\nkind: memory\nstatus: active\n---\n\nOverflow.\n",
            )],
            &[
                "mem-4294967296",
                "could not account for memory ID",
                "malformed or overflowing number",
            ][..],
        ),
        (
            "u32-exhaustion",
            vec![(
                "mem-max.md",
                "---\nid: mem-4294967295\nkind: memory\nstatus: active\n---\n\nMaximum valid number.\n",
            )],
            &["MEM-4294967295", "exhausted at", "u32::MAX"][..],
        ),
        (
            "malformed",
            vec![(
                "mem-malformed.md",
                "---\nid: mem-foo--bar\nkind: memory\nstatus: active\n---\n\nMalformed.\n",
            )],
            &[
                "mem-foo--bar",
                "could not account for memory ID",
                "malformed or overflowing number",
            ][..],
        ),
        (
            "ambiguous-invalid-slug-numeric-aliases",
            vec![
                (
                    "mem-first.md",
                    "---\nid: MEM-007\nkind: memory\nstatus: active\nslug: INVALID\n---\n\nFirst.\n",
                ),
                (
                    "mem-second.md",
                    "---\nid: mem-7\nkind: memory\nstatus: active\nslug: INVALID\n---\n\nSecond.\n",
                ),
            ],
            &[
                "MEM-007",
                "mem-7",
                "normalize to 'MEM-007'",
                "distinct canonical keys",
            ][..],
        ),
    ];

    for migrated in [false, true] {
        for (case, documents, reason) in &cases {
            let workspace = Workspace::new(migrated);
            for (file, content) in documents {
                workspace.write(&format!("memory/{file}"), content);
            }
            let before = read_allocation_state(&workspace);
            let output = workspace.output(&["remember", "must not allocate"]);
            assert_eq!(
                output.status.code(),
                Some(1),
                "{case}: stdout={} stderr={}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            let stderr = String::from_utf8_lossy(&output.stderr);
            for expected in *reason {
                assert!(
                    stderr.contains(expected),
                    "{case}: expected diagnostic {expected:?}, got {stderr}"
                );
            }
            assert_eq!(read_allocation_state(&workspace), before, "{case}");
        }
    }
}

#[test]
fn remember_preserves_missing_id_and_non_memory_errors_on_both_layouts() {
    for migrated in [false, true] {
        let workspace = Workspace::new(false);
        workspace.ok(&["new", "note", "Not a memory"]);
        if migrated {
            workspace.migrate();
        }
        let before = read_state(&workspace);
        for (args, code) in [
            (vec!["remember", "--forget", "mem-not-present"], 3),
            (vec!["remember", "--forget", "NOTE-001"], 1),
            (vec!["remember"], 1),
        ] {
            let output = workspace.output(&args);
            assert_eq!(output.status.code(), Some(code), "{args:?}");
        }
        assert_empty_recall(&workspace.json(&["recall", "--json"]));
        assert_eq!(
            workspace.json(&["get", "NOTE-001", "--json"])["title"],
            "Not a memory"
        );
        assert_migrated_reads_unchanged(&workspace, &before);
    }
}

#[test]
fn memory_read_commands_preserve_the_missing_workspace_error() {
    let temp = TempDir::new().unwrap();
    for args in [&["recall", "--json"][..], &["remember", "--list"][..]] {
        let output = Command::cargo_bin("forgeplan")
            .unwrap()
            .args(args)
            .current_dir(temp.path())
            .env("HOME", temp.path())
            .env("USERPROFILE", temp.path())
            .env("XDG_DATA_HOME", temp.path())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains("No .forgeplan/ found. Run `forgeplan init` first.")
        );
        assert!(!temp.path().join(".forgeplan").exists());
    }
}
