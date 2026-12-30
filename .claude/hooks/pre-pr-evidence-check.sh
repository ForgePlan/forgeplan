#!/usr/bin/env bash
# .claude/hooks/pre-pr-evidence-check.sh
#
# Triggered by Claude Code PreToolUse hook on Bash invocations.
# Inspects the proposed command (passed as JSON on stdin per Claude Code hook
# protocol). Blocks only when the command is `gh pr create ...` AND the branch
# carries artifact refs without linked evidence.
#
# Exit codes:
#   0 — proceed (not a pr-create, bypass active, evidence present, or no artifact ref)
#   2 — block (evidence missing or the local PR base..head range is unresolved)
#
# Bypass paths (all give exit 0):
#   - FORGEPLAN_SKIP_EVIDENCE=1 in env passed to gh
#   - Branch matches: docs/*, chore/sync-*, chore/dependabot-*, release/v*, hotfix/*
#   - `gh pr create` invocation includes `--no-evidence-check` flag in argv
#   - The bash command is not `gh pr create` at all
#
# Round-2 audit fixes:
#   - SEC-M-R2-2: only fires on actual `gh pr create`; greedy grep replaced
#     with jq-based exact match on canonical graph JSON shape
#   - CRIT-2 (code review): wired to PreToolUse via .claude/settings.json

set -euo pipefail

RED='\033[0;31m'
YELLOW='\033[1;33m'
NC='\033[0m'

# Read the Claude Code hook payload from stdin (JSON with `tool_input.command`)
# If stdin is empty or non-JSON we fall back to "not a gh pr create" → exit 0.
payload=$(cat 2>/dev/null || true)
if [[ -z "$payload" ]]; then
  exit 0
fi

# Extract the proposed Bash command. Without jq we get false negatives, so try jq
# first, then fall back to a tolerant grep that still narrows to gh-pr-create.
if command -v jq &>/dev/null; then
  command_str=$(echo "$payload" | jq -r '.tool_input.command // empty' 2>/dev/null || true)
else
  command_str=$(echo "$payload" | grep -oE '"command"[[:space:]]*:[[:space:]]*"[^"]+"' | head -1 | sed 's/.*"command"[[:space:]]*:[[:space:]]*"//;s/"$//' || true)
