---
title: "forgeplan ci-assign-id"
description: "Preview artifact number assignment from local Git refs. Applying the CLI command can update frontmatter and rename files."
---

## Usage

The manually triggered GitHub workflow only previews assignments. It does not update artifact files or push commits.

This help was captured from a preview-branch build reporting version `0.39.4`; it is not a claim that v0.39.4 has been published.

<!-- forgeplan-runtime:start -->
## Captured CLI help

Source: `forgeplan 0.39.4`, `forgeplan ci-assign-id --help`.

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

## Examples

- [Reproducible Constellation walkthrough](/docs/guides/constellation/)
- [Artifact quick start](/docs/getting-started/quick-start/)

## See also

- [CLI reference](/docs/cli/)
- [Constellation reference](/docs/reference/constellation/)
