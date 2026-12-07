"""Driver arithmetic and fail-closed boundaries; these are not performance evidence."""
import hashlib
import json
import os
import time
import subprocess
import math
from pathlib import Path
import tempfile
import unittest
from unittest.mock import MagicMock, patch

import measure_incremental as measure


def rows(name="probe", paired=False):
    result = []
    for warm, count in ((True, measure.WARMUP), (False, measure.SAMPLES)):
        for index in range(count):
            row = {"series": name, "sample": index, "warmup": warm}
            if paired:
                row.update(baseline_ms=100.0, candidate_ms=100.0 + index,
                           order="baseline-first" if len(result) % 2 == 0 else "candidate-first")
            else:
                row["ms"] = float(index + 1 if not warm else 100000)
            result.append(row)
    return result


class MeasurementBoundaries(unittest.TestCase):
    @unittest.skipUnless(Path("/usr/bin/sandbox-exec").is_file(), "requires macOS Seatbelt")
    def test_sandbox_allows_worker_stderr_but_not_outside_writes(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            scratch = root / "physical"
            scratch.mkdir()
            alias = root / "alias"
            alias.symlink_to(scratch, target_is_directory=True)
            outside = root / "outside"
            driver = measure.Driver(alias, root, 10, Path("/usr/bin/git"))
            driver.command(Path("/bin/sh"), alias, ["-c", "printf ok > result; /usr/bin/true 2>/dev/null"])
            self.assertEqual((scratch / "result").read_text(), "ok")
            with self.assertRaises(measure.ProtocolError):
                driver.command(Path("/bin/sh"), alias, ["-c", 'printf leak > "$1"', "_", str(outside)])
            self.assertFalse(outside.exists())

    def test_legacy_search_binding_checks_the_published_digest_not_the_capture_digest(self):
        result = {
            "source_set_digest": "a" * 64, "snapshot_id": "a" * 64,
            "legacy_source_digest": "b" * 64, "profile_digest": "c" * 64,
            "model_snapshot_digest": "d" * 64, "expected_rows": 500,
            "pinned_artifacts_version": 8, "pinned_relations_version": 2, "pinned_evidence_version": 1,
        }
        marker = {
            "version": 5, "completed": True, "document_count": 500, "source_digest": "b" * 64,
            "embeddings": {"profile_digest": "c" * 64, "snapshot_digest": "d" * 64},
            "semantic": {"active_profile_digest": "c" * 64},
        }
        measure.verify_legacy_semantic_binding(result, marker)
        for bad_result, bad_marker in (
            (dict(result, legacy_source_digest=result["source_set_digest"]), marker),
            (dict(result, snapshot_id="b" * 64), marker),
            (dict(result, pinned_evidence_version=True), marker),
            (result, dict(marker, completed=False)),
            (result, dict(marker, semantic={"active_profile_digest": "e" * 64})),
        ):
            with self.assertRaises(measure.ProtocolError):
                measure.verify_legacy_semantic_binding(bad_result, bad_marker)

    def test_nearest_rank(self):
        self.assertEqual(measure.p95(list(range(1, 101))), 95)
        self.assertEqual(measure.p95([1, 2, 3]), 3)
        with self.assertRaises(ValueError):
            measure.p95([])
        with self.assertRaises(ValueError):
            measure.p95([math.nan])

    def test_phase_timing_is_exact_single_event_within_whole_command(self):
        event = "forgeplan_reconcile_profile_v1 elapsed_ns=1000000"
        self.assertEqual(measure.phase_ns(event, 2.0), 1000000)
        with self.assertRaises(measure.NotProven):
            measure.phase_ns("", 2.0)
        for bad in (event + "\n" + event, event + "x",
                    "forgeplan_reconcile_profile_v1 elapsed_ns=-1"):
            with self.subTest(bad=bad), self.assertRaises(measure.ProtocolError):
                measure.phase_ns(bad, 2.0)
        with self.assertRaises(measure.ProtocolError):
            measure.phase_ns(event, 0.5)

    def test_warmups_are_excluded_but_required(self):
        valid = rows()
        self.assertEqual(measure.series(valid, "probe"), 95)
        with self.assertRaises(measure.ProtocolError):
            measure.series(valid[1:], "probe")
        valid[0]["error"] = "warmup failed"
        with self.assertRaises(measure.ProtocolError):
            measure.series(valid, "probe")

    def test_short_empty_error_and_reordered_series_fail(self):
        valid = rows()
        for invalid in ([], valid[:-1], valid[:-1] + [dict(valid[-1], error="bad")],
                        valid[:-2] + [valid[-1], valid[-2]]):
            with self.subTest(length=len(invalid)), self.assertRaises(measure.ProtocolError):
                measure.series(invalid, "probe")
        valid[-1]["ms"] = math.inf
        with self.assertRaises(measure.ProtocolError):
            measure.series(valid, "probe")

    def test_paired_differences_are_per_sample_not_difference_of_percentiles(self):
        valid = rows(paired=True)
        self.assertEqual(measure.paired(valid, "probe"), 94)
        valid[-1]["order"] = "unknown"
        with self.assertRaises(measure.ProtocolError):
            measure.paired(valid, "probe")
        valid[-1]["order"] = "candidate-first"
        del valid[-1]["baseline_ms"]
        with self.assertRaises(measure.ProtocolError):
            measure.paired(valid, "probe")

    def test_binary_and_model_fail_closed(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory)
            with self.assertRaises(measure.NotRun):
                measure.executable(path / "absent", "0" * 64)
            with self.assertRaises(measure.NotRun):
                measure.cache_inventory(path)

    def test_fixture_edits_are_distinct_same_size_and_mtime(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / ".forgeplan/notes").mkdir(parents=True)
            for number in range(1, 4):
                measure.source_path(root, number).write_bytes(measure.source(number, 0))
            before = [measure.source_path(root, n).stat() for n in range(1, 4)]
            edits = measure.apply_edits(root, 0)
            self.assertEqual([item[0] for item in edits], [1, 2, 3])
            measure.verify_edit_controls(root, edits)
            wrong = list(edits)
            wrong[0] = (wrong[0][0], wrong[0][1], "0" * 64)
            with self.assertRaises(measure.ProtocolError):
                measure.verify_edit_controls(root, wrong)
            for number, old in enumerate(before, 1):
                new = measure.source_path(root, number).stat()
                self.assertEqual((old.st_size, old.st_mtime_ns), (new.st_size, new.st_mtime_ns))
            path = measure.source_path(root, 1)
            original = path.read_bytes()
            path.write_bytes(original.replace(b"expire", b"ignore", 1))
            with self.assertRaises(measure.ProtocolError):
                measure.verify_edit_controls(root, edits)
            path.write_bytes(original)
            with patch.object(measure, "source", return_value=b"wrong size"):
                with self.assertRaises(measure.ProtocolError):
                    measure.apply_edits(root, 0)

    def test_pinned_readback_rejects_wrong_materialized_rows_and_torn_pin(self):
        changes = [(number, 1, hashlib.sha256(measure.source(number, 1)).hexdigest())
                   for number in (1, 2, 3)]
        records = []
        for number, revision, digest in changes:
            key = f"NOTE-{number:04d}"
            body = measure.source(number, revision).decode().split("\n---\n", 1)[1].lstrip("\n")
            records.append({"canonical_key": key, "id": key, "title": f"Fixture {number:04d} revision 000001",
                            "body": body, "source_digest": digest, "tags": ["fixture", "revision000001"],
                            "links": [{"target": f"NOTE-{number + 1:04d}", "relation": "relates_to"}]})
        proof = {"generation_id": "generation", "current_sha256_before": "current",
                 "current_sha256_after": "current", "manifest_sha256_before": "manifest",
                 "manifest_sha256_after": "manifest", "artifacts_version": 1,
                 "relations_version": 1, "rows": records}
        measure.verify_pinned_readback(proof, changes, "generation", "current", "manifest")
        for field, value in (("body", "stale"), ("tags", ["fixture"]),
                             ("links", [{"target": "NOTE-9999", "relation": "relates_to"}])):
            altered = [dict(row) for row in records]
            altered[1][field] = value
            with self.subTest(field=field), self.assertRaises(measure.ProtocolError):
                measure.verify_pinned_readback(dict(proof, rows=altered), changes, "generation", "current", "manifest")
        with self.assertRaises(measure.ProtocolError):
            measure.verify_pinned_readback(dict(proof, current_sha256_after="other"),
                                           changes, "generation", "current", "manifest")

    def test_readback_rejects_missing_links_or_metadata(self):
        body = ("## Credential lifetime\n\nAuthentication credentials must expire after fifteen minutes. "
                "Fixture 0001 revision 000001.\n")
        value = {"id": "NOTE-0001", "title": "Fixture 0001 revision 000001",
                 "body": body, "tags": ["fixture", "revision000001"],
                 "links": {"outbound": [{"target": "NOTE-0002", "relation": "relates_to"}],
                           "inbound": [{"source": "NOTE-0500", "relation": "relates_to"}]}}
        measure.verify_read(value, 1, 1)
        for field, incorrect in (("body", body + "unexpected"),
                                 ("tags", ["fixture", "revision000001", "extra"]),
                                 ("links", {"outbound": [], "inbound": value["links"]["inbound"]})):
            with self.subTest(field=field), self.assertRaises(measure.ProtocolError):
                measure.verify_read(dict(value, **{field: incorrect}), 1, 1)

    def test_provenance_binds_emitted_targets_and_source_freeze(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            def evidence(name, data):
                path = root / name
                path.write_bytes(data)
                return {"path": str(path), "sha256": hashlib.sha256(data).hexdigest()}
            lock = evidence("Cargo.lock", b"locked")
            manifest = {"root": str(root), "files": [
                {"path": "Cargo.lock", "sha256": lock["sha256"], "bytes": 6}]}
            freeze = evidence("freeze.json", json.dumps(manifest).encode())
            binaries = {name: root / name for name in ("baseline", "candidate", "standalone", "resident_probe")}
            binaries["baseline"] = root / "bin/forgeplan"
            (root / ".brew").mkdir()
            for name in ("candidate", "standalone", "resident_probe"):
                binaries[name].write_bytes(b"\xcf\xfa\xed\xfe\x0c\x00\x00\x01\x00\x00\x00\x00\x02\x00\x00\x00")
            target_info = (("candidate", "forgeplan", "bin", "forgeplan-cli"),
                           ("standalone", "forgeplan-mcp", "bin", "forgeplan-mcp"),
                           ("resident_probe", "embedding_latency_probe", "example", "forgeplan-core"))
            artifacts = [{"reason": "compiler-artifact", "package_id": f"path+file://{root}/crates/{package}#0.39.1",
                          "target": {"name": target, "kind": [kind]},
                          "profile": {"test": False, "opt_level": "z", "debug_assertions": False},
                          "features": ["semantic-search"], "executable": str(binaries[name])}
                         for name, target, kind, package in target_info]
            core = {"reason": "compiler-artifact",
                    "package_id": f"path+file://{root}/crates/forgeplan-core#0.39.1",
                    "target": {"name": "forgeplan_core", "kind": ["lib"]},
                    "features": ["semantic-search"]}
            finished = {"reason": "build-finished", "success": True}
            shipping = [*artifacts[:2], dict(core), finished]
            resident = [artifacts[2], dict(core), finished]

            def cargo_log(name, records):
                return evidence(name, b"".join(json.dumps(item).encode() + b"\n" for item in records))

            common = ["cargo", "build", "--locked", "--offline", "--profile", "dist", "--no-default-features"]
            archive = "bf8e088c42f37fe3411a6a855e9c55a4d97430e40ac0b3eb16a38d4ee57100e4"
            provenance = {"schema_version": 2,
                          "candidate_build": {"workspace": str(root), "source_manifest": freeze,
                          "cargo_lock_sha256": lock["sha256"], "cargo_jsonl": cargo_log("shipping.jsonl", shipping),
                          "exit_code": 0, "target_triple": "aarch64-apple-darwin", "rustc_version": "rustc 1.95.0",
                          "rustc_vv": "rustc 1.95.0\nhost: aarch64-apple-darwin\n",
                          "cargo_argv": [*common, "-p", "forgeplan", "-p", "forgeplan-mcp",
                                         "--bin", "forgeplan", "--bin", "forgeplan-mcp",
                                         "--features", "forgeplan/semantic-search,forgeplan-mcp/semantic-search"],
                          "probe": {"exit_code": 0, "cargo_jsonl": cargo_log("probe.jsonl", resident),
                                    "cargo_argv": [*common, "-p", "forgeplan-core",
                                                   "--features", "semantic-search",
                                                   "--example", "embedding_latency_probe"]}},
                          "baseline": {"sha256": "31e2411b223a6900c0d98e3d22cc52c7a97910aa0ceccccdf3c50ed854507eb2",
                          "homebrew": {"version": "0.39.0", "archive_sha256": archive,
                                       "install_receipt": evidence("INSTALL_RECEIPT.json", b"receipt"),
                                       "formula": evidence(".brew/forgeplan.rb", archive.encode())}}}
            provenance.update({name: {"profile": "dist", "features": ["semantic-search"], "sha256": "x"}
                               for name in ("candidate", "standalone", "resident_probe")})
            with patch.object(measure, "executable"), patch.object(measure, "BREW_ROOT", root):
                measure.validate_provenance(provenance, binaries)
                artifacts[0]["profile"]["opt_level"] = "3"
                build = provenance["candidate_build"]
                build["cargo_jsonl"] = cargo_log("shipping.jsonl", shipping)
                with self.assertRaises(measure.NotRun):
                    measure.validate_provenance(provenance, binaries)
                artifacts[0]["profile"]["opt_level"] = "z"
                build["cargo_jsonl"] = cargo_log("shipping.jsonl", shipping)
                for lane, records, name in ((build, shipping, "shipping.jsonl"),
                                            (build["probe"], resident, "probe.jsonl")):
                    records[-2]["features"] = ["semantic-search", "test-helpers"]
                    lane["cargo_jsonl"] = cargo_log(name, records)
                    with self.subTest(log=name), self.assertRaisesRegex(measure.NotRun, "contains test-helpers"):
                        measure.validate_provenance(provenance, binaries)
                    records[-2]["features"] = ["semantic-search"]
                    lane["cargo_jsonl"] = cargo_log(name, records)
                probe = build["probe"]
                probe["cargo_jsonl"] = build["cargo_jsonl"]
                with self.assertRaisesRegex(measure.NotRun, "missing or ambiguous Cargo artifact: resident_probe"):
                    measure.validate_provenance(provenance, binaries)
                probe["cargo_jsonl"] = cargo_log("probe.jsonl", resident)
                probe["exit_code"] = 1
                with self.assertRaisesRegex(measure.NotRun, "required optimized build lane"):
                    measure.validate_provenance(provenance, binaries)
                probe["exit_code"] = 0
                provenance["candidate_build"]["cargo_argv"] += ["--target", "x86_64-apple-darwin"]
                with self.assertRaises(measure.NotRun):
                    measure.validate_provenance(provenance, binaries)
                del provenance["candidate_build"]["cargo_argv"][-2:]
                binaries["standalone"].write_bytes(b"\xcf\xfa\xed\xfe\x07\x00\x00\x01\x00\x00\x00\x00\x02\x00\x00\x00")
                with self.assertRaises(measure.NotRun):
                    measure.validate_provenance(provenance, binaries)
                binaries["standalone"].write_bytes(b"\xcf\xfa\xed\xfe\x0c\x00\x00\x01\x00\x00\x00\x00\x02\x00\x00\x00")
                provenance["candidate"]["profile"] = "debug"
                with self.assertRaises(measure.NotRun):
                    measure.validate_provenance(provenance, binaries)
                provenance["candidate"]["profile"] = "dist"
                (root / "Cargo.lock").write_bytes(b"tampered")
                with self.assertRaises(measure.NotRun):
                    measure.validate_provenance(provenance, binaries)

    def test_mcp_rejects_partial_frame_and_retains_buffer(self):
        read_fd, write_fd = os.pipe()
        try:
            os.write(write_fd, b'{"id":1')
            os.close(write_fd)
            write_fd = -1
            pending = bytearray()
            with self.assertRaises(measure.ProtocolError):
                measure.read_frame(read_fd, pending, time.monotonic() + 1)
            self.assertEqual(pending, b'{"id":1')
        finally:
            os.close(read_fd)
            if write_fd != -1:
                os.close(write_fd)

    def test_mcp_frame_deadline_and_multiple_frames(self):
        read_fd, write_fd = os.pipe()
        try:
            os.write(write_fd, b'{"id":1}\n{"id":2}\npartial')
            pending = bytearray()
            self.assertEqual(measure.read_frame(read_fd, pending, time.monotonic() + 1), b'{"id":1}\n')
            self.assertEqual(measure.read_frame(read_fd, pending, time.monotonic() + 1), b'{"id":2}\n')
            with self.assertRaises(measure.ProtocolError):
                measure.read_frame(read_fd, pending, time.monotonic())
            self.assertEqual(pending, b"partial")
        finally:
            os.close(read_fd)
            os.close(write_fd)

    def test_noop_and_exact_three_path_publication(self):
        changes = [(n, 1, "new") for n in range(1, 4)]
        entries = [{"relative_path": f"notes/NOTE-{n:04d}-fixture.md", "source_digest": "old",
                    "input_digest": "input", "profile_id": "profile", "semantic_state": "ready",
                    "observed_at": "before"} for n in range(1, 5)]
        before = (b"one", {"source_entries": entries})
        updated = [dict(entry, source_digest="new", observed_at="after") if n <= 3
                   else dict(entry, observed_at="after") for n, entry in enumerate(entries, 1)]
        after = (b"two", {"source_entries": updated})
        measure.verify_transition(before, before, [])
        measure.verify_transition(before, after, changes)
        with self.assertRaises(measure.ProtocolError):
            measure.verify_transition(before, (b"one", {"source_entries": [
                dict(entry, observed_at="after") for entry in entries]}), [])
        for field in ("source_digest", "input_digest", "profile_id", "semantic_state"):
            extra = [dict(entry) for entry in updated]
            extra[3][field] = "unwanted"
            with self.subTest(field=field), self.assertRaises(measure.ProtocolError):
                measure.verify_transition(before, (b"two", {"source_entries": extra}), changes)

    def test_exact_embedding_input_and_ready_profile(self):
        body = ("## Credential lifetime\n\nAuthentication credentials must expire after fifteen minutes. "
                "Fixture 0001 revision 000001.\n")
        expected = hashlib.sha256(("Fixture 0001 revision 000001 " + body).encode()).hexdigest()
        self.assertEqual(measure.expected_input_digest(1, 1), expected)
        changes = [(1, 1, "source")]
        entry = {"relative_path": "notes/NOTE-0001-fixture.md", "input_digest": expected,
                 "profile_id": "profile", "semantic_state": "ready"}
        measure.verify_semantic_bindings([entry], changes, "profile")
        for field, value in (("input_digest", "stale"), ("profile_id", "old"), ("semantic_state", "pending")):
            with self.subTest(field=field), self.assertRaises(measure.ProtocolError):
                measure.verify_semantic_bindings([dict(entry, **{field: value})], changes, "profile")
        measure.verify_structural_quarantine([dict(entry, semantic_state="pending")], changes)
        with self.assertRaises(measure.ProtocolError):
            measure.verify_structural_quarantine([entry], changes)
        with self.assertRaises(measure.ProtocolError):
            measure.verify_structural_quarantine(
                [dict(entry, semantic_state="pending", input_digest="stale")], changes)

    def test_failed_command_keeps_raw_evidence(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            driver = measure.Driver(root, root / "cache", 1, Path("/pinned/bin/git"))
            self.assertEqual(driver.env["PATH"].split(":")[0], "/pinned/bin")
            driver.active = {}
            process = MagicMock()
            process.returncode = 9
            process.communicate.return_value = (b"raw output", b"raw error")
            with patch.object(measure.subprocess, "Popen", return_value=process), patch.object(measure, "kill_group"):
                with self.assertRaises(measure.ProtocolError):
                    driver.command(Path("/binary"), root, ["get"])
            event = driver.active["commands"][0]
            self.assertEqual((event["exit"], event["stdout"], event["stderr"]),
                             (9, "raw output", "raw error"))
            self.assertGreaterEqual(event["elapsed_ms"], 0)
            self.assertEqual(event["argv"][-2:], ["/binary", "get"])


if __name__ == "__main__":
    unittest.main()
