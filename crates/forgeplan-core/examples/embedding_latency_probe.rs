//! Direct cached-model query latency. This does not measure MCP request latency.

/// Lowercase hex encoding, the convention every digest in this tree uses.
/// Byte-for-byte the same loop as `constellation::hex_encode`, which is
/// `pub(crate)` and therefore unreachable from an example target.
#[cfg(feature = "semantic-search")]
fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

#[cfg(feature = "semantic-search")]
fn main() -> anyhow::Result<()> {
    use forgeplan_core::constellation::facade::ENGINE_VERSION;
    use forgeplan_core::constellation::jobs::{
        DEFAULT_BODY_PREFIX_CHARS, DEFAULT_MODEL_NAME, DEFAULT_MODEL_REPO, ResolvedProfile,
        open_cached_query_engine_in,
    };
    use sha2::{Digest, Sha256};
    use std::time::Instant;

    let args: Vec<String> = std::env::args().skip(1).collect();
    if !args.is_empty() {
        anyhow::ensure!(
            args.len() == 5 && args[0] == "--readback",
            "expected --readback INDEX KEY KEY KEY"
        );
        return tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(readback(&args[1], &args[2..]));
    }

    let cache = forgeplan_core::embed::resolve_cache_dir();
    let resolved = ResolvedProfile::open(
        &cache,
        DEFAULT_MODEL_REPO,
        ENGINE_VERSION,
        DEFAULT_BODY_PREFIX_CHARS,
    )?;
    let profile_id = resolved.profile.profile_id();
    let mut engine = open_cached_query_engine_in(
        &cache,
        DEFAULT_MODEL_NAME,
        Some(&profile_id),
        DEFAULT_BODY_PREFIX_CHARS,
    )?;
    anyhow::ensure!(engine.profile_id == profile_id, "engine profile mismatch");
    println!(
        "{}",
        serde_json::json!({
            "type": "profile", "profile_id": &profile_id,
            "revision": &resolved.snapshot_id, "profile": &resolved.profile,
        })
    );
    for i in 0..105 {
        let query = format!("How long does credential {i:04} remain valid?");
        let started = Instant::now();
        let vector = engine.embed(&query)?;
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        anyhow::ensure!(
            vector.len() == 1024
                && vector.iter().all(|v| v.is_finite())
                && vector.iter().any(|v| *v != 0.0),
            "invalid embedding"
        );
        let mut digest = Sha256::new();
        for value in &vector {
            digest.update(value.to_le_bytes());
        }
        println!(
            "{}",
            serde_json::json!({
                "type": "sample", "warmup": i < 5,
                "sample": if i < 5 { i } else { i - 5 },
                "query": query, "ms": elapsed_ms, "dimensions": vector.len(),
                "vector_sha256": hex_encode(&digest.finalize()),
            })
        );
    }
    let after = ResolvedProfile::open(
        &cache,
        DEFAULT_MODEL_REPO,
        ENGINE_VERSION,
        DEFAULT_BODY_PREFIX_CHARS,
    )?;
    anyhow::ensure!(
        after.profile == resolved.profile && after.snapshot_id == resolved.snapshot_id,
        "model changed during measurement"
    );
    println!(
        "{}",
        serde_json::json!({"type": "complete", "profile_id": engine.profile_id})
    );
    Ok(())
}

