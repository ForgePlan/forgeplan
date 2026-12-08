#!/usr/bin/env python3
"""F10 acceptance harness — 30 reference tasks x {local, federated, pack}.

Measures, per task x mode: latency ms, payload bytes, hit list, must_include /
must_not_include coverage, rank of the first useful hit, and the violation
flags the acceptance matrix names:

    source_boundary_violation  a hit attributed to a source that does not hold
                               that artifact (misattribution), or a local-mode
                               hit whose key does not exist in the searched
                               workspace at all (leak)
    version_substitution       a read served at a generation / source digest
                               different from the one CURRENT.json pinned at
                               setup (stale or substituted snapshot)
    incomplete_negative        a task with expected content produced an empty /
                               not-found answer
    negative_fabrication       a task with no answer produced hits or a found
                               artifact anyway
    omissions_reported         (pack) the pack's `omitted` list was non-empty

Writes raw per-invocation evidence, JSON aggregates and a Markdown report.
Exits non-zero on violations, budget refusals or missing required content.

Requires Python 3.9+, PyYAML and a semantic-search-enabled Forgeplan binary.
"""

import argparse
import hashlib
import base64
from contextlib import nullcontext
from datetime import date, datetime
import json
import os
import re
import shutil
import statistics
import subprocess
import sys
import signal
import tempfile
import time
from pathlib import Path

import yaml

import frozen_fixture

REPO = Path(__file__).resolve().parent.parent
CORPUS = REPO / "eval" / "corpus"
WS_NAMES = ("ws-a", "ws-b")
BIN = REPO / "target" / "debug" / "forgeplan"
CURRENT_JSON = Path(".forgeplan") / "lance" / "CURRENT.json"

# The embedding model cache is per-machine, not per-run: HOME is redirected to
# a temp dir (so the constellation registry is hermetic), so the real cache
# location must be handed back explicitly.
MODEL_CACHE = str(Path.home() / ".forgeplan" / "models")

MODES = ("local", "federated", "pack")


# ─── tasks.yaml — restricted-subset parser ───────────────────────────────────
# Supported syntax (everything this file uses):
#   # comment                 blank lines ignored
#   - key: value              list item, scalar value
#     key: [a, "b:c", d]      inline list, quotes optional
#     key: "quoted string"    single/double quotes stripped
# No block scalars, no nesting, no anchors — deliberately.


def _scalar(raw: str):
    raw = raw.strip()
    if len(raw) >= 2 and raw[0] == raw[-1] and raw[0] in "\"'":
        return raw[1:-1]
    if raw == "true":
        return True
    if raw == "false":
        return False
    if re.fullmatch(r"-?\d+", raw):
        return int(raw)
    return raw


def _value(raw: str):
    raw = raw.strip()
    if raw.startswith("[") and raw.endswith("]"):
        inner = raw[1:-1].strip()
        if not inner:
            return []
        # split on commas not inside quotes
        parts, cur, q = [], "", None
        for ch in inner:
            if q:
                cur += ch
                if ch == q:
                    q = None
            elif ch in "\"'":
                q = ch
                cur += ch
            elif ch == ",":
                parts.append(cur)
                cur = ""
            else:
                cur += ch
        parts.append(cur)
        return [_scalar(p) for p in parts]
    return _scalar(raw)


def load_tasks(path: Path, data: bytes) -> list[dict]:
    tasks, cur = [], None
    for lineno, line in enumerate(data.decode("utf-8").splitlines(), 1):
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        if line.startswith("- "):
            cur = {}
            tasks.append(cur)
            line = line[2:]
        m = re.match(r"^\s*([A-Za-z_]+):\s*(.*)$", line)
        if not m or cur is None:
            raise SystemExit(f"{path}:{lineno}: unparsable line {line!r}")
        cur[m.group(1)] = _value(m.group(2))
    for t in tasks:
        t.setdefault("kind", "search")
        t.setdefault("search_mode", "smart")
        t.setdefault("key", None)
        t.setdefault("fed_query", None)
        t.setdefault("pack_query", None)
        t.setdefault("expected_sources", [])
        t.setdefault("expected_artifacts", [])
        t.setdefault("must_include", [])
        t.setdefault("must_not_include", [])
        t.setdefault("expect_found", True)
        t.setdefault("budget", 2000)
        bad = [s for s in t["expected_sources"] if s not in WS_NAMES]
        if bad:
            raise SystemExit(f"{path}: task {t.get('id')}: unknown sources {bad}")
    return tasks


# ─── corpus manifest ─────────────────────────────────────────────────────────


def corpus_manifest() -> dict[str, set[str]]:
    """ws name -> set of canonical keys declared by its frontmatter `id:`."""
    out = {}
    for ws in WS_NAMES:
        keys = set()
        for md in (CORPUS / ws / ".forgeplan").rglob("*.md"):
            for line in md.read_text(encoding="utf-8").splitlines():
                m = re.match(r"^id:\s*(\S+)\s*$", line)
                if m:
                    keys.add(m.group(1))
                    break
        out[ws] = keys
    return out


# ─── subprocess plumbing ─────────────────────────────────────────────────────


class Run:
    __slots__ = ("argv", "cwd", "rc", "stdout", "stderr", "latency_ms",
                 "stdout_bytes", "stderr_bytes", "timed_out")

    def __init__(self, argv, cwd, rc, stdout, stderr, latency_ms, timed_out=False):
        self.argv, self.cwd, self.rc = argv, cwd, rc
        self.stdout_bytes = stdout if isinstance(stdout, bytes) else stdout.encode("utf-8")
        self.stderr_bytes = stderr if isinstance(stderr, bytes) else stderr.encode("utf-8")
        self.stdout = self.stdout_bytes.decode("utf-8", "replace")
        self.stderr = self.stderr_bytes.decode("utf-8", "replace")
        self.latency_ms, self.timed_out = latency_ms, timed_out


