---
title: forgeplan_unlink
description: "forgeplan_unlink — full MCP profile"
---

## Input parameters

The table and JSON Schema below come from the live server. They describe the call contract, not availability on every layout or without a required plugin.

For MCP `forgeplan_unlink`, `relation` accepts only `informs`, `based_on`, `supersedes`, `contradicts`, and `refines`. The CLI accepts six additional relation kinds (`supports`, `demonstrates`, `covers`, `triangulates`, `references`, and `belongs_to`); use the CLI to remove those relations.

<!-- forgeplan-runtime:start -->
## Captured tools/list

Source: `forgeplan 0.39.6`, `tools/list`, profile `full`.

Remove a relation between two artifacts. MCP accepts only `informs`, `based_on`, `supersedes`, `contradicts`, and `refines`; use the CLI to remove other relation kinds. Issue #286.

### Input parameters

| Name | Required | Type | Description |
|---|---|---|---|
| `relation` | no | RelationKind | Relationship type to remove (default: informs). MCP accepts only<br>informs, based_on, supersedes, contradicts, and refines; use the CLI<br>to unlink other relation kinds. |
| `source` | yes | string | Source artifact ID |
| `target` | yes | string | Target artifact ID |
| `workspace` | no | string \| null | Optional explicit workspace directory for this call. When set, the MCP<br>server resolves the `.forgeplan/` projection from this path instead of<br>the server's startup CWD. Use this when the calling agent is running<br>in a git worktree separate from the MCP server's launch directory.<br>PRD-078 / ADR-015. Accepts an absolute or tilde-expanded path. |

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

## Examples

- [MCP setup and workspace scope](/docs/guides/mcp-setup/)
- [Constellation walkthrough and handle sequence](/docs/guides/constellation/)

## See also

- [MCP reference](/docs/mcp/)
- [Constellation reference](/docs/reference/constellation/)
