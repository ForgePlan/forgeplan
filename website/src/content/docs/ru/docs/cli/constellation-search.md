---
title: "forgeplan constellation search"
description: "Search across the active constellation's sources"
---

## Использование

Точная сигнатура и параметры выбранной сборки приведены ниже. Наличие команды не подтверждает поддержку всех раскладок workspace.

<!-- forgeplan-runtime:start -->
## Снимок CLI help

Источник: `forgeplan 0.39.6`, `forgeplan constellation search --help`.

```text
Search across the active constellation's sources

Usage: forgeplan constellation search [OPTIONS] <QUERY>

Arguments:
  <QUERY>  

Options:
      --json-version <VERSION>  Select the machine-output wire version
  -n, --limit <LIMIT>           Maximum hits (default: 10) [default: 10]
      --snapshot <SNAPSHOT>     Read at a recorded snapshot instead of the live sources
      --allow-partial           Tolerate dead sources: even a required source's outage becomes a `failures` entry on a partial answer instead of an error
      --json                    Output as JSON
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