fi
# Read argv tokens only; command text is never evaluated. The token reader
# below recognizes quote, escape, and line-continuation boundaries and stops
# at the first unquoted shell separator.
read_pr_create_args() {
  local input="$1" token="" quote="" started=0 i char next
  pr_arg_count=0
  pr_args[0]=""
  for ((i = 0; i < ${#input}; i++)); do
    char="${input:i:1}"
    if [[ "$quote" == "'" ]]; then
      if [[ "$char" == "'" ]]; then
        quote=""
      else
        token+="$char"
      fi
      started=1
      continue
    fi
    if [[ "$quote" == '"' ]]; then
      if [[ "$char" == "\\" ]] && (( i + 1 < ${#input} )); then
        next="${input:i+1:1}"
        if [[ "$next" == '"' || "$next" == "\\" || "$next" == '$' || "$next" == '`' ]]; then
          token+="$next"
          i=$((i + 1))
          started=1
          continue
        fi
        if [[ "$next" == $'\n' ]]; then
          i=$((i + 1))
          continue
        fi
        if [[ "$next" == $'\r' ]] && (( i + 2 < ${#input} )) && [[ "${input:i+2:1}" == $'\n' ]]; then
          i=$((i + 2))
          continue
        fi
        token+="\\$next"
        i=$((i + 1))
        started=1
        continue
      fi
      if [[ "$char" == '"' ]]; then
        quote=""
      else
        if [[ "$char" == '$' || "$char" == '`' ]]; then
          options_error="unsupported shell expansion or syntax"
        fi
        token+="$char"
      fi
      started=1
      continue
    fi
    if [[ "$char" == "\\" ]] && (( i + 1 < ${#input} )); then
      next="${input:i+1:1}"
      if [[ "$next" == $'\n' ]]; then
        i=$((i + 1))
        continue
      fi
      if [[ "$next" == $'\r' ]] && (( i + 2 < ${#input} )) && [[ "${input:i+2:1}" == $'\n' ]]; then
        i=$((i + 2))
        continue
      fi
      token+="$next"
      i=$((i + 1))
      started=1
    elif [[ "$char" == "'" || "$char" == '"' ]]; then
      quote="$char"
      started=1
    elif [[ "$char" == ";" || "$char" == "|" || "$char" == "&" || "$char" == $'\n' ]]; then
      if (( started )); then
        pr_args[pr_arg_count]="$token"
        pr_arg_count=$((pr_arg_count + 1))
        started=0
      fi
      break
    elif [[ "$char" == "#" && "$started" -eq 0 ]]; then
      break
    elif [[ "$char" == '$' || "$char" == '`' || "$char" == '<' || "$char" == '>' ||
            "$char" == '(' || "$char" == ')' || "$char" == '{' || "$char" == '}' ||
            "$char" == '*' || "$char" == '?' || "$char" == '[' || "$char" == ']' || "$char" == '~' ]]; then
      options_error="unsupported shell expansion or syntax"
      token+="$char"
      started=1
    elif [[ "$char" == " " || "$char" == $'\t' ]]; then
      if (( started )); then
        pr_args[pr_arg_count]="$token"
        pr_arg_count=$((pr_arg_count + 1))
        token=""
        started=0
      fi
    else
      token+="$char"
      started=1
    fi
  done
  if [[ -n "$quote" ]]; then
    options_error="Unterminated quoted gh pr create argument"
  elif (( started )); then
    pr_args[pr_arg_count]="$token"
    pr_arg_count=$((pr_arg_count + 1))
  fi
}

read_pr_create_args "$command_str"
options_error="${options_error:-}"
if [[ -z "$command_str" ]]; then
  exit 0
fi

inline_gh_repo_set=0
inline_gh_repo=""
inline_gh_host_set=0
inline_gh_host=""
command_index=0
while (( command_index < pr_arg_count )) &&
      [[ "${pr_args[command_index]}" =~ ^[A-Za-z_][A-Za-z_0-9]*= ]]; do
  assignment="${pr_args[command_index]}"
  case "$assignment" in
    FORGEPLAN_SKIP_EVIDENCE=1) exit 0 ;;
    GH_REPO=*)
      inline_gh_repo_set=1
      inline_gh_repo="${assignment#GH_REPO=}"
      ;;
    GH_HOST=*)
      inline_gh_host_set=1
      inline_gh_host="${assignment#GH_HOST=}"
      ;;
  esac
  command_index=$((command_index + 1))
done
if (( command_index + 2 >= pr_arg_count )) ||
   [[ "${pr_args[command_index]}" != "gh" ]] ||
   [[ "${pr_args[command_index + 1]}" != "pr" ]] ||
   [[ "${pr_args[command_index + 2]}" != "create" ]]; then
  exit 0
fi
if [[ "${FORGEPLAN_SKIP_EVIDENCE:-}" == "1" ]]; then
  exit 0
fi
if (( inline_gh_repo_set )); then
  gh_repo_hint="$inline_gh_repo"
else
  gh_repo_hint="${GH_REPO:-}"
fi
if (( inline_gh_host_set )); then
  gh_host_hint="$inline_gh_host"
else
  gh_host_hint="${GH_HOST:-}"
fi

base_ref=""
head_ref=""
repo_ref=""
no_evidence_check=0
help_requested=0

parse_short_group() {
  local group="$1" index=0 flag remainder
  short_value=""
  short_error=""
  while (( index < ${#group} )); do
    flag="${group:index:1}"
    case "$flag" in
      d|f|w)
        index=$((index + 1))
        ;;
      h)
        help_requested=1
        index=$((index + 1))
        ;;
      B|H|R|a|b|F|l|m|p|r|t)
        remainder="${group:$((index + 1))}"
        if [[ "$remainder" == "=" ]]; then
          short_error="Missing value for -$flag"
          break
        fi
        short_value="${remainder#=}"
        if [[ -z "$short_value" ]]; then
          if (( i + 1 >= pr_arg_count )); then
            short_error="Missing value for -$flag"
            break
          fi
          short_value="${pr_args[i + 1]}"
          if [[ "$flag" == "B" || "$flag" == "H" || "$flag" == "R" ]] &&
             [[ -z "$short_value" || "$short_value" == -* ]]; then
            short_error="Missing value for -$flag"
            break
          fi
          i=$((i + 1))
        fi
        case "$flag" in
          B) base_ref="$short_value" ;;
          H) head_ref="$short_value" ;;
          R) repo_ref="$short_value" ;;
        esac
        break
        ;;
      *)
        short_error="Unknown or unsupported short option '-$flag' in '-$group'"
        break
        ;;
    esac
  done
}

i=$((command_index + 3))
while (( i < pr_arg_count )); do
  arg="${pr_args[i]}"
  case "$arg" in
    --base|-B|--head|-H|--repo|-R)
      option="$arg"
      if (( i + 1 >= pr_arg_count )) || [[ -z "${pr_args[i + 1]}" ]] || [[ "${pr_args[i + 1]}" == -* ]]; then
        options_error="Missing value for $option"
        break
      fi
      i=$((i + 1))
      case "$option" in
        --base|-B) base_ref="${pr_args[i]}" ;;
        --head|-H) head_ref="${pr_args[i]}" ;;
        --repo|-R) repo_ref="${pr_args[i]}" ;;
      esac
      ;;
    --base=*)
      base_ref="${arg#--base=}"
      [[ -n "$base_ref" ]] || options_error="Missing value for --base"
      ;;
    --head=*)
      head_ref="${arg#--head=}"
      [[ -n "$head_ref" ]] || options_error="Missing value for --head"
      ;;
    --repo=*)
      repo_ref="${arg#--repo=}"
      [[ -n "$repo_ref" ]] || options_error="Missing value for --repo"
      ;;
    --assignee|--body|--body-file|--label|--milestone|--project|--recover|--reviewer|--title|--template)
      if (( i + 1 >= pr_arg_count )); then
        options_error="Missing value for $arg"
        break
      fi
      i=$((i + 1))
      ;;
    --assignee=*|--body=*|--body-file=*|--label=*|--milestone=*|--project=*|--recover=*|--reviewer=*|--title=*|--template=*)
      ;;
    --draft|--dry-run|--fill|--fill-first|--no-maintainer-edit|--web)
      ;;
    --help)
      help_requested=1
      ;;
    --no-evidence-check)
      no_evidence_check=1
      ;;
    --*)
      options_error="Unknown or unsupported gh pr create option '$arg'"
      break
      ;;
    -*)
      parse_short_group "${arg#-}"
      if [[ -n "$short_error" ]]; then
        options_error="$short_error"
        break
      fi
      ;;
    *)
      ;;
  esac
  i=$((i + 1))
