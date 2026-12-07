# F10 evaluation — local, federated and ContextPack

The fixed thirty tasks in `corpus/tasks.yaml` compare local CLI reads,
federated reads and ContextPack. The runner measures required-content recall,
reference noise, source attribution, payload bytes, latency p50/p95 and the
first useful source. A runner or a successful build is not a passing evaluation.

## Run

Use Python 3.9+, PyYAML and a built Forgeplan binary. Local semantic comparisons
also require `semantic-search` and a complete existing BGE-M3 cache; downloads
are disabled. `--mode pack` and `--mode federated` use Git objects without
building indexes or loading embeddings.

```bash
python3 -m unittest discover -s eval -p test_run_eval.py -v
python3 eval/run_eval.py --binary /absolute/path/to/forgeplan --out /tmp/f10-results
python3 eval/run_eval.py --mode pack --binary /absolute/path/to/forgeplan --out /tmp/f10-pack
```

`--mode local|federated|pack|all` selects modes. `--repeats` accepts 2–10
passes, default 2. The first pass and repeats use fresh CLI processes; the OS
page cache is not purged. These are not controlled cold-cache measurements.
The task definitions and their original budgets are not rewritten to fit a
particular implementation.

По умолчанию создаются новые Git-коммиты; режим записывается как `fresh` и не
является повторением исторического прогона. Опция `--frozen-fixture` выбирает
EVID-217 C12 и проверяет SHA-256 исходных задач и всех 26 файлов по манифесту
в `frozen_fixture.py`. Например:

```bash
python3 eval/run_eval.py --frozen-fixture --binary /absolute/path/to/forgeplan --out /tmp/f10-c12
```

Во временных изолированных Git-репозиториях она восстанавливает точные объекты
коммитов `748cea807fcead69fdc397a2a66ada173f10bacb` и
`11381e3d023d5b0682472676ba0a06eaad48bdbd`. До запросов runner проверяет
деревья, файлы и все составляющие версии в новом snapshot lock. При несовпадении
прогон останавливается. Реальные пути и идентификаторы источников относятся к
новому временному каталогу, а не подменяются историческими. Метаданные и строки
результата отмечены `evid-217-c12-frozen`; новый snapshot ID может отличаться.
Старые lock-файлы, индексы, кэш и состояние окружения не восстановлены, поэтому
этот режим фиксирует исторический вектор входов, а не воспроизводит окружение.
Для frozen-режима runner читает задачи один раз: проверенный digest относится
к тем же байтам, которые разбираются и указываются в метаданных. Публичный
путь источника скрыт как `.`; runner сопоставляет source ID и ключ версии с
проверенным приватным lock-файлом и новым fixture, не со старым каталогом.

До запуска кандидата проверяются frozen-входы. Даже вызов `--version` выполняется
из временного corpus с частными HOME и XDG_CONFIG_HOME, без унаследованных
Git-настроек; Git fixture использует то же частное расположение конфигурации.

Use `--keep-fixture` to retain the private temporary Git repositories, indexes
and HOME after the run. The metadata records `fixture_root` and whether it was
retained, so a reviewer can inspect the exact snapshot without rebuilding its
embeddings. The default still removes temporary fixtures; no original project
or global registry is reused. Retention does not make a failed run successful.

`first_useful_ms` sums CLI subprocess runtimes through the response containing
the first useful source. It excludes later pages and evaluator overhead; it is
not a streaming first-token measurement. Aggregates also report the number of
tasks for which that timing is available.

## Isolation and version checks

The runner copies only canonical Markdown and configuration into temporary
workspaces. For local mode it calls `forgeplan setup --semantic` once per
workspace with a private HOME; a nonzero exit stops before snapshot and queries.
Pack-only and federated-only modes do not run semantic setup. Canonical bytes
and frozen Git pins are checked after setup.

The runner strips inherited `FORGEPLAN_*` variables and uses the launcher's
`$HOME/.forgeplan/models` as its model cache. For an offline run, point that
path in a disposable launcher HOME at a prepared cache overlay; its large model
blobs can be symlinks to the existing read-only cache, without copying them.
Preflight requires the BGE-M3 revision and all five nonempty model files;
the runner hashes the cached snapshot inventory before and after local runs.
`HF_HUB_OFFLINE=1` is set, but setup can attempt model acquisition after a
verification failure: independently enforce a network-denial and model-repo
write fence for the run. A cache miss or setup failure is not a passing result.

