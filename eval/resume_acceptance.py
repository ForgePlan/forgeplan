"""Resume an interrupted acceptance run instead of replaying it from scratch.

The full runner (run_acceptance.py) always writes into a fresh output
directory and therefore cannot continue a stopped run: every restart would
re-execute hours of already-confirmed groups. This tool imports the runner as
a library, verifies that the recorded results still apply to the current
sources/toolchain, credits confirmed PASS groups from the base receipt, and
re-executes only what is missing, interrupted or red.

Groups whose only issues are ignored mandatory tests or "ran zero tests" are
carried forward unchanged (special lanes are settled separately); pass
--retry-carried to replay them too.

Usage:
  eval/resume_acceptance.py --base <result.json> --out <dir> \
      [--profile no-semantic|semantic|all] [--plan] [--retry-carried] \
      [--include-source PATH ...] [--freeze freeze.json] [--command-json FILE]

Typical chain: each run's merged result.json becomes the next run's --base.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import run_acceptance as runner  # noqa: E402  (path setup must come first)


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def verify_freeze(root: Path, freeze_path: Path) -> str:
    """Every frozen input still matches the tree, else prior results do not apply."""
    freeze = json.loads(freeze_path.read_text())
    mismatched = []
    for entry in freeze["files"]:
        path = root / entry["path"]
        if not path.is_file():
            mismatched.append(f"{entry['path']}: missing")
            continue
        if path.stat().st_size != entry["bytes"] or sha256_file(path) != entry["sha256"]:
            mismatched.append(f"{entry['path']}: bytes/sha256 drift")
    if mismatched:
        raise runner.Failure(
            "freeze mismatch, base results are not applicable:\n  "
            + "\n  ".join(mismatched[:20])
        )
    return sha256_file(freeze_path)


def group_issues(run_entry: dict) -> tuple[bool, bool]:
    """(hard_issue, skipped_only) from one group's execution records."""
    hard = bool(run_entry.get("support_binary_changed"))
    skipped_only = False
    for result in run_entry.get("executables", []):
        if (
            result["counts"]["failed"]
            or result["exit"] != 0
            or result["timed_out"]
            or result.get("disk_stopped")
            or result["source_changed"]
            or result["binary_changed"]
        ):
            hard = True
        if result["counts"]["ignored"] or result["ran_nothing"]:
            skipped_only = True
    return hard, skipped_only


def classify(entry: dict | None, status: str | None) -> str:
    """Credit only finalized workspace groups in the requested profile."""
    if not entry or not entry.get("executables"):
        return "missing"
    if len(entry["executables"]) < entry.get("test_binary_count", 0):
        return "missing"
    if len(entry["executables"]) != entry.get("test_binary_count"):
        return "retry"
    if entry.get("support_binary_changed") is not False:
        return "retry"
    hard, skipped_only = group_issues(entry)
    if hard or status not in {"PASS", "FAIL"}:
        return "retry"
    if skipped_only:
        return "carry" if status == "FAIL" else "retry"
    return "accept" if status == "PASS" else "retry"


def same_process(record: dict | None, fingerprints: dict, environment: dict) -> bool:
    """A retained command must have finished against the same recorded inputs."""
    return (
        record is not None
        and record.get("exit") == 0
        and not record.get("timed_out")
        and not record.get("disk_stopped")
        and record.get("source_fingerprints_before") == fingerprints
        and record.get("source_fingerprints_after") == fingerprints
        and record.get("environment") == environment
    )


def doctest_needs_run(record: dict | None, fingerprints: dict, environment: dict,
                      retry_carried: bool) -> bool:
    if record is None or not same_process(record, fingerprints, environment):
        return True
    counts = record["counts"]
    return bool(counts["failed"] or
                retry_carried and (counts["ignored"] or record["ran_nothing"]))


def verify_environment(recorded: dict, actual: dict) -> None:
    changed = sorted(key for key in recorded.keys() | actual.keys()
                     if recorded.get(key) != actual.get(key))
    if changed:
        raise runner.Failure("checkpoint environment differs: " + ", ".join(changed))


def profile_env_for(profile: str, environment: dict[str, str]) -> dict[str, str]:
    if profile == "semantic":
        return {**environment, "FORGEPLAN_REQUIRE_MODEL_IN_TESTS": "1"}
    return environment