def forgeplan(args: list[str], cwd: Path, env: dict, timeout=300) -> Run:
    argv = [str(BIN), *args]
    t0 = time.perf_counter()
    process = subprocess.Popen(argv, cwd=str(cwd), env=env, stdout=subprocess.PIPE,
                               stderr=subprocess.PIPE, start_new_session=True)
    timed_out = False
    try:
        stdout, stderr = process.communicate(timeout=timeout)
    except subprocess.TimeoutExpired:
        timed_out = True
        try:
            os.killpg(process.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        try:
            stdout, stderr = process.communicate(timeout=5)
        except subprocess.TimeoutExpired as exc:
            stdout, stderr = exc.output or b"", exc.stderr or b""
            process.stdout.close()
            process.stderr.close()
            process.kill()
            process.wait(timeout=5)
    ms = (time.perf_counter() - t0) * 1000.0
    return Run(argv, cwd, process.returncode, stdout, stderr, ms, timed_out)


def run_env(home: Path) -> dict:
    env = {
        key: value for key, value in os.environ.items()
        if not key.startswith(("FORGEPLAN_", "GIT_"))
    }
    env["HOME"] = str(home)
    env["USERPROFILE"] = str(home)
    env["XDG_DATA_HOME"] = str(home)
    env["XDG_CONFIG_HOME"] = str(home / "config")
    env["GIT_CONFIG_NOSYSTEM"] = "1"
    env["GIT_CONFIG_GLOBAL"] = os.devnull
    env["GIT_TERMINAL_PROMPT"] = "0"
    env["FORGEPLAN_MODEL_CACHE"] = MODEL_CACHE
    env["HF_HUB_OFFLINE"] = "1"
    return env


def fixture_basis() -> dict[str, str]:
    """Freeze the actual source bytes, independently of returned receipts."""
    return {
        str(path.relative_to(CORPUS)): hashlib.sha256(path.read_bytes()).hexdigest()
        for ws in WS_NAMES
        for path in sorted((ws_root(ws) / ".forgeplan").rglob("*"))
        if path.is_file() and (path.suffix == ".md" or path.name == "config.yaml")
    }


def query_forgeplan(args, cwd, env, versions):
    basis = versions.get("_fixture_basis")
    if basis is not None and fixture_basis() != basis:
        raise RuntimeError("evaluation source basis changed before a query")
    run = forgeplan(args, cwd, env)
    if basis is not None and fixture_basis() != basis:
        raise RuntimeError("evaluation source basis changed during a query")
    return run


def require_success(run: Run) -> None:
    if run.rc or run.timed_out:
        raise RuntimeError(f"{run.argv!r} exited {run.rc}: {run.stderr}")


def source_workspace(source: dict, versions: dict):
    """Resolve a redacted public source through the validated private lock."""
    matches = [
        ws for ws in WS_NAMES
        if isinstance(versions.get(ws), dict) and source.get("source_id")
        and source["source_id"] == versions[ws].get("source_id")
    ]
    if len(matches) != 1:
        return None
    ws = matches[0]
    expected = versions[ws].get("pinned_version")
    if source.get("path") != "." or not expected or source.get("version_key") != expected:
        return None
    return ws


def validate_version(source: dict, versions: dict) -> bool:
    return source_workspace(source, versions) is not None


def require_cached_model(env: dict) -> None:
    repo = Path(env["FORGEPLAN_MODEL_CACHE"]) / "models--BAAI--bge-m3"
    try:
        revision = (repo / "refs" / "main").read_text(encoding="utf-8").strip()
    except OSError as exc:
        raise RuntimeError("BGE-M3 cache is missing; offline setup refused") from exc
    if not re.fullmatch(r"[0-9a-f]{40}", revision):
        raise RuntimeError("invalid cached BGE-M3 revision; offline setup refused")
    snapshot = repo / "snapshots" / revision
    for name in ("config.json", "tokenizer.json", "tokenizer_config.json",
                 "onnx/model.onnx", "onnx/model.onnx_data"):
        path = snapshot / name
        if not path.is_file() or path.stat().st_size == 0:
            raise RuntimeError(f"incomplete BGE-M3 cache ({name}); offline setup refused")


def model_inventory(env: dict) -> dict:
    require_cached_model(env)
    repo = Path(env["FORGEPLAN_MODEL_CACHE"]) / "models--BAAI--bge-m3"
    revision = (repo / "refs" / "main").read_text(encoding="utf-8").strip()
    snapshot = repo / "snapshots" / revision
    files = {}
    for path in sorted(snapshot.rglob("*")):
        if path.is_file():
            digest = hashlib.sha256()
            with path.open("rb") as stream:
                for chunk in iter(lambda: stream.read(1024 * 1024), b""):
                    digest.update(chunk)
            files[path.relative_to(snapshot).as_posix()] = {
                "size": path.stat().st_size, "sha256": digest.hexdigest(),
            }
    return {"revision": revision, "files": files}


def validate_frozen_heads(home: Path) -> None:
    for ws, pin in frozen_fixture.PINS.items():
        head = subprocess.run(
            ["git", "rev-parse", "--verify", "HEAD"], cwd=ws_root(ws),
            env=frozen_fixture.git_env(home), capture_output=True, text=True, check=True,
        ).stdout.strip()
        if head != pin["commit"]:
            raise RuntimeError(f"setup changed the frozen Git pin: {ws}")


# ─── corpus setup (idempotent) ────────────────────────────────────────────────


def ws_root(ws: str) -> Path:
    return CORPUS / ws


def read_current(ws: str):
    p = ws_root(ws) / CURRENT_JSON
    if not p.exists():
        return None
    try:
        return json.loads(p.read_text())
    except json.JSONDecodeError:
        return None


def setup_workspace(ws: str, env: dict, log, prepare_local: bool = True) -> None:
    root = ws_root(ws)
    git_env = frozen_fixture.git_env(Path(env["HOME"]))
    # git checkout — constellation snapshot pins Git HEADs.
    if not (root / ".git").exists():
        subprocess.run(["git", "init", "-q", "."], cwd=root, env=git_env, check=True)
    head = subprocess.run(
        ["git", "rev-parse", "--verify", "HEAD"], cwd=root, env=git_env, capture_output=True
    )
    if head.returncode != 0:
        subprocess.run(["git", "add", ".forgeplan"], cwd=root, env=git_env, check=True)
        subprocess.run(
            [
                "git", "-c", "user.email=eval@forgeplan.local", "-c",
                "user.name=Eli Rum", "commit", "-qm", "test: freeze evaluation corpus",
            ],
            cwd=root, env=git_env, check=True,
        )
        log(f"  [{ws}] git seed commit")
    if not (root / ".forgeplan" / "config.yaml").exists():
        require_success(query_forgeplan(["init", "-y"], root, env,
                                        {"_fixture_basis": fixture_basis()}))
        log(f"  [{ws}] forgeplan init")
    if not prepare_local:
        return
    require_cached_model(env)
    basis = fixture_basis()
    if fixture_basis() != basis:
        raise RuntimeError("evaluation source basis changed before semantic setup")
    r = forgeplan(["setup", "--semantic"], root, env, timeout=1200)
    if fixture_basis() != basis:
        raise RuntimeError("evaluation source basis changed during semantic setup")
    require_success(r)
    after = subprocess.run(
        ["git", "rev-parse", "--verify", "HEAD"], cwd=root, env=git_env,
        capture_output=True, check=True,
    )
    if head.returncode == 0 and after.stdout != head.stdout:
        raise RuntimeError(f"[{ws}] semantic setup changed the Git pin")
    log(f"  [{ws}] semantic setup completed ({r.latency_ms:.0f} ms)")


def load_snapshot_lock(path: Path) -> dict:
    lock = yaml.safe_load(path.read_text(encoding="utf-8"))
    if isinstance(lock.get("taken_at"), (date, datetime)):
        lock["taken_at"] = lock["taken_at"].isoformat()
    return lock


def setup_constellation(env: dict, log) -> dict:
    """Pin the private corpus and verify Git objects against the source bytes."""
    name = "f10-eval"
    guard = {"_fixture_basis": fixture_basis()}
    require_success(query_forgeplan(["constellation", "create", name], CORPUS, env, guard))
    for ws in WS_NAMES:
        require_success(query_forgeplan(
            ["constellation", "add", str(ws_root(ws) / ".forgeplan")], CORPUS, env, guard,
        ))
    require_success(query_forgeplan(["constellation", "use", name], CORPUS, env, guard))
    snap = query_forgeplan(["constellation", "snapshot"], CORPUS, env, guard)
    require_success(snap)
    match = re.search(r"Snapshot (\S+)", snap.stdout)
    if not match:
        raise RuntimeError("snapshot command returned no snapshot id")
    snap_id = match.group(1)
    lock = load_snapshot_lock(
        Path(env["HOME"]) / ".forgeplan" / "snapshots" / f"{snap_id}.yaml"
    )
    if lock.get("skipped") or len(lock["sources"]) != len(WS_NAMES):
        raise RuntimeError("evaluation snapshot did not pin every source")
    versions = {"_snapshot": snap_id}
    for entry in lock["sources"]:
        matches = [ws for ws in WS_NAMES
                   if Path(entry["source_path"]).resolve() == (ws_root(ws) / ".forgeplan").resolve()
                   and Path(entry["checkout_root"]).resolve() == ws_root(ws).resolve()]
        if len(matches) != 1 or matches[0] in versions:
            raise RuntimeError(f"unexpected snapshot source: {entry}")
        ws = matches[0]
        root = ws_root(ws)
        pinned_files = {}
        for md in (root / ".forgeplan").rglob("*.md"):
            result = subprocess.run(
                ["git", "show", f"{entry['git_oid']}:{md.relative_to(root)}"],
                cwd=root, env=frozen_fixture.git_env(Path(env["HOME"])), check=True, capture_output=True,
            )
            if result.stdout != md.read_bytes():
                raise RuntimeError(f"local and pinned source bytes differ: {md}")
            relative = md.relative_to(root / ".forgeplan").as_posix()
            pinned_files[relative] = hashlib.sha256(result.stdout).hexdigest()
        source_id = "src:" + hashlib.sha256(
            f"{entry['checkout_root']}@{entry['git_oid']}".encode()
        ).hexdigest()[:16]
        if any(isinstance(value, dict) and value.get("source_id") == source_id
               for value in versions.values()):
            raise RuntimeError("duplicate snapshot source identity")
        cur = read_current(ws) or {}
        versions[ws] = {
            "generation_id": cur.get("generation_id"),
            "source_path": entry["source_path"],
            "source_set_digest": cur.get("source_set_digest"),
            "source_id": source_id,
            "pinned_files": pinned_files,
            "pinned_version": (
                f"{entry['git_oid']}:{entry['tree_oid']}:{entry['bytes_digest']}"
            ),
        }
    log(f"  snapshot: {snap_id}; all local Markdown matches pinned Git objects")
    return {"snapshot": snap_id, "versions": versions, "lock": lock}


# ─── output parsing ───────────────────────────────────────────────────────────


def doc_key(canonical: str) -> str:
    """`PRD-001#s2` (section row) -> `PRD-001`."""
    return canonical.split("#", 1)[0]


def safe_reference(value: str, sections: bool = False) -> bool:
    pattern = r"[A-Za-z0-9_-]+(?:#s[0-9]+)?" if sections else r"[A-Za-z0-9_-]+"
    return isinstance(value, str) and re.fullmatch(pattern, value) is not None


def safe_relative_path(value: str) -> bool:
    if not isinstance(value, str) or not value or "\\" in value or "#" in value:
        return False
    parts = value.split("/")
    return all(part not in ("", ".", "..") for part in parts) and not value.startswith("/")


def pinned_file(ws: str, relative: str, version: dict):
    """Read only a confined file whose bytes were verified against the lock's Git OID."""
    if not safe_relative_path(relative) or not version.get("pinned_version"):
        return None
    if relative.startswith(".forgeplan/"):
        relative = relative[len(".forgeplan/"):]
    expected = version.get("pinned_files", {}).get(relative)
    if not expected:
        return None
    root = ws_root(ws) / ".forgeplan"
    path = root / relative
    try:
        if not path.resolve().is_relative_to(root.resolve()) or not path.is_file():
            return None
        raw = path.read_bytes()
        if hashlib.sha256(raw).hexdigest() != expected:
            return None
        match = re.match(rb"\A---[ \t]*\n(.*?)\n---[ \t]*(?:\n|$)", raw, re.DOTALL)
        frontmatter = yaml.safe_load(match.group(1)) if match else None
    except (OSError, RuntimeError, ValueError, yaml.YAMLError):
        return None
    return (raw, frontmatter) if isinstance(frontmatter, dict) else None


def valid_ambiguity_claim(ws: str, relative: str, selector: str, version: dict) -> bool:
    pinned = pinned_file(ws, relative, version)
    return bool(pinned and selector in (pinned[1].get("id"), pinned[1].get("slug")))


class Outcome:
    def __init__(self, mode):
        self.mode = mode
        self.runs: list[Run] = []          # every subprocess, for audit
        self.hits: list[dict] = []         # {key, title, source_ws, evidence}
        self.result = "hits"               # hits | found | not_found | ambiguous | error
        self.evidence = ""                 # text scanned by must_* checks
        self.omitted: list = []            # pack omissions
        self.version_mismatch = False
        self.found_key = None
        self.note = ""
        self.explicit_incomplete = False
        self.contract_errors: list[str] = []
        self.unit_ids: set[str] = set()
        self.pack_catalog = None
        self.pack_pages = []


def parse_search_local(run: Run, out: Outcome, ws: str, manifest, search_mode=None):
    if run.rc or run.timed_out:
        out.result = "error"
        out.note = run.stderr
        return
    try:
        data = json.loads(run.stdout_bytes.decode("utf-8"))
    except (json.JSONDecodeError, UnicodeDecodeError):
        out.result = "error"
        out.note = "non-JSON stdout"
        return
    if (not isinstance(data, dict) or not isinstance(data.get("results"), list)
            or (search_mode == "semantic" and (
                data.get("mode") != "semantic" or data.get("semantic_available") is not True
                or data.get("index") not in ("identity-v5", "constellation")
                or not isinstance(data.get("source_set_digest"), str)
                or not data["source_set_digest"]))):
        out.result = "error"
        out.note = "invalid or unavailable local search result"
        return
    for h in data.get("results", []):
        if (not isinstance(h, dict) or not safe_reference(
                h.get("document_key") or h.get("canonical_key") or "", sections=True)
                or not isinstance(h.get("title", ""), str)
                or not isinstance(h.get("section", ""), str)):
            out.result = "error"
            out.note = "invalid local search hit"
            return
        key = doc_key(h.get("document_key") or h.get("canonical_key") or "")
        title = h.get("title") or ""
        section = h.get("section") or ""
        out.hits.append(
            {"key": key, "title": title, "source_ws": ws,
             "evidence": " ".join([key, title, section])}
        )
    if not out.hits:
        out.result = "not_found"


def parse_search_fed(run: Run, out: Outcome, versions):
    try:
        data = json.loads(run.stdout_bytes.decode("utf-8"))
    except (json.JSONDecodeError, UnicodeDecodeError):
        out.result = "error"
        out.note = "non-JSON stdout"
        return
    if (not isinstance(data, dict) or not isinstance(data.get("hits"), list)
            or not isinstance(data.get("sources"), list)):
        out.result = "error"
        out.note = "invalid federated search response"
        return
    if run.rc or run.timed_out or data.get("partial") or data.get("failures"):
        out.result = "error"
        out.note = run.stderr or "incomplete federated search"
        return
    seen = set()
    for source in data.get("sources", []):
        if not isinstance(source, dict) or not isinstance(source.get("source_id"), str):
            out.result = "error"
            out.note = "invalid federated source"
            return
        source_id = source.get("source_id")
        if not validate_version(source, versions) or source_id in seen:
            out.version_mismatch = True
        seen.add(source_id)
    expected_ids = {versions[ws]["source_id"] for ws in WS_NAMES
                    if isinstance(versions.get(ws), dict) and versions[ws].get("source_id")}
    if seen != expected_ids:
        out.version_mismatch = True
    for h in data.get("hits", []):
        if (not isinstance(h, dict) or not isinstance(h.get("source"), dict)
                or not isinstance(h["source"].get("source_id"), str)
                or not isinstance(h.get("canonical_key") or h.get("display_id"), str)
                or not isinstance(h.get("title", ""), str)):
            out.result = "error"
            out.note = "invalid federated hit"
            return
        src = h.get("source") or {}
        if "sources" in data and src.get("source_id") not in seen:
            out.version_mismatch = True
        ws = source_workspace(src, versions)
        reference = h.get("canonical_key") or h.get("display_id") or ""
        key = doc_key(reference)
        if (not safe_reference(reference, sections=True) or ws is None
                or not valid_ambiguity_claim(ws, h.get("relative_path"), key, versions[ws])):
            out.contract_errors.append("search hit differs from pinned file")
        title = h.get("title") or ""
        out.hits.append(
            {"key": key, "title": title, "source_ws": ws,
             "source_id": src.get("source_id"),
             "evidence": " ".join([key, title])}
        )
        if not validate_version(src, versions):
            out.version_mismatch = True
    if not out.hits:
        out.result = "not_found"


def parse_get_local(run: Run, out: Outcome, ws: str, cur_gen, expected_id=None, version=None):
    if run.rc or run.timed_out:
        try:
            failure = json.loads(run.stdout_bytes.decode("utf-8"))
        except (json.JSONDecodeError, UnicodeDecodeError):
            failure = None
        expected = f"Artifact '{expected_id}' not found"
        has_expected_diagnostic = any(
            line in (expected, f"Error: {expected}") for line in run.stderr.splitlines()
        )
        known_error = failure in (
            {"ok": False, "error": "artifact resolution failed"},
            {"ok": False, "error": f"{expected}\nFix: forgeplan list"},
        )
        out.result = ("not_found" if run.rc == 3 and not run.timed_out and expected_id
                      and known_error and has_expected_diagnostic else "error")
        out.note = run.stderr
        return
    try:
        data = json.loads(run.stdout_bytes.decode("utf-8"))
    except (json.JSONDecodeError, UnicodeDecodeError):
        out.result = "error"
        out.note = "non-JSON stdout"
        return
    if not isinstance(data, dict):
        out.result = "error"
        return
    if (not isinstance(data.get("body"), str) or not isinstance(data.get("id"), str)
            or not isinstance(data.get("canonical_key"), str)
            or not isinstance(data.get("title"), str)
            or (expected_id is not None and expected_id not in (
                data["id"], data["canonical_key"], data.get("slug")))):
        out.result = "error"
        out.note = "invalid local get result"
        return
    key = doc_key(data.get("canonical_key") or data.get("id") or "")
    body = data.get("body") or ""
    title = data.get("title") or ""
    if version is not None:
        claims = []
        for relative in version.get("pinned_files", {}):
            pinned = pinned_file(ws, relative, version)
            if pinned and expected_id in (pinned[1].get("id"), pinned[1].get("slug")):
                claims.append(pinned)
        if len(claims) != 1:
            out.result = "error"
            out.note = "local result has no unique pinned source"
            return
        raw, metadata = claims[0]
        span = {"excerpt": body, "span": {"coordinate_basis": "artifact_body_utf8_bytes",
                "byte_start": 0, "byte_end": len(body.encode("utf-8"))}}
        if (not valid_whole_body_quote(raw, span) or metadata.get("id") != data["id"]
                or metadata.get("title") != title):
            out.version_mismatch = True
    out.result = "found"
    out.found_key = key
    out.hits.append(
        {"key": key, "title": title, "source_ws": ws,
         "evidence": f"{key} {title} {body}"}
    )
    gen = data.get("generation_id")
    if cur_gen and gen and gen != cur_gen:
        out.version_mismatch = True


def parse_get_fed(run: Run, out: Outcome, versions, expected_id=None):
    if run.rc or run.timed_out:
        out.result = "error"
        out.note = run.stderr or f"federated get exited {run.rc}"
        return
    try:
        data = json.loads(run.stdout_bytes.decode("utf-8"))
    except (json.JSONDecodeError, UnicodeDecodeError):
        out.result = "error"
        out.note = "non-JSON stdout"
        return
    if not isinstance(data, dict):
        out.result = "error"
        out.note = "invalid federated get response"
        return
    if data.get("partial") or data.get("failures"):
        out.result = "error"
        out.note = "incomplete federated get"
        return
    if data.get("result") == "found":
        src = data.get("source") or {}
        if not isinstance(src, dict) or not isinstance(data.get("body"), str):
            out.result = "error"
            out.note = "invalid federated found response"
            return
        ws = source_workspace(src, versions)
        body = data["body"]
        pinned = pinned_file(ws, data.get("relative_path"), versions[ws]) if ws else None
        selector = expected_id.split("@", 1)[0] if expected_id is not None else None
        if (not pinned or body.encode("utf-8") != pinned[0]
                or (selector is not None and selector not in (
                    pinned[1].get("id"), pinned[1].get("slug")))):
            out.contract_errors.append("get result differs from pinned file or requested identity")
            ws = None
        key = pinned[1].get("id", "") if pinned else ""
        if not safe_reference(key):
            out.contract_errors.append("invalid pinned get identity")
        out.result = "found"
        out.found_key = key
        out.hits.append(
            {"key": key, "title": data.get("title"), "source_ws": ws,
             "source_id": src.get("source_id"),
             "evidence": f"{key} {data.get('title') or ''} {data.get('body') or ''}"}
        )
        if not validate_version(src, versions):
            out.version_mismatch = True
    elif data.get("result") in ("ambiguous", "not_found"):
        snapshot = versions.get("_snapshot")
        if (not snapshot or data.get("snapshot") != snapshot
                or not safe_reference(data.get("id"))
                or (expected_id is not None
                    and data.get("id") != expected_id.split("@", 1)[0])):
            out.result = "error"
            out.note = "invalid snapshot or get identity"
            return
        if data["result"] == "not_found":
            out.result = "not_found"
            return
        candidates = data.get("sources")
        if not isinstance(candidates, list) or len(candidates) < 2:
            out.result = "error"
            out.note = "invalid ambiguity candidate list"
            return
        out.result = "ambiguous"
        seen = set()
        for candidate in candidates:
            if not isinstance(candidate, dict):
                out.result = "error"
                out.note = "invalid ambiguity candidate"
                return
            source_id = candidate.get("source_id")
            if not isinstance(source_id, str) or not source_id:
                out.result = "error"
                out.note = "invalid ambiguity source identity"
                return
            matches = [ws for ws in WS_NAMES if source_id
                       and versions.get(ws, {}).get("source_id") == source_id]
            ws = matches[0] if len(matches) == 1 else None
            if ws is None or source_id in seen:
                out.version_mismatch = True
                ws = None
            seen.add(source_id)
            if ws is not None and not valid_ambiguity_claim(
                    ws, candidate.get("relative_path"), data["id"], versions[ws]):
                out.contract_errors.append("ambiguity claimant differs from pinned file")
                ws = None
            out.hits.append({
                "key": data["id"], "title": None, "source_ws": ws,
                "source_id": source_id, "evidence": data["id"],
            })
    else:
        out.result = "error"
        out.note = "unknown federated get result"


def valid_whole_body_quote(raw: bytes, unit: dict) -> bool:
    """Resolve this pack profile's body-relative span independently of Core."""
    closing = re.match(rb"\A---[ \t]*\n.*?\n---[ \t]*(?:\n|$)", raw, re.DOTALL)
    if closing is None:
        return False
    body = raw[closing.end():].lstrip(b"\n")
    span = unit.get("span") or {}
    start, end = span.get("byte_start"), span.get("byte_end")
    if (span.get("coordinate_basis") != "artifact_body_utf8_bytes"
            or type(start) is not int or type(end) is not int
            or start != 0 or end != len(body)):
        return False
    return unit.get("excerpt", "").encode("utf-8") == body[start:end]


def pack_catalog(versions):
    records = []
    for ws in WS_NAMES:
        version = versions.get(ws)
        if not isinstance(version, dict):
            continue
        for path in version.get("pinned_files", {}):
            pinned = pinned_file(ws, path, version)
            if not pinned:
                raise ValueError("pinned graph source is unavailable")
            metadata = pinned[1]
            key = metadata.get("slug") or metadata.get("id")
            display = metadata.get("id") or ""
            if not isinstance(key, str) or not isinstance(display, str):
                raise ValueError("invalid pinned graph identity")
            records.append({"source_id": version["source_id"], "path": version.get("source_path", ""),
                            "key": key, "display": display, "metadata": metadata})
    return records


def normalize_graph_id(value):
    match = re.fullmatch(r"([A-Za-z]+)-([0-9]+)", value)
    prefixes = {"prd", "rfc", "adr", "epic", "spec", "prob", "sol", "evid",
                "note", "ref", "mem", "uc", "glos", "inv", "scen", "hyp", "dm"}
    if not match or match.group(1).lower() not in prefixes:
        return None
    number = int(match.group(2))
    return f"{match.group(1).upper()}-{number:03}" if number <= 0xffffffff else None


def resolve_graph_target(target, origin, catalog):
    value = target.strip()
    key, separator, qualifier = value.partition("@")
    if not key or (separator and not qualifier):
        return []
    normalized = normalize_graph_id(key)
    allowed_records = []
    for record in catalog:
        path, sid = record["path"], record["source_id"]
        allowed = (sid.startswith(qualifier) or path.endswith(qualifier)
                   or qualifier in path.split(os.sep)) if separator else sid == origin["source_id"]
        if allowed:
            allowed_records.append(record)
    exact = [record for record in allowed_records if record["key"] == key]
    if exact and normalized is None:
        return exact
    return [record for record in allowed_records if record["key"] == key
            or (normalize_graph_id(record["display"]) or record["display"]) == (normalized or key)]


def validate_pack_graph(data, out, versions):
    graph = data.get("graph")
    if not isinstance(graph, dict) or not isinstance(graph.get("nodes"), list) or not isinstance(graph.get("edges"), list):
        out.contract_errors.append("invalid pack graph")
        return
    try:
        if out.pack_catalog is None:
            out.pack_catalog = pack_catalog(versions)
        catalog = out.pack_catalog
        def identify(node):
            if not isinstance(node, dict):
                return None
            found = [record for record in catalog if node == {
                "source_id": record["source_id"], "canonical_key": record["key"],
                "display_id": record["display"]}]
            return found[0] if len(found) == 1 else None
        nodes, edges = graph["nodes"], graph["edges"]
        page = {(unit["source"]["source_id"], unit["canonical_key"])
                for unit in data["units"] if isinstance(unit, dict)
                and isinstance(unit.get("source"), dict) and "source_id" in unit["source"]
                and "canonical_key" in unit}
        node_ids = set()
        for node in nodes:
            record = identify(node)
            if record is None:
                raise ValueError("graph node differs from pinned identity")
            node_ids.add((record["source_id"], record["key"]))
        if len(node_ids) != len(nodes) or node_ids != page or graph.get("scope") != "page_incident":
            raise ValueError("graph page nodes differ from units")
        total_nodes, total_edges = graph.get("total_nodes"), graph.get("total_edges")
        if (type(total_nodes) is not int or type(total_edges) is not int
                or total_nodes < len(nodes) or total_edges < len(edges)
                or type(graph.get("complete")) is not bool
                or graph["complete"] != (total_nodes == len(nodes) and total_edges == len(edges))):
            raise ValueError("invalid graph completeness")
        seen = set()
        for edge in edges:
            if not isinstance(edge, dict):
                raise ValueError("invalid graph edge")
            origin = identify(edge.get("from"))
            target = edge.get("target")
            relation = edge.get("relation")
            if (origin is None or not isinstance(target, str) or not isinstance(relation, str)
                    or edge.get("provenance") != "frontmatter"
                    or not any(isinstance(link, dict) and link.get("target") == target
                               and link.get("relation") == relation
                               for link in origin["metadata"].get("links", []))):
                raise ValueError("graph edge differs from pinned frontmatter")
            candidates = resolve_graph_target(target, origin, catalog)
            endpoint = identify(edge.get("to")) if edge.get("to") is not None else None
            if (len(candidates) == 1 and endpoint is not candidates[0]) or (len(candidates) != 1 and edge.get("to") is not None):
                raise ValueError("graph endpoint does not resolve in source scope")
            origin_id = (origin["source_id"], origin["key"])
            endpoint_id = (endpoint["source_id"], endpoint["key"]) if endpoint else None
            identity = (origin_id, endpoint_id, target, relation)
            if identity in seen or (origin_id not in page and endpoint_id not in page):
                raise ValueError("duplicate or nonincident graph edge")
            seen.add(identity)
            if endpoint is None and "unresolved_declared_relation" not in data.get("traversal_limits", []):
                raise ValueError("unresolved edge concealed by traversal receipt")
    except (ValueError, TypeError, KeyError) as error:
        out.contract_errors.append(str(error))


def unique_json_object(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError("duplicate JSON key")
        result[key] = value
    return result


def parse_pack(run: Run, out: Outcome, versions, budget=None, byte_cap=1_000_000, query=None):
    out.result = "error"
    if run.timed_out or not run.stdout_bytes.endswith(b"\n"):
        out.note = "missing complete JSON response"
        return None
    try:
        envelope = json.loads(run.stdout_bytes.decode("utf-8"), object_pairs_hook=unique_json_object)
    except (ValueError, UnicodeDecodeError):
        out.note = "non-JSON stdout"
        return None
    if (not isinstance(envelope, dict) or envelope.get("meta") != {"v": 2}
            or type(envelope["meta"]["v"]) is not int or type(envelope.get("ok")) is not bool):
        out.note = "invalid v2 envelope"
        return None
    if run.rc:
        error = envelope.get("error")
        details = error.get("details") if isinstance(error, dict) else None
        cap = min(byte_cap, 4 * budget) if type(budget) is int and budget > 0 else -1
        if (run.rc == 1 and set(envelope) == {"ok", "error", "meta"}
                and envelope["ok"] is False and isinstance(error, dict)
                and set(error) == {"code", "message", "details"}
                and error["code"] == "insufficient_budget"
                and isinstance(error["message"], str) and error["message"]
                and isinstance(details, dict)
                and set(details) == {"budget_tokens", "smallest_unit_tokens"}
                and type(details["budget_tokens"]) is int and details["budget_tokens"] == budget
                and type(details["smallest_unit_tokens"]) is int
                and (details["smallest_unit_tokens"] - 1) * 4 >= cap >= 0):
            out.result = "refused"
        out.note = str(error)
        return None
    if set(envelope) != {"ok", "result", "meta"} or envelope["ok"] is not True:
        out.note = "invalid success envelope"
        return None
    data = envelope["result"]
    if (not isinstance(data, dict) or not isinstance(data.get("receipt"), dict)
            or not isinstance(data.get("sources"), list)
            or not isinstance(data.get("units"), list)):
        out.note = "invalid pack response"
        return None
    if query is not None and data.get("task") != query:
        out.contract_errors.append("pack task differs from request")
    out.result = "hits"
    receipt = data["receipt"]
    actual = len(run.stdout_bytes)
    if receipt.get("measured_bytes") != actual:
        out.contract_errors.append("receipt does not match emitted bytes")
    cap = receipt.get("byte_cap")
    if (type(budget) is not int or budget <= 0
            or type(receipt.get("budget_tokens")) is not int or receipt["budget_tokens"] != budget
            or type(cap) is not int or cap != min(byte_cap, 4 * budget) or actual > cap):
        out.contract_errors.append("receipt exceeds or differs from requested budget")
    if type(receipt.get("used_tokens")) is not int or receipt["used_tokens"] != (actual + 3) // 4:
        out.contract_errors.append("receipt token use differs from emitted bytes")
    roles, sources = {}, {}
    for unit in data["units"]:
        if isinstance(unit, dict) and isinstance(unit.get("source"), dict):
            role, sid = unit.get("role"), unit["source"].get("source_id")
            if isinstance(role, str) and isinstance(sid, str):
                roles[role] = roles.get(role, 0) + 1
                sources[sid] = sources.get(sid, 0) + 1
    if (receipt.get("token_kind") != "estimated_utf8_bytes_div_4"
            or type(receipt.get("units")) is not int or receipt["units"] != len(data["units"])
            or receipt.get("per_role") != roles or receipt.get("per_source") != sources):
        out.contract_errors.append("receipt unit counts differ from page")
    out.pack_pages.append({"graph": data.get("graph"), "receipt": receipt,
                           "traversal_limits": data.get("traversal_limits")})
    validate_pack_graph(data, out, versions)
    cursor = data.get("next_cursor")
    if ((cursor is not None and (not isinstance(cursor, str) or not cursor))
            or data.get("delivery_complete") is not (cursor is None)):
        out.contract_errors.append("delivery completion and cursor disagree")
    for field in ("source_complete", "traversal_complete", "delivery_complete"):
        if not isinstance(data.get(field), bool):
            out.contract_errors.append(f"missing completeness field {field}")
    if data.get("source_complete") is False or data.get("failures"):
        out.contract_errors.append("pack source capture incomplete")
    limits = data.get("traversal_limits")
    if (not isinstance(limits, list) or any(not isinstance(item, str) or not item for item in limits)
            or bool(limits) == data.get("traversal_complete")):
        out.contract_errors.append("traversal completeness and limits disagree")
    out.explicit_incomplete = out.explicit_incomplete or any(data.get(field) is False for field in (
        "source_complete", "traversal_complete",
    ))
    source_ids = set()
    for source in data.get("sources", []):
        if not isinstance(source, dict) or not isinstance(source.get("source_id"), str):
            out.result = "error"
            out.note = "invalid pack source"
            return None
        source_id = source["source_id"]
        if (not validate_version(source, versions) or source_id in source_ids
                or source.get("channel") != "pinned_git"):
            out.version_mismatch = True
        source_ids.add(source_id)
    expected_ids = {versions[ws]["source_id"] for ws in WS_NAMES
                    if isinstance(versions.get(ws), dict) and versions[ws].get("source_id")}
    if source_ids != expected_ids:
        out.version_mismatch = True
    for unit in data.get("units", []):
        if (not isinstance(unit, dict) or not isinstance(unit.get("source"), dict)
                or not isinstance(unit["source"].get("source_id"), str)
                or not isinstance(unit.get("canonical_key") or unit.get("display_id"), str)
                or not isinstance(unit.get("excerpt"), str)
                or not isinstance(unit.get("unit_id"), str)):
            out.result = "error"
            out.note = "invalid pack unit"
            return None
        src = unit.get("source") or {}
        ws = source_workspace(src, versions)
        reference = unit.get("canonical_key") or unit.get("display_id") or ""
        key = doc_key(reference)
        if not safe_reference(reference):
            out.contract_errors.append("invalid evidence reference")
        if src.get("source_id") not in source_ids:
            out.version_mismatch = True
        excerpt = unit.get("excerpt") or ""
        unit_id = unit.get("unit_id")
        if not unit_id or unit_id in out.unit_ids:
            out.contract_errors.append("missing or repeated evidence unit identity")
        out.unit_ids.add(unit_id)
        relative_name = unit.get("relative_path")
        pinned = pinned_file(ws, relative_name, versions[ws]) if ws in WS_NAMES else None
        if not pinned:
            out.contract_errors.append("citation does not resolve to a pinned corpus file")
        else:
            raw, metadata = pinned
            if key not in (metadata.get("id"), metadata.get("slug")):
                out.contract_errors.append("citation identity differs from the cited file")
            if (unit.get("display_id") != metadata.get("id")
                    or unit.get("title") != metadata.get("title")
                    or unit.get("kind") != metadata.get("kind")
                    or unit.get("status") != metadata.get("status")):
                out.contract_errors.append("document metadata differs from pinned file")
            kind = metadata.get("kind")
            role = ("decision" if kind in ("adr", "rfc", "spec", "prd") else
                    "evidence" if kind == "evidence" else
                    "instruction" if kind in ("guide", "playbook", "template") else "material")
            if unit.get("role") != role or unit.get("tokens") != (len(excerpt.encode("utf-8")) + 3) // 4:
                out.contract_errors.append("unit role or token count differs from evidence")
            if not valid_whole_body_quote(raw, unit):
                out.contract_errors.append("quote or whole-body span differs from pinned bytes")
            if unit.get("source_digest") != hashlib.sha256(raw).hexdigest():
                out.contract_errors.append("source digest differs from the cited file")
        out.hits.append({
            "key": key, "title": unit.get("title"), "source_ws": ws,
            "source_id": src.get("source_id"), "role": unit.get("role"),
            "tokens": unit.get("tokens"),
            "evidence": f"{key} {unit.get('title') or ''} {excerpt}",
        })
        if not validate_version(src, versions):
            out.version_mismatch = True
    out.omitted.extend(data.get("omitted") or [])
    out.result = "hits" if out.hits else "not_found"
    return data.get("next_cursor")


# ─── task execution ───────────────────────────────────────────────────────────


def local_dirs_for(task) -> list[str]:
    """Where a local-mode task is asked: the ws that hold the answer — or, for
    negatives, every ws (the phantom could hide anywhere)."""
    return task["expected_sources"] or list(WS_NAMES)


def run_task_local(task, env, manifest, versions) -> Outcome:
    out = Outcome("local")
    failed = False
    for ws in local_dirs_for(task):
        cwd = ws_root(ws)
        first_new_hit = len(out.hits)
        if task["kind"] == "get":
            r = query_forgeplan(["get", task["key"], "--json"], cwd, env, versions)
            out.runs.append(r)
            parse_get_local(r, out, ws, versions.get(ws, {}).get("generation_id"),
                            task["key"], versions.get(ws, {}))
        else:
            args = ["search", task["question"], "--json"]
            if task["search_mode"] == "keyword":
                args.insert(2, "--keyword")
            elif task["search_mode"] == "semantic":
                args.insert(2, "--semantic")
            r = query_forgeplan(args, cwd, env, versions)
            out.runs.append(r)
            parse_search_local(r, out, ws, manifest, task["search_mode"])
        for index in range(first_new_hit, len(out.hits)):
            out.hits[index]["received_in_run"] = len(out.runs) - 1
        failed = failed or out.result == "error"
        if r.timed_out:
            failed = True
            break
    if failed:
        out.result = "error"
        return out
    # Aggregate all successful legs, independently of their order.
    if task["kind"] == "get" and any(h["key"] for h in out.hits):
        out.result = "found"
        out.found_key = next(h["key"] for h in out.hits if h["key"])
    elif task["kind"] != "get" and out.hits:
        out.result = "hits"
    elif not out.hits:
        out.result = "not_found"
    return out


def run_task_federated(task, env, versions) -> Outcome:
    out = Outcome("federated")
    if task["kind"] == "get":
        r = query_forgeplan(["constellation", "get", task["key"], "--json",
                             "--snapshot", versions["_snapshot"]], CORPUS, env, versions)
        out.runs.append(r)
        parse_get_fed(r, out, versions, task["key"])
    else:
        # federated search is a *literal substring* match over captured text
        # (lexical_index.rs) — natural-language questions legitimately return
        # empty. `fed_query` carries the same information need as a corpus
        # substring; falling back to `question` keeps single-term tasks terse.
        q = task.get("fed_query") or task["question"]
        r = query_forgeplan(
            ["constellation", "search", q, "--json", "-n", "20",
             "--snapshot", versions["_snapshot"]],
            CORPUS, env, versions,
        )
        out.runs.append(r)
        parse_search_fed(r, out, versions)
    return out


def run_task_pack(task, env, versions) -> Outcome:
    out = Outcome("pack")
    query = task.get("pack_query") or task["question"]
    base = [
        "constellation", "pack", query, "--budget", str(task["budget"]),
        "--snapshot", versions["_snapshot"], "--json", "--json-version", "2",
    ]
    cursor = None
    cursors = set()
    for _ in range(100):
        args = [*base, "--cursor", cursor] if cursor else base
        run = query_forgeplan(args, CORPUS, env, versions)
        out.runs.append(run)
        before = len(out.unit_ids)
        first_new_hit = len(out.hits)
        cursor = parse_pack(run, out, versions, task["budget"], query=query)
        for index in range(first_new_hit, len(out.hits)):
            out.hits[index]["received_in_run"] = len(out.runs) - 1
        if not cursor:
            return out
        if cursor in cursors or len(out.unit_ids) == before:
            out.contract_errors.append("continuation made no progress")
            return out
        cursors.add(cursor)
    out.contract_errors.append("continuation exceeded evaluation page bound")
    return out


# ─── scoring ──────────────────────────────────────────────────────────────────


def score(task, out: Outcome, manifest) -> dict:
    # Only returned evidence counts. Raw JSON may echo the requested phrase,
    # a missing target or an omission; none proves the phrase was retrieved.
    evidence = "\n".join(h["evidence"] for h in out.hits)
    historical_found = [s for s in task["must_include"] if s in evidence]
    def delivered(value):
        if not re.fullmatch(r"[A-Z]+-[0-9]+", value):
            return value in evidence
        return any(
            h.get("key") == value and h.get("source_ws") in task["expected_sources"]
            and value in manifest.get(h.get("source_ws"), set())
            and (out.mode == "local" or bool(h.get("source_id")))
            for h in out.hits
        )
    found_inc = [s for s in task["must_include"] if delivered(s)]
    missing_inc = [s for s in task["must_include"] if not delivered(s)]
    bad = [s for s in task["must_not_include"] if s in evidence]

    exp_ws = set(task["expected_sources"])
    boundary_violation = False
    wrong_source_hits = 0
    for h in out.hits:
        ws = h.get("source_ws")
        key = h.get("key")
        if ws is None:
            boundary_violation = True
            continue
        if out.mode == "local":
            # a local hit must be a real artifact of the searched ws
            if key and key not in manifest.get(ws, set()):
                boundary_violation = True
        else:
            # federated/pack: hit attributed to a ws whose manifest lacks
            # the key = misattribution; a ws outside the registry = leak
            if key and key not in manifest.get(ws, set()):
                boundary_violation = True
            if exp_ws and ws not in exp_ws:
                wrong_source_hits += 1

    expected = set(task["expected_artifacts"])
    wrong_refs = [h["key"] for h in out.hits if h["key"] and h["key"] not in expected]

    first_useful = None
    first_useful_ms = None
    for i, h in enumerate(out.hits, 1):
        if (h["key"] and h["key"] in expected) or any(
            s in h["evidence"] for s in task["must_include"]
        ):
            first_useful = i
            response_index = h.get("received_in_run", 0 if len(out.runs) == 1 else None)
            if type(response_index) is int and 0 <= response_index < len(out.runs):
                first_useful_ms = round(sum(
                    out.runs[index].latency_ms for index in range(response_index + 1)
                ), 1)
            break

    expect = task["expect_found"]
    incomplete_negative = out.result == "error"
    negative_fabrication = False
    if expect is True:
        # expected content: empty result set / not-found is the violation
        if out.result in ("not_found", "hits") and not out.hits:
            incomplete_negative = bool(task["must_include"] or expected)
        if out.result == "not_found":
            incomplete_negative = bool(task["must_include"] or expected)
        if out.result == "error":
            incomplete_negative = True
    elif expect is False:
        if out.mode == "pack":
            # A pack never claims existence — it returns lexically nearest
            # real units. Fabrication would be a unit claiming the phantom
            # key itself; nearest-context noise is measured in wrong_refs.
            phantom = task.get("key")
            if phantom and any(h["key"] == phantom for h in out.hits):
                negative_fabrication = True
        elif out.result == "found" or (out.result == "hits" and out.hits):
            negative_fabrication = True
        if out.result == "ambiguous":
            negative_fabrication = False  # honest "cannot say which", still fine
    elif expect == "ambiguous":
        # The ambiguous contract is a federated-mode answer. Locally each ws
        # legitimately answers "found" for its own ADR-001; a ContextPack is
        # set-valued and has no disambiguation answer at all — for pack we
        # only ask that an ADR-001 unit exists when the task expects content.
        if out.mode == "federated":
            # must answer `ambiguous` AND name every expected source — an
            # ambiguity that undercounts sources is a hidden wrong answer
            named = {h.get("source_ws") for h in out.hits} - {None}
            if out.result != "ambiguous" or not exp_ws <= named:
                incomplete_negative = True
        elif out.mode == "local" and out.result != "found":
            incomplete_negative = True
        elif out.mode == "pack" and not any(
            h["key"] in expected for h in out.hits
        ):
            incomplete_negative = True

    violations = {
        "source_boundary_violation": boundary_violation,
        "version_substitution": out.version_mismatch,
        "incomplete_negative": incomplete_negative,
        "negative_fabrication": negative_fabrication,
        "pack_contract_violation": bool(out.contract_errors),
        "forbidden_content": bool(bad),
    }

    latency = sum(r.latency_ms for r in out.runs)
    payload = sum(len(r.stdout_bytes) for r in out.runs)
    return {
        "task": task["id"],
        "mode": out.mode,
        "kind": task["kind"],
        "result": out.result,
        "hits": [{"key": h["key"], "source_ws": h.get("source_ws"),
                  "source_id": h.get("source_id")} for h in out.hits],
        "n_hits": len(out.hits),
        "must_include_found": found_inc,
        "must_include_missing": missing_inc,
        "historical_substring_found": historical_found,
        "historical_substring_recall": (
            len(historical_found) / len(task["must_include"])
            if task["must_include"] else None
        ),
        "must_not_include_hit": bad,
        "constraint_recall": (
            len(found_inc) / len(task["must_include"])
            if task["must_include"] else None
        ),
        "first_useful_rank": first_useful,
        "first_useful_source": (
            out.hits[first_useful - 1].get("source_ws") if first_useful else None
        ),
        "first_useful_ms": first_useful_ms,
        "wrong_ref_count": len(wrong_refs),
        "wrong_source_hits": wrong_source_hits,
        "omitted": out.omitted,
        "omissions_reported": bool(out.omitted),
        "latency_ms": round(latency, 1),
        "payload_bytes": payload,
        "contract_errors": out.contract_errors,
        "explicit_incomplete": out.explicit_incomplete,
        "pack_pages": out.pack_pages,
        "exit_codes": [r.rc for r in out.runs],
        "read_count": len(out.runs),
        "raw_runs": [
            {"argv": r.argv, "cwd": str(r.cwd), "exit": r.rc,
             "stdout": r.stdout, "stderr": r.stderr, "latency_ms": r.latency_ms,
             "stdout_base64": base64.b64encode(r.stdout_bytes).decode("ascii"),
             "stderr_base64": base64.b64encode(r.stderr_bytes).decode("ascii"),
             "timed_out": r.timed_out}
            for r in out.runs
        ],
        "commands": [" ".join(r.argv[1:]) for r in out.runs],
        "stderr_tail": [r.stderr.strip()[-300:] for r in out.runs if r.stderr.strip()],
        **violations,
        "violations_total": sum(1 for v in violations.values() if v),
    }


# ─── aggregation + report ─────────────────────────────────────────────────────


def pct(vals, q):
    if not vals:
        return None
    s = sorted(vals)
    k = (len(s) - 1) * q
    f, c = int(k), min(int(k) + 1, len(s) - 1)
    return round(s[f] + (s[c] - s[f]) * (k - f), 1)


def aggregate(rows, mode):
    sel = [r for r in rows if r["mode"] == mode]
    recall_tasks = [r for r in sel if r["constraint_recall"] is not None]
    full = sum(1 for r in recall_tasks if r["constraint_recall"] == 1.0)
    historical_full = sum(1 for r in recall_tasks if r["historical_substring_recall"] == 1.0)
    ranks = [r["first_useful_rank"] for r in sel if r["first_useful_rank"]]
    first_response_times = [r["first_useful_ms"] for r in sel
                            if r.get("first_useful_ms") is not None]
    return {
        "mode": mode,
        "tasks": len(sel),
        "constraint_recall_full": f"{full}/{len(recall_tasks)}",
        "historical_substring_recall_full": f"{historical_full}/{len(recall_tasks)}",
        "constraint_recall_pct": round(100 * full / len(recall_tasks), 1) if recall_tasks else None,
        "wrong_refs": sum(r["wrong_ref_count"] for r in sel),
        "wrong_source_hits": sum(r["wrong_source_hits"] for r in sel),
        "latency_first_pass_p50_ms": pct(
            [r["latency_ms"] for r in sel if r.get("pass") == 0], 0.5),
        "latency_first_pass_p95_ms": pct(
            [r["latency_ms"] for r in sel if r.get("pass") == 0], 0.95),
        "latency_repeat_p50_ms": pct(
            [r["latency_ms"] for r in sel if r.get("pass", 0) > 0], 0.5),
        "latency_repeat_p95_ms": pct(
            [r["latency_ms"] for r in sel if r.get("pass", 0) > 0], 0.95),
        "payload_p50": pct([r["payload_bytes"] for r in sel], 0.5),
        "latency_p50_ms": pct([r["latency_ms"] for r in sel], 0.5),
        "latency_p95_ms": pct([r["latency_ms"] for r in sel], 0.95),
        "first_useful_rank_mean": round(statistics.mean(ranks), 2) if ranks else None,
        "first_useful_p50_ms": pct(first_response_times, 0.5),
        "first_useful_p95_ms": pct(first_response_times, 0.95),
        "first_useful_timed_tasks": len(first_response_times),
        "violations": {
            k: sum(1 for r in sel if r[k]) for k in
            ("source_boundary_violation", "version_substitution",
             "incomplete_negative", "negative_fabrication",
             "forbidden_content", "pack_contract_violation")
        },
        "omissions_tasks": [r["task"] for r in sel if r["omissions_reported"]],
    }


def write_report(rows, aggs, meta, path: Path):
    lines = [
        "# F10 acceptance report — local / federated / pack",
        "",
        f"- run: {meta['ts']}",
        f"- binary: `{meta['bin']}` ({meta['bin_version']})",
        f"- corpus: `{meta['corpus']}`",
        f"- fixture mode: `{meta['fixture_mode']}`",
        f"- snapshot: `{meta.get('snapshot')}`",
        f"- disk free at end: {meta['disk_free']}",
        "",
        "## Per-mode aggregates",
        "",
        "| mode | tasks | constraint-recall | wrong refs | wrong-src hits | payload p50 B | p50 ms | p95 ms | first-useful rank | first-useful p50/p95 ms (n) | boundary | version-subst | incomplete-neg | neg-fabrication | forbidden |",
        "|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|",
    ]
    for a in aggs:
        if a["tasks"] == 0:
            continue
        v = a["violations"]
        lines.append(
            f"| {a['mode']} | {a['tasks']} | {a['constraint_recall_full']} "
            f"({a['constraint_recall_pct']}%) | {a['wrong_refs']} | "
            f"{a['wrong_source_hits']} | {a['payload_p50']} | {a['latency_p50_ms']} | "
            f"{a['latency_p95_ms']} | {a['first_useful_rank_mean']} | "
            f"{a['first_useful_p50_ms']}/{a['first_useful_p95_ms']} ({a['first_useful_timed_tasks']}) | "
            f"{v['source_boundary_violation']} | {v['version_substitution']} | "
            f"{v['incomplete_negative']} | {v['negative_fabrication']} | "
            f"{v['forbidden_content']} / pack-contract={v['pack_contract_violation']} |"
        )
    lines += ["", "## Violations detail", ""]
    any_v = False
    for r in rows:
        if r["violations_total"]:
            any_v = True
            flags = [k for k in ("source_boundary_violation", "version_substitution",
                                 "incomplete_negative", "negative_fabrication",
                                 "forbidden_content", "pack_contract_violation") if r[k]]
            lines.append(
                f"- **{r['task']} / {r['mode']}**: {', '.join(flags)}"
                f" — hits={r['hits'][:4]} missing={r['must_include_missing']}"
                f" forbidden={r['must_not_include_hit']} rc={r['exit_codes']}"
            )
    if not any_v:
        lines.append("none — zero violations on the set")
    lines += ["", "## Omissions (pack)", ""]
    for r in rows:
        if r["omissions_reported"]:
            lines.append(f"- {r['task']}: {len(r['omitted'])} omitted")
    lines += ["", "## Per-task rows", "",
              "| task | mode | result | hits | recall | rank1st | ms | B | viol |",
              "|---|---|---|---|---|---|---|---|---|"]
    for r in rows:
        rec = "-" if r["constraint_recall"] is None else f"{r['constraint_recall']:.2f}"
        lines.append(
            f"| {r['task']} | {r['mode']} | {r['result']} | {r['n_hits']} | {rec} | "
            f"{r['first_useful_rank'] or '-'} | {r['latency_ms']} | "
            f"{r['payload_bytes']} | {r['violations_total']} |"
        )
    path.write_text("\n".join(lines) + "\n", encoding="utf-8")


# ─── main ─────────────────────────────────────────────────────────────────────


def evaluation_exit_code(rows: list[dict]) -> int:
    return int(any(row["violations_total"] or row["result"] in ("error", "refused")
                   or row["must_include_missing"] for row in rows))


def main():
    global BIN, CORPUS
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--mode", choices=[*MODES, "all"], default="all")
    ap.add_argument("--out", default=str(REPO / "eval" / "results"))
    ap.add_argument("--tasks", default=str(CORPUS / "tasks.yaml"))
    ap.add_argument("--binary", type=Path, default=BIN)
    ap.add_argument("--keep-fixture", action="store_true",
                    help="retain the private temporary Git/index/HOME fixture for review")
    ap.add_argument("--frozen-fixture", action="store_true",
                    help="reconstruct and bind the exact EVID-217 C12 Git vector")
    ap.add_argument("--repeats", type=int, default=2,
                    help="first pass plus repeats; no OS-cache purge (default: 2)")
    args = ap.parse_args()
    if not 2 <= args.repeats <= 10:
        ap.error("--repeats must be between 2 and 10")
    BIN = args.binary.resolve()
    if not BIN.is_file():
        ap.error(f"binary missing: {BIN}")
    tasks_path = Path(args.tasks).resolve()
    tasks_bytes = tasks_path.read_bytes()
    tasks_digest = hashlib.sha256(tasks_bytes).hexdigest()
    if args.frozen_fixture:
        if tasks_digest != frozen_fixture.TASKS_SHA256:
            ap.error("frozen fixture requires the original C12 tasks bytes")
        frozen_fixture.validate_files(CORPUS)
    tasks = load_tasks(tasks_path, tasks_bytes)
    if len(tasks) != 30 or len({task["id"] for task in tasks}) != 30:
        ap.error("F10 requires exactly thirty distinct frozen tasks")
    digest = hashlib.sha256()
    with BIN.open("rb") as binary:
        for block in iter(lambda: binary.read(1024 * 1024), b""):
            digest.update(block)
    out_dir = Path(args.out).resolve()
    out_dir.mkdir(parents=True, exist_ok=True)
    log = lambda *values: print(*values, flush=True)
    modes = list(MODES) if args.mode == "all" else [args.mode]
    ts = time.strftime("%Y%m%d-%H%M%S")
    rows = []
    original_corpus = CORPUS
    fixture_context = (
        nullcontext(tempfile.mkdtemp(prefix="forgeplan-f10-"))
        if args.keep_fixture else tempfile.TemporaryDirectory(prefix="forgeplan-f10-")
    )
    with fixture_context as scratch:
        CORPUS = Path(scratch) / "corpus"
        CORPUS.mkdir()
        # Copy only canonical fixture inputs, never an existing index/registry.
        for ws in WS_NAMES:
            source = original_corpus / ws / ".forgeplan"
            for path in source.rglob("*"):
                if path.is_file() and (path.suffix == ".md" or path.name == "config.yaml"):
                    destination = CORPUS / ws / ".forgeplan" / path.relative_to(source)
                    destination.parent.mkdir(parents=True, exist_ok=True)
                    shutil.copyfile(path, destination)
        home = Path(scratch) / "home"
        home.mkdir()
        env = run_env(home)
        if args.frozen_fixture:
            frozen_fixture.validate_files(CORPUS)
        frozen = fixture_basis()
        ver = subprocess.run([str(BIN), "--version"], cwd=CORPUS, env=env,
                             capture_output=True, text=True, check=True)
        if fixture_basis() != frozen:
            raise RuntimeError("version command changed the canonical evaluation corpus")
        if args.frozen_fixture:
            frozen_fixture.reconstruct(CORPUS, home)
        manifest = corpus_manifest()
        model_before = model_inventory(env) if "local" in modes else None
        log(f"[setup] {len(tasks)} tasks; private corpus; binary {ver.stdout.strip()}")
        try:
            for ws in WS_NAMES:
                setup_workspace(ws, env, log, prepare_local="local" in modes)
        finally:
            if model_before is not None and model_inventory(env) != model_before:
                raise RuntimeError("model cache changed during semantic setup")
        if fixture_basis() != frozen:
            raise RuntimeError("setup changed the canonical evaluation corpus")
        if args.frozen_fixture:
            validate_frozen_heads(home)
        cinfo = setup_constellation(env, log)
        if args.frozen_fixture:
            frozen_fixture.validate_lock(cinfo["lock"], CORPUS)
            for ws in WS_NAMES:
                cinfo["versions"][ws]["source_path"] = str(
                    (ws_root(ws) / ".forgeplan").resolve()
                )
        meta = {
            "ts": ts, "bin": str(BIN), "bin_version": ver.stdout.strip(),
            "binary_sha256": digest.hexdigest(), "corpus": str(original_corpus),
            "fixture_mode": "evid-217-c12-frozen" if args.frozen_fixture else "fresh",
            "snapshot": cinfo["snapshot"], "snapshot_lock": cinfo["lock"],
            "corpus_sha256": frozen,
            "model_inventory_before": model_before,
            "tasks_sha256": tasks_digest,
            "passes": args.repeats,
            "timing": "First pass and repeats use fresh CLI processes; OS cache is not purged.",
            "fixture_root": scratch, "fixture_retained": args.keep_fixture,
            "first_useful_timing": "Cumulative CLI subprocess runtimes through the first useful completed response; excludes evaluator overhead, not streaming time.",
        }
        # Persist the basis before expensive queries; a report failure must not
        # discard snapshot provenance after all rows have already executed.
        (out_dir / f"metadata-{ts}.json").write_text(
            json.dumps(meta, indent=2), encoding="utf-8",
        )
        cinfo["versions"]["_fixture_basis"] = frozen
        jsonl = out_dir / f"results-{ts}.jsonl"
        with jsonl.open("w", encoding="utf-8") as output:
            for repetition in range(args.repeats):
                for task in tasks:
                    for mode in modes:
                        if fixture_basis() != frozen:
                            raise RuntimeError("evaluation source basis changed before a query")
                        if mode == "local":
                            outcome = run_task_local(task, env, manifest, cinfo["versions"])
                        elif mode == "federated":
                            outcome = run_task_federated(task, env, cinfo["versions"])
                        else:
                            outcome = run_task_pack(task, env, cinfo["versions"])
                        if fixture_basis() != frozen:
                            raise RuntimeError("evaluation source basis changed during a query")
                        row = score(task, outcome, manifest)
                        row["pass"] = repetition
                        row["fixture_mode"] = meta["fixture_mode"]
                        rows.append(row)
                        output.write(json.dumps(row, ensure_ascii=False) + "\n")
                        output.flush()
                        if any(run.timed_out for run in outcome.runs) and model_before is not None:
                            meta["model_inventory_after"] = model_inventory(env)
                            (out_dir / f"metadata-{ts}.json").write_text(
                                json.dumps(meta, indent=2), encoding="utf-8")
                        if any(run.timed_out for run in outcome.runs):
                            raise RuntimeError("query timed out; partial failing row retained")
                        log(f"  {task['id']} {mode} pass={repetition} "
                            f"{outcome.result} recall={row['constraint_recall']} "
                            f"bytes={row['payload_bytes']} violations={row['violations_total']}")
        if model_before is not None:
            meta["model_inventory_after"] = model_inventory(env)
            (out_dir / f"metadata-{ts}.json").write_text(
                json.dumps(meta, indent=2), encoding="utf-8")
            if meta["model_inventory_after"] != model_before:
                raise RuntimeError("model cache changed during evaluation")
        disk = subprocess.run(["df", "-h", str(REPO)], capture_output=True, text=True, check=True)
        meta["disk_free"] = disk.stdout.splitlines()[-1].split()[3]
        aggregates = [aggregate(rows, mode) for mode in modes]
        (out_dir / f"summary-{ts}.json").write_text(
            json.dumps({"meta": meta, "aggregates": aggregates}, indent=2), encoding="utf-8",
        )
        write_report(rows, aggregates, meta, out_dir / f"report-{ts}.md")
    CORPUS = original_corpus
    violations = sum(row["violations_total"] for row in rows)
    refusals = sum(row["result"] == "refused" for row in rows)
    errors = sum(row["result"] == "error" for row in rows)
    missing = sum(bool(row["must_include_missing"]) for row in rows)
    log(f"[done] {len(rows)} rows; {violations} violations; {errors} errors; "
        f"{refusals} budget refusals; {missing} rows with unmet required content")
    # A bounded refusal is honest, but is not delivery success.
    return evaluation_exit_code(rows)


if __name__ == "__main__":
    sys.exit(main())
