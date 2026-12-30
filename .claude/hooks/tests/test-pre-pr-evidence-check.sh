#!/usr/bin/env bash
# Regression tests for pre-pr-evidence-check.sh
#
# Exercise early exits and the actual gate decision with a private Git
# branch that references a PRD. CLI JSON fixtures model the catalog and graph.
#
# Run with:  bash .claude/hooks/tests/test-pre-pr-evidence-check.sh

set -uo pipefail

HOOK="$(cd "$(dirname "$0")/.." && pwd)/pre-pr-evidence-check.sh"

if [[ ! -x "$HOOK" ]]; then
  echo "FAIL: hook not executable at $HOOK"
  exit 1
fi

failures=0
ran=0

fixture=$(mktemp -d)
trap 'rm -r -- "$fixture"' EXIT
mkdir -p "$fixture/bin" "$fixture/project"
unset FORGEPLAN_SKIP_EVIDENCE GH_REPO GH_HOST GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE
git -C "$fixture/project" -c init.defaultBranch=main init -q || exit 1
git -C "$fixture/project" config user.name "Hook Fixture"
git -C "$fixture/project" config user.email "hook-fixture@example.invalid"
printf 'fixture\n' > "$fixture/project/file"
git -C "$fixture/project" add file
git -C "$fixture/project" commit -qm "fixture base"
git -C "$fixture/project" branch dev
git -C "$fixture/project" remote add origin https://github.com/example/project.git
git -C "$fixture/project" update-ref refs/remotes/origin/dev "$(git -C "$fixture/project" rev-parse dev)"
git -C "$fixture/project" symbolic-ref refs/remotes/origin/HEAD refs/remotes/origin/dev
git -C "$fixture/project" checkout -qb feat/PRD-077-fixture
cd "$fixture/project" || exit 1
REAL_GIT="$(command -v git)"
export PATH="$fixture/bin:$PATH" FORGEPLAN_HOOK_FIXTURE="$fixture" FORGEPLAN_TEST_REAL_GIT="$REAL_GIT"

cat > "$fixture/bin/forgeplan" <<'EOF'
#!/usr/bin/env bash
case "$*" in
  'list --json') exec cat "$FORGEPLAN_HOOK_FIXTURE/catalog.json" ;;
  'graph --json') exec cat "$FORGEPLAN_HOOK_FIXTURE/graph.json" ;;
  *) exit 1 ;;
esac
EOF
chmod +x "$fixture/bin/forgeplan"
catalog='[{"id":"PRD-077","canonical_key":"prd-fixture","kind":"prd"},{"id":"EVID-001","canonical_key":"evid-fixture","kind":"evidence"},{"id":"NOTE-001","canonical_key":"note-fixture","kind":"note"}]'
printf '%s\n' "$catalog" > "$fixture/catalog.json"
printf '%s\n' '{"edges":[]}' > "$fixture/graph.json"

run_test() {
  local name="$1" payload="$2" expected="$3" expected_text="${4:-}" actual=0
  ran=$((ran + 1))
  printf '%s\n' "$payload" | "${BASH_BIN:-bash}" "$HOOK" >/dev/null 2>"$fixture/hook-stderr" || actual=$?
  if [[ "$actual" -eq "$expected" ]] &&
     { [[ -z "$expected_text" ]] || grep -Fq -- "$expected_text" "$fixture/hook-stderr"; }; then
    echo "PASS: $name"
  else
    echo "FAIL: $name — expected exit $expected, got exit $actual"
    failures=$((failures + 1))
  fi
}

echo "=== pre-pr-evidence-check.sh regression tests ==="
echo "hook: $HOOK"
echo ""

# 1. Real env-var bypass (token in env-prefix region) → must exit 0.
run_test \
  "real env-prefix bypass: FORGEPLAN_SKIP_EVIDENCE=1 gh pr create" \
  '{"tool_input": {"command": "FORGEPLAN_SKIP_EVIDENCE=1 gh pr create --title PRD-077"}}' \
  0

# 2. Real flag bypass: --no-evidence-check in unquoted argv head → exit 0.
run_test \
  "real flag bypass: --no-evidence-check as standalone flag" \
  '{"tool_input": {"command": "gh pr create --no-evidence-check --title PRD-077"}}' \
  0