def failure_strings(group_name: str, run_entry: dict) -> list[str]:
    """The same verdict lines main() records, regenerated from run data."""
    failures = []
    for result in run_entry.get("executables", []):
        name = Path(result.get("executable", "executable")).name
        if result["counts"]["failed"]:
            failures.append(f"{group_name}: test summary contains failures")
        if result["counts"]["ignored"]:
            failures.append(f"{group_name}: {result['counts']['ignored']} ignored mandatory tests")
        if result["timed_out"] or result.get("disk_stopped"):
            failures.append(f"{group_name}: execution interrupted")
        if result["exit"] != 0:
            failures.append(f"{group_name}: {name} exited {result['exit']}")
        if result["source_changed"]:
            failures.append(f"{group_name}: source/test/harness files changed during execution")
        if result["binary_changed"]:
            failures.append(f"{group_name}: test executable changed during execution")
        if result["ran_nothing"]:
            failures.append(
                f"{group_name}: {name} ran zero tests — RUN DID NOT HAPPEN, which is not a pass"
            )
    if run_entry.get("support_binary_changed"):
        failures.append(f"{group_name}: supporting CLI/MCP binary changed during execution")
    return failures


def kept_runs(base_runs: list[dict], executed_pairs: set[tuple[str, str]],
              redo_checks: set[str], redo_doctests: set[str]) -> list[dict]:
    """Keep earlier proof except for exactly the workspace commands being retried."""
    return [
        entry for entry in base_runs
        if entry.get("phase") != "workspace"
        or (
            (entry.get("profile"), entry.get("group")) not in executed_pairs
            and not ("check" in entry and entry.get("profile") in redo_checks)
            and not ("doctests" in entry and entry.get("profile") in redo_doctests)
        )
    ]