#[cfg(feature = "semantic-search")]
async fn readback(index: &str, keys: &[String]) -> anyhow::Result<()> {
    use arrow_array::{Array, LargeStringArray, ListArray, StringArray};
    use forgeplan_core::constellation::{lance_tables, manifest, storage};
    use sha2::{Digest, Sha256};
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::Path;

    let root = Path::new(index);
    anyhow::ensure!(root.is_absolute(), "index path must be absolute");
    let wanted: BTreeSet<&str> = keys.iter().map(String::as_str).collect();
    anyhow::ensure!(wanted.len() == 3, "three distinct keys are required");
    let current_path = root.join("CURRENT.json");
    let current_before = std::fs::read(&current_path)?;
    let descriptor: manifest::CurrentDescriptor = serde_json::from_slice(&current_before)?;
    let pinned = storage::pin_generation_read(root, &descriptor)?;
    let pinned_manifest = pinned.manifest();
    let manifest_path = root.join(&descriptor.manifest_path);
    let manifest_before = std::fs::read(&manifest_path)?;
    let current_hash = hex_encode(&Sha256::digest(&current_before));
    let manifest_hash = hex_encode(&Sha256::digest(&manifest_before));
    anyhow::ensure!(
        manifest_hash == descriptor.manifest_sha256,
        "manifest hash mismatch"
    );
    let marker: manifest::ProtocolMarker =
        serde_json::from_slice(&std::fs::read(root.join(storage::PROTOCOL_RELATIVE_PATH))?)?;
    let artifacts_version = descriptor.effective_artifacts_version(pinned_manifest)?;
    let relations_version = pinned_manifest.table_versions.relations;
    let artifacts =
        lance_tables::open_table_at_version(root, &marker, "artifacts", artifacts_version).await?;
    let relations =
        lance_tables::open_table_at_version(root, &marker, "relations", relations_version).await?;
    anyhow::ensure!(
        artifacts.version().await? == artifacts_version
            && relations.version().await? == relations_version,
        "pinned table version mismatch"
    );

    let mut rows = BTreeMap::new();
    for batch in artifacts
        .select_columns(&[
            "canonical_key",
            "id",
            "title",
            "body",
            "tags",
            "source_digest",
        ])
        .await?
    {
        let strings = |name: &str| -> anyhow::Result<&StringArray> {
            batch
                .column_by_name(name)
                .and_then(|column| column.as_any().downcast_ref::<StringArray>())
                .ok_or_else(|| anyhow::anyhow!("missing string column {name}"))
        };
        let ids = strings("canonical_key")?;
        let displays = strings("id")?;
        let titles = strings("title")?;
        let digests = strings("source_digest")?;
        let bodies = batch
            .column_by_name("body")
            .and_then(|column| column.as_any().downcast_ref::<LargeStringArray>())
            .ok_or_else(|| anyhow::anyhow!("missing body column"))?;
        let tags = batch
            .column_by_name("tags")
            .and_then(|column| column.as_any().downcast_ref::<ListArray>())
            .ok_or_else(|| anyhow::anyhow!("missing tags column"))?;
        for row in 0..batch.num_rows() {
            anyhow::ensure!(!ids.is_null(row), "null canonical key");
            let key = ids.value(row);
            if !wanted.contains(key) {
                continue;
            }
            anyhow::ensure!(
                !displays.is_null(row)
                    && !titles.is_null(row)
                    && !digests.is_null(row)
                    && !bodies.is_null(row)
                    && !tags.is_null(row),
                "null selected field"
            );
            let tag_values = tags.value(row);
            let tag_strings = tag_values
                .as_any()
                .downcast_ref::<StringArray>()
                .ok_or_else(|| anyhow::anyhow!("invalid tag values"))?;
            let mut selected_tags = Vec::with_capacity(tag_strings.len());
            for i in 0..tag_strings.len() {
                anyhow::ensure!(!tag_strings.is_null(i), "null tag");
                selected_tags.push(tag_strings.value(i).to_owned());
            }
            let value = serde_json::json!({"canonical_key": key, "id": displays.value(row),
                "title": titles.value(row), "body": bodies.value(row), "tags": selected_tags,
                "source_digest": digests.value(row)});
            anyhow::ensure!(
                rows.insert(key.to_owned(), value).is_none(),
                "duplicate artifact row"
            );
        }
    }
    let mut links: BTreeMap<String, Vec<serde_json::Value>> = BTreeMap::new();
    for batch in relations
        .select_columns(&["canonical_key", "target", "relation"])
        .await?
    {
        let strings = |name: &str| -> anyhow::Result<&StringArray> {
            batch
                .column_by_name(name)
                .and_then(|column| column.as_any().downcast_ref::<StringArray>())
                .ok_or_else(|| anyhow::anyhow!("missing relation column {name}"))
        };
        let sources = strings("canonical_key")?;
        let targets = strings("target")?;
        let kinds = strings("relation")?;
        for row in 0..batch.num_rows() {
            anyhow::ensure!(!sources.is_null(row), "null relation source");
            let key = sources.value(row);
            if wanted.contains(key) {
                anyhow::ensure!(
                    !targets.is_null(row) && !kinds.is_null(row),
                    "null relation"
                );
                links.entry(key.to_owned()).or_default().push(
                    serde_json::json!({"target": targets.value(row), "relation": kinds.value(row)}),
                );
            }
        }
    }
    let mut selected = Vec::with_capacity(3);
    for key in keys {
        let mut row = rows
            .remove(key)
            .ok_or_else(|| anyhow::anyhow!("missing pinned artifact {key}"))?;
        row["links"] = serde_json::json!(links.remove(key).unwrap_or_default());
        selected.push(row);
    }
    let current_after = std::fs::read(&current_path)?;
    let manifest_after = std::fs::read(&manifest_path)?;
    anyhow::ensure!(
        current_before == current_after && manifest_before == manifest_after,
        "publication changed during pinned readback"
    );
    println!(
        "{}",
        serde_json::json!({"generation_id": descriptor.generation_id,
        "current_sha256_before": current_hash, "current_sha256_after": hex_encode(&Sha256::digest(&current_after)),
        "manifest_sha256_before": manifest_hash, "manifest_sha256_after": hex_encode(&Sha256::digest(&manifest_after)),
        "artifacts_version": artifacts_version, "relations_version": relations_version, "rows": selected})
    );
    Ok(())
}

#[cfg(not(feature = "semantic-search"))]
fn main() {
    eprintln!("semantic-search feature is required");
    std::process::exit(1);
}
