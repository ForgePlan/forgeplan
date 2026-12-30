---
title: "forgeplan orphans"
description: "Issue #287 Phase C — surface brownfield orphans: uncovered use cases, unverified invariants, orphan glossary terms, untriangulated hypotheses"
---

## Использование

Точная сигнатура и параметры выбранной сборки приведены ниже. Описания сохранены дословно из --help и не являются независимой проверкой поведения или поддержки всех раскладок workspace.

<!-- forgeplan-runtime:start -->
## Снимок CLI help

Источник: `forgeplan 0.39.6`, `forgeplan orphans --help`.

```text
Issue #287 Phase C — surface brownfield orphans: uncovered use cases, unverified invariants, orphan glossary terms, untriangulated hypotheses

Usage: forgeplan orphans [OPTIONS]

Options:
      --json                    Output as JSON for machine consumption
      --json-version <VERSION>  Select the machine-output wire version
  -h, --help                    Print help
  -V, --version                 Print version
```
<!-- forgeplan-runtime:end -->

## Примеры

Просмотрите JSON-ответ команды:

```bash
forgeplan orphans --json
```

## См. также

- [Справочник CLI](/ru/docs/cli/)
- [Справочник Constellation](/ru/docs/reference/constellation/)
- [Воспроизводимый сценарий Constellation](/ru/docs/guides/constellation/)
- [Быстрый старт с артефактами](/ru/docs/getting-started/quick-start/)
