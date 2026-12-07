use forgeplan_core::hints::{self, Hint};

use crate::commands::common;

struct ExportRecords<'a>(&'a [forgeplan_core::db::store::ArtifactRecord]);

impl serde::Serialize for ExportRecords<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for record in self.0 {
            seq.serialize_element(&ExportRecord(record))?;
        }
        seq.end()
    }
}

struct ExportRecord<'a>(&'a forgeplan_core::db::store::ArtifactRecord);

impl serde::Serialize for ExportRecord<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let r = self.0;
        let mut value = serializer.serialize_struct("ExportRecord", 14)?;
        value.serialize_field("author", &r.author)?;
        value.serialize_field("body", &r.body)?;
        value.serialize_field("canonical_key", &r.canonical_key)?;
        value.serialize_field("created_at", &r.created_at)?;
        value.serialize_field("depth", &r.depth)?;
        value.serialize_field("id", &r.id)?;
        value.serialize_field("kind", &r.kind)?;
        value.serialize_field("parent_epic", &r.parent_epic)?;
        value.serialize_field("r_eff_score", &r.r_eff_score)?;
        value.serialize_field("status", &r.status)?;
        value.serialize_field("tags", &r.tags)?;
        value.serialize_field("title", &r.title)?;
        value.serialize_field("updated_at", &r.updated_at)?;
        value.serialize_field("valid_until", &r.valid_until)?;
        value.end()
    }
}

#[derive(serde::Serialize)]
struct ExportBundle<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    _next_action: Option<String>,
    artifacts: ExportRecords<'a>,
    relations: &'a [serde_json::Value],
    version: u8,
}

fn write_bundle(path: &std::path::Path, bundle: &ExportBundle<'_>) -> anyhow::Result<()> {
    let file = std::fs::File::create(path)?;
    let mut writer = std::io::BufWriter::new(file);
    serde_json::to_writer_pretty(&mut writer, bundle)?;
    std::io::Write::flush(&mut writer)?;
    Ok(())
}

pub async fn run(output: Option<&str>, json_flag: bool) -> anyhow::Result<()> {
    let (_ws, source, _read_guard) = common::open_read_source(&[]).await?;
    let cwd = std::env::current_dir()?;

    let common::ReadSource::Captured(read) = &source;
    let records = read.records();

    let all_relations = read.get_all_relations();
    // The stored endpoints are canonical keys. The bundle keeps the ids it
    // always carried — the display ids a consumer reads — and carries the
    // key beside them, so a document that shares its display id with another
    // is still named exactly.
    let display_by_key: std::collections::HashMap<&str, &str> = records
        .iter()
        .map(|r| (r.canonical_key.as_str(), r.id.as_str()))
        .collect();
    let key_by_display: std::collections::HashMap<&str, &str> = records
        .iter()
        .map(|r| (r.id.as_str(), r.canonical_key.as_str()))
        .collect();
    let describe = |endpoint: &str| -> (String, String) {
        if let Some(display) = display_by_key.get(endpoint) {
            return ((*display).to_string(), endpoint.to_string());
        }
        if let Some(key) = key_by_display.get(endpoint) {
            return (endpoint.to_string(), (*key).to_string());
        }
        (endpoint.to_string(), endpoint.to_string())
    };

    let relations: Vec<serde_json::Value> = all_relations
        .into_iter()
        .map(|(source, target, relation)| {
            let (source_id, source_key) = describe(&source);
            let (target_id, target_key) = describe(&target);
            serde_json::json!({
                "source": source_id,
                "target": target_id,
                "relation": relation,
                "source_key": source_key,
                "target_key": target_key,
            })
        })
        .collect();

    let artifact_count = records.len();
    let relation_count = relations.len();

    let mut data = ExportBundle {
        _next_action: None,
        artifacts: ExportRecords(records),
        relations: &relations,
        version: 1,
    };

    if json_flag {
        // Mirrors `forgeplan_export`: no --output → the bundle itself plus
        // `_next_action`; with --output → the write-confirmation object.
        // --json never silently discards --output: both are honoured.
        if let Some(output_path) = &output {
            let full_path = if std::path::Path::new(*output_path).is_absolute() {
                std::path::PathBuf::from(*output_path)
            } else {
                cwd.join(*output_path)
            };
            let written_to = full_path
                .to_str()
                .ok_or_else(|| anyhow::anyhow!("export path is not valid UTF-8"))?;
            if let Some(parent) = full_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            write_bundle(&full_path, &data)?;
            let safe_path = forgeplan_core::artifact::sanitize::sanitize_path_for_hint(written_to);
            let confirmation = serde_json::json!({
                "artifacts": artifact_count,
                "relations": relation_count,
                "written_to": written_to,
                "_next_action": format!(
                    "Exported to {safe_path}. Restore via `forgeplan import {safe_path}`."
                ),
            });
            crate::json_envelope::emit_result(&confirmation)?;
        } else {
            data._next_action = Some(format!(
                "Exported {artifact_count} artifacts + {relation_count} relations. \
                 Save to disk: `forgeplan export --output backup.json`."
            ));
            crate::json_envelope::emit_result(&data)?;
        }
        return Ok(());
    }

    let path = output.unwrap_or(".forgeplan/export.json");
    let full_path = if std::path::Path::new(path).is_absolute() {
        std::path::PathBuf::from(path)
    } else {
        cwd.join(path)
    };

    if let Some(parent) = full_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    write_bundle(&full_path, &data)?;

    println!(
        "Exported {} artifacts, {} relations to {}",
        artifact_count,
        relation_count,
        full_path.display()
    );

    // [w4 HIGH-2 / CWE-78] sanitize the path before interpolating it into
    // the agent-visible hint. `--output <PATH>` is full attacker-controlled
    // input; without filtering, a payload like `'/tmp/foo;rm -rf .'` lands
    // in `Next: forgeplan import /tmp/foo;rm -rf .` and executes the
    // trailing command on copy-paste. Sibling fix of HIGH-1 (tag.rs).
    let path_str = full_path.display().to_string();
    let safe_path = forgeplan_core::artifact::sanitize::sanitize_path_for_hint(&path_str);
    let hint_list = vec![
        Hint::info("Re-import to verify the snapshot round-trips")
            .with_action(format!("forgeplan import {}", safe_path)),
    ];
    print!("{}", hints::render_next_action_line(&hint_list));

    Ok(())
}
