"""Resume-decision boundary tests for eval/resume_acceptance.py.

These certify the crediting logic: which recorded groups may be trusted,
which must be replayed, and that profiles never credit each other. Driving
the runner itself is covered by test_run_acceptance.py.
"""
from __future__ import annotations

import os
import tempfile
import sys
from pathlib import Path
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import resume_acceptance as resume


def result(**over) -> dict:
    base = {
        "executable": "/target/debug/deps/example-0123456789abcdef",
        "counts": {"passed": 3, "failed": 0, "ignored": 0},
        "exit": 0, "timed_out": False, "source_changed": False,
        "binary_changed": False, "ran_nothing": False,
    }
    base.update(over)
    return base


def run_entry(*results: dict, **over) -> dict:
    entry = {
        "group": "g",
        "phase": "workspace",
        "profile": "no-semantic",
        "executables": list(results),
        "test_binary_count": len(results),
        "support_binary_changed": False,
    }
    entry.update(over)
    return entry


class ClassifyTests(unittest.TestCase):

    def test_confirmed_pass_is_credited(self) -> None:
        self.assertEqual(resume.classify(run_entry(result()), "PASS"), "accept")

    def test_group_that_never_ran_is_replayed(self) -> None:
        self.assertEqual(resume.classify(None, None), "missing")

    def test_group_interrupted_before_execution_is_replayed(self) -> None:
        entry = run_entry(test_binary_count=2)  # no executables recorded
        self.assertEqual(resume.classify(entry, "NOT_RUN"), "missing")

    def test_partial_executables_are_not_credited_even_when_clean(self) -> None:
        # A crash between two test binaries must not leave a green group behind.
        entry = run_entry(result(), test_binary_count=2)
        self.assertEqual(resume.classify(entry, "FAIL"), "missing")

    def test_failed_test_is_replayed(self) -> None:
        entry = run_entry(result(counts={"passed": 2, "failed": 1, "ignored": 0}))
        self.assertEqual(resume.classify(entry, "FAIL"), "retry")

    def test_nonzero_exit_is_replayed_even_without_failed_counts(self) -> None:
        entry = run_entry(result(counts={"passed": 0, "failed": 0, "ignored": 0}, exit=101))
        self.assertEqual(resume.classify(entry, "FAIL"), "retry")

    def test_interrupted_execution_is_replayed(self) -> None:
        entry = run_entry(result(timed_out=True))
        self.assertEqual(resume.classify(entry, "FAIL"), "retry")

    def test_ignored_mandatory_tests_are_carried_not_replayed(self) -> None:
        entry = run_entry(result(counts={"passed": 2, "failed": 0, "ignored": 3}))
        self.assertEqual(resume.classify(entry, "FAIL"), "carry")

    def test_zero_run_is_carried_not_credited(self) -> None:
        entry = run_entry(result(counts={"passed": 0, "failed": 0, "ignored": 0},
                                 ran_nothing=True))
        self.assertEqual(resume.classify(entry, "FAIL"), "carry")

    def test_support_binary_change_is_a_hard_issue(self) -> None:
        entry = run_entry(result(), support_binary_changed=True)
        self.assertEqual(resume.classify(entry, "FAIL"), "retry")

    def test_stale_pass_does_not_mask_missing_or_failed_execution(self) -> None:
        self.assertEqual(resume.classify(None, "PASS"), "missing")
        self.assertEqual(resume.classify(run_entry(result(exit=1)), "PASS"), "retry")

    def test_interruption_after_last_executable_retries_unfinalized_group(self) -> None:
        entry = run_entry(result())
        del entry["support_binary_changed"]
        self.assertEqual(resume.classify(entry, "NOT_RUN"), "retry")
        self.assertEqual(resume.classify(entry, "PASS"), "retry")
        self.assertEqual(resume.classify(run_entry(result()), "NOT_RUN"), "retry")

    def test_clean_executables_do_not_override_conflicting_inventory(self) -> None:
        self.assertEqual(resume.classify(run_entry(result()), "FAIL"), "retry")