done
if [[ -n "$options_error" ]]; then
  echo "Cannot verify PR evidence: $options_error." >&2
  exit 2
fi
if (( help_requested )); then
  exit 0
fi
if (( no_evidence_check )); then
  exit 0
fi
head_explicit=0
if [[ -n "$head_ref" ]]; then
  head_explicit=1
  head_branch="$head_ref"
  if [[ "$head_ref" == *:* ]]; then
    head_branch="${head_ref#*:}"
  fi
  head_branch="${head_branch#refs/heads/}"
else
  head_branch=$(git branch --show-current 2>/dev/null || true)
fi

# Branch exemptions apply to the requested PR head, not the checked-out branch.
case "$head_branch" in
  docs/*|chore/sync-*|chore/dependabot-*|release/v*|hotfix/*)
    exit 0
    ;;
esac
if [[ -z "$repo_ref" && -n "$gh_repo_hint" ]]; then
  echo "Cannot verify PR evidence: GH_REPO is set; pass --repo HOST/OWNER/REPO explicitly so the checked range matches gh's target." >&2
  exit 2
fi


# Without network access a fork-qualified head cannot be proven to match its
# local commit. Refuse rather than silently checking a same-named local branch.
if [[ "$head_ref" == *:* ]]; then
  echo "Cannot verify PR evidence: fork-qualified head '$head_ref' cannot be resolved locally without fetching; use a local --head branch." >&2
  exit 2
fi
if [[ "$base_ref" == *:* ]]; then
  echo "Cannot verify PR evidence: fork-qualified base '$base_ref' cannot be resolved locally without fetching." >&2
  exit 2
fi
branch="$head_branch"

remote_identity_from_url() {
  local url="$1" remainder authority host path
  case "$url" in
    *://*)
      remainder="${url#*://}"
      if [[ "$remainder" != */* ]]; then
        return 1
      fi
      authority="${remainder%%/*}"
      host="${authority##*@}"
      path="${remainder#*/}"
      ;;
    *@*:*)
      remainder="${url#*@}"
      host="${remainder%%:*}"
      path="${remainder#*:}"
      ;;
    *)
      return 1
      ;;
  esac
  path="${path%.git}"
  path="${path%/}"
  if ! [[ "$path" =~ ^[^/]+/[^/]+$ ]]; then
    return 1
  fi
  printf '%s/%s\n' "$host" "$path" | tr '[:upper:]' '[:lower:]'
}

