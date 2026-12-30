---
title: "forgeplan constellation rebind"
description: "Rebind a source after its checkout moved. Source identity is path-derived, so a moved checkout is a new source: this rewrites the registry path and, by default, the index's path-bound marker so `forgeplan index` answers at the new location. References qualified by the old `src:` id stop resolving — that is the contract"
---

## Использование

Точная сигнатура и параметры выбранной сборки приведены ниже. Наличие команды не подтверждает поддержку всех раскладок workspace.

<!-- forgeplan-runtime:start -->
## Снимок CLI help

Источник: `forgeplan 0.39.6`, `forgeplan constellation rebind --help`.

```text
Rebind a source after its checkout moved. Source identity is path-derived, so a moved checkout is a new source. Rebind updates the registry and, by default, publishes a generation bound to the new location if an index exists. The old `src:` id stops resolving

Usage: forgeplan constellation rebind [OPTIONS] <SOURCE> <NEW_PATH>

Arguments:
  <SOURCE>    Stored path, path fragment, or `src:` id (or fragment) of the source
  <NEW_PATH>  The `.forgeplan` directory's new location

Options:
      --json-version <VERSION>  Select the machine-output wire version
      --of <OF>                 Constellation to rebind in (default: the active one)
      --skip-index-marker       Update only the registry. A stale index stays unavailable until rebound
      --force                   Rebind even when the marker at the new path names a checkout other than the moved one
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
