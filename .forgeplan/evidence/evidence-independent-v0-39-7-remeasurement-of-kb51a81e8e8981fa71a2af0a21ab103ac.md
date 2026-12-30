---
assigned_number: 242
author: null
created: 2026-12-30
depth: tactical
id: EVID-242
kind: evidence
links:
- target: ADR-008
  relation: informs
- target: EPIC-006
  relation: informs
parent_epic: null
predicted_number: 242
slug: evidence-independent-v0-39-7-remeasurement-of-kb51a81e8e8981fa71a2af0a21ab103ac
status: draft
tags: []
title: Independent v0.39.7 remeasurement of brownfield scope and ADR-008 acceptance evidence
updated: 2026-12-30
valid_until: null
---

---
assigned_number: 242
created: 2026-12-30
predicted_number: 242
slug: evidence-independent-v0-39-7-remeasurement-of-kb51a81e8e8981fa71a2af0a21ab103ac
updated: 2026-12-30
---

# Independent v0.39.7 remeasurement of brownfield scope and ADR-008 acceptance evidence

Historical pointer: EVID-085. This is a new evidence record, not a change to the original.

## Structured Fields

verdict: weakens
congruence_level: 2
evidence_type: audit

## Measurement

Independent read-only review on 2026-12-30 by `openai-codex/gpt-6.2-sol`. Target: ForgePlan v0.39.7, commit `60e1a7dda3abb48c8f462b7acd680a4bf3fb814c` (merge PR #640; version in `Cargo.toml:10`). The question was whether the original EVID-085 can still support ADR-008 and EPIC-006 as written, and which of ADR-008 E1–E6 are evidenced. I compared the evidence requirements, status and link frontmatter, tree contents, and the relevant CLI/MCP source and test assertions at that commit. I inspected the historical Shape tree separately and traced the scope change to merge commits. References without a separate pin refer to the target commit. Historical test counts, validation claims and timings are not fresh measurements. The earlier Shape397 report was a lead, not a basis for a pass.

## Result

### Shape and ownership

- **Historical Shape exists; Phase 0 completion does not transfer.** The original six were **PRD-059 through PRD-064**, not PRD-058 through PRD-064. PRD-058 is the prior scan-import fix, merged in [PR #199](https://github.com/ForgePlan/forgeplan/pull/199) at `a9b951e3ac2065fef8ee80bfadf5bf339f7ef096` and `active` at the target. At the historical [PR #200](https://github.com/ForgePlan/forgeplan/pull/200) head `33d1bd1e1cc141afdc9bc101dfc53180dd8d7545`, all six child PRDs and EVID-079 exist as drafts. That head is not an ancestor of the audited commit; none of those seven files is in the audited tree. The prior report attributes a validation pass with SHOULD warnings to PR #200; this audit verified the trees and ancestry, not a validation run or activation of those drafts. EPIC-006:94–97,132–141 retains the original Phase 0 requirement and a historical 0/7 progress row; ADR-008:133–141,201–206 retains open closure checkboxes. Neither a historical draft set nor the two active parents proves the whole Phase 0 requirement was met at the target.
- **EPIC-007 took over parts of PRD-059/060/062.** [PR #204](https://github.com/ForgePlan/forgeplan/pull/204), merge `7d16f306b7d1f658360fa8b73e84822bf6368407`, records the pivot: PRD-059 discovery/migration → PRD-065 playbook runtime and PRD-066 ingest engine; PRD-060 self-description/manifest → PRD-067 detection and hints; PRD-062 init/installer → PRD-067 and PRD-069 agent-side distribution. PRD-065/066/067 are `active`; PRD-069 is `draft`. PRD-067 expressly excludes auto-install and does not discharge actual MCP description injection. EVID-081 § Spike-1 reports historical analysis of C4 output for ADR-009; this is evidence for the pivot's feasibility, not Obsidian migration or cross-harness installation. Target ADR-009 and EPIC-007 remain `active`. Draft ADR-019 proposes a different orchestration split and explicitly calls for superseding ADR-009; it is not an operative supersession.
- **EPIC-008 took over part, not all, of PRD-064.** [PR #208](https://github.com/ForgePlan/forgeplan/pull/208), merge `5718fdeb8b37eb10dc14448e9ba11c65ec91581b`, records `kb` → `glossary` + `domain-model` and `postmortem` → `use-case` + `invariant` + `hypothesis`; `runbook`, `retrospective`, `meeting` remain optional (EPIC-008:99–104). PRD-064 also proposed new relations; the change of scope does not prove those relations shipped (`crates/forgeplan-core/src/artifact/types.rs:632–640` lists the five existing typed relations). EPIC-008 remains `active`.
- **EPIC-006 retained two directions, not two live PRDs.** PRD-061 narrows to a `brownfield-docs-pack` consuming the runtime; the tracked reference playbook is not the shipped pack or a working migration. PRD-063 remains intended ForgePlan lifecycle work (`completed`/`archived` and bidirectional supersede/deprecate). The canonical artifact `Status` enum at `crates/forgeplan-core/src/artifact/types.rs:622–630` does not include `completed` or `archived`; an existing `supersede` function is not evidence that the combined retained contract landed. These are scope reallocations recorded in prose, not formal `supersedes` transitions for missing child artifacts, and not wholesale completion or supersession of Phases 1–4 (EPIC-006:16–36).

### ADR-008 E1–E6 at the audited revision

| Requirement | What still holds | Gap / closure check |
|---|---|---|
| **E1: 44-file Obsidian vault migration, zero data loss** | Partial foundation. PRD-058/EVID-078 document the scan-import repairs; the target contains scan status mapping (`accepted` → `active`) and its focused tests (`crates/forgeplan-core/src/scan/status_map.rs:54,99–101`, `scan/import.rs:3039–3046`). `init --scan` can route to import (`crates/forgeplan-cli/src/commands/init.rs:135–159`), and an integration test creates an empty `.obsidian/` directory and checks for a recommendation, not migration (`tests/integration_phase6_init.rs:90–101` under the CLI crate). EVID-089 reports historical runtime and ingest checks on Phase 5, introduced in `7da02009666a52852b1f77febf4eb02226d1f1ce` and merged via PR #217 (`4e139e5d7110835302a9399ff6e0ac0c5adc3990`); the tracked marketplace mapping at the target is C4, not docs-to-forge. | **Open, H12.** The expected `tests/fixtures/obsidian-vault-44/` is absent from the target and PROB-044:105,117–121 / EVID-134:65,72–74 retain H12. `marketplace/playbooks/brownfield-docs.yaml:9–41,119–132` is a reference example with no shipped miner/mapping. The source dispatcher either emits a human trace and returns a declared path or requests machine handoff; neither executes the skill or proves a manifest exists (`crates/forgeplan-core/src/playbook/dispatch/skill_dispatcher.rs:67–103`; see PROB-050 A-23). Obtain the original fixture in an authorized/anonymized form, or formally amend the exact-input criterion before using a substitute. Run the approved migration path and check all expected ADRs through `forgeplan get`, bodies, resolved wikilink edges, source dates as `created_at`, status mapping and post-`reindex` survival; include vocabulary cases from EPIC-006:83–91. |
| **E2: Actual, idempotent install in three harnesses** | Detection, hints and agent-side distribution drafts exist. PRD-067 §§ Non-goals/AC-6 defines recommendation, not installation. `marketplace/playbooks/brownfield-docs.yaml:27–41,119–128` explicitly marks the `forgeplan skill install brownfield-docs-pack` hint as historical; the audited CLI has no `skill` subcommand and the pack is absent from the tracked marketplace. Neither `plugins doctor` nor MCP server installation is `skill doctor` or skill installation. | **Open, H5.** PRD-069 AC-5/FR-5 and PROB-044:105–119 / EVID-134:58,74 leave same-context cross-harness proof outstanding. On an isolated three-marker workspace, exercise the implemented/approved command with consent. Assert correct Claude Code, Cursor and Windsurf paths and bytes 3/3, doctor detection, and no drift on reruns (original EPIC goal: five). Also verify no writes before consent and protection of user edits under the ADR's derived-copy policy. |
| **E3: `project.context` in MCP `forgeplan_new` description** | Static source contradicts carrying forward even the original configuration claim as proof of the delivered behavior. The target initializes `Self::tool_router()` (`crates/forgeplan-mcp/src/server.rs:1047`), defines `forgeplan_new` with a literal descriptor (`:4047`), and returns `self.tool_router.list_all()` at `:14512–14519` without a workspace context overlay. Searches of the product source did not substantiate the original config-field claim as a working path. Context-aware recommendations and hints on responses are distinct interfaces. | **Not implemented on the inspected MCP path.** For closure, test MCP stdio `tools/list` with an unmistakable `project.context` value and a no-context control, assert presence only in the populated case and unchanged argument schema. Verify project isolation and the EPIC's 4 KB cap before claiming its broader goal; the separate reliability target (≥2× reduction in rule violations) requires its own comparison. No live MCP handshake was run here. |
| **E4: Unchanged 1405/1405 baseline and opt-in compatibility** | EVID-080 reports 1405/1405 on the unrelated PROB-041 dotenv fix branch (record introduced at `865bddec65fe0bd2c6dce950db110af52ce31504`, merged by PR #201 at `028d7310bc89c50972ea9d71c5caa86d371a79f4`). EVID-083 separately reports “1076 + 100+” on PRD-070 CLI parity (record introduced at `8caa70df957db55ba9e95109ac732ac46b37be18`). These are different historical measurements; the introducing commits do not independently identify exact tested binaries. | **Open; literal flag absent.** The current `Init` declaration (`crates/forgeplan-cli/src/main.rs:109–137`) exposes `--scan`, not `--from-brownfield`. Compare the identifiable baseline tests and default CLI contract against a SHA-pinned baseline and target, with unchanged test cases plus legacy exit status and output comparisons; record exact runner, features, and results. If `--scan`/playbooks replace the original opt-in contract, amend the obligation explicitly rather than treating the newer interface or a green suite total as an equivalence proof. |
| **E5: Byte-identical stdout with hints enabled and `FORGEPLAN_HINTS=0`** | The old “pending implementation” is stale for recommendations. EVID-091 reports AC closure in Phase 6 (record introduced at `204037a37532458980c30b60dc880e97b45ff8f9`, PR #219 merge `46f392a0b127f9129d5ef95f8ad31c71cc2c90d7`). Target source guards recommendation stderr by the env/TTY settings (`init.rs:994–1025`). The target's `integration_phase6_init.rs:122–136` checks only that two strings are absent from stderr; it does not compare stdout. On the noninteractive path an unconditional `print!` emits a separate PRD-071 `Next:` hint to stdout (`init.rs:159–165`, `crates/forgeplan-core/src/hints.rs:73–82`). This is static counterevidence to the broader ADR promises of stderr-only hints and a global disable switch, but it does not on its own prove the paired stdout bytes differ: the unconditional line can appear in both cases. | **Partial, not a runtime pass.** Run the same command with byte-stable, equivalent fresh inputs and hints forced on (`1`) vs `0`; separate the streams, verify that recommendations actually occur in the enabled control, assert expected disable behavior, and compare stdout and exit codes. Cover `init` and the EPIC's `new prd` scripting case. Reconcile text-mode `Next:` behavior with the ADR explicitly; test JSON separately rather than treating JSON isolation as proof of text-mode parity. |
| **E6: `<30 s` on the same vault, including discovery and dialogue skeleton** | No matching benchmark in the inspected sources. The named `init --from-brownfield` entry point is not in the target argument declaration; the available recommendation or `--scan` flow is not evidence of running discovery plus dialogue. | **Open, depends on H12 and an implemented or formally substituted entry point.** Time the complete matching workflow on a pinned binary and the E1 fixture; report hardware, cold/warm conditions, duration and exit status, and verify both discovery and dialogue actually ran before comparing to the strict `<30 s` threshold. |

### Additional retained gaps and adverse evidence

- The original ADR/EPIC closeout requires a versioned `agent-manifest`, `docs/schemas/agent-manifest.schema.json`, the published `docs/operations/BROWNFIELD-MIGRATION.ru.md`, scan-import deprecation with a migration path, and a passing skill-doctor check. The audited tree has the brownfield orchestration handoff, not those two promised files; the public source search did not identify that manifest command. Historical design references and competing proposed CapabilityManifest work in `docs/vnext/engineering-contract-layer/_audit/01-AUDIT-BRIEF.md:35` are not completion. Track or explicitly retire these obligations with the parent decision. The original EPIC's wider seven-harness, performance, semantic coverage, and atomic reciprocal lifecycle goals are historical scope under its own disclaimer (`EPIC-006:36,57–64`), not proven by a narrower pivot. The disposition of any obligation that still appears normative in ADR-008 is a decision for its owners, not an implied waiver.
- Original EVID-085 is still marked `active` in file frontmatter but expired on `2026-10-27`. Its `0.9` / `0.8` scores and blind-spot resolution are historical author claims, not confirmed for v0.39.7. EVID-204 § Findings item 3 is a *draft* reporting the historical 2026-10-28 pilot `health` result of `R_eff=0.10` for both parents. It is not a new measurement, nor a test of the audited release. The release workflow requires zero blind spots, zero stale findings and no phase-mismatch advisories (`docs/methodology/release-workflow.md:24–25`); this audit does not establish those conditions.

## Interpretation

The scope reduction and its working foundations are real. The original blanket support is not: there is no same-context E1–E6 closure, some required surfaces are absent, and the published brownfield playbook is a reference. `weakens` applies to the strength of the retained evidence and release-readiness implication, not to the existence of the pivot or the usefulness of the shipped components. CL2 fits: scope and static contracts are directly checked at the target, but they are indirect evidence of operational outcomes, and the relevant earlier test records exercise different revisions or narrower contracts. Not a basis to extend the old expiry date unchanged, mark a release green, or silently waive outstanding requirements.

## Limitations

These limitations apply to the measurement, not to the subsequent authorized draft-recording and schema-validation operations in the policy worktree.

No Cargo, builds, CLI/MCP functional runs, providers, scoring, health, timing, worktree writes or artifact mutations. Git objects were read without checking out another revision. Reproduce the static findings with `git ls-tree -r --name-only <pin>` for the target and historical Shape head, `git merge-base --is-ancestor <shape-head> <target>` (exit 1 observed), `git show <pin>:<path>` for the cited paths, and `git grep -n <pattern> <pin> -- crates marketplace docs` for the public contracts. Absence of the 44-file fixture in Git says nothing about whether an authorized external copy exists. H12 and H5 must remain unresolved; both are explicitly tracked and cannot be closed by substitution or prose. E1–E6 are not certified; E5 has a verified partial implementation and E3/E6 have specific static blockers. Fresh authorized tests or an explicit parent decision to replace an original acceptance contract are needed where noted. Fresh `forgeplan health` on the actual release state would be separate evidence.

## Related Artifacts

**Formal links to preserve:** `informs ADR-008`; `informs EPIC-006`. These are the only formal outgoing links in EVID-085 frontmatter. ADR-009, EPIC-007, and EPIC-008 were prose references in the original evidence, not additional formal targets. Other consulted references are PRD-058/065/066/067/069, PROB-044, PROB-050, EVID-078/080/081/083/089/091/134/204, and the named commits above.