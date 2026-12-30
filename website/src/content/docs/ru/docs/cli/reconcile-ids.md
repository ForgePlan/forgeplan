---
title: "forgeplan reconcile-ids"
description: "Сверка идентичности артефактов после слияния. Для перестройки индекса из существующих канонических артефактов используйте `forgeplan index` в Constellation или `forgeplan reindex` для legacy-индекса; `scan-import` импортирует внешний Markdown."
---

## Использование

Точная сигнатура и параметры выбранной сборки приведены ниже. Наличие команды не подтверждает поддержку всех раскладок workspace.

Для незавершённого ремонта `--reconcile-index` повторяет сверку индекса для владельца источника и может обращаться к legacy-индексу. Для полной перестройки из канонических артефактов используйте `forgeplan index` в Constellation или `forgeplan reindex` для legacy; `scan-import` импортирует внешний Markdown. Сначала проверьте изменения идентичности с `--check-only`.

<!-- forgeplan-runtime:start -->
## Снимок CLI help

Источник: `forgeplan 0.39.6`, `forgeplan reconcile-ids --help`.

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

## Примеры

- [Воспроизводимый сценарий Constellation](/ru/docs/guides/constellation/)
- [Быстрый старт с артефактами](/ru/docs/getting-started/quick-start/)

## См. также

- [CLI reference](/ru/docs/cli/)
- [Constellation reference](/ru/docs/reference/constellation/)
