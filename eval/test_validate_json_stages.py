"""Synthetic inputs for the stage validator, not CLI conformance evidence."""
import copy
import io
import json
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest.mock import patch

from jsonschema.exceptions import ValidationError

import validate_json_contract as contract


def details_for(stage):
    if stage == "creation":
        return {
            "stage": stage, "note_state": "not_committed", "note_id": None,
            "note_key": None, "link_state": "not_started", "drain_state": "not_started",
        }
    details = {
        "stage": stage, "note_state": "committed", "note_id": "NOTE-001",
        "note_key": "note-example", "link_state": "committed",
    }
    if stage == "link":
        details.update(link_state="not_committed", drain_state="not_started")
    elif stage == "drain":
        details["drain_state"] = "failed"
    else:
        details.update(reconcile_state="failed", generation_id=None)
    return details


def capture(stage="reconcile", details=None):
    payload = {
        "ok": False,
        "error": {
            "code": "save_failed", "message": "save failed",
            "details": details if details is not None else details_for(stage),
        },
        "meta": {"v": 2},
    }
    return {
        "command": "reason", "branch": 6, "version": 2, "stage": stage,
        "exit": 1, "expected_exit": 1,
        "stdout_hex": (json.dumps(payload) + "\n").encode("utf-8").hex(),
        "stderr_hex": "", "expected_stderr_hex": "",
        "state_assertion": "synthetic validator input",
    }


class StageValidatorTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.entries, cls.documents, cls.registry = contract.catalog()

    def validate(self, case, documents=None):
        return contract.validate_capture(
            case, self.entries, self.documents if documents is None else documents,
            self.registry,
        )

    def test_approved_reconcile_and_named_stages(self):
        for stage in ("reconcile", "creation", "link", "drain"):
            with self.subTest(stage=stage):
                self.assertEqual(self.validate(capture(stage)), ("reason", 6, 2))

    def test_unknown_payload_stage_fails_closed_union(self):
        with self.assertRaises(ValidationError):
            self.validate(capture("unknown"))

    def test_label_must_match_payload(self):
        with self.assertRaisesRegex(ValueError, "stage label disagrees"):
            self.validate(capture("reconcile", details_for("drain")))

    def test_missing_reconcile_state_and_extra_detail_fail(self):
        missing = details_for("reconcile")
        del missing["reconcile_state"]
        extra = details_for("reconcile")
        extra["drain_state"] = "failed"
        for details in (missing, extra):
            with self.subTest(details=details), self.assertRaises(ValidationError):
                self.validate(capture(details=details))

    def test_stage_label_is_required_and_nonempty_string(self):
        for label in (None, "", "  ", 1):
            case = capture()
            if label is None:
                del case["stage"]
            else:
                case["stage"] = label
            with self.subTest(label=label), self.assertRaisesRegex(ValueError, "stage label"):
                self.validate(case)

    def test_duplicate_definitions_rejected_even_for_extra_stage(self):
        documents = copy.deepcopy(self.documents)
        entry = self.entries["reason"]
        branch = contract.pointer(documents[entry["schema_uri"]], entry["catalog_pointer"])["branches"][6]
        branch["stage_oracles"].append(copy.deepcopy(branch["stage_oracles"][0]))
        with self.assertRaisesRegex(ValueError, "duplicate stage-specific"):
            self.validate(capture(), documents)

    def test_staged_capture_still_requires_strict_wire_and_channels(self):
        cases = []
        case = capture()
        case["stdout_hex"] = bytes.fromhex(case["stdout_hex"]).rstrip(b"\n").hex()
        cases.append(case)
        case = capture()
        case["stdout_hex"] = b'{"ok":false,"ok":false}\n'.hex()
        cases.append(case)
        case = capture()
        case["stdout_hex"] = b'{"value":NaN}\n'.hex()
        cases.append(case)
        case = capture()
        case["exit"] = 0
        cases.append(case)
        case = capture()
        case["stderr_hex"] = b"unexpected".hex()
        cases.append(case)
        for case in cases:
            with self.subTest(case=case), self.assertRaises(ValueError):
                self.validate(case)

    def test_matching_named_oracle_is_applied_after_full_branch(self):
        documents = copy.deepcopy(self.documents)
        entry = self.entries["reason"]
        branch = contract.pointer(documents[entry["schema_uri"]], entry["catalog_pointer"])["branches"][6]
        oracle = next(item for item in branch["stage_oracles"] if item["stage"] == "creation")
        oracle["v2_schema"] = False
        with self.assertRaises(ValidationError):
            self.validate(capture("creation"), documents)
        self.assertEqual(self.validate(capture(), documents), ("reason", 6, 2))

    def test_completeness_requires_each_named_stage_not_reconcile(self):
        required = {
            (name, index, version)
            for name, entry in self.entries.items()
            for index, branch in enumerate(contract.pointer(
                self.documents[entry["schema_uri"]], entry["catalog_pointer"]
            )["branches"])
            for version in (1, 2) if contract.applicable(branch, version)
        }
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory)
            (path / "reconcile.json").write_text(json.dumps(capture()), encoding="utf-8")

            def run():
                output = io.StringIO()
                with patch.object(sys, "argv", ["validate_json_contract.py", directory]), redirect_stdout(output):
                    result = contract.main()
                return result, output.getvalue()

            result, output = run()
            self.assertEqual(result, 1)
            for stage in ("creation", "link", "drain"):
                self.assertIn(f"NOT_RUN reason branch=6 v=2 stage={stage}", output)
            self.assertNotIn("NOT_RUN reason branch=6 v=2 stage=reconcile", output)
            self.assertIn(f"/{len(required)} branch-version cases", output)
            for stage in ("creation", "link", "drain"):
                (path / f"{stage}.json").write_text(json.dumps(capture(stage)), encoding="utf-8")
            result, output = run()
            self.assertEqual(result, 1)  # Other catalog cases remain absent.
            self.assertNotIn("NOT_RUN reason branch=6 v=2", output)
            self.assertIn(f"/{len(required)} branch-version cases", output)
            self.assertIn("0 invalid captures", output)


if __name__ == "__main__":
    unittest.main()