# 3. S3 regression — token mentioned INSIDE quoted --body must NOT bypass.
#    With the bug present, this would exit 0 via the substring match.
#    With the fix, this should NOT take the bypass route.
run_test \
  "S3 regression: --no-evidence-check inside --body content (must not bypass)" \
  '{"tool_input": {"command": "gh pr create --title PRD-077 --body \"see --no-evidence-check ADR\""}}' \
  2

# 4. S3 regression — env-var mention inside --body must NOT bypass.
run_test \
  "S3 regression: FORGEPLAN_SKIP_EVIDENCE=1 inside --body content (must not bypass)" \
  '{"tool_input": {"command": "gh pr create --title PRD-077 --body \"FORGEPLAN_SKIP_EVIDENCE=1 was set last time\""}}' \
  2
run_test \
  "option-looking body value before a command separator is not duplicated as a bypass" \
  '{"tool_input":{"command":"gh pr create --base dev --body --no-evidence-check; echo not-gh"}}' \
  2
run_test \
  "dynamic shell expansion is refused with a clear diagnostic" \
  '{"tool_input":{"command":"gh pr create --base dev --head \"$PR_HEAD\""}}' \
  2 "unsupported shell expansion or syntax"



# 5. Non-`gh pr create` command → exit 0 (out of scope, silent).
run_test \
  "non-gh command exits silently" \
  '{"tool_input": {"command": "echo hello world"}}' \
  0

# 6. Empty stdin → exit 0.
run_test \
  "empty stdin exits silently" \
  '' \
  0

# 7. S3 follow-on regression — `gh pr create` literally mentioned inside
#    a heredoc argument of a different command (here: git commit -m '...')
#    must NOT trigger the hook. Previously the regex matched the literal
#    substring anywhere preceded by whitespace, causing false-positive
#    enforcement on commits whose messages documented PR commands.
run_test \
  "git commit with gh pr create mentioned in message body — must not fire" \
  '{"tool_input": {"command": "git commit -m \"docs: example of gh pr create flow\""}}' \
  0

# 8. Real `gh pr create` preceded by inline env-var assignments — must still
#    fire correctly (i.e. either enforce or bypass via FORGEPLAN_SKIP_EVIDENCE).
run_test \
  "real gh pr create with FOO=bar BAZ=1 prefix — must reach evidence check" \
  '{"tool_input": {"command": "FOO=bar BAZ=1 gh pr create --title T"}}' \
  2

payload='{"tool_input":{"command":"gh pr create --base dev"}}'
printf '%s\n' '{"edges":[{"from":"evid-fixture","to":"prd-fixture","relation":"informs"}]}' > "$fixture/graph.json"
run_test "canonical evidence and target keys satisfy the display-ID reference" "$payload" 0

printf '%s\n' '{"ok":true,"result":{"edges":[{"from":"EVID-001","to":"PRD-077","relation":"based_on"}]}}' > "$fixture/graph.json"
printf '{"ok":true,"result":%s}\n' "$catalog" > "$fixture/catalog.json"
run_test "v2 envelopes and legacy display-ID endpoints are supported" "$payload" 0

printf '%s\n' '{"edges":[{"from":"note-fixture","to":"prd-fixture","relation":"informs"}]}' > "$fixture/graph.json"
run_test "an informing note is not evidence" "$payload" 2

printf '%s\n' '{"edges":[{"from":"evid-fixture","to":"prd-fixture","relation":"refines"}]}' > "$fixture/graph.json"
run_test "a different typed relation does not qualify" "$payload" 2

printf '%s\n' '{"edges":[{"from":"prd-fixture","to":"evid-fixture","relation":"informs"}]}' > "$fixture/graph.json"
run_test "the relation must start at the evidence" "$payload" 2

jq '. + [{"id":"PRD-077","canonical_key":"prd-other","kind":"prd"}]' <<< "$catalog" > "$fixture/catalog.json"
printf '%s\n' '{"edges":[{"from":"evid-fixture","to":"prd-fixture","relation":"informs"}]}' > "$fixture/graph.json"
run_test "an ambiguous display ID does not inherit one candidate’s evidence" "$payload" 2

printf '%s\n' "$catalog" > "$fixture/catalog.json"
printf '%s\n' '{"ok":false,"error":"graph unavailable"}' > "$fixture/graph.json"
run_test "an unavailable graph blocks instead of allowing an unverified PR" "$payload" 2

