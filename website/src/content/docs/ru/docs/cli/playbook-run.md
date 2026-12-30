---
title: "forgeplan playbook run"
description: "Run a playbook — sequential step execution with delegations"
---

## Использование

Точная сигнатура и параметры выбранной сборки приведены ниже. Наличие команды не подтверждает поддержку всех раскладок workspace. `--allow-shell` разрешает шаги с выполнением shell-команд; для самого запуска всё равно требуется `--yes`.

<!-- forgeplan-runtime:start -->
## Снимок CLI help

Источник: `forgeplan 0.39.6`, `forgeplan playbook run --help`.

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

## Примеры

- [Воспроизводимый сценарий Constellation](/ru/docs/guides/constellation/)
- [Быстрый старт с артефактами](/ru/docs/getting-started/quick-start/)

## См. также

- [CLI reference](/ru/docs/cli/)
- [Constellation reference](/ru/docs/reference/constellation/)