# Bind the PR target to an unambiguous local remote. --repo is matched against
# the exact host/owner/name in its remote URL; otherwise require a sole remote
# rather than mistaking a fork's branch-tracking remote for its PR target.
remote_names=$(git remote 2>/dev/null || true)
target_remote=""
remote_count=0
if [[ -n "$repo_ref" ]]; then
  if ! [[ "$repo_ref" =~ ^[^/]+/[^/]+/[^/]+$ ]]; then
    echo "Cannot verify PR evidence: --repo must be HOST/OWNER/REPO." >&2
    exit 2
  fi
  repo_ref=$(printf '%s' "${repo_ref%.git}" | tr '[:upper:]' '[:lower:]')
  matching_remote=""
  matching_count=0
  for remote_name in $remote_names; do
    remote_urls=$(git config --get-all "remote.$remote_name.url" 2>/dev/null || true)
    if [[ "$remote_urls" == *$'\n'* ]]; then
      continue
    fi
    remote_identity=$(remote_identity_from_url "$remote_urls" || true)
    if [[ "$remote_identity" == "$repo_ref" ]]; then
      matching_remote="$remote_name"
      matching_count=$((matching_count + 1))
    fi
  done
  if (( matching_count != 1 )); then
    echo "Cannot verify PR evidence: --repo '$repo_ref' must match exactly one configured local remote; configure that remote or choose another local repository ref." >&2
    exit 2
  fi
  target_remote="$matching_remote"
else
  for remote_name in $remote_names; do
    target_remote="$remote_name"
    remote_count=$((remote_count + 1))
  done
  if (( remote_count != 1 )); then
    echo "Cannot verify PR evidence: no unambiguous local PR remote; pass --repo HOST/OWNER/REPO or configure exactly one target remote." >&2
    exit 2
  fi
fi

