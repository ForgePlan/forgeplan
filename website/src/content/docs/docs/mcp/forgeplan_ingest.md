---
title: forgeplan_ingest
description: "forgeplan_ingest — full MCP profile"
---

## Input parameters

The table and JSON Schema below come from the live server. They describe the call contract, not availability on every layout or without a required plugin.

Implementation limit in this snapshot: the MCP handler accepts only existing regular files under allowed roots and within size limits. It does not read or parse either file or run the ingest engine, even when `dry_run: true`; it returns `wave3_status: "planned"` with empty `drafts`, `skipped`, and `errors`. `dry_run` and `update` are echoed only and do not control execution or updates. Use the CLI for ingest execution. These flags may be omitted but do not accept JSON `null`.

<!-- forgeplan-runtime:start -->
## Captured tools/list

Source: `forgeplan 0.39.6`, `tools/list`, profile `full`.

Validate that the mapping and source are regular files under allowed roots and within size limits, then return a `planned` response with empty `drafts`, `skipped`, and `errors`. MCP does not read or parse the files or run the ingest engine, even when `dry_run: true`; `dry_run` and `update` are echoed only. Use `forgeplan ingest` in the CLI for execution. PRD-066 AC-1.

### Input parameters

| Name | Required | Type | Description |
|---|---|---|---|
| `dry_run` | no | boolean | Echoed in the planned response only; MCP does not run the ingest<br>engine, even when this is true. Use the CLI to execute an ingest. |
| `mapping` | yes | string | Path to an existing regular mapping file under an allowed root.<br>MCP validates its path and size but does not read or parse it. |
| `source` | yes | string | Path to an existing regular source file under an allowed root.<br>Directories are not accepted; MCP validates the path and size only. |
| `update` | no | boolean | Echoed in the planned response only; MCP does not update artifacts. |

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

## Examples

- [MCP setup and workspace scope](/docs/guides/mcp-setup/)
- [Constellation walkthrough and handle sequence](/docs/guides/constellation/)

## See also

- [MCP reference](/docs/mcp/)
- [Constellation reference](/docs/reference/constellation/)
