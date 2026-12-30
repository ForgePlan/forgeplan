---
title: forgeplan release
description: "Release an active claim - drop the lock so other sub-agents can pick up the artifact. Idempotent; missing claim is a no-op."
---

`forgeplan release` drops a claim - the artifact returns to the candidate pool, and the next [`forgeplan dispatch`](/docs/cli/dispatch/) can hand it to another agent. It deletes the claim file at `.forgeplan/claims/<id>.yaml`.

By default the command refuses if a different agent holds the claim - you can only release your own work. To override (e.g. after a sub-agent crashed and is no longer running), pass `--force`. Calling release on an artifact with no active claim is a no-op - idempotent - so cleanup scripts can run without checking first.

Mirrors [`forgeplan_release`](/docs/mcp/forgeplan_release/) on the MCP side.

## When to use

- A worker finished its artifact - release so the next dispatch round can give it to someone else.
- A worker crashed or hung - the orchestrator runs `release --force` to free the slot.
- A worker claimed the wrong ID by mistake - release immediately and try again.
- End-of-session cleanup - iterate active claims and release each one before exit.

## When NOT to use

- To delete the artifact itself - release only drops the claim. For the artifact, use [`forgeplan delete`](/docs/cli/delete/).
- To shorten TTL, renew [`claim`](/docs/cli/claim/) as the same holder with the desired value. Renewal rewrites timestamps, expiry and note; it is not byte-idempotent.
- To free a crashed worker's claim without `--force` - the command will refuse, since the agent identity does not match.

## Usage

```text
forgeplan release [OPTIONS] <ID>
```

## Arguments

```text
  <ID>  Artifact ID to release
```

## Options

```text
      --agent <AGENT>  Agent identity. Defaults to `cli/<version>` (or empty when --force)
      --force          Force-release regardless of holder (orchestrator escape hatch)
      --json           Output as JSON for machine consumption
  -h, --help           Print help
  -V, --version        Print version
```

## Examples

### Example 1: Worker releases after finishing

```bash
# claimed as: forgeplan claim PRD-057 --agent worker-1 --ttl-minutes 60
forgeplan release PRD-057 --agent worker-1
```

**Release under the same identity you claimed with.** `release` does not inherit it — with no `--agent` it identifies as `cli/<version>`, which will not match a claim made as `worker-1`, and the command refuses.

In the selected build the defaults differ: `claim` uses `cli-<version>`, while `release` uses `cli/<version>`. A bare claim followed by bare release can therefore refuse. Read the actual holder from `forgeplan claims` and pass it explicitly with `--agent`; do not use `--force` to hide this mismatch. A second release after successful removal is a no-op.

When the identities do not match, the fix is to name the holder — **not** `--force`, which drops the claim regardless of who owns it (PROB-095).

### Example 2: Orchestrator reclaims a crashed sub-agent's slot

```bash
forgeplan release RFC-012 --force
```

The override path when a worker died but its claim has not yet expired. Use this from the orchestrator only - sub-agents should never force-release each other's claims.

### Example 3: Explicit identity for shell-script orchestrators

```bash
forgeplan release SPEC-018 --agent worker-2
```

When a shell script needs to release on behalf of a specific worker, pass `--agent` explicitly. Without `--force`, the agent identity must match the current holder, otherwise the command refuses.

## How it fits the workflow

This closes the multi-agent loop: `dispatch` → `claim` → work → **`release`** → `dispatch` again. After release, the slot returns to the candidate pool, and the next [`forgeplan dispatch`](/docs/cli/dispatch/) call can hand the artifact to a different agent.

## See also

- [`forgeplan_release`](/docs/mcp/forgeplan_release/) - MCP equivalent
- [`forgeplan claim`](/docs/cli/claim/) - acquire the claim
- [`forgeplan claims`](/docs/cli/claims/) - see who holds what
- [`forgeplan dispatch`](/docs/cli/dispatch/) - re-plan after release

<!-- forgeplan-runtime:start -->
## Captured CLI help

Source: `forgeplan 0.39.6`, `forgeplan release --help`.

```text
Release a claim (PRD-057). Idempotent — missing claim = success

Usage: forgeplan release [OPTIONS] <ID>

Arguments:
  <ID>  Artifact ID to release

Options:
      --agent <AGENT>           Agent identity. Defaults to `cli-<version>` (or empty when --force); use the exact name that holds the claim, including MCP `name/version`
      --json-version <VERSION>  Select the machine-output wire version
      --force                   Force-release regardless of holder (orchestrator escape hatch)
      --json                    Output as JSON for machine consumption
  -h, --help                    Print help
  -V, --version                 Print version
```
<!-- forgeplan-runtime:end -->