# Range and trailer regressions use a neutral branch so only the selected refs
# can trigger the evidence lookup.
git checkout -qb range-common dev
printf 'common\n' >> file
git add file
git commit -qm $'common work\n\nRefs: PRD-200'
git checkout -qb range-head
printf 'head prose\n' >> file
git add file
git commit -qm $'mention PRD-201 in ordinary prose'
git branch range-before HEAD~1
git update-ref refs/remotes/origin/range-before "$(git rev-parse range-before)"
git update-ref refs/remotes/origin/origin/dev "$(git rev-parse range-common)"

printf '%s\n' '[{"id":"PRD-200","canonical_key":"prd-200","kind":"prd"},{"id":"PRD-201","canonical_key":"prd-201","kind":"prd"},{"id":"PRD-077","canonical_key":"prd-fixture","kind":"prd"},{"id":"EVID-001","canonical_key":"evid-fixture","kind":"evidence"},{"id":"NOTE-001","canonical_key":"note-fixture","kind":"note"}]' > "$fixture/catalog.json"
base_hex_branch=$(git rev-parse --short=7 dev)
git update-ref "refs/remotes/origin/$base_hex_branch" "$(git rev-parse range-common)"
run_test "hex-like --base remains a literal remote branch name" \
  "{\"tool_input\":{\"command\":\"gh pr create --base $base_hex_branch --head range-head\"}}" 0
git symbolic-ref refs/remotes/origin/HEAD "refs/remotes/origin/$base_hex_branch"
run_test "symbolic default base keeps its full hex-like tracking ref" \
  '{"tool_input":{"command":"gh pr create --head range-head"}}' 0
git symbolic-ref refs/remotes/origin/HEAD refs/remotes/origin/dev
run_test "--base does not accept a revspec as a literal branch name" \
  '{"tool_input":{"command":"gh pr create --base dev^1 --head range-head"}}' 2 "not a valid literal branch ref"

printf '%s\n' '{"edges":[]}' > "$fixture/graph.json"
run_test "Refs from the included base..head range block, prose does not add refs" \
  '{"tool_input":{"command":"gh pr create --base dev --head range-head"}}' 2
run_test "explicit --base excludes a shared Refs trailer outside the PR range" \
  '{"tool_input":{"command":"gh pr create --base range-before --head range-head"}}' 0
run_test "base branch named origin/dev is resolved exactly" \
  '{"tool_input":{"command":"gh pr create --base origin/dev --head range-head"}}' 0


git checkout -qb xprefix-ref-head dev
git commit --allow-empty -qm $'invalid prefixed ref\n\nRefs: XPRD-077'
run_test "artifact-like prefix is not parsed as a whole Ref token" \
  '{"tool_input":{"command":"gh pr create --base dev --head xprefix-ref-head"}}' 0

git checkout -qb long-head dev
printf 'refs\n' >> file
git add file
git commit -qm $'feature work\n\nRefs: prd-fixture, FR-001..003'
for i in $(seq 1 20); do
  git commit --allow-empty -qm "empty continuation $i"
done
printf '%s\n' "$catalog" > "$fixture/catalog.json"
printf '%s\n' '{"edges":[]}' > "$fixture/graph.json"
run_test "Refs trailer remains in range beyond the last 20 commits" \
  '{"tool_input":{"command":"gh pr create --base dev --head long-head"}}' 2
printf '%s\n' '{"edges":[{"from":"evid-fixture","to":"prd-fixture","relation":"informs"}]}' > "$fixture/graph.json"
run_test "canonical slug from Refs trailer resolves to linked evidence" \
  '{"tool_input":{"command":"gh pr create --base dev --head long-head"}}' 0

git checkout -qb numeric-slug-head dev
git commit --allow-empty -qm $'slug with digits\n\nRefs: prd-feature-2025'
printf '%s\n' '[{"id":"PRD-2025","canonical_key":"prd-feature-2025","kind":"prd"},{"id":"EVID-001","canonical_key":"evid-fixture","kind":"evidence"}]' > "$fixture/catalog.json"
printf '%s\n' '{"edges":[{"from":"evid-fixture","to":"prd-feature-2025","relation":"informs"}]}' > "$fixture/graph.json"
run_test "lowercase canonical slug ending in digits keeps its case" \
  '{"tool_input":{"command":"gh pr create --base dev --head numeric-slug-head"}}' 0