if [[ -n "$gh_host_hint" ]]; then
  gh_host_hint=$(printf '%s' "$gh_host_hint" | tr '[:upper:]' '[:lower:]')
  if [[ -n "$repo_ref" ]]; then
    selected_remote_host="${repo_ref%%/*}"
  else
    remote_urls=$(git config --get-all "remote.$target_remote.url" 2>/dev/null || true)
    remote_identity=$(remote_identity_from_url "$remote_urls" || true)
    selected_remote_host="${remote_identity%%/*}"
  fi
  selected_remote_host=$(printf '%s' "$selected_remote_host" | tr '[:upper:]' '[:lower:]')
  if [[ -z "$selected_remote_host" || "$gh_host_hint" != "$selected_remote_host" ]]; then
    echo "Cannot verify PR evidence: GH_HOST '$gh_host_hint' does not match selected PR remote host '${selected_remote_host:-unknown}'; align GH_HOST or pass --repo HOST/OWNER/REPO." >&2
    exit 2
  fi
fi

if (( head_explicit )); then
  local_head_ref="refs/heads/$head_branch"
  remote_head_ref="refs/remotes/$target_remote/$head_branch"
  if ! git check-ref-format "$local_head_ref" >/dev/null 2>&1; then
    echo "Cannot verify PR evidence: selected head '$head_branch' is not a valid literal branch ref." >&2
    exit 2
  fi
  local_head_oid=""
  remote_head_oid=""
  if git rev-parse --verify --quiet "${local_head_ref}^{commit}" >/dev/null 2>&1; then
    local_head_oid=$(git rev-parse --verify "${local_head_ref}^{commit}" 2>/dev/null)
  fi
  if git rev-parse --verify --quiet "${remote_head_ref}^{commit}" >/dev/null 2>&1; then
    remote_head_oid=$(git rev-parse --verify "${remote_head_ref}^{commit}" 2>/dev/null)
  fi
  if [[ -n "$local_head_oid" && -n "$remote_head_oid" && "$local_head_oid" != "$remote_head_oid" ]]; then
    echo "Cannot verify PR evidence: local head '$head_branch' differs from '$target_remote/$head_branch'; synchronize the local branch and remote tracking ref, then retry." >&2
    exit 2
  fi
  if [[ -n "$local_head_oid" ]]; then
    head_commit_ref="$local_head_ref"
  elif [[ -n "$remote_head_oid" ]]; then
    head_commit_ref="$remote_head_ref"
  else
    echo "Cannot verify PR evidence: selected head '$head_branch' is not available locally on '$target_remote'; create or resolve the local branch without fetching." >&2
    exit 2
  fi
else
  head_commit_ref="HEAD"
  if ! git rev-parse --verify --quiet 'HEAD^{commit}' >/dev/null 2>&1; then
    echo "Cannot verify PR evidence: current local HEAD is not a commit." >&2
    exit 2
  fi
fi

if [[ -z "$base_ref" ]]; then
  if [[ -n "$head_branch" ]]; then
    base_ref=$(git config --get "branch.$head_branch.gh-merge-base" 2>/dev/null || true)
  fi
fi
if [[ -z "$base_ref" ]]; then
  remote_head_ref=$(git symbolic-ref --quiet "refs/remotes/$target_remote/HEAD" 2>/dev/null || true)
  remote_head_prefix="refs/remotes/$target_remote/"
  if [[ "$remote_head_ref" == "$remote_head_prefix"* ]]; then
    base_ref="$remote_head_ref"
  fi
fi
if [[ -z "$base_ref" ]]; then
  echo "Cannot verify PR evidence: no local default base for remote '$target_remote'; pass --base or configure branch.$head_branch.gh-merge-base (no fetch is performed)." >&2
  exit 2
fi
if [[ "$base_ref" == *:* ]]; then
  echo "Cannot verify PR evidence: fork-qualified base ref '$base_ref' cannot be resolved locally without fetching." >&2
  exit 2
fi

