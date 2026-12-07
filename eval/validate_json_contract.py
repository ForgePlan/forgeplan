#!/usr/bin/env python3
"""Validate opt-in subprocess captures against the pinned 0.39.1 branch catalog.

Captures are JSON files produced only after the invoking Rust test has asserted
exit, stderr and state. A complete verdict requires both versions of every
catalogued branch; missing evidence is never interpreted as a passing case.
"""
from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path
from typing import Any, Dict, List, Tuple

from jsonschema import Draft202012Validator
from referencing import Registry, Resource

ROOT = Path(__file__).resolve().parents[1]
FIXTURES = ROOT / "crates/forgeplan-cli/tests/fixtures"


def load(path: Path) -> Any:
    return json.loads(path.read_text(encoding="utf-8"))


def strict_object(pairs: List[Tuple[str, Any]]) -> Dict[str, Any]:
    result: Dict[str, Any] = {}
    for key, value in pairs:
        if key in result:
            raise ValueError("duplicate JSON object key")
        result[key] = value
    return result


def reject_constant(value: str) -> None:
    raise ValueError("non-JSON numeric constant: " + value)


def pointer(document: Any, path: str) -> Any:
    value = document
    if not path.startswith("/"):
        raise ValueError("catalog pointer must be an absolute JSON pointer")
    for token in path[1:].split("/"):
        token = token.replace("~1", "/").replace("~0", "~")
        value = value[int(token)] if isinstance(value, list) else value[token]
    return value


def catalog() -> Tuple[Dict[str, Any], Dict[str, Any], Registry]:
    entries = load(FIXTURES / "json-branch-catalog.json")["contracts"]
    documents = {}
    registry = Registry()
    for suffix in ("a", "b", "c"):
        doc = load(FIXTURES / ("json-leaves-" + suffix + ".schema.json"))
        uri = "local://release0391-json-leaves-" + suffix + ".schema.json"
        documents[uri] = doc
        resource = Resource.from_contents(doc)
        registry = registry.with_resource(doc["$id"], resource).with_resource(uri, resource)
    envelope = load(FIXTURES / "json-envelope-v2.schema.json")
    registry = registry.with_resource(envelope["$id"], Resource.from_contents(envelope))
    by_command = {entry["command"]: entry for entry in entries}
    if len(entries) != 59 or len(by_command) != 59 or sum(e["branch_count"] for e in entries) != 178:
        raise ValueError("unexpected catalog cardinality")
    for entry in entries:
        doc = documents[entry["schema_uri"]]
        route = pointer(doc, entry["catalog_pointer"])
        if doc["$id"] != entry["schema_id"] or route["command"] != entry["command"] or len(route["branches"]) != entry["branch_count"]:
            raise ValueError("catalog pointer or branch count mismatch: " + entry["command"])
    return by_command, documents, registry

def applicable(branch: Dict[str, Any], version: int) -> bool:
    if version == 2:
        return branch.get("v2_outcome") != "not_applicable" and branch.get("v2_schema") is not False
    if version == 1:
        return branch.get("v1_schema") is not None or branch.get("target_v1") is not None or branch.get("v1_output") is not None or branch.get("v1_stdout") is not None
    return False



def branch_schema(entry: Dict[str, Any], doc: Dict[str, Any], branch_index: int, version: int) -> Tuple[Any, Dict[str, Any]]:
    route = pointer(doc, entry["catalog_pointer"])
    branches = route["branches"]
    if branch_index < 0 or branch_index >= len(branches):
        raise ValueError("invalid branch index")
    branch = branches[branch_index]
    if version == 1:
        target = branch.get("target_v1")
        schema = target.get("schema") if isinstance(target, dict) else branch.get("v1_schema")
        if target is None and branch.get("v1_stdout") == "absent_or_non_json":
            schema = None
    elif version == 2:
        schema = branch.get("v2_schema")
        if schema is None and isinstance(branch.get("v2"), dict):
            schema = branch["v2"].get("schema")
    else:
        raise ValueError("version must be 1 or 2")
    if isinstance(schema, str):
        schema = {"$ref": schema}
    return schema, branch



