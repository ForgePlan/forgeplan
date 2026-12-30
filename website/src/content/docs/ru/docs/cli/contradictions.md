---
title: "forgeplan contradictions"
description: "Issue #287 Phase C — detect cross-artifact contradictions (v1: hypothesis_duplicate via Jaccard on titles)"
---

## Использование

Точная сигнатура и параметры выбранной сборки приведены ниже. Описания сохранены дословно из --help и не являются независимой проверкой поведения или поддержки всех раскладок workspace.

<!-- forgeplan-runtime:start -->
## Снимок CLI help

Источник: `forgeplan 0.39.6`, `forgeplan contradictions --help`.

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

## Примеры

Просмотрите JSON-ответ команды:

```bash
forgeplan contradictions --json
```

## См. также

- [Справочник CLI](/ru/docs/cli/)
- [Справочник Constellation](/ru/docs/reference/constellation/)
- [Воспроизводимый сценарий Constellation](/ru/docs/guides/constellation/)
- [Быстрый старт с артефактами](/ru/docs/getting-started/quick-start/)