Federated and pack requests explicitly name one recorded Git snapshot. Setup
compares every local fixture Markdown file against its pinned Git object.
Canonical fixture hashes are checked around every candidate invocation,
including each local leg and pack page. Local mode reads those same unchanged
bytes. Returned federated source ids and revision keys must match the snapshot
lockfile, not merely a generation receipt.
Ambiguous snapshot gets expose only source IDs and relative paths. The runner
matches each claimant to its validated snapshot source and Git-verified file,
including its artifact identity; a stale snapshot or invalid claimant fails.
This does not imply an atomic snapshot across independent projects.

## What is measured

Each JSONL row includes raw stdout/stderr as base64, decoded text, arguments,
cwd, exit code and latency for every query. A timeout kills the isolated process
group, persists its partial failing row and stops the run. The summary records
binary and task SHA-256 hashes, fixture hashes, the snapshot lockfile and
aggregate measurements.

- Only returned evidence counts toward `must_include` and `must_not_include`.
  An echoed question, an omission entry or a missing-target diagnostic is not
  evidence that a requirement was retrieved.
  Named artifact requirements additionally require a source-qualified matching
  hit or unit; historical substring recall is retained separately.
  The frozen ID-only requirements establish named-source delivery, not that
  every policy condition or exception in those artifacts was delivered.
- Search scoring uses actual returned keys/titles and local sections. It does
  not silently fetch full bodies to improve recall. A federated ambiguity
  response counts its returned artifact key as identity evidence, not as body
  content. Full-body context remains a separate cost from a search result.
- Wrong references and wrong-source hits measure relevance noise against the
  frozen task expectations. Declared contextual links can legitimately add
  material beyond that narrow expected set; inspect those rows rather than
  relabeling every extra reference as a boundary violation.
- A source-boundary violation includes an unattributed hit or a key attributed
  to a workspace that does not contain it. Version substitutions are separate.
- ContextPack requests the standard JSON v2 envelope and follows its cursor
  with unchanged inputs. Whole-document units are checked against pinned body
  bytes, source identities and declared graph relations. The full raw envelope,
  including its final newline, is charged against the original budget.
- Source, traversal and page completeness remain separate. An unresolved
  declared relation is reported as incomplete traversal, not silently resolved
  across sources or automatically treated as a malformed response.
  A typed `insufficient_budget` refusal is honest but is not delivery. The
  original small task budgets are not changed to avoid such refusals.

The runner exits nonzero on a detected violation, execution error, budget
refusal or missing required content. Reports retain those categories separately. Passing these
thirty tasks does not establish every adversarial scenario, external adapter
round-trip equivalence (F11), release-binary compatibility or release readiness.

## Corpus

`corpus/ws-a` describes drain-queue reliability; `corpus/ws-b` describes billing.
Only their canonical fixture files are tracked. Runtime stores and Git state are
temporary. `fed_query` and `pack_query` are existing frozen task-specific query
forms for the literal federated search and lexical pack respectively; they do
not represent semantic retrieval support in ContextPack.

## Optimized latency probe

Run the two Cargo commands in order against the same frozen tree. Use the
repository's pinned toolchain and retain each command's complete JSONL output
and exit status:

```bash
cargo build --locked --offline --profile dist -j 1 --no-default-features \
  -p forgeplan -p forgeplan-mcp --features forgeplan/semantic-search,forgeplan-mcp/semantic-search \
  --bin forgeplan --bin forgeplan-mcp --message-format=json-render-diagnostics
cargo build --locked --offline --profile dist -j 1 --no-default-features \
  -p forgeplan-core --features semantic-search --example embedding_latency_probe \
  --message-format=json-render-diagnostics
```

Selecting the example together with the binaries activates development
dependencies in Cargo's shared feature graph. `measure_incremental.py`
requires provenance schema 2: store the binaries' `cargo_argv`, `cargo_jsonl`
and `exit_code` in `candidate_build`, and the example's corresponding records
in `candidate_build.probe`. Both use the same source manifest, Cargo.lock and
compiler. Any `test-helpers` compiler record in either log invalidates the
run.