git checkout -qb excluded-slugs-head dev
git commit --allow-empty -qm $'refs only to evidence records\n\nRefs: evid-pack-2025, NOTE-guidance-2024'
printf '%s\n' "$catalog" > "$fixture/catalog.json"
run_test "evid and note canonical slugs are exempt from the evidence requirement" \
  '{"tool_input":{"command":"gh pr create --base dev --head excluded-slugs-head"}}' 0

git checkout -qb selected-head dev
git commit --allow-empty -qm $'selected work\n\nRefs: PRD-200'
git checkout -q long-head
printf '%s\n' '[{"id":"PRD-200","canonical_key":"prd-200","kind":"prd"},{"id":"PRD-201","canonical_key":"prd-201","kind":"prd"},{"id":"PRD-077","canonical_key":"prd-fixture","kind":"prd"},{"id":"EVID-001","canonical_key":"evid-fixture","kind":"evidence"},{"id":"NOTE-001","canonical_key":"note-fixture","kind":"note"}]' > "$fixture/catalog.json"
printf '%s\n' '{"edges":[{"from":"evid-fixture","to":"prd-200","relation":"informs"}]}' > "$fixture/graph.json"
run_test "explicit --head overrides current branch for commit trailer selection" \
  '{"tool_input":{"command":"gh pr create --base dev --head selected-head"}}' 0

git checkout -qb local-default-head dev
git commit --allow-empty -qm $'local default head\n\nRefs: PRD-200'
git update-ref refs/remotes/origin/local-default-head "$(git rev-parse dev)"
printf '%s\n' '{"edges":[]}' > "$fixture/graph.json"
run_test "implicit head scans actual local HEAD, not its remote tracking ref" \
  '{"tool_input":{"command":"gh pr create --repo github.com/example/project --base dev"}}' 2 "PRD-200"

git checkout -qb tracking-conflict dev
git commit --allow-empty -qm $'local branch ahead\n\nRefs: PRD-200'
git update-ref refs/remotes/origin/tracking-conflict "$(git rev-parse dev)"
run_test "explicit head refuses a divergent selected-remote tracking ref" \
  '{"tool_input":{"command":"gh pr create --repo github.com/example/project --base dev --head tracking-conflict"}}' 2 "synchronize the local branch"

git checkout -qb unknown-artifact-head dev
git commit --allow-empty -qm $'unknown target\n\nRefs: PRD-999'
run_test "unknown artifact IDs from Refs trailers are not discarded" \
  '{"tool_input":{"command":"gh pr create --base dev --head unknown-artifact-head"}}' 2 "PRD-999"

git checkout -qb adjacent-comma-refs dev
git commit --allow-empty -qm $'adjacent refs\n\nRefs: PRD-200,PRD-999'
printf '%s\n' '{"edges":[{"from":"evid-fixture","to":"prd-200","relation":"informs"}]}' > "$fixture/graph.json"
run_test "adjacent comma-separated Refs trailers retain every token" \
  '{"tool_input":{"command":"gh pr create --base dev --head adjacent-comma-refs"}}' 2 "PRD-999"
run_test "an unknown explicit head ref blocks with range diagnostics" \
  '{"tool_input":{"command":"gh pr create --base dev --head missing-local-head"}}' 2 "not available locally on 'origin'"
run_test "explicit --head does not interpret a revspec as a branch ref" \
  '{"tool_input":{"command":"gh pr create --base dev --head long-head^1"}}' 2 "not a valid literal branch ref"
run_test "fork-qualified head is refused without network resolution" \
  '{"tool_input":{"command":"gh pr create --base dev --head someone:long-head"}}' 2 "fork-qualified head"
run_test "an unknown explicit base ref blocks with range diagnostics" \
  '{"tool_input":{"command":"gh pr create --base missing-local-base --head long-head"}}' 2 "not a locally available branch of remote"
printf '%s\n' '{"edges":[{"from":"evid-fixture","to":"prd-fixture","relation":"informs"}]}' > "$fixture/graph.json"
git config branch.long-head.gh-merge-base dev
run_test "configured gh merge-base resolves an implicit base without guessing" \
  '{"tool_input":{"command":"gh pr create --head long-head"}}' 0
git config --unset branch.long-head.gh-merge-base
run_test "the sole configured remote supplies its local default base" \
  '{"tool_input":{"command":"gh pr create --head long-head"}}' 0
run_test "selected docs head exemption applies even from a feature checkout" \
  '{"tool_input":{"command":"gh pr create --head docs/notes"}}' 0
