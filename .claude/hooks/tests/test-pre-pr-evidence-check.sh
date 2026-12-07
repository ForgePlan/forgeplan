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
unset FORGEPLAN_SKIP_EVIDENCE GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE
git -C "$fixture/project" -c init.defaultBranch=feat/PRD-077-fixture init -q || exit 1
cd "$fixture/project" || exit 1
export PATH="$fixture/bin:$PATH" FORGEPLAN_HOOK_FIXTURE="$fixture"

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
  local name="$1" payload="$2" expected="$3" actual=0
  ran=$((ran + 1))
  printf '%s\n' "$payload" | bash "$HOOK" >/dev/null 2>&1 || actual=$?
  if [[ "$actual" -eq "$expected" ]]; then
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

echo ""
if [[ "$failures" -eq 0 ]]; then
  echo "All $ran tests passed."
  exit 0
else
  echo "$failures / $ran tests FAILED."
  exit 1
fi
