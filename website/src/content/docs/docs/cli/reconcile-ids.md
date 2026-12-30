---
title: "forgeplan reconcile-ids"
description: "Reconcile post-merge artifact identity drift. Rebuild the index from existing canonical artifacts with `forgeplan index` for Constellation or `forgeplan reindex` for the legacy index; `scan-import` imports external Markdown."
---

## Usage

The exact signature and options of the selected build appear below. Registration does not prove support for every workspace layout.

For a pending repair, `--reconcile-index` retries owner-specific index reconciliation and may access the legacy index. To rebuild from existing canonical artifacts, use `forgeplan index` for Constellation or `forgeplan reindex` for the legacy index; `scan-import` imports external Markdown. Inspect identity changes with `--check-only` first.

<!-- forgeplan-runtime:start -->
## Captured CLI help

Source: `forgeplan 0.39.6`, `forgeplan reconcile-ids --help`.

```text
PROB-060 Phase 2.4 (W2.C) — manual cleanup tool for post-merge identity drift. Scans `.forgeplan/<kind>/*.md`, detects four drift categories (filename mismatch, missing `predicted_number`, body-links drift, duplicate `assigned_number`), and either reports (`--check-only`) or auto-fixes the safe categories. `--reconcile-index` can access the legacy index when retrying owner-specific reconciliation for a pending repair. To rebuild the index from canonical artifacts, use `forgeplan index` for Constellation or `forgeplan reindex` for the legacy index; `scan-import` imports external Markdown

Usage: forgeplan reconcile-ids [OPTIONS]

Options:
      --json-version <VERSION>  Select the machine-output wire version
      --workspace <WORKSPACE>   Workspace root containing `.forgeplan/`. Default: walk-up search from cwd. May also be a `.forgeplan/` directory directly
      --check-only              Report inconsistencies without modifying files. Default is apply mode (auto-rename + auto-fill `predicted_number`)
      --report-cross-pr         Forward-compat flag for RFC-009 §Phase 2.4 cross-PR ref-drift detection. The current implementation surfaces a no-op marker in the JSON output; cross-PR walking is deferred (see module docs)
      --json                    Emit JSON report to stdout (schema_version 1). Default is a scannable human-readable summary
      --plan-out <FILE>         Write a version-1 identity-repair plan to this file. Planning does not change the workspace. Publication is refused on non-Unix platforms until its durable, pinned destination can be verified
      --apply-plan <FILE>       Apply a version-1 identity-repair plan. The plan is re-checked against the workspace under the workspace lock; a stale plan is refused
      --after-blocked <TXN>     Link a new plan or an explicit rollback recovery to a blocked transaction
      --recover <TXN>           Recover an identity-repair transaction by its identifier. With `--rollback` the transaction's preimages are restored
      --publish-prepared        Publish a fully prepared staged journal before explicit recovery
      --rollback                Roll the recovered transaction back to its preimages
      --reconcile-index         Retry owner-specific index reconciliation for a pending repair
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