case "$base_ref" in
  "refs/remotes/$target_remote/"*)
    base_commit_ref="$base_ref"
    ;;
  refs/remotes/*)
    echo "Cannot verify PR evidence: base ref '$base_ref' is not on selected remote '$target_remote'." >&2
    exit 2
    ;;
  refs/heads/*)
    base_branch="${base_ref#refs/heads/}"
    base_commit_ref="refs/remotes/$target_remote/$base_branch"
    ;;
  refs/*)
    echo "Cannot verify PR evidence: unsupported base ref namespace '$base_ref'; use a branch name." >&2
    exit 2
    ;;
  *)
    base_commit_ref="refs/remotes/$target_remote/$base_ref"
    ;;
esac
if ! git check-ref-format "$base_commit_ref" >/dev/null 2>&1; then
  echo "Cannot verify PR evidence: base '$base_ref' is not a valid literal branch ref." >&2
  exit 2
fi
if ! git rev-parse --verify --quiet "${base_commit_ref}^{commit}" >/dev/null 2>&1; then
  echo "Cannot verify PR evidence: base '$base_ref' is not a locally available branch of remote '$target_remote'." >&2
  exit 2
fi
base_ref="$base_commit_ref"
if ! git rev-list --topo-order "$base_ref..$head_commit_ref" >/dev/null 2>&1; then
  echo "Cannot verify PR evidence: could not resolve local PR range ($base_ref..$head_commit_ref)." >&2
  exit 2
fi

# Preserve branch-name references, but take commit references only from explicit
# Refs trailers in the local base..head range. Subject/body prose is not a ref.
branch_ids=$(printf '%s\n' "$branch" | grep -oE '(PRD|RFC|ADR|EPIC|SPEC|PROB|EVID|NOTE)-[0-9]+' || true)
if ! commit_refs=$(git log --format='%(trailers:key=Refs,valueonly,separator=%x0a)' "$base_ref..$head_commit_ref" 2>/dev/null); then
  echo "Cannot verify PR evidence: git log failed for local PR range ($base_ref..$head_branch)." >&2
  exit 2
fi
commit_ids=$(printf '%s\n' "$commit_refs" |
  awk '
    {
      text = tolower($0)
      ref_pattern = "(prd|rfc|adr|epic|spec|prob|evid|note)-([0-9]+|[a-z][a-z0-9-]*)"
      position = 1
      while (position <= length(text)) {
        remainder = substr(text, position)
        if (!match(remainder, ref_pattern)) break
        start = position + RSTART - 1
        token = substr(text, start, RLENGTH)
        before = (start > 1) ? substr(text, start - 1, 1) : ""
        after = substr(text, start + RLENGTH, 1)
        if ((before == "" || before !~ /[[:alnum:]_-]/) &&
            (after == "" || after !~ /[[:alnum:]_-]/)) {
          if (token ~ /^(prd|rfc|adr|epic|spec|prob|evid|note)-[0-9]+$/) {
            print toupper(token)
          } else {
            print token
          }
        }
        position = start + RLENGTH
      }
    }
  ' || true)
artifact_ids=$(printf '%s\n%s\n' "$branch_ids" "$commit_ids" | sort -u | grep -v '^$' || true)

# No artifacts referenced → can't enforce evidence; pass.
if [[ -z "$artifact_ids" ]]; then
  exit 0
fi

# Find forgeplan binary.
forgeplan_bin=""
if command -v forgeplan &>/dev/null; then
  forgeplan_bin="forgeplan"
elif command -v fpl &>/dev/null; then
  forgeplan_bin="fpl"
elif [[ -x "./target/debug/forgeplan" ]]; then
  forgeplan_bin="./target/debug/forgeplan"
elif [[ -x "./target/release/forgeplan" ]]; then
  forgeplan_bin="./target/release/forgeplan"
else
  echo -e "${YELLOW}⚠️  pre-pr-evidence-check: forgeplan binary not found; skipping check${NC}" >&2
  exit 0
fi

# Use the artifact catalog to resolve display IDs and canonical graph
# endpoints. A name prefix or a prose mention is not a typed evidence link.
refs_count=0
refs[0]=""
for artifact_id in $artifact_ids; do
  case "$artifact_id" in
    [Ee][Vv][Ii][Dd]-*|[Nn][Oo][Tt][Ee]-*) continue ;;
    *)
      refs[refs_count]="$artifact_id"
      refs_count=$((refs_count + 1))
      ;;
  esac
done
(( refs_count > 0 )) || exit 0

if ! command -v jq &>/dev/null; then
  echo "Cannot verify PR evidence: install jq." >&2
  exit 2
fi
if ! catalog_json=$("$forgeplan_bin" list --json 2>/dev/null) ||
   ! graph_json=$("$forgeplan_bin" graph --json 2>/dev/null); then
  echo "Cannot verify PR evidence: ForgePlan could not read the artifact catalog or graph." >&2
  exit 2
fi

if ! missing_ids=$(printf '%s\n%s\n' "$catalog_json" "$graph_json" |
  jq -ers --arg refs "${refs[*]}" '
    def payload:
      if type == "object" and has("ok") then
        if .ok == true then .result else error("failed ForgePlan response") end
      else . end;
    def node_for($nodes; $ref):
      [$nodes[] | select([.canonical_key, .slug, .id] | index($ref) != null)]
      | if length == 1 then .[0] else null end;

    if length != 2 then error("expected catalog and graph") else . end
    | (.[0] | payload) as $nodes
    | (.[1] | payload | .edges // .relations) as $edges
    | if ($nodes | type) != "array" or ($edges | type) != "array"
      then error("unexpected ForgePlan catalog or graph") else . end
    | [
        ($refs | split(" "))[] as $ref
        | node_for($nodes; $ref) as $target
        | select(
            $target == null or (
              any($edges[];
                (.target // .to) as $to
                | (.source // .from) as $from
                | (.relation // .kind) as $relation
                | ($relation == "informs" or $relation == "based_on")
                  and ($to | type == "string")
                  and ($from | type == "string")
                  and (node_for($nodes; $to) == $target)
                  and (node_for($nodes; $from) | (.kind // "" | ascii_downcase) == "evidence")
              ) | not
            )
          )
        | $ref
      ]
    | join("\n")
  ' 2>/dev/null); then
  echo "Cannot verify PR evidence: invalid artifact catalog or graph JSON." >&2
  exit 2
fi

missing_count=0
missing_artifacts[0]=""
while IFS= read -r artifact_id; do
  if [[ -n "$artifact_id" ]]; then
    missing_artifacts[missing_count]="$artifact_id"
    missing_count=$((missing_count + 1))
  fi
done <<< "$missing_ids"

# Decision.
if (( missing_count > 0 )); then
  {
    echo ""
    echo -e "${RED}❌ Cannot create PR — evidence missing for:${NC}"
    for ((i = 0; i < missing_count; i++)); do
      id="${missing_artifacts[i]}"
      echo "   - $id"
    done
    echo ""
    echo -e "${YELLOW}Each artifact referenced in this PR's branch or commits${NC}"
    echo -e "${YELLOW}must have linked evidence (EVID with 'informs' or 'based_on' relation).${NC}"
    echo ""
    echo "Options:"
    echo "  1. Create + link evidence:"
    echo "     forgeplan new evidence \"<title>\""
    echo "     forgeplan link EVID-XXX <ARTIFACT-ID> --relation informs"
    echo "     forgeplan activate EVID-XXX"
    echo ""
    echo "  2. Bypass (only for docs-only PRs, hotfixes, dependabot syncs):"
    echo "     FORGEPLAN_SKIP_EVIDENCE=1 gh pr create ..."
    echo "     OR add --no-evidence-check to the gh pr create command line"
    echo ""
    echo "  Document bypass justification in PR body — see docs/methodology/EVIDENCE-PROTOCOL.md"
    echo ""
  } >&2
  exit 2
fi

exit 0
