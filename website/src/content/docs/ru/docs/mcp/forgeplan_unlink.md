---
title: forgeplan_unlink
description: "forgeplan_unlink — full MCP profile"
---

## Входные параметры

Таблица и JSON Schema ниже взяты из живого сервера. Они описывают контракт вызова, а не подтверждают доступность всех операций на любой раскладке или без требуемого плагина.

В MCP `forgeplan_unlink` параметр `relation` принимает только `informs`, `based_on`, `supersedes`, `contradicts` и `refines`. CLI принимает ещё шесть типов связи (`supports`, `demonstrates`, `covers`, `triangulates`, `references` и `belongs_to`); чтобы снять связи этих типов, используйте CLI.

<!-- forgeplan-runtime:start -->
## Снимок tools/list

Источник: `forgeplan 0.39.6`, `tools/list`, профиль `full`.

Remove a relation between two artifacts. MCP accepts only `informs`, `based_on`, `supersedes`, `contradicts`, and `refines`; use the CLI to remove other relation kinds. Issue #286.

### Входные параметры

| Имя | Обязателен | Тип | Описание |
|---|---|---|---|
| `relation` | нет | RelationKind | Relationship type to remove (default: informs). MCP accepts only<br>informs, based_on, supersedes, contradicts, and refines; use the CLI<br>to unlink other relation kinds. |
| `source` | да | string | Source artifact ID |
| `target` | да | string | Target artifact ID |
| `workspace` | нет | string \| null | Optional explicit workspace directory for this call. When set, the MCP<br>server resolves the `.forgeplan/` projection from this path instead of<br>the server's startup CWD. Use this when the calling agent is running<br>in a git worktree separate from the MCP server's launch directory.<br>PRD-078 / ADR-015. Accepts an absolute or tilde-expanded path. |

<details>
<summary>JSON Schema</summary>

```json
{
  "$defs": {
    "RelationKind": {
      "enum": [
        "informs",
        "based_on",
        "supersedes",
        "contradicts",
        "refines"
      ],
      "type": "string"
    }
  },
  "$schema": "https://json-schema.org/draft/2020-12/schema",
  "properties": {
    "relation": {
      "$ref": "#/$defs/RelationKind",
      "description": "Relationship type to remove (default: informs). MCP accepts only\ninforms, based_on, supersedes, contradicts, and refines; use the CLI\nto unlink other relation kinds."
    },
    "source": {
      "description": "Source artifact ID",
      "type": "string"
    },
    "target": {
      "description": "Target artifact ID",
      "type": "string"
    },
    "workspace": {
      "default": null,
      "description": "Optional explicit workspace directory for this call. When set, the MCP\nserver resolves the `.forgeplan/` projection from this path instead of\nthe server's startup CWD. Use this when the calling agent is running\nin a git worktree separate from the MCP server's launch directory.\nPRD-078 / ADR-015. Accepts an absolute or tilde-expanded path.",
      "type": [
        "string",
        "null"
      ]
    }
  },
  "required": [
    "source",
    "target"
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
