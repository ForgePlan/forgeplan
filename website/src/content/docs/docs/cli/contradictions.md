---
title: "forgeplan contradictions"
description: "Issue #287 Phase C — detect cross-artifact contradictions (v1: hypothesis_duplicate via Jaccard on titles)"
---

## Usage

The exact signature and options of the selected build appear below. Descriptions are preserved literally from --help, not independently verified behavior or support for every workspace layout.

<!-- forgeplan-runtime:start -->
## Captured CLI help

Source: `forgeplan 0.39.6`, `forgeplan contradictions --help`.

```text
Issue #287 Phase C — detect cross-artifact contradictions (v1: hypothesis_duplicate via Jaccard on titles)

Usage: forgeplan contradictions [OPTIONS]

Options:
      --json                    Output as JSON for machine consumption
      --json-version <VERSION>  Select the machine-output wire version
  -h, --help                    Print help
  -V, --version                 Print version
```
<!-- forgeplan-runtime:end -->

## Examples

Inspect the command's JSON output:

```bash
forgeplan contradictions --json
```

## See also

- [CLI reference](/docs/cli/)
- [Constellation reference](/docs/reference/constellation/)
- [Reproducible Constellation walkthrough](/docs/guides/constellation/)
- [Artifact quick start](/docs/getting-started/quick-start/)
