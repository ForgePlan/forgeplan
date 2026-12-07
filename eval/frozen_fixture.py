"""EVID-217 C12 fixture pins, reconstructed only in disposable repositories."""

from __future__ import annotations

import hashlib
import os
from pathlib import Path, PurePosixPath
import subprocess

# Manifest transcribed from the C12 corpus_sha256 receipt. Paths are relative
# to eval/corpus, not to the historical temporary checkout.
FILES = {
    "ws-a/.forgeplan/adrs/ADR-001-fencing-token-strategy.md": "1e1201ceec07571d8bdd1da03406a6164dc73f0fc9b09a8fbb1ac134ec3750de",
    "ws-a/.forgeplan/adrs/ADR-002-heartbeat-transport.md": "2f5ac528e32aa7bed25e301171fd0138217455a7d7a18c20ce9fc89ea33b9e88",
    "ws-a/.forgeplan/config.yaml": "477d213c47f2b2e71d4d3deab2dfd7748ca029133337e3a466d9b2bbe80b07ca",
    "ws-a/.forgeplan/epics/EPIC-001-drain-reliability-program.md": "d7cc8454f087126b35fd5ecec626deedb2d290ca03b39b80ca097bd062c994fc",
    "ws-a/.forgeplan/evidence/EVID-001-crash-loss-measurement.md": "3f05bad99c1818c5fa33a8a50b3548304731984b7f076d172f444ce23e488475",
    "ws-a/.forgeplan/notes/NOTE-001-drain-ops-runbook.md": "562fec94e54bcf8ecb1bb0524fb76ee41403807e8ebdfca0d9f430247321de5d",
    "ws-a/.forgeplan/prds/PRD-001-drain-queue-reliability.md": "3aebd7da9d439b55bbb32b1aeca3b72b8b587a5d76ee97dda3b7a838d6ef7f99",
    "ws-a/.forgeplan/prds/PRD-002-drain-latency-slos.md": "c0f21c60acb217a0e0c0f8defb721d6127dcf9aad20fe5b7c1c5d30e18d9285c",
    "ws-a/.forgeplan/problems/PROB-001-silent-queue-loss.md": "456472a3f2a42931df8ca071af5a5892f095a7999c21e3cf634b2deaa13daa6b",
    "ws-a/.forgeplan/rfcs/RFC-001-drain-worker-pool.md": "e1e35a8cd7ec1e16cc62dcfef856e8a5911db1bde1d65f25d10bf73eea94fef5",
    "ws-a/.forgeplan/specs/SPEC-001-binding-predicate-contract.md": "84ab644367803ec081b0e7b2cd54cce7c31d85f644c68729a371380b193c8932",
    "ws-a/.forgeplan/specs/SPEC-002-retry-policy-table.md": "d7029ba674e1f13989b39cdfe8a14590890ca98368be3fe53761fc6357d2df31",
    "ws-a/.forgeplan/specs/SPEC-003-owner-lock-protocol.md": "e3d3256584e4d3df3e82d4d2487ff1e709f3223b067f63b07f7624bcaca50bdd",
    "ws-b/.forgeplan/adrs/ADR-001-ledger-storage-choice.md": "0537bb9ecaee93c268b1b95cdbf1cc9d5be931f690b7f2a082389b5ed07b17c0",
    "ws-b/.forgeplan/adrs/ADR-102-idempotency-strategy.md": "1eaa237b66fc20099b5bf7d4fa36f37037c0983da7317257262aba2923e1d138",
    "ws-b/.forgeplan/config.yaml": "d1ff77ea7e95c0f4ded9b5371f443e93bd3602e398eaff0f5d43edf3386e737b",
    "ws-b/.forgeplan/epics/EPIC-101-billing-v2.md": "56d8f4e95e37dab1248a5160b2563beb9911d49196a0cdb27f65194cf0759b84",
    "ws-b/.forgeplan/evidence/EVID-101-march-duplicate-charges.md": "76c02a43e245822fb698e461255f676fe2a43962c0794cd049eaf7380ee940d1",
    "ws-b/.forgeplan/notes/NOTE-101-billing-runbook.md": "37bd2e20bcc574b501eed4ac85b8e85804e72a60078bac511b80030e0826d1f8",
    "ws-b/.forgeplan/prds/PRD-101-billing-reliability.md": "eb5c9aa9424114c7d4ba4845ae6372d0d40d1a48d173f3ae87b4096172d2e092",
    "ws-b/.forgeplan/prds/PRD-102-invoice-finalization.md": "010659f3d10593ad07442d3d8b4c6ffe009e6b0ae666ea7634373060c6c4dd34",
    "ws-b/.forgeplan/problems/PROB-101-double-charge.md": "9a86224f9e3b0b386fbae4a37132a2b3c36135c83eb8d4668cf77ebfe56567f4",
    "ws-b/.forgeplan/rfcs/RFC-101-gateway-failover.md": "a5e5a6727e4fa6644151b6152af4fb34838ea8596456246c3b958da77018cd60",
    "ws-b/.forgeplan/specs/SPEC-101-invoice-retry-pipeline.md": "c4411bc77bf96d075bbde64503fa8104daa24f8cd51b1b1205d258bc6aeda557",
    "ws-b/.forgeplan/specs/SPEC-102-idempotency-keys.md": "9e6ab80adfc4448b5d967855ba3fbca797fc6d706735a769dc54c79a2fbbb3ee",
    "ws-b/.forgeplan/specs/SPEC-103-tax-rounding.md": "ece6cb5afe5534cab6fb81e84dcd81a6c95e980179cd4c8c8c79ebcfae96ec03",
}
TASKS_SHA256 = "90e80aa27f4b2a198097c5607f34d1d2a56a1bf4cc632d026bd6890afaf3d48a"
PINS = {
    "ws-a": {"commit": "748cea807fcead69fdc397a2a66ada173f10bacb", "tree": "034b85e1897c03da6b2b29b169b45689a6572e07", "root": "5d5b845269b2a27dc1e39088349d4c9abaf5ebfd", "digest": "95dc9ea97fa4bae9f93706771fa4b51dccf07baedd388ec6cd2f2670e9e23a72", "epoch": 1794595450},
    "ws-b": {"commit": "11381e3d023d5b0682472676ba0a06eaad48bdbd", "tree": "3f45621dd379b584c508b41d2ed32819b4e53839", "root": "af043af2a65cdfe368565ebf68fc928755f2389d", "digest": "79b09d04e54542b92a39c6be31b7d29f9f340011a44970f5bcc838d87b1cd841", "epoch": 1794595495},
}


