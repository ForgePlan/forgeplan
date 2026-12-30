---
assigned_number: 241
author: null
created: 2026-12-30
depth: tactical
id: EVID-241
kind: evidence
links:
- target: PROB-106
  relation: informs
parent_epic: null
predicted_number: 241
slug: evidence-ci-verifies-codex-only-local-cli-kb0e7acf60ec80d8b52f47e2081a77acf
status: draft
tags: []
title: CI verifies Codex-only local CLI reasoning effort forwarding
updated: 2026-12-30
valid_until: null
---

---
assigned_number: 241
created: 2026-12-30
predicted_number: 241
slug: evidence-ci-verifies-codex-only-local-cli-kb0e7acf60ec80d8b52f47e2081a77acf
updated: 2026-12-30
---

## Structured Fields

evidence_type: test
verdict: supports
congruence_level: 3

## Measurement

**Claim tested:** In the inspected ForgePlan implementation, `llm.effort` changes the subprocess argument vector (argv) for `codex-cli` but not for `devin-cli`, `gemini-cli`, or `cursor-agent`. An omitted or YAML-null effort adds no arguments. This is a baseline observation for PROB-106, not a claim about a new code delta.

**Source and execution provenance:** Independently inspected `60e1a7dda3abb48c8f462b7acd680a4bf3fb814c` in the supplied read-only snapshot. `git rev-parse '60e1a7dd^{tree}' '3632dbba^{tree}'` returned `43a4e5c7e3b852e474857d118983c651f6ac081d` for both. The recorded ForgePlan/forgeplan GitHub Actions Tests job [163137135450](https://api.github.com/repos/ForgePlan/forgeplan/actions/jobs/163137135450) was inspected from its [job log](https://api.github.com/repos/ForgePlan/forgeplan/actions/jobs/163137135450/logs) (1,203,446 bytes; SHA-256 `a345579746c695013b5f532ce13ae9f98d4745992d6572dab33416f1f289217e`). The log reports PR head `3632dbba79926cee7e4f2bca6a8950f7f2a207f4` merged into `75c650f50b5b476d412850779d5c9f83d8f41737`, with the CI runner actually checking out synthetic merge `fda110c59017c6e12e24d98ea838368aa79dd9bb` (lines 135–138). The independent verifier confirmed tree equality between the inspected revision and PR head locally. The main agent separately queried GitHub with `gh api repos/ForgePlan/forgeplan/git/commits/fda110c59017c6e12e24d98ea838368aa79dd9bb --jq '[.sha,.tree.sha]'`; the result was `["fda110c59017c6e12e24d98ea838368aa79dd9bb","43a4e5c7e3b852e474857d118983c651f6ac081d"]`, confirming that the actual CI merge checkout also has that tree.

The job ran `cargo nextest run --workspace --all-targets --no-fail-fast` (log 564–565), default profile, nextest run ID `ab080e78-50aa-4a7b-8a86-3347476e014d` (586). It subsequently ran `cargo test --workspace --doc` (6350–6351). The independent verifier read the source with `git show 60e1a7dd:crates/forgeplan-core/src/llm/local_cli.rs` and `git show 60e1a7dd:crates/forgeplan-core/src/config/types.rs`, and inspected the recorded output; no local test or vendor command was run. Verifier model: `openai-codex/gpt-6.2-sol`. The `gpt-6.1-sol` and `model-1` strings below are test inputs, not executed models.

## Result

The tests recorded the following passes on 2026-12-30 UTC. All argv rows are `forgeplan-core llm::local_cli::tests`; the config row is `forgeplan-core config::types::integrity_tests`.

| Log line | Time (UTC) | Test | Result |
|---|---|---|---|
| 2489 | 08:39:28.1161172 | `optional_effort_preserves_legacy_config_and_null` | PASS (1902/5753) |
| 4390 | 08:39:55.0223097 | `codex_effort_is_independent_of_explicit_model_selection` | PASS (3803/5753) |
| 4392 | 08:39:55.0394091 | `effort_is_not_forwarded_to_other_local_providers` | PASS (3805/5753) |
| 4393 | 08:39:55.0399869 | `codex_effort_preserves_sandbox_model_output_and_stdin_arguments` | PASS (3806/5753) |
| 4397 | 08:39:55.0771338 | `model_validation_and_exact_profile_argv_are_closed` | PASS (3810/5753) |

Nextest: 5,753 run, 5,753 passed (4 slow), 14 skipped (line 6349). The separate doctest results were 5 passed, 0 failed, 4 ignored across the three crates (6371, 6386, 6393); doctests are not the proof of argv behavior.

| Config provider | Exact representative command as asserted (binary name supplied by adapter) | Comparison |
|---|---|---|
| `codex-cli` | `codex exec --ephemeral --sandbox read-only --skip-git-repo-check --ignore-user-config --ignore-rules --model gpt-6.1-sol --output-last-message /tmp/output -c 'model_reasoning_effort="high"' -` | With effort unset the `-c` pair is absent. Without explicit model selection the test checks all six effort values (`none`, `minimal`, `low`, `medium`, `high`, `xhigh`) and no `--model` pair. Configured `none` is a value, not absence. |
| `devin-cli` | `devin --sandbox --permission-mode auto --respect-workspace-trust false --prompt-file /tmp/prompt --model model-1 --print` | Byte-for-byte equal argument vectors for `Some(High)` and absent effort. |
| `gemini-cli` | `gemini --sandbox --approval-mode default --output-format json --model model-1 --prompt ""` | Same vectors for `Some(High)` and absent effort; `--prompt` is followed by one empty argument. |
| `cursor-agent` | `cursor-agent --print --mode ask --output-format json --sandbox enabled --trust --model model-1` | Same vectors for `Some(High)` and absent effort. |

The table is shell notation for argv, not a transcript of shell or vendor executions. For Codex, the inner double quotes are literal bytes in the single `model_reasoning_effort="high"` argument; the outer single quotes are shell notation. Test paths are fixtures.

## Interpretation

`local_cli.rs:53–69` maps the config providers to their binaries. `local_cli.rs:189–218` passes `config.effort` to `build_args` and gives the returned vector to `run_subprocess` through `SubprocessSpec.args`; environment construction has no effort input. `local_cli.rs:351–419` reads the effort only inside the Codex branch, after optional `--model`, before the stdin `-` marker. The non-Codex equality test exercises `High` versus absence once for each provider (`664–680`); the absence of a code path that uses effort in those branches supports the same conclusion for all configured effort values. `config/types.rs:308–310,1097–1109` establishes that absent and null both become `Option::None` and are omitted on serialization. The exact-profile test covers argv with `None` for each provider, including Codex's read-only profile.

These findings confirm the ForgePlan-side asymmetry described by PROB-106. They do not determine whether an upstream vendor provides its own flag, environment variable, config key, or model variant; whether any deployed binary accepts or honors the emitted Codex flag; which reasoning depth a vendor defaults to; or actual sandbox enforcement. No live provider or model was invoked for these assertions. This is not a fix, vendor-capability audit, or closure of PROB-106. Vendor-native controls and any change to the ForgePlan mappings remain outside this evidence.

## Congruence Level Justification

CL3 is limited to the ForgePlan repository-side argv contract: the job executes the named tests directly against the same adapter behavior, and the reviewed source is tree-identical to the PR head and synthetic checkout identified by the log. The tests directly compare constructed vectors and config decoding rather than inferring them from model output. This rating does not extend to upstream providers.

## Related Artifacts

| Artifact | Relation |
|---|---|
| PROB-106 | informs |