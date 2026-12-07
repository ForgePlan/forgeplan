from copy import deepcopy
import json
import unittest
from typing import Any

from jsonschema.exceptions import ValidationError

import validate_json_contract as contract


def case(payload, version=1):
    return {
        "command": "list", "branch": 0, "version": version,
        "exit": 0, "expected_exit": 0,
        "stdout_hex": (json.dumps(payload) + "\n").encode().hex(),
        "stderr_hex": "", "expected_stderr_hex": "",
        "state_assertion": "empty fixture remains empty",
    }


def constellation_search_result() -> dict[str, Any]:
    source = {
        "source_id": "src:0123456789abcdef",
        "path": ".",
        "channel": "markdown",
        "version_key": "a" * 64,
    }
    return {
        "hits": [{
            "canonical_key": "adr-shared",
            "relative_path": "adrs/ADR-001-a.md",
            "conflicting": False,
            "display_id": "ADR-001",
            "title": "Shared",
            "kind": "adr",
            "status": "active",
            "semantic_state": None,
            "source": source,
        }],
        "sources": [source],
        "failures": [],
        "truncated": False,
        "partial": False,
        "diagnostics": {"version": 1, "sources": [{
            "source_id": source["source_id"],
            "version": source["version_key"],
            "coverage": "complete",
            "observed_group_count": 0,
            "details_complete": True,
            "diagnostics": [],
        }]},
    }


def constellation_search_collision() -> dict[str, Any]:
    result = constellation_search_result()
    first = result["hits"][0]
    first["conflicting"] = True
    second = {**first, "relative_path": "adrs/ADR-001-b.md"}
    peer = {
        **first, "canonical_key": "adr-peer", "relative_path": "adrs/ADR-002.md",
        "display_id": "ADR-002", "title": "Peer", "conflicting": False,
    }
    result["hits"].extend([second, peer])
    result["diagnostics"]["sources"][0].update(
        observed_group_count=1,
        diagnostics=[{
            "class": "canonical_collision",
            "canonical_key": first["canonical_key"],
            "claimants": [
                {"relative_path": hit["relative_path"], "display_id": hit["display_id"]}
                for hit in (first, second)
            ],
            "dedup_key": "canonical-collision:v1:" + "b" * 64,
            "reference_coverage": "not_checked",
            "check_command": "forgeplan reconcile-ids --workspace . --check-only --json",
            "check_context": "Run from the parent of the selected .forgeplan directory.",
            "lookup_instruction": "Use the exact dedup_key in the approved destination.",
            "filing_instruction": "Report only without separate destination approval.",
            "repair_instruction": "Applying a fresh plan requires separate approval.",
        }],
    )
    return result


def constellation_search_case(result: dict[str, Any], version: int) -> dict[str, Any]:
    payload = result if version == 1 else {"ok": True, "result": result, "meta": {"v": 2}}
    capture = case(payload, version)
    capture.update(
        command="constellation search",
        state_assertion="search fixture source state remains unchanged",
    )
    return capture


class ContractValidatorTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.entries, cls.documents, cls.registry = contract.catalog()

    def validate(self, capture):
        return contract.validate_capture(capture, self.entries, self.documents, self.registry)

    def test_origin_refs_and_v2_closed_envelope(self):
        self.assertEqual(self.validate(case([])), ("list", 0, 1))
        self.assertEqual(self.validate(case({"ok": True, "result": [], "meta": {"v": 2}}, 2)), ("list", 0, 2))
        with self.assertRaises(ValidationError):
            self.validate(case({"ok": True, "result": [], "meta": {"v": 2}, "unexpected": 1}, 2))

    def test_wrong_exit_stderr_and_multiple_documents_fail(self):
        bad = case([])
        bad["exit"] = 1
        with self.assertRaises(ValueError):
            self.validate(bad)
        bad = case([])
        bad["stderr_hex"] = b"unexpected".hex()
        with self.assertRaises(ValueError):
            self.validate(bad)
        bad = case([])
        bad["stdout_hex"] = b"[]\n{}\n".hex()
        with self.assertRaises(ValueError):
            self.validate(bad)
        bad["stdout_hex"] = b'{"x":NaN}\n'.hex()
        with self.assertRaises(ValueError):
            self.validate(bad)
        bad["stdout_hex"] = b'{"ok":true,"ok":false}\n'.hex()
        with self.assertRaises(ValueError):
            self.validate(bad)

    def test_target_override_and_invalid_branch(self):
        entry = self.entries["coverage"]
        doc = self.documents[entry["schema_uri"]]
        schema, _ = contract.branch_schema(entry, doc, 1, 1)
        self.assertEqual(schema, {"$ref": "#/$defs/V1UnsupportedOperation"})
        with self.assertRaises(ValueError):
            contract.branch_schema(entry, doc, -1, 1)
        get = self.entries["get"]
        doc = self.documents[get["schema_uri"]]
        branches = contract.pointer(doc, get["catalog_pointer"])["branches"]
        self.assertTrue(contract.applicable(branches[0], 1))
        self.assertFalse(contract.applicable(branches[0], 2))
        self.assertFalse(contract.applicable(branches[1], 1))
        self.assertTrue(contract.applicable(branches[1], 2))

    def test_ingest_error_report_is_closed_and_requires_safe_fields(self):
        entry = self.entries["ingest"]
        doc = self.documents[entry["schema_uri"]]
        schema, _ = contract.branch_schema(entry, doc, 1, 2)
        wrapped = {"$schema": doc["$schema"], "$id": doc["$id"], "$defs": doc["$defs"], "allOf": [schema]}
        validator = contract.Draft202012Validator(wrapped, registry=self.registry)
        result = {"drafts": [], "skipped": [], "errors": [{"code": "rule_failed", "error_index": 0}], "_next_action": None, "draft_count": 1, "committed_count": 0, "committed_ids": [], "rule_error_count": 1}
        payload = {"ok": True, "result": result, "meta": {"v": 2}}
        validator.validate(payload)
        del result["draft_count"]
        with self.assertRaises(ValidationError):
            validator.validate(payload)
        result["draft_count"] = 1
        result["secret"] = "must not leak"
        with self.assertRaises(ValidationError):
            validator.validate(payload)


    def test_ingest_apply_rule_error_requires_safe_commit_report(self):
        entry = self.entries["ingest"]
        doc = self.documents[entry["schema_uri"]]
        schema, _ = contract.branch_schema(entry, doc, 2, 2)
        wrapped = {"$schema": doc["$schema"], "$id": doc["$id"], "$defs": doc["$defs"], "allOf": [schema]}
        validator = contract.Draft202012Validator(wrapped, registry=self.registry)
        result = {
            "drafts": [{"id": "note-one"}], "skipped": [{"code": "other"}],
            "errors": [{"code": "rule_failed", "error_index": 0}],
            "written": [{"id": "note-one", "kind": "note"}],
            "skipped_existing": [], "write_errors": [], "_next_action": None,
            "draft_count": 2, "committed_count": 1, "committed_ids": ["note-one"],
            "rule_error_count": 1, "completed_links": [], "failed_operation": None,
        }
        payload = {"ok": True, "result": result, "meta": {"v": 2}}
        validator.validate(payload)
        del result["completed_links"]
        with self.assertRaises(ValidationError):
            validator.validate(payload)
        result["completed_links"] = []
        result["written"][0]["title"] = "private input"
        with self.assertRaises(ValidationError):
            validator.validate(payload)

    def test_identity_v5_success_requires_availability_and_v2_proof(self):
        entry = self.entries["search"]
        doc = self.documents[entry["schema_uri"]]
        base = {
            "results": [], "index": "identity-v5", "mode": "semantic",
            "semantic_available": True, "eligible_rows": 0, "expected_rows": 2,
            "semantic_scope": "prefix", "snapshot_id": "snapshot",
            "persisted": True, "source_set_digest": "digest",
        }
        def validator(name):
            return contract.Draft202012Validator(
                {"$schema": doc["$schema"], "$id": doc["$id"], "$defs": doc["$defs"], "$ref": "#/$defs/" + name},
                registry=self.registry,
            )
        validator("search-identity-v5-v1").validate(base)
        with self.assertRaises(ValidationError):
            validator("search-identity-v5-v1").validate({**base, "semantic_available": False})
        proof = {
            "profile_digest": "p", "model_snapshot_digest": "m", "legacy_source_digest": "s",
            "pinned_artifacts_version": 1, "pinned_relations_version": 2, "pinned_evidence_version": 3,
        }
        payload = {"ok": True, "result": {**base, **proof}, "meta": {"v": 2}}
        validator("search-identity-v5-v2").validate(payload)
        payload["result"]["semantic_available"] = False
        with self.assertRaises(ValidationError):
            validator("search-identity-v5-v2").validate(payload)
        payload["result"]["semantic_available"] = True
        del payload["result"]["profile_digest"]
        with self.assertRaises(ValidationError):
            validator("search-identity-v5-v2").validate(payload)



    def test_search_unavailable_is_closed_and_distinguishes_its_details(self):
        entry = self.entries["search"]
        doc = self.documents[entry["schema_uri"]]
        schema, _ = contract.branch_schema(entry, doc, 6, 2)
        wrapped = {"$schema": doc["$schema"], "$id": doc["$id"], "$defs": doc["$defs"], "allOf": [schema]}
        validator = contract.Draft202012Validator(wrapped, registry=self.registry)
        def envelope(code, details):
            return {"ok": False, "error": {"code": code, "message": "unavailable", "details": details}, "meta": {"v": 2}}
        validator.validate(envelope("search_failed", {}))
        validator.validate(envelope("semantic_unavailable", {}))
        validator.validate(envelope("semantic_unavailable", {"eligible_rows": 0, "expected_rows": 3}))
        for code, details in [
            ("internal", {}),
            ("semantic_unavailable", {"eligible_rows": 0}),
            ("semantic_unavailable", {"eligible_rows": 1, "expected_rows": 3}),
            ("semantic_unavailable", {"eligible_rows": -1, "expected_rows": 3}),
            ("semantic_unavailable", {"eligible_rows": 0, "expected_rows": 3, "extra": 1}),
            ("search_failed", {"eligible_rows": 0, "expected_rows": 3}),
        ]:
            with self.assertRaises(ValidationError):
                validator.validate(envelope(code, details))


    def assert_constellation_search(
        self, result: dict[str, Any], *, accepted: bool, scenario: str,
    ) -> None:
        for version in (1, 2):
            with self.subTest(scenario=scenario, version=version):
                capture = constellation_search_case(result, version)
                if accepted:
                    self.assertEqual(self.validate(capture), ("constellation search", 0, version))
                else:
                    with self.assertRaises(ValidationError):
                        self.validate(capture)

    def test_constellation_search_accepts_normal_collision_and_zero_hits(self) -> None:
        normal = constellation_search_result()
        collision = constellation_search_collision()
        for scenario, result in (
            ("normal", normal),
            ("collision", collision),
            ("zero", {**normal, "hits": []}),
            ("collision outside top hit", {
                **collision, "hits": collision["hits"][-1:], "truncated": True,
            }),
            ("collision with zero hits", {**collision, "hits": []}),
        ):
            self.assert_constellation_search(result, accepted=True, scenario=scenario)

    def test_constellation_search_accepts_partial_with_known_and_unknown_versions(self) -> None:
        pinned = constellation_search_result()
        pin = ":".join(("a" * 40, "b" * 40, "c" * 64))
        pinned["sources"][0].update(channel="pinned_git", version_key=pin)
        pinned["diagnostics"]["sources"][0]["version"] = pin
        unavailable = {
            "source_id": "src:1123456789abcdef",
            "version": ":".join(("d" * 40, "e" * 40, "f" * 64)),
            "coverage": "unavailable",
            "observed_group_count": 0,
            "details_complete": False,
            "diagnostics": [{
                "class": "incomplete_content",
                "relative_path": None,
                "detail": "source unavailable",
            }],
        }
        skipped = {
            **unavailable,
            "source_id": "src:2123456789abcdef",
            "version": None,
            "coverage": "skipped",
            "diagnostics": [{
                **unavailable["diagnostics"][0],
                "detail": "source was not pinned",
            }],
        }
        pinned["diagnostics"]["sources"].extend([unavailable, skipped])
        failure = {"path": ".", "reason": "source unavailable"}
        pinned.update(failures=[failure, failure], partial=True)
        self.assert_constellation_search(pinned, accepted=True, scenario="snapshot partial")

        live = constellation_search_result()
        live["diagnostics"]["sources"][0].update(
            coverage="partial",
            details_complete=False,
            diagnostics=[
                {
                    "class": "invalid_links",
                    "relative_path": "adrs/ADR-002.md",
                    "detail": "artifact has invalid structural links",
                },
                {
                    "class": "incomplete_content",
                    "relative_path": "adrs/ADR-003.md",
                    "detail": "artifact content is incomplete",
                },
            ],
        )
        live["diagnostics"]["sources"].append({**unavailable, "version": None})
        live.update(failures=[failure], partial=True)
        self.assert_constellation_search(live, accepted=True, scenario="live partial")

    def test_constellation_search_rejects_missing_fields_and_extra_fields(self) -> None:
        collision = constellation_search_collision()

        def target(result: dict[str, Any], location: str) -> dict[str, Any]:
            diagnostics = result["diagnostics"]
            source = diagnostics["sources"][0]
            finding = source["diagnostics"][0]
            return {
                "result": result,
                "hit": result["hits"][0],
                "diagnostics": diagnostics,
                "source": source,
                "finding": finding,
                "claimant": finding["claimants"][0],
            }[location]

        for location in ("result", "hit", "diagnostics", "source", "finding", "claimant"):
            result = deepcopy(collision)
            target(result, location)["unexpected"] = True
            self.assert_constellation_search(result, accepted=False, scenario=f"extra {location}")
        for location, field in (
            ("result", "diagnostics"),
            ("hit", "relative_path"),
            ("hit", "conflicting"),
            ("source", "version"),
            ("finding", "repair_instruction"),
            ("claimant", "display_id"),
        ):
            result = deepcopy(collision)
            del target(result, location)[field]
            self.assert_constellation_search(result, accepted=False, scenario=f"missing {field}")

    def test_constellation_search_rejects_wrong_diagnostic_types_and_tags(self) -> None:
        for version in (2, "1", True):
            result = constellation_search_result()
            result["diagnostics"]["version"] = version
            self.assert_constellation_search(result, accepted=False, scenario=f"version {version!r}")
        for field, value in (
            ("version", 1),
            ("version", ""),
            ("version", None),
            ("coverage", "unknown"),
            ("observed_group_count", -1),
            ("details_complete", "true"),
        ):
            result = constellation_search_result()
            result["diagnostics"]["sources"][0][field] = value
            self.assert_constellation_search(result, accepted=False, scenario=f"{field}={value!r}")
        for coverage, version in (("partial", None), ("skipped", "a" * 64)):
            result = constellation_search_result()
            result["diagnostics"]["sources"][0].update(coverage=coverage, version=version)
            self.assert_constellation_search(
                result, accepted=False, scenario=f"{coverage} with version {version!r}",
            )
        for finding in (
            {"class": "unknown", "relative_path": "adrs/ADR-002.md", "detail": "invalid"},
            {"class": "invalid_links", "relative_path": None, "detail": "invalid"},
            {"class": "invalid_links", "relative_path": "a.md", "detail": "invalid", "extra": 1},
            {"class": "incomplete_content", "relative_path": None, "detail": 1},
            {"class": "incomplete_content", "relative_path": None, "detail": "partial", "extra": 1},
        ):
            result = constellation_search_result()
            result["diagnostics"]["sources"][0]["diagnostics"] = [finding]
            self.assert_constellation_search(result, accepted=False, scenario=repr(finding))
        result = constellation_search_result()
        result["hits"][0]["conflicting"] = 0
        self.assert_constellation_search(result, accepted=False, scenario="non-boolean conflict flag")

    def test_constellation_search_rejects_unsafe_paths_in_hits_and_diagnostics(self) -> None:
        for path in (
            "", ".", "..", "/tmp/private.md", "C:/private.md", r"C:\private.md",
            r"\\server\private.md", "adrs/../private.md", "adrs/./x.md",
            "adrs//x.md", "adrs/", "adrs/\x00private.md",
        ):
            result = constellation_search_result()
            result["hits"][0]["relative_path"] = path
            self.assert_constellation_search(result, accepted=False, scenario=f"hit {path!r}")

        for path in ("/tmp/private.md", "adrs/../private.md"):
            result = constellation_search_collision()
            finding = result["diagnostics"]["sources"][0]["diagnostics"][0]
            finding["claimants"][0]["relative_path"] = path
            self.assert_constellation_search(result, accepted=False, scenario=f"claimant {path!r}")

            for kind in ("invalid_links", "incomplete_content"):
                result = constellation_search_result()
                result["diagnostics"]["sources"][0]["diagnostics"] = [
                    {"class": kind, "relative_path": path, "detail": "invalid artifact"}
                ]
                self.assert_constellation_search(result, accepted=False, scenario=f"{kind} {path!r}")

    def test_constellation_search_requires_redacted_source_and_failure_paths(self) -> None:
        for path in ("/tmp/.forgeplan", "../.forgeplan"):
            hit = constellation_search_result()
            hit["hits"][0]["source"] = {**hit["sources"][0], "path": path}
            self.assert_constellation_search(hit, accepted=False, scenario=f"hit source {path!r}")
            sources = constellation_search_result()
            sources["sources"] = [{**sources["sources"][0], "path": path}]
            self.assert_constellation_search(sources, accepted=False, scenario=f"source {path!r}")
            failure = constellation_search_result()
            failure.update(failures=[{"path": path, "reason": "source unavailable"}], partial=True)
            self.assert_constellation_search(failure, accepted=False, scenario=f"failure {path!r}")

        result = constellation_search_result()
        result.update(failures=[{"path": ".", "reason": "cannot read /tmp/private"}], partial=True)
        self.assert_constellation_search(result, accepted=False, scenario="unredacted failure reason")


    def test_plain_pack_receipt_measures_full_envelope(self):
        result = {
            "task": "query", "sources": [], "units": [], "omitted": [], "failures": [],
            "receipt": {"budget_tokens": 10000, "used_tokens": 0, "token_kind": "estimated_utf8_bytes_div_4",
                        "units": 0, "per_role": {}, "per_source": {}, "measured_bytes": 0, "byte_cap": 40000},
            "retrieval_mode": "lexical", "closure_profile": "declared-closure-v1",
            "graph": {"nodes": [], "edges": [], "scope": "page_incident", "total_nodes": 0, "total_edges": 0, "complete": True},
            "source_complete": True, "traversal_complete": True, "delivery_complete": True,
            "bounds": {"max_depth": 4, "max_nodes": 256, "max_edges": 1024, "max_millis": 5000},
            "traversal_limits": [], "next_cursor": None, "mermaid_navigation": None,
        }
        payload = {"ok": True, "result": result, "meta": {"v": 2}}
        for _ in range(10):
            raw = (json.dumps(payload, separators=(",", ":")) + "\n").encode()
            if result["receipt"]["measured_bytes"] == len(raw) and result["receipt"]["used_tokens"] == (len(raw) + 3) // 4:
                break
            result["receipt"]["measured_bytes"] = len(raw)
            result["receipt"]["used_tokens"] = (len(raw) + 3) // 4
        capture = case([])
        capture.update(command="constellation pack", branch=0, version=2, stdout_hex=raw.hex())
        self.assertEqual(self.validate(capture), ("constellation pack", 0, 2))
        payload["result"]["receipt"]["measured_bytes"] += 1
        capture["stdout_hex"] = (json.dumps(payload, separators=(",", ":")) + "\n").encode().hex()
        with self.assertRaises(ValueError):
            self.validate(capture)


if __name__ == "__main__":
    unittest.main()