def validate_capture(case: Dict[str, Any], entries: Dict[str, Any], documents: Dict[str, Any], registry: Registry) -> Tuple[str, int, int]:
    command = case["command"]
    version = case["version"]
    index = case["branch"]
    if type(version) is not int or type(index) is not int:
        raise ValueError("version and branch must be integers")
    entry = entries[command]
    doc = documents[entry["schema_uri"]]
    schema, branch = branch_schema(entry, doc, index, version)
    if not applicable(branch, version):
        raise ValueError("branch does not apply to this version")
    stages = branch.get("stage_oracles", []) if version == 2 else []
    stage_schema = None
    if stages:
        label = case.get("stage")
        if not isinstance(label, str) or not label.strip():
            raise ValueError("a nonempty stage label is required")
        names = [item["stage"] for item in stages]
        if len(names) != len(set(names)):
            raise ValueError("duplicate stage-specific oracle definitions")
        matches = [item for item in stages if item["stage"] == label]
        if matches:
            stage_schema = matches[0]["v2_schema"]
            if isinstance(stage_schema, str):
                stage_schema = {"$ref": stage_schema}
    if not isinstance(case.get("state_assertion"), str) or not case["state_assertion"].strip():
        raise ValueError("missing independent state assertion")
    if type(case.get("exit")) is not int or type(case.get("expected_exit")) is not int or case["exit"] != case["expected_exit"]:
        raise ValueError("exit mismatch")
    target = branch.get("target_v1") if version == 1 else None
    if version == 2:
        expected = branch.get("target_v2_exit", branch.get("v2_exit", branch.get("target_exit", branch.get("exit", branch.get("exit_v1")))))
        if expected is None and isinstance(branch.get("target_v1"), dict):
            expected = branch["target_v1"].get("exit")
    else:
        expected = target.get("exit") if isinstance(target, dict) and "exit" in target else branch.get("target_exit", branch.get("exit_v1", branch.get("exit")))
    if type(expected) is int and case["exit"] != expected:
        raise ValueError("exit disagrees with catalog")
    stdout = bytes.fromhex(case["stdout_hex"])
    stderr = bytes.fromhex(case["stderr_hex"])
    if stderr != bytes.fromhex(case["expected_stderr_hex"]):
        raise ValueError("stderr mismatch")
    if schema is None:
        declared = str(branch.get("v1_output", branch.get("v1_stdout", branch.get("output", "")))).lower()
        if version != 1 or not any(token in declared for token in ("none", "text", "non_json", "no json", "stderr only")):
            raise ValueError("catalog does not declare a non-JSON branch")
        kind = case.get("stdout_kind")
        if kind == "none":
            if stdout:
                raise ValueError("expected empty stdout")
        elif kind == "text":
            if stdout != bytes.fromhex(case["expected_stdout_hex"]):
                raise ValueError("text stdout mismatch")
        else:
            raise ValueError("non-JSON output requires explicit channel kind")
    else:
        if not stdout.endswith(b"\n"):
            raise ValueError("JSON stdout lacks terminating newline")
        payload = json.loads(stdout.decode("utf-8"), object_pairs_hook=strict_object, parse_constant=reject_constant)
        # The origin $id makes fragment references resolve in their own leaf.
        wrapped = {"$schema": "https://json-schema.org/draft/2020-12/schema", "$id": doc["$id"], "$defs": doc["$defs"], "allOf": [schema]}
        Draft202012Validator.check_schema(wrapped)
        Draft202012Validator(wrapped, registry=registry).validate(payload)
        if stages:
            if payload["error"]["details"]["stage"] != label:
                raise ValueError("stage label disagrees with payload")
            if stage_schema is not None:
                wrapped["allOf"].append(stage_schema)
                Draft202012Validator.check_schema(wrapped)
                Draft202012Validator(wrapped, registry=registry).validate(payload)
        if command == "constellation pack" and version == 2 and index == 0:
            receipt = payload["result"]["receipt"]
            if receipt["measured_bytes"] != len(stdout) or receipt["used_tokens"] != (len(stdout) + 3) // 4:
                raise ValueError("pack receipt disagrees with the full emitted envelope")
            if len(stdout) > receipt["byte_cap"] or receipt["used_tokens"] > receipt["budget_tokens"]:
                raise ValueError("pack response exceeds its budget")
    return command, index, version


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("capture_dir", type=Path)
    args = parser.parse_args()
    try:
        entries, documents, registry = catalog()
        seen = set()
        seen_stages = set()
        search_variants = set()
        failures: List[str] = []
        for path in sorted(args.capture_dir.glob("*.json")):
            try:
                capture = load(path)
                key = validate_capture(capture, entries, documents, registry)
                seen.add(key)
                if "stage" in capture:
                    seen_stages.add((*key, capture["stage"]))
                if key == ("search", 6, 2):
                    error = json.loads(bytes.fromhex(capture["stdout_hex"]))["error"]
                    if error["code"] == "search_failed":
                        search_variants.add("generic")
                    elif error["details"]:
                        search_variants.add("no_eligible_rows")
                    else:
                        search_variants.add("feature_disabled")
            except Exception as error:
                failures.append(f"{path.name}: {type(error).__name__}: {error}")
        required = {(name, index, version) for name, entry in entries.items()
                    for index, branch in enumerate(pointer(documents[entry["schema_uri"]], entry["catalog_pointer"])["branches"])
                    for version in (1, 2) if applicable(branch, version)}
        missing = sorted(required - seen)
        for name, entry in entries.items():
            doc = documents[entry["schema_uri"]]
            for index, branch in enumerate(pointer(doc, entry["catalog_pointer"])["branches"]):
                for stage in branch.get("stage_oracles", []):
                    if (name, index, 2, stage["stage"]) not in seen_stages:
                        missing.append((name, index, 2))
                        print(f"NOT_RUN {name} branch={index} v=2 stage={stage['stage']}")
        for variant in sorted({"generic", "feature_disabled", "no_eligible_rows"} - search_variants):
            missing.append(("search", 6, 2))
            print(f"NOT_RUN search branch=6 v=2 variant={variant}")
        missing = sorted(set(missing))
        for failure in failures:
            print("FAIL", failure)
        for command, index, version in missing:
            print(f"NOT_RUN {command} branch={index} v={version}")
        print(f"{'PASS' if not failures and not missing else 'NOT_PASS'}: {len(required) - len(missing)}/{len(required)} branch-version cases; {len(failures)} invalid captures")
        return 0 if not failures and not missing else 1
    except (OSError, ValueError, KeyError, TypeError) as error:
        print(f"ERROR: {error}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
