---
title: "forgeplan ci-assign-id"
description: "Проверка назначения номеров по локальным ссылкам Git. Без режима предварительного просмотра CLI может обновить frontmatter и переименовать файлы."
---

## Использование

Ручной запуск workflow в GitHub только показывает результат назначения. Он не меняет файлы артефактов и не отправляет коммиты.

Справка снята с preview-сборки ветки, которая сообщает версию `0.39.4`; это не означает, что v0.39.4 опубликована.

<!-- forgeplan-runtime:start -->
## Снимок CLI help

Источник: `forgeplan 0.39.4`, `forgeplan ci-assign-id --help`.

```text
Assign `assigned_number` values to candidates in the checked-out workspace. In apply mode the CLI rewrites frontmatter and renames files to their display-ID-prefixed names. `--dry-run` previews number assignments and checks collisions, but does not report apply-time renames. It reads the local `origin/dev` tracking ref and does not fetch it

Usage: forgeplan ci-assign-id [OPTIONS]

Options:
      --json-version <VERSION>  Select the machine-output wire version
      --pr <PR>                 Optional PR number included in the report and suggested commit message [default: 0]
      --repo <REPO>             Repo slug "owner/name" (informational). Default: detect from origin
      --base <BASE>             Git ref used to seed assigned-number counters [default: origin/dev]
      --head <HEAD>             Git ref recorded in the report; does not select the checkout [default: HEAD]
      --workspace <WORKSPACE>   Workspace root. Default: cwd
      --dry-run                 Preview number assignments and check collisions without reporting apply-time renames. Uses local --base for numbering and local origin/dev for collision checks when present
      --auto-suffix             Compatibility flag; does not suggest suffixes or resolve collisions
      --json                    Emit machine-readable JSON to stdout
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
