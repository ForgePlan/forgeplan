#!/usr/bin/env python3
"""Run the 0.39.1 incremental performance protocol on preserved binaries.

Requires macOS sandbox-exec, an existing offline model cache and a provenance
JSON binding both binary SHA-256 values to identical release features. All
writes, including receipts, are confined to the supplied new scratch directory.
"""
from __future__ import annotations

import argparse
import base64
import hashlib
import json
import math
import os
from pathlib import Path
import platform
import re
import signal
import select
import subprocess
import sys
import time
from typing import Any, Dict, List, Tuple

COUNT = 500
WARMUP = 5
SAMPLES = 100
BREW_ROOT = Path("/opt/homebrew/Cellar/forgeplan/0.39.0")


class NotRun(Exception):
    pass

class NotProven(Exception):
    pass



class ProtocolError(Exception):
    pass


def require(condition: bool, message: str) -> None:
    if not condition:
        raise ProtocolError(message)


def sha(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(block)
    return digest.hexdigest()


def p95(values: List[float]) -> float:
    if not values or any(not math.isfinite(x) for x in values):
        raise ValueError("p95 requires finite nonempty observations")
    return sorted(values)[math.ceil(0.95 * len(values)) - 1]


def measured(rows: List[Dict[str, Any]], name: str) -> List[Dict[str, Any]]:
    all_rows = [r for r in rows if r.get("series") == name]
    warmups = [r for r in all_rows if r.get("warmup") is True]
    selected = [r for r in all_rows if r.get("warmup") is False]
    if (len(warmups) != WARMUP or [r.get("sample") for r in warmups] != list(range(WARMUP))
            or len(selected) != SAMPLES or [r.get("sample") for r in selected] != list(range(SAMPLES))
            or all_rows != warmups + selected or any(r.get("error") for r in all_rows)):
        raise ProtocolError(f"incomplete or failed {name} series")
    return selected


def series(rows: List[Dict[str, Any]], name: str) -> float:
    selected = measured(rows, name)
    if any(not isinstance(r.get("ms"), (int, float)) or
           not math.isfinite(r["ms"]) or r["ms"] <= 0
           for r in rows if r.get("series") == name):
        raise ProtocolError(f"failed {name} series")
    return p95([r["ms"] for r in selected])


def paired(rows: List[Dict[str, Any]], name: str) -> float:
    selected = measured(rows, name)
    values = []
    all_rows = [r for r in rows if r.get("series") == name]
    for index, row in enumerate(all_rows):
        expected_order = "baseline-first" if index % 2 == 0 else "candidate-first"
        if row.get("order") != expected_order:
            raise ProtocolError("failed or unordered pair")
        base, candidate = row.get("baseline_ms"), row.get("candidate_ms")
        if not all(isinstance(x, (int, float)) and math.isfinite(x) and x > 0
                   for x in (base, candidate)):
            raise ProtocolError("invalid pair timing")
    for row in selected:
        values.append(row["candidate_ms"] - row["baseline_ms"])
    return p95(values)


def phase_ns(stderr: str, whole_ms: float) -> int:
    lines = [line for line in stderr.splitlines()
             if line.startswith("forgeplan_reconcile_profile_v1")]
    if not lines:
        raise NotProven("candidate did not emit the complete phase timing")
    require(len(lines) == 1, "expected exactly one phase timing event")
    match = re.fullmatch(r"forgeplan_reconcile_profile_v1 elapsed_ns=([0-9]+)", lines[0])
    require(match is not None, "malformed phase timing event")
    value = int(match.group(1))
    require(value <= whole_ms * 1_000_000, "phase exceeds whole invocation")
    return value


def read_frame(fd: int, pending: bytearray, deadline: float) -> bytes:
    while b"\n" not in pending:
        if time.monotonic() >= deadline:
            raise ProtocolError("MCP complete-frame timeout")
        ready, _, _ = select.select([fd], [], [], max(0, deadline - time.monotonic()))
        if not ready:
            raise ProtocolError("MCP complete-frame timeout")
        chunk = os.read(fd, 65536)
        require(bool(chunk), "MCP stdout closed before a complete frame")
        pending.extend(chunk)
        require(len(pending) <= 8 * 1024 * 1024, "MCP frame too large")
    end = pending.index(b"\n") + 1
    line = bytes(pending[:end])
    del pending[:end]
    return line


def kill_group(pid: int) -> None:
    try:
        os.killpg(pid, signal.SIGKILL)
    except ProcessLookupError:
        pass


def executable(path: Path, expected: str) -> str:
    if not path.is_absolute() or not path.is_file() or not os.access(path, os.X_OK):
        raise NotRun(f"not an executable absolute binary path: {path}")
    actual = sha(path)
    if actual != expected:
        raise NotRun(f"binary hash mismatch: {path}")
    return actual


def checked_bytes(spec: Dict[str, Any]) -> bytes:
    path = Path(spec["path"])
    if not path.is_absolute():
        raise NotRun("evidence path must be absolute")
    data = path.read_bytes()
    if hashlib.sha256(data).hexdigest() != spec["sha256"]:
        raise NotRun(f"evidence hash mismatch: {path}")
    return data


def verify_source_freeze(build: Dict[str, Any]) -> None:
    workspace = Path(build["workspace"])
    if not workspace.is_absolute():
        raise NotRun("build workspace must be absolute")
    root = workspace.resolve(strict=True)
    manifest = json.loads(checked_bytes(build["source_manifest"]))
    if Path(manifest["root"]).resolve(strict=True) != root:
        raise NotRun("source freeze root mismatch")
    seen = set()
    for item in manifest["files"]:
        relative = Path(item["path"])
        if relative.is_absolute() or ".." in relative.parts or str(relative) in seen:
            raise NotRun("invalid source freeze path")
        seen.add(str(relative))
        path = (root / relative).resolve(strict=True)
        if root not in path.parents or path.stat().st_size != item["bytes"] or sha(path) != item["sha256"]:
            raise NotRun(f"source freeze mismatch: {relative}")
    if "Cargo.lock" not in seen or sha(root / "Cargo.lock") != build["cargo_lock_sha256"]:
        raise NotRun("Cargo.lock is not bound to the source freeze")


def require_arm64_macho(path: Path) -> None:
    with path.open("rb") as stream:
        header = stream.read(16)
    if (len(header) != 16 or header[:4] != b"\xcf\xfa\xed\xfe" or
            int.from_bytes(header[4:8], "little") != 0x0100000C or
            int.from_bytes(header[12:16], "little") != 2):
        raise NotRun(f"artifact is not a native arm64 Mach-O executable: {path}")


def validate_provenance(provenance: Dict[str, Any], binaries: Dict[str, Path]) -> None:
    if provenance.get("schema_version") != 2:
        raise NotRun("unsupported provenance schema")
    build = provenance["candidate_build"]
    if build["exit_code"] != 0 or build["target_triple"] != "aarch64-apple-darwin" or not build["rustc_version"]:
        raise NotRun("invalid candidate build outcome or target")
    rustc_lines = build["rustc_vv"].splitlines()
    if (not rustc_lines or rustc_lines[0] != build["rustc_version"] or
            [line for line in rustc_lines if line.startswith("host: ")] != ["host: aarch64-apple-darwin"]):
        raise NotRun("rustc -vV does not bind the native arm64 host")
    verify_source_freeze(build)

    def cargo_records(lane: Dict[str, Any], packages: set, bins: set, examples: set):
        argv = lane["cargo_argv"]
        tokens = [part for arg in argv for part in arg.split("=", 1)]

        def option_values(*flags: str) -> List[str]:
            return [tokens[index + 1] for index, value in enumerate(tokens[:-1]) if value in flags]

        features = {feature for value in option_values("--features", "-F")
                    for feature in re.split(r"[, ]+", value) if feature}
        if (lane["exit_code"] != 0 or len(argv) < 2 or Path(argv[0]).name != "cargo"
                or argv[1] != "build"
                or not {"--locked", "--offline", "--no-default-features"}.issubset(tokens)
                or option_values("--profile") != ["dist"]
                or option_values("--target") not in ([], ["aarch64-apple-darwin"])
                or set(option_values("--package", "-p")) != packages
                or set(option_values("--bin")) != bins
                or set(option_values("--example")) != examples
                or not any(feature.rsplit("/", 1)[-1] == "semantic-search" for feature in features)
                or any(feature.rsplit("/", 1)[-1] == "test-helpers" for feature in features)):
            raise NotRun("Cargo argv does not describe the required optimized build lane")
        records = [json.loads(line) for line in checked_bytes(lane["cargo_jsonl"]).splitlines()
                   if line.strip().startswith(b"{")]
        if not any(item.get("reason") == "build-finished" and item.get("success") is True
                   for item in records):
            raise NotRun("Cargo did not report build success")
        artifacts = [item for item in records if item.get("reason") == "compiler-artifact"]
        if any("test-helpers" in item.get("features", []) for item in artifacts):
            raise NotRun("optimized build contains test-helpers")
        if not any(item.get("target", {}).get("name") == "forgeplan_core"
                   and "lib" in item["target"].get("kind", [])
                   and "semantic-search" in item.get("features", [])
                   and f"/crates/forgeplan-core#" in item.get("package_id", "")
                   for item in artifacts):
            raise NotRun("missing semantic Core library compiler record")
        return artifacts

    # An example activates dev-dependencies. Building it with the two app
    # packages would unify their dev-only Core features into the shipping bins.
    shipping = cargo_records(build, {"forgeplan", "forgeplan-mcp"}, {"forgeplan", "forgeplan-mcp"}, set())
    resident = cargo_records(build["probe"], {"forgeplan-core"}, set(), {"embedding_latency_probe"})
    targets = {"candidate": (shipping, "forgeplan", "bin", "forgeplan-cli"),
               "standalone": (shipping, "forgeplan-mcp", "bin", "forgeplan-mcp"),
               "resident_probe": (resident, "embedding_latency_probe", "example", "forgeplan-core")}
    for name, (records, target, kind, package) in targets.items():
        item = provenance[name]
        matches = [record for record in records
                   if record.get("target", {}).get("name") == target
                   and kind in record.get("target", {}).get("kind", [])
                   and f"/crates/{package}#" in record.get("package_id", "")
                   and not record.get("profile", {}).get("test")]
        if len(matches) != 1:
            raise NotRun(f"missing or ambiguous Cargo artifact: {name}")
        artifact = matches[0]
        features = artifact.get("features", [])
        profile = artifact["profile"]
        if (str(profile.get("opt_level")) != "z" or profile.get("debug_assertions") is not False
                or "semantic-search" not in features or "test-helpers" in features
                or item.get("profile") != "dist" or sorted(item.get("features", [])) != sorted(features)
                or Path(artifact.get("executable") or "") != binaries[name]):
            raise NotRun(f"Cargo artifact mismatch: {name}")
        executable(binaries[name], item["sha256"])
        require_arm64_macho(binaries[name])
    baseline = provenance["baseline"]
    brew = baseline["homebrew"]
    if (brew["version"] != "0.39.0" or brew["archive_sha256"] !=
            "bf8e088c42f37fe3411a6a855e9c55a4d97430e40ac0b3eb16a38d4ee57100e4" or
            baseline["sha256"] != "31e2411b223a6900c0d98e3d22cc52c7a97910aa0ceccccdf3c50ed854507eb2"):
        raise NotRun("baseline Homebrew identity mismatch")
    if (binaries["baseline"] != BREW_ROOT / "bin/forgeplan" or
            Path(brew["install_receipt"]["path"]) != BREW_ROOT / "INSTALL_RECEIPT.json" or
            Path(brew["formula"]["path"]) != BREW_ROOT / ".brew/forgeplan.rb"):
        raise NotRun("baseline must use the installed Homebrew binary and receipts")
    checked_bytes(brew["install_receipt"])
    if brew["archive_sha256"].encode() not in checked_bytes(brew["formula"]):
        raise NotRun("Homebrew formula does not bind the archive")
    executable(binaries["baseline"], baseline["sha256"])


def cache_inventory(cache: Path) -> Dict[str, str]:
    repo = cache / "models--BAAI--bge-m3"
    try:
        revision = (repo / "refs/main").read_text().strip()
    except OSError as error:
        raise NotRun("offline BGE-M3 revision missing") from error
    if len(revision) != 40 or any(c not in "0123456789abcdef" for c in revision):
        raise NotRun("invalid cached model revision")
    snapshot = repo / "snapshots" / revision
    result = {}
    for name in ("config.json", "tokenizer.json", "tokenizer_config.json", "onnx/model.onnx", "onnx/model.onnx_data"):
        path = snapshot / name
        if not path.is_file() or not path.stat().st_size:
            raise NotRun(f"missing cached model file: {path}")
        result[name] = sha(path)
    result["revision"] = revision
    return result


def source(number: int, revision: int) -> bytes:
    target = (number % COUNT) + 1
    return (f"---\nid: NOTE-{number:04d}\nkind: note\nstatus: draft\n"
            f"title: Fixture {number:04d} revision {revision:06d}\ndepth: tactical\n"
            f"tags: [fixture, revision{revision:06d}]\nlinks:\n"
            f"- target: NOTE-{target:04d}\n  relation: relates_to\n---\n\n"
            f"## Credential lifetime\n\nAuthentication credentials must expire after fifteen minutes. "
            f"Fixture {number:04d} revision {revision:06d}.\n").encode()


def source_path(root: Path, number: int) -> Path:
    return root / ".forgeplan" / "notes" / f"NOTE-{number:04d}-fixture.md"


def apply_edits(root: Path, sample: int) -> List[Tuple[int, int, str]]:
    changed = []
    for offset in range(3):
        number = ((sample * 3 + offset) % COUNT) + 1
        revision = sample + 1
        path = source_path(root, number)
        before = path.stat()
        data = source(number, revision)
        require(path.read_bytes() != data, "edit did not change canonical bytes")
        require(len(data) == before.st_size, "same-size control failed")
        path.write_bytes(data)
        os.utime(path, ns=(before.st_atime_ns, before.st_mtime_ns))
        after = path.stat()
        require(after.st_size == before.st_size and after.st_mtime_ns == before.st_mtime_ns,
                "same-mtime control failed")
        changed.append((number, revision, hashlib.sha256(data).hexdigest()))
    require(len({item[0] for item in changed}) == 3, "edit control is not distinct")
    return changed


def manifest(root: Path) -> Dict[str, Any]:
    index = root / ".forgeplan/lance"
    current = json.loads((index / "CURRENT.json").read_text())
    rel = Path(current["manifest_path"])
    require(not rel.is_absolute() and ".." not in rel.parts, "unsafe manifest path")
    data = (index / rel).read_bytes()
    require(hashlib.sha256(data).hexdigest() == current["manifest_sha256"], "manifest checksum")
    result = json.loads(data)
    require(result["generation_id"] == current["generation_id"], "manifest generation")
    return result


def publication(root: Path) -> Tuple[bytes, Dict[str, Any]]:
    current = (root / ".forgeplan/lance/CURRENT.json").read_bytes()
    return current, manifest(root)


def verify_transition(before: Tuple[bytes, Dict[str, Any]],
                      after: Tuple[bytes, Dict[str, Any]],
                      changes: List[Tuple[int, int, str]]) -> None:
    if not changes:
        require(before == after, "no-op changed CURRENT or manifest")
        return
    old = {e["relative_path"]: e for e in before[1]["source_entries"]}
    new = {e["relative_path"]: e for e in after[1]["source_entries"]}
    require(old.keys() == new.keys(), "publication changed canonical inventory")
    expected = {f"notes/NOTE-{number:04d}-fixture.md" for number, _, _ in changes}
    require(len(expected) == 3, "expected three unique canonical paths")
    require({path for path in old
             if {k: v for k, v in old[path].items() if k != "observed_at"}
             != {k: v for k, v in new[path].items() if k != "observed_at"}} == expected,
            "publication changed paths other than the three intended edits")


def expected_input_digest(number: int, revision: int) -> str:
    text = source(number, revision).decode("utf-8")
    body = text.split("\n---\n", 1)[1].lstrip("\n")
    title = f"Fixture {number:04d} revision {revision:06d}"
    return hashlib.sha256((title + " " + body[:2000]).encode("utf-8")).hexdigest()


def verify_semantic_bindings(entries: List[Dict[str, Any]],
                             changes: List[Tuple[int, int, str]],
                             profile: str) -> None:
    by_path = {entry["relative_path"]: entry for entry in entries}
    for number, revision, _ in changes:
        path = f"notes/NOTE-{number:04d}-fixture.md"
        entry = by_path.get(path, {})
        require(entry.get("input_digest") == expected_input_digest(number, revision)
                and entry.get("profile_id") == profile and entry.get("semantic_state") == "ready",
                f"stale semantic binding: {path}")


def verify_structural_quarantine(entries: List[Dict[str, Any]],
                                 changes: List[Tuple[int, int, str]]) -> None:
    by_path = {entry["relative_path"]: entry for entry in entries}
    for number, revision, _ in changes:
        path = f"notes/NOTE-{number:04d}-fixture.md"
        entry = by_path.get(path, {})
        require(entry.get("input_digest") == expected_input_digest(number, revision)
                and entry.get("semantic_state") in ("pending", "unavailable", "failed"),
                f"changed input remains semantically eligible: {path}")


def verify_edit_controls(root: Path, changes: List[Tuple[int, int, str]]) -> None:
    if not changes:
        return
    require(len(changes) == 3 and len({number for number, _, _ in changes}) == 3,
            "edit control must name exactly three distinct artifacts")
    for number, revision, digest in changes:
        require(1 <= number <= COUNT and revision > 0, "invalid edited artifact control")
        expected = source(number, revision)
        require(hashlib.sha256(expected).hexdigest() == digest and
                source_path(root, number).read_bytes() == expected,
                f"canonical edit differs from controlled bytes: NOTE-{number:04d}")


def verify_manifest(root: Path, changes: List[Tuple[int, int, str]]) -> Dict[str, Any]:
    verify_edit_controls(root, changes)
    result = manifest(root)
    coverage = result["coverage"]
    require(coverage["expected"] == COUNT and coverage["read"] == COUNT and
            all(coverage[x] == 0 for x in ("invalid", "unavailable", "excluded")),
            "incomplete fixture coverage")
    entries = {entry["relative_path"]: entry for entry in result["source_entries"]}
    require(len(entries) == COUNT, "incorrect published entry count")
    expected_paths = {f"notes/NOTE-{number:04d}-fixture.md" for number in range(1, COUNT + 1)}
    require(set(entries) == expected_paths, "published canonical path inventory mismatch")
    keys = [entry.get("canonical_key") for entry in entries.values()]
    require(all(isinstance(key, str) and key for key in keys) and len(set(keys)) == COUNT,
            "published canonical key inventory invalid")
    for number in range(1, COUNT + 1):
        path = f"notes/NOTE-{number:04d}-fixture.md"
        raw = source_path(root, number).read_bytes()
        revision = int(raw.decode("utf-8").split("revision ", 1)[1][:6])
        entry = entries[path]
        require(entry.get("canonical_key") == f"NOTE-{number:04d}" and
                entry.get("source_digest") == hashlib.sha256(raw).hexdigest() and
                entry.get("input_digest") == expected_input_digest(number, revision),
                f"stale published source or embedding input {number}")
    return result


def verify_pinned_readback(result: Dict[str, Any], changes: List[Tuple[int, int, str]],
                           generation: str, current_sha256: str, manifest_sha256: str) -> None:
    require(result.get("generation_id") == generation, "pinned readback generation mismatch")
    for field, expected in (("current_sha256_before", current_sha256),
                            ("current_sha256_after", current_sha256),
                            ("manifest_sha256_before", manifest_sha256),
                            ("manifest_sha256_after", manifest_sha256)):
        require(result.get(field) == expected, f"pinned readback {field} mismatch")
    require(all(isinstance(result.get(field), int) and result[field] > 0
                for field in ("artifacts_version", "relations_version")), "invalid pinned table versions")
    rows = result.get("rows")
    require(isinstance(rows, list) and len(rows) == 3, "pinned readback must return three rows")
    by_key = {row.get("canonical_key"): row for row in rows if isinstance(row, dict)}
    require(len(by_key) == 3, "duplicate or invalid pinned row")
    for number, revision, digest in changes:
        key = f"NOTE-{number:04d}"
        row = by_key.get(key, {})
        expected_body = source(number, revision).decode("utf-8").split("\n---\n", 1)[1].lstrip("\n")
        tags = row.get("tags")
        require(row.get("id") == key and row.get("title") == f"Fixture {number:04d} revision {revision:06d}"
                and row.get("body") == expected_body and row.get("source_digest") == digest,
                f"pinned artifact content mismatch: {key}")
        require(isinstance(tags, list) and len(tags) == 2 and
                set(tags) == {"fixture", f"revision{revision:06d}"}, f"pinned tags mismatch: {key}")
        links = row.get("links")
        require(isinstance(links, list) and len(links) == 1 and
                {(link.get("target"), link.get("relation")) for link in links} ==
                {(f"NOTE-{(number % COUNT) + 1:04d}", "relates_to")}, f"pinned links mismatch: {key}")


def verify_read(result: Dict[str, Any], number: int, revision: int) -> None:
    require(result.get("id") == f"NOTE-{number:04d}", "wrong readback ID")
    require(result.get("title") == f"Fixture {number:04d} revision {revision:06d}", "stale title")
    expected_body = source(number, revision).decode("utf-8").split("\n---\n", 1)[1].lstrip("\n")
    require(result.get("body") == expected_body, "stale body")
    tags = result.get("tags")
    require(isinstance(tags, list) and len(tags) == 2 and
            set(tags) == {"fixture", f"revision{revision:06d}"}, "stale tags")
    links = result.get("links", {})
    outbound = links.get("outbound", [])
    inbound = links.get("inbound", [])
    require(len(outbound) == 1 and
            {(link.get("target"), link.get("relation")) for link in outbound} ==
            {(f"NOTE-{(number % COUNT) + 1:04d}", "relates_to")}, "wrong outbound links")
    require(len(inbound) == 1 and
            {(link.get("source"), link.get("relation")) for link in inbound} ==
            {(f"NOTE-{((number - 2) % COUNT) + 1:04d}", "relates_to")}, "wrong inbound links")


def verify_legacy_semantic_binding(result: Dict[str, Any], marker: Dict[str, Any]) -> None:
    digests = ("source_set_digest", "profile_digest", "model_snapshot_digest", "legacy_source_digest")
    require(all(isinstance(result.get(field), str) and re.fullmatch(r"[0-9a-f]{64}", result[field])
                for field in digests), "legacy binding digest missing or malformed")
    require(result.get("snapshot_id") == result["source_set_digest"],
            "legacy search did not name the captured source set")
    # The canonical read census and the persisted V5 source index hash
    # different inputs. Bind the V5 proof directly to the published marker.
    embedding = marker.get("embeddings")
    semantic = marker.get("semantic")
    require(marker.get("version") == 5 and marker.get("completed") is True
            and marker.get("document_count") == result.get("expected_rows")
            and marker.get("source_digest") == result["legacy_source_digest"]
            and isinstance(embedding, dict) and isinstance(semantic, dict)
            and embedding.get("profile_digest") == result["profile_digest"]
            and semantic.get("active_profile_digest") == result["profile_digest"]
            and embedding.get("snapshot_digest") == result["model_snapshot_digest"],
            "legacy search proof differs from the published marker")
    require(all(type(result.get(field)) is int and result[field] > 0 for field in (
        "pinned_artifacts_version", "pinned_relations_version", "pinned_evidence_version",
    )), "legacy table versions missing")


class Driver:
    def __init__(self, scratch: Path, cache: Path, timeout: float, git: Path) -> None:
        self.scratch, self.timeout = scratch.resolve(strict=True), timeout
        scratch = self.scratch
        self.home = scratch / "home"
        self.home.mkdir(mode=0o700)
        self.tmp = scratch / "tmp"
        self.tmp.mkdir(mode=0o700)
        self.env = {"PATH": str(git.parent) + ":/usr/bin:/bin:/usr/sbin:/sbin", "HOME": str(self.home),
                    "USERPROFILE": str(self.home), "TMPDIR": str(self.tmp),
                    "XDG_CONFIG_HOME": str(self.home / "config"),
                    "XDG_DATA_HOME": str(self.home / "data"),
                    "XDG_CACHE_HOME": str(self.home / "cache"),
                    "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": "/dev/null",
                    "GIT_TERMINAL_PROMPT": "0", "FORGEPLAN_MODEL_CACHE": str(cache),
                    "HF_HUB_OFFLINE": "1", "TRANSFORMERS_OFFLINE": "1", "NO_COLOR": "1"}
        (self.home / ".forgeplan").mkdir(mode=0o700)
        (self.home / ".forgeplan/models").symlink_to(cache, target_is_directory=True)
        # Seatbelt matches physical paths. The worker redirects stderr to
        # /dev/null; no other device or outside-tree write is admitted.
        escaped = str(scratch).replace('\\', '\\\\').replace('"', '\\"')
        self.policy = ('(version 1)(allow default)(deny network*)(deny file-write*)'
                       f'(allow file-write* (subpath "{escaped}"))'
                       '(allow file-write-data (literal "/dev/null"))')
        self.rows: List[Dict[str, Any]] = []
        self.receipt: Dict[str, Any] = {"verdict": "NOT_RUN", "rows": self.rows}
        self.active: Any = None
        self.receipt["commands"] = []

    def save(self) -> None:
        (self.scratch / "receipt.json").write_text(json.dumps(self.receipt, indent=2, sort_keys=True))

    def command(self, binary: Path, root: Path, args: List[str], *, timing: bool = False) -> Tuple[float, str]:
        argv = ["/usr/bin/sandbox-exec", "-p", self.policy, str(binary), *args]
        event: Dict[str, Any] = {"argv": argv, "cwd": str(root)}
        (self.active.setdefault("commands", []) if self.active is not None
         else self.receipt["commands"]).append(event)
        env = {**self.env, "FORGEPLAN_RECONCILE_TIMING": "1"} if timing else self.env
        start = time.perf_counter_ns()
        try:
            process = subprocess.Popen(argv, cwd=str(root), env=env, stdout=subprocess.PIPE,
                                       stderr=subprocess.PIPE, start_new_session=True)
        except OSError as error:
            event.update(exit=None, elapsed_ms=(time.perf_counter_ns() - start) / 1e6,
                         stdout_base64="", stderr_base64="", spawn_error=str(error))
            raise
        timed_out = False
        try:
            stdout, stderr = process.communicate(timeout=self.timeout)
            ended = time.perf_counter_ns()
        except subprocess.TimeoutExpired:
            timed_out = True
            kill_group(process.pid)
            stdout, stderr = process.communicate()
            ended = time.perf_counter_ns()
        kill_group(process.pid)
        event.update(exit=process.returncode, timeout=timed_out,
                     elapsed_ms=(ended - start) / 1e6,
                     stdout=stdout.decode(errors="replace"), stderr=stderr.decode(errors="replace"),
                     stdout_base64=base64.b64encode(stdout).decode("ascii"),
                     stderr_base64=base64.b64encode(stderr).decode("ascii"))
        if timed_out or process.returncode:
            raise ProtocolError(f"{args!r} {'timed out' if timed_out else f'exited {process.returncode}'}")
        return event["elapsed_ms"], event["stdout"]

    def setup(self, binary: Path, name: str) -> Path:
        parent = self.scratch / name
        parent.mkdir(mode=0o700)
        root = parent / "workspace"
        root.mkdir(mode=0o700)
        self.command(binary, root, ["init", "-y"])
        for number in range(1, COUNT + 1):
            source_path(root, number).write_bytes(source(number, 0))
        if name == "baseline":
            self.command(binary, root, ["setup", "--skip-model", "--skip-alias", "--skip-hooks"])
        else:
            self.command(binary, root, ["setup", "--semantic"])
        self.command(binary, root, ["index"])
        verify_manifest(root, [])
        return root

    def baseline_semantic(self, binary: Path, root: Path) -> None:
        _, version = self.command(binary, root, ["--version"])
        require(version.strip() == "forgeplan 0.39.0", "baseline version mismatch")
        query = "Authentication credentials expire after fifteen minutes. Fixture 0001 revision 000000"
        try:
            _, output = self.command(binary, root, ["search", query, "--semantic", "--json", "--limit", "100"])
            result = json.loads(output)
            require(isinstance(result, dict), "baseline semantic response is not an object")
            observed = (result.get("mode") == "semantic" and result.get("semantic_available") is True
                        and any(hit.get("id") == "NOTE-0001" and hit.get("title") == "Fixture 0001 revision 000000"
                                for hit in result.get("results", [])))
            self.receipt["baseline_semantic"] = {"response": result, "semantic_observed": observed,
                                                  "cached_profile_binding": "NOT_PROVEN"}
        except (ProtocolError, ValueError) as error:
            self.receipt["baseline_semantic"] = {"error": str(error), "semantic_observed": False,
                                                  "cached_profile_binding": "NOT_PROVEN"}
        self.save()

    def legacy_semantic(self, binary: Path) -> None:
        parent = self.scratch / "legacy"
        parent.mkdir(mode=0o700)
        root = parent / "workspace"
        root.mkdir(mode=0o700)
        self.command(binary, root, ["init", "-y"])
        for number in range(1, COUNT + 1):
            source_path(root, number).write_bytes(source(number, 0))
        self.command(binary, root, ["setup", "--semantic"])
        changes = apply_edits(root, 0)
        number, revision, _ = changes[0]
        query = f"Authentication credentials expire after fifteen minutes. Fixture {number:04d} revision {revision:06d}"
        _, output = self.command(binary, root, ["search", query, "--semantic", "--json",
                                                 "--json-version", "2", "--limit", "100"])
        envelope = json.loads(output)
        require(envelope.get("ok") is True and envelope.get("meta", {}).get("v") == 2,
                "legacy semantic v2 envelope missing")
        result = envelope["result"]
        require(result.get("index") == "identity-v5" and result.get("mode") == "semantic"
                and result.get("semantic_available") is True and result.get("eligible_rows", 0) > 0,
                "legacy semantic proof missing")
        marker = json.loads((root / ".forgeplan/lance/IDENTITY_V5.json").read_bytes())
        verify_legacy_semantic_binding(result, marker)
        hits = [hit for hit in result["results"] if hit.get("id") == f"NOTE-{number:04d}"
                and hit.get("title") == f"Fixture {number:04d} revision {revision:06d}"]
        require(len(hits) == 1 and hits[0].get("canonical_key"), "fresh legacy semantic target missing")
        _, readback = self.command(binary, root, ["get", f"NOTE-{number:04d}", "--json"])
        record = json.loads(readback)
        require(record.get("canonical_key") == hits[0]["canonical_key"], "legacy canonical key mismatch")
        verify_read(record, number, revision)
        self.receipt["legacy_semantic"] = {"proof": result, "inputs": changes}
        self.save()

    def cli_sample(self, binary: Path, root: Path, changes: List[Tuple[int, int, str]],
                   before: Tuple[bytes, Dict[str, Any]], candidate: bool) -> float:
        ms, output = self.command(binary, root, ["list", "--json"], timing=candidate)
        event = self.active["commands"][-1]
        stderr = event["stderr"]
        diagnostics = re.findall(r"(?m)^reconciled: ([0-9]+) file\(s\)$", stderr)
        require(diagnostics == (["3"] if changes else []), "incorrect reconciliation diagnostic")
        if candidate:
            self.active["phase_ns"] = phase_ns(stderr, ms)
        published = verify_manifest(root, changes)
        verify_transition(before, publication(root), changes)
        if changes:
            verify_structural_quarantine(published["source_entries"], changes)
            current_before = (root / ".forgeplan/lance/CURRENT.json").read_bytes()
            descriptor = json.loads(current_before)
            keys = [f"NOTE-{number:04d}" for number, _, _ in changes]
            _, pinned_output = self.command(self.resident_binary, root, [
                "--readback", str(root / ".forgeplan/lance"), *keys])
            pinned = json.loads(pinned_output)
            current_after = (root / ".forgeplan/lance/CURRENT.json").read_bytes()
            require(current_before == current_after, "CURRENT changed during pinned readback")
            verify_pinned_readback(pinned, changes, published["generation_id"],
                                   hashlib.sha256(current_before).hexdigest(), descriptor["manifest_sha256"])
            self.active["pinned_readback"] = pinned
        result = json.loads(output)
        require(isinstance(result, list) and len(result) == COUNT, "list inventory incomplete")
        by_id = {row.get("id"): row for row in result if isinstance(row, dict)}
        require(len(by_id) == COUNT, "list inventory contains duplicate or invalid IDs")
        for number in range(1, COUNT + 1):
            item = by_id.get(f"NOTE-{number:04d}", {})
            require(item.get("title") == f"Fixture {number:04d} revision {self.revision(root, number):06d}",
                    f"list readback mismatch: NOTE-{number:04d}")
            if candidate:
                require(item.get("canonical_key") == f"NOTE-{number:04d}", "list canonical key mismatch")
        return ms

    @staticmethod
    def revision(root: Path, number: int) -> int:
        text = source_path(root, number).read_text()
        return int(text.split("revision ", 1)[1][:6])

    def compare(self, baseline: Path, candidate: Path, roots: Dict[str, Path], mode: str) -> None:
        for index in range(WARMUP + SAMPLES):
            warm = index < WARMUP
            sample = index - WARMUP if not warm else index
            row: Dict[str, Any] = {"series": mode, "sample": sample, "warmup": warm,
                                   "order": "baseline-first" if index % 2 == 0 else "candidate-first"}
            self.rows.append(row)
            self.active = row
            try:
                before = {"candidate": publication(roots["candidate"])}
                changes = {"candidate": apply_edits(roots["candidate"], index) if mode == "edits" else []}
                if self.baseline_usable:
                    try:
                        before["baseline"] = publication(roots["baseline"])
                        changes["baseline"] = apply_edits(roots["baseline"], index) if mode == "edits" else []
                        require(changes["baseline"] == changes["candidate"], "unequal paired inputs")
                    except (OSError, ValueError, KeyError, ProtocolError) as error:
                        self.baseline_usable = False
                        row["baseline_error"] = f"{type(error).__name__}: {error}"
                for label in (("baseline", "candidate") if index % 2 == 0 else ("candidate", "baseline")):
                    if label == "baseline" and not self.baseline_usable:
                        continue
                    binary = baseline if label == "baseline" else candidate
                    try:
                        row[label + "_ms"] = self.cli_sample(binary, roots[label], changes[label], before[label], label == "candidate")
                    except (OSError, ValueError, KeyError, ProtocolError) as error:
                        if label == "candidate":
                            raise
                        self.baseline_usable = False
                        row["baseline_error"] = f"{type(error).__name__}: {error}"
                row["inputs"] = changes["candidate"]
            except Exception as error:
                row["error"] = f"{type(error).__name__}: {error}"
                raise
            finally:
                self.save()
                self.active = None

    def process_semantic(self, binary: Path, root: Path, profile_id: str) -> None:
        for index in range(WARMUP + SAMPLES):
            warm = index < WARMUP
            row: Dict[str, Any] = {"series": "per_process_semantic", "warmup": warm,
                                   "sample": index if warm else index - WARMUP}
            self.rows.append(row)
            self.active = row
            try:
                changes = apply_edits(root, index + 2 * (WARMUP + SAMPLES))
                number, revision, _ = changes[0]
                query = f"Authentication credentials expire after fifteen minutes. Fixture {number:04d} revision {revision:06d}"
                row["ms"], output = self.command(binary, root, ["search", query, "--semantic", "--json", "--limit", "100"])
                result = json.loads(output)
                require(result.get("mode") == "semantic" and result.get("semantic_available") is True
                        and result.get("eligible_rows", 0) > 0, "CLI semantic query unavailable")
                published = verify_manifest(root, changes)
                require(result.get("source_set_digest") == published.get("source_set_digest"),
                        "CLI semantic source drift")
                entries = [entry for entry in published["source_entries"] if any(
                    entry["relative_path"].endswith(f"NOTE-{n:04d}-fixture.md") for n, _, _ in changes)]
                target = next(e for e in entries if e["relative_path"] == f"notes/NOTE-{number:04d}-fixture.md")
                require(any(hit.get("id") == f"NOTE-{number:04d}" and
                            hit.get("title") == f"Fixture {number:04d} revision {revision:06d}" and
                            hit.get("canonical_key") == target["canonical_key"]
                            for hit in result.get("results", [])), "fresh requested CLI semantic answer missing")
                verify_semantic_bindings(entries, changes, profile_id)
                require(manifest(root)["generation_id"] == published["generation_id"], "CLI generation drift")
                row.update(inputs=changes, generation=published["generation_id"],
                           source_set_digest=published["source_set_digest"], bindings=entries,
                           results=result["results"])
            except Exception as error:
                row["error"] = f"{type(error).__name__}: {error}"
                raise
            finally:
                self.save()
                self.active = None

    def resident_probe(self, binary: Path, model: Dict[str, str]) -> str:
        _, output = self.command(binary, self.scratch, [])
        events = [json.loads(line) for line in output.splitlines()]
        require(len(events) == WARMUP + SAMPLES + 2, "incomplete resident probe")
        profile, complete = events[0], events[-1]
        require(profile.get("type") == "profile" and profile.get("profile_id") and
                profile.get("revision") == model["revision"] and
                profile.get("profile", {}).get("body_prefix_chars") == 2000 and
                complete == {"type": "complete", "profile_id": profile["profile_id"]},
                "resident probe profile mismatch")
        details = profile["profile"]
        require(details.get("model_repo") == "BAAI/bge-m3" and
                details.get("tokenizer_checksum") == model["tokenizer.json"] and
                details.get("tokenizer_config_checksum") == model["tokenizer_config.json"] and
                set(details.get("weights_checksums", [])) ==
                {model["onnx/model.onnx"], model["onnx/model.onnx_data"]},
                "resident profile does not bind approved model bytes")
        queries = set()
        for event in events[1:-1]:
            require(event.get("type") == "sample" and event.get("dimensions") == 1024 and
                    len(event.get("vector_sha256", "")) == 64, "invalid resident embedding proof")
            queries.add(event.get("query"))
            self.rows.append({**event, "series": "resident_model"})
        require(len(queries) == WARMUP + SAMPLES and None not in queries,
                "resident probe queries are not distinct")
        series(self.rows, "resident_model")
        self.receipt["resident_profile"] = profile
        self.save()
        return profile["profile_id"]

    def mcp(self, binary: Path, root: Path, profile_id: str) -> None:
        process = subprocess.Popen(["/usr/bin/sandbox-exec", "-p", self.policy, str(binary),
                                    "--workspace", str(root)],
                                   cwd=str(root), env=self.env, stdin=subprocess.PIPE,
                                   stdout=subprocess.PIPE, stderr=(self.scratch / "mcp.stderr").open("wb"),
                                   bufsize=0, start_new_session=True)
        serial = 0
        pending = bytearray()
        def send(message: Dict[str, Any]) -> None:
            assert process.stdin is not None
            process.stdin.write(json.dumps(message).encode() + b"\n")
            process.stdin.flush()
        def rpc(method: str, params: Dict[str, Any]) -> Dict[str, Any]:
            nonlocal serial
            serial += 1
            send({"jsonrpc": "2.0", "id": serial, "method": method, "params": params})
            assert process.stdout is not None
            deadline = time.monotonic() + self.timeout
            while True:
                try:
                    line = read_frame(process.stdout.fileno(), pending, deadline)
                except ProtocolError:
                    if self.active is not None:
                        self.active["partial_frame_base64"] = base64.b64encode(pending).decode("ascii")
                    raise
                if self.active is not None:
                    self.active.setdefault("mcp_stdout", []).append(line.decode(errors="replace"))
                    self.active.setdefault("mcp_stdout_base64", []).append(base64.b64encode(line).decode("ascii"))
                message = json.loads(line)
                if message.get("id") == serial:
                    require("error" not in message, f"MCP error: {message}")
                    return message["result"]
        try:
            rpc("initialize", {"protocolVersion": "2024-11-05", "capabilities": {},
                               "clientInfo": {"name": "incremental-measurement", "version": "1"}})
            send({"jsonrpc": "2.0", "method": "notifications/initialized"})
            for index in range(WARMUP + SAMPLES):
                warm = index < WARMUP
                row = {"series": "warm_mcp_semantic", "warmup": warm,
                       "sample": index if warm else index - WARMUP}
                row["command"] = [str(binary), "--workspace", str(root)]
                self.rows.append(row)
                self.active = row
                start = None
                try:
                    changes = apply_edits(root, index + WARMUP + SAMPLES)
                    number, revision, _ = changes[0]
                    query = f"Authentication credentials expire after fifteen minutes. Fixture {number:04d} revision {revision:06d}"
                    row["request"] = {"tool": "forgeplan_constellation_search", "query": query,
                                      "limit": 100, "workspace": str(root)}
                    start = time.perf_counter_ns()
                    response = rpc("tools/call", {"name": "forgeplan_constellation_search",
                                   "arguments": {"query": query, "limit": 100, "workspace": str(root)}})
                    row["ms"] = (time.perf_counter_ns() - start) / 1e6
                    require(not response.get("isError"), str(response))
                    payload = response.get("structuredContent")
                    if payload is None:
                        payload = json.loads("\n".join(c["text"] for c in response.get("content", []) if c.get("type") == "text"))
                    require(payload.get("mode") == "semantic" and payload.get("semantic_available") is True
                            and payload.get("eligible_rows", 0) > 0 and payload.get("profile_id"), "semantic query unavailable")
                    require(payload["profile_id"] == profile_id, "MCP cached model profile mismatch")
                    published = verify_manifest(root, changes)
                    require(payload.get("generation_id") == published["generation_id"], "semantic generation drift")
                    entries = [entry for entry in published["source_entries"] if any(
                        entry["relative_path"].endswith(f"NOTE-{number:04d}-fixture.md") for number, _, _ in changes)]
                    target = next(e for e in entries if e["relative_path"] == f"notes/NOTE-{number:04d}-fixture.md")
                    hits = payload.get("hits", [])
                    section_keys = {section["section_key"] for section in published.get("section_bindings", [])
                                    if section.get("parent_key") == target["canonical_key"]
                                    and section.get("profile_id") == profile_id
                                    and section.get("semantic_state") == "ready"}
                    require(any(hit.get("display_id") == f"NOTE-{number:04d}" and
                                hit.get("title") == f"Fixture {number:04d} revision {revision:06d}" and
                                (hit.get("canonical_key") == target["canonical_key"] or
                                 (hit.get("parent_key") == target["canonical_key"] and
                                  hit.get("canonical_key") in section_keys))
                                for hit in hits), "fresh requested MCP semantic answer missing")
                    verify_semantic_bindings(entries, changes, payload["profile_id"])
                    require(manifest(root)["generation_id"] == published["generation_id"], "generation changed during verification")
                    row.update(generation=payload["generation_id"], profile=payload["profile_id"],
                               source_set_digest=published["source_set_digest"],
                               inputs=changes, bindings=entries, hits=hits)
                except Exception as error:
                    if start is not None and "ms" not in row:
                        row["ms"] = (time.perf_counter_ns() - start) / 1e6
                    row["exit"] = process.poll()
                    row["stderr_path"] = str(self.scratch / "mcp.stderr")
                    row["error"] = f"{type(error).__name__}: {error}"
                    raise
                finally:
                    self.save()
                    self.active = None
        finally:
            failed = sys.exc_info()[0] is not None
            if process.stdin:
                process.stdin.close()
            timed_out = False
            try:
                process.wait(timeout=self.timeout)
            except subprocess.TimeoutExpired:
                timed_out = True
                kill_group(process.pid)
                process.wait()
            kill_group(process.pid)
            eof = False
            trailing = bytearray(pending)
            deadline = time.monotonic() + self.timeout
            while time.monotonic() < deadline:
                ready, _, _ = select.select([process.stdout], [], [], max(0, deadline - time.monotonic()))
                if not ready:
                    break
                chunk = os.read(process.stdout.fileno(), 65536)
                if not chunk:
                    eof = True
                    break
                trailing.extend(chunk)
                if len(trailing) > 8 * 1024 * 1024:
                    break
            shutdown = {"exit": process.returncode, "timeout": timed_out, "eof": eof,
                        "trailing_stdout_base64": base64.b64encode(trailing).decode("ascii"),
                        "stderr_base64": base64.b64encode((self.scratch / "mcp.stderr").read_bytes()).decode("ascii")}
            self.receipt["mcp_shutdown"] = shutdown
            self.save()
            if not failed and (timed_out or process.returncode != 0 or not eof):
                raise ProtocolError(f"MCP shutdown failed: {shutdown}")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("baseline", "candidate", "standalone", "resident-probe", "provenance", "model-cache", "scratch", "git"):
        parser.add_argument("--" + name, required=True, type=Path)
    parser.add_argument("--timeout", type=float, default=1200)
    args = parser.parse_args()
    driver = None
    try:
        if platform.system() != "Darwin" or not Path("/usr/bin/sandbox-exec").is_file():
            raise NotRun("macOS sandbox-exec is required")
        if not args.scratch.is_absolute() or args.scratch.exists():
            raise NotRun("scratch must be a new absolute directory")
        if not args.model_cache.is_absolute() or not args.model_cache.is_dir():
            raise NotRun("model cache must be an existing absolute directory")
        if not args.git.is_absolute() or args.git.name != "git" or not args.git.is_file() or not os.access(args.git, os.X_OK):
            raise NotRun("--git must name an absolute executable git")
        provenance_bytes = args.provenance.read_bytes()
        provenance = json.loads(provenance_bytes)
        binaries = {name: getattr(args, name) for name in ("baseline", "candidate", "standalone", "resident_probe")}
        validate_provenance(provenance, binaries)
        hashes = {name: executable(path, provenance[name]["sha256"]) for name, path in binaries.items()}
        model = cache_inventory(args.model_cache)
        args.scratch.mkdir(mode=0o700)
        driver = Driver(args.scratch, args.model_cache, args.timeout, args.git)
        driver.resident_binary = args.resident_probe
        driver.receipt.update(binary_sha256=hashes, provenance=provenance,
                              provenance_sha256=hashlib.sha256(provenance_bytes).hexdigest(), model=model,
                              git={"path": str(args.git), "sha256": sha(args.git)},
                              host={"platform": platform.platform(), "machine": platform.machine(), "python": sys.version},
                              fixture={"count": COUNT, "warmup": WARMUP, "samples": SAMPLES,
                                       "initial_sha256": hashlib.sha256(b"".join(source(i, 0) for i in range(1, COUNT + 1))).hexdigest()},
                              measurement_scope="Absolute candidate list phase and model gates only; baseline comparison is not proven")
        driver.save()
        roots = {"candidate": driver.setup(args.candidate, "candidate")}
        configs = {"candidate": sha(roots["candidate"] / ".forgeplan/config.yaml")}
        driver.baseline_usable = False
        try:
            roots["baseline"] = driver.setup(args.baseline, "baseline")
            configs["baseline"] = sha(roots["baseline"] / ".forgeplan/config.yaml")
            if configs["baseline"] == configs["candidate"]:
                driver.baseline_usable = True
                driver.baseline_semantic(args.baseline, roots["baseline"])
            else:
                driver.receipt["baseline_setup"] = {"status": "NOT_PROVEN", "error": "configuration mismatch"}
        except (OSError, ValueError, KeyError, ProtocolError, NotProven) as error:
            driver.baseline_usable = False
            driver.receipt["baseline_setup"] = {"status": "NOT_PROVEN", "error": str(error)}
        driver.receipt["config_sha256"] = configs
        driver.legacy_semantic(args.candidate)
        profile_id = driver.resident_probe(args.resident_probe, model)
        driver.compare(args.baseline, args.candidate, roots, "noop")
        driver.compare(args.baseline, args.candidate, roots, "edits")
        process_root = driver.setup(args.candidate, "process")
        driver.process_semantic(args.candidate, process_root, profile_id)
        # A separate workspace keeps the resident MCP owner out of the CLI bound.
        mcp_root = driver.setup(args.candidate, "mcp")
        driver.mcp(args.standalone, mcp_root, profile_id)
        added = ({name: paired(driver.rows, name) for name in ("noop", "edits")}
                 if driver.baseline_usable else None)
        candidate_p95 = {name: p95([r["candidate_ms"] for r in driver.rows if r["series"] == name and not r["warmup"]]) for name in ("noop", "edits")}
        phase_p95 = {name: p95([row["phase_ns"] / 1_000_000
                                for row in measured(driver.rows, name)])
                     for name in ("noop", "edits")}
        warm_mcp = series(driver.rows, "warm_mcp_semantic")
        resident = series(driver.rows, "resident_model")
        per_process = series(driver.rows, "per_process_semantic")
        driver.receipt.update(added_p95_ms=added, whole_candidate_p95_ms=candidate_p95,
                              actual_phase_p95_ms=phase_p95,
                              phase_verdict="PASS" if phase_p95["edits"] < 50 else "BOUND_FAILURE",
                              model_verdict="PASS" if warm_mcp < 1000 and resident < 1000 and per_process < 1000 else "BOUND_FAILURE",
                              paired_comparability="NOT_PROVEN",
                              warm_mcp_p95_ms=warm_mcp, resident_model_p95_ms=resident,
                              per_process_semantic_p95_ms=per_process)
        if not (phase_p95["edits"] < 50
                and warm_mcp < 1000 and resident < 1000 and per_process < 1000):
            driver.receipt["verdict"] = "BOUND_FAILURE"
        else:
            driver.receipt["verdict"] = "PASS"
        driver.save()
        return {"PASS": 0, "BOUND_FAILURE": 2, "NOT_PROVEN": 4}[driver.receipt["verdict"]]
    except NotProven as error:
        if driver is not None:
            driver.receipt.update(verdict="NOT_PROVEN", error=str(error))
            driver.save()
        print(json.dumps({"verdict": "NOT_PROVEN", "error": str(error)}), file=sys.stderr)
        return 4
    except (NotRun, OSError, ValueError, KeyError, ProtocolError, subprocess.SubprocessError) as error:
        if driver is not None:
            driver.receipt.update(verdict="ERROR", error=f"{type(error).__name__}: {error}")
            driver.save()
        print(json.dumps({"verdict": "ERROR" if driver else "NOT_RUN",
                          "error": f"{type(error).__name__}: {error}"}), file=sys.stderr)
        return 3
    finally:
        if driver is not None:
            try:
                require(args.provenance.read_bytes() == provenance_bytes, "provenance changed during run")
                validate_provenance(provenance, binaries)
                require(cache_inventory(args.model_cache) == model, "model cache changed during run")
                driver.receipt["post_run_binding"] = {"binaries": hashes, "model": model, "status": "MATCH"}
                driver.save()
            except (OSError, KeyError, ValueError, NotRun, ProtocolError) as error:
                driver.receipt.update(verdict="ERROR", post_run_binding={"status": "MISMATCH", "error": str(error)})
                driver.save()
                print(json.dumps({"verdict": "ERROR", "error": str(error)}), file=sys.stderr)
                return 3


if __name__ == "__main__":
    sys.exit(main())