class ProofReuseTests(unittest.TestCase):
    def test_clean_doctest_reused_but_drift_and_hard_failures_are_retried(self) -> None:
        fingerprints = {"cargo_lock": "lock-digest"}
        env = {"FORGEPLAN_JSON_CONTRACT_CAPTURE": "/tmp/existing-collector"}
        doc = result(environment=env, source_fingerprints_before=fingerprints,
                     source_fingerprints_after=fingerprints)
        self.assertFalse(resume.doctest_needs_run(doc, fingerprints, env, False))
        self.assertTrue(resume.doctest_needs_run(doc, {"cargo_lock": "other"}, env, False))
        self.assertTrue(resume.doctest_needs_run(doc, fingerprints, {}, False))
        self.assertTrue(resume.doctest_needs_run({**doc, "exit": 1}, fingerprints, env, False))

    def test_ignored_doctests_are_retained_without_claiming_pass(self) -> None:
        doc = result(counts={"passed": 1, "failed": 0, "ignored": 1},
                     environment={}, source_fingerprints_before={}, source_fingerprints_after={})
        self.assertFalse(resume.doctest_needs_run(doc, {}, {}, False))
        self.assertTrue(resume.doctest_needs_run(doc, {}, {}, True))

    def test_missing_capture_envelope_is_rejected(self) -> None:
        with self.assertRaisesRegex(resume.runner.Failure, "FORGEPLAN_JSON_CONTRACT_CAPTURE"):
            resume.verify_environment({"FORGEPLAN_JSON_CONTRACT_CAPTURE": "/tmp/original"}, {})

    def test_resume_rejects_build_overrides_and_umask_without_logging_values(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            scratch = Path(directory)
            prior_mask = os.umask(0o077)
            try:
                with patch.dict(os.environ, {"RUSTC_WRAPPER": "baseline-wrapper",
                                             "CARGO_REGISTRY_TOKEN": "fixture-only"}):
                    recorded = resume.runner.checkpoint_environment(scratch)
                    self.assertNotIn("baseline-wrapper", recorded.values())
                    self.assertNotIn("CARGO_REGISTRY_TOKEN", recorded)
                    for var in ("RUSTC_WRAPPER", "CC", "CFLAGS", "CARGO_HOME",
                                "CARGO_TARGET_AARCH64_APPLE_DARWIN_LINKER"):
                        with self.subTest(var=var), patch.dict(os.environ, {var: "other-build-input"}):
                            with self.assertRaisesRegex(resume.runner.Failure, rf"differs: {var}$"):
                                resume.verify_environment(recorded, resume.runner.checkpoint_environment(scratch))
                    os.umask(0o027)
                    with self.assertRaisesRegex(resume.runner.Failure, r"differs: umask$"):
                        resume.verify_environment(recorded, resume.runner.checkpoint_environment(scratch))
                    self.assertEqual(os.umask(0o077), 0o027)
                    with self.assertRaisesRegex(resume.runner.Failure, r"differs: test_scratch_parent$"):
                        resume.verify_environment(recorded, resume.runner.checkpoint_environment(scratch / "other"))
            finally:
                os.umask(prior_mask)


class KeptRunsTests(unittest.TestCase):

    def test_replaying_a_group_under_one_profile_keeps_the_other_profiles_record(self) -> None:
        # Regression: a semantic re-run once deleted the credited no-semantic
        # records of the same groups from the merged report.
        base_runs = [
            run_entry(result(), profile="no-semantic"),
            run_entry(result(), profile="semantic"),
            {"phase": "workspace", "profile": "semantic", "check": {"exit": 0, "timed_out": False}},
            {"phase": "workspace", "profile": "no-semantic", "check": {"exit": 0, "timed_out": False}},
        ]
        kept = resume.kept_runs(base_runs, {("semantic", "g")}, set(), set())
        self.assertEqual(
            [(entry.get("profile"), entry.get("group")) for entry in kept],
            [("no-semantic", "g"), ("semantic", None), ("no-semantic", None)],
        )

    def test_replayed_pair_drops_only_its_own_record(self) -> None:
        base_runs = [run_entry(result(), profile="semantic"),
                     run_entry(result(), profile="no-semantic")]
        kept = resume.kept_runs(base_runs, {("semantic", "g"), ("no-semantic", "g")}, set(), set())
        self.assertEqual(kept, [])

    def test_red_check_does_not_discard_successful_docs_or_another_profile(self) -> None:
        no_semantic_check = {"phase": "workspace", "profile": "no-semantic", "check": {"exit": 1}}
        no_semantic_docs = {"phase": "workspace", "profile": "no-semantic", "doctests": {"exit": 0}}
        semantic_check = {"phase": "workspace", "profile": "semantic", "check": {"exit": 0}}
        self.assertEqual(resume.kept_runs(
            [no_semantic_check, no_semantic_docs, semantic_check], set(), {"no-semantic"}, set()),
            [no_semantic_docs, semantic_check],
        )


class FailureStringTests(unittest.TestCase):

    def test_verdict_lines_match_the_runner_format(self) -> None:
        entry = run_entry(
            result(counts={"passed": 1, "failed": 1, "ignored": 2}, exit=101,
                   ran_nothing=False),
            result(counts={"passed": 0, "failed": 0, "ignored": 0}, ran_nothing=True),
            support_binary_changed=True,
        )
        self.assertEqual(
            resume.failure_strings("forgeplan-mcp:test:example", entry),
            [
                "forgeplan-mcp:test:example: test summary contains failures",
                "forgeplan-mcp:test:example: 2 ignored mandatory tests",
                "forgeplan-mcp:test:example: example-0123456789abcdef exited 101",
                "forgeplan-mcp:test:example: example-0123456789abcdef ran zero tests — RUN DID NOT HAPPEN, which is not a pass",
                "forgeplan-mcp:test:example: supporting CLI/MCP binary changed during execution",
            ],
        )

    def test_clean_run_produces_no_verdict_lines(self) -> None:
        self.assertEqual(resume.failure_strings("g", run_entry(result())), [])


if __name__ == "__main__":
    unittest.main()
