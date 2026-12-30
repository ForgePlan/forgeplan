---
title: forgeplan_ingest
description: "forgeplan_ingest — full MCP profile"
---

## Входные параметры

Таблица и JSON Schema ниже взяты из живого сервера. Они описывают контракт вызова, а не подтверждают доступность всех операций на любой раскладке или без требуемого плагина.

Ограничение этой реализации: MCP принимает только существующие обычные файлы в разрешённых корнях и в пределах лимитов размера. Он не читает и не разбирает файлы и не запускает ingest engine даже при `dry_run: true`; ответ имеет `wave3_status: "planned"` и пустые `drafts`, `skipped` и `errors`. `dry_run` и `update` только повторяются в ответе и не управляют выполнением или обновлением. Для выполнения ingest используйте CLI. Флаги можно опустить, но нельзя передать как JSON `null`.

<!-- forgeplan-runtime:start -->
## Снимок tools/list

Источник: `forgeplan 0.39.6`, `tools/list`, профиль `full`.

Validate that the mapping and source are regular files under allowed roots and within size limits, then return a `planned` response with empty `drafts`, `skipped`, and `errors`. MCP does not read or parse the files or run the ingest engine, even when `dry_run: true`; `dry_run` and `update` are echoed only. Use `forgeplan ingest` in the CLI for execution. PRD-066 AC-1.

### Входные параметры

| Имя | Обязателен | Тип | Описание |
|---|---|---|---|
| `dry_run` | нет | boolean | Echoed in the planned response only; MCP does not run the ingest<br>engine, even when this is true. Use the CLI to execute an ingest. |
| `mapping` | да | string | Path to an existing regular mapping file under an allowed root.<br>MCP validates its path and size but does not read or parse it. |
| `source` | да | string | Path to an existing regular source file under an allowed root.<br>Directories are not accepted; MCP validates the path and size only. |
| `update` | нет | boolean | Echoed in the planned response only; MCP does not update artifacts. |

<details>
<summary>JSON Schema</summary>

```json
{
  "$schema": "https://json-schema.org/draft/2020-12/schema",
  "properties": {
    "dry_run": {
      "default": true,
      "description": "Echoed in the planned response only; MCP does not run the ingest\nengine, even when this is true. Use the CLI to execute an ingest.",
      "type": "boolean"
    },
    "mapping": {
      "description": "Path to an existing regular mapping file under an allowed root.\nMCP validates its path and size but does not read or parse it.",
      "type": "string"
    },
    "source": {
      "description": "Path to an existing regular source file under an allowed root.\nDirectories are not accepted; MCP validates the path and size only.",
      "type": "string"
    },
    "update": {
      "default": false,
      "description": "Echoed in the planned response only; MCP does not update artifacts.",
      "type": "boolean"
    }
  },
  "required": [
    "mapping",
    "source"
  ],
  "type": "object"
}
```

</details>
<!-- forgeplan-runtime:end -->

## Примеры

- [Настройка MCP и область workspace](/ru/docs/guides/mcp-setup/)
- [Сценарий Constellation и последовательность handles](/ru/docs/guides/constellation/)

## См. также

- [MCP reference](/ru/docs/mcp/)
- [Constellation reference](/ru/docs/reference/constellation/)