printf '%s\n' '{"edges":[{"from":"evid-fixture","to":"prd-200","relation":"informs"}]}' > "$fixture/graph.json"
git checkout -qb docs/current dev
run_test "checked-out docs exemption cannot bypass a selected feature head" \
  '{"tool_input":{"command":"gh pr create --base dev --head long-head"}}' 2
run_test "body option values cannot override base, head, or evidence bypass" \
  '{"tool_input":{"command":"gh pr create --body \"--base missing --head docs/no-check\" --base dev --head long-head"}}' 2
run_test "an unquoted evidence-bypass-looking body value is not a flag" \
  '{"tool_input":{"command":"gh pr create --body --no-evidence-check --base dev --head long-head"}}' 2
run_test "escaped quote inside body does not expose a fake selected head" \
  '{"tool_input":{"command":"gh pr create --body \"escaped \\\" --head docs/no-check\" --base dev --head long-head"}}' 2
printf '%s\n' '{"edges":[{"from":"evid-fixture","to":"prd-fixture","relation":"informs"}]}' > "$fixture/graph.json"
git checkout -qb current-unlinked dev
git commit --allow-empty -qm $'current branch has an unlinked ref\n\nRefs: PRD-201'
run_test "unquoted comment hides fake docs head option" \
  '{"tool_input":{"command":"gh pr create --base dev # --head docs/notes"}}' 2 "PRD-201"
run_test "hash inside an unquoted word is not a comment" \
  '{"tool_input":{"command":"gh pr create --title foo#bar --base dev --head long-head"}}' 0
run_test "vertical tab within a word does not make # start a comment" \
  '{"tool_input":{"command":"gh pr create --title word\u000b# --head docs/notes"}}' 0
git checkout -q docs/current
run_test "VT before # cannot hide explicit feature head from docs checkout" \
  '{"tool_input":{"command":"gh pr create --title word\u000b# --base dev --head current-unlinked"}}' 2 "PRD-201"
git checkout -q current-unlinked
run_test "hash inside double quotes is not a comment" \
  '{"tool_input":{"command":"gh pr create --title \u0022# --head docs/notes\u0022 --base dev --head long-head"}}' 0
run_test "hash inside single quotes is not a comment" \
  '{"tool_input":{"command":"gh pr create --title \u0027# --head docs/notes\u0027 --base dev --head long-head"}}' 0
run_test "escaped leading hash is not a comment" \
  '{"tool_input":{"command":"gh pr create --title \\#literal --base dev --head long-head"}}' 0
run_test "attached short base/head flags and line continuations resolve" \
  '{"tool_input":{"command":"gh pr create \\\\\\n  -Brange-before \\\\\\n  -Hrange-head"}}' 0
git symbolic-ref refs/remotes/origin/HEAD refs/remotes/origin/range-before
run_test "short group consumes attached base value and does not use the fallback" \
  '{"tool_input":{"command":"gh pr create -dBdev -Hrange-head"}}' 2 "PRD-200"
git symbolic-ref refs/remotes/origin/HEAD refs/remotes/origin/dev
run_test "short group consumes next base token and does not use the fallback" \
  '{"tool_input":{"command":"gh pr create -dfwB range-before -Hrange-head"}}' 0
run_test "-B=base and -dHhead select the intended refs" \
  '{"tool_input":{"command":"gh pr create -B=range-before -dHrange-head"}}' 0
run_test "unknown short option blocks with a diagnostic" \
  '{"tool_input":{"command":"gh pr create -dX --head range-head"}}' 2 "Unknown or unsupported short option"
run_test "empty value after grouped short option blocks clearly" \
  '{"tool_input":{"command":"gh pr create -dB= --head range-head"}}' 2 "Missing value for -B"
run_test "unknown long option blocks with a diagnostic" \
  '{"tool_input":{"command":"gh pr create --mystery-option --head range-head"}}' 2 "Unknown or unsupported gh pr create option"

git checkout -qb remote-only-head dev
git commit --allow-empty -qm $'remote-only selected head\n\nRefs: prd-fixture'
git update-ref refs/remotes/origin/remote-only-head "$(git rev-parse HEAD)"
git checkout -q current-unlinked
git branch -D remote-only-head >/dev/null
run_test "explicit head can resolve from the selected remote tracking ref" \
  '{"tool_input":{"command":"gh pr create --repo github.com/example/project --base dev --head remote-only-head"}}' 0