def include_sources_from(command_json: Path) -> list[str]:
    argv = json.loads(command_json.read_text())["argv"]
    return [argv[i + 1] for i, item in enumerate(argv) if item == "--include-source"]


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base", required=True, type=Path,
                        help="result.json of the interrupted (or previous merged) receipt")
    parser.add_argument("--command-json", type=Path, default=None,
                        help="the base run's command.json, replayed for --include-source")
    parser.add_argument("--freeze", type=Path, default=None,
                        help="optional {files:[{path,bytes,sha256}]} input freeze to verify")
    parser.add_argument("--include-source", action="append", default=[])
    parser.add_argument("--out", required=True, type=Path)
    parser.add_argument("--profile", choices=["no-semantic", "semantic", "all"],
                        default="no-semantic")
    parser.add_argument("--model-cache",
                        default=os.environ.get("FORGEPLAN_MODEL_CACHE",
                                               str(Path.home() / ".forgeplan" / "models")),
                        help="prewarmed model cache; defaults to the env value so a "
                             "HOME-isolated envelope keeps its explicit cache path")
    parser.add_argument("--test-scratch", default=None,
                        help="parent for disposable fixture HOME/TMP; defaults to the base receipt's")
    parser.add_argument("--timeout", type=int, default=3300)
    parser.add_argument("--plan", action="store_true")
    parser.add_argument("--retry-carried", action="store_true")
    args = parser.parse_args(argv)

    root = runner.REPO
    base_path = args.base.expanduser().resolve()
    out_dir = args.out.expanduser().resolve()
    base = json.loads(base_path.read_text())
    if base.get("suite") != "workspace":
        raise runner.Failure("resume requires a workspace acceptance receipt")

    freeze_sha = verify_freeze(root, args.freeze.resolve()) if args.freeze else None

    include_sources = list(args.include_source)
    if args.command_json:
        include_sources += include_sources_from(args.command_json.resolve())
    runner._EXPLICIT_SOURCE_PATHS = {(root / path).absolute() for path in include_sources}
    runner._COMMAND_NUMBER = 0
    runner._ACTIVE_REPORT = None
    runner._ACTIVE_REPORT_PATH = None

    os.environ["FORGEPLAN_MODEL_CACHE"] = str(Path(args.model_cache).expanduser())
    test_parent = runner.test_scratch_parent(args.test_scratch or base.get("test_scratch_parent"))
    checkpoint = runner.checkpoint_environment(test_parent)
    if "checkpoint_environment" in base:
        verify_environment(base["checkpoint_environment"], checkpoint)
    environment = runner.command_environment(os.environ)
    environment.pop("FORGEPLAN_REQUIRE_MODEL_IN_TESTS", None)

    toolchain_now = []
    for command in (["git", "rev-parse", "HEAD"], ["rustc", "-Vv"], ["cargo", "-V"], ["cc", "--version"]):
        observed = runner.run(command, root, 60)
        toolchain_now.append(f"{command[0]}: {observed.stdout.strip()}")
    toolchain_base = [
        f"{entry['command'][0]}: {entry['stdout'].strip()}"
        for entry in base.get("toolchain", [])
    ]
    if toolchain_now != toolchain_base:
        raise runner.Failure(
            f"toolchain differs from the base receipt:\n  now: {toolchain_now}\n  base: {toolchain_base}"
        )

    metadata = runner.cargo_metadata(root)
    manifests = {package["name"]: Path(package["manifest_path"]) for package in metadata["packages"]}
    all_groups, compile_only = runner.workspace_groups(metadata)
    runner._METADATA_SOURCE_PATHS = {
        Path(target["src_path"]).absolute()
        for package in metadata["packages"]
        for target in package["targets"]
        if runner._source_category(os.path.relpath(target["src_path"], root)) is not None
    }
    fingerprints = runner.source_fingerprints()
    if fingerprints != base.get("source_fingerprints_before"):
        raise runner.Failure(
            "source/test/harness fingerprints differ from the base receipt; "
            "recorded results do not apply to this snapshot"
        )
    declared = runner.declared_test_targets(metadata)
    target = runner.target_dir(metadata, base.get("target_directory"), create=not args.plan)

    profiles = ["no-semantic", "semantic"] if args.profile == "all" else [args.profile]
    if "semantic" in profiles and (
        runner.model_cache_inventory(Path(args.model_cache).expanduser())
        != base.get("model_cache_before")
    ):
        raise runner.Failure("model/tokenizer inventory differs from the base receipt")
    base_status = {
        (item.get("profile"), item.get("target")): item.get("status")
        for item in base.get("inventory", [])
        if item.get("phase") == "workspace"
    }
    base_runs = base.get("runs", [])
    last_group = {
        (entry["profile"], entry["group"]): entry for entry in base_runs
        if entry.get("phase") == "workspace" and "group" in entry
    }
    last_check = {
        entry["profile"]: entry["check"] for entry in base_runs
        if entry.get("phase") == "workspace" and "check" in entry
    }
    last_doc = {
        entry["profile"]: entry["doctests"] for entry in base_runs
        if entry.get("phase") == "workspace" and "doctests" in entry
    }
    redo_checks = set()
    redo_doctests = set()

    plan: dict[str, dict[str, list[dict]]] = {}
    for profile in profiles:
        profile_env = profile_env_for(profile, environment)
        if not same_process(last_check.get(profile), fingerprints, profile_env):
            redo_checks.add(profile)
        if doctest_needs_run(last_doc.get(profile), fingerprints, profile_env, args.retry_carried):
            redo_doctests.add(profile)
        available, not_applicable, blocked = runner.runnable_groups(all_groups, declared, profile)
        if blocked:
            raise runner.Failure(f"targets require unavailable profile features in {profile}: {blocked}")
        buckets = {"accept": [], "carry": [], "retry": [], "missing": []}
        for group in available:
            key = group.get("target_key", group["name"])
            entry = last_group.get((profile, group["name"]))
            cls = classify(entry, base_status.get((profile, key)))
            if entry is not None and cls in {"accept", "carry"} and (
                entry.get("source_fingerprints_before") != fingerprints
                or entry.get("source_fingerprints_after") != fingerprints
            ):
                cls = "retry"
            if cls == "carry" and args.retry_carried:
                cls = "retry"
            buckets[cls].append(group)
        plan[profile] = buckets

    if args.plan:
        for profile, buckets in plan.items():
            print(f"== {profile}")
            print(f"  cargo check: {'run' if profile in redo_checks else 'accept'}")
            print(f"  doctests: {'run' if profile in redo_doctests else 'retain'}")
            for name in ("accept", "carry", "retry", "missing"):
                print(f"  {name}: {len(buckets[name])}")
                for group in buckets[name]:
                    print(f"    {group.get('target_key', group['name'])}")
        return 0

    out_dir.mkdir(parents=True, exist_ok=True)
    if any(out_dir.iterdir()):
        raise runner.Failure(f"output directory must be new or empty: {out_dir}")
    runner._COMMAND_LOG_DIR = out_dir / "logs"
    runner._COMMAND_LOG_DIR.mkdir()

    report = dict(base, checkpoint_environment=checkpoint, test_scratch_parent=str(test_parent),
                  inventory=[dict(item) for item in base.get("inventory", [])])
    report["result"] = "RUNNING"
    report["started_at"] = time.time()
    report["base_result"] = str(base_path)
    report["source_fingerprints_before"] = fingerprints
    if freeze_sha:
        report["freeze_sha256"] = freeze_sha
    runner._ACTIVE_REPORT = report
    runner._ACTIVE_REPORT_PATH = out_dir / "result.json"

    executed_pairs = {
        (profile, group["name"])
        for profile, buckets in plan.items()
        for group in buckets["retry"] + buckets["missing"]
    }
    report["runs"] = kept_runs(base_runs, executed_pairs, redo_checks, redo_doctests)
    for item in report["inventory"]:
        if item.get("phase") == "workspace" and (item["profile"], item["target"]) in executed_pairs:
            item["status"] = "NOT_RUN"
    report["profile_fingerprints"] = dict(base.get("profile_fingerprints", {}))
    for profile in profiles:
        report["profile_fingerprints"][profile] = {
            "features": runner.workspace_features_for(profile),
            "semantic_search": profile == "semantic",
            "model_tokenizer_inventory": base.get("model_cache_before"),
            "require_model_in_tests": profile == "semantic",
        }
    build_failures: list[str] = []
    runner.save_report(report, runner._ACTIVE_REPORT_PATH)

    for profile in profiles:
        if profile == "semantic":
            os.environ["FORGEPLAN_REQUIRE_MODEL_IN_TESTS"] = "1"
        else:
            os.environ.pop("FORGEPLAN_REQUIRE_MODEL_IN_TESTS", None)
        buckets = plan[profile]
        executed = buckets["retry"] + buckets["missing"]
        runner.log(
            f"== resume {profile}: accept={len(buckets['accept'])} "
            f"carry={len(buckets['carry'])} execute={len(executed)}"
        )
        if not executed and profile not in redo_checks and profile not in redo_doctests:
            continue

        free = runner.free_bytes(root)
        if free < runner.REQUIRED_MIN_FREE_BYTES:
            raise runner.Failure(
                f"{free} bytes free under {root}; the threshold is not lowered here"
            )

        if profile in redo_checks:
            check = runner.check_workspace(root, target, profile, args.timeout)
            report["runs"].append({"phase": "workspace", "profile": profile, "check": check})
            runner.save_report(report, runner._ACTIVE_REPORT_PATH)
            if not same_process(check, fingerprints, profile_env_for(profile, environment)):
                build_failures.append(f"workspace/{profile}: cargo check failed or inputs changed")
                continue

        for group in executed:
            key = group.get("target_key", group["name"])
            if not any(item.get("profile") == profile and item.get("target") == key
                       for item in report["inventory"]):
                # Mirror main(): a group enters the inventory before execution so
                # an interruption cannot erase its existence.
                report["inventory"].append({
                    "phase": "workspace", "profile": profile, "target": key,
                    "status": "NOT_RUN", "selectors": runner.test_selection_argv(group),
                })
            runner.log(f"== workspace / {profile} — {group['name']}")
            if runner.free_bytes(root) < runner.STOP_BELOW_FREE_BYTES:
                raise runner.Failure(
                    f"{runner.free_bytes(root)} bytes free while building {group['name']}; "
                    "stopping rather than filling the disk"
                )
            try:
                build = runner.build_group(root, target, group, profile, declared, args.timeout)
            except runner.Failure as exc:
                build_failures.append(str(exc))
                runner.log(f"!! {exc}")
                runner.save_report(report, runner._ACTIVE_REPORT_PATH)
                continue
            group_result = {
                "group": group["name"],
                "phase": "workspace",
                "build_evidence": build,
                "profile": profile,
                "build_command": build["command"],
                "build_free_before": build["free_before"],
                "build_free_after": build["free_after"],
                "build_stdout_tail": build["stdout_tail"],
                "build_stderr_tail": build["stderr_tail"],
                "test_binary_count": len(build["executables"]),
                "executables": [],
                "executable_sha256": build["executable_sha256"],
                "source_fingerprints_before": build["source_fingerprints_before"],
                "source_fingerprints_after": build["source_fingerprints_after"],
                "resumed": True,
            }
            report["runs"].append(group_result)
            runner.save_report(report, runner._ACTIVE_REPORT_PATH)
            for executable in build["executables"]:
                result = runner.execute(
                    executable, args.timeout,
                    manifest=manifests[group["package"]], test_parent=test_parent,
                )
                group_result["executables"].append(result)
                runner.log(
                    f"   {Path(executable).name}: exit={result['exit']} "
                    f"passed={result['counts']['passed']} failed={result['counts']['failed']}"
                )
                runner.save_report(report, runner._ACTIVE_REPORT_PATH)
            support_after = {
                path: runner.binary_sha256(path) for path in build["support_binary_sha256"]
            }
            group_result["support_binary_sha256_before"] = build["support_binary_sha256"]
            group_result["support_binary_sha256_after"] = support_after
            group_result["support_binary_changed"] = support_after != build["support_binary_sha256"]

            hard, skipped_only = group_issues(group_result)
            status = "FAIL" if hard or skipped_only else "PASS"
            for item in report["inventory"]:
                if item.get("profile") == profile and item.get("target") == key:
                    item["status"] = status
            runner.save_report(report, runner._ACTIVE_REPORT_PATH)

        if profile in redo_doctests:
            doc = runner.doctests(
                root, target, profile, args.timeout, test_parent=test_parent,
            )
            report["runs"].append({"phase": "workspace", "profile": profile,
                                   "doctests": doc, "resumed": True})
            if not same_process(doc, fingerprints, profile_env_for(profile, environment)):
                build_failures.append(f"workspace/{profile}: doctest proof or inputs changed")
            runner.save_report(report, runner._ACTIVE_REPORT_PATH)

    # Regenerate verdict lines from every credited and new run record.
    failures: list[str] = []
    for entry in report["runs"]:
        if entry.get("group"):
            failures.extend(failure_strings(entry["group"], entry))
    last_check = {
        (entry["phase"], entry["profile"]): entry["check"]
        for entry in report["runs"] if "check" in entry
    }
    for (phase, profile), check in last_check.items():
        if check["exit"] != 0 or check["timed_out"] or check.get("disk_stopped"):
            failures.append(f"{phase}/{profile}: cargo check failed")
    for entry in report["runs"]:
        if "doctests" in entry:
            doc = entry["doctests"]
            phase, profile = entry["phase"], entry["profile"]
            if doc["exit"] != 0 or doc["counts"]["failed"] or doc["timed_out"] or doc.get("disk_stopped"):
                failures.append(f"{phase}/{profile}: doctests exited {doc['exit']}")
            if doc["ran_nothing"]:
                failures.append(f"{phase}/{profile}: doctests ran zero cases — RUN DID NOT HAPPEN")
            if doc["counts"]["ignored"]:
                failures.append(f"{phase}/{profile}: ignored mandatory doctests")
    for profile in profiles:
        available, _, _ = runner.runnable_groups(all_groups, declared, profile)
        expected = {group.get("target_key", group["name"]) for group in available}
        done = {
            item.get("target") for item in report["inventory"]
            if item.get("profile") == profile and item.get("status") in ("PASS", "FAIL")
        }
        missing = sorted(expected - done)
        if missing:
            failures.append(f"{profile}: inventory targets not executed: {missing}")
    failures.extend(build_failures)

    report["source_fingerprints_after"] = runner.source_fingerprints()
    if report["source_fingerprints_after"] != report["source_fingerprints_before"]:
        failures.append("source/test/harness fingerprints changed during the acceptance run")
    model_cache_end = runner.model_cache_inventory(Path(args.model_cache).expanduser())
    if model_cache_end != base.get("model_cache_before"):
        failures.append("model/tokenizer bytes changed during acceptance")
    report["model_cache_after"] = model_cache_end
    report["toolchain_verified_now"] = toolchain_now
    report["free_bytes_at_end"] = runner.free_bytes(root)
    if report["free_bytes_at_end"] < runner.STOP_BELOW_FREE_BYTES:
        failures.append("disk stop threshold reached during acceptance")
    report["executed_binary_count"] = sum(
        len(entry.get("executables", [])) for entry in report["runs"]
    )
    report["counts"] = {
        label: sum(result["counts"][label] for entry in report["runs"]
                   for result in entry.get("executables", []))
        for label in ("passed", "failed", "ignored")
    }
    if not report["executed_binary_count"] or not report["counts"]["passed"]:
        failures.append("RUN DID NOT HAPPEN: zero binaries or zero passed cases")

    report.setdefault("resumed_from", []).append({
        "result": str(base_path),
        "freeze_sha256": freeze_sha,
        "accept": sorted(group.get("target_key", group["name"])
                         for buckets in plan.values() for group in buckets["accept"]),
        "carry": sorted(group.get("target_key", group["name"])
                        for buckets in plan.values() for group in buckets["carry"]),
        "executed": sorted(group.get("target_key", group["name"])
                           for buckets in plan.values()
                           for group in buckets["retry"] + buckets["missing"]),
    })
    report["failures"] = failures
    report["finished_at"] = time.time()
    report["result"] = "FAIL" if failures else "PASS"
    runner.save_report(report, runner._ACTIVE_REPORT_PATH)

    runner.log(f"\nwrote {out_dir / 'result.json'}")
    runner.log(f"  counts: {report['counts']}  binaries: {report['executed_binary_count']}")
    for failure in failures:
        runner.log(f"  FAIL: {failure}")
    return 1 if failures else 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except runner.Failure as failure:
        print(f"PREREQUISITE FAILURE: {failure}", file=sys.stderr)
        sys.exit(2)