def validate_files(corpus: Path, manifest: dict[str, str] = FILES) -> None:
    """Reject changed, missing, additional or escaping canonical inputs."""
    root = corpus.resolve(strict=True)
    for name, digest in manifest.items():
        rel = PurePosixPath(name)
        if (rel.is_absolute() or len(rel.parts) < 3 or rel.parts[0] not in PINS
                or rel.parts[1] != ".forgeplan" or any(p in (".", "..") for p in rel.parts)
                or str(rel) != name or not isinstance(digest, str)):
            raise ValueError(f"invalid manifest path or digest: {name!r}")
        path = root.joinpath(*rel.parts)
        if any(p.is_symlink() for p in (path, *path.parents) if p != root and root in p.parents):
            raise ValueError(f"symlink in fixture path: {name}")
        if not path.is_file() or hashlib.sha256(path.read_bytes()).hexdigest() != digest:
            raise ValueError(f"fixture digest mismatch: {name}")
    found = set()
    for ws in PINS:
        base = root / ws / ".forgeplan"
        if base.is_symlink() or not base.is_dir():
            raise ValueError(f"invalid fixture directory: {base}")
        for path in base.rglob("*"):
            if path.is_symlink():
                raise ValueError(f"symlink in fixture: {path}")
            if path.is_file() and (path.suffix == ".md" or path.name == "config.yaml"):
                found.add(path.relative_to(root).as_posix())
    if found != set(manifest):
        raise ValueError("fixture file set differs from manifest")


def git_env(home: Path) -> dict[str, str]:
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    env.update({"HOME": str(home), "XDG_CONFIG_HOME": str(home / "config"),
                "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": os.devnull,
                "GIT_ATTR_NOSYSTEM": "1", "GIT_TERMINAL_PROMPT": "0"})
    return env


def reconstruct(corpus: Path, home: Path) -> None:
    """Create the exact C12 commits in newly-created, private fixture roots."""
    validate_files(corpus)
    env = git_env(home)
    template = home / "empty-git-template"
    template.mkdir()
    for ws, pin in PINS.items():
        root = corpus / ws
        if (root / ".git").exists():
            raise ValueError(f"fixture repository already exists: {root}")
        def git(*args: str, data: bytes | None = None) -> str:
            return subprocess.run(["git", *args], cwd=root, env=env, input=data,
                                  stdout=subprocess.PIPE, stderr=subprocess.PIPE, check=True).stdout.decode().strip()
        git("init", "-q", "--object-format=sha1", f"--template={template}", ".")
        git("-c", "core.autocrlf=false", "add", "--", ".forgeplan")
        tree = git("write-tree")
        if tree != pin["root"] or git("rev-parse", f"{tree}:.forgeplan") != pin["tree"]:
            raise ValueError(f"fixture tree mismatch: {ws}")
        epoch = pin["epoch"]
        payload = (f"tree {tree}\nauthor Eli Rum <eval@forgeplan.local> {epoch} +0300\n"
                   f"committer Eli Rum <eval@forgeplan.local> {epoch} +0300\n\n"
                   "test: freeze evaluation corpus\n").encode()
        oid = git("hash-object", "-t", "commit", "-w", "--stdin", data=payload)
        if oid != pin["commit"]:
            raise ValueError(f"fixture commit mismatch: {ws}")
        git("update-ref", "HEAD", oid)


def validate_lock(lock: dict, corpus: Path) -> None:
    """Require both actual source paths and all three historical version pins."""
    sources = lock.get("sources")
    if not isinstance(sources, list) or len(sources) != len(PINS) or lock.get("skipped"):
        raise ValueError("snapshot did not pin both frozen sources")
    seen = set()
    for entry in sources:
        matches = [ws for ws in PINS if Path(entry.get("source_path", "")).resolve() == (corpus / ws / ".forgeplan").resolve()]
        if len(matches) != 1 or matches[0] in seen:
            raise ValueError("unexpected or duplicate frozen snapshot source")
        ws = matches[0]
        pin = PINS[ws]
        if (Path(entry.get("checkout_root", "")).resolve() != (corpus / ws).resolve()
                or entry.get("git_oid") != pin["commit"] or entry.get("tree_oid") != pin["tree"]
                or entry.get("bytes_digest") != pin["digest"] or entry.get("files") != 12):
            raise ValueError(f"snapshot pin mismatch: {ws}")
        seen.add(ws)