GH_REPO=github.com/canonical/project run_test "inherited GH_REPO requires explicit --repo" \
  '{"tool_input":{"command":"gh pr create --base dev --head long-head"}}' 2 "GH_REPO is set"
GH_REPO=github.com/canonical/project run_test "documentation head exemption still applies with GH_REPO" \
  '{"tool_input":{"command":"gh pr create --head docs/notes"}}' 0
run_test "inline GH_REPO requires explicit --repo" \
  '{"tool_input":{"command":"GH_REPO=github.com/canonical/project gh pr create --base dev --head long-head"}}' 2 "GH_REPO is set"
GH_REPO=github.com/canonical/project run_test "explicit --repo overrides GH_REPO" \
  '{"tool_input":{"command":"gh pr create --repo github.com/example/project --head long-head"}}' 0
GH_HOST=ghe.example.com run_test "inherited GH_HOST mismatch blocks" \
  '{"tool_input":{"command":"gh pr create --repo github.com/example/project --head long-head"}}' 2 "GH_HOST"
run_test "inline GH_HOST mismatch blocks" \
  '{"tool_input":{"command":"GH_HOST=ghe.example.com gh pr create --repo github.com/example/project --head long-head"}}' 2 "GH_HOST"
GH_HOST=github.com run_test "matching inherited GH_HOST is accepted" \
  '{"tool_input":{"command":"gh pr create --base dev --head long-head"}}' 0
GH_HOST=ghe.example.com run_test "GH_HOST mismatch without --repo blocks" \
  '{"tool_input":{"command":"gh pr create --head long-head"}}' 2 "GH_HOST"

git remote add upstream https://github.com/canonical/project.git
git update-ref refs/remotes/upstream/dev "$(git rev-parse range-common)"
git symbolic-ref refs/remotes/upstream/HEAD refs/remotes/upstream/dev
printf '%s\n' '{"edges":[]}' > "$fixture/graph.json"
git config branch.long-head.remote origin
run_test "multiple remotes without --repo fail closed with guidance" \
  '{"tool_input":{"command":"gh pr create --head long-head"}}' 2 "pass --repo HOST/OWNER/REPO"
git config --unset branch.long-head.remote
printf '%s\n' '{"edges":[{"from":"evid-fixture","to":"prd-fixture","relation":"informs"}]}' > "$fixture/graph.json"
run_test "--repo requires an explicit host/owner/name" \
  '{"tool_input":{"command":"gh pr create --repo example/project --head long-head"}}' 2 "--repo must be HOST/OWNER/REPO"
run_test "--repo host must match exactly, not only owner/name" \
  '{"tool_input":{"command":"gh pr create --repo ghe.example.com/example/project --head long-head"}}' 2 "must match exactly one configured local remote"

run_test "--repo selects its matching local remote instead of ignoring the flag" \
  '{"tool_input":{"command":"gh pr create --repo github.com/example/project --head long-head"}}' 0
printf '%s\n' '{"edges":[]}' > "$fixture/graph.json"
run_test "--repo selects the matching upstream default base range" \
  '{"tool_input":{"command":"gh pr create --repo github.com/canonical/project --head range-head"}}' 0
run_test "--repo selection changes which remote base range is checked" \
  '{"tool_input":{"command":"gh pr create --repo github.com/example/project --head range-head"}}' 2
run_test "unknown --repo blocks instead of falling back to another remote" \
  '{"tool_input":{"command":"gh pr create --repo github.com/other/missing --head long-head"}}' 2 "must match exactly one configured local remote"


mkdir -p "$fixture/fail-git"
cat > "$fixture/fail-git/git" <<'EOF'
#!/usr/bin/env bash
if [[ "${1:-}" == "log" ]]; then
  exit 1
fi
exec "$FORGEPLAN_TEST_REAL_GIT" "$@"
EOF
chmod +x "$fixture/fail-git/git"
PATH="$fixture/fail-git:$PATH" run_test "git log failure blocks with a specific diagnostic" \
  '{"tool_input":{"command":"gh pr create --repo github.com/example/project --base dev --head long-head"}}' 2 "git log failed"

echo ""

if [[ "$failures" -eq 0 ]]; then
  echo "All $ran tests passed."
  exit 0
else
  echo "$failures / $ran tests FAILED."
  exit 1
fi
