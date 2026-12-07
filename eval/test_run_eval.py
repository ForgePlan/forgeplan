"""Regression tests for F10 evidence attribution and result accounting."""

import json
import hashlib
import io
import os
import shutil
import subprocess
import sys
from unittest import mock
import unittest
import tempfile
from pathlib import Path
from contextlib import redirect_stderr
from datetime import datetime, timezone

import run_eval
import frozen_fixture


class EvidenceAccountingTests(unittest.TestCase):
    def task(self) -> dict:
        return {
            "id": "T", "kind": "search", "must_include": ["mandatory exception"],
            "must_not_include": [], "expected_sources": ["ws-a"],
            "expected_artifacts": ["SPEC-001"], "expect_found": True,
        }

    def test_echoed_request_and_omitted_target_do_not_count_as_evidence(self):
        outcome = run_eval.Outcome("pack")
        outcome.runs.append(run_eval.Run(
            ["forgeplan", "pack"], Path("."), 0,
            json.dumps({"task": "mandatory exception", "omitted": ["SPEC-001"]}), "", 1,
        ))
        outcome.result = "not_found"
        row = run_eval.score(self.task(), outcome, {"ws-a": {"SPEC-001"}})
        self.assertEqual(row["must_include_missing"], ["mandatory exception"])
        self.assertEqual(row["constraint_recall"], 0)
        self.assertTrue(row["incomplete_negative"])

    def test_unattributed_document_is_not_a_clean_boundary_check(self):
        outcome = run_eval.Outcome("pack")
        outcome.hits.append({"key": "SPEC-001", "source_ws": None,
                             "evidence": "mandatory exception"})
        row = run_eval.score(self.task(), outcome, {"ws-a": {"SPEC-001"}})
        self.assertTrue(row["source_boundary_violation"])

    def test_version_requires_both_source_identity_and_pinned_revision(self):
        versions = {"ws-a": {"source_id": "src:a", "pinned_version": "oid:tree:digest"}}
        source = {"path": ".", "source_id": "src:a",
                  "version_key": "oid:tree:digest"}
        self.assertTrue(run_eval.validate_version(source, versions))
        self.assertFalse(run_eval.validate_version({**source, "source_id": "src:b"}, versions))
        self.assertFalse(run_eval.validate_version({**source, "version_key": "new"}, versions))
        self.assertFalse(run_eval.validate_version(source, {}))

    def test_receipt_is_checked_against_emitted_bytes_not_trusted(self):
        outcome = run_eval.Outcome("pack")
        data = {"units": [], "sources": [], "source_complete": True,
                "traversal_complete": True, "traversal_limits": [], "delivery_complete": True,
                "receipt": {"measured_bytes": 1, "byte_cap": 2}}
        text = json.dumps({"ok": True, "result": data, "meta": {"v": 2}}) + "\n"
        run = run_eval.Run(["forgeplan", "pack"], Path("."), 0, text, "", 1)
        run_eval.parse_pack(run, outcome, {}, 100)
        row = run_eval.score(self.task(), outcome, {"ws-a": {"SPEC-001"}})
        self.assertTrue(row["pack_contract_violation"])
        self.assertGreaterEqual(len(row["contract_errors"]), 2)

    def test_body_words_do_not_turn_an_existing_document_into_not_found(self):
        outcome = run_eval.Outcome("local")
        run = run_eval.Run(["forgeplan", "get"], Path("."), 0, json.dumps({
            "id": "SPEC-001", "canonical_key": "SPEC-001",
            "body": "A missing path must return not found.",
            "title": "Error policy",
        }), "", 1)
        run_eval.parse_get_local(run, outcome, "ws-a", None)
        self.assertEqual(outcome.result, "found")
        self.assertEqual(outcome.hits[0]["key"], "SPEC-001")

    def test_failed_read_is_not_scored_as_a_clean_absence(self):
        outcome = run_eval.Outcome("local")
        run = run_eval.Run(["forgeplan", "get"], Path("."), 1, "",
                           "source_unavailable: cannot read source", 1)
        run_eval.parse_get_local(run, outcome, "ws-a", None)
        self.assertEqual(outcome.result, "error")
        row = run_eval.score(self.task(), outcome, {"ws-a": {"SPEC-001"}})
        self.assertTrue(row["incomplete_negative"])

    def test_a_matching_substring_with_wrong_span_is_not_a_valid_citation(self):
        body = '# Rule\nAlways encrypt café.\nException: archived copies also stay encrypted.\n'
        raw = ('---\nid: SPEC-001\nkind: spec\n---\n\n' + body).encode()
        unit = {
            'excerpt': body,
            'span': {'coordinate_basis': 'artifact_body_utf8_bytes',
                     'byte_start': 0, 'byte_end': len(body.encode())},
        }
        self.assertTrue(run_eval.valid_whole_body_quote(raw, unit))
        self.assertFalse(run_eval.valid_whole_body_quote(raw, {
            **unit, 'excerpt': 'Always encrypt café.',
            'span': {**unit['span'], 'byte_start': 7, 'byte_end': 29},
        }))
        self.assertFalse(run_eval.valid_whole_body_quote(raw, {
            **unit, 'span': {**unit['span'], 'coordinate_basis': 'file_utf8_bytes'},
        }))

    def test_negative_tasks_reject_errors_not_typed_not_found(self):
        task = {**self.task(), "kind": "get", "expect_found": False,
                "must_include": [], "expected_artifacts": [], "expected_sources": []}
        versions = {"_snapshot": "snap-valid"}
        cases = [
            (1, "", "transport not found"),
            (0, "not found", ""),
            (0, json.dumps({"result": "unexpected", "snapshot": "snap-valid"}), ""),
            (0, json.dumps({"result": "not_found", "id": "ADR-998", "snapshot": "snap-valid"}), ""),
            (0, json.dumps({"result": "not_found", "id": "ADR-999",
                            "snapshot": "snap-valid", "failures": [{"reason": "unavailable"}]}), ""),
            (0, json.dumps({"result": "not_found", "id": "ADR-999", "snapshot": "old"}), ""),
            (0, json.dumps({"result": "not_found", "id": "ADR-999",
                            "snapshot": "snap-valid", "partial": True}), ""),
        ]
        for rc, stdout, stderr in cases:
            with self.subTest(rc=rc, stdout=stdout):
                outcome = run_eval.Outcome("federated")
                run_eval.parse_get_fed(run_eval.Run([], Path("."), rc, stdout, stderr, 1),
                                       outcome, versions, "ADR-999")
                self.assertEqual(outcome.result, "error")
                row = run_eval.score(task, outcome, {})
                self.assertGreater(row["violations_total"], 0)
                self.assertEqual(run_eval.evaluation_exit_code([row]), 1)
        valid = run_eval.Outcome("federated")
        run_eval.parse_get_fed(run_eval.Run([], Path("."), 0,
            json.dumps({"result": "not_found", "id": "ADR-999", "snapshot": "snap-valid"}),
            "", 1), valid, versions, "ADR-999")
        self.assertEqual(valid.result, "not_found")
        self.assertEqual(run_eval.score(task, valid, {})["violations_total"], 0)
        self.assertEqual(run_eval.evaluation_exit_code([run_eval.score(task, valid, {})]), 0)
        missing = "Artifact 'ADR-999' not found"
        current = {"ok": False, "error": f"{missing}\nFix: forgeplan list"}
        for rc, payload, diagnostic, timed_out, expected in (
            (3, current, f"warn: ignored\nError: {missing}\nFix: forgeplan list\n",
             False, "not_found"),
            (3, {"ok": False, "error": "artifact resolution failed"},
             f"{missing}\nFix: forgeplan list", False, "not_found"),
            (1, current, f"Error: {missing}", False, "error"),
            (3, current, f"Error: {missing}", True, "error"),
            (3, current, "Error: source unavailable", False, "error"),
            (3, {**current, "error": current["error"].replace("ADR-999", "ADR-998")},
             f"Error: {missing}", False, "error"),
        ):
            with self.subTest(rc=rc, payload=payload, diagnostic=diagnostic, timed_out=timed_out):
                outcome = run_eval.Outcome("local")
                run_eval.parse_get_local(
                    run_eval.Run([], Path("."), rc, json.dumps(payload), diagnostic, 1,
                                 timed_out=timed_out),
                    outcome, "ws-a", None, "ADR-999",
                )
                self.assertEqual(outcome.result, expected)
                self.assertEqual(bool(run_eval.score(task, outcome, {})["violations_total"]),
                                 expected == "error")
        for mode in run_eval.MODES:
            outcome = run_eval.Outcome(mode)
            outcome.result = "error"
            self.assertEqual(run_eval.evaluation_exit_code([run_eval.score(task, outcome, {})]), 1)

    def test_local_search_fanout_aggregates_hits_and_keeps_failures(self):
        task = {**self.task(), "expect_found": False, "expected_sources": [],
                "expected_artifacts": [], "must_include": [], "question": "phantom",
                "search_mode": "keyword", "key": None}
        manifest = {"ws-a": {"SPEC-001"}, "ws-b": {"SPEC-001"}}
        cases = [
            (("empty", "hit"), "hits", True, 1),
            (("hit", "empty"), "hits", True, 0),
            (("empty", "empty"), "not_found", False, None),
            (("fail", "hit"), "error", False, 1),
            (("hit", "fail"), "error", False, 0),
        ]
        for legs, expected_result, fabrication, hit_index in cases:
            with self.subTest(legs=legs):
                def candidate(_args, cwd, _env):
                    index = ("ws-a", "ws-b").index(cwd.name)
                    leg = legs[index]
                    hits = [{"document_key": "SPEC-001", "title": "Actual result",
                             "section": "retrieved"}] if leg == "hit" else []
                    return run_eval.Run(["forgeplan", "search"], cwd,
                                        1 if leg == "fail" else 0,
                                        json.dumps({"results": hits}),
                                        "source unavailable" if leg == "fail" else "",
                                        (10, 20)[index])

                with mock.patch.object(run_eval, "forgeplan", side_effect=candidate):
                    outcome = run_eval.run_task_local(task, {}, manifest, {})
                self.assertEqual(outcome.result, expected_result)
                row = run_eval.score(task, outcome, manifest)
                self.assertEqual(row["negative_fabrication"], fabrication)
                self.assertEqual(run_eval.evaluation_exit_code([row]),
                                 int(expected_result != "not_found"))
                if hit_index is not None:
                    self.assertEqual(len(outcome.hits), 1)
                    self.assertEqual(outcome.hits[0]["received_in_run"], hit_index)
                    positive = {**task, "expect_found": True, "expected_artifacts": ["SPEC-001"]}
                    self.assertEqual(run_eval.score(positive, outcome, manifest)["first_useful_ms"],
                                     (10, 30)[hit_index])
                else:
                    self.assertEqual(outcome.hits, [])

    def test_first_useful_time_excludes_responses_after_useful_material(self):
        for response_index, expected_ms in ((0, 10), (1, 30)):
            with self.subTest(response_index=response_index):
                outcome = run_eval.Outcome("pack")
                outcome.runs = [
                    run_eval.Run(["forgeplan"], Path("."), 0, "", "", elapsed)
                    for elapsed in (10, 20, 100)
                ]
                outcome.hits = [{
                    "key": "SPEC-001", "title": "Rule", "source_ws": "ws-a",
                    "evidence": "mandatory exception",
                    "received_in_run": response_index,
                }]
                row = run_eval.score(self.task(), outcome, {"ws-a": {"SPEC-001"}})
                self.assertEqual(row["first_useful_ms"], expected_ms)
                self.assertEqual(row["latency_ms"], 130)

    def test_named_requirements_are_not_satisfied_by_another_quote(self):
        task = {**self.task(), "must_include": ["SPEC-002", "SPEC-101"],
                "expected_sources": ["ws-a", "ws-b"],
                "expected_artifacts": ["SPEC-002", "SPEC-101"]}
        outcome = run_eval.Outcome("pack")
        outcome.hits = [{"key": "SPEC-002", "source_ws": "ws-a", "source_id": "src:a",
                         "evidence": "SPEC-002 refers to SPEC-101"}]
        manifest = {"ws-a": {"SPEC-002"}, "ws-b": {"SPEC-101"}}
        row = run_eval.score(task, outcome, manifest)
        self.assertEqual(row["historical_substring_recall"], 1)
        self.assertEqual(row["must_include_missing"], ["SPEC-101"])
        self.assertEqual(run_eval.evaluation_exit_code([row]), 1)
        outcome.hits.append({"key": "SPEC-101", "source_ws": "ws-b", "source_id": "src:b",
                             "evidence": "SPEC-101"})
        self.assertEqual(run_eval.score(task, outcome, manifest)["must_include_missing"], [])

    def test_semantic_mode_and_missing_search_shape_fail_closed(self):
        cases = [({}, "error"), ({"results": []}, "error"),
                 ({"results": [], "mode": "semantic", "semantic_available": False,
                   "index": "identity-v5", "source_set_digest": "digest"}, "error"),
                 ({"results": [], "mode": "semantic", "semantic_available": True,
                   "index": "identity-v5", "source_set_digest": "digest"}, "not_found")]
        for data, expected in cases:
            with self.subTest(data=data):
                outcome = run_eval.Outcome("local")
                run_eval.parse_search_local(run_eval.Run([], Path("."), 0, json.dumps(data), "", 1),
                                            outcome, "ws-a", {}, "semantic")
                self.assertEqual(outcome.result, expected)

    def test_pack_receipt_uses_raw_bytes_budget_and_cursor(self):
        budget = 5000
        def response(changes=None):
            data = {"sources": [], "units": [], "source_complete": True,
                    "traversal_complete": False, "traversal_limits": ["depth_limit"],
                    "delivery_complete": True, "next_cursor": None,
                    "graph": {"nodes": [], "edges": [], "scope": "page_incident",
                              "total_nodes": 0, "total_edges": 0, "complete": True},
                    "receipt": {"budget_tokens": budget, "byte_cap": budget * 4,
                                "used_tokens": 0, "measured_bytes": 0, "units": 0,
                                "token_kind": "estimated_utf8_bytes_div_4",
                                "per_role": {}, "per_source": {}}}
            def encode():
                return (json.dumps({"ok": True, "result": data, "meta": {"v": 2}},
                                   ensure_ascii=False) + "\n").encode("utf-8")
            while True:
                raw = encode()
                count = len(raw)
                if (data["receipt"]["measured_bytes"], data["receipt"]["used_tokens"]) == (
                        count, (count + 3) // 4):
                    break
                data["receipt"].update(measured_bytes=count, used_tokens=(count + 3) // 4)
            if changes:
                changes(data)
                raw = encode()
            outcome = run_eval.Outcome("pack")
            run_eval.parse_pack(run_eval.Run([], Path("."), 0, raw, b"", 1), outcome, {}, budget)
            return outcome
        valid = response()
        self.assertEqual(valid.contract_errors, [])
        self.assertTrue(valid.explicit_incomplete)
        for mutation in (
            lambda d: d["receipt"].update(byte_cap=20001),
            lambda d: d["receipt"].update(budget_tokens=5001),
            lambda d: d["receipt"].update(used_tokens=0),
            lambda d: d.update(delivery_complete=False),
            lambda d: d.update(next_cursor="next"),
        ):
            self.assertTrue(response(mutation).contract_errors)
    def test_budget_refusal_requires_v2_exit_and_typed_bound_details(self):
        def classify(payload, rc=1, newline=True, stderr=""):
            raw = json.dumps(payload).encode() + (b"\n" if newline else b"")
            outcome = run_eval.Outcome("pack")
            run_eval.parse_pack(run_eval.Run([], Path("."), rc, raw, stderr, 1), outcome, {}, 350)
            return outcome.result
        error = {"ok": False, "error": {"code": "insufficient_budget", "message": "too small",
                 "details": {"budget_tokens": 350, "smallest_unit_tokens": 351}}, "meta": {"v": 2}}
        self.assertEqual(classify(error), "refused")
        self.assertEqual(classify(error, rc=2), "error")
        self.assertEqual(classify(error, newline=False), "error")
        for changed in (
            {**error, "meta": {"v": 1}},
            {**error, "ok": True},
            {**error, "error": {**error["error"], "code": "internal"}},
            {**error, "error": {**error["error"], "details": {}}},
            {**error, "error": {**error["error"], "details":
                {"budget_tokens": 350, "smallest_unit_tokens": 350}}},
            {**error, "error": {**error["error"], "details":
                {"budget_tokens": 351, "smallest_unit_tokens": 400}}},
        ):
            self.assertEqual(classify(changed, stderr="insufficient_budget"), "error")


    def test_timeout_preserves_raw_partial_output_and_fails_scoring(self):
        process = mock.Mock(pid=12345, returncode=-9)
        process.communicate.side_effect = [subprocess.TimeoutExpired(["forgeplan"], 1),
                                           (b'partial\r\n\xff', b'deadline')]
        with mock.patch.object(run_eval.subprocess, "Popen", return_value=process), \
             mock.patch.object(run_eval.os, "killpg") as kill:
            run = run_eval.forgeplan(["search"], Path("."), {}, timeout=1)
        kill.assert_called_once_with(12345, run_eval.signal.SIGKILL)
        self.assertTrue(run.timed_out)
        self.assertEqual(run.stdout_bytes, b'partial\r\n\xff')
        outcome = run_eval.Outcome("local")
        outcome.runs.append(run)
        run_eval.parse_search_local(run, outcome, "ws-a", {}, "keyword")
        task = {**self.task(), "expect_found": False, "must_include": [], "expected_artifacts": []}
        row = run_eval.score(task, outcome, {})
        self.assertEqual(row["result"], "error")
        self.assertEqual(run_eval.evaluation_exit_code([row]), 1)
        self.assertEqual(row["payload_bytes"], len(run.stdout_bytes))

    def test_snapshot_timestamp_remains_json_serializable(self):
        with tempfile.TemporaryDirectory() as root:
            path = Path(root) / "snapshot.yaml"
            path.write_text(
                "snapshot_id: snap-fixed\n"
                "taken_at: 2026-11-13T13:56:16Z\n"
                "sources: []\nskipped: []\n", encoding="utf-8",
            )
            lock = run_eval.load_snapshot_lock(path)
        restored = json.loads(json.dumps(lock))
        self.assertEqual(
            datetime.fromisoformat(restored["taken_at"].replace("Z", "+00:00")),
            datetime(2026, 11, 13, 13, 56, 16, tzinfo=timezone.utc),
        )


class FrozenFixtureTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.corpus = self.root / "corpus"
        self.home = self.root / "home"
        self.home.mkdir()
        for ws in ("ws-a", "ws-b"):
            shutil.copytree(run_eval.REPO / "eval" / "corpus" / ws / ".forgeplan",
                            self.corpus / ws / ".forgeplan")
        shutil.copyfile(run_eval.REPO / "eval" / "corpus" / "tasks.yaml",
                        self.corpus / "tasks.yaml")

    def lock(self, corpus=None):
        corpus = corpus or self.corpus
        return {"skipped": [], "sources": [
            {"source_path": str(corpus / ws / ".forgeplan"),
             "checkout_root": str(corpus / ws),
             "git_oid": pin["commit"], "tree_oid": pin["tree"],
             "bytes_digest": pin["digest"], "files": 12}
            for ws, pin in frozen_fixture.PINS.items()
        ]}

    def test_reconstruction_uses_exact_historical_git_objects(self):
        frozen_fixture.reconstruct(self.corpus, self.home)
        expected = {
            "ws-a": ("748cea807fcead69fdc397a2a66ada173f10bacb",
                     "5d5b845269b2a27dc1e39088349d4c9abaf5ebfd",
                     "034b85e1897c03da6b2b29b169b45689a6572e07",
                     "f4104f06c046ff621287ecd18ccb9243cac7636d83881f61c63c5cb4e9a8b732"),
            "ws-b": ("11381e3d023d5b0682472676ba0a06eaad48bdbd",
                     "af043af2a65cdfe368565ebf68fc928755f2389d",
                     "3f45621dd379b584c508b41d2ed32819b4e53839",
                     "017ab54b0c6f3df35abfd936884c5082303f802d5ec0198a0bf8920f7922c7bc"),
        }
        for ws, (commit, root_tree, subtree, payload_digest) in expected.items():
            def git(*args):
                return subprocess.check_output(["git", *args], cwd=self.corpus / ws,
                                               env=frozen_fixture.git_env(self.home)).strip()
            self.assertEqual(git("rev-parse", "HEAD").decode(), commit)
            self.assertEqual(git("rev-parse", "HEAD^{tree}").decode(), root_tree)
            self.assertEqual(git("rev-parse", "HEAD:.forgeplan").decode(), subtree)
            payload = subprocess.check_output(["git", "cat-file", "commit", commit],
                                              cwd=self.corpus / ws,
                                              env=frozen_fixture.git_env(self.home))
            self.assertEqual(hashlib.sha256(payload).hexdigest(), payload_digest)
            self.assertEqual(hashlib.sha1(b"commit " + str(len(payload)).encode() + b"\0" + payload).hexdigest(), commit)

    def test_snapshot_ambiguity_uses_minimal_claimants_and_pinned_files(self):
        frozen_fixture.reconstruct(self.corpus, self.home)
        lock = self.lock()
        frozen_fixture.validate_lock(lock, self.corpus)
        paths = {"ws-a": "adrs/ADR-001-fencing-token-strategy.md",
                 "ws-b": "adrs/ADR-001-ledger-storage-choice.md"}
        versions = {"_snapshot": "snap-valid"}
        candidates = []
        for entry in lock["sources"]:
            ws = Path(entry["checkout_root"]).name
            relative = paths[ws]
            raw = subprocess.check_output(
                ["git", "show", f"{entry['git_oid']}:.forgeplan/{relative}"],
                cwd=self.corpus / ws, env=frozen_fixture.git_env(self.home))
            self.assertEqual(raw, (self.corpus / ws / ".forgeplan" / relative).read_bytes())
            source_id = "src:" + hashlib.sha256(
                f"{entry['checkout_root']}@{entry['git_oid']}".encode()).hexdigest()[:16]
            versions[ws] = {"source_id": source_id,
                            "pinned_version": f"{entry['git_oid']}:{entry['tree_oid']}:{entry['bytes_digest']}",
                            "pinned_files": {relative: hashlib.sha256(raw).hexdigest()}}
            candidates.append({"relative_path": relative, "source_id": source_id})
        payload = {"result": "ambiguous", "id": "ADR-001",
                   "snapshot": "snap-valid", "sources": candidates}
        task = {"id": "T22", "kind": "get", "expect_found": "ambiguous",
                "expected_sources": ["ws-a", "ws-b"], "expected_artifacts": ["ADR-001"],
                "must_include": ["ADR-001", "secret policy"], "must_not_include": []}
        manifest = {"ws-a": {"ADR-001"}, "ws-b": {"ADR-001"}}

        def parse(data):
            outcome = run_eval.Outcome("federated")
            run_eval.parse_get_fed(run_eval.Run([], self.corpus, 0, json.dumps(data), "", 1),
                                   outcome, versions)
            return outcome

        with mock.patch.object(run_eval, "CORPUS", self.corpus):
            outcome = parse(payload)
            row = run_eval.score(task, outcome, manifest)
            self.assertEqual(outcome.result, "ambiguous")
            self.assertEqual([hit["source_ws"] for hit in outcome.hits], ["ws-a", "ws-b"])
            self.assertFalse(row["version_substitution"])
            self.assertFalse(row["source_boundary_violation"])
            self.assertFalse(row["incomplete_negative"])
            self.assertEqual(row["must_include_found"], ["ADR-001"])
            self.assertEqual(row["must_include_missing"], ["secret policy"])
            variations = [
                {**payload, "snapshot": "stale"},
                {**payload, "id": "ADR-002"},
                {**payload, "sources": [candidates[0], candidates[0]]},
                {**payload, "sources": [candidates[0], {**candidates[1], "source_id": "src:unknown"}]},
                {**payload, "sources": [candidates[0], {**candidates[1], "relative_path": "../outside.md"}]},
                {**payload, "sources": [candidates[0], {**candidates[1], "relative_path": paths["ws-a"]}]},
                {**payload, "sources": [candidates[0]]},
            ]
            for changed in variations:
                with self.subTest(changed=changed):
                    self.assertGreater(run_eval.score(task, parse(changed), manifest)["violations_total"], 0)
            claimant = self.corpus / "ws-b" / ".forgeplan" / paths["ws-b"]
            original = claimant.read_bytes()
            claimant.write_bytes(original + b"\nchanged")
            self.assertGreater(run_eval.score(task, parse(payload), manifest)["violations_total"], 0)
            claimant.unlink()
            outside = self.root / "outside.md"
            outside.write_bytes(original)
            claimant.symlink_to(outside)
            self.assertGreater(run_eval.score(task, parse(payload), manifest)["violations_total"], 0)

    def test_changed_input_or_manifest_is_rejected_before_git(self):
        manifest = dict(frozen_fixture.FILES)
        manifest["../outside"] = "0" * 64
        with self.assertRaisesRegex(ValueError, "invalid manifest"):
            frozen_fixture.validate_files(self.corpus, manifest)
        name = next(iter(frozen_fixture.FILES))
        (self.corpus / name).write_bytes(b"changed")
        with self.assertRaisesRegex(ValueError, "digest mismatch"):
            frozen_fixture.reconstruct(self.corpus, self.home)
        self.assertFalse((self.corpus / "ws-a" / ".git").exists())

    def test_manifest_path_escape_and_symlink_are_rejected(self):
        manifest = {"ws-a/.forgeplan/../../outside": "0" * 64}
        with self.assertRaisesRegex(ValueError, "invalid manifest"):
            frozen_fixture.validate_files(self.corpus, manifest)
        path = self.corpus / next(iter(frozen_fixture.FILES))
        path.unlink()
        path.symlink_to(self.root / "outside")
        with self.assertRaisesRegex(ValueError, "symlink"):
            frozen_fixture.validate_files(self.corpus)

    def test_snapshot_rejects_partial_wrong_path_or_any_pin_mismatch(self):
        frozen_fixture.validate_lock(self.lock(), self.corpus)
        lock = self.lock()
        lock["sources"].pop()
        with self.assertRaises(ValueError):
            frozen_fixture.validate_lock(lock, self.corpus)
        for field in ("source_path", "checkout_root", "git_oid", "tree_oid", "bytes_digest", "files"):
            lock = self.lock()
            lock["sources"][0][field] = "wrong"
            with self.subTest(field=field), self.assertRaises(ValueError):
                frozen_fixture.validate_lock(lock, self.corpus)

    def test_runner_rejects_lock_mismatch_before_any_query(self):
        argv = ["run_eval.py", "--frozen-fixture", "--binary", __file__,
                "--out", str(self.root / "output")]
        fake_version = mock.Mock(stdout="forgeplan test", returncode=0)
        def wrong_lock(*_args):
            lock = self.lock(run_eval.CORPUS)
            lock["sources"][1]["git_oid"] = "0" * 40
            return {"lock": lock}
        with mock.patch.object(sys, "argv", argv), \
             mock.patch.object(run_eval, "CORPUS", run_eval.REPO / "eval" / "corpus"), \
             mock.patch.object(run_eval, "BIN", run_eval.BIN), \
             mock.patch.object(run_eval.subprocess, "run", return_value=fake_version), \
             mock.patch.object(frozen_fixture, "reconstruct"), \
             mock.patch.object(run_eval, "model_inventory", return_value={}), \
             mock.patch.object(run_eval, "setup_workspace"), \
             mock.patch.object(run_eval, "validate_frozen_heads"), \
             mock.patch.object(run_eval, "setup_constellation", side_effect=wrong_lock), \
             mock.patch.object(run_eval, "run_task_local") as query:
            with self.assertRaisesRegex(ValueError, "snapshot pin mismatch"):
                run_eval.main()
            query.assert_not_called()
            self.assertEqual(list((self.root / "output").glob("*")), [])

    def test_default_mode_does_not_reconstruct_historical_objects(self):
        argv = ["run_eval.py", "--binary", __file__, "--out", str(self.root / "output")]
        fake_version = mock.Mock(stdout="forgeplan test", returncode=0)
        with mock.patch.object(sys, "argv", argv), \
             mock.patch.object(run_eval, "CORPUS", run_eval.REPO / "eval" / "corpus"), \
             mock.patch.object(run_eval, "BIN", run_eval.BIN), \
             mock.patch.object(run_eval.subprocess, "run", return_value=fake_version), \
             mock.patch.object(run_eval, "model_inventory", return_value={}), \
             mock.patch.object(frozen_fixture, "reconstruct") as reconstruct, \
             mock.patch.object(run_eval, "setup_workspace", side_effect=RuntimeError("stop before benchmark")):
            with self.assertRaisesRegex(RuntimeError, "stop before benchmark"):
                run_eval.main()
            reconstruct.assert_not_called()


    def test_inherited_xdg_attributes_do_not_change_reconstruction(self):
        external = self.root / "external-config" / "git"
        external.mkdir(parents=True)
        (external / "attributes").write_text("* working-tree-encoding=UTF-16\n", encoding="utf-8")
        with mock.patch.dict(os.environ, {"XDG_CONFIG_HOME": str(external.parent)}):
            self.assertEqual(frozen_fixture.git_env(self.home)["XDG_CONFIG_HOME"], str(self.home / "config"))
            self.assertEqual(run_eval.run_env(self.home)["XDG_CONFIG_HOME"], str(self.home / "config"))
            frozen_fixture.reconstruct(self.corpus, self.home)
        self.assertTrue((self.corpus / "ws-a" / ".git").is_dir())

    def test_frozen_runner_refuses_modified_inputs_before_candidate_launch(self):
        for target in ("tasks", "corpus"):
            with self.subTest(target=target):
                path = self.corpus / ("tasks.yaml" if target == "tasks" else next(iter(frozen_fixture.FILES)))
                saved = path.read_bytes()
                changed = saved + (b"\n# changed valid task input\n" if target == "tasks" else b"\nchanged\n")
                if target == "tasks":
                    original = run_eval.load_tasks(path, saved)
                    modified = run_eval.load_tasks(path, changed)
                    self.assertEqual(len(modified), 30)
                    self.assertEqual([task["id"] for task in modified],
                                     [task["id"] for task in original])
                    self.assertNotEqual(hashlib.sha256(saved).digest(),
                                        hashlib.sha256(changed).digest())
                path.write_bytes(changed)
                output = self.root / ("bad-" + target)
                argv = ["run_eval.py", "--frozen-fixture", "--binary", __file__, "--out", str(output)]
                try:
                    with mock.patch.object(sys, "argv", argv), \
                         mock.patch.object(run_eval, "CORPUS", self.corpus), \
                         mock.patch.object(run_eval, "BIN", run_eval.BIN), \
                         mock.patch.object(run_eval.subprocess, "run") as launch, \
                         mock.patch.object(run_eval, "setup_workspace") as setup_workspace, \
                         mock.patch.object(run_eval, "setup_constellation") as setup_constellation, \
                         mock.patch.object(run_eval, "run_task_local") as local_query, \
                         mock.patch.object(run_eval, "run_task_federated") as federated_query, \
                         mock.patch.object(run_eval, "run_task_pack") as pack_query:
                        if target == "tasks":
                            stderr = io.StringIO()
                            with redirect_stderr(stderr), self.assertRaises(SystemExit):
                                run_eval.main()
                            self.assertIn("frozen fixture requires the original C12 tasks bytes", stderr.getvalue())
                        else:
                            with self.assertRaisesRegex(ValueError, "fixture digest mismatch"):
                                run_eval.main()
                        launch.assert_not_called()
                        setup_workspace.assert_not_called()
                        setup_constellation.assert_not_called()
                        local_query.assert_not_called()
                        federated_query.assert_not_called()
                        pack_query.assert_not_called()
                        self.assertEqual(list(output.glob("*")), [])
                finally:
                    path.write_bytes(saved)

    def test_frozen_version_rejects_private_and_stale_public_paths(self):
        expected_path = str((self.corpus / "ws-a" / ".forgeplan").resolve())
        versions = {"ws-a": {"source_id": "src:current", "pinned_version": "commit:tree:digest",
                             "source_path": expected_path}}
        source = {"path": ".", "source_id": "src:current", "version_key": "commit:tree:digest"}
        self.assertTrue(run_eval.validate_version(source, versions))
        for path in (expected_path, str(self.root / "old" / "ws-a" / ".forgeplan"), "../ws-a"):
            self.assertFalse(run_eval.validate_version({**source, "path": path}, versions))

    def test_runner_reports_fresh_and_frozen_labels_and_snapshot_task_bytes(self):
        original_tasks = (self.corpus / "tasks.yaml").read_bytes()
        original_parser = run_eval.load_tasks
        for frozen in (False, True):
            with self.subTest(frozen=frozen):
                output = self.root / ("frozen-output" if frozen else "fresh-output")
                argv = ["run_eval.py", "--mode", "pack", "--binary", __file__, "--out", str(output)]
                if frozen:
                    argv.append("--frozen-fixture")
                observed = []
                def version_or_df(argv, **kwargs):
                    if argv[0] == "df":
                        return mock.Mock(stdout="header\nfs size used 99G\n", returncode=0)
                    self.assertEqual(argv[1:], ["--version"])
                    self.assertEqual(kwargs["cwd"], run_eval.CORPUS)
                    self.assertEqual(kwargs["env"]["HOME"], str(run_eval.CORPUS.parent / "home"))
                    self.assertEqual(kwargs["env"]["XDG_CONFIG_HOME"], str(run_eval.CORPUS.parent / "home" / "config"))
                    return mock.Mock(stdout="forgeplan test", returncode=0)
                def constellation(*_args):
                    lock = self.lock(run_eval.CORPUS)
                    versions = {"_snapshot": "snap-new"}
                    for entry in lock["sources"]:
                        ws = Path(entry["checkout_root"]).name
                        source_id = "src:" + hashlib.sha256(
                            f"{entry['checkout_root']}@{entry['git_oid']}".encode()).hexdigest()[:16]
                        versions[ws] = {"source_id": source_id, "pinned_version":
                                        f"{entry['git_oid']}:{entry['tree_oid']}:{entry['bytes_digest']}"}
                    return {"lock": lock, "snapshot": "snap-new", "versions": versions}
                def parse_snapshot(path, data):
                    path.write_bytes(b"mutated after read")
                    return original_parser(path, data)
                def task(_task, _env, versions):
                    observed.append(versions)
                    return run_eval.Outcome("pack")
                def scored(task, outcome, _manifest):
                    return {"task": task["id"], "mode": outcome.mode, "result": "hits",
                            "violations_total": 0, "must_include_missing": [], "omissions_reported": False,
                            "n_hits": 0, "constraint_recall": None, "first_useful_rank": None,
                            "latency_ms": 1, "payload_bytes": 0}
                try:
                    with mock.patch.object(sys, "argv", argv), \
                         mock.patch.object(run_eval, "CORPUS", self.corpus), \
                         mock.patch.object(run_eval, "BIN", run_eval.BIN), \
                         mock.patch.object(run_eval.subprocess, "run", side_effect=version_or_df), \
                         mock.patch.object(frozen_fixture, "reconstruct"), \
                         mock.patch.object(run_eval, "setup_workspace"), \
                         mock.patch.object(run_eval, "validate_frozen_heads"), \
                         mock.patch.object(run_eval, "setup_constellation", side_effect=constellation), \
                         mock.patch.object(run_eval, "load_tasks", side_effect=parse_snapshot), \
                         mock.patch.object(run_eval, "run_task_pack", side_effect=task), \
                         mock.patch.object(run_eval, "score", side_effect=scored), \
                         mock.patch.object(run_eval, "aggregate", return_value={"tasks": 0}):
                        self.assertEqual(run_eval.main(), 0)
                    meta = json.loads(next(output.glob("metadata-*.json")).read_text())
                    rows = [json.loads(line) for line in next(output.glob("results-*.jsonl")).read_text().splitlines()]
                    label = "evid-217-c12-frozen" if frozen else "fresh"
                    self.assertEqual(meta["fixture_mode"], label)
                    self.assertEqual(meta["tasks_sha256"], hashlib.sha256(original_tasks).hexdigest())
                    self.assertEqual(len(rows), 60)
                    self.assertTrue(all(row["fixture_mode"] == label for row in rows))
                    self.assertIn(f"fixture mode: `{label}`", next(output.glob("report-*.md")).read_text())
                    entry = meta["snapshot_lock"]["sources"][0]
                    self.assertTrue(entry["checkout_root"].startswith(meta["fixture_root"]))
                    self.assertEqual(observed[0]["ws-a"]["source_id"], "src:" + hashlib.sha256(
                        f"{entry['checkout_root']}@{entry['git_oid']}".encode()).hexdigest()[:16])
                    if frozen:
                        self.assertEqual(observed[0]["ws-a"]["source_path"],
                                         str(Path(entry["source_path"]).resolve()))
                    else:
                        self.assertNotIn("source_path", observed[0]["ws-a"])
                finally:
                    (self.corpus / "tasks.yaml").write_bytes(original_tasks)


    def test_redacted_sources_and_confined_pack_quotes(self):
        frozen_fixture.reconstruct(self.corpus, self.home)
        lock_path = self.root / "snapshot.yaml"
        lock_path.write_text(run_eval.yaml.safe_dump(self.lock()), encoding="utf-8")
        lock = run_eval.load_snapshot_lock(lock_path)
        frozen_fixture.validate_lock(lock, self.corpus)
        entry = lock["sources"][0]
        source_id = "src:" + hashlib.sha256(
            f"{entry['checkout_root']}@{entry['git_oid']}".encode()).hexdigest()[:16]
        version = f"{entry['git_oid']}:{entry['tree_oid']}:{entry['bytes_digest']}"
        versions = {"ws-a": {"source_id": source_id, "pinned_version": version}}
        source = {"path": ".", "source_id": source_id, "version_key": version, "channel": "pinned_git"}
        relative = "specs/SPEC-001-binding-predicate-contract.md"
        raw = (self.corpus / "ws-a" / ".forgeplan" / relative).read_bytes()
        pinned = subprocess.check_output(
            ["git", "show", f"{entry['git_oid']}:.forgeplan/{relative}"],
            cwd=self.corpus / "ws-a", env=frozen_fixture.git_env(self.home))
        self.assertEqual(raw, pinned)
        versions["ws-a"]["pinned_files"] = {relative: hashlib.sha256(pinned).hexdigest()}
        body = raw.split(b"\n---\n", 1)[1].lstrip(b"\n").decode("utf-8")
        unit = {"unit_id": "SPEC-001@" + source_id, "source": source,
                "canonical_key": "SPEC-001", "display_id": "SPEC-001",
                "title": "Binding Predicate Contract", "relative_path": relative,
                "kind": "spec", "status": "active", "role": "decision",
                "tokens": (len(body.encode("utf-8")) + 3) // 4,
                "source_digest": hashlib.sha256(raw).hexdigest(), "excerpt": body,
                "span": {"coordinate_basis": "artifact_body_utf8_bytes", "byte_start": 0,
                         "byte_end": len(body.encode("utf-8"))}}

        def invoke(parser, data, mode):
            if mode == "pack":
                nodes = [{"source_id": u["source"]["source_id"], "canonical_key": u["canonical_key"],
                          "display_id": u["display_id"]} for u in data["units"]]
                roles, source_counts = {}, {}
                for u in data["units"]:
                    roles[u["role"]] = roles.get(u["role"], 0) + 1
                    sid = u["source"]["source_id"]
                    source_counts[sid] = source_counts.get(sid, 0) + 1
                data = {**data, "source_complete": True, "traversal_complete": True,
                        "traversal_limits": [], "delivery_complete": True, "next_cursor": None,
                        "graph": {"nodes": nodes, "edges": [], "scope": "page_incident",
                                  "total_nodes": len(nodes), "total_edges": 0, "complete": True},
                        "receipt": {"measured_bytes": 0, "used_tokens": 0,
                        "budget_tokens": 250000, "byte_cap": 1000000, "units": len(nodes),
                        "token_kind": "estimated_utf8_bytes_div_4", "per_role": roles,
                        "per_source": source_counts}}
                while True:
                    text = json.dumps({"ok": True, "result": data, "meta": {"v": 2}},
                                      ensure_ascii=False) + "\n"
                    size = len(text.encode("utf-8"))
                    tokens = (size + 3) // 4
                    if (data["receipt"]["measured_bytes"], data["receipt"]["used_tokens"]) == (size, tokens):
                        break
                    data["receipt"].update(measured_bytes=size, used_tokens=tokens)
            else:
                text = json.dumps(data, ensure_ascii=False)
            outcome = run_eval.Outcome(mode)
            run = run_eval.Run(["forgeplan"], self.corpus, 0, text, "", 1)
            if mode == "pack":
                parser(run, outcome, versions, 250000)
            else:
                parser(run, outcome, versions)
            return outcome

        with mock.patch.object(run_eval, "CORPUS", self.corpus):
            search = invoke(run_eval.parse_search_fed, {"sources": [source], "hits": [
                {"source": source, "canonical_key": "SPEC-001",
                 "relative_path": relative, "title": "Binding predicate contract"}]}, "federated")
            found = invoke(run_eval.parse_get_fed, {
                "result": "found", "source": source,
                "relative_path": relative, "body": raw.decode("utf-8")}, "federated")
            pack = invoke(run_eval.parse_pack, {"sources": [source], "units": [unit]}, "pack")
            for outcome in (search, found, pack):
                self.assertEqual(outcome.hits[0]["source_ws"], "ws-a")
                self.assertFalse(outcome.version_mismatch)
                self.assertEqual(outcome.contract_errors, [])
            self.assertTrue(pack.hits[0]["evidence"].endswith(body))
            local_data = {"id": "SPEC-001", "canonical_key": "SPEC-001",
                          "title": "Binding Predicate Contract", "body": body}
            for content, mismatch in ((body, False), (body + "changed", True)):
                local = run_eval.Outcome("local")
                run_eval.parse_get_local(run_eval.Run([], self.corpus, 0,
                    json.dumps({**local_data, "body": content}), "", 1),
                    local, "ws-a", None, "SPEC-001", versions["ws-a"])
                self.assertEqual(local.result, "found")
                self.assertEqual(local.version_mismatch, mismatch)
            wrong_key = invoke(run_eval.parse_search_fed, {"sources": [source], "hits": [
                {"source": source, "canonical_key": "SPEC-002", "relative_path": relative,
                 "title": "Binding predicate contract"}]}, "federated")
            self.assertTrue(wrong_key.contract_errors)
            wrong_body = invoke(run_eval.parse_get_fed, {
                "result": "found", "source": source, "relative_path": relative,
                "body": raw.decode("utf-8") + "changed"}, "federated")
            self.assertTrue(wrong_body.contract_errors)
            mismatched = run_eval.Outcome("federated")
            run_eval.parse_get_fed(run_eval.Run([], self.corpus, 0, json.dumps({
                "result": "found", "source": source, "relative_path": relative,
                "body": raw.decode("utf-8")}), "", 1), mismatched, versions, "SPEC-002")
            self.assertTrue(mismatched.contract_errors)
            bad_search = invoke(run_eval.parse_search_fed, {"sources": [source], "hits": [
                {"source": {**source, "version_key": "wrong"}, "canonical_key": "SPEC-001",
                 "relative_path": "../outside.md", "title": "Binding predicate contract"}]}, "federated")
            self.assertTrue(bad_search.version_mismatch)
            self.assertTrue(bad_search.contract_errors)
            bad_get = invoke(run_eval.parse_get_fed, {
                "result": "found", "source": {**source, "source_id": "src:unknown"},
                "canonical_key": "SPEC-001#../../other", "body": body}, "federated")
            self.assertTrue(bad_get.version_mismatch)
            self.assertTrue(bad_get.contract_errors)

            for changed in ({**source, "source_id": "src:unknown"},
                            {**source, "version_key": "wrong"},
                            {**source, "path": "../ws-a"}):
                outcome = invoke(run_eval.parse_pack, {"sources": [changed],
                                 "units": [{**unit, "source": changed}]}, "pack")
                self.assertTrue(outcome.version_mismatch)
                self.assertIsNone(outcome.hits[0]["source_ws"])
            for changed in ({**unit, "relative_path": "../outside.md"},
                            {**unit, "relative_path": relative + "#../../other"},
                            {**unit, "canonical_key": "SPEC-001#../../other"},
                            {**unit, "excerpt": body + " fabricated"},
                            {**unit, "source_digest": "wrong"},
                            {**unit, "span": {**unit["span"], "byte_end": 1}}):
                outcome = invoke(run_eval.parse_pack, {"sources": [source], "units": [changed]}, "pack")
                self.assertTrue(outcome.contract_errors)
            duplicate = invoke(run_eval.parse_pack, {"sources": [source, source], "units": [unit]}, "pack")
            self.assertTrue(duplicate.version_mismatch)
            duplicate_versions = {**versions, "ws-b": versions["ws-a"]}
            self.assertFalse(run_eval.validate_version(source, duplicate_versions))

    def test_setup_failure_and_canonical_drift_stop_before_snapshot_or_rows(self):
        for failure in ("setup", "drift"):
            output = self.root / failure
            argv = ["run_eval.py", "--frozen-fixture", "--binary", __file__, "--out", str(output)]
            def setup(ws, _env, _log, prepare_local=True):
                if failure == "setup":
                    raise RuntimeError("semantic setup failed")
                if ws == "ws-a":
                    file = next((run_eval.ws_root(ws) / ".forgeplan").rglob("*.md"))
                    file.write_bytes(file.read_bytes() + b"drift")
            with self.subTest(failure=failure), \
                 mock.patch.object(sys, "argv", argv), \
                 mock.patch.object(run_eval, "CORPUS", self.corpus), \
                 mock.patch.object(run_eval, "BIN", run_eval.BIN), \
                 mock.patch.object(run_eval.subprocess, "run", return_value=mock.Mock(stdout="version", returncode=0)), \
                 mock.patch.object(frozen_fixture, "reconstruct"), \
                 mock.patch.object(run_eval, "model_inventory", return_value={}), \
                 mock.patch.object(run_eval, "setup_workspace", side_effect=setup), \
                 mock.patch.object(run_eval, "setup_constellation") as snapshot, \
                 mock.patch.object(run_eval, "run_task_local") as query:
                with self.assertRaisesRegex(RuntimeError, "semantic setup failed|canonical evaluation corpus"):
                    run_eval.main()
                snapshot.assert_not_called()
                query.assert_not_called()
                self.assertEqual(list(output.glob("*")), [])

    def test_incomplete_model_cache_stops_before_semantic_setup(self):
        env = run_eval.run_env(self.home)
        env["FORGEPLAN_MODEL_CACHE"] = str(self.root / "empty-cache")
        with mock.patch.object(run_eval, "CORPUS", self.corpus), \
             mock.patch.object(run_eval.subprocess, "run", return_value=mock.Mock(returncode=0)), \
             mock.patch.object(run_eval, "forgeplan") as candidate:
            (self.corpus / "ws-a" / ".git").mkdir()
            with self.assertRaisesRegex(RuntimeError, "cache is missing"):
                run_eval.setup_workspace("ws-a", env, lambda *_: None)
            candidate.assert_not_called()

    def test_semantic_setup_failure_and_lexical_only_preparation(self):
        env = run_eval.run_env(self.home)
        cache = self.root / "overlay" / "models--BAAI--bge-m3"
        revision = "a" * 40
        (cache / "refs").mkdir(parents=True)
        (cache / "refs" / "main").write_text(revision, encoding="utf-8")
        snapshot = cache / "snapshots" / revision
        for name in ("config.json", "tokenizer.json", "tokenizer_config.json",
                     "onnx/model.onnx", "onnx/model.onnx_data"):
            path = snapshot / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(b"fixture")
        env["FORGEPLAN_MODEL_CACHE"] = str(cache.parent)
        for ws in ("ws-a", "ws-b"):
            (self.corpus / ws / ".git").mkdir()
        failed = run_eval.Run(["forgeplan", "setup", "--semantic"], self.corpus / "ws-a",
                              17, "", "authorization failed", 1)
        with mock.patch.object(run_eval, "CORPUS", self.corpus), \
             mock.patch.object(run_eval.subprocess, "run", return_value=mock.Mock(returncode=0)), \
             mock.patch.object(run_eval, "forgeplan", return_value=failed) as candidate:
            for ws in ("ws-a", "ws-b"):
                run_eval.setup_workspace(ws, env, lambda *_: None, prepare_local=False)
            candidate.assert_not_called()
            with self.assertRaisesRegex(RuntimeError, "authorization failed"):
                run_eval.setup_workspace("ws-a", env, lambda *_: None)
            candidate.assert_called_once_with(
                ["setup", "--semantic"], self.corpus / "ws-a", env, timeout=1200)
            self.assertEqual(env["HOME"], str(self.home))
            self.assertEqual(env["HF_HUB_OFFLINE"], "1")
        inventory = run_eval.model_inventory(env)
        (snapshot / "config.json").write_bytes(b"changed")
        self.assertNotEqual(run_eval.model_inventory(env), inventory)

    def test_each_query_refuses_fixture_mutation_before_next_leg(self):
        with mock.patch.object(run_eval, "CORPUS", self.corpus):
            basis = run_eval.fixture_basis()
            file = self.corpus / next(iter(frozen_fixture.FILES))
            def mutate(*_args):
                file.write_bytes(file.read_bytes() + b"changed")
                return run_eval.Run(["forgeplan"], self.corpus, 0, '{"results":[]}', "", 1)
            with mock.patch.object(run_eval, "forgeplan", side_effect=mutate) as candidate:
                with self.assertRaisesRegex(RuntimeError, "changed during a query"):
                    run_eval.query_forgeplan(["search"], self.corpus, {}, {"_fixture_basis": basis})
                with self.assertRaisesRegex(RuntimeError, "changed before a query"):
                    run_eval.query_forgeplan(["search"], self.corpus, {}, {"_fixture_basis": basis})
                self.assertEqual(candidate.call_count, 1)

    def test_graph_bare_target_stays_in_origin_source(self):
        frozen_fixture.reconstruct(self.corpus, self.home)
        lock = self.lock()
        frozen_fixture.validate_lock(lock, self.corpus)
        versions = {}
        for entry in lock["sources"]:
            ws = Path(entry["checkout_root"]).name
            sid = "src:" + hashlib.sha256(
                f"{entry['checkout_root']}@{entry['git_oid']}".encode()).hexdigest()[:16]
            files = {}
            for path in (self.corpus / ws / ".forgeplan").rglob("*.md"):
                relative = path.relative_to(self.corpus / ws / ".forgeplan").as_posix()
                raw = subprocess.check_output(
                    ["git", "show", f"{entry['git_oid']}:.forgeplan/{relative}"],
                    cwd=self.corpus / ws, env=frozen_fixture.git_env(self.home))
                self.assertEqual(raw, path.read_bytes())
                files[relative] = hashlib.sha256(raw).hexdigest()
            versions[ws] = {"source_id": sid, "source_path": entry["source_path"],
                            "pinned_version": entry["git_oid"], "pinned_files": files}
        a, b = versions["ws-a"]["source_id"], versions["ws-b"]["source_id"]
        origin = {"source_id": a, "canonical_key": "SPEC-002", "display_id": "SPEC-002"}
        foreign = {"source_id": b, "canonical_key": "SPEC-101", "display_id": "SPEC-101"}
        edge = {"from": origin, "to": None, "target": "SPEC-101",
                "relation": "based_on", "provenance": "frontmatter"}
        data = {"units": [{"source": {"source_id": a}, "canonical_key": "SPEC-002"}],
                "traversal_limits": ["unresolved_declared_relation"],
                "graph": {"nodes": [origin], "edges": [edge], "scope": "page_incident",
                          "total_nodes": 1, "total_edges": 1, "complete": True}}
        with mock.patch.object(run_eval, "CORPUS", self.corpus):
            outcome = run_eval.Outcome("pack")
            run_eval.validate_pack_graph(data, outcome, versions)
            self.assertEqual(outcome.contract_errors, [])
            origin_record = next(record for record in outcome.pack_catalog
                                 if record["source_id"] == a and record["key"] == "SPEC-002")
            self.assertEqual(run_eval.resolve_graph_target("SPEC-101", origin_record, outcome.pack_catalog), [])
            self.assertEqual([r["source_id"] for r in run_eval.resolve_graph_target(
                "spec-101@ws-b", origin_record, outcome.pack_catalog)], [b])
            self.assertEqual(run_eval.resolve_graph_target(
                "SPEC-101@ws-a", origin_record, outcome.pack_catalog), [])
            for changed in ({**edge, "to": foreign},
                            {**edge, "to": {**foreign, "display_id": "SPEC-002"}},
                            {**edge, "target": "SPEC-101@ws-b"}):
                invalid = run_eval.Outcome("pack")
                run_eval.validate_pack_graph({**data, "graph": {**data["graph"], "edges": [changed]}},
                                             invalid, versions)
                self.assertTrue(invalid.contract_errors)

if __name__ == "__main__":
    unittest.main()
