---
title: "forgeplan playbook run"
description: "Run a playbook — sequential step execution with delegations"
---

## Usage

The exact signature and options of the selected build appear below. Registration does not prove support for every workspace layout. `--allow-shell` permits shell-delegation steps; an actual run still requires `--yes`.

<!-- forgeplan-runtime:start -->
## Captured CLI help

Source: 0.39.5 development candidate, `forgeplan playbook run --help`.

```text
Run a playbook — sequential step execution with delegations

Usage: forgeplan playbook run [OPTIONS] <TARGET>

Arguments:
  <TARGET>  Playbook name or path

Options:
      --json-version <VERSION>  Select the machine-output wire version
      --yes                     Confirm execution (required — prevents accidental runs)
      --allow-shell             Allow `Delegation::Command` (shell-exec) steps to run. PROB-053 / PRD-074 §FR-1: default-deny gate for the CWE-78 surface. This does not replace `--yes`. Alternative: set `playbook: { allow_shell: true }` in `.forgeplan/config.yaml`
      --dry-run                 Print steps without executing
      --step <STEP>             Start from specific step (1-indexed)
      --json                    Output as JSON
  -h, --help                    Print help
  -V, --version                 Print version
```
<!-- forgeplan-runtime:end -->

## Examples

- [Reproducible Constellation walkthrough](/docs/guides/constellation/)
- [Artifact quick start](/docs/getting-started/quick-start/)

## See also

- [CLI reference](/docs/cli/)
- [Constellation reference](/docs/reference/constellation/)
