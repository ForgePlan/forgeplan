# Changelog

All notable changes to Forgeplan are documented here. Format extends
[Keep a Changelog](https://keepachangelog.com/) with a `### Internal`
section for engineering details (tests, refactoring, tooling) that do not
fit the six user-facing categories. Semver: `MAJOR.MINOR.PATCH` with
pre-1.0 minor bumps for breaking changes.

This file starts at v0.17.0. For prior releases, see git tags and the
corresponding sprint evidence under `.forgeplan/evidence/`.

## [Unreleased]

## [0.39.7] - 2026-12-30

### Fixed

- `remember` can allocate a new memory ID after importing supported historical slugless `mem-*` IDs, including digit-leading literal suffixes. Numeric IDs, ledger reservations, ambiguity checks, malformed input, and overflow handling remain enforced; existing records and relationships are preserved. ([#633](https://github.com/ForgePlan/forgeplan/issues/633), [PR #639](https://github.com/ForgePlan/forgeplan/pull/639))
- `claim` and `release` share the default CLI owner `cli-<version>` when `--agent` is omitted. A bare release removes a claim made with that same default, but does not remove a claim held by an explicitly named different owner. Explicit owner and force behavior remain unchanged; MCP defaults are not changed. ([#353](https://github.com/ForgePlan/forgeplan/issues/353), [PR #639](https://github.com/ForgePlan/forgeplan/pull/639))
- Requirement validation ignores matching text inside Markdown comments, fenced code, and inline code, including fences opened with longer backtick or tilde runs. ([#474](https://github.com/ForgePlan/forgeplan/issues/474), [PR #639](https://github.com/ForgePlan/forgeplan/pull/639))
- The pre-PR evidence hook evaluates the selected explicit `base..head` range and recognizes intentional PR references from trailers; example references do not count as evidence. ([#482](https://github.com/ForgePlan/forgeplan/issues/482), [PR #639](https://github.com/ForgePlan/forgeplan/pull/639))
- `health` and `anomalies` exclude EvidencePacks from inapplicable early phase-mismatch reports without hiding unreadable sidecars. ([#491](https://github.com/ForgePlan/forgeplan/issues/491), [PR #639](https://github.com/ForgePlan/forgeplan/pull/639))
- Validation of canonical links and aliases reports only confirmed omissions; ambiguous identities and incomplete reads are not treated as proof that a link is missing. ([#446](https://github.com/ForgePlan/forgeplan/issues/446), [PR #639](https://github.com/ForgePlan/forgeplan/pull/639))
- Configuration and Git helper paths tolerate unrelated non-Unicode environment entries. Git tests isolate inherited Git configuration and verify that the tested fetch is necessary. ([#454](https://github.com/ForgePlan/forgeplan/issues/454), [PR #639](https://github.com/ForgePlan/forgeplan/pull/639))

### Documentation

- MCP and CLI help clarify supported `unlink` relations, `ingest` planning behavior, and index recovery commands; the Constellation guide describes the `get` body contract accurately. ([#504](https://github.com/ForgePlan/forgeplan/issues/504), [#542](https://github.com/ForgePlan/forgeplan/issues/542), [PR #639](https://github.com/ForgePlan/forgeplan/pull/639))
- Corrected English and Russian guide examples and links, including the status of design recommendations, tutorial limits, and unverified performance claims. ([#543](https://github.com/ForgePlan/forgeplan/issues/543), [PR #639](https://github.com/ForgePlan/forgeplan/pull/639))
- Added npm aliases for content, translation, and link checks, with documented prerequisites and fail-fast sequencing. ([#505](https://github.com/ForgePlan/forgeplan/issues/505), [PR #639](https://github.com/ForgePlan/forgeplan/pull/639))

### Internal

- Reuses a successfully parsed tokenizer within a process only when the exact selected snapshot root and freshly computed hashes of all three tokenizer metadata files match. Cold CLI processes still parse the metadata; this does not increase the timeout.

### Security

- No alert remediation is claimed in this release. Website Dependabot alerts #142–#151 and Rust alert #3 remain open and scheduled for separate, validated dependency updates; see [the 2026-12-30 triage](docs/operations/dependabot-triage-2026-12-30.md).

## [0.39.6] - 2026-12-28

### Fixed

- The legacy writer rejects an invalid existing configuration before preparing identity or history storage; recovery remains possible when the configuration file is missing. ([#569](https://github.com/ForgePlan/forgeplan/issues/569), [PR #635](https://github.com/ForgePlan/forgeplan/pull/635))
- `doctor` uses a safe reason for Constellation checks. ([#587](https://github.com/ForgePlan/forgeplan/issues/587), [PR #636](https://github.com/ForgePlan/forgeplan/pull/636))

### Added

- The `ci-assign-id` workflow provides a manual, read-only assignment preview for the selected checkout; it does not write assignments. Automatic writing is not included in this release. ([#501](https://github.com/ForgePlan/forgeplan/issues/501), [#507](https://github.com/ForgePlan/forgeplan/issues/507), [PR #629](https://github.com/ForgePlan/forgeplan/pull/629); #502 remains separate).

### Security

- This patch does not change dependencies. Website Dependabot alerts #142–#151 (including two high `domutils` alerts) and the low Rust `lru` alert #3 remain open and are scheduled for separate, validated dependency updates.

## [0.39.5] - 2026-12-27

### Fixed

- Refresh the project index when a Git checkout changes HEAD. The checkout hook passes the actual previous commit, skips file checkout and unchanged HEAD, and leaves post-merge behavior unchanged. Re-run `forgeplan setup --skip-model --skip-alias` to upgrade an exact old generated hook. Custom hooks and symlinks are preserved. ([#539](https://github.com/ForgePlan/forgeplan/issues/539), [PR #628](https://github.com/ForgePlan/forgeplan/pull/628))
- `validate` and `review` no longer suggest activating an already-active Evidence pack. Their next actions use the artifact's resolved identity. ([#529](https://github.com/ForgePlan/forgeplan/issues/529), [PR #630](https://github.com/ForgePlan/forgeplan/pull/630))
- A refuting Evidence pack no longer gets advice to add fields it already has. Its trust score is unchanged. ([#488](https://github.com/ForgePlan/forgeplan/issues/488), PR #630)
- `coverage --backfill` explicitly rejects JSON reporting flags without changing artifacts. ([#584](https://github.com/ForgePlan/forgeplan/issues/584), PR #630)

### Documentation

- `playbook run --help` explains that shell permission does not replace confirmation. ([#503](https://github.com/ForgePlan/forgeplan/issues/503), PR #630)
- Correct the EPIC-004 Phase 3 diagram to point to SPEC-002. The artifact status and stored relationships did not change. ([#514](https://github.com/ForgePlan/forgeplan/issues/514), [PR #627](https://github.com/ForgePlan/forgeplan/pull/627))

### Security

- This patch does not change dependencies. Website Dependabot alerts #142–#151 (including two high `domutils` alerts) and the low Rust `lru` alert #3 remain open and are scheduled for separate, validated dependency updates.

## [0.39.4] - 2026-12-27

### Fixed

- `dispatch` keeps work with unresolved prerequisites out of parallel groups, including cycle members and self-dependencies. Independent work remains eligible. ([#622](https://github.com/ForgePlan/forgeplan/pull/622))
- `dispatch` defers overlapping work across worker groups without hiding a missing skill match. ([#548](https://github.com/ForgePlan/forgeplan/issues/548))
- `order` lists prerequisites before dependents. `blocked` preserves unresolved prerequisites for work omitted from ordering, and cycle omissions are not reported as ready. Stored relations, scoring, and lifecycle rules are unchanged. ([#549](https://github.com/ForgePlan/forgeplan/issues/549))
- Constellation MCP partial reads return available results with an explicit source failure when a required source is incomplete but unchanged. Strict reads still reject incomplete required coverage, and a real source change still expires the live scope. ([#558](https://github.com/ForgePlan/forgeplan/issues/558))

### Security

- This patch does not change dependencies. Dependabot alerts #145 (medium, `semver`), #146 (medium, `domutils`), #147 (high, `domutils`), and #142–#144 (medium, `css-what`) remain open and are scheduled for separate, validated website dependency updates.
- Dependabot alert #3 (low, `lru`) remains open in the Rust dependency graph and is scheduled for a separate validated update. This patch does not resolve it.

### Documentation and testing

- Corrected the skill installation guides: `forgeplan setup-skill` installs the bundled skill for Claude Code. The associated code fixes already shipped in 0.39.0. ([#561](https://github.com/ForgePlan/forgeplan/issues/561))
- On Unix, Rust acceptance tests create missing private JSON capture directories without changing existing permissions or the caller’s umask. Elsewhere, the directories are still created. ([#596](https://github.com/ForgePlan/forgeplan/issues/596))

## [0.39.3] - 2026-12-21

Чтение актуальных артефактов больше не зависит от готовности семантического индекса, а обновление текста через MCP не меняет статус артефакта.

### Fixed

- `forgeplan_update` сохраняет статус при замене текста, даже если текст
  начинается с YAML со своим `status`. Отдельная команда продвижения гипотезы
  по-прежнему сохраняет статус, рассчитанный по правилам перехода.
  ([#510](https://github.com/ForgePlan/forgeplan/issues/510))

- Updating an artifact body now honors an explicit `context` and preserves
  the existing one when omitted. Ordinary body updates cannot assign or
  change `assigned_number` or `predicted_number`. Omit these fields when
  replacing the body of a legacy artifact that has no numbers.
- `forgeplan get` and `forgeplan_get` can return current Markdown while
  semantic section work is pending. A deadline no longer implies that
  files changed. Explicit `index` can finish building sections beyond the
  source stability window, within `--deadline-secs`.
  (PROB-112, [#615](https://github.com/ForgePlan/forgeplan/issues/615))
- MCP write preparation identifies a verified legacy Markdown mismatch
  by artifact and field without returning document contents. The write
  still stops before overwriting divergent data.
  (PROB-113, [#614](https://github.com/ForgePlan/forgeplan/issues/614))
- `forgeplan health --ci` applies the configured limits with text, compact
  and both JSON formats. JSON stdout remains available to CI consumers even
  when the limits fail. ([#545](https://github.com/ForgePlan/forgeplan/issues/545))
- `forgeplan update` and `forgeplan_update` reject an explicit `draft` status
  for artifacts that are no longer drafts, before applying accompanying
  edits. ([#550](https://github.com/ForgePlan/forgeplan/issues/550))
- `forgeplan renew` requires a stored `stale` status. Use `forgeplan activate`
  to activate a draft. ([#547](https://github.com/ForgePlan/forgeplan/issues/547))

### Security

- Dependabot: #3 (`lru`, low) и #142–#144 (`css-what`, medium, только сайт)
  не исправлены в этом патче. Цель для 0.40.0 — обновить совместимые цепочки
  зависимостей; условия указаны в [сверке Dependabot](docs/operations/dependabot-triage-2026-12-12.md).

### Internal

- The acceptance runner uses a private Unix umask for Rust test and doctest
  subprocesses without changing the caller's umask.
  ([#596](https://github.com/ForgePlan/forgeplan/issues/596))

## [0.39.2] - 2026-12-11

### Changed

- **macOS source-root bindings now survive reboots.** Source identity no
  longer embeds `st_dev` (which macOS reassigns at every mount — after a
  reboot the whole federation went silent until bindings were refreshed by
  hand); it keys on the volume filesystem UUID instead. Wire id format:
  `v2:unix-uuid:…`; previous `v1:unix:…` bindings are refused as stale.
  After upgrading, refresh bindings once:
  `forgeplan constellation rebind --skip-index-marker <path> <path>` per
  source (semantic grants are re-established via `forgeplan setup
  --semantic`). Linux and Windows formats are unchanged.

### Fixed

- Live `constellation search` and MCP scope opens no longer split one
  five-second limit across all sources. Each source check is still bounded
  at five seconds, with a 25-second overall verification cap. Strict search
  reports `source_busy` when it cannot verify a required source instead of
  returning a partial answer.

- Extended ACLs now distinguish `deny` from `allow`: the default macOS home
  ACL (`group:everyone deny delete`) no longer blocks user-state writes
  (index reconciliation used to fail with "untrusted user state parent", and
  `validate` got stuck in a `source still moving` loop). `allow` entries for
  other principals are still refused, naming the offending entry.

- A root-binding mismatch is now attributable: JSON errors carry the
  `root_binding_changed` class without source paths, and the human-readable
  output prints a ready-to-run
  `Fix: forgeplan constellation rebind --skip-index-marker <path> <path>`.

- `forgeplan index` measured its capture window from capability-open budget
  creation, so setup on large workspaces (registry, root identity, index
  generations) consumed nearly the whole barrier and maintenance runs
  consistently failed `source_busy`, leaving the managed index without
  CURRENT and every write refused with `index_generation_unavailable`. The
  window is now measured from capture entry, and `--deadline-secs` bounds
  the pass as documented.

## [0.39.1] - 2026-12-08

Исправления 0.39.0 для чтения через CLI и MCP, семантического поиска и запуска на Windows.

### Security

- `url` обновлён с `2.5.8` до `2.5.9`: определение origin для вложенных
  `blob:` больше не приводит к переполнению стека
  ([RUSTSEC-2026-0592](https://rustsec.org/advisories/RUSTSEC-2026-0592)).
- `cookie` обновлён до `0.18.3` ([GHSA-8wcq-xq25-7fhm](https://github.com/advisories/GHSA-8wcq-xq25-7fhm));
  отозванный `pin-project-lite 0.2.17` заменён на `0.2.19`.
- `serde_json` обновлён с `1.0.151` до `1.0.157`
  ([RUSTSEC-2026-0649](https://rustsec.org/advisories/RUSTSEC-2026-0649),
  [RUSTSEC-2026-0650](https://rustsec.org/advisories/RUSTSEC-2026-0650)).
- Сайт переведён на Astro 7.4.13, включая исправление
  [GHSA-26w7-cxv4-gfx2](https://github.com/advisories/GHSA-26w7-cxv4-gfx2).
  Mermaid и навигация на обоих языках сохранены.
- Из 72 предупреждений Dependabot в [снимке от 2026-12-07](docs/operations/dependabot-triage-2026-12-07.md)
  71 покрыто изменениями зависимостей. Для `lru` остаётся обновить Tantivy
  через совместимую версию `lance-index`; целевой выпуск — 0.39.2 при наличии этой версии.

### Fixed

- `phase advance` сохраняет переданный `reason` при первом переходе в `shape`,
  даже если файл состояния ещё не создан. Отдельное чтение истории через CLI
  JSON v1/v2 теперь возвращает эту причину (#591).

- Чтение изменённых данных через `get` и `list` в локальном проекте с
  действующим индексом сначала публикует обновление, затем отвечает из
  подтверждённого поколения. Чтение без изменений не создаёт новое поколение.
  То же правило действует для `forgeplan_get` и `forgeplan_list` в полном MCP.
  Профиль MCP только для чтения по-прежнему не публикует индекс (PRD-092, SPEC-013).
- `constellation search --json` в обеих версиях формата возвращает
  `relative_path`, `conflicting` и типизированные `diagnostics`. Недоступный
  источник Git-снимка сохраняет идентификатор и версию, известные при фиксации
  снимка. Абсолютные пути источников и причины их недоступности скрыты.
  Клиентам v1, отклоняющим незнакомые поля, нужно обновить схему.
- `constellation rebind` переносит привязку локального индекса вместе с
  опубликованным поколением. Повторный запуск завершает прерванный перенос
  без повторной смены привязки. `--skip-index-marker` по-прежнему меняет
  только реестр.
- `constellation get --snapshot` сообщает `source_unavailable`, если
  квалификатор не совпал ни с одним источником снимка.
- На Unix `reconcile-ids --plan-out` записывает план на отдельный том, даже если
  в проекте нет Git. Повреждённый или недоступный Git-репозиторий по-прежнему
  приводит к отказу. На Windows команда сообщает, что не может записать план,
  и не меняет указанный файл.
- Устранено переполнение стека при обычном запуске `forgeplan.exe` на Windows.
- `reason` и `dispatch` сообщают, какие документы претендуют на один
  идентификатор, и возвращают код 4, не запуская анализ и не обновляя индекс.
  При таком же конфликте `phase-advance` возвращает код 4 и не меняет фазу.
- Первые вызовы MCP на Unix записываются в журнал даже без заранее
  созданного каталога `~/.forgeplan`.
- `release-notes --output json` возвращает одну JSON-ошибку в stdout,
  даже если команда прервалась до чтения проекта. Текстовый режим и
  статус неподдерживаемого JSON v2 не изменились.
- `search --since` учитывает даты `YYYY-MM-DD` из метаданных артефактов,
  не меняя сохранённое значение или формат JSON.
- При семантическом поиске ожидание готовности индекса не расходует время,
  выделенное на чтение исходников. Общий срок операции и лимиты чтения
  сохраняются.
- Семантический поиск не переполняет стек при проверке готовых векторов из
  нескольких партий документов. Состав результатов и условия отбора не изменились.
- Семантический поиск экранирует управляющие символы в заголовках при
  выводе в терминал. В JSON заголовки остаются без изменений.
- MCP `forgeplan_progress` принимает канонический ключ из `forgeplan_get`
  наряду с отображаемым ID; состав ответа не изменился.
- `setup --semantic` на старом индексе Identity V5 больше не отменяет
  обработку очереди после успешной проверки модели. Явная отмена
  по-прежнему останавливает процесс модели.
- Повторное удаление восстановленного артефакта в старом индексе больше
  не блокируется записью о первом удалении. Отказ до переноса файла
  не добавляет ложную запись в историю отмены.

### Internal

- Локальный прогон приёмки можно продолжить после прерывания: runner засчитывает
  прошедшие группы после сверки исходников, сборки и окружения. Обязательные
  проверки релиза не сокращены.

### Known limitations

- На macOS arm64 этап обновления индекса в `list` показал p95 **693 мс** при
  500 артефактах и трёх правках (100 замеров, оптимизированная сборка без
  семантики). Замер не включает запуск процесса и вывод JSON. Цель **<50 мс**
  отложена; порядок «сначала публикация, потом ответ» сохранён.
- `constellation pack` выдаёт документы целиком и возвращает
  `insufficient_budget`, если следующий документ вместе с метаданными
  не помещается в один ответ. Это воспроизводится в трёх сценариях F10
  при явно заданных `--budget 350` или `--budget 500`. При обычном
  бюджете `8000` те же сценарии доставили все обязательные документы.

## [0.39.0] - 2026-11-20

Sprint headline: **Constellation reaches S1 and the index maintains itself.**

Two arcs land together: the Constellation multi-source read surface
finishes its S1 readiness program (artifact identity, F11 adapter, S14
fault proofs, RU corpus), and RFC-021 makes `.forgeplan/` markdown
self-maintaining — read paths reconcile before the lock, the embedding
queue survives SIGKILL, `embed` bootstraps the model on first use, and
`--json` errors carry a parseable envelope. The reporting surface closes
the loop: `status`/`coverage`/`blindspots`/`orphans`/`decay`/`journal`/
`session`/`gaps`/`export` emit the same JSON as their MCP twins.


### Security

- **RustSec sweep closed clean** — `rustls` 0.23.45 → 0.23.46 fixes four advisories (Brotli certificate decompression memory amplification, poisoned key-exchange records on unauthenticated ServerHello, TLS master secrets in `Session` Debug output, ECH rejection leaking buffered application data). `rmcp` 1.7.0 → 3.9.0 plus `pulldown-cmark`, `rustls-webpki`, `webpki-roots`, `tokio`, `zstd`/`zstd-safe`/`zstd-sys` bumps bring `cargo deny check advisories` back to **exit 0** (triage log SHA-256 `799fc05e…31b`, `docs/operations/dependabot-triage-2026-11-11.md`).
- **`lru` (transitive via `tantivy` 0.24.x)** remains *accepted with justification* — no direct dependency, upstream pins the vulnerable line; revisit when `tantivy` admits the fixed line.
- **npm/website alerts** remain *scheduled* under #485 / PR #442 — website dependencies ship no CLI/MCP or cargo-dist artifacts; the Astro migration is a separate tracked effort, not part of this cut.

### Added

- **`score_raw` and `type_modifier` on every evidence item** returned by `forgeplan score --json` and by the MCP `forgeplan_score` tool (`EvidenceDto`). They expose the own-merit score and the evidence-source deduction that separate it from the effective `score`, so a caller can reconcile an artifact's R_eff against the packs listed beneath it without reading the source. Both are `#[serde(default)]`, so a consumer that ignores them is unaffected.

- **Self-maintaining read path (RFC-021 P1, #564)** — every read command (`get`, `list`, `search`, `coverage`, `review`, and the whole `open_read_source` family) now reconciles the index against on-disk markdown before taking the read lock. Edited, new, or deleted `.forgeplan/*.md` files are visible to the next CLI call with no manual `forgeplan index`; a digest gate makes the unchanged case a no-op. `reconciled: N file(s)` prints to stderr only when something actually changed. The MCP read boundary got the same treatment via `reconcile_source_for_read`.

- **JSON error envelope (RFC-021 P3, ADR-024)** — any command invoked with `--json` that fails now prints `{ "ok": false, "error": "…" }` on stdout (with the human `Error:` line still on stderr), so scripted callers can parse failure output uniformly instead of special-casing `Error:` text.

- **First-use model bootstrap (RFC-021 P2, ADR-032)** — `forgeplan embed` and `forgeplan index --embed-profile` now download the embedding model on a cold cache instead of refusing with `setup --warm-model`. Read-only paths (`search --semantic`, watch, git-sync, MCP queries) still never download — they reuse the cached model or report its absence.
### Changed

- **`score` on an evidence item now carries the EFFECTIVE value** — what the weakest-link `min` consumes — rather than the pre-modifier raw value. For `test` and `measurement` packs (modifier 0.0) nothing moves; a `benchmark` pack now reports 0.1 lower and an `audit` pack 0.2 lower than before, on both the CLI `--json` and MCP surfaces. The pre-modifier number remains available as `score_raw`. Scripted consumers that compared `score` against a hard-coded expectation should re-baseline.

### Fixed

- **`forgeplan index` is fail-closed on corrupt config** — an existing but unparseable `.forgeplan/config.yaml` aborts the index run naming the file, instead of silently defaulting every option.

- **No-semantic builds name the missing feature** — `search --semantic` on a binary built without `semantic-search` now prints the feature name and a `Fix:` install hint, matching `embed`'s refusal contract.

- **Embedding queue survives SIGKILL** — durable `pending_jobs` in the generation manifest are asserted stable across a hard process kill (self-reexec test: child admits, parent kills, the pending set is identical afterward).

- **The evidence breakdown showed a number the score was not computed from** — the per-item line printed `raw_evidence_score` while the aggregate used `score_evidence_full`, which additionally subtracts the evidence-type modifier (`benchmark` −0.1, `audit` −0.2). An `audit` pack rendered as `= 0.5` directly above `R_eff: 0.30`, with nothing in the output to bridge the gap. The CLI text now names the deduction inline (`0.3 (audit −0.2)`), and CLI `--json` plus the MCP `EvidenceDto` gained `score_raw` and `type_modifier` so the arithmetic is reconstructible from the payload alone.

- **The confidence interval did not contain the score it bracketed** — `r_eff_ci` was derived from the flat `r_eff()` (no dependency walk, no type modifier) while the reported `R_eff` came from the recursive engine. A single `forgeplan score --json` payload could therefore carry `r_eff` beside an `r_eff_ci.point` computed by a different formula. The band is now centred on the score the command actually reports.

- **The R_eff walk and breakdown are now deterministic by construction** — `deps` and `evidence_items` are sorted before use, so the same graph prints the same report on any machine regardless of storage or link-creation order (ADR-021).

### Internal

- **PROB-086 / PROB-087 / ADR-021** record the dependency-vs-evidence double-count class (an outgoing edge into an evidence pack is harvested as evidence AND walked as a dependency), its rejected alternatives, and the measured blast radius. Eight E2E regressions land in `crates/forgeplan-cli/tests/cli_score_evidence_semantics.rs`.
- **PRD-092 / RFC-021 / SPEC-013 / ADR-032 / EVID-219** — self-maintaining index arc: PRD defines the goal, RFC-021 the implementation contract (lazy sync + durable queue + model bootstrap), SPEC-013 the behavioral oracle, ADR-032 the first-use bootstrap policy, EVID-219 the verification record (cold-cache + SIGKILL).

### Added

- **Structured `--json` on the reporting surface (#571)** — `status`, `coverage`, `blindspots`, `decay`, `journal`, `session`, `gaps`, `export`, and the two new read-only subcommands `orphans` and `contradictions` now accept `--json` and emit the same payloads as their MCP twins (`StatusResponse`, `DecayResponse`, `forgeplan_blindspots`, `forgeplan_journal`, `forgeplan_session`, `forgeplan_orphans`, `forgeplan_contradictions`). `export --json` prints the bundle to stdout or, with `--output`, a write-confirmation object. Failures keep riding the `{ "ok": false, "error": "…" }` envelope; mutating commands keep text output.
- ContextPack supports explicit source-qualified seeds, declared relation
  closure, complete source-text units, response byte caps and continuation.
  Source, traversal and delivery completeness are reported separately. Compact
  JSON and per-page incident graphs leave the budget for whole source units;
  Mermaid preserves unresolved declared links. Contributor documentation now
  describes the same full-response budget and continuation contract.

- EN/RU how-to и reference для Constellation: два изолированных проекта,
  full/read MCP, неоднозначные ID, Git snapshots, явные условия auto-embed
  и проверка пригодных векторных строк. Contributor-runbook описывает
  резервные копии, единственного писателя и согласованный откат (PRD-088 / RFC-016).

### Changed

- Для 20 встроенных уроков созданы отдельные EN/RU HTML-источники, включая
  подписи интерактивных примеров; самостоятельный каталог также имеет EN-вариант.
- В `AGENTS.md` закреплены волны по зависимостям: общие контракты и схемы до
  реализации, до 10 готовых независимых задач параллельно, один владелец
  записи на файл и один владелец сборки.

- CLI/MCP reference генерируется из реального вложенного `--help` и
  `tools/list` обоих профилей сразу для EN/RU. Генераторы сохраняют ручную
  прозу вне помеченных блоков, не запускают Cargo и не удаляют страницы;
  команда `index` имеет отдельный `index-command.md`, не затирает overview.
  Проверка полноты сверяет интерфейс и покрытие, а не число строк страницы.
- В unreleased Rust API связанные параметры создания подготовленного ключа,
  проверки опубликованного поколения и soft-delete передаются именованными
  `PreparedKeyRequest`, `VerificationRequest` и `SoftDeleteCaptureRequest`.
  Все вызывающие места workspace переведены вместе; команды CLI и параметры MCP не менялись.
- В unreleased manifest `pending_jobs` хранит одну группу на документ с отдельными
  заданиями его prefix и секций. Каждый вход сохраняет собственные binding,
  token и retry state; завершение одного не снимает остальные.
  Непустые плоские очереди промежуточного кандидата отклоняются, а не переинтерпретируются.

### Security

- Исправлены 14 текущих RustSec-отказов обновлением девяти затронутых пакетов,
  включая `rmcp` 3.9.0, `rustls` 0.23.46 и `tokio` 1.53.3.
  `cargo deny check advisories` завершился успешно без новых исключений.
  Отдельно учтены остающиеся website alerts; этот результат не объявляет их исправленными.

### Fixed
- Scope-bound MCP reads verify the source-content identity actually served,
  including misses, identity diagnostics and ContextPack. Recovered sources
  require reopening; qualified get checks the matching sources, while impact
  verifies all admitted graph sources it consumes.
- Live graph and impact reject a registered workspace root replaced by a
  symlink instead of reading an unregistered destination.
- Federated get retains source failures and partial status for found,
  ambiguous and missing results in CLI and read MCP. Canonical-key conflicts
  preserve every candidate instead of choosing a winner or hiding the conflict.
  Broadly qualified live and pinned get ambiguities retain all matching candidates,
  including identities, aliases, titles and source-qualified relative paths.
- Pinned Git reads preserve `revision_unavailable` for missing commits, trees
  and blobs without lazy fetching or falling back to HEAD.
- Impact follows qualified incoming dependencies across admitted projects in
  live and Git-pinned reads. Graph targets and impact paths retain source
  identities; bounded traversal no longer discards dependent projects.
- Graph and impact use the canonical identity resolver for numeric aliases,
  canonical-key priority and ambiguity. Typed ambiguity retains the actual
  read witnesses instead of becoming a false absence or an arbitrary winner.
- Correct EN/RU ordinary-read body contracts: migrated reads strip the outer
  frontmatter; Git snapshot reads retain the complete committed file.
- Fix evidence field examples, lifecycle activation targets and supersession
  direction, CI validation scope, score/tree guidance and ingest wildcard docs.
- `health` повторно использует один полный захват документов при чтении фаз
  вместо полного чтения корпуса для каждого активного артефакта. Проверки
  уникальности ключа, старого алиаса и безопасности phase-файлов сохранены.
- `health` сопоставляет связи с доказательствами по canonical key, а не
  display ID: одноимённые документы больше не делят чужое доказательство
  и не получают ложный blind spot из-за разных имён одного endpoint.
- `coverage --backfill` сохраняет canonical Markdown через штатную file-first
  projection перед изменением индекса. Последующее согласование больше не
  восстанавливает прежнее тело из неизменённого файла; ошибки записи возвращаются
  вызывающему коду, а не скрываются за сообщением об успешной обработке.
- CLI `context` определяет наличие действующих Evidence по каноническим
  концам связей, а не отображаемым ID. Связанный pack с положительным
  `R_eff` больше не оставляет документ ошибочно в `SHAPED`.
- `reindex` согласует обычные правки Markdown в identity-v5 одной транзакцией,
  сохраняя исходные файлы, историю и Evidence. Неполный корпус и конфликтующие
  ключи не дают разрешения на удаление индексных записей.
- `git-sync` проверяет удаляемый документ по Git before-image и опубликованной
  записи. Перемещение сохраняет ключ; повторный диапазон не повторяет удаление.
  Журнал записывается после публикации, без ложных body-событий для metadata-only правок.
- `git-sync` закрепляет Git OID до чтения diff и blobs, проверяет весь
  подготовленный набор до первого события истории и отказывает при изменении
  ключа существующего документа. Параллельные managed `git-sync` и `reindex`
  не записывают один переход в журнал повторно.
- Identity-v5 сохраняет прежний `updated_at`, если дата отсутствует в Markdown,
  и возвращает изменения именно своей транзакции, а не позднейшего писателя.
  Нормальный отказ до публикации удаляет только созданные этой попыткой delete
  intents; частично завершённая очистка после публикации допускает повтор.
  Trim-only и metadata-only изменения не создают ложные body-события.
- Новые CLI-события истории несут `canonical_key` вместе с отображаемым ID.
  Старые восьмиколоночные записи сохраняются без выдуманного ключа.
- `init --force` восстанавливает identity-v5 индекс из существующего корпуса,
  когда прежних таблиц нет, без неявного перехода на Constellation.
  Backfill покрытия использует уже выделенный текст, не разбирает его повторно как frontmatter.
- Проверка владельца индекса учитывает backup-only состояние. Потерянный marker
  восстанавливается только по проверенному `CURRENT` с точными тремя версиями таблиц;
  опубликованная эпоха не подменяется нулём.
- MCP сохраняет typed `-32602` и resolver data при отказе выбрать workspace
  в связанном Git worktree. После сохранённого `update` сбой семантического
  обслуживания возвращается как `index_pending` с причиной, а не как откат записи.
- Полный захват без metadata токенизатора удаляет прежние индексные секции
  живых документов и отзывает их незавершённые задания до публикации поколения.
  Восстановленная секция получает новое задание; прежний результат не может его завершить.
- Recovery восстанавливает исходное задание только при совпадении binding и
  точных входных байтов. Изменённый или пересозданный вход требует нового admission,
  а section key больше не принимается как ключ родительской группы.

- Повреждённый required source больше не исчезает из live/snapshot
  `pack`, `graph` и `impact`: строгий режим отказывает, а частичный ответ
  называет источник и не включает его исправные фрагменты как полный результат.
- Identity-v5 восстанавливает повторные объявления одной связи как логическое
  множество, не переписывая Markdown. Лишняя индексная связь проверяется до
  исправляющих записей; история и Evidence не удаляются ради успешного восстановления.
  `reindex` использует штатное транзакционное восстановление v5 и сохраняет журнал изменений.
- Согласование identity-v5 читает корпус и таблицы один раз на проход вместо
  повторного обхода и SQL-запросов для каждого документа. Совместимые старые тела
  и разница в один завершающий LF больше не вызывают постоянные ложные перезаписи.
- Проверка допуска к обычной записи не загружает токенизатор BGE-M3.
  Обе проверки стабильности canonical source сохранены; семантический захват,
  публичные версии чтения и проверка актуальности векторов не изменены.
- CLI `update` различает сохранённую запись с `IndexBusy` и настоящий отказ
  согласования: занятый индекс остаётся `index_pending`, а не выдаётся за
  откат записи или готовую семантику. MCP при живом maintenance runtime
  передаёт ему публикацию без второго синхронного прохода модели.
- В dev-профиле оптимизирован только `sha2` 0.11: проверка полного содержимого
  весов модели больше не платит цену неоптимизированного хеширования на каждом проходе.
  Проверяемые байты, хеши и 30-секундное окно обслуживания не изменены;
  release/dist-профили остаются прежними.
- Исправлен standalone Lance `StorageDriver`: создание, изменения и связи
  сохраняют канонический Markdown через существующие file-first операции.
  Удаление связей очищает объявления в сохранившихся документах, поэтому
  последующий scan не восстанавливает удалённые индексные связи.
  Явный timestamp-only `update(None, None)` сохраняет прежний контракт
  `updated_at`, не меняя содержимое документа. Проверки workspace/identity не ослаблены.
- Интеграционные fixtures передают живые workspace permits и заполняют
  поля canonical snapshot/capture; исторические таблицы создаются отдельным
  debug/test-only помощником, не доступным в production-сборке.

- Убрано удаление старого пути после смены заголовка через CLI и MCP.
  Основной рендеринг и удаление проекции разрешают документ по полному набору
  workspace; миграция отклоняет неоднозначные локальные ссылки вместо выбора
  первого совпадения.
- При откате identity repair проверяется хеш сохранённого preimage;
  неудачное восстановление и посторонние правки не обозначаются как успешный
  откат.
- Ingest сохраняет canonical key кандидата при повторном запуске, чтобы
  документы с одинаковым display ID не заменяли друг друга в индексе кандидатов.
- `forgeplan update` сохраняет выбранный canonical key до записи и отказывает
  при неоднозначном display ID, перечисляя подходящие документы.

- CLI selector refusals preserve their outcome: ambiguous aliases exit 5 and name candidates,
  canonical-key collisions exit 4, and missing artifacts exit 3. `phase` now refuses a
  missing artifact instead of treating its raw selector as an unknown phase record.

- Фоновое обслуживание находит изменённые строки и после запуска сервера,
  даже если CLI уже согласовал текст, а заданий в очереди ещё нет. Готовый
  индекс не создаёт модельный worker; остановка runner достигает и первого
  вычисления, не прерывая запись данных.

- Подготовка embedding-порции ограничена 64 принятыми входами: отложенные
  документы больше не материализуются и не записываются в `pending` до первой
  вычисляемой порции; следующие проходы продолжают оставшуюся очередь.
- Управляемые Lance-таблицы не запускают возрастную автоочистку, которая
  многократно сканировала историю и могла удалить версию, закреплённую поколением.
  Восстановление сохраняет исходный pin; дополнительные commits берут отдельный
  замок канонического workspace. Read-only открытия, схемы и CLI/MCP не менялись.
- `unbacked_displacement` распознаёт native-связь `старый Evidence → замена`,
  а входящий предшественник больше не скрывает отсутствие замены. Направление
  существующих связей и интерфейсы CLI/MCP не менялись. Исправлено противоречивое
  описание в ADR-020; адресное измерение R6 сохранено в EVID-203.
- Прежние команды CLI и full MCP работают с выбранным владельцем хранения:
  чтение, валидация, анализ связей, фазы, FPF, экспорт, история и обслуживание
  не требуют заново открывать выведенные из эксплуатации legacy-таблицы.
  Имена команд, инструменты MCP и их параметры сохранены; необязательный
  read-only профиль не заменяет обычный full-профиль с записью.
  Адресная проверка кандидата R5 записана в EVID-202 и runbook пилота;
  прежние результаты R3 сохранены отдельно. Полный выпуск ещё не объявлен.
- Структурно неверный блок `links` делает захват неполным и запрещает публикацию;
  связь с отсутствующей целью по-прежнему допускается.
- Повреждённый текущий manifest FPF-базы возвращает ошибку вместо panic.
  Проверяется выбранная актуальная версия; повреждённая неиспользуемая старая
  версия не мешает чтению исправной текущей.
- Activity полного MCP следует выбранному workspace, а `init` — фактическому
  корню сервера. Неподдержанный raw-параметр `workspace` не перенаправляет журнал.
- Playbook в другом workspace запускается по абсолютному пути и по имени.
  Проверка разрешённых корней выполняется до чтения и устранения дублей:
  выходящая symlink больше не скрывает допустимый playbook с тем же именем.
- Экспорт/импорт сохраняет полный канонический Markdown, теги и типизированные
  связи. Уже объявленные связи считаются восстановленными, а не ошибками
  повторного добавления. Сохранены старые пакеты с одним телом документа;
  отсутствующий `depth`, CSV-теги и пробелы в YAML-ссылках не вызывают
  необязательной перезаписи исходника. Импорт не подменяет источник legacy-кэшем.
- Повторный `ingest` находит ранее импортированный артефакт даже за ручным
  документом с тем же заголовком. Неизменившийся источник не создаёт дубль,
  а `--update` меняет только подходящий импорт. Добавление, замена и удаление
  исходящей связи не переписывают канонический файл её цели.
- Парсер восстанавливает метаданные старых вложенных frontmatter-блоков:
  прежний slug, назначенный номер и записанные в источнике даты. Явные пустые
  значения не позволяют удалённым тегам, связям и необязательным полям
  появляться заново из вложенного блока. Точность времени не выдумывается.
- Изменение правил разбора действительно обновляет производные строки и связи
  перед публикацией нового поколения индекса. Изменения только метаданных
  больше не накапливают завершающие переводы строки в теле документа.
- Обслуживание Constellation отказывает с `source_unavailable`, если исходники
  прочитаны не полностью. Проверка выполняется до планирования изменений и перед
  публикацией: повреждённый документ больше не приводит к ложному успешному
  `migrate` и публикации неполного поколения.
- `git-sync` обрабатывает удаление и создание даже тогда, когда Git распознаёт
  похожие файлы как переименование. Перенос файла с тем же ID не удаляет сам
  артефакт; изменение тела после переноса сохраняет событие с исходным commit hash.
- Исполняемый пример импорта C4 выбирает раздел `Purpose` и переносит его текст
  через `section.body`, а не подставляет заглушку для отсутствующего
  `section.purpose`. Руководство уточняет доступный контекст и состав dry-run JSON.

- Мобильное меню документации обновляет `aria-expanded` у самой кнопки через
  поддержанный проектный override Starlight, без правки `node_modules`;
  Escape закрывает меню и возвращает фокус.
- При встраивании уроков скрипты выполняются однократно, а не повторно из
  исходного body и собранных блоков. Устранена ошибка Chart.js
  `Canvas is already in use`. Обёртка уроков выводит собственный `head`
  вместо общего набора метаданных, сохраняя прежний вариант для остальных страниц.
- Исправлены документационные расхождения: cache/model prerequisites,
  `init --force`, source-of-truth, lifecycle и опасные рецепты удаления
  `.forgeplan/`. Совместимость CLI/full MCP с migrated layout описана
  раздельно; зарегистрированный инструмент не объявляется принятой runtime-функцией.
- Metadata discovery отказывает до запуска MCP, если временный каталог лежит
  внутри существующего workspace, включая символьный путь к нему. Учебные
  EN/RU-команды останавливаются до записи артефактов, если `init` обнаружил
  родительский workspace. В MCP-примерах явно привязан `FORGEPLAN_WORKSPACE`;
  metadata-процесс блокирует повторную загрузку чужой привязки из `.env`.
  Описан приоритет при запуске обслуживания (#541).
- Исправлены ссылки опубликованных материалов: уроки после встраивания сохраняют
  корректный маршрут и язык, блог не использует несуществующие `/blog/en/`,
  `/blog/ru/` и `/docs/ru/`, ссылки changelog на contributor-документы ведут
  к существующим файлам репозитория. Skip-link документации ведёт к заголовку
  Starlight; страница 404 не предлагает отсутствующий RU-маршрут.

- Constellation публикует окна секций с абсолютными смещениями в теле, и
  склейка окон воспроизводит каждый байт тела — включая заголовки, преамбулу,
  пробелы и повторяющееся многобайтовое содержимое. Раньше `list_section_spans`
  отдавала обрезанное содержимое секции, а смещение внутри тела считалось
  вычитанием адресов копий `String`; и то, и другое теряло байты, и
  `body_is_fully_covered` отвергал такую публикацию. Теперь секция — это сырой
  диапазон `raw_range` от начала её заголовка, публикуемая строка несёт
  диапазон тела и точные байты, преамбула публикуется отдельной строкой, а
  префикс из одних пробелов присоединяется к первой секции — префикс тела
  принадлежит ровно одной строке. Первое токен-окно секции начинается с байта
  0, а не с первого токена: токенизатор, отбрасывающий ведущие пробелы, больше
  не оставляет их ничьими. Число служебных токенов берётся из постпроцессора
  токенизатора, а не из пробы `encode(" ", true)`, которая завышала бюджет
  окна на один токен.
  Смена раскладки (`s1-token-layout-v1` → `s1-token-layout-v2`) даёт новую
  identity раскладки, поэтому после обновления требуется переиндексация:
  `forgeplan index` (или `forgeplan reindex`) — векторы, посчитанные по
  прежней раскладке, с новой не совпадут.
- `forgeplan_coverage` больше не отвечает «No code modules detected» на проект,
  лежащий в каталоге, имя которого начинается с точки: правило исключения
  каталогов (`.git`, `target`, `docs`…) предназначено для потомков и больше не
  применяется к самому корню сканирования.
- `forgeplan_fpf_search` сообщает, что ответ усечён по `limit`: инструмент
  запрашивает на строку больше, усекает до предела и говорит словами, что
  совпадений больше. Поле `warning` сохраняет прежний смысл (семантический
  канал не отработал — сработал keyword-фолбэк).
- Допуск обычной записи (`new`/`update`/`delete`/`restore`) и артефакт-первые
  чтения Constellation используют канонический census без вывода BGE-секций:
  полный двухпроходный пересчёт, диагностика повреждённых файлов, коллизии
  канонических ключей и проверка `CURRENT` сохранены, а токен-окна считаются
  только при индексации (`capture_source`). Раньше допуск записи мог вообще
  отказать, если метаданные модели не давали пригодного токен-бюджета, и
  тратил десятки секунд на холостое переразбиение корпуса перед каждой
  мутацией; теперь он работает без модели и на корпусе из 205 документов
  экономит ~25–30 с на команду (measured, debug build с реальной BGE-M3).
  Чтения `get`/`list`/`search`/федерация/`pack`/`impact` стали субсекундными.
  Концевая синхронная reconcile-публикация поколения после мутации сохранена
  как есть: на той же копии `new` 88 с, `update` 82 с, `delete` 160–170 с,
  `restore` 79 с (на прежнем бинарнике было 113/113/190–202/113); для
  интерактивного редактирования штатный путь — работающий full-сервер с
  `--auto-index`, а не отдельные CLI-мутации. Публичные схемы и ответы не
  менялись; повреждённый источник по-прежнему даёт `source_unavailable`.

### Internal

- Контракт «get возвращает текущее тело источника» закреплён в process-e2e;
  сравнение тела строки с телом-источника в тестах проекций заменено на
  инвариант сохранности до/после. Добавлен regression
  `ordinary_mutation_is_independent_of_semantic_token_budget`: допуск записи
  работает при непригодном токен-бюджете модели и по-прежнему отказывает на
  повреждённом frontmatter; отдельный negative-контроль подтверждает
  `SourceUnavailable` для strict федеративных чтений.

- В R3 выполнены реальные CLI/full MCP-сценарии и локальный BGE-инференс:
  подтверждены semantic ranking и автоматическое обновление embeddings после
  правки в обоих full-хостах без ручного embed после этих правок. Сохранены
  четыре process-publication FAIL и отдельные ошибки отрицательных сценариев;
  проходящие производственные сценарии не закрывают эти падения (EVID-201).

- Исправлены фикстуры выбранных целей: кэш токенизатора (каталог `refs/`
  перед записью снапшота, снимки под `models--BAAI--bge-m3/snapshots/<rev>` с
  передачей корня кэша и проверкой `is_available()` до сравнения fingerprint),
  утверждения о неизменности отображаемых строк (заголовок в 4000 байт),
  канонизация ожидаемых путей воркспейса в тестах разрешения, вызов
  `release-notes` с `--output json` вместо `--json`, базовые списки таблиц
  мигрированного воркспейса (сравнение «до/после» вместо утверждения об
  отсутствии `evidence.lance`), capability миграции от канонизированной
  `.forgeplan` вместо корня проекта, изоляция `FORGEPLAN_MODEL_CACHE` в тесте
  семантического фолбэка, канонические имена файлов фикстуры (без них
  `reindex` не наполнял legacy-сторону, и сравнение «до/после» сравнивало
  пустой индекс с непустым) и ожидание заголовка, приведённое к тому, что
  CommonMark срезает хвостовые пробелы ATX-заголовка.
- Ограничения проверки этой правки: подтверждено только на macOS/arm64 этой
  машины. Полная готовность S1-G, аварийные сценарии, Windows/Linux и внешняя
  миграция индекса не проверялись. Числа относятся к соответствующим
  историческим срезам, а не к текущей документационной проверке.
- Lifecycle-переходы (`review`, `activate`, `supersede`, `deprecate`, `renew`,
  `reopen`) работают на мигрированных workspace. Раньше они отказывались:
  гейты активации читают граф связей, который Constellation-протокол выводит
  из обращения, а открывать вышедшую из строения `artifacts.lance`, чтобы
  насытить предупреждение, нельзя. Новый `lifecycle::canonical` берёт рёбра из
  того же capture, который публикует reconcile, и пишет переход
  file-first через общие `projection::*_with_projection`; правила гейтов,
  переходов и валидации остались одними и теми же (`activation_gates_from`,
  `sanitize_reason`, `validate_date` выделены и переиспользуются, а не
  продублированы). Зависимости предупреждений и build-on-draft читаются из
  того же capture — предупреждение больше не открывает второе хранилище ради
  ответа «а не устарел ли мой сосед?». Для `renew` добавлен отсутствовавший
  файловый писатель `valid_until:`; без него ADR-005-путь восстановления
  устаревших артефактов был недостижим на мигрированном workspace.
  Порядок `reopen` (создать → связать `based_on` → только потом депрецировать
  старый) сохранён: сбой до последнего шага оставляет старый артефакт
  нетронутым. CLI-команды и MCP-инструменты переключаются по владельцу
  индекса и не открывают вышедшую из строения таблицу ни на одной ветке.
  `forgeplan score <id>` больше не отказывается: полный `AssuranceReport`
  (`weakest_link`, факторы, рекурсивный обход, decay, leaf-evidence) теперь
  считается из того же capture, который публикует reconcile, тем же
  рекурсивным движком `reff::assurance_recursive` — он обобщён на
  `reff::AssuranceSource::{Store, Read}`, а не продублирован для второго
  источника. Отказ был честным, но опирался на неверное допущение: `score
  <id>` нужен граф связей, а у мигрированного workspace он есть, только в
  канонической Markdown. `LanceStore` на этой ветке не открывается, кешируемая
  колонка `r_eff_score` не пишется (её и нет), F-G-R и плоский breakdown
  считаются из того же снимка. Разбор пакетов и подсчёт связей вынесены в
  `reff::linked_evidence_items` / `reff::relation_link_count`, чтобы CLI и MCP
  брали одну и ту же популяцию. Legacy-ветка не тронута: тот же отчёт, та же
  персистенция, те же числа.
  `forgeplan score --all` отвечает по capture и работает.
  Покрыто поведенческими тестами на обеих раскладках:
  `forgeplan-core/tests/lifecycle_canonical.rs`,
  `forgeplan-cli/tests/cli_migrated_write.rs` (полный отчёт по цепочке,
  пропуск draft-зависимости, legacy-числа),
  `forgeplan-mcp/tests/constellation_migrated_read.rs` (полный отчёт,
  ADR-020 вытесненный пакет) и
  `forgeplan-mcp/tests/constellation_migrated_write.rs`. Первоначально компиляция
  была остановлена нехваткой места; последующий R3-прогон выполнил обе MCP
  migrated-цели. Это не отменяет отдельных четырёх process-publication FAIL.

- `MutationContext` переведён на контракт из трёх зависимостей:
  `new(workspace, guard: &WorkspaceLock, legacy_sink: Option<&LanceStore>)`.
  Контекст хранит рабочую директорию, уже удерживаемый вызывающим guard и
  опциональный сток legacy-индекса; обязательное поле `store` удалено.
  Общие `projection::*_with_projection` остаются единственным mutation flow:
  при `Some` работает прежняя связка «каноническая правка → derived index»,
  при `None` каноническая Markdown-правка выполняется полностью (те же
  валидации и тот же порядок ошибок), а пропускается только шаг записи в
  производный индекс — открывать или имитировать `artifacts.lance` на
  мигрированном workspace нельзя, это воскресило бы вышедшую из строения
  таблицу.
  Хелперы без канонической пары (prune orphan-строки, drop строки
  после soft delete) возвращают новый `MutationError::NoLegacySink`, а не
  сообщают об успешном derived-действии, которого не было. Ни один хелпер не
  перезапрашивает `WorkspaceLock`, уже удерживаемый контекстом. Мигрированы
  все вызывающие в core, CLI и MCP; `git-sync`, `reindex`, `watch` и MCP
  `capture` / `generate` / `discover_finding` теперь удерживают guard, который
  раньше не брали — это новая сериализация и 30-секундный таймаут при
  конкуренции, а не только смена сигнатуры. Добавлен файловый
  `update_tags_file_first` и поведенческие тесты на обеих раскладках.
- Исправлены ошибки компиляции Constellation в core, CLI и новых тестах:
  владение worker, передача worker в асинхронный обработчик, типы ключей и
  вызовы LanceDB. `cargo check` прошёл для CLI с `semantic-search` и для
  тестовых целей core с `semantic-search,test-helpers`. Это проверка типов,
  не подтверждение выполнения тестов или готовности E2E (RFC-015, EVID-179).
- Федеративный поиск больше не прекращает проверку источников при заполнении
  лимита выдачи. Поздний недоступный required-источник не скрывается за ранними
  совпадениями; optional-отказ остаётся явным partial. Для truncation хранится
  не более limit+1 совпадений. Проверки прошли в 17 Rust federation tests и в
  настоящих CLI/MCP сценариях на трёх проектах.
- Записан реальный no-semantic прогон Constellation (EVID-180): 52 Rust tests
  PASS; CLI/MCP E2E — 20 PASS и 4 FAIL. Подтверждены поиск, qualified get,
  source failures, Git snapshots и отказ write-tools в read-профиле.
  Immutable working handles, byte budget ContextPack и разрешение межпроектного
  ребра графа остаются незакрытыми; финальная приёмка не объявлена.

- Локальная сборка `0.39.0+constellation.s1.1` принята на macOS (EVID-182,
  снимок `s1-local-v0395`). Это отменяет фразу выше только в части «приёмка не
  объявлена»: она объявлена позже и только для этой машины — Windows не
  проверялся, установленный бинарник не менялся. Закрыты четыре дефекта,
  найденные независимыми ревью. (1) Свежий capture, разошедшийся с
  опубликованным набором, больше не теряет семантику целиком: он сохраняет
  проверенный векторный кэш и допускает только строки, чьи canonical key,
  путь, `input_digest`, `incarnation` и `row_revision` совпадают с текущими
  захваченными входами; фильтры kind/status применяются до top-K. (2) Счёт
  семантики ключуется по display id **из capture**, а не из строки индекса:
  переназначение `id` при неизменном slug/входе больше не переносит score на
  чужой артефакт; бюджет ANN считает строки артефактов и секций, поэтому
  секции одного документа не вытесняют другой. (3) `forgeplan search` на
  мигрированном workspace использует общий `smart::smart_search` — BM25,
  composite-фильтры (`--depth`, `--with-evidence`, `--no-evidence`, `--since`),
  graph expansion и прежние поля ответа сохранены; принудительный `--semantic`
  сообщает `eligible_rows`, `expected_rows` и `semantic_scope`, а не выдаёт
  пустую выдачу за полный отрицательный ответ. (4) Три paramless
  MCP-инструмента (`blindspots`, `decay`, `fpf_list`) разрешают workspace лениво
  через `resolve_workspace_read` + `require_legacy_projection`, поэтому холодный
  legacy-запуск работает, а env-selected workspace не подменяется
  launch-каталогом. Матрица: оба feature-режима, 5675 исполненных кейсов.
  Реальные CLI/MCP сценарии: 42 проверки (векторы модели, Git reset с
  исключением устаревших векторов, readonly-профиль без записи на диск).
  Процессные отказы: 28 проверок (POSIX owner lock, SIGKILL владельца, два
  publisher-процесса, выживание после SIGKILL соседа, typed `source_unavailable`
  на обоих surface).
- Локальная сборка `0.39.0+constellation.s1.1` проверена по описанной локальной матрице на macOS (EVID-183, снимок `s1-local-v0396`); четыре оговорки предыдущего среза закрыты исполнением: (a) `constellation pack` отвечает `InsufficientBudget { budget_tokens, smallest_unit_tokens }`, когда бюджет меньше самой маленькой подходящей строки, и сериализует `payload_bytes` при нормальном бюджете; (b) `constellation impact` и `graph` принимают `KEY@src:<hash>` / `@<segment>` / `@<suffix>` и сужают walk к указанному источнику; (c) `constellation_open` запоминает `source_set_digest` каждого источника, а scope-чтения возвращают `snapshot_expired` вместо тихой выдачи новых байт — трёхпроектный федеративный probe: 25/25 PASS, 3 OBSERVED; (d) векторы покрывают всё тело через непрерывные окна секций (реальный документ с 3290-символьным телом получил 4 ready rows и хвостовой токен найден со score 0.541). Дополнительно `--semantic` пропускает model load, когда `count_eligible_semantic` возвращает 0 (CLI без опубликованных векторов отвечает за 0.01 с). Инференс остаётся per-process; daemon — отдельная задача. Матрица v0396: оба feature-режима, 5683 кейса + 10 doctests, 0 падений; fingerprints unchanged между прогонами. Это исторический результат EVID-183, а не повторная приёмка в рамках документационной проверки.


### Added

- **Необязательный reasoning effort для `codex-cli`**: `llm.effort`
  принимает `none`, `minimal`, `low`, `medium`, `high`, `xhigh` и передаётся
  через `-c model_reasoning_effort="<value>"`. Без поля или с `null`
  аргументы запуска не меняются. Read-only sandbox сохранён; другие
  провайдеры поле не используют. Добавлены тесты аргументов и конфигурации.
  Успех запроса не считается подтверждением effective effort провайдера.

## [0.38.0] - 2026-10-12

Sprint headline: **Use the AI subscription you already have — without turning
ForgePlan into a shell escape hatch.**

Scope note: no existing provider name, command, flag, or artifact schema changes.
The four new providers are explicit local-development opt-ins. No migration is
required.

### Added

- **Subscription-authenticated local CLI providers for ADI and every other
  LLM-backed command** (PRD-087, SPEC-007, RFC-014, ADR-027, EVID-172). Set
  `llm.provider` to `codex-cli`, `devin-cli`, `gemini-cli`, or `cursor-agent`
  to reuse the stock CLI's existing login without giving ForgePlan an API key.
  Each closed profile uses fixed reviewed arguments, the strongest documented
  safety mode, a private temporary workspace, bounded process output and
  timeout, filtered environment variables, validated model names, and the same
  recursion guard as `claude-code`. `codex-cli` runs ephemeral/read-only and is
  the recommended OpenAI subscription route. Devin has no documented strict
  read-only mode and is disabled on Windows because its required sandbox flag
  is unsupported. These profiles are for personal/local development, not
  production, shared machines, or CI.

### Fixed

- **Claude CLI 2.x responses work again** (#493). The CLI now accepts the
  event-array envelope emitted by current `claude --print`, while retaining the
  legacy object response and rejecting malformed or unsuccessful results with
  their real error.

### Security

- Patched `rustls` 0.23.40 → 0.23.45 for RUSTSEC-2026-0285 and
  `xxhash-rust` 0.8.15 → 0.8.16 for its Dependabot advisory. Remaining alerts
  are classified in
  `docs/operations/dependabot-triage-2026-10-12.md`: unreachable `rmcp`
  transports are scheduled in #515, the static website dependency wave in
  #485, and the transitive `lru` finding remains accepted with a concrete
  upstream trigger.

### Internal

- Activated 51 already-shipped evidence packs and nine PRDs, then linked the
  final graph orphan; no runtime behavior changed.


### Changed
- Core review policy: `docs/methodology/QUALITY-GATES.md` §2 (and RU twin) now carry the single normative core protocol — bounded zero-defect PASS under seven D1 conditions, re-review triggers, strict scoped PASS, owner-approved quota-only precedence; governed by [ADR-027](.forgeplan/adrs/ADR-027-finite-evidence-backed-independent-review-without-a-defect-quota.md). Short references in `HOW-TO-USE`, `GLOSSARY`, `FORGEPLAN-GUIDE`, `METHODOLOGY-COURSE`, `USAGE-BY-ROLE`, `PRD-SCHEMA`, `CLAUDE.md` audit mandate and `templates/prd/_TEMPLATE.md` link to §2 instead of repeating the protocol. All other gates (reviewer counts/roles, ≥5 commits OR new public API trigger, Critical ≥ 2 rounds, validation / ADI / Verification Gate / R_eff / security / runtime / consent / activation) are preserved. Source docs only — shipped binary, installed plugin copies, public website surfaces and historical artifacts keep their prior text until independently updated.
## [0.37.0] - 2026-09-08

Sprint headline: **Trust the number, and the write, and the gate that proves it.**
An EvidencePack with no `verdict` and no `congruence_level` has been scoring a
perfect **1.00** — the opposite of every document describing this system. A
`forgeplan deprecate` was printing a reason and putting it nowhere a fresh clone
could ever see it. A test file written to catch a live engine swap has run zero
times in CI since the swap it exists for. None of the three looked broken —
each reported success, correctly formatted, right up until someone read the
file it was supposed to have written to.

Scope note for scripted consumers: no new CLI flag, no new config key, MCP tool
count unchanged (73). One breaking behaviour change: R_eff for any artifact
whose weakest evidence pack lacks `verdict`/`congruence_level` drops from 1.0 to
0.1 — **run `forgeplan score --all` after upgrading** (see below).
### Changed — BREAKING, re-score required

- **Evidence that declares nothing no longer scores full marks** (PROB-101,
  PRD-086 FR-008/FR-009). An EvidencePack with no `verdict` and no
  `congruence_level` scored the artifact it informs **1.00**. `CLAUDE.md`
  RED LINE #7, the `/forge` skill that `setup-skill` installs, and
  `EVIDENCE-PROTOCOL.md` all state the opposite — CL0, score 0.1 — so the
  binary and every document describing it disagreed, in the direction that
  inflates trust.

  The incentive was backwards too: writing `congruence_level: 2` honestly
  scored 0.9, writing nothing scored 1.0. An unrecognised `verdict` fell
  through to `Supports` for the same reason, while `congruence_level` in the
  same function already failed closed with a warning.

  Both now fail closed to CL0 and log why. **Run `forgeplan score --all`
  after upgrading.** Packs missing either field drop from 1.0 to 0.1, and
  artifacts whose weakest link was such a pack drop with them. In this
  repository that is 3 of 167 packs (EVID-033/034/035, feeding PROB-014,
  PROB-016 and RFC-004). Your workspace may differ, and the drop is the
  correct reading — those scores were never earned.

### Fixed

- **A leaf EvidencePack scored zero** (#325). The scorer asked a pack for its
  evidence, found none — a pack has no packs — and returned 0.0 with the
  factor `No evidence found (L0)`. A canonical pack (`verdict: supports`,
  `congruence_level: 3`) was worth nothing, and the only way to raise it was
  to invent child evidence.

  The intrinsic score already existed: `score_evidence_full` is applied to
  that same pack whenever it scores for something else. It is now applied to
  the pack itself. Packs that do carry child evidence keep the normal
  weakest-link path.

- **Trust flowed backwards along `informs`** (#325, FR-002). A pack's
  outgoing edges point at what it *supports*; treating them as dependencies
  made a measurement's reliability depend on the decision it justifies. They
  are excluded from the pack's own dependency walk.

- **An exempt Note poisoned everything built on it** (#392, narrowed). The
  routing table calls a Note the artifact for trivial reversible work — no
  ADI, no evidence. The cascade then read an active unevidenced Note as zero
  trust, so forgeplan said a Note needs no evidence and scored everything
  downstream of it as unevidenced. `note` and `memory` are now skipped in the
  dependency walk with a logged factor, exactly as ADR-002 skips non-active
  dependencies.

  The weakest-link formula is unchanged for every kind that *can* owe
  evidence. The three fixes proposed in #392 — local-only scoring, one-hop
  propagation, a floor at `self_score` — were each an average in disguise and
  were declined; see the issue for the reasoning.

- **`advance_phase` walked phases backwards** (#330). It had no monotonicity
  guard, and MCP `forgeplan_validate` calls it with `Phase::Validate` on every
  PASS — so validating an already-shipped artifact reset its phase from `done`
  and `forgeplan_health` then reported a mismatch the artifact did not have
  until someone checked it. Backward transitions are refused with an
  explanation; `forgeplan phase-advance --to <earlier>` still works, because a
  human correcting a mistake is not automation misfiring.

- **The anomaly detector reported three things it never checked** (#393). It
  printed `R_eff=0` from a literal rather than the stored score (now
  `r_eff_cached`, named so, because the reporter's confusion came from
  comparing it against a fresh `score` run); it labelled every give-up
  `cycle or depth cap` in graphs with zero cycles (now names which of depth
  cap, revisit, or exhausted actually happened); and its ancestor walk
  followed edges the scorer skips, so the two disagreed about the weakest
  link. The walk now applies the scorer's skip rules.

- **`embed` loaded the model to discover it had nothing to do** (PROB-103).
  8.22s on a fully-current 427-artifact workspace, spent reading a model that
  was never used — the missing half of the PROB-093 incremental fix, which
  removed the encoding work but left the setup for it. 0.25s now, and
  `Loading embedding model...` prints only when a model is actually loading.
  The progress line also counted every record instead of the ones being
  encoded (`Embedding 1 of 427`, not `Embedding 427`).

- **The SPEC validator passed empty templates and blocked real specs** (#450,
  PROB-105). An untouched `forgeplan new spec` template — every field still a
  placeholder — validated `PASS — 0 error(s), 0 warning(s)` and activated at
  **R_eff 1.00**. A spec with two requirements and two GIVEN/WHEN/THEN
  scenarios failed the MUST rule `spec-contracts`, so it could not activate at
  all. The kernel had a MUST pointing *against* behavioural specs while waving
  through documents that said nothing.

  Two causes. `check_stub`'s twelve phrase markers are all PRD prose, and its
  placeholder signal was capped at `+1` against a threshold of 3 — fifteen
  unfilled slots weighed the same as one. The count scales now; the threshold
  comes from the corpus (SPEC template **15** placeholders, PRD template
  **5**, the six real SPECs **0–3**), not from taste. And `spec-contracts`
  demanded one particular contract shape; it still demands *a* contract, but
  `## Requirements`, `## Contract`, and `## Behavioral Contract` now count
  alongside `## API` and `## Data Model`.

  This is why the marketplace TDD flow grew its own scenario gate: core was
  rejecting the shape TDD needs.

- **The stub gate told every artifact kind to fill a PRD's sections.** Its
  remediation line read `Fill MUST sections (Problem, Goals, FR)` whether the
  artifact was a SPEC, an ADR, or an Epic. It now names the sections of the
  kind in hand.

### Added

- **`spec-requirement-has-scenario`** (Should, #450). Fires only on a spec
  that already writes requirements behaviourally and leaves one without a
  scenario. Deliberately conditional: the blanket form was measured against
  this repository and fired on 6 of 6 SPECs, none of them defective.

- **`prd-nfr-exist` and `prd-nfr-measurable`** (Should, #449). The PRD had 24
  validator rules and none about non-functional requirements. `extract_nfr_section`
  already existed and was called from exactly one place — the tech-leakage
  check — so the validator could find the NFR section and asked nothing about
  its contents.

  Both are Should, not Must: 30 of 69 PRDs here have no NFR section at all.
  `prd-nfr-measurable` strips non-prose before scanning, which is the whole
  difficulty — the subjective-adjective list (`scalable`, `robust`,
  `efficient`, `responsive`) reads like a list of NFRs and had only ever been
  applied to the FR section. Across the 69 PRDs it matches **2** places in FR
  and **15** in NFR, and all 15 sit inside the template's own
  `<!-- BAD: "System should be fast and responsive" -->` guidance. A rule
  flagging those would be unclosable — the only fix would be deleting the
  instructions. Verified: **0 findings across all 69 PRDs**, while
  hand-written vague prose still produces findings with line numbers.

### Fixed

- **`forgeplan deprecate` / `renew` / `reopen` printed a reason and stored it
  nowhere durable.** The command echoed the reason back and `forgeplan get`
  showed it, but the markdown file never received the `## Deprecation` /
  `## Renewal` / `## Reopened` section — only the status did, because status
  lives in frontmatter and the section does not. `.forgeplan/lance/` is
  gitignored, so the reason did not exist on a fresh clone. Worse than a
  missing write: the next lifecycle command on that artifact synced the
  section-less file body back over the index, erasing the reason there too —
  the disagreement between file and index was temporary, the loss was not.
  Root cause was a collision between two individually-correct behaviours:
  `render_projection` is files-first by design (a user's on-disk edits must
  survive `link`/`tag`/`activate`), and it discarded whatever body these
  three commands handed it. The three CLI call sites and the MCP `deprecate`
  handler now use the forcing variant, safe only there because a
  file→store sync always runs immediately before. Recovery for anyone
  already hit by this: `forgeplan update <id> --body @path` projects
  correctly and restores the section by hand.

- **The embedding correctness oracle ran in CI exactly zero times since it
  was written** (PROB-102). `tests/embedding_reference.rs` pins the engine's
  output against pre-tract values from the v0.35.0 ONNX → tract swap it
  exists to catch; the file is entirely behind `semantic-search`, so
  `check`/`clippy` compiled it and `cargo nextest run --workspace` — invoked
  without the feature — never even built it into that run. A new CI job
  runs it in isolation with the model cached across runs, and converts the
  oracle's normal quiet local-dev skip (a missing model reads as PASS, not
  skipped) into a loud failure for this job specifically — a cold cache
  proving nothing would otherwise reproduce the exact defect being closed,
  one layer down.

### Internal

- ADR-025 (orchestration sits above ForgePlan; per-surface dispositions) and
  ADR-026 (storage classes for machine-written records) resolve two vNext
  audit blockers that required a human decision. EVID-169 records the basis.
- PROB-104: a leaf pack with an evidence neighbour reports the neighbour's
  score. Recorded, not yet fixed — found while scoping this release, not
  introduced by it.

### Security

33 open Dependabot alerts at release time (8 high / 15 medium / 10 low), one
Rust, 32 npm — full triage in
[`docs/operations/dependabot-triage-2026-09-08.md`](docs/operations/dependabot-triage-2026-09-08.md).

- **`lru` LOW (GHSA-rhfx-m35p-ff5j) — accepted-with-justification, carried
  forward.** The only consumer is `tantivy 0.24.2`, which pins `lru 0.12.x`;
  the fix landed in `0.16.3`, a major bump only `tantivy` can take. Forgeplan
  never constructs an `lru` cache or calls the affected method. Same verdict
  as v0.33.0 through v0.36.0.
- **All 32 npm alerts — scheduled.** Confined to `website/`, a statically
  generated docs site shipping no server and no part of any released
  artifact. One of them (#442) carries an `astro` 6→7 major inside a
  Dependabot group PR opened before the `Website build` CI gate existed — its
  green checkmarks don't include the one check that would exercise a
  two-major jump. Filed as #485 rather than merged on stale-green.
- `cargo-deny` (`security` workflow) is **green on `dev`** — checked directly
  rather than inferred from an empty Dependabot list, because RustSec is not
  mirrored into Dependabot and that gap has cost this project a red `dev` gate
  twice before (v0.34.0, v0.35.0) without Dependabot ever showing a symptom.


## [0.36.0] - 2026-09-04

Sprint headline: **Things that reported success while verifying nothing.** Every defect here behaved correctly — search returned plausible results, hints were runnable, the release built green — which is exactly what hid them.

Scope note for scripted consumers: **one new CLI flag** (`setup --skip-hooks`), **two new config keys** (`llm.timeout_seconds`, `llm.reason_timeout_seconds`), no new MCP tool (still 73). Two output changes worth knowing about: `embed` now prints `N embedded, M already current, K failed`, and `forgeplan setup` now **writes git hooks into your repository** — that side effect is why this is a minor bump rather than a patch.

### Fixed

- **`plugins doctor` printed an install command that does not exist** (#351). It emitted
  `claude plugin install <name>`; the real invocation is `/plugin install <name>@<marketplace>`.
  Same shape as #348 — a remediation PRD-071 obliges an agent to run verbatim, which cannot work.

  Bigger than the issue described. The wrong string lived in three files, **a test asserted it**
  (so anyone fixing it got a red build and reverted — the identical mechanism that kept #348
  alive), and the plugin name was derived by slicing the command's last token, so changing the
  command silently turned the display line into "requires autoresearch@claude-code-workflows
  plugin". `hints.rs` now reads the install command from the registry, which is what its own
  comment had promised and never done.

- **`git pull` left the semantic index describing the state before it** (PROB-097, EVID-167).
  Measured on three real clones through a bare repo, not reasoned about: after a colleague
  rewrote a note and pushed, `git pull` followed by a search returned the **deleted** content at
  0.81. `git-sync` fixed it and always could — the defect was that the command is documented
  **nowhere**: zero matches in CLAUDE.md, `docs/`, `docs/operations/` and the shipped `/forge`
  skill. `forgeplan setup` now installs `post-merge` and `post-checkout` hooks, so a plain
  `git pull` retires the stale vector by itself and names what remains.

- **`forgeplan link` emitted `Next: forgeplan score-all`, a command that has never existed**
  (#348). The real one is `forgeplan score --all`. PRD-071 obliges an agent to run `Next:`
  verbatim, so this spent a turn on an error every time.

  Worth recording why it survived for months: **a test asserted the broken hint.**
  `cli_reff_cache_invalidation.rs` required exactly `Next: forgeplan score-all`, so anyone
  fixing it got a red test and reverted. A test pinning a wrong contract is worse than no test —
  it actively defends the defect.

- **Semantic search served vectors of text an artifact no longer contained** (PROB-093,
  EVID-164). Two failure modes, one root cause: nothing on the write path touched the
  embedding. A rewritten artifact kept matching its old body — measured on a note rewritten
  from submarine navigation to sourdough baking, the *deleted* subject still scored **0.80**
  (unchanged to the hundredth) while the actual content scored 0.62. The artifact matched what
  it did not say better than what it did.

  `update_body` now retires that vector. Cleared rather than recomputed: a null vector is a
  state the tools can see and report; a wrong one is detectable by nothing.

- **`forgeplan embed` re-encoded all 400+ records to index one** — 13m18s here, which is
  exactly why a manual step nobody was reminded about did not get run. It now skips records
  whose vector exists and whose content hash still matches. The machinery for this had been in
  place and inert: `compute_body_hash` was defined and **called from nowhere**, so the
  `body_hash` column stayed null and there was nothing to compare against.

- **`forgeplan search --semantic` now says what it could not see** — the count of artifacts
  with no vector, in both text and JSON (`unindexed_artifacts`). Printed after a non-empty
  result list on purpose: "no results" prompts doubt, ten results with a silent hole read as
  the whole answer.

- **The claim hint told agents to take each other's claims** (PROB-095, EVID-165). On an
  ownership mismatch, `Fix:` offered `--force` — the orchestrator override that drops a claim
  regardless of holder. PRD-071 obliges an agent to run `Fix:` verbatim, so the hint contract
  instructed peer agents to break the coordination they had just collided with. `Fix:` now
  names the holder (`--agent <held_by>`); force moved to an explicit `Or:` line. The lock
  itself was never broken — this was a working lock shipped with instructions for picking it.

- **The `/forge` skill described memory as a key-value store** (PROB-094, EVID-165). It is
  not, and two of its three documented commands failed outright (`remember "key" "value"`,
  `recall --list`). `setup-skill` ships that file to every user. Rewritten against the real
  contract: save a sentence, find it by a word inside it, list everything with a bare `recall`.

- **`forgeplan reason` could not complete on a correct configuration** (PROB-096, EVID-166).
  ADI is REQUIRED at Deep and Critical depth, and it died on a hardcoded 120s budget while the
  error blamed the config. Measured before choosing a replacement: an 18s floor for a one-word
  round trip, **237s** for a real ADI prompt, **303s** end to end. Short by 2–3x, not
  marginally.

### Added

- **PROB-099 / ADR-024 — the `--json` contract, decided and handed off, not shipped.** Measured:
  82 commands, 35 with `--json`, **118 hand-rolled `serde_json::json!` blocks across 36 files and
  zero shared helpers**, `_next_action` in 71 of them, and `--json` does **not** survive a
  failure — an agent asking for machine output gets prose exactly when it most needs to know what
  went wrong.

  Adding the flag to the other 47 would have made it worse: 82 disagreeing formats instead of 35,
  frozen as a public contract the moment agents depend on it. The envelope and a centralised
  failure path are built and proven but deliberately withheld, because the half-migrated state
  lies louder than the original defect — the flag would be *accepted* by all 82 commands and
  *honoured* by 35. See `docs/handoff/json-contract-handoff.md`.

- **`scripts/check-doc-command-drift.sh` now scans emitted hints, not just documentation.**
  It could never have caught #348: that string lives in Rust source. It now checks the surfaces
  PRD-071 actually defines — `with_action`, and `Next:`/`Fix:`/`Or:` lines.

  The first run reported **18 drifts**; after checking the checker, **1** was real. Thirteen were
  it not understanding nested subcommands (`--yes` belongs to `playbook run`, and it asked
  `playbook`), four were prose from comments read as command names. The number 18 was worth
  nothing until the tool had been verified — **17 of 18 findings were defects in the tool, not
  the code**. Now 83 checks, 0 drifts.

- **Git hooks via `forgeplan setup`** — `post-merge` and `post-checkout`. They resolve the hooks
  directory with `git rev-parse --git-path hooks` rather than assuming `.git/hooks` (in a
  worktree `.git` is a file, and `core.hooksPath` can redirect); they never overwrite a hook they
  did not write; they cannot fail the git operation; and they deliberately do **not** run `embed`,
  because a pull that stalls for minutes on a 2.1 GB model is worse than the problem. `--skip-hooks`
  opts out. Cost measured first: `git-sync` is 1.4s on 411 artifacts.

- **`llm.timeout_seconds` and `llm.reason_timeout_seconds`** in `config.yaml`. The general
  budget stays 120s — short calls were never the problem and a wedged `route` should still
  fail in seconds. ADI defaults to 600s. The original reasoning behind the hardcoded value
  holds: production behaviour is still not driven by environment variables, because
  `config.yaml` is committed and reviewed. Verified: `reason` completes in 5m03s.

- **`scripts/cli-surface-exercise.sh`** — all 82 commands on a real binary in a throwaway
  workspace, asserting on output rather than exit status. `smoke-test.sh` covered 21; the gap
  is where PROB-093 lived. Commands needing a model or an LLM key report `EXTERNAL`, kept
  separate from `PASS`, because folding them in is how a harness starts lying.

- **`scripts/check-doc-command-drift.sh`** — every `forgeplan …` example in CLAUDE.md and the
  shipped skill must name a real subcommand with real flags. 59 examples, 0 drifts. Both run
  in CI now: a gate that does not run is how PROB-093 survived months of green boards.


## [0.35.0] - 2026-09-03

Sprint headline: **Semantic search actually ships. The embedding engine is now `tract` — pure Rust — and `semantic-search` is compiled into all five release binaries for the first time.**

Until this release, no published binary carried vector search at all. Not Homebrew, not `install.sh`, not any GitHub Release, on any target, for the entire life of the cargo-dist pipeline. The feature existed in the source and was absent from every build, and it failed silently: search fell back to keyword matching and said so in a line that was easy to miss.

The cause was structural rather than a bug. ONNX Runtime is C++, linked at build time from a prebuilt someone else compiled, which has to match our build environment — and it matched on **one target out of five** (EVID-158). Since cargo-dist publishes nothing when any target fails, enabling the feature did not degrade the release; it cancelled it. A pure-Rust engine compiles wherever our binary compiles, so the whole mismatch class is removed by construction rather than worked around per platform. EVID-163 confirmed **5 of 5** by measurement.

Scope note for scripted consumers: **one new CLI command** (`forgeplan setup`), no new MCP tool (still 73). One **breaking** change — `embedding.model` now accepts only `bge-m3`. No data migration: dimension, ordering and scores are unchanged, so existing indexes stay valid.

### Changed

- **The embedding engine is now `tract` — pure Rust — and `semantic-search` ships in the
  released binaries** (PRD-084, RFC-013, EVID-159/160/161; supersedes ADR-022). Until now no
  published binary carried vector search at all: the engine was ONNX Runtime, linked at build
  time from a prebuilt that has to match our build environment, and it matched on one release
  target out of five (EVID-158). A Rust dependency compiles wherever our binary compiles, so
  the whole class of mismatch disappears rather than being worked around.

  What this means if you install from Homebrew, `install.sh` or a GitHub Release: semantic
  search is present. Run `forgeplan setup` once per machine to fetch the model (~2.1 GB) —
  the binary carries the engine, not the weights.

  Vectors are unchanged. The replacement was verified against embeddings captured from the old
  engine before it was removed, over six cases spanning Russian, English, mixed script, empty
  and whitespace-only input, and a body past the truncation boundary: maximum deviation
  7.0e-07, which is float32 precision. An existing index stays valid and needs no rebuild —
  the same query returns the same artifacts, in the same order, with the same scores.

- **⚠️ `embedding.model` accepts only `bge-m3` for now** (PROB-091). The previous twelve
  values are rejected with a message naming the supported set rather than silently
  substituted. The reason is worth stating plainly: pooling differs per model — BGE families
  pool on the CLS token, the E5 and MiniLM families pool on the mean — and running a
  mean-pooled model through CLS pooling does **not** fail. It returns plausible vectors
  computed the wrong way, and search keeps working while quietly ranking nonsense. Widening
  the list is contained work per model (repo, pooling, captured reference) and is tracked in
  PROB-091.

- **Indexing is slower; search is not meaningfully so.** Measured on 403 artifacts, same
  corpus and machine, both engines run back to back (EVID-160): a full `forgeplan embed` takes
  **13m18s against 4m42s** — 2.83x. A single search query encodes one short string, where the
  difference is dominated by process start-up. Cold start did regress: `search --semantic`
  takes ~2.0–2.7s against ~1.5s before, and reached 8.3s in one of three runs with the weights
  evicted from the OS page cache, because tract parses the graph on every process launch.

- **The model-size figure was wrong in five places** and is now stated from one constant. The
  tree variously claimed ~150 MB and ~600 MB for a model that measures **2.1 GB** on disk.

### Removed

- `fastembed`, `ort` and `ort-sys` are gone from the dependency tree — verified through
  `cargo tree` and `Cargo.lock`, since a dependency that merely stops being called still
  carries the linking problem this change exists to remove. The release binary is **56.5 MB**,
  10.7 MB *smaller* than the ONNX build.

- The `libc++` linkage check in `RELEASE-PROTOCOL` is replaced rather than deleted. It read
  "libc++ present ⇒ the feature is present", which inverts under pure Rust: that library is
  legitimately absent from a binary that **does** carry semantic search. The note explains why
  reviving it would report every correct build as broken.

### Added

- **`forgeplan setup`** — one command, run once per machine, that fetches the embedding model
  and creates the `fpl` alias. The alias half matters only for `cargo install`: brew and
  `install.sh` get it from cargo-dist's `bin-aliases`, but cargo has no post-install hook, so
  a source install used to end up with `forgeplan` and no `fpl`. Both halves are idempotent,
  `--skip-model` and `--skip-alias` opt out of either, and an existing `fpl` on your PATH is
  never overwritten.

- **The three non-automatic setup steps are now at the top of the install docs** (README plus
  both locales). Installing the binary does not fetch the model, does not install the FPF
  corpus, and does not install the agent plugins — and all three failures are silent. Each now
  carries what it costs to skip, because "search returned results" and "search returned the
  right results" look identical from the outside.

- **CI builds the website.** Six workflows, none of which touched `website/`, which is how a
  malformed frontmatter block broke `astro build` on `dev` from v0.34.0 onward without
  anything going red. No path filter, for the same reason already recorded on the MCP
  tool-count gate (#421): scoping a docs gate to docs paths means the PR that breaks it is the
  PR that skips it.

- **CI compiles the `semantic-search` config.** The default config never built the embedding
  code — so the correctness oracle was not merely skipped in CI, it was never compiled, and a
  change that broke the engine would have gone green on every check. `cargo check` and
  `cargo clippy` now run with the feature. Running the oracle still needs the 2.1 GB model and
  stays a deliberate local gate; the test file says so in its own module doc rather than
  leaving a reviewer to assume CI covers it.

### Fixed

- **`forgeplan fpf ingest` could not find the knowledge base** (PROB-092). The resolver looked
  for `~/.claude/skills/fpf-simple/sections`; the marketplace ships the skill as
  `fpf-knowledge`, and no `fpf-simple` directory exists anywhere. The loop closed neatly —
  `fpf search` answered "no matches, run ingest", and ingest answered "spec not found, install
  fpf-simple". Escaping it required knowing about `--path` *and* the right path, which was
  written only in the source. The resolver now takes a list of candidate names (current first,
  the historical one still accepted so older installs keep working) and the error names every
  directory it looked in. Predates this release's engine work; found while re-verifying CLI
  surfaces after the swap.

  The docs were worse than silent: both locales claimed the FPF spec is "bundled inside the
  Forgeplan binary". It is not and never was.

- **The model cache was duplicated per project** (PROB-089). Weights now live once in the
  platform cache directory and are shared across every workspace, rather than one 2.1 GB copy
  per repository.

### Security

- **`h2` 0.4.13 → 0.4.19** (RUSTSEC-2026-0258): empty DATA frames were queued without limit,
  so an undrained stream could grow unboundedly or panic on length overflow. Low severity,
  reached only transitively through `reqwest` → `hyper`. Named update; 230 other dependencies
  untouched.

  Worth recording *how* this was found, because it is the second occurrence: the `security`
  workflow had been failing on `dev` across three consecutive merges, and nobody was notified,
  because **RustSec advisories are not mirrored into the Dependabot feed**. `cargo-deny` is a
  separate gate and has to be run deliberately. The same blind spot hid RUSTSEC-2026-0204 for
  11 days before v0.34.0.

- **`chacha20` 0.10.1 → 0.10.2** — 0.10.1 was yanked from crates.io. Not an advisory, a
  separate `cargo-deny` failure class, and it kept `security` red on `dev` *after* the h2 fix
  had already landed.

  It survived the first pass because the local check was weaker than the CI one: CI runs
  `cargo deny --all-features`, and `chacha20` is not in the default feature tree, so a plain
  `cargo deny check` reported all four gates green while CI failed. **Reproducing a CI gate
  means running the command CI runs, flags included** — a green local run of a different
  command proves nothing about the red remote one.

- Dependabot at release time (RED-LINE #10): 31 open alerts — 6 high, 15 moderate, 10 low.
  All but one are npm packages used solely by the marketing website (`astro`, `vite`, `sharp`,
  `mermaid`, `dompurify`, `esbuild`, `js-yaml`, `nanoid`, `@babel/core`, `postcss-selector-parser`,
  `@astrojs/rss`) and reach no shipped binary; **scheduled**, not addressed here, to avoid a
  blanket `npm update` that has broken the site build before (peer-major conflict between
  `@tailwindcss/vite` and `astro`). The one Rust alert, `lru` (LOW), is **carried** for the
  third release running. All four `cargo-deny` gates — advisories, bans, licenses, sources —
  pass.


## [0.34.0] - 2026-08-17

Sprint headline: **Artifact integrity — R_eff now scores an artifact's *current* evidence only (breaking), code-claiming Evidence is verified against the real git delta, and the identity/collision class is closed across `update`, `reindex` and the anomaly detectors.**

Scope note for scripted consumers: this release adds **no new CLI command, no new CLI flag and no new MCP tool** (still 73). The new user-facing surface is one **config key** (`integrity.evidence_provenance_gate`), three optional **EvidencePack body fields** (`base_sha` / `result_sha` / `changed_paths`), and the behaviour changes listed under **Changed** — two of which alter existing scores and one of which rejects a previously-accepted command.

### Added

- **Git-delta provenance for code-claiming Evidence** (PRD-082, #360, PRs #423 + #428, EVID-150/151) — an EvidencePack may declare `base_sha`, `result_sha` and `changed_paths` alongside `verdict` / `congruence_level`, and `forgeplan activate` re-derives the claim against the real git delta (`git diff --merge-base --name-only --no-renames -z`) instead of trusting the executor's self-report. Verify the artifact, not the claim. Five verdicts: `NotClaimed` (no provenance fields — every pack written before this release; never a failure), `Verified`, `EmptyDelta`, `PathMismatch`, `Incomplete`. The central case is deliberately strict: **green tests over an empty delta are a null result, not a pass.** Both refs are validated against argument injection (CWE-88). The gate does not run tests and does not own the worktree (ADR-019) — it establishes that the claimed change exists, nothing about its quality.
- **`integrity.evidence_provenance_gate` config key** — `block` (refuse activation, artifact stays `draft`) / `warn` (activate and surface the discrepancy — CLI on stderr, MCP inside the success payload) / `off`. Default **`warn`**, so an existing workspace sees advice, not a wall. `activate --force` bypasses it. An unresolvable SHA — hallucinated, or real but absent from a shallow clone — only ever warns: the two cannot be told apart locally without a network fetch (ADR-019).
- **`unbacked_displacement` anomaly detector** (#437) — flags a `refutes`/`weakens` pack that went terminal with **no** `supersedes` successor while an artifact it informs is still live. Honest displacement carries the successor edge and stays quiet; deprecating a duplicate `supports` pack stays quiet.
- **Duplicate-id collision detection in `reindex`** (#394, PR #429) — two `.md` files claiming the same frontmatter `id` are now reported loudly (both paths, a resolution hint, and a count in the summary line) instead of one silently overwriting the other in `read_dir` order. Deliberately non-fatal: a fresh `git clone && forgeplan reindex` on a repo that already carries a collision still completes — the silence was the bug, not the completion.
- **`GIT_AUTHOR_NAME` / `GIT_AUTHOR_EMAIL` author tier + Memory as a graph citizen** (PR #412) — memory entries resolve through the normal id path and carry a real author in listings.

### Changed

- **BREAKING — R_eff scores an artifact's *current* evidence only** (ADR-020, #436, PR #437, EVID-154). The weakest-link `min()` now excludes packs with a terminal lifecycle status (`superseded` / `deprecated`). Previously a displaced `refutes` pack pinned R_eff to **0 forever**: no honest recovery existed after a fix was re-verified, which pressured agents into editing historical verdicts rather than the code. Displacement is auditable — skips are logged in `factors`, and the pack stays listed (`excluded from min` in CLI text, `excluded: true` + `status` in JSON/MCP). All-terminal degrades to "no active evidence"; recovery requires the replacement pack to be **linked**, not merely to exist. **Draft evidence still counts** (it is the normal pre-activation state of a fresh measurement) and an **active `refutes` still zeroes the score** — eligibility changed, aggregation did not.

  *Migration:* scores are correct after this change; the previous values were silently wrong — they answered "worst thing ever recorded", not "current reliability". Cached `r_eff_score` recovers on the next `forgeplan score` of the artifact, and `supersede`/`deprecate` of an evidence pack now rescores the artifacts it informs automatically. **Measured impact on this repo: 82 of 89 scored artifacts land at R_eff ≥ 0.5, and exactly one (PRD-005) drops to 0.00** — its only pack was `deprecated` years ago, so the new score reveals a real documentation debt that the old formula had been masking. Expect the same shape in your workspace: a small number of artifacts whose evidence was retired without replacement.

  Aligns the evidence path with the dependency path (ADR-002, which is unchanged and still governs dependencies) and with the source methodologies — quint-code filters `Verdict != "superseded"` out of its weakest-link summary (`decision.go:818`, citing FPF F.10:6.1), and FPF's Window discipline scopes a refutation to its own Window with Refresh as the recovery path.

- **BREAKING — `update --status superseded|deprecated|active` is rejected** (CLI and MCP, PR #437). Once terminal status became score-relevant, a raw metadata write became a one-call score-laundering vector: it bypassed transition validation, required no successor, created no `supersedes` edge and left no journal entry (over MCP it was even accepted from `draft`). Both surfaces now redirect to the lifecycle verbs — `forgeplan supersede <id> --by <new>` / `forgeplan deprecate <id> --reason "…"` / `forgeplan activate <id>`. `--status draft` remains a plain metadata write; it is score-neutral and doubles as the recovery path after an accidental status change.
- **`supersede` / `deprecate` of an evidence pack rescores the artifacts it informs** (PR #437) — no stale-cache window between displacement and the recovered score.
- **Anomaly detectors stop crying wolf** (PR #433) — `mistyped_based_on` no longer fires on evidence→**evidence** `based_on`, which is legitimate precedent lineage; its description no longer claims a "CL penalty cascade" (`based_on` and `informs` score identically, both CL2 — the old wording was simply false). `weakest_link_unresolvable` is scoped to decision kinds, so evidence and notes — whose `R_eff=0` is inherent, not a resolvable weak link — no longer fire. **On this repo: 140 → 34 anomalies, 0 high, 0 medium**, and every survivor is a genuine active decision artifact at R_eff 0.
- **`health` no longer flags terminal artifacts as At Risk** (PR #431) — a `deprecated`/`superseded` artifact is closed: its R_eff is frozen and the suggested `forgeplan score <id>` next-action could never clear it.
- **Artifact identity survives `update`** (#418, PR #424) — the identity triple (`slug` / `predicted_number` / `assigned_number`) is written to the canonical frontmatter block and carried forward across body updates instead of being destroyed with the template-derived second block.

### Fixed

- **Silent data loss on same-slug title edits** (#419, PR #424) — `update --title` computed the old projection path and deleted the file it had just written when the new title slugified identically (case- or punctuation-only edits). The rename-aware helper now no-ops in that case.
- **Two live duplicate-id collisions in this repo** (PRs #430, #434) — `PRD-012` (an unfilled template stub shadowing the active artifact) and `EVID-143`/`EVID-149`/`EVID-150` (independent branches minting the same predicted number). Resolved by git-first precedence with the later pack re-minted; the graph now carries 0 collisions across 394 artifacts.
- **MCP tool-count drift detector was blind to hyphenated Russian text and docs-only PRs** (#421, PR #425) — it reported green while a scanned RU page stated a stale count.
- **ADR-013 was invisible to the graph** (PR #432) — the CI security-gate decision had no YAML frontmatter, so `forgeplan get ADR-013` returned not-found and `reindex` logged a parse error. Recovered, evidenced (EVID-153) and activated.
- **`forgeplan health` counted terminal artifacts toward evidence coverage** — `gaps`, `journal` and `context` now reason over the same non-terminal population as the scorer, so an all-displaced artifact classifies as "no active evidence" instead of "weak evidence", and a displaced expired pack no longer pins `has_stale` forever (PR #437).

### Security

- **RUSTSEC-2026-0204** — `crossbeam-epoch` 0.9.18 → **0.9.20**. Invalid pointer dereference in the `fmt::Pointer` impl for `Atomic`/`Shared`; reaches the tree twice transitively (`tera → globwalk → ignore` and `fastembed → image → exr → rayon-core`). This had been **failing the `security` (cargo-deny) workflow on `dev` since 2026-08-06** across five consecutive runs. Worth stating plainly: **RustSec is not mirrored into GitHub's Dependabot feed**, so the alerts UI showed nothing the whole time — for a Rust project, cargo-deny is a separate, non-optional gate.
- **GHSA-4w2j-m93h-cj5j (HIGH)** — `quinn-proto` 0.11.14 → **0.11.16**. Remote memory exhaustion via unbounded out-of-order stream reassembly; transitive through `reqwest → quinn`.
- **GHSA-7gcf-g7xr-8hxj** — `serde_with` 3.18.0 → **3.22.0**. `KeyValueMap` serialization panic on an empty sequence; transitive through `lancedb`.
- **Score-laundering vector closed** — see the `update --status` rejection under **Changed**, plus the new `unbacked_displacement` detector for the successor-free `deprecate` channel that remains legitimately open.
- **Dependabot triage (RED LINE #10)** — 42 open alerts at cut time (12 HIGH / 20 MEDIUM / 10 LOW). Rust: 2 **addressed** above; `lru` LOW **accepted-with-justification** (pinned at 0.12.x by `tantivy 0.24.2`, fix needs a major bump only tantivy can take; Forgeplan never constructs an `lru` cache or calls `IterMut`). npm: all 39 **scheduled** — they are confined to `website/`, the statically generated docs portal that ships no server and is part of no released artifact, and a blanket `npm update` there is a known build-breaker (peer-major vite conflict, PR #401), so it needs its own PR with a full site build. Full reasoning: [`docs/operations/dependabot-triage-2026-08-17.md`](docs/operations/dependabot-triage-2026-08-17.md).

### Internal

- **ADR-020** records the scoring decision (refines ADR-002, which survives unchanged), including the anti-laundering bounds across all four displacement channels — gated `update`, successor-carrying `supersede`, detector-bounded `deprecate`, and the pre-existing `unlink` residual deferred to vNext FPV-06.
- **Adversarial audits shaped this release.** The ADR-020 change was audited (3 lenses, every finding skeptic-verified) at **14 confirmed / 4 refuted**, and the confirmed set — including the `update --status` BLOCKER — was closed before the branch was ever pushed. Earlier, an audit of the #394 fix caught a dangling `Refs:` pointer, and a health-debt triage caught that three "obvious" `based_on` fixes would have corrupted the graph.
- **Documentation.** The R_eff semantics propagated to CLAUDE.md, six methodology documents (EN + RU) and five website pages (EN + RU); the provenance fields and the new config key are documented in EVIDENCE-PROTOCOL (EN + RU), the evidence template, CLAUDE.md and the website configuration reference. `RELEASE-PROTOCOL` and the `dependabot-triage-*` convention were missing from `docs/README(.ru).md` and are now indexed.
- **vNext design pack imported** (PR #426, EPIC-009, ADR-019) — 91 files under `docs/vnext/engineering-contract-layer/` describing the engineering-contract layer (WorkContract → ExecutionReceipt → EvidenceBundle → VerificationVerdict). Imported as reference material only: its own 13-agent adversarial audit returned **NEEDS_REWORK** (EVID-149), so no FPV issues were filed and neither EPIC-009 nor ADR-019 is activated — ADR-019 declares `contradicts ADR-009`, which is a human decision.
- **Task List Discipline** added to CLAUDE.md (PR #427) — in-flight work becomes a task before code is touched, findings become artifacts rather than prose, and `completed` means the verification was re-run, not that an agent reported success.
- **PROB-085 / EVID-155** — core tests mutate the process cwd (`config/types.rs`, 16 `set_current_dir` calls) and race `git::tests`, which read `Path::new(".")`. Differential proof: parallel run fails, `--test-threads=1` gives 51/51. Test-only, CI-green; filed so it is not re-diagnosed as a regression.
- **GitHub Actions pinned with truthful SHA comments** (PR #409); `notify` 8 upgrade (PR #408); workflow SHA comment corrections (PR #407); `sha2` 0.11 (PR #319).
- **Counts at this release:** 81 CLI commands, 73 MCP tools, 3243 tests + 9 doc-tests (CI `nextest`, 7 skipped), 394 tracked artifacts.

## [0.33.0] - 2026-06-04

Sprint headline: **MCP worktree-aware routing (PRD-078) + read-after-write correctness investigation (PROB-078 refuted) + dogfood-driven CLI hardening.**

### Added

- **Worktree-aware MCP routing** (PRD-078 / ADR-015 / ADR-016) — `forgeplan_get`, `forgeplan_update`, and the other store-resolution MCP tools accept an optional absolute `workspace` parameter so an agent running in a linked git worktree reads/writes the correct `.forgeplan/`. Writes use a strict multi-worktree detection gate (structured `-32602` error when ambiguous); reads fall back softly. Closes PROB-072 (sub-agents writing to the wrong repo).
- **Duplicate-id detector in `scan-import`** — surfaces colliding artifact ids (same `KIND-NNN` across multiple files) as a warning instead of silently importing one and dropping the other.
- **`claude-code` LLM provider** (ADR-017) — an opt-in, keyless LLM provider that reuses your local `claude login` session via `claude --print`, so the in-Claude-Code workflow needs no second paid API key. **Personal/local use only** — it draws from your Claude plan under Anthropic's Terms (not free), each call is a new headless session (auth, not context), and ForgePlan does not spoof the Claude Code client identity. Guarded: prompt fed via stdin (dash-leading prompts inert), charset-gated model (argv-injection defence), recursion guard, env hygiene, no auto-tool grant. Never auto-selected — set `provider: claude-code` explicitly. Prefer `ollama` for key-free local use without the ToS boundary. See `docs/operations/LLM-PROVIDERS.md`.

### Fixed

- **CRITICAL silent data loss (#350)** — `forgeplan_update` / `forgeplan_discover_finding` with `body=@/path/file.md` stored the literal `@path` string instead of the file's content; the loss was invisible until a later `forgeplan_get`. The MCP tools now expand `@file` to its content (CLI parity) and error loudly on a missing file.
- **`claim` without `--agent` always failed** — the default agent-id `cli/<version>` contained a `/`, which the agent-id validator rejects. Default is now `cli-<version>`.
- **`progress <id> --json` ignored the id** — the JSON path returned all artifacts; it now scopes to the requested id.
- **`playbook validate <name>` did not resolve playbook names** — it required a full path (unlike `show`/`run`). Names now resolve via the same discovery.
- **`order` mislabeled non-active artifacts** — deprecated/superseded artifacts printed as `(draft, …)`; they now show their real status.
- **`activity` / `activity-stats` hint loop** — the "try a wider window" hint unconditionally suggested `--since-hours 720` even at the maximum window, looping hint-following agents; it is now suppressed at the max window.
- **Stale-cache hardening (PROB-075)** — bounded retry budget + exponential backoff on transient LanceDB staleness, a refresh rate-limit/debounce, and a typed `lancedb::Error` downcast so artifact bodies echoing a "Not found:" marker no longer trigger spurious refreshes.

### Security

- **openssl 0.10.79 → 0.10.80** (Dependabot alert #34, MEDIUM) — potential out-of-bounds write in `CipherCtxRef::cipher_update_inplace`.
- **Supply-chain hardening (PROB-070)** — all GitHub Actions `uses:` pinned to 40-char commit SHAs; CI-gate `continue-on-error` theatre removed.

### Internal

- **PROB-078 (MCP read-after-write staleness) investigated and REFUTED** — the reported "stale body after your own write in the same session" was an artifact of an unreliable hand-rolled stdio-printf repro client, not a product bug. Read-after-write is correct at every layer, proven by 7 new regression tests across three layers: store-level reopened-handle, in-process MCP (`McpFixture`, incl. a two-store probe), and the **real `forgeplan-mcp` binary over real stdio** via the rmcp child-process transport (incl. a byte-exact replica of the original repro). These tests are permanent read-after-write guards and replace a previously weak Journey-1 e2e assertion (content-match, not non-empty).
- **Latency measured (PROB-073)** — multi-worktree detection ~12 ms p95; create-roundtrip hot spot is the LanceDB commit (~7 ms). Accepted as documented behavior for v0.33; no code change.
- **Dependabot triage (RED LINE #10)** — openssl fixed (above); `lru` LOW (alert #3) carried accepted-with-justification (requirement pins 0.12.x; the 0.16.3 fix needs an out-of-scope major bump; no exploit path in our usage). Deferred to v0.34: lancedb 0.30 (storage core — untested major bump, highest regression risk), sha2 0.11, notify 8, arrow-schema 58. schemars 1.x remains a separate scoped sprint (#318).

## [0.32.1] - 2026-05-21

**Hotfix release.** v0.32.0 shipped with a Cargo.toml regression that prevented Windows binary publication via cargo-dist. macOS / Linux binaries also did not publish because cargo-dist exits the entire workflow when any target fails. No semantic / behaviour changes — purely a build-time dependency placement fix.

### Fixed

- **Windows build** — `tera` / `walkdir` / `globset` were accidentally placed inside the `[target.'cfg(unix)'.dependencies]` block (commit `a3b6ed3` audit-r3 closure on 2026-05-20 when adding `libc` for `O_NOFOLLOW`). The three crates are cross-platform and used unconditionally in `src/ingest/` and `src/projection/`. Moved back into the canonical `[dependencies]` block; only `libc = "0.2"` remains unix-gated. cargo-dist v0.32.0 Release workflow failed with 20 `error[E0432]/E0433]` "cannot find module or crate" errors on `x86_64-pc-windows-msvc`; v0.32.1 Release workflow re-triggers and publishes all four target binaries plus the homebrew-tap formula bump.

### Internal

- v0.32.0 GitHub release page has zero binary assets (visible blocker). v0.32.1 supersedes it for distribution; the v0.32.0 tag remains on `main` as the canonical commit but should not be referenced for installation. Users on Homebrew get the upgrade once cargo-dist updates `ForgePlan/homebrew-tap` Formula/forgeplan.rb (automated, no human intervention).
- Catch-up doc updates from PR #317 (was on `dev` only): CLAUDE.md `Current status` refreshed to v0.32 banner; README dogfood table refreshed to current counts.

## [0.32.0] - 2026-05-20

Sprint headline: **Epic #287 brownfield extraction surface + 3 pre-Epic issues (#286/#288/#289) + 6 dogfood-discovered issues, closed inline across multiple adversarial audit rounds.**

Three parallel sprints landed into one release:

### A. Issues #286 / #288 / #289 — pre-Epic methodology hardening

- **Link upsert + `forgeplan_unlink` MCP tool** (issue #286) — `forgeplan_link`
  gains optional `replace: bool` parameter. When true and an edge between
  `(source, target)` already exists with a different relation, the old edge
  is replaced (audit-r2 ordering: add new first, then delete old, so a
  partial failure leaves the OLD edge intact). Used to fix mis-typed
  `based_on` ↔ `informs` relations that previously cascaded a CL penalty
  through R_eff with no MCP-safe recovery path (only `forgeplan_delete`
  would work, destroying the artifact). New `forgeplan_unlink` tool +
  `forgeplan link --replace` CLI flag. The `LinkResponse.auto_activated`
  field is new (see #288 below); consumers using
  `#[serde(deny_unknown_fields)]` need to relax that.
- **Pipeline hygiene primitives** (issue #288) — `forgeplan_link` gains
  optional `auto_activate_source_if_complete: bool`. When true and the
  source matches the canonical "ready to activate" predicate
  (`kind=evidence + status=draft + body has verdict + congruence_level`),
  it is silently promoted `draft → active`. Audit-r2 dropped the
  defunct `R_eff>0` check from the gate (evidence artifacts have no
  incoming evidence by design, so cached R_eff is always 0 — the check
  was dead code). Audit-r3 F1 unified this predicate as
  `lifecycle::ready_to_activate`, shared by auto-activate, the
  `stale_drafts.ReadyToActivate` health classification, and the
  `stuck_draft` anomaly. Response `LinkResponse.auto_activated:
  Option<String>` carries the id when the transition fires. Failure is
  non-fatal — the link itself already committed; tracing::warn fires
  and the response hints at manual retry. `forgeplan_health` gains
  `stale_drafts: Vec<StaleDraft>` (24h threshold default;
  `VerdictThresholds.stale_ready_drafts` default 5 → Unhealthy). Hint
  chain enhanced — when the link source is a complete-but-still-draft
  EVID, the response ends with `Activate: forgeplan_activate <id>` so
  the next step is unambiguous.
- **`forgeplan_anomalies` tool + v1 catalog** (issue #289) — new MCP tool +
  CLI command surfaces pipeline anomalies with structured severity + tier
  classification (auto / adi / user) so plugin-layer orchestrators
  (`/forge-cycle`, `/forge-cleanup`) can dispatch resolutions without
  re-classifying. v1 catalog: `stuck_draft`, `orphan_link`,
  `mistyped_based_on`, `missing_must_section`, `expired_evidence`,
  `weakest_link_unresolvable`, `phase_mismatch`, `circular_dependency`,
  `duplicate_artifact`. Filters: `kind` / `severity` / `since` (the
  last backed by a per-anomaly observed_at journal at
  `.forgeplan/anomalies-journal.jsonl`, audit-r2 lands true diff
  semantics; audit-r3 adds GC of resolved-anomaly entries +
  deterministic file ordering). CLI: `forgeplan anomalies [--kind X]
  [--severity Y] [--since TS] [--json]`. CLI JSON output emits
  `_next_action` matching the MCP wire shape (audit-r3 HIGH-1 closure
  for PRD-071 parity).
- **MCP tool count: 73 tools total in v0.32.0** (authoritative count via `#[tool(...)]`
  macro; drift detector fix in commit a3e52c4 — prior narrative cited wrong baseline).
  v0.31.x had 64. This release adds `forgeplan_unlink` (#286) and `forgeplan_anomalies`
  (#289) at section A (+2), plus 7 brownfield tools in section B (#287 Epic):
  `forgeplan_hypothesis_status`, `_promote`, `_coverage_business`, `_contradictions`,
  `_orphans`, `_interview_packet_draft`, `_ingest`. Net delta: +9 over v0.31.x (64 → 73).

#### A.1 Breaking changes (issues #286 / #288 / #289)

- **`forgeplan_core::dispatch::SerialEntry`** is now `#[non_exhaustive]`
  (CR-H3). Downstream Rust callers can no longer use struct-literal
  construction or exhaustive pattern-matching across crate boundaries —
  use `SerialEntry::new(id, reason)` instead. The JSON wire format is
  unchanged (serde keeps the same shape). Added `Display` impl rendering
  `<id> (<reason>)` for uniform CLI output.
- **`forgeplan_mcp::types::DispatchSerialEntry`** mirrors the same
  `#[non_exhaustive]` + `Display` + `new` contract (CR-H3). Added
  `From<forgeplan_core::dispatch::SerialEntry>` so server.rs can flatten
  the core type into the MCP DTO without manual destructuring.
- **Dispatch serial-queue reason phrasing** changed (CR-H4): `blocked by
  dependency on <PARENT>` → `blocked by dependencies: <PARENT>[,
  <PARENT>...]`. The new phrasing is plural even with one parent and
  lists every unresolved parent (sorted). Substring-matchers should
  switch from `"blocked by dependency"` to `"blocked by dependencies"`.

#### A.2 Fixed (issues #286 / #288 / #289)

- **CR-C4: `secrets.yaml` → `secrets.env`** — the template shipped by
  `forgeplan init` was named `.yaml` but contained shell `export` syntax,
  failing YAML lint and `serde_yaml::from_str`. Renamed to `.env`
  (dotenv/direnv convention) across all 7 code surfaces + 2 doc
  surfaces. Existing workspaces migrate via `forgeplan init --force`.
  Also removes the literal `sk-...` placeholder from the template — that
  prefix was raising TruffleHog/gitleaks false-positives on every CI run.
- **SEC-H1: backfill on existing workspaces** — `forgeplan init --force`
  now writes `.gitkeep` placeholders into every empty artifact subdir
  and creates the `secrets.env` template if missing. Idempotent — never
  clobbers a user-edited template containing real keys. Closes the
  migration gap for workspaces created before PRD-077 FR-001 / FR-002.
- **CR-H4: dispatch multi-parent blocker reason** — `forgeplan dispatch`
  and `forgeplan_dispatch` MCP tool previously reported a single
  arbitrary parent for blocked artifacts (`HashMap` collapsed
  multi-parent edges to last-seen target) AND counted `informs` as a
  structural blocker (the relation type was dropped in the lookup
  build). Both fixed by extracting `build_blocker_reasons_from_slice`
  to `forgeplan_core::dispatch` — CLI and MCP now share one
  implementation. The helper uses
  `graph::topological::is_structural_relation` (the same predicate
  `kahn_sort` uses), so the canonical structural-relation list
  (`based_on`, `refines`, `supersedes`, `contradicts`) drives both
  "what blocks the topo sort?" and "what blocks dispatch?" — they can
  no longer drift. Multiple parents are listed alphabetically:
  `blocked by dependencies: PRD-001, PRD-002, RFC-003`.

### B. Epic #287 — brownfield extraction surface

6 new `ArtifactKind` variants (`use_case`, `glossary`, `invariant`, `scenario`, `hypothesis`, `domain_model`) with Factum/Intent two-tier validation, 7 new MCP tools (`forgeplan_hypothesis_status` / `_promote` / `_coverage_business` / `_contradictions` / `_orphans` / `_interview_packet_draft` / `_ingest`), brownfield graph rendering (`forgeplan_graph --brownfield-only`), and a Hypothesis lifecycle state machine (parked → inferred → strong-inferred → verified → refuted with terminal absorbing states).

5 adversarial audit rounds — r4 (13 findings closed), r5 (8 deferred items closed inline), r6 (ARCH-H1 consolidation + PROB-069), r7 (full-branch review, 13 more findings), plus E2E coverage. **ADR-014** added for AnomalyKind catalog evolution policy.

Phase E (`forgeplan_render_canonical` + `forgeplan_export_rag`) split into [`marketplace#79`](https://github.com/ForgePlan/marketplace/issues/79) — those tools live in plugin layer (wrap brownfield-pack skills C10/C12), not core.

### C. 6 dogfood-discovered issues (#290..#295)

Collected from real-world workspace usage in `marketplace` repo, filed upstream, fixed in this release:

- **#290 `forgeplan_release_notes` split-repo discovery** — new `find_git_root` with 3-tier discovery (start → walk up bounded by `.forgeplan/` marker or 8 hops → walk down one level with symlink rejection and deterministic ordering). Fixes "not a git repository" failure when `.forgeplan/` and `.git/` are in different directories.
- **#291 `forgeplan_restore` target_status override** — new `apply_restore_with_target` accepts explicit `target_status` (`draft`/`active`/`deprecated`). Lifecycle FSM validates the transition before mutation. Response surfaces `restored_status` + `restored_status_source` so operators see exactly which state was applied.
- **#292 `forgeplan_discover_*` status field disambiguation** — added `session_status` (explicit session state) and `artifact_status` (always `draft` for newly-created findings) to all three discover tools. Legacy `status` field kept for backward compat (zero breakage on existing consumers). `_field_warnings` deprecation channel announces upcoming removal of legacy `status`.
- **#293 `forgeplan_drift` markdown-table parser** — `extract_path_from_line` now handles backtick-quoted paths, pipe-delimited table cells, and `(planned)`/`(done)` annotations. Closes silent false-negative where drift detector returned `changed_files: []` for artifacts with table-formatted `## Affected Files`. Control chars / ANSI escapes also rejected (closes downstream-display injection vector).
- **#294 `forgeplan_activate` error UX** — "No evidence linked" error now teaches the canonical 5-step fix order verbatim in the error message (`forgeplan_new evidence → update → link informs → activate EVID → activate parent`). Operators no longer reach for `--force` as a shortcut.
- **#295 `forgeplan_new(kind=evidence, parent_id=...)` auto-link** — optional `parent_id` parameter creates the `informs` link in one call. Closes the 3-step boilerplate (new → update → link) observed in 100% of measured EVIDs across 12 sprints. Auto-link uses `add_link_with_projection` (file-first per ADR-003); response carries `auto_linked` + `auto_link_warnings` fields.

### D. Audit-r-dogfood — 8 findings closed inline before release

3 parallel adversarial agents (security/code-quality/architecture) reviewed the 6 dogfood fixes. 24 findings total (after dedup). Closed inline:

- **SEC-1 HIGH** — `find_git_root` rejects symlinks via `symlink_metadata`, bounds walk-up by `.forgeplan/` marker, sorts walk-down candidates alphabetically. Closes: attacker plants `subdir/.git -> /other-user-repo/.git` → release_notes leaks their commits.
- **CODE-1 HIGH** — `restored_status_source` compares actual values (after trim+lowercase) instead of just `target_status.is_some()`. Previously reported `explicit_override` even on no-op overrides.
- **SEC-2 MED** — `target_status` FSM transition validation. Forbidden transitions (e.g. `deprecated → draft`) rejected before any mutation.
- **SEC-3 MED** — control chars + Unicode line separators (`U+0085/2028/2029`) rejected in `extract_path_from_line` results. Closes ANSI-escape injection in MCP `DriftedFile.path`.
- **SEC-4 MED** — `auto_link_warnings` route errors through `sanitize_error_chain`. Wave 9 SEC-H3 regression closed — raw `{e}` HOME paths no longer leak.
- **CODE-2 MED** — `_field_warnings` deprecation channel added to `_start` and `_complete` (was only in `_finding`). All three discover tools now consistent.
- **CODE-4 / ARCH-2 MED** — `NewArtifactResponse` gets proper `auto_linked` + `auto_link_warnings` DTO fields (`#[serde(skip_serializing_if)]`). Replaces post-hoc `serde_json::Value` mutation that broke JsonSchema codegen for TS clients.
- **CODE-7 LOW** — `target_status` trimmed before validation so `Some("  active  ")` no longer falls through with inscrutable error.

### E. New methodology documentation

- **`docs/methodology/CROSS-REPO-WORKFLOW.ru.md`** — protocol for coordinating issues / fixes / feature requests across the multi-repo ForgePlan org (`forgeplan` core ↔ `marketplace` ↔ `forgeplan-hud` ↔ ...). Codifies the 5 typical failure modes when 1→5 repos org grows without conventions, label taxonomy proposal, session-start inbox sweep protocol for AI agents, 4-phase implementation roadmap.

### Deferred to v0.33.0 (tracked as GitHub issues)

- **[#296](https://github.com/ForgePlan/forgeplan/issues/296)** — Architectural debt cluster (ARCH-1/3/4/5/6/7): ADR for status deprecation, explicit `git_root` param, invert restore as shim, undo::restore projection exemption, methodology doc location, shared evidence_recipe helper.
- **[#297](https://github.com/ForgePlan/forgeplan/issues/297)** — Security follow-ups (SEC-5/6): TOCTOU window in find_git_root, sanitize_for_hint on activate error path.
- **[#298](https://github.com/ForgePlan/forgeplan/issues/298)** — Code quality edge cases (CODE-5/6/8/9/10/11): paths with `(parens)` in name, tab-indented bullets, walk_artifact_changes integration test, backticks-in-path edge.

### Cross-repo follow-ups

- **[marketplace#86](https://github.com/ForgePlan/marketplace/issues/86)** — docs update for `discover_finding` workaround references (now obsolete after #292 closure).
- **[marketplace#79](https://github.com/ForgePlan/marketplace/issues/79)** — Phase E split: `forgeplan_render_canonical` + `forgeplan_export_rag` in `forgeplan-brownfield-pack` plugin.

### Tests, pipeline, scope

- **3061 tests PASS** on release candidate `feat/issues-286-288-289` (was 3034 pre-merge on Epic branch + 27 inherited from dev v0.32.0 release prep via dogfood PR #299 / `fix/issues-290-295-dogfood-findings`).
- cargo clippy clean, cargo fmt clean, scripts/smoke-test.sh PASS on release binary (14 kinds including 6 brownfield).
- **5 audit rounds** + 1 final audit-r-release-candidate. Total findings closed inline: r4=13, r5=8, r6=2 (ARCH-H1 + PROB-069), r7=13, r-dogfood=8, r-release=4 → 48 closures, 0 net CRIT/HIGH deferred.
- **ADR-014** new methodology artefact (`EVID-128 informs ADR-014`).
- **PROB-069** flaky stress-test budget calibration closed (`EVID-129 informs PROB-069`).
- **PROB-068** init/scan-import data-loss closure re-published as `EVID-130` (was silently shadowed by a duplicate `EVID-122` ID in markdown projection — audit-r-release F1-CODE fix preserves the evidence).

### Security (RED-LINE #10 compliance)

Dependabot alerts triage for v0.32.0, per RED-LINE #10 mandate:

- **#33** — `devalue` HIGH severity (Svelte DoS via sparse array deserialization, GHSA-77vg-94rm-hx3p, ecosystem `npm`, `website/package-lock.json`).
  **Status: addressed** — bumped 5.6.4 → 5.8.1 in commit `82d4634` (PR #302). Limited exposure: `website/` is a static Astro SSG; the Rust CLI/MCP binaries do not ship JS. Post-bump `npm audit` reports 0 vulnerabilities. The GitHub alert will auto-close after this release reaches `main`.
- **#3** — `lru` LOW severity (`IterMut` Stacked Borrows violation, GHSA-rhfx-m35p-ff5j, ecosystem `rust`).
  **Status: accepted-with-justification** — same as v0.28.0 / v0.29.0 / v0.30.0 / v0.31.0 changelogs. Transitive via `tantivy 0.24` → `lance 4.0` → `lancedb 0.27`; `cargo update -p lru` is a no-op because tantivy pins `lru = "^0.12"`. Direct upgrade to 0.16.3 requires bumping tantivy major, cascading into Lance/LanceDB upgrades — out of scope for v0.32.0 patch. Impact in our context is LOW: Stacked Borrows is a Miri-only analyser concern, not a runtime exploit; the vulnerable code path is internal to tantivy's caching layer, never reached by forgeplan user input; forgeplan is local-first CLI/MCP with no remote-trigger surface. Tracked for v0.33+ when LanceDB upgrade lands.

### Hardening sprint (closes #305 + #306 + #308 — PR #309)

Post-release-prep hardening sprint discovered + fixed 1 new bug + 1 docs drift + 3 audit follow-ups:

- **PROB-074 / #305** — **MCP server stale lance handle after external reindex.** Long-running MCP daemon held LanceDB Dataset handles pinned to a manifest snapshot from server-start time; external `forgeplan reindex` rewrote the lance fragments, leaving the cached UUIDs pointing at deleted files. Discovered live during v0.32 surface validation: 5/6 MCP tools failed with `lance error: Not found: ...lance/data/<uuid>.lance`; `forgeplan_session` worked (file-only, no LanceDB), validating ADR-003 file-first invariant. Fix: hybrid `is_stale_manifest_error` (lancedb::Error downcast + string-match fallback) + `LanceStore::refresh()` via `Table::checkout_latest()` + `with_retry_on_stale` retry loop (N=3, 100/250ms backoff) + 250ms refresh-rate debounce + MCP `safe_mcp_error_anyhow` PRD-071-anchored `Wait:` hint emission on `MutationError::RetryExhausted`. 14 new tests.
- **#306** — **Docs drift: MCP tool count 81 → 73.** `scripts/check-mcp-tool-count.sh` counted `async fn forgeplan_*` declarations, which include 8 inline `#[cfg(test)]` test functions sharing the prefix (e.g. `forgeplan_get_accepts_slug_or_display_id`). Authoritative count via the `#[tool(...)]` macro = 73. Script regex changed to `^[[:space:]]*#\[tool\(`. Sanity floor bumped from `< 10` to `< 30`. Updated 20+ doc locations across README, CLAUDE, docs/, website/.
- **PROB-075 / #308** — **PROB-074 audit follow-ups F-2/F-3/F-4 closed inline.** F-2 retry budget + `MutationError::RetryExhausted` typed variant (non_exhaustive — non-breaking). F-3 rate-limit via `last_refresh_ms: AtomicI64` CAS-debounced at 250ms. F-4 `lancedb::Error` downcast first with string match as fallback (defense-in-depth — `lancedb` is a direct workspace dep, `lance-core` skipped per existing version-skew rationale). F-6 (manifest-version-skew test gap) deferred to v0.33.
- **Adversarial 3-agent audit** (security-expert + code-reviewer + architect-reviewer) found 13 findings (1 CRIT + 4 HIGH + 4 MEDIUM + 4 LOW). All 5 blockers closed inline by second coder pass. Architect's "phantom hypothesis" concern (Concern #4 — "PROB-074 may not fire in production, LanceDB auto-recovers") **refuted by two independent signals**: (a) live in-session reproducer of PROB-074 while preparing to invoke ADI itself via MCP; (b) ADI cycle output recommended exactly the H1+H2 hybrid we shipped, confidence: High. Captured as EVID-132.

### Internal — sprint hygiene

- **CI workflow** `.github/workflows/forgeplan-health.yml` — replaced broken `mv .forgeplan .forgeplan-src && init && cp -r src/{kind}/ dst/` (trailing-slash flat-copy bug + Epic #287 brownfield kinds never added) with single `forgeplan reindex` call (`lance/` is gitignored per ADR-003, reindex rebuilds from `.forgeplan/<kind>/*.md`).
- **PRD-002 stub** superseded by ADR-006 — old broken CI workflow hid the stub for 2 months. PRD-002 scope was absorbed by ADR-006 + RFC-001 + PRD-013/018/040/041/042 long ago.
- **Test count**: 3084 / 0 failed (+17 over v0.31 baseline of 3067).
- **Clippy**: 0 warnings on default + semantic-search feature configs.
- **Drift detector**: 0 drift after sweep.

## [0.31.0] - 2026-05-13

Sprint headline: **Wave 9 polish + 5-agent adversarial audit closure.**
Closes PROB-051 end-to-end (R_eff=0.80 grade B), addresses 19 audit
findings (1 CRITICAL, 2 HIGH, 9 MED, 7 LOW) across logic, architecture,
security, and test-quality dimensions. 26 commits, ~3500 LOC net.

Key security closures landing in this release:
- **SEC-C1+C2 input gate** — `validate_title` lifted to `forgeplan-core::artifact::validation`
  and gated at all 4 mutation paths (CLI new, CLI update, MCP new, MCP update). Pre-fix,
  3 of 4 paths bypassed control-char + BIDI override rejection — Trojan Source titles
  could be planted via `forgeplan update` or MCP.
- **SEC-H1 output gate** — `sanitize_for_hint` propagated to 8 CLI command print sites
  (list, search, blindspots, journal, decay, embed, promote, calibrate-estimate). LOG-001
  closure for the v0.30 audit was partial; this completes it.
- **SEC-H2 HOME sanitizer hardening** — `sanitize_text_with` now masks bare HOME at
  end-of-string or followed by a non-path boundary character. Pre-fix, error chains of
  the form `"chdir failed: /Users/alice"` leaked the username through MCP error JSON
  and Claude Desktop logs.
- **SEC-H3 MCP error sanitisation** — all 40+ `McpError::internal_error` call sites
  route through `sanitize_error_chain`. Pre-fix only 3 typed-error variants (`StoreFatal`,
  `StoreTransient`, `FileNotFound`) went through the sanitiser.
- **ARCH-C1 health JSON helper extract** — `pub fn forgeplan_core::health::health_report_to_json`
  is now the single source of truth for the CLI `--json` + MCP `forgeplan_health` wire
  shape. Eliminates the third recurrence of "two surfaces serialising the same domain
  object" (PROB-064 was the first, CR-001 the second). Helper also bundles SEC-M1
  closure — every title/message/reason/issue/advisory string is sanitised before
  serialisation.

### Added

- **`forgeplan release-notes [--since <ref>] [--until <ref>] [--output text|markdown|json] [--draft]`**
  — auto-generate Keep-a-Changelog–shaped release notes from artifacts
  that changed between two git refs. Walks `git log --diff-filter=AM`
  over `.forgeplan/{prds,problems,evidence,rfcs,adrs,specs,epics,solutions}/`,
  resolves each touched basename to a canonical artifact id (handles
  pre-merge slug form per SPEC-005 and post-merge `KIND-NNN`),
  categorises by kind + status + security-link: PRD→Added,
  PROB→Fixed, EVID-on-security→Security, RFC/ADR/Spec/Epic→Changed,
  plain EVID→Internal. Quality gate (default): only records with
  `status==active` or `r_eff_score > 0` are emitted; `--draft` waives.
  Companion MCP tool `forgeplan_release_notes` returns the same JSON
  shape. Closes v0.31.0 Wave 4 MAJOR-3 (manual CHANGELOG sync pain) —
  the feature self-uses at the next release. Refs: EVID-123.
- **`forgeplan health --strict` flag** — exit 1 if verdict ∈
  {NeedsAttention, Unhealthy} OR any of {orphans, blind_spots,
  active_stubs, at_risk} > 0. Designed for CI gates that want a single
  boolean signal (default `forgeplan health` always exits 0 — advisory
  tool). Empty workspaces (verdict=Empty) exit 0 — "no artifacts" is not
  a critical signal. Advisory-only signals (phase mismatches alone) stay
  advisory and exit 0, consistent with PROB-063 (advisory ≠ critical).
  JSON mode (`--json --strict`) adds a parseable `exit_code` integer
  field so CI scripts can branch on a single value instead of
  recomputing the gate from counts. Backward compatible: legacy
  `--ci`/`--fail-on` thresholds path untouched.
- **`advisory_phase_mismatches` JSON key** в `forgeplan health --json`
  output (alias for legacy `phase_mismatches`, matches MCP
  `forgeplan_health` cross-surface). Non-breaking: legacy key retained
  для backward compat. Future deprecation possible в major version bump.
  Closes PROB-064 advisory/critical mismatch reporting drift between
  CLI and MCP surfaces. Refs: EVID-118.

### Fixed

- **PROB-067 — `forgeplan_new` ID-counter race across parallel git
  worktrees**. Two workers in sibling worktrees of the same repo
  invoking `forgeplan_new` simultaneously could each compute
  `max(NNN)+1` and produce duplicate `EVID-NNN` numbers (or silently
  overwrite a pre-existing artifact body, per the v0.31.0 sprint
  incident with EVID-118/EVID-119). Fix combo Option B + Option D:
  1. **Cross-worktree per-kind lock** — id allocation now serializes
     through `<git-common-dir>/forgeplan/id-<KIND>.lock` (shared
     across all worktrees of the same repo) with graceful fallback to
     a workspace-local lock when no git common-dir is available
     (fresh clones, non-git directories). Per-kind granularity keeps
     `new prd` and `new evidence` allocations independent.
  2. **Post-write collision detection** — after the projection write
     the allocator re-checks that no sibling file owns the same
     `{ID}-` prefix; on collision the file is rolled back and the
     allocation retries with the next number (cap 5, panic above to
     surface a broken lock instead of silent corruption).
  Both `forgeplan new` (CLI) and `forgeplan_new` (MCP) call the new
  `forgeplan_core::artifact::id_alloc::allocate_and_create_artifact`
  entry point. New regression coverage: 3 unit tests in
  `forgeplan_core::artifact::id_alloc::tests` + 2 CLI process-level
  stress tests in `cli_prob_067_id_race.rs` (5 parallel `new evidence`
  + 10 mixed-kind `new evidence`/`new note`). Refs: PROB-067, EVID-TBD.

### Security

- **Bump openssl 0.10.78 → 0.10.79** — closes two GitHub Dependabot
  alerts on the transitive dependency tree (reqwest → rustls → lance):
  - **#27 (HIGH)** — rust-openssl undefined behavior в
    `X509Ref::ocsp_responders` для non-UTF-8 OCSP URLs (CVE pending).
  - **#28 (MEDIUM)** — heap buffer overflow при AES key-wrap-with-padding
    encryption.

- **Bump mermaid 11.14.0 → 11.15.0 в `website/`** — closes four GitHub
  Dependabot alerts on the documentation site dependency tree:
  - **#32 (MEDIUM, GHSA-6m6c-36f7-fhxh)** — Gantt charts vulnerable to
    infinite-loop DoS.
  - **#31 (MEDIUM, GHSA-ghcm-xqfw-q4vr)** — improper sanitization of
    `classDef` in state diagrams (HTML injection).
  - **#30 (MEDIUM, GHSA-87f9-hvmw-gh4p)** — improper sanitization of
    configuration (CSS injection).
  - **#29 (MEDIUM, GHSA-xcj9-5m2h-648r)** — improper sanitization of
    `classDefs` in diagrams (CSS injection).

- **Bump uuid 11.1.0 → 14.0.0 в `website/`** — closes Dependabot alert
  **#26 (MEDIUM, GHSA-w5hq-g745-h8pq)** — missing buffer bounds check в
  `v3/v5/v6` when buf is provided. Major bump landed via mermaid 11.15.0
  broadening its peer range (`^11 || ^12 || ^13 || ^14`); npm resolved
  to latest 14.0.0. `npm audit` reports 0 vulnerabilities post-bump.

- **`lru` 0.12.5 alert deferred** (#3, LOW, GHSA-rhfx-m35p-ff5j) —
  `IterMut` Stacked Borrows violation. Blocked upstream: `tantivy
  v0.24.2` pins `lru = "^0.12.0"`, and `lance v4.0.0` pins
  `tantivy = "=0.24.1"`. Bump requires `lance ≥4.1` (not yet released
  с newer tantivy). Justification: LOW severity, Forgeplan не использует
  `lru::IterMut` напрямую — code path is tantivy-internal text index
  iteration, not exposed через our search API. Tracked для re-triage
  on next lance upstream release.

- **`cargo-deny` CI gate added** — new `.github/workflows/security.yml`
  runs `cargo deny check advisories licenses bans sources` on push to
  dev/main, on PRs against dev/main, и weekly cron (Mon 07:23 UTC).
  Config: `deny.toml` at repo root. Initial rollout
  `continue-on-error: true` — establishes baseline, then flips to
  blocking after first clean run. Closes RED LINE #10 mechanism gap
  (Dependabot mandate had no automated enforcement before release).
  Schema is cargo-deny 0.19+ (action @v2.x).

### Internal

- **+33 CLI integration tests** для 16 previously-untested commands
  in `crates/forgeplan-cli/tests/cli_uncovered_coverage.rs`: `embed`,
  `tree`, `git_sync`, `log_cmd`, `context`, `promote`, `reopen`,
  `scan_import`, `setup_skill`, `tag`, `recall`, `remember`, `migrate`,
  `migrate_dry_run`, `reconcile_ids`, `ci_assign_id`. The `watch`
  command is intentionally deferred — long-running foreground watcher
  is untestable via `assert_cmd` без SIGTERM handling и timing races
  (module-level unit tests cover the core debouncer logic).
- **+59 MCP tool contract tests** в
  `crates/forgeplan-mcp/tests/integration_full_coverage.rs` — coverage
  expanded 14 → 61 unique handlers (100% user-facing tools reachable
  через JSON-RPC duplex transport). LLM-dependent group (capture /
  reason / decompose / generate) pins `is_error=true` contract; other
  reachability-only assertions tracked for future tightening
  (PROB-065 candidate).
- **+6 smoke-test.sh operations** (13 → 19): `tree`, `progress`,
  `claim/release` cycle, `dispatch` planner JSON, `phase-advance`
  round-trip. Runtime budget ≤3s on warm cache.
- **Shared MCP test fixture** extracted to
  `crates/forgeplan-mcp/tests/common/mod.rs` (McpFixture + helpers) —
  removes ~200 LOC of verbatim duplication between `integration_e2e.rs`
  и `integration_full_coverage.rs`.

## [0.30.0] — 2026-05-06 — defensive sprint: security trio + cache self-healing + MCP transport parity + Wave 3 paper cuts

**Highlights** (11 PROBs closed in single defensive sprint):

- **Security**: PROB-053 shell-execution gate (CWE-78/94 default-deny + escape_debug warning), PROB-052 `which_in_path` TOCTOU/CWE-426 hardening (canonicalize + perm gate + symmetric override paths), PROB-054 `produces_at` prompt-injection-via-filesystem validator (CWE-94/OWASP A03)
- **Trust calculus**: PROB-057 R_eff cache self-healing on link/unlink/activate (closes 4-consumer stale-state leak), PROB-058 (4/6 ACs) MCP transport parity для cache invalidation + score lock + concurrent-writer regression test
- **Quality**: PROB-051 (4/7 items) phase-fold unification + perf scans + module rustdocs, PROB-056 `partial_verdict` field surfaces phase-fold contract в type system, PROB-032 search score breakdown coherent с total
- **Paper cuts**: PROB-027/030/033 verified-already-closed via E2E + PROB-038 NEW validator strip pipeline (HTML comments + fenced code + inline backticks), PROB-028 reindex resilience против Phase-1 abort, **PROB-059** body↔links drift validate warning (strict `## Related Artifacts` parser)

**Cross-surface symmetry pattern emerged 7×** в этом sprint — fixing security primitive on primary path while leaving symmetric override paths unguarded. Now baseline audit prompt asks "grep ALL consumers" before declaring closure.

**Test count**: 1977 → **1489 lib + integration suites = ~1995 tests** (+ regression coverage по каждому PROB).

**Quality gates**: `cargo fmt --check`, `cargo clippy --workspace --all-targets --features test-helpers -- -D warnings`, `cargo test --workspace --features test-helpers` — all clean across all 38 suites, 0 failures.

**Deferred to v0.31.0+**:
- PROB-049 follow-up retry-loop (typed-error refactor через scoring path)
- PROB-051 MEDIUM/LOW deferred items (L-M1/M2/M3, P-M1/M2, P-L5, D-LOW-2/4)
- PROB-058 deferred ACs (driver-trait parity, r_eff_local perf bound)
- PROB-059 follow-ups: `forgeplan reconcile` interactive command, workspace-wide drift cleanup

### Added (Validation — PROB-059 closure, body↔links drift warning)

- **PROB-059 ✅ — `body-links-drift` validate warning** (SHOULD-level).
  New `body-links-drift` rule в `validation::base_rules()` flags
  artifacts whose body `## Related Artifacts` table mentions IDs not
  present в frontmatter `links:` array. Source-of-truth-divergence
  pattern: agent authors body table claiming relations, forgets
  `forgeplan link X Y --relation ...`, и Lance index sees isolated
  node despite markdown looking linked.

  **Strict parser by design**: targets only formal `## Related Artifacts`
  table rows. Free-text mentions ("see also PRD-005") elsewhere в body
  are ignored — incidental references shouldn't trigger drift warnings.
  HTML comments, fenced code blocks, и inline backtick code stripped
  via shared `strip_non_prose_for_leakage` helper (DRY против PROB-038).

  **Warning message** includes missing IDs + `forgeplan link` command
  template:
  ```
  ~ [SHOULD] body-links-drift: Body's `## Related Artifacts` table
    mentions PRD-005, RFC-001 but frontmatter `links:` array doesn't
    reference them. Run: forgeplan link <this-id> <target> --relation
    <informs|based_on|refines|...>
  ```

  **Tests**: +6 unit tests (`extract_related_artifacts_table_ids_*`
  and `extract_frontmatter_link_targets_*`) covering happy path,
  free-text exclusion, HTML comments stripped, no-section empty,
  frontmatter parsing.

  **Deferred к follow-up**: `forgeplan reconcile` interactive command
  (out of scope для v1), workspace-wide `--apply` bulk fix, template
  hint в frontmatter, `--strict` flag для CI.

### Fixed (Wave 3 batch closure — PROB-027 + PROB-030 + PROB-033 + PROB-038)

- **PROB-027 ✅ verified-already-closed** — `forgeplan reindex` now
  rebuilds LanceDB from scratch when `lance/` dir missing. Closure
  shipped в earlier sprint (`LanceStore::init()` instead of `open()`
  in `reindex.rs:35`). E2E verified: `rm -rf .forgeplan/lance && forgeplan
  reindex` recreates table + repopulates от .md files.
- **PROB-030 ✅ verified-already-closed** — BM25 prefix search regression.
  Closure shipped: `combined_score` uses `bm25_norm.max(keyword_score)`
  at smart.rs:153 (substring fallback already в place). E2E verified:
  `forgeplan search "auth"` returns 2 PRDs titled "Authentication ..."
  с kw=0.80.
- **PROB-033 ✅ verified-already-closed** — `forgeplan new evidence` no
  longer blocked by session state machine on fresh workspace. E2E
  verified: fresh init → new prd → new evidence works without
  `--force`.
- **PROB-038 ✅ NEW closure** — Validator false-positive on tech names
  в HTML comments. Pre-PROB-038 `find_tech_leakage()` scanned raw text
  including `<!-- -->` comments и code fences. Template guidance comments
  с phrases like "DON'T leak React/Django/AWS into FR" были false-flagged.

  **Fix**: new private `strip_non_prose_for_leakage()` helper performs
  three passes before tech-leakage scanning:
  1. Strip HTML comments (`<!-- ... -->`, single и multi-line)
     replacing с blank lines чтобы preserve line numbers
  2. Strip fenced code blocks (\`\`\`...\`\`\`)
  3. Strip inline backtick code (\`Tech\`)

  Real prose leakage в FR/NFR continues to trigger — only template
  guidance + code/quote contexts are immune.

  **E2E impact**: fresh PRD via `forgeplan new prd "Auth Test"` validate
  output went от 7 false positives (`aws, django, docker, oauth2,
  postgresql, react, redis, rest`) → 1 residual (`OAuth2` mention в
  template's NFR-003 example row — actual prose, not in scope of this
  fix). 86% reduction.

  **Tests**: +5 unit tests in `validation::checks::tests`
  (single-line / multi-line HTML / fenced code / inline backticks /
  regression guard). Suite: lib 1477 → 1483 PASS, 0 failures across
  38 suites.

### Fixed (Search UX — PROB-032 closure, score breakdown lies)

- **PROB-032 ✅ — `forgeplan search` score breakdown coherent с total**.
  Pre-PROB-032 the display showed `kw=0.0 sem=0.0 r=0.0 g=0.0` while
  total score was non-zero (e.g. 0.57) — violating "sum ≈ total"
  expectation и lying к user about ranking composition.

  **Root cause**: `SmartSearchResult` carries TWO keyword channels
  (`keyword_score` substring + `bm25_score` BM25). `combined_score()`
  uses `max(bm25, keyword_score)` as base, but CLI display showed только
  `keyword_score`. When match was via BM25 tokenization (e.g. "auth"
  matches "authentication" via stemming но not as substring),
  `keyword_score` = 0 hence misleading `kw=0.0` display.

  **Two-part fix** в `crates/forgeplan-cli/src/commands/search.rs`:
  - Display `max(bm25_score, keyword_score)` so the visible value
    reflects the actually-contributing channel (matches what
    `combined_score()` consumes)
  - Bump precision `{:.1}` → `{:.2}` so contributions of 0.02–0.09 no
    longer round-down к 0.0

  **Real E2E verified**: query "api error" against fresh workspace now
  shows `kw=0.36 sem=0.00 r=0.00 g=0.00` matching total 0.36 (was
  pre-fix `kw=0.0 ... total 0.36`).

  Architectural pattern same as PROB-029 verdict aggregator: hidden
  fold logic + display path that lies about the fold. When scoring
  formula uses `max()` / `mean()` / `weighted_sum()` over multiple
  channels, display MUST show the actually-contributing channel(s).

### Fixed (Reindex — PROB-028 closure, reindex resilience)

- **PROB-028 ✅ — `forgeplan reindex` resilience против Phase-1 abort**.
  v0.17.1 introduced Phase 2/3 orphan trim (rows whose `.md` disappeared,
  и orphan relations cascading from trimmed artifacts) but the trim path
  was **unreachable** on workspaces с ANY title-divergent record. Phase 1
  propagated the first per-file error via `?` и aborted the entire
  reindex, leaving Phase 2/3 dead.

  **Real-world bug observed today**: project workspace had orphan
  PRD-001 / SPEC-001 from a scan-import smoke test earlier в session.
  `forgeplan reindex` errored on a single SESSION-2026-04-06 record
  (`FileNotFound` from `sync_body_from_file` because frontmatter `title:`
  on disk diverged from DB-stored title), aborted, и left the orphans
  untrimmed. Workspace stayed unhealthy для weeks despite the trim
  logic existing.

  **Two-part fix** в `crates/forgeplan-cli/src/commands/reindex.rs`:
  - Pass file's parsed title (от frontmatter) к `sync_body_from_file`
    instead of DB-stored `record.title` so its internal path computation
    matches the actual file. Title divergence no longer triggers
    `FileNotFound`.
  - Per-file errors now log via `eprintln!("WARN ...")` + `errors += 1`
    + `continue` вместо `?`-abort. Phase 2/3 orphan trim ALWAYS runs
    after the per-file loop completes, regardless of how many individual
    files failed.

  **Tests**: +2 CLI integration tests (`cli_reindex_resilience`):
  - `reindex_trims_orphan_after_md_file_deleted` — PROB-028 AC-5 verbatim
  - `reindex_continues_after_per_file_error_and_still_trims_orphans`
    — recreates project-workspace bug shape

  **Real E2E**: project workspace orphans (PRD-001, SPEC-001) trimmed
  cleanly после fix; `forgeplan health` now reports clean (0 orphans).

  **Lesson**: when introducing a new pipeline phase, audit ALL paths
  через which the previous phase can short-circuit. `?` propagation в
  a `for` loop is the most common offender — converting к
  `match … { Ok ⇒ continue; Err ⇒ log + continue }` is the pattern.

### Refactor (Architecture — PROB-056 closure, leaky verdict abstraction)

- **PROB-056 ✅ — `HealthReport.partial_verdict` field surfaces
  phase-fold contract в the type system**. Pre-PROB-056 the single
  `verdict` field silently switched semantic between callers:
  `health_report()` populated it as partial (phase_mismatches=0),
  `health_report_with_phase()` populated it as folded (PROB-051
  closure). External library consumers calling `health_report`
  directly couldn't tell от the type signature что their `verdict`
  was partial.

  **Fix**: new `partial_verdict: Verdict` field on `HealthReport` always
  carries the value computed с phase_mismatches=0. `verdict` continues
  carry the "best-known" value (folded когда available via
  `health_report_with_phase`, partial otherwise). External library
  consumers tracking additional context MUST consume `partial_verdict`
  as base для their own `compute_verdict_with()` recomputation.

  **Wire format**: `verdict` JSON field unchanged. New `partial_verdict`
  appears in `--json` output (additive — non-breaking). CLI/MCP code
  paths unchanged — both already route through `health_report_with_phase`
  (PROB-051 closure) so `verdict` is the right value to consume.

  **Tests**: +2 unit tests validating invariants:
  - `health_report_partial_verdict_equals_verdict_when_no_phase` —
    legacy path both fields equal
  - `health_report_with_phase_partial_verdict_invariant` —
    `partial_verdict` ALWAYS equals legacy `verdict` для same workspace,
    even when post-fold `verdict` diverges

  **Design choice**: additive (new field) vs hard rename (`verdict` →
  `partial_verdict`). Picked additive — hard rename would force all
  CLI/MCP/external code to migrate while still leaving the dual-semantic
  foot-gun on the JSON wire field name. Additive split lets `verdict`
  keep "best-known" user-facing semantic (= what consumers actually
  want) и `partial_verdict` becomes explicit advanced-case access.
  Mirror of PROB-049 typed-errors lineage (typed alternative alongside
  legacy surface, incremental migration).

  Suite: lib 1475 → **1477** PASS, 0 failures across 38 suites.

### Fixed (Security — PROB-054 closure, prompt-injection-via-filesystem)

- **PROB-054 ✅ — `produces_at` prompt-injection validator** (CWE-94
  / OWASP A03). Pre-PROB-054 `Step.produces_at` path was spliced into
  the `claude --print` natural-language prompt body via
  `to_string_lossy()` без character validation:

  ```text
  Write output to `<produces_at>` using the Write tool.
  ```

  A path containing a backtick (`reports/`backdoor`.md`) closed the
  markdown code-fence и turned everything after into prompt content
  the agent treated as authoritative instruction. Same class for `$`
  (variable expansion), `;` (command separator hint), `\n` / `\r`
  (line-break injection).

  This was a **separate attack surface** от argv injection (PROB-050
  A-15 closure). The argv guard и the prompt-body guard are independent
  concerns even when validating the same field.

  **Fix**: new `validate_produces_at_chars(&Path) -> Result<(), String>`
  helper in `claude_print.rs` with conservative allowlist regex
  `^[A-Za-z0-9._/-]+$` (alphanumeric, dot, underscore, forward slash,
  hyphen). Wired into both:
  - `assemble_prompt()` — validates BEFORE splicing into prompt body
  - `add_dir_for_produces_at()` — symmetric guard so argv splice fails
    on the same input

  Error messages use `escape_debug` for log-injection defense-in-depth
  (mirrors PROB-053 shell-exec warning pattern).

  **Tests**: +6 unit tests (5 char-class + 1 symmetric add_dir guard;
  mandate was 3). Suite: lib 1469 → 1475 PASS.

### Fixed (Trust calculus + Performance — PROB-051 partial closure, Wave-1 Round 5 audit deferred)

- **PROB-051 partial ✅ — phase-fold unification + perf scans + module
  docs** (Roadmap Tier 2 v0.30.0 Wave 1.3). Closes 4 of 7 deferred Round 5
  audit items in single sprint:

  - **L-H3 phase-fold unification**: pre-PROB-051 the MCP
    `forgeplan_health` handler computed phase mismatches inline (читая
    `read_phase` для each active artifact) и folded the count into the
    verdict, while CLI `forgeplan health` ignored phase tracking entirely
    — same workspace could return DIFFERENT verdicts через CLI vs MCP.
    New `forgeplan_core::health::health_report_with_phase(store, ws)`
    folds the mismatch count via `compute_verdict_with` and is consumed
    by both CLI и MCP, guaranteeing identical verdicts.

  - **P-H1 single-scan**: pre-PROB-051 MCP forgeplan_health called
    `store.list_records(None)` twice (once inside `health_report`, once
    again for phase mismatch loop). Post-PROB-051 the new function does
    a single scan и passes records через to both consumers — eliminates
    the duplicate query on every MCP health call.

  - **P-H2 parallel `read_phase`**: pre-PROB-051 phase reads ran
    sequentially per active artifact (~1ms each on disk-cached fs).
    Post-PROB-051 uses `futures::stream::iter().buffer_unordered(16)` so
    a 200-active-artifact workspace doesn't pay 200 sequential syscalls.

  - **D-H1 `projection/mod.rs` module docs**: 50+ line `//!` block
    introducing ADR-003 file-first invariant, helper categories
    (Create/Update/Delete/Link/Re-render), MutationContext rationale,
    typed-error semantics. Closes the discoverability gap surfaced by
    documentation auditor.

  - **D-H2 `health/mod.rs` module docs**: 60+ line `//!` block describing
    public surface (legacy `health_report` vs phase-aware
    `health_report_with_phase`), 4-level `Verdict` aggregator, performance
    posture, file layout. Includes `Verdict::Empty` rationale (PR-E
    Round 6 closure context).

  **Side benefit**: CLI `forgeplan health` now renders a `Phase
  mismatches (N)` advisory section in text mode and `phase_mismatches[]`
  array в `--json` output — operators using CLI no longer have to switch
  to MCP to see this advisory data.

  **Tests**: +2 lib unit tests
  (`health_report_with_phase_matches_legacy_for_empty_workspace`,
  `health_report_with_phase_matches_legacy_when_no_mismatches`) — guard
  against future drift between the two folding paths. Suite: lib 1467 →
  **1469** PASS, 0 failures across 38 suites.

  **Deferred to follow-up** (PROB-051 backlog): L-M1 (at_risk in
  VerdictThresholds), L-M2 (truncation order), L-M3 (boundary tests),
  P-M1/M2 (perf items needing benchmark scaffold first), P-L5 (config
  caching), D-LOW-2/4 (doc cleanup), Round 4 M1 (typed-error sanitisation).

### Fixed (Security — PROB-052 closure, Round 7 audit)

- **PROB-052 ✅ — `which_in_path` TOCTOU + symlink-follow + perm gate
  hardening** (CWE-367 + CWE-426). Pre-PROB-052 the PATH-search helper
  did `is_file()` (silently follows symlinks), no `canonicalize`, no
  exec-bit / write-bit checks, no parent-directory permission check.
  Round 6 audit MED-1 flagged the function as exploitable on the
  default Homebrew posture (`/usr/local/bin` 0o775 group=admin —
  any admin user can plant a hijacking binary).

  **Fix**: new `pub(super) resolve_safe_path` helper:
  - `canonicalize` resolves symlinks to the real target (eliminates the
    operator-time swap window; shrinks residual TOCTOU to two adjacent
    syscalls).
  - On Unix, rejects binaries with `mode & 0o022 != 0` (group-write OR
    world-write) AND parent dirs with the same gate.
  - Windows skips the perm gate (ACL out of scope, documented) but
    still applies canonicalize + non-file rejection.
  - Empty PATH entries (POSIX `:` interpreted as `.`) are explicitly
    skipped — no implicit cwd lookup (hijack vector for cloned hostile
    repos).

  **Round 7 audit (2026-05-06) closures**:
  - **HIGH-1 (consumer-side bypass)**: pre-Round-7 the override
    branches in `AgentDispatcher::resolve_claude_binary`,
    `PluginDispatcher::resolve_binary`, и `resolve_forgeplan_binary`
    used bare `is_file()`. Round 7 routed all 4 surfaces through
    `resolve_safe_path` so the gate applies symmetrically — operator
    config setting `claude_binary = /usr/local/bin/claude` (group=admin
    Homebrew dir) is now rejected just like the PATH-resolved case.
  - **MED-1/MED-2 log-injection**: `tracing::warn!` rejection messages
    now use `escape_debug` mirroring the PROB-053 shell-exec warning
    pattern. New `eprintln!` operator-visible channel surfaces
    rejections без `RUST_LOG=warn`.
  - **HIGH-3 docstring precision**: mode-bit gate explicitly named
    (0o020 = group-write, 0o002 = world-write); setuid/setgid/sticky
    out of scope documented.

  **Tests** (7 new unit tests in `helpers.rs`):
  - canonicalize symlink to real target
  - reject group-writable binary
  - reject group-writable parent dir
  - reject empty PATH entry (skip implicit cwd)
  - reject group-writable override (HIGH-1 closure)
  - canonicalize safe override (HIGH-1 closure)
  - Windows skip permission gate (cfg(not(unix)))

  All tests use `DISPATCH_ENV_LOCK` for cross-test PATH isolation
  (PROB-050 A-6 pattern).

  **AC tracking**: AC-1/3/5/6 closed; AC-2 partial (file write-bit
  clause closed; parent-dir *ownership* clause re-scoped — single-user
  threat model bounded by parent-mode gate; multi-user shared
  workstation deferred until trigger fires); AC-4 caching re-scoped as
  "no caching by design" — dispatcher recreated per `dispatch()` call,
  per the AC's own MUST-NOT clause ("MUST NOT cache the resolved path
  indefinitely") which a `OnceCell<PathBuf>` would violate.

  **Files touched**: `helpers.rs` (+130 src + +160 tests),
  `agent_dispatcher.rs::resolve_claude_binary`,
  `plugin_dispatcher.rs::resolve_binary`. Suite: lib 1464 → 1467
  (+3 net; sprint shipped 7 — exceeds AC-5 mandate of 3).

### Added (Security — PROB-053 / PRD-074 closure)

- **PROB-053 / PRD-074 ✅ — `Delegation::Command` shell-execution gate**
  (CWE-78 / CWE-94 default-deny). The dispatcher refuses
  `delegate_to: command` steps unless ONE of the two opt-ins is present:
  - **CLI flag `--allow-shell`** on `forgeplan playbook run` (per
    invocation, dedicated shell-exec gate; independent от existing
    `--yes` ADR-009 confirmation).
  - **Workspace config** `[playbook] allow_shell = true` в
    `.forgeplan/config.yaml` (trusted-local pre-approval; do NOT set
    в repos that fetch playbooks from network/marketplace).

  **User-visible warning**: every `Delegation::Command` step prints
  `! shell-exec: <argv...>` to stderr (eprintln, NOT tracing::warn) с
  full argv (escape_debug-sanitized to bound CWE-117 / CWE-150 terminal
  injection) перед spawning. Operator-readable regardless of
  `RUST_LOG`. Bound at 4 KiB renders pathological argv с
  `(truncated, original argv N args)` marker.

  **Config-only auto-approval banner**: when the gate opens via config
  opt-in (CLI flag absent), an additional `!! shell-exec: AUTO-APPROVED
  via [playbook] allow_shell=true` banner fires once at run start,
  surfacing post-hoc that the run inherited shell-exec permission from
  a checked-in dotfile rather than this invocation.

  **MCP parity**: `forgeplan_playbook_run` learns `allow_shell: bool`
  parameter (default `false`); tool description documents the
  requirement so agent integrations discover the gate by reading
  `tools/list` rather than by trial-and-error.

  **Config parse errors are no longer silent**: pre-Round-7 a malformed
  `.forgeplan/config.yaml` would silently cause `workspace_allow_shell`
  to default к `false`, regressing trusted-local workflows без warning
  (same failure-mode class as PROB-035 / PROB-039). Now CLI emits
  `Warning: failed to read workspace config ...` to stderr; MCP emits
  `tracing::warn!` with structured `error` field.

  **Reference playbooks**: `marketplace/playbooks/release.yaml` header
  documents the `--allow-shell` requirement. `audit.yaml` + `brownfield-docs.yaml`
  use Plugin/Skill dispatchers (not Command) и не affected.

  **Migration for operators**: existing CI scripts using
  `forgeplan playbook run X --yes` для shell playbooks must add
  `--allow-shell` (or set `[playbook] allow_shell = true` once в
  workspace config). The error path emits a `Fix:` hint pointing к the
  flag.

  **BREAKING (forgeplan-core lib only)**:
  - `validate_command_delegate_security(step, allow_shell)` parameter
    renamed from `yes_flag` (semantics changed — now a dedicated
    shell-exec opt-in, not the blanket --yes).
  - `SecurityError::ShellRequiresYes` renamed →
    `SecurityError::ShellRequiresAllowShell` (variant tag matches the
    flag name; `#[non_exhaustive]` already required `_ =>` arms).
    Deprecated `pub const ShellRequiresYes` placeholder shim allows
    one-release migration window.
  - `ExecutorConfig` gained `allow_shell: bool` field (separate from
    existing `yes_flag`; defaults к `false`). Library consumers
    constructing `ExecutorConfig` directly must add the field.
  - `Config` struct gained `playbook: Option<PlaybookConfig>` field
    (defaults к `None` — existing workspaces parse identically).

  **Quality gates**: cargo fmt clean, clippy
  `--workspace --all-targets --features test-helpers -- -D warnings`
  clean, **1985 tests pass / 0 fail** (+8 от Round 7 audit closures:
  shell-exec warning escape, full-argv render, pathological truncation,
  PlaybookConfig serde round-trip).

  **Audit Round 7** (3 parallel adversarial agents — architect, code-reviewer,
  security): 9+ findings closed in this PR (HIGH-A: yes-shadow + bad
  hint, HIGH-B: config-only banner, HIGH-D: silent config swallow,
  HIGH-E: MCP description, HIGH-F: terminal-injection sanitization,
  HIGH-C: 4-cell test matrix, MED-C: variant rename, MED-D: full argv).
  Deferred to follow-up PROBs: F3 ForgeplanCore::Ingest path-traversal,
  F4 MCP stderr trust asymmetry, MED-E `ExecutorConfig` field coupling,
  MED-1 ExecutorConfig invariant, plus LOW-1..LOW-4 cosmetic.

### Fixed (Trust calculus — PROB-057 / PRD-075 closure)

- **PROB-057 / PRD-075 ✅ — R_eff cache self-healing on link/unlink/activate**.
  Discovered during the PROB-053 PR review session: `forgeplan link` /
  `forgeplan activate` previously emitted a `Hint::info("verify R_eff")`
  pointing at `forgeplan score <ID>` but never invoked the recompute.
  Cached `r_eff_score` in LanceDB stayed stale until a manual `score`
  / `score-all` run, leaking stale values to **four** downstream
  consumers — `forgeplan get` UI (`get.rs:80`), search filter
  `--has-evidence` (`search/filter.rs:93-94`), F-G-R quality grading
  (`scoring/fgr.rs:150`) и LLM ADI prompt context
  (`llm/reason.rs:218`). User-observed reproducer: PRD-074 reported
  `R_eff: 0.00` from `get` while `score` returned 1.00 Adequate against
  the same EVID-104 link.

  **Fix**: new shared helper
  `forgeplan_core::scoring::sync_score_target(store, id) -> f64`
  encapsulates `r_eff_recursive` + `update_r_eff_score` and is called
  synchronously after each `link`, `unlink`, `activate` mutation.
  `score` / `score-all` route through the same helper to keep one
  canonical "recompute + persist" path. Failure during auto-recompute
  is non-fatal — the mutation succeeded, and `forgeplan score-all`
  remains the authoritative full-tree reconciliation surface.

  **Scope**: target artifact only. Parent / ancestor walk left to
  `score-all` (PRD-075 §Non-Goals — bounded mutator latency). Schema
  unchanged: workspaces from v0.29 read identically. `r_eff_recursive`
  signature preserved for downstream callers.

  **Hints updated**: post-mutation hints now point to
  `forgeplan score-all` (parent reconciliation) instead of the
  now-redundant `forgeplan score <ID>` per-target rescore.

  **Tests**: 3 new unit tests cover persistence on no-evidence path,
  stale-cache overwrite (regression guard for PROB-057), and
  unknown-id error surfacing. Full workspace test suite stays green
  (no regressions across the 1985-test baseline).

### Changed (Trust calculus — PROB-058 partial closure, Round 9 audit)

- **PROB-058 AC-2/4/5/6 closed + MCP transport parity** (Round 9
  adversarial audit, 2 parallel agents). Cache self-healing now extends
  to the MCP transport that LLM-orchestrated agents actually use:
  - **MCP `forgeplan_link` / `forgeplan_activate`** acquire the
    workspace lock and call `sync_score_target` after mutation; CLI
    parity restored. Hint strings updated к `forgeplan_score_all`
    (FR-009).
  - **MCP `forgeplan_score`** — pre-Round-9 this tool computed
    `r_eff_recursive` for display but **never persisted** the
    recomputed value (latent bug since MCP launch). Now routes through
    `sync_score_target` to write the cache.
  - **`forgeplan score` / `score --all`** acquire `open_store_locked()`
    so concurrent CLI/MCP mutators serialize correctly. Trade-off:
    `score --all` now holds the lock for the entire batch — на dense
    graphs (>200 artifacts × deep deps) this can starve concurrent
    callers past the 30 s lock timeout. PROB-058 AC-3 (`r_eff_local`
    variant) tracks the bound.
  - **AC-2 regression test**: real concurrent-writer test added
    (`parallel_score_all_invocations_serialize_via_workspace_lock`)
    spawning two `forgeplan score --all` processes via OS-level fs2
    advisory lock — closes the methodology gap that motivated
    `feedback_meta_tooling_discipline.md`.
  - **AC-4 hint contract**: 3 negative tests (link / unlink / activate)
    use line-shape match (not substring contains) to prevent
    concatenated drift like `score-all && score <ID>` from passing.
  - **AC-5 threat model**: PRD-075 §"Threat Model — Mutation Latency
    Side-Channel" documents the timing oracle posture for
    multi-tenant/MCP-shared deployments, with explicit
    trigger-to-revisit conditions.
  - **AC-6 docstring**: `sync_score_target` rewrites scope to
    distinguish evidence collection (bidirectional), dependency
    recursion (descendant-only), and transitive parent rescore (out of
    scope) — fixes Round 9 HIGH-3 factual mismatch with implementation.

  **Deferred to follow-up sprint** (PROB-058 AC-1, AC-3): driver-trait
  parity for `sync_score_target` (требует `r_eff_recursive` signature
  rework across entire scoring pipeline) и `r_eff_local` perf-bound
  variant (нужен benchmark scaffold). Current workspace size profile
  (≤300 artifacts) does not exhibit the FR-005 100ms budget violation
  in practice.

  **Tests**: +3 negative hint tests, +1 concurrent-writer regression
  test, +1 cycle-termination test, +1 malformed-id rejection test.
  Suite total: **1985 baseline → ~1995+ tests pass**, 0 fail across
  all gates (fmt / clippy --deny-warnings / workspace test).

## [0.29.0] — 2026-05-05 — verdict aggregator + typed errors + claude --print refactor + CWE-426 hardening

Bundles 10 merge-PRs (#239..#248) since v0.28.0 (2026-05-03). Five
load-bearing themes:

**(1) PROB-029 — typed `Verdict` aggregator on `HealthReport`** —
`forgeplan health` теперь возвращает структурированный `Empty / Healthy /
NeedsAttention / Unhealthy` verdict с configurable thresholds, MCP +
CLI surfaces консистентны, banner driven off verdict (eliminates the
pre-fix "Project healthy!" disagreeing with `next_actions` printed
above it). Round 4 + Round 5 + Round 6 audit closures: `_next_action`
ladder checks active_stubs + possible_duplicates + phase_mismatches
before fallthrough; `Verdict::Empty` is now a proper 4th variant
(was deferred at Round 5 via manual overrides; resolved by-construction
in Round 6).

**(2) PROB-049 — typed errors H-class** —
`MutationError::StoreError` split into `StoreTransient` (recoverable) +
`StoreFatal` (not recoverable). `MutationContext<'_>` introduced for
all 17 projection helpers, replacing separate `(workspace, store)`
arguments. `# Errors` rustdoc added to all 17 helpers. Both new public
types are `#[non_exhaustive]`. **BREAKING for direct library consumers**
of `forgeplan-core`; CLI/MCP surfaces unaffected. Round 6 audit honesty
note: `is_recoverable()` is intentionally infrastructure-only in
v0.29.0; first MCP retry-loop consumer wires in v0.30.0.

**(3) PROB-050 — `claude --print` dispatch refactor (A-4..A-15)** —
Single source of truth in `playbook::dispatch::claude_print`:
`invoke()` (full 9-step orchestration), `build_argv()` (argv +
both security gates inline), `parse_envelope()` (UTF-8-trimmed JSON
decode — silent divergence закрыт), `format_timeout_msg()` (uniform
second/millisecond rendering — Round 6 audit closure: sub-second
durations now render `Nms` instead of truncating to "0s"). 
`helpers::which_in_path` consolidated; 3 identical local copies
removed. `DISPATCH_ENV_LOCK` (cfg(test)) closes cross-test PATH-
mutation race. **Argv shape byte-identical pre/post**; agent diagnostic
strings unified to plugin's pre-existing format (Round 6 audit
honesty correction — pre-claim of "no behaviour change" was incorrect
about diagnostic strings while correct about argv shape).

**(4) PROB-050 A-14 — CWE-426 binary-substitution mitigation
fully closed** (Round 6 broadens original mitigation):
- **Env-var path**: `$FORGEPLAN_CLAUDE_BIN` / `$FORGEPLAN_BIN` gated
  behind `#[cfg(test)]` — release binaries do not contain the
  symbol.
- **Struct-API path** (Round 6 audit HIGH-1): `pub claude_binary` field
  + `pub with_claude_binary` builder — equivalent compile-time injection
  surface — demoted to private field; builder gated behind
  `cfg(any(test, all(feature = "test-helpers", debug_assertions)))`.
  Symmetric across `AgentDispatcher` + `PluginDispatcher`. Real E2E:
  `strings target/release/forgeplan | grep -c FORGEPLAN_CLAUDE_BIN` →
  `0` (symbol absent from release binary).

**(5) PROB-051 — Wave-1 audit closures** (cherry-picked from
`integration/w1-audit-v3`): EVID-103 documents Round 4 + Round 5
audit on the integration branch (8 HIGH found+closed Round 4; 7 NEW
HIGH found Round 5 — 4 closed inline, 3 architectural deferred to
PROB-051 itself).

### Pre-conditions verified before cutting

- `cargo fmt --check` clean (0 diffs)
- `cargo clippy --workspace --all-targets --features test-helpers
  -- -D warnings` clean (0 warnings)
- `cargo test --workspace --features test-helpers` все PASS
  (1977 tests, 0 failed, 5 ignored, 38 suites)
- `forgeplan health` clean — verdict `Healthy`, 0 blind spots,
  0 orphans, 0 stale
- Real E2E #1 (Verdict::Empty release binary) PASS
- Real E2E #2 (CWE-426 strings binary check, 0 occurrences) PASS
- Real E2E #3 (real workspace health smoke) PASS
- Real E2E #4..#6 (format_timeout_msg, dispatch parity, validate) PASS

### Security — Dependabot (Round 4 triage, 2026-05-05)

- 17 of 18 alerts from v0.28.0 round 3 closed automatically with the
  v0.28.0 → main merge (rust patches + npm audit fix cycle).
- **1 alert remains open**: `lru 0.12.5` ([Alert #3], CVSS 0.0,
  Miri-only stacked-borrows in `IterMut`). Transitive via
  `tantivy → lance → lancedb`; no direct exploit surface. Carry-forward
  to v0.30.0 — accepted-with-justification, re-evaluate on
  tantivy 0.25 release. Full triage:
  [`docs/operations/dependabot-triage-2026-05-05.md`](docs/operations/dependabot-triage-2026-05-05.md).

### Added (CI infrastructure, methodology)

- **PROB-050 A-30 ✅ closes — `docs/operations/QUALITY-GATES.{md,ru.md}`
  documents all CI quality gates** (fmt, clippy, test, health, validate,
  drift detector). Cross-referenced from `CLAUDE.md §Hooks enforcement`
  and `docs/methodology/release-workflow.md §Pre-conditions`.

### Changed (forgeplan-core public API — BREAKING for direct library consumers)

- **PROB-050 A-7 ✅ closes — `playbook::dispatch::claude_print` symbol
  visibility tightened**. Following empirical verification (`rg <name>
  crates/`) that no in-tree consumer outside the dispatch module reads
  these symbols, the following `pub` items were tightened:
  - `DEFAULT_BUDGET_USD`, `DEFAULT_ALLOWED_TOOLS` → `pub(crate)`
  - `helpers::DEFAULT_TIMEOUT_SECS`, `helpers::MAX_OUTPUT_BYTES`,
    `plugin_dispatcher::DEFAULT_PLUGIN_TIMEOUT_SECS` → `pub(crate)`
  - `ClaudePrintResponse` (struct) + its methods → `pub(super)`
  - `assemble_prompt`, `add_dir_for_produces_at`,
    `effective_allowed_tools`, `effective_budget_usd` → `pub(super)`

  External crates that imported these symbols will fail to compile against
  v0.29.0. Recommended migration: invoke the dispatch module through its
  public surface (`AgentDispatcher` / `PluginDispatcher`) rather than
  reaching into helpers. If a use case requires a tightened symbol, open
  a PROB issue justifying the public contract.

### Changed (forgeplan-core public API — additive, but downstream library consumers should rebuild)

- **PROB-050 A-4 + A-5 + A-6 + A-11 + A-15 ✅ close — `claude --print`
  dispatch refactor**. Single source of truth in
  `playbook::dispatch::claude_print`:
  - `claude_print::invoke()` — full 9-step orchestration
    (argv + env + prompt + spawn + timeout + parse + render).
    AgentDispatcher and PluginDispatcher reduce to (a) variant unpack,
    (b) name validation, (c) binary resolution, (d) call invoke.
  - `claude_print::build_argv()` — argv construction with both security
    gates inline (`validate_allowed_tools` + `add_dir_for_produces_at`).
    Argv-shape parity between dispatchers now enforced by construction.
  - `claude_print::parse_envelope()` — UTF-8-trimmed JSON envelope decode.
    Plugin dispatcher previously had no `.trim()` — silent divergence
    from agent path closed.
  - `claude_print::format_timeout_msg()` — uniform second/millisecond
    rendering. Agent dispatcher previously leaked `Duration` Debug repr;
    plugin dispatcher used `.as_secs()` only. PR-E Round 6 audit closure:
    sub-second durations now render `Nms` (was: `0s` for any
    `< 1s` timeout, which confused operators chasing tight-loop timeouts).
    Production path is `Step.timeout_seconds: u32 ≥ 1`, so the
    common-case `Ns` rendering is byte-stable.
  - `helpers::which_in_path` promoted from `fn` to `pub(super) fn`;
    3 identical local copies removed from the dispatchers.
  - `claude_print::DISPATCH_ENV_LOCK` — `#[cfg(test)] pub(super) static
    tokio::sync::Mutex<()>` shared by `agent_dispatcher::tests`,
    `plugin_dispatcher::tests`, and `helpers::tests` (Round 5 audit
    Logic LOW-1 + PR-E audit HIGH-1: cross-test PATH-mutation race
    fully closed).
  - **Behaviour delta** (corrected from earlier honesty-of-claim audit):
    argv shape IS byte-identical pre/post; agent-side diagnostic strings
    were unified to plugin's pre-existing format — specifically
    `"failed to decode claude --print JSON envelope"` (was "produced
    unparseable JSON envelope" agent-side), `format_timeout_msg`
    output (was `Duration` Debug repr agent-side), and the new
    `stdout_preview=` failure-context block (added on agent path; plugin
    path always had it). Operators / scripts / log-grep regexes that
    matched the old agent-only strings need a one-line update.

- **PROB-049 H-1 ✅ closes — `MutationError::StoreError` split into typed
  variants `StoreTransient` (recoverable) and `StoreFatal` (not recoverable).**
  The legacy `StoreError(#[from] anyhow::Error)` collapse-everything variant is
  removed. Categorisation logic (`MutationError::from_store_err`) inspects the
  `anyhow::Error` chain (lancedb / std::io shapes) and routes between the two.
  Default fallthrough is `StoreTransient` — strict refinement of legacy
  recoverable=true. **Honesty note** (PR-E Round 6 audit HIGH-2):
  `is_recoverable()` is intentionally infrastructure-only in v0.29.0 —
  no MCP / CLI retry loop currently consumes it. The audit flagged this
  as a risk (variants drifting from real failure modes without a
  consumer). Mitigation: this CHANGELOG block is the load-bearing
  contract; the first MCP retry wiring (tracked as PROB-049 follow-up
  for v0.30.0, candidate: `forgeplan_health` cold-start LanceDB lock
  contention) will close the loop. Until then, downstream library
  consumers calling `is_recoverable()` should treat the boolean as a
  *hint* rather than a stable contract.
- **PROB-049 H-6 ✅ closes — `MutationContext` introduced for projection helpers.**
  All 17 file-first mutation helpers in `forgeplan_core::projection` now take
  `&MutationContext<'_>` instead of separate `(workspace, store)` arguments.
  47 call sites updated across `forgeplan-cli` + `forgeplan-mcp`. The struct
  is `#[non_exhaustive]` and constructed via `MutationContext::new(...)` —
  external library consumers may not use a struct literal.
- **PROB-049 H-4 ✅ closes — `# Errors` rustdoc on all 17 projection helpers.**
- **PROB-029 ✅ closes — typed `Verdict` aggregator (`Empty / Healthy /
  NeedsAttention / Unhealthy`) on `HealthReport`.** Pure
  `compute_verdict[_with]` functions with configurable
  `VerdictThresholds`. Both new public types are `#[non_exhaustive]`. CLI
  `forgeplan health` banner driven off the verdict (no longer disagrees
  with `next_actions`). `next_actions` rewritten to emit concrete
  remediation commands. MCP `forgeplan_health` and CLI `--json` both
  expose `verdict` + `verdict_summary` fields. **PR-E Round 6 audit MED
  closure**: `Verdict::Empty` is now a proper 4th variant (was deferred
  at Round 5 via manual `verdict_summary` overrides on CLI + MCP
  surfaces; both overrides removed in this release because
  `human_summary()` for `Empty` carries the right text by construction).
  CI gates that auto-promoted on `verdict == "healthy"` no longer
  promote uninitialized projects. **Round 5 audit closures (HIGH Logic +
  Documentation)**: MCP `_next_action` ladder now checks active_stubs +
  possible_duplicates + phase_mismatches before the "Project healthy"
  fallthrough (eliminates contradiction-via-different-field); MCP tool
  description advertises the `verdict` field for agent discovery.

### Security

- **PROB-050 A-14 ✅ closes — CWE-426 binary substitution mitigated**
  (PR-E Round 6 audit HIGH closure broadens the original mitigation).
  Two equivalent injection surfaces are now both closed:

  1. **Env-var path**:
     `AgentDispatcher::resolve_claude_binary` and the sibling
     `helpers::resolve_forgeplan_binary` gate their respective
     `$FORGEPLAN_CLAUDE_BIN` / `$FORGEPLAN_BIN` env-var overrides behind
     `#[cfg(test)]`. Release binaries silently ignore both env vars;
     only test builds honour them for fixture wiring. Closes the
     v0.28.0 release-notes promise (audit S-2 escalation, see
     [`docs/operations/phase-b-real-e2e-2026-05-03.md`](docs/operations/phase-b-real-e2e-2026-05-03.md)
     F-RUNTIME-7).

  2. **Struct-API path** (PR-E Round 6 audit HIGH-1, found by
     adversarial security review): `AgentDispatcher::claude_binary` was
     a `pub` field; `with_claude_binary` was a `pub` builder, both
     un-gated. A release-build caller could write attacker-controlled
     paths directly via the struct API, defeating the env-var
     hardening. Both `AgentDispatcher` and `PluginDispatcher` now:
     (a) keep `claude_binary` as a private field (only `new()` writes
     `None`), and (b) gate `with_claude_binary` (and the deprecated
     aliases `with_task_tool` / `with_task_tool_path`) behind
     `#[cfg(any(test, all(feature = "test-helpers", debug_assertions)))]`.
     Pattern mirrors `LanceStore` test-helper gating in
     `crates/forgeplan-core/src/db/store.rs:361-384` —
     `debug_assertions` ensures a downstream consumer who accidentally
     enables `test-helpers` in a `--release` build still gets a
     compile error, not a silent activation. Both surfaces now
     symmetric (architectural audit HIGH-1: pre-fix PluginDispatcher
     had no env path while AgentDispatcher had both, asymmetric
     hardening).

  **Migration for operators** (CLI / brew / binary distributions):
  the env-var path was never a documented contract; operators relying on
  it for production override should pin `claude` via `$PATH` — that is
  the only supported binary-resolution surface at the CLI / playbook
  layer. There is no per-invocation override at the YAML schema (SPEC-003)
  today; tracked as PROB-050 A-31 if such a surface becomes needed.

  **Library consumers** embedding `forgeplan-core` directly: the
  `with_claude_binary(path)` builder is now feature-gated. For test
  wiring, build with `--features test-helpers` (and run in debug
  profile, or unit-test cfg). For production wiring, use `new()` and
  rely on `$PATH` resolution.

### Deferred to v0.30.0 (PR-E Round 6 audit findings — pre-existing surfaces, not v0.29.0 regressions)

- **TOCTOU + symlink-follow in `which_in_path`** (Sec MED-1):
  `is_file()` follows symlinks, no `canonicalize`, no executable-bit
  check. Window between resolve and `Command::spawn` allows TOCTOU
  swap on a writable PATH dir. Pre-existing surface (existed before
  PR-E refactor). Tracked as **PROB-052** — consider canonicalize +
  parent-dir ownership/mode check + path caching on dispatcher.
- **`Delegation::Command` CWE-78 surface** (Sec MED-2):
  `Delegation::Command { command: Vec<String> }` parses directly from
  YAML with no allowlist / signing / user-facing warning. Real shell
  injection vector if playbooks loaded from network/marketplace.
  Tracked as **PROB-053** — gate behind feature flag /
  `--allow-shell` CLI flag, or require signing for marketplace.
- **`assemble_prompt` produces_at injection** (Sec LOW-1):
  workspace-relative path is splice-formatted into natural-language
  prompt; backticks could close markdown code-fence and inject
  prompt-instructions to the agent. Pre-existing surface. Tracked
  as **PROB-054** — validate `produces_at` against
  `^[A-Za-z0-9._/-]+$` before splicing.
- **`claude_print` god-module split** (Arch MED-2):
  module is 1066 LOC with ~9 responsibilities (argv, env, prompt,
  validators, byte-truncation, JSON parsing, failure rendering,
  timeout formatting, test mutex). Tracked as **PROB-055** —
  refactor into `claude_print/{argv.rs, envelope.rs, validators.rs,
  invoke.rs, test_lock.rs}` keeping `mod.rs` as façade. Cosmetic /
  maintainability, not security.
- **MED-1 leaky-abstraction in `compute_verdict_with`** (Arch MED-1):
  stored `HealthReport.verdict` may disagree with MCP-computed
  verdict (which folds in `phase_mismatches`). By-design today;
  consider removing stored field in v0.30.0 or renaming to
  `partial_verdict`. Tracked as **PROB-056**.

## [0.28.0] — 2026-05-03 — file-first invariant compile-enforced + claude --print dispatchers + canonical playbooks

Bundles 14 merge-PRs (#224..#237) since v0.27.0 (2026-04-28). Three
load-bearing themes: **(1) PRD-073 file-first invariant compile-enforced**
(ADR-003 — `LanceStore::*` mutating methods are now `pub(crate)`,
file-first projection wrappers are the only mutation surface), **(2)
ADR-011 Phase B Wave 1** — Plugin and Agent dispatchers shell out to
`claude --print` on the real `claude` 2.1.126 binary, replacing the
fictional `task-tool` from ADR-010, **(3) Track 4-A8 canonical
playbooks** — `release.yaml` + `brownfield-docs.yaml` ship as runnable
templates for marketplace skill/mapping authors.

Real-E2E verification of Phase B Wave 1 (PR 1 / 2026-05-03,
NOTE-049 + EVID-097): 5 measured real `claude --print` invocations
(3 happy-path success + 1 budget-error envelope decode + 1 retracted
env-export attempt), byte-identical argv recording wrapper, validation
guard reject in 0.01s. ADR-011 R_eff = 0.70 grade B (3 evidence packs,
all CL3 supports).

Dependabot: 16 of 18 open alerts auto-close on this `release/v0.28.0
→ main` merge (lockfile in dev already at patch versions per round 2 +
round 3 triage). 2 carry-forward (lru transitive via tantivy, uuid
transitive via mermaid) с обоснованием в `docs/operations/dependabot-triage-2026-05-03.md`.

Pre-conditions verified before cutting: cargo fmt clean, cargo clippy
--workspace --all-targets --features test-helpers -- -D warnings clean,
cargo test --workspace --features test-helpers all PASS (1614+ tests),
forgeplan health clean.

### Added (CI infrastructure)

- **`scripts/check-mcp-tool-count.sh`** — drift detector: compares actual MCP
  tool count in `crates/forgeplan-mcp/src/server.rs` against all documentation
  locations (README, CLAUDE.md, website, docs). Introduced after a v0.28.0
  release audit (external OpenAI agent) found 18 stale references across the
  repo (counts 28 / 37 / 45 / 47 vs actual 63). Script exits 1 on any mismatch
  so CI blocks PRs that add/remove tools without updating docs. Supports
  `--warn` mode for local development and inline `# mcp-count-drift: ignore`
  escape hatch for intentional historical counts.
- **`.github/workflows/forgeplan-health.yml`** step `MCP tool count drift check`:
  wires the drift detector as the final gate of the Architecture Health workflow
  (after `forgeplan health` + `forgeplan validate`). Closes PROB-050 A-30
  "preventive value theoretical" finding (was doc-only, now enforced in CI).
- See [`docs/operations/QUALITY-GATES.ru.md`](docs/operations/QUALITY-GATES.ru.md)
  for full CI gate reference (fmt / clippy / test / health / validate /
  drift-check), including how to run each gate locally and fix common failures.

### Verification (PR 1 + PR 2.5 closures, 2026-05-03 / 2026-05-04)

- **NOTE-049** + **EVID-097**: real-E2E closure of Phase B Wave 1.
  Production `claude` 2.1.126 invoked through PluginDispatcher AND
  AgentDispatcher with byte-identical argv recording wrapper.
  Discovered 5 net-new findings (added to PROB-050 as A-21..A-26 + 1
  A-22 retract via audit C-1 pipefail discipline lesson). Total spent:
  ~$0.98 USD across 5 measured claude invocations.
- **PROB-050 A-3 ✅ closes** with narrowed scope (happy + budget-error
  envelope verified end-to-end on healthy CLI; failure-path JSON
  decode coverage tracked in A-11 + A-16).
- **PROB-050 A-14 wording tightened**: require `#[cfg(test)]` gate for
  `FORGEPLAN_CLAUDE_BIN` (audit S-2 escalates env-injection vector
  CWE-426 from documentation-only mitigation to compile-time gate).
- **PROB-050 A-28 ✅ closes** via YAML rewrite (`Delegation::Agent` →
  `Delegation::Plugin` split for colon-namespaced agent slugs in
  `audit.yaml` steps 1-3). Real-E2E proof on 2026-05-04: all 3 parallel
  agents successfully spawned, claude resolved bare slugs
  (`architect-reviewer`, `code-reviewer`, `security-expert`), 502s
  wall-clock real work + ~$3.50 spent — closing what would have been
  a guaranteed `DispatchError::Transport` reject pre-spawn.
- **PROB-050 A-29 NEW** (discovered during A-28 verification):
  `claude_print::DEFAULT_BUDGET_USD = $1.00` слишком низок для
  adversarial-review playbooks. All 3 audit agents hit `error_max_budget_usd`
  at $1.05-$1.25. Operational fix applied: `audit.yaml` steps 1-3 now
  carry explicit `budget_usd: 5.00`. Methodology fix tracked as A-29
  option (b) for next sprint (tier `DEFAULT_BUDGET_QUICK` /
  `DEFAULT_BUDGET_REVIEW`).

### Added (AI documentation discoverability)

- `website/public/robots.txt`: explicit `Allow: /` for 18 named AI
  crawlers (GPTBot, ClaudeBot, Google-Extended, CCBot, Applebot,
  PerplexityBot, и т.д.) — Forgeplan документация specifically built
  for agentic consumers, signal openness explicitly rather than rely
  on absence of `Disallow`.
- `website/public/llms.txt`: curated entry-point per emerging
  Anthropic/Mintlify convention (https://llmstxt.org/). Provides
  one-shot context for LLM agents discovering Forgeplan: methodology
  links, CLI/MCP reference, getting-started anchor. Without this, AI
  agents had to guess which paths matter.

### Detail — PRD-073 file-first invariant (EVID-094 R_eff=0.80 grade A)

Phase 3a → 3b → 3c → 4. Four adversarial audit rounds
(general / live-test / Rust-focused / final team-lead) closed
7 CRITICAL + 13 HIGH findings. PROB-048 deprecated as resolved.

### Added — file-first projection helpers (15 total)

- 9 mutation helpers: `create_artifact_with_projection`,
  `delete_artifact_with_projection`, `update_metadata_with_projection`,
  `update_body_with_projection`, `update_depth_with_projection`,
  `add_link_with_projection`, `delete_link_with_projection`,
  `add_tags_with_projection`, `remove_tags_with_projection`. Each does
  the {sync_before, mutate, render_after} triplet so callers can no
  longer forget projection.
- 6 sync-from-file helpers: `sync_artifact_from_file`,
  `sync_body_from_file`, `sync_metadata_from_file`,
  `sync_relation_from_file`, `delete_orphan_artifact`,
  `delete_orphan_relation`. For reindex / git_sync / watch where the
  file is already authoritative.
- `add_links_batch_with_projection`: deduplicates pre-sync + post-render
  per unique participant. 100-link bundle: ~600 LanceDB calls + 400 file
  ops → 2×U + N where U is unique IDs.
- `delete_artifact_after_soft_delete`: brief helper for the MCP
  soft-delete pattern (file already in trash, only DB row to drop).
- `MutationError` enum + `MutationResult<T>` alias introduced (typed
  errors); helper signature migration deferred to PRD-073 Phase 3c.
- `marketplace/playbooks/audit.yaml`: reference template for the
  multi-agent adversarial audit pattern. Updated header to reflect
  ADR-011 (claude --print via PluginDispatcher / AgentDispatcher);
  current YAML uses colon-namespaced agent slugs (`agents-pro:architect-reviewer`)
  which are pre-spawn-rejected by `validate_agent_name` until PROB-050 A-28
  introduces a colon-aware slug strategy.

### Changed (BREAKING for downstream library consumers)

- **`LanceStore::*` mutating methods are now `pub(crate)`**: 11 methods
  (`create_artifact`, `update_artifact`, `update_valid_until`,
  `update_depth`, `update_body`, `add_tags`, `remove_tags`,
  `delete_artifact`, `add_relation`, `delete_relation`,
  `delete_relations_for_artifact`) are no longer accessible from
  external crates. External callers must go through
  `forgeplan_core::projection::*` helpers. **Migration**: replace
  `store.create_artifact(&art)` with
  `projection::create_artifact_with_projection(&ws, &store, &art)`.
- **Slugify is now ASCII-only**: `is_ascii_alphanumeric` instead of
  `is_alphanumeric`. Workspaces with cyrillic/CJK slugs require
  `forgeplan reindex` after pulling this version; existing files
  remain on disk but get a fresh ASCII slug on next render.
- **`LanceStore::update_embedding` and `update_r_eff_score` stay `pub`**
  (Class A derived data, ADR-003 Amendment 1).
- **BREAKING (forgeplan-core lib only)**: 16 mutation helpers in
  `projection::*` migrated from `anyhow::Result<T>` to `MutationResult<T>`
  (PRD-073 Phase 3c, ADR-003 Amendment 2). CLI binary and MCP server
  surfaces unaffected. Library consumers see the same `?` ergonomics via
  anyhow's blanket `From<E: std::error::Error + Send + Sync + 'static>`
  impl. Variant taxonomy: `InvalidId`, `InvalidKind`, `EmptyField`,
  `FileNotFound`, `ProjectionMismatch`, `RowNotFound`, `StoreError`. Use
  `MutationError::is_recoverable()` to drive retry / warn-and-continue
  policy instead of string-matching on flattened error messages.
  Concrete migration example for downstream library consumers:
  ```rust
  // Before (anyhow::Result):
  let err = create_artifact_with_projection(...).await.unwrap_err();
  if err.to_string().contains("invalid id") { /* ... */ }

  // After (MutationResult):
  match create_artifact_with_projection(...).await {
      Err(MutationError::InvalidId(_)) => /* fatal input */,
      Err(e) if e.is_recoverable()     => /* transient — retry ok */,
      Err(_)                           => /* fatal — surface to user */,
      Ok(path) => /* happy path */,
  }
  ```
  See ADR-003 Amendment 2 (`.forgeplan/adrs/ADR-003-*.md`) for the full
  before/after error matrix and Phase 3d reserved-variant notes.
- **`sync_artifact_from_file` and `sync_body_from_file` signatures take
  `workspace: &Path`** to enable `FileNotFound { id, path }` typed errors
  with the actual on-disk location. CLI callers (`reindex`, `git_sync`,
  `watch`) updated. (PRD-073 Phase 3c)
- **`update_body_with_projection` now returns `RowNotFound`** (not
  `StoreError`) for the missing-id case — fixes Wave 1A audit finding
  where `is_recoverable() == true` would have mislabeled an
  unrecoverable input error as a transient I/O failure.

### Changed (behavioral — visible to CLI users)

- **All 22 CLI mutation handlers now hold an exclusive workspace lock**
  (30 s timeout) for the duration of the operation. Concurrent
  `forgeplan update` invocations that previously raced now serialize
  cleanly. Scripts using `&` or `xargs -P` against the same workspace
  may see lock-contention errors that were previously silent races.
- **`forgeplan delete` now creates a soft-delete receipt** (parity
  with MCP). Recoverable via `forgeplan undo-last` or
  `forgeplan restore <id>` within 30 days.
- **All markdown writes are atomic** (tempfile + rename). Kill -9
  mid-write no longer leaves zero-length projection files.
- **File frontmatter `title:` now preserves non-ASCII titles verbatim**
  (PRD-073 Phase 3c R2 audit M-R2-3 / security). Previously, an
  artifact created with a Cyrillic / CJK / emoji title (anything that
  slugifies to empty) was rendered with `title: untitled` in the file
  frontmatter — losing the user's original title from the on-disk
  representation while the DB row preserved it. The Phase 3c
  `projection_slug` helper now applies the `untitled` fallback only
  to the on-disk filename (e.g. `prds/PRD-001-untitled.md`), and the
  frontmatter receives the original title. Operators with non-ASCII
  confidential titles should be aware that the file frontmatter now
  contains the full title verbatim (the slug filename already exposed
  partial title information pre-fix; this aligns the two surfaces).
- **`claude` CLI is now a runtime prereq for playbooks that use
  `delegate_to: plugin` or `delegate_to: agent`** (ADR-011, Phase B).
  Replaces the never-shipped `claude-code-plugin` / `task-tool` binaries
  assumed by ADR-010. Plugin and agent steps invoke `claude --print
  --agent <name>` directly via `tokio::process::Command`. Existing
  Claude Code session is reused (no `ANTHROPIC_API_KEY` required for
  interactive runs); CI runs need the env var. Missing binary surfaces
  `DispatchError::DelegateMissing` with install hint pointing to
  https://code.claude.com/docs/en/install. New per-step `Step.budget_usd`
  (default $1.00) and `Step.allowed_tools` (default `[Read, Glob, Grep]`)
  fields control invocation surface; SPEC-003 1.1 → 1.2 (additive).
  Skill, Command, and ForgeplanCore dispatchers are unchanged.

### Added (developer-facing)

- New Cargo feature `forgeplan-core/test-helpers`: exposes
  `*_for_test` escape hatches on `LanceStore` for downstream test
  fixtures. **Gated on `debug_assertions`** so release builds with this
  feature accidentally enabled still get the lockdown. Production
  binaries MUST NOT enable this feature; release builds with both
  feature on AND debug_assertions off compile-error out.

### Fixed

- Path-traversal CVE class on import: `id` field validation in every
  projection helper that composes a filesystem path.
- Multi-line ratchet test scanner: was missing 21 multi-line
  `store\n.method(` invocations under the previous literal matcher.
- `update --depth --title` orphan-file recreation: metadata mutation
  now runs FIRST so subsequent depth/body renders see the new title.
- `mem-foo` vs `mem-foo-bar` prefix collision: exact-path delete via
  `remove_projection_at`.
- 4-process concurrent `forgeplan update` race: workspace lock plus
  lock-then-open ordering (LanceStore connections snapshot at open).
- `add_link / delete_link` warn-and-continue semantics restored
  (target sync + post-render are best-effort, source side fatal).
- `update_body_with_projection` ordering inverted to file-first.
- `forgeplan_import` no longer leaves DB-only state.
- `forgeplan new` non-tty similar-title prompt: explicit `Error: ...
  Fix: --allow-duplicate` instead of silent cancel.

## [0.27.0] — 2026-04-28 — Real subprocess dispatchers + init recommendation hints + greenfield playbook (EPIC-007 Phase 6)

Phase 6 переводит engine layer из v0.26.0 в **user-facing activation**.
PRD-072 / RFC-007 / ADR-010 закрывают Phase 5 deferral: 5 production
`Dispatcher` impls (real subprocess через `tokio::process` + ForgeplanCore
direct call), `forgeplan init` теперь эмитит recommendation hints, и
канонический `greenfield-kickoff.yaml` доступен в marketplace.

### Added — Real subprocess dispatchers (PRD-072 / RFC-007 / ADR-010)

- **`forgeplan-core::playbook::dispatch::{plugin,agent,skill,command,forgeplan_core}_dispatcher`** —
  5 production реализаций trait `Dispatcher`. Замена `MockDispatcher::AlwaysOk`
  в `playbook run --yes` и MCP `forgeplan_playbook_run`.
- **`PluginDispatcher` (FR-1)** — claude-code-plugin subprocess invocation,
  default 600s timeout, fallback_hint surfacing на missing-install.
- **`AgentDispatcher` (FR-2)** — task-tool agent-invoke, default 300s timeout,
  symmetric к plugin path.
- **`SkillDispatcher` (FR-3)** — in-process v1 stub (trace-only). Real registry
  resolution отложена в Wave 5.
- **`CommandDispatcher` (FR-4)** — security-hardened: `env_clear` + allow-list,
  no shell expansion, `--yes` gate trust upstream. Default 180s.
- **`ForgeplanCoreDispatcher` (FR-5)** — direct internal call (no subprocess)
  для `ingest`/`new`/`validate`/`activate`/`search`. Замена Phase 5 CLI
  shell-out — теперь делегация выполняется в том же процессе.
- **`dispatch::helpers::run_subprocess`** — общая обёртка `tokio::process::Command`
  с `kill_on_drop(true)`, `Stdio::piped` для stdout/stderr, `Stdio::null` для stdin,
  concurrent drain через `tokio::join!`, 10 MiB cap, timeout с child kill.
- **Pre-Wave 0 split**: `dispatch.rs` (single 466 LOC) → `dispatch/` directory
  с per-delegate modules. `mod.rs` сохраняет trait + Mock/Recording stubs +
  DispatchError + SecurityError без изменения публичного API.

### Added — Init recommendation wiring (PRD-067 AC-3/4/5/7 closed)

- **`commands::init::run` extension (FR-6)** — после workspace creation
  собирает project signals (`detect_signals`) + installed plugins
  (`detect_plugins(extended_registry)`) + `build_recommendations` +
  `format_recommendations` → emit на stderr.
- **3 bundled `KnownPlaybook` descriptors** — `greenfield-kickoff`,
  `brownfield-docs`, `brownfield-code` — для recommendation engine
  до момента когда полные marketplace YAML файлы land.
- **Backward compat**: `FORGEPLAN_HINTS=0` или non-TTY stderr → no
  recommendation emission (PRD-067 AC-7).
- **Non-fatal degradation**: signal/plugin detection failure → warning
  на stderr + продолжение init (no abort).

### Added — Canonical greenfield playbook (PRD-072 FR-7)

- **`marketplace/playbooks/greenfield-kickoff.yaml`** — 7 шагов через
  `ForgeplanCore` + 1 optional `Skill` step. Все мандатные шаги без
  внешних плагинов: `capture-vision` (note) → `stack-decision` (adr) →
  `kickoff-epic` (epic) → 3× `prd-feature` (parallel after epic) →
  `scaffold-docs` (skill, `on_error: continue`).
- **`forgeplan playbook validate`** проходит: `OK: greenfield-kickoff
  (7 steps)` + `Done.` hint.
- **Documentation footer в YAML** — purpose, expected duration, fit
  в methodology.

### Changed — Schema 1.0 → 1.1 (additive)

- **`Step.timeout_seconds: Option<u32>`** (FR-8) — backward compat:
  старые playbook'и без поля грузятся OK с дефолтом per-delegate
  type (300s general / 600s plugin / 180s command/skill).
- **`SPEC-003 schema_version`** bumped 1.0 → 1.1. Loader принимает
  оба значения (semver-range minor bump).

### Fixed — Phase 6 real-world bugs (PR #220, commit 69ea571)

После merge'а Phase 6 в dev manual smoke testing на release binary
обнаружил 4 production bugs, которые 1834 automated тестов пропустили:

- **HIGH `playbook show <name>`** — name lookup НЕ находил
  `marketplace/playbooks/`. Discovery roots расширены до workspace
  marketplace, не только `.forgeplan/playbooks/` + `~/.claude/plugins/*/playbooks/`.
  Теперь shipping playbooks доступны через name lookup, не только absolute path.
- **HIGH `plugins doctor`** — exit 0 при missing plugins (документировано
  exit 1). Fixed: `if !missing.is_empty() || !outdated.is_empty() { exit(1) }`.
  CI gate теперь работает.
- **HIGH `marketplace/playbooks/brownfield-code.yaml`** — `detect-c4-need`
  step missing `input.id`, validate fails на step 1. Removed broken step,
  playbook reduced 5 → 4 steps, validate clean.
- **CRITICAL systemic** — все error paths возвращали `exit 0`
  (`eprintln!("Error:..."); return Ok(())`). Fixed ~10 sites в
  `commands/playbook.rs` + `ingest.rs`: explicit `std::process::exit(1)`.
  Real CI integration теперь catches all CLI failures.
- **BONUS dev profile fix (commit 0acf884)** — `[profile.dev] debug =
  "line-tables-only"` снижает linker memory ~50%. Закрыт recurring
  `collect2: ld signal 7 [Bus error]` OOM на ubuntu-latest 16GB
  который преследовал PR #217+ Phase 5/6 PRs. Universal CI speedup.

### Fixed — PROB-047 mitigation 1 (PR #221, commit 80f458c)

`scan-import` classifier (`crates/forgeplan-core/src/scan/detect.rs`)
ошибочно классифицировал product guides и instruction files как
PRD-артефакты через **Tier 3 content heuristics** (`## Goals`,
`## Problem`, `## Decision` headings). PR #218 был symptom-only
cleanup — false-positives recurred при следующем scan-import.

- **`is_doc_path(relative_path: &Path) -> bool`** — blacklist для:
  recursive `docs/`, `marketplace/`, plus root-level meta-files
  (`CLAUDE.md`, `AGENTS.md`, `README.md`, `CHANGELOG.md`,
  `CONTRIBUTING.md`, `TODO.md`, `ROADMAP.md`, `LICENSE.md`,
  `SECURITY.md`, plus `.ru.md` localized variants).
- **`detect_kind_with_path(filename, relative_path, content)`** —
  path-aware variant suppresses Tier 3 ONLY. Tier 1 (frontmatter
  `kind:`) и Tier 2 (filename pattern PRD-XXX/RFC-XXX) остаются
  authoritative — explicit signals always win.
- **`detect_kind`** retained as wrapper passing `None` for path
  — backward compat with all 15 existing tests.
- **+11 unit tests**: `is_doc_path` matrix coverage + path-aware
  Tier 3 suppression + Tier 1/Tier 2 precedence under docs.
- **EVID-092** (verdict: supports, congruence_level: 3, evidence_type:
  test) — same-context measurement linked to PROB-047. R_eff: 0.0 → 0.71 (B).
- **Mitigations 2-5 deferred to Phase 7+** sprint (frontmatter precedence
  formalization, scan-import default `--dry-run` + opt-in `--apply`,
  content_hash idempotency, brownfield test fixtures).

### Workspace hygiene (PR #221)

- `.forgeplan/journal/` (PRD-065 playbook runtime per-run JSONL) → gitignore.
- PROB-046 deprecated — resolved via PRD-071 hint contract (shipped v0.25.0).
- EPIC-007 advisory phase advanced to evidence (children 4/5 shipped).
- 9 untracked scan-import false-positives removed via `forgeplan reindex`.
- `forgeplan health`: "Project looks healthy" — 0 blind spots, 0 orphans,
  0 phase mismatches, 0 duplicate pairs.

### Stats

- **+5000 LOC** across `forgeplan-core::playbook::dispatch` (5 dispatchers
  + helpers) + `commands::init::run` extension + canonical YAML.
- **+60 unit tests** (Wave 1: 44 unit tests распределены по dispatchers + helpers).
- **+5 integration tests** в `integration_phase6_init.rs` (empty repo,
  `.obsidian` vault, legacy code with >100 commits, `FORGEPLAN_HINTS=0`,
  signal failure path).
- **Workspace test count**: 1384+ lib + 372+ integration, all PASS.
- **Code quality**: 0 fmt diffs, 0 check warnings, 0 clippy warnings
  (rust 1.91 strict).
- **3 waves × 8 unique agents** через TeamCreate Mode A:
  - Pre-Wave 0: dispatch.rs split + Spike-2 manual c4-architecture run + EVID-090 (CL3)
  - Wave 1: 6 parallel agents (helpers + 5 dispatchers, strict file ownership)
  - Wave 2: 1 agent (init wiring + integration tests)
  - Wave 3: 1 agent (greenfield-kickoff.yaml + validate)
  - Wave 4: 1 agent (this — docs + EVID-091 + CHANGELOG + TODO)

### Deferred to follow-up sprint

- **`Step.timeout_seconds` per-step override (FR-8 wiring)** — schema field
  landed, executor wiring partial; full per-step override через
  `dispatch::helpers::run_subprocess` parameter — Wave 5.
- **Real `SkillDispatcher` registry** — текущий impl = trace-only stub
  (loggable invariants + fallback_hint). Wave 5 = real skill resolution
  через agent-skills capability registry.
- **Per-step env allow-list extension** — сейчас allow-list захардкожен
  в helpers (`PATH`, `HOME`, `FORGEPLAN_WORKSPACE`). PRD-076 (TBD) —
  декларативный `step.env:` override с whitelist через mapping.
- **MCP `forgeplan_ingest`** wrapper — pure CLI command в v0.27.0
  (still); MCP wrapper remains deferred (CLI cover via `forgeplan serve`).
- **3 canonical playbooks** — `brownfield-docs.yaml`, `audit.yaml`,
  `release.yaml` — backlog (greenfield + brownfield-code published).
- **Parallel step execution** — sequential в v1 per PRD-065 Non-Goals.

### References

- ADR-010 `.forgeplan/adrs/ADR-010-*.md` — subprocess invocation strategy
- RFC-007 `.forgeplan/rfcs/RFC-007-*.md` — Phase 6 dispatcher architecture
- PRD-072 `.forgeplan/prds/PRD-072-*.md` — Phase 6 PRD (FR-1..FR-10)
- EVID-090 — Spike-2 tokio::process measurement (CL3 same-context)
- EVID-091 — Phase 6 closure evidence pack (this release)
- EPIC-007 — Playbook Runtime + Pack Marketplace (parent)

## [0.26.0] — 2026-04-28 — Playbook runtime + Ingest engine + Plugin detection (EPIC-007 Phase 2)

Forgeplan становится **оркестратором**. Три новых core capabilities (PRD-065 / PRD-066 / PRD-067) воплощают ADR-009: сам forgeplan-core не генерирует документы — он **знает когда какой playbook запускать**, **кому делегировать каждый шаг**, и **как ингестить output в forge-граф** с обязательной `## Sources` секцией (hallucination-proof invariant). Реализация — четырёхволновой sprint, 9 параллельных агентов, ~9000 LOC, +168 unit tests, plus integration E2E из Wave 4.

### Added — Playbook runtime (PRD-065 / SPEC-003)

- **`forgeplan-core::playbook::{types,loader,executor,dispatch,journal}`** — декларативная YAML-схема + runtime executor.
- **5 типов делегации** (strict typed, no arbitrary shell): `plugin` (Claude Code plugin via Task tool), `agent` (subagent via Task tool), `skill` (agent-skills capability), `command` (opt-in shell), `forgeplan_core` (internal op: `ingest`/`new`/`validate`/`activate`/`search`).
- **DAG-ordering** через `requires:` (step IDs), цикл-detection, unknown-ref detection в loader.
- **`fallback_hint`** — точная install-команда, эмитится если plugin/skill не установлен (AC-4 PRD-065).
- **Journal** в `.forgeplan/journal/playbook-runs.jsonl` — resumable partial failures.
- **JSON Schema** опубликована в `docs/schemas/playbook.schema.yaml` (FR-2).

### Added — Ingest engine (PRD-066 / SPEC-004)

- **`forgeplan-core::ingest::{types,sources,template,engine,idempotency}`** — declarative mapping engine.
- **Tera-style шаблоны** с **whitelist filters** (10): `trim`, `lower`, `upper`, `bullet_list`, `comma_list`, `slugify`, `truncate`, `default(value=...)`, `replace`, `table`. Любой не-whitelisted filter → load error (security boundary, ADR-009).
- **`## Sources` invariant** — `sources_section.include: false` отвергается deserialization, артефакт без Sources не создаётся.
- **`compat_spec_version`** per mapping — semver-pinning upstream plugin output, fail-fast при upstream breaking change.
- **5 source kinds**: `c4-documentation`, `autoresearch`, `git-log`, `ddd-model`, `sparc-spec`.
- **6 target artifact kinds**: `prd`, `adr`, `epic`, `note`, `spec`, `problem`.
- **Idempotency** через `source_hash` — re-run = update existing, не дубликаты (AC-3 PRD-066).
- **JSON Schema** опубликована в `docs/schemas/mapping.schema.yaml` (FR-2).

### Added — Plugin detection + self-describing hints (PRD-067)

- **`forgeplan-core::plugins::{detection,registry,hints}`** — детектит installed plugins.
- **Detection paths**: `~/.claude/plugins/cache/`, `.claude/plugins/`, `.agentskills/`, `.cursor/skills/`.
- **Project signals**: `empty_repo`, `legacy_code_no_docs`, `docs_vault_present`, `has_package_json`, `has_cargo_toml`, `git_commit_count`.
- **Recommendation engine** — signals × installed_plugins → applicable playbooks; emitted в init hint.
- **CLI**: `forgeplan plugins {list|doctor|info <name>}`.

### Added — CLI / MCP surface

- **5 new CLI commands**: `forgeplan playbook {list|show|run|validate}`, `forgeplan ingest`, `forgeplan plugins {list|doctor|info}`.
- **8 new MCP tools** wrapping the same surface for agent integration.
- All новые команды эмитят PRD-071 hint markers (`Next:` / `Or:` / `Wait:` / `Done.` / `Fix:`) — coverage 100% по drift-prevention audit script.

### Added — Canonical marketplace assets

- **`marketplace/mappings/c4-to-forge.yaml`** — production-ready mapping для c4-architecture plugin output. Per EVID-088 (Spike-1 measurement): target=`note` по умолчанию (не `prd`/`spec`) — code-derived артефакты не имеют product-context для PRD/SPEC validation gate.
- **`marketplace/playbooks/brownfield-code.yaml`** — 5-step canonical playbook: `detect-c4-need` → `run-c4-architecture` (Plugin) → `ingest-c4` (ForgeplanCore + mapping) → `run-history-miner` (Skill) → `summary-note` (ForgeplanCore). `triggered_by: { has_git: true, commit_count_min: 50, has_docs: false }`.

### Added — Documentation

- **`docs/operations/PLAYBOOK-AUTHORING.ru.md`** — guide для авторов playbook'ов: 5 типов делегации, DAG, fallback hints, conventions.
- **`docs/operations/INGEST-MAPPINGS.ru.md`** — guide для авторов mapping'ов: Tera caveat (`default(value="...")`), whitelist, hallucination-proof invariant, target=note default per EVID-088.
- **`docs/README.md` + `docs/README.ru.md`** — index updates.

### Stats

- **+9000 LOC** across 3 new modules + CLI + MCP.
- **+168 unit tests** (W1: 39 / W2: 110 / W3: 58, including 16 dogfood E2E from Wave 3) + Wave 4 integration E2E.
- **0 fmt diffs / 0 clippy warnings** on default and `--features semantic-search`.
- 4 waves × 9 unique agents (1 architect + 3 W1 + 5 W2 + 4 W3 + 2 W4) с gate checks per wave.

### Deferred to follow-up sprint

- **Real Plugin / Agent / Skill dispatchers** — Wave 3 экзекутор делегирует через mocked Task tool subprocess в этом релизе. Production wiring (через runtime Task tool API) — следующий sprint.
- **MCP `forgeplan_ingest`** — pure CLI command в v0.26.0; MCP wrapper отложен (CLI cover тех же scenarios через `forgeplan serve`).
- **`brownfield-docs-pack` / `greenfield-pack`** — only `brownfield-code.yaml` published canonical в этом релизе.
- **Parallel step execution** — sequential в v1 per PRD-065 Non-Goals; parallelizable DAG planner — v2.

### References

- ADR-009 `.forgeplan/adrs/ADR-009-*.md` — orchestrator pivot decision
- EPIC-007 — Playbook runtime + Pack marketplace (parent)
- PRD-065 / SPEC-003 — Playbook runtime + schema
- PRD-066 / SPEC-004 — Ingest engine + mapping schema
- PRD-067 — Plugin detection + hints
- EVID-088 — Spike-1 c4-to-forge concept validation (CL3)
- EVID-089 — Phase 5 implementation evidence pack

## [0.25.0] — 2026-04-27 — Unified hint contract across CLI + MCP (PRD-071 complete)

Forgeplan теперь говорит агентам что делать дальше. Каждый CLI и MCP вывод эмитит **один** контрактный маркер (`Next:` / `Or:` / `Wait:` / `Done.` / `Fix:`) — никаких больше «agent reads no-hint output → re-reads CLAUDE.md → guesses → loops». 5-rule контракт (PRESENCE / ACTIONABILITY / DETERMINISM / CONDITIONALITY / CONSISTENCY) реализован за 5 циклов multi-agent sprint, audit coverage 0% → **100% (70/70)**.

### Added — 5-rule hint contract (PRD-071)

- **`Next: <full command>`** — primary action with real IDs (no `<placeholder>`)
- **`Or: <command>`** — alternate when primary blocks
- **`Wait: <condition>`** — async/TTL retry signal
- **`Done.`** — terminal success (workflow complete)
- **`Fix: <command>`** — error remediation (paired with `Error:` line)
- JSON output: `_next_action` field (string or null)
- MCP responses: `_next_action` in success + error data

### Added — Drift prevention infrastructure

- **`crates/forgeplan-cli/tests/hint_contract.rs`** — 36 integration tests asserting every covered command emits contract marker AND no forbidden placeholders. New CLI/MCP command without hint **fails CI**.
- **`scripts/audit-hints.sh`** — coverage metric (CI-ready), recognizes all 5 markers.
- **`docs/methodology/agent-protocol.md`** — full contract spec with good/bad hint examples and agent reading protocol.
- **`CLAUDE.md`** — Hint protocol section (5-line agent reference).

### Changed — backward-compat preserved

- `forgeplan list --json` and `forgeplan tree --json` retain bare-array stdout (`jq '.[]'` and existing scripts not broken). Hint moves to **stderr** in JSON mode.
- All existing CLI text outputs preserved — hints are additive new lines at end.
- MCP `_next_action` field was already present (just normalizing values).

### Fixed — edge cases

- 9 commands (get/delete/update/score/estimate/progress/calibrate/validate/link) now emit `Fix: forgeplan list` on "Artifact not found" errors. Previously only `Error:` line — failed PRESENCE rule for not-found path.
- Audit script now recognizes `Fix:`/`Or:`/`Wait:`/`Done.` markers (was only `Next:` — produced false negatives).

### Sprint metrics

- 5 cycles × 3 parallel agents = 9 unique agents
- 90 files changed (+3994, -539)
- 1140 lib + 36 hint_contract + 104 cli_integration_test = **1280 tests passing**
- 0 fmt diffs, 0 clippy warnings
- EVID-086 linked to PRD-071, R_eff 0.70 (overall 0.80 A grade)

## [0.24.0] — 2026-04-19 — Orchestrator dispatcher for 2-5 sub-agents (PRD-057 complete)

Forgeplan now dispatches work. One MCP call — `forgeplan_dispatch
--agents N` — hands the orchestrator a parallel-safe plan: which
artifacts each sub-agent should work on, which defer to a serial queue,
and human-readable reasoning for every decision. Ends the manual
"read graph + blocked + list + mental overlap calc" loop that was the
original PRD-057 problem statement.

Four increments (Inc 2, 3, 4) + two adversarial audit rounds (R2 3-agent
mid-sprint, R3 4-agent final) + 94 net new tests (1391 total). Builds
on the Inc 1 workspace lock shipped in v0.23.1.

### Added — Agent identity (Inc 2, FR-009 + AC-5)

- **`AgentIdentity`** captures which MCP client last mutated an artifact
  via `clientInfo` and stamps `last_modified_by: name/version` into
  frontmatter on every write.
- **Unknown-frontmatter preservation** — `projection` now keeps
  agent-owned fm fields (`last_modified_by`, `domain`,
  `affected_files`) across re-renders triggered by unrelated tools.
- **Unicode / control-char rejection** in `AgentIdentity::new` — blocks
  bidi override, ZWJ, RTL, newlines, path separators.
- **Activity log** carries the captured `clientInfo` — previous `None`
  TODO closed.

### Added — Claim protocol (Inc 3, FR-004..006, FR-014, AC-2..3)

- **`ClaimStore`** — soft-coordination signal "agent X works on ID
  until T". YAML files at `.forgeplan/claims/<ID>.yaml` (gitignored).
  TTL 1 min..24 h, default 30 min. Same-agent calls renew; expired
  claims transparently overwritten.
- **Three new MCP tools**: `forgeplan_claim`, `forgeplan_release`
  (`force: true` orchestrator escape hatch), `forgeplan_claims`.
- **Atomic writes** via tempfile + rename.
- **64 KB YAML cap** + path-traversal guard (R2 security HIGH fix).

### Added — Orchestrator dispatcher (Inc 4, FR-001..003, FR-010..011, AC-1)

- **`forgeplan_dispatch`** returns `{buckets, serial_queue, reasoning,
  candidate_count, claimed_count, blocked_count, skipped_parse_errors}`.
- **Jaccard file-overlap detection** (0.3 default threshold).
  Empty `affected_files` biases to serial (R-2 safety).
- **Least-loaded-first greedy packing** — distributes, deterministic.
- **Graph-aware** — blocked artifacts excluded via `kahn_sort`.
- **Claim-aware** — claimed artifacts skipped with reasoning.
- **Skill matching** via `agent_skills` vs artifact `domain`.
- **Markdown-section fallback** — legacy artifacts with only
  `## Affected Files` body section are hydrated via
  `extract_affected_files(body)`.
- **Input clamps**: `MAX_AGENTS=64`, `MAX_SKILLS_PER_AGENT=32`,
  `MAX_AFFECTED_FILES=512`, 512-byte path cap (R3 CWE-770 fix).

### Added — Integration surface (FR-012, FR-013)

- **`forgeplan_health`** body includes `active_claims`,
  `active_claim_count`, `skipped_claim_files`.
- **`forgeplan_get`** `_next_action` appends claim holder + expiry
  when a live claim exists.

### Security

- Path traversal refusal in `ClaimStore` (CWE-22).
- Unicode homograph rejection in `domain` (CWE-176).
- Resource caps on `agents`, skills, file lists, YAML size (CWE-400/770).
- Control chars rejected in agent identity.

### Performance

- Read-only tools (`dispatch`, `claims`, `health`, `get`) don't acquire
  the workspace lock — orchestrator 1 Hz polling doesn't serialize
  writers (R2 architect MED).
- `ClaimStore::list_active_map` for O(1) dispatcher joins.

### Testing

- **+94 tests** (1297 → 1391). 13 dispatch algorithm, 26 claim store
  (inc. hardening), 14 MCP wiring + validation, 10 dogfood E2E, 4
  workflow variations, 1 AC-4 concurrent-forgeplan_new unique-ID E2E.
- **Two adversarial audit rounds** (R2 3-agent, R3 4-agent with
  production-validator for FR/AC task-completion) — 30 findings
  closed with regression tests.

### Deferred to v0.25+

- Shared `kv_yaml` abstraction across `phase::store` + `claim` + future
  dispatch-cache.
- Per-request identity for HTTP/SSE transports.
- `load_frontmatter_full` primitive to dedupe 10 read→parse sites.
- `ListFilter::parent_epic` push-down.
- `DispatchDecision` structured enum for `reasoning` (i18n).
- `list_active_map → HashMap<String, Claim>` for holder-based routing.
- ADR separating claim (ephemeral) from phase (durable) state.
- Agent profiles at `.forgeplan/agents/<agent_id>.yaml` (v0.27 roadmap).

### References

- PRD-057 `.forgeplan/prds/PRD-057-*.md`
- EVID-077 `.forgeplan/evidence/EVID-077-*.md` — R_eff=1.00, CL3

## [0.23.1] — 2026-04-19 — Multi-agent workspace lock foundation (PRD-057 Inc 1)

First safety primitive for multi-agent workflow — workspace-level file
lock that serializes LanceDB write operations across 2-5 concurrent
sub-agents sharing a `.forgeplan/` directory. Patch bump, no breaking
changes, no new user-facing tools.

### Added

- **`forgeplan-core::workspace::lock`** module with `WorkspaceLock`
  RAII guard and `acquire_workspace_lock` async helper. Uses `fs2`
  flock primitive (Unix) / LockFileEx (Windows). Released automatically
  on drop including process crash.
- **30-second timeout** with exponential backoff (10ms → 1000ms) —
  no indefinite hang if a sibling agent is stuck.
- **Symlink guards** on both workspace directory and lock file
  (parity with PRD-055 R3 + PRD-056 hardening).
- **`#[must_use]`** on guard — compiler catches accidental immediate
  drop via `let _ =`.

### Wrapped with lock (all MCP write entry points)

- `forgeplan_new` — prevents duplicate ID collision under concurrent
  `next_id` allocation.
- `forgeplan_update`
- `forgeplan_delete`
- `forgeplan_supersede`
- `forgeplan_deprecate`

### Hygiene

- `.gitignore`: `.forgeplan/.lock` and `.forgeplan/claims/` (prep for
  PRD-057 Inc 2-4).

### Verification

- **1297 tests pass / 0 fail** (+6 new regression tests:
  - `acquire_creates_lock_file`
  - `lock_releases_on_drop`
  - `concurrent_acquirers_serialize_and_total_time` (strengthened
    with wall-time lower bound)
  - `timeout_surfaces_when_lock_held`
  - `symlinked_workspace_dir_is_refused` (unix)
  - `symlinked_lock_file_is_refused` (unix)
- `cargo clippy --workspace --all-targets -D warnings`: clean.
- `cargo fmt --check`: 0 diffs.
- Rust 1.95 toolchain pinned via `rust-toolchain.toml`.

### Audit

5-agent audit Round 1 (security + logic + arch + rust + task-completion)
found 1 CRITICAL + 2 HIGH + 4 MEDIUM — **all fixed** in the same PR
before merge. Net verdict: APPROVE_WITH_FIXES from all 5 agents post-
hotfix.

### Not included — planned for v0.24.0

- `Claim` module + `forgeplan_claim` / `_release` / `_claims` MCP
  tools (PRD-057 Inc 3).
- Agent identity capture (`client_info` → `last_modified_by`
  frontmatter field) (PRD-057 Inc 2).
- `forgeplan_dispatch --agents N` tool (PRD-057 Inc 4) — the dispatcher
  that suggests parallel-safe buckets based on dep graph, file-overlap
  Jaccard, and domain-skill matching.

Refs: EPIC-005, PRD-057 Inc 1, PR #192.

---

## [0.23.0] — 2026-04-18 — Advisory phase state machine (PRD-056, EPIC-005)

First shipped child of **EPIC-005 "Phase state machine & workflow-aware
methodology umbrella"**. Every artifact in the greenfield workflow now
has a visible `current_phase` that auto-advances through the methodology
cycle (`shape → validate → adi → code → test → audit → evidence → done`)
with full transition history on disk.

**Advisory-only** — no existing tool is blocked. Full enforcement lands
in a later PRD under EPIC-005.

### Added — phase state module (`forgeplan-core::phase`)

- Per-artifact state file at `.forgeplan/state/<ID>.yaml` (gitignored)
  with `current_phase`, `workflow_type`, `advanced_at`, append-only
  `history: Vec<PhaseTransition>`, `schema_version`.
- `Phase` enum (Unknown/Shape/Validate/Adi/Code/Test/Audit/Evidence/Done)
  with `as_str()` and `suggested_next()` helpers.
- `WorkflowType` enum (currently Greenfield — brownfield/hotfix/research/
  review-fix/refactor are follow-up child PRDs under EPIC-005).
- Atomic writes: tmp+rename with pid+nanos+AtomicU64-counter filename,
  `create_new(true)` against symlink planting, fsync(file) + fsync(dir).
- Symlink guards on both state directory AND target file, read + write.
- Path traversal defense via `validate_artifact_id` at every entry point.
- Size caps: `MAX_HISTORY_ENTRIES=1024` (FIFO drop preserving index 0),
  `MAX_REASON_LEN=512`, `MAX_STATE_FILE_BYTES=1 MiB`, `MAX_ARTIFACT_ID_LEN=128`.
- Forward-compat: `schema_version > CURRENT` → refused (no silent data loss).
- Corrupt YAML quarantined to `<id>.yaml.corrupt.<timestamp>` rather
  than clobbered — preserves audit-trail forensics.

### Added — auto-advancement hooks (MCP server)

- `forgeplan_new` → `phase=shape` on successful artifact creation.
- `forgeplan_validate` PASS → `phase=validate`.
- `forgeplan_activate` / `_supersede` / `_deprecate` → `phase=done`.
- All hooks fire-and-forget: failures logged via `tracing::warn`,
  never break the calling tool (advisory invariant).

### Added — MCP tools

- **`forgeplan_phase <id>`** — read current phase + workflow_type +
  timestamps + full append-only history. Missing state returns
  `{current_phase: "unknown"}`, never an error.
- **`forgeplan_phase_advance <id> --to <phase> [--reason]`** — manual
  override, appends to history, does NOT validate ordering (advisory
  layer allows out-of-order jumps). `reason` capped at 4096 bytes at
  MCP boundary + 512 bytes on persist.
- `PhaseArg` JSON-Schema enum so LLM clients constrain-sample exact
  values — no paraphrases.

### Added — integration

- `forgeplan_get` response now appends current phase to `_next_action`
  (`"… Phase: \`shape\` → next \`validate\`."`) when tracking is active.
- `forgeplan_health` response includes `advisory_phase_mismatches[]` —
  artifacts with `status=active` but `current_phase` still early-cycle
  (shape/validate/adi). Strictly advisory — no health failure.

### Added — config

- New optional `phase.enabled: bool` block in `.forgeplan/config.yaml`
  (default `true`). Flip to `false` for exact pre-v0.23.0 semantics
  without recompile.

### Fixed — hygiene

- `.gitignore`: added `.forgeplan/logs/` (forgotten in v0.21.0 — activity
  log was leaking into git) and `.forgeplan/state/` (new in this release).

### Verification

- **1291 tests pass / 0 fail** (+30 new vs v0.22.1 baseline):
  - 12 phase module unit tests
  - 14 regression tests (10 from Round 1 + 4 from Round 2 audits)
  - 4 incidental matches
- `cargo clippy --workspace --all-targets -D warnings`: clean.
- `cargo fmt --check`: 0 diffs.
- **2 audit rounds** by multi-agent panel (security + logic + rust +
  architect): 2 CRITICAL + 7 HIGH + 3 MEDIUM findings, **all fixed**
  before ship. R_eff(PRD-056) = 1.00, Grade A.

### Not included — deferred to follow-up PRDs

- `forgeplan_phase_backfill` command (FR-009, COULD) — populate
  phase state for existing ~100 artifacts.
- Full phase enforcement ("замки") — tools refuse to work not in their
  phase. Separate PRD under EPIC-005.
- Brownfield, audit-hotfix, research, review-fix, refactor workflow
  phase enums — each own child PRD under EPIC-005.
- Read-side `O_NOFOLLOW` TOCTOU closure (platform module needed).
- `thiserror`-typed `PhaseError` (advisory module, anyhow is fine here).

Refs: EPIC-005, PRD-056, EVID-076.

---

## [0.22.1] — 2026-04-18 — Undo hardening (post-ship audit Round 3)

Security + correctness hotfix for the undo subsystem shipped in v0.22.0.
A 4-agent multi-lens audit of the PRD-055 code found 2 CRITICAL + 5 HIGH
real issues. All fixed here with regression tests.

### Fixed — Security

- **Path traversal via tampered `projection_path`** (C-1 sec). Restore no
  longer trusts `receipt.snapshot.projection_path` verbatim. Destination
  is recomputed from `workspace + kind + id + slug(title)` and verified
  with `canonicalize().starts_with(workspace)`. An attacker-crafted
  receipt pointing at `/etc/passwd` is refused.
- **Unsanitized strings from receipts reached the agent** (H-1 sec).
  `report.warnings`, `relations_skipped`, and `receipt_id` in
  `forgeplan_restore` / `forgeplan_undo_last` responses now go through
  the same `sanitize_for_hint()` pipeline used elsewhere. Prompt-injection
  content planted in a receipt can no longer ride into agent context.
- **Symlinked trash directory or source projection** (H-2 sec). Both
  `write_receipt` and `trash_projection` now `symlink_metadata`-check
  their inputs and refuse if either is a symlink — prevents an attacker
  who can write the `.forgeplan/` tree from redirecting rename targets
  outside the workspace.

### Fixed — Correctness

- **`mark_consumed` failure silently left receipt unconsumed** (C-1
  logic, FR-011). A subsequent `undo_last` re-applied the same receipt
  (harmless for delete, misleading `Ok` for supersede/deprecate).
  `apply_restore` now propagates the error with clear manual-recovery
  instructions.
- **Receipt ID collision at 1/65 536 under concurrent deletes** (H-1
  logic). Replaced the 16-bit nanos-mask suffix with a 32-bit PRNG
  (`rand::random::<u32>()`) → effective collision probability
  ~1/4 294 967 296.
- **Title edits after creation broke projection resolution** (H-2
  logic). `soft_delete_capture` now scans `<kind>/<ID>-*.md` on the
  filesystem and uses the real filename, falling back to current-title
  slugify only if scan fails. Delete no longer silently leaves an
  orphan markdown that `scan-import` would resurrect.
- **Supersede/deprecate restore on collision branch overwrote a
  different artifact** (H-4 logic). Now refuses if `existing.kind !=
  snapshot.kind` with an explicit error suggesting manual resolution.

### Hardened

- Parent-directory fsync after `write_receipt` file sync (ext4/xfs
  durability — `fsync(file)` alone can lose the directory entry on a
  hard crash).
- `is_cross_device` now handles Windows `ERROR_NOT_SAME_DEVICE` (17) in
  addition to Unix `EXDEV` (18).

### Verification

- **1261 tests pass / 0 fail** (+6 new regression tests covering each
  finding: traversal-projection refusal, `mark_consumed` propagation,
  kind-mismatch refusal, 32-bit PRNG uniqueness, symlinked-trash
  refusal, symlinked-source refusal).
- `cargo clippy --workspace --all-targets -D warnings`: clean.
- `cargo fmt --check`: 0 diffs.

Refs: PRD-055 post-ship audit (4-agent panel: code-reviewer,
security-auditor, rust-pro, architect-reviewer).

---

## [0.22.0] — 2026-04-18 — Reversible destructive ops (PRD-055 complete)

Completes the undo story started in v0.21.0. Every destructive operation —
`delete`, `supersede`, `deprecate` — is now recoverable via a single tool
call within a 30-day TTL window.

### Added — wrapping of destructive ops (PRD-055 increment 2)

All three destructive tool handlers now go through `soft_delete_capture`
before mutating the store:

- `forgeplan_delete`: writes a receipt with full snapshot (body, metadata,
  outgoing + incoming relations), moves the markdown projection into
  `.forgeplan/trash/`, then removes the store row.
- `forgeplan_supersede`: writes a receipt capturing the original status,
  then applies the lifecycle transition. Projection stays in place.
- `forgeplan_deprecate`: same pattern.

Crash invariant (PRD-055 ADR #4): receipt is written BEFORE the store
mutation. A crash in between leaves a harmless orphan receipt which TTL
purge later collects.

Every destructive-op response now includes a `receipt_id` field and a
`_next_action` hint pointing at `forgeplan_undo_last` or
`forgeplan_restore <id>`.

### Added — restore and undo-last tools (PRD-055 increment 3)

- **`forgeplan_restore id=<ID>`** — finds the newest non-consumed receipt
  for that ID, applies restore. For delete: recreates the store row,
  moves the projection back, re-links all captured relations. For
  supersede/deprecate: resets status to pre-op value and drops the new
  link. Orphaned relation targets are tracked in `relations_skipped`.
- **`forgeplan_undo_last within_hours=<N>`** — finds the newest
  non-consumed receipt across all artifacts within the window (default
  24h, max 720h), applies the same restore logic. Never guesses: returns
  an explicit error if the window is empty.

Transactional semantics (FR-011): receipt is marked consumed LAST.
Collision handling (R-3): restore refuses if an artifact with the same
ID already exists in the store.

### Verification

- **1255 tests pass / 0 fail** (+19 undo tests across receipt and restore
  modules, +4 integration tests).
- `cargo clippy --workspace --all-targets -D warnings`: clean.
- `cargo fmt --check`: 0 diffs.

### User-visible workflow

Before: `forgeplan_delete PRD-048` → artifact permanently gone.

After:
```
forgeplan_delete PRD-048
  → receipt written, projection moved to trash, store row removed
  → response: receipt_id + hint "reversible via forgeplan_undo_last"

forgeplan_undo_last
  → PRD-048 restored with identical body, metadata, relations
```

Refs: PRD-055 (now functionally complete), PRD-054.

---

## [0.21.0] — 2026-04-18 — Activity log + soft-delete receipt infrastructure

Builds on the v0.20.0 tool-quality work. Adds two pieces of observability
and recovery infrastructure that make agent-driven use of forgeplan
materially safer.

### Added — Activity log (PRD-054)

Every MCP tool invocation is now recorded in an append-only JSONL file at
`.forgeplan/logs/tools-YYYY-MM-DD.jsonl`. One file per UTC day, daily
rotation happens automatically on first write. Each entry captures
timestamp, tool name, SHA-256-prefix hash of args (args content is
NOT logged by default — prevents secrets in titles / descriptions from
leaking into the log), duration, status (`ok` / `tool_err` / `rpc_err`),
workspace path, and optional client info.

Two new MCP tools surface the log:

- `forgeplan_activity` — query with `since_hours` (default 24, max 720),
  `tool` (comma-separated filter), `status`, `limit` (max 5000). Returns
  entries, warnings about corrupted lines, and a `_next_action` hint.
- `forgeplan_activity_stats` — per-tool aggregates (count, err_count,
  p50/p95/total ms), sorted by total time descending.

Dispatch wrapper sits on top of rmcp's `ToolRouter.call` — any existing
or future tool is logged automatically without per-handler changes. Log
writes fire-and-forget via `tokio::spawn` so the tool response path adds
zero latency. Log-write failures are observed via `tracing::warn` and
never fail the parent tool call.

CLI parity is planned for a future release.

### Added — Soft-delete receipt infrastructure (PRD-055, increment 1 of 3)

Foundation for reversible destructive operations. New module
`forgeplan-core::undo` provides the receipt data model, JSON
serialization, trash directory layout, TTL-based lazy purge, and
cross-platform filesystem rename with fallback to copy+remove for
cross-device moves.

Does NOT yet wire into `forgeplan_delete` / `forgeplan_supersede` /
`forgeplan_deprecate` — those still do hard-delete. Wiring is
planned for v0.22.0. This release ships the underlying primitives so
integration tests and tooling can exercise the receipt format now.

Key design decisions documented inline in [PRD-055](.forgeplan/prds/PRD-055-undo-and-soft-delete-reversible-destructive-operations-with-forgeplan-restore-and-forgeplan-undo-last.md):
1. Move-to-trash plus receipt, not store tombstone column
2. JSON format, not binary
3. One receipt per operation (inspectable history)
4. Write receipt BEFORE mutation (crash invariant — orphan receipts are
   harmless, but the reverse order would cause data loss)
5. Lazy TTL purge on invocation, no background daemon
6. Relations captured in receipt, not re-derived on restore

Default TTL: 30 days. Configurable per-workspace once the wiring lands
in v0.22.0.

### Changed — Developer experience

- Pinned Rust toolchain to 1.95 via `rust-toolchain.toml` — prevents
  the class of bug where `cargo clippy` passes locally but fails on CI
  due to a version skew between developer and runner (hit PR #178 on
  first push with `clippy::unnecessary_sort_by`).

### Verification

- **1245 tests pass / 0 fail** (+31 new across activity + undo modules,
  of which 18 in activity and 13 in undo).
- `cargo clippy --workspace --all-targets -D warnings`: clean.
- `cargo fmt --check`: 0 diffs.
- E2E smoke on fresh tempdir: activity log writes 3 JSONL lines across
  3 tool calls, no secret content leaks into log body.

### Scope trade-offs

`forgeplan_restore` and `forgeplan_undo_last` MCP tools are deferred to
v0.22.0 along with the wrapping of destructive ops. Shipping the
primitives now exercises the receipt format under real CI and lets the
wiring increment land as a cleaner, smaller PR.

Refs: PRD-054, PRD-055.

---

## [0.20.0] — 2026-04-18 — MCP silent-failure hotfix + tool quality (3-round audit)

Originally a v0.19.1 hotfix for two independent silent failures blocking
MCP adoption in v0.19.0 — users who ran `brew install forgeplan &&
forgeplan mcp install --client claude && restart Claude Code` got
**zero tools visible**. Grew via three full audit rounds into a feature
release: every tool now carries workflow guidance and is hardened
against invisible prompt-injection.

### Fixed — the original hotfix

- **`ServerCapabilities::default()` returned empty `{}`** — per MCP spec,
  clients skip `tools/list` when `tools` capability is absent. All 45
  tools invisible after `forgeplan mcp install`. Fix:
  `ServerCapabilities::builder().enable_tools().build()`.
- **`.mcp.json` carried `transport: "stdio"` field** — not MCP spec,
  silently ignored by Claude Code, compounded the capability miss. Fix:
  drop `transport`; `smart_merge` narrowly removes legacy entries.

### Added — tool discoverability

- **ToolAnnotations on all 45 tools** — `title`, `readOnlyHint`,
  `destructiveHint`, `idempotentHint`, `openWorldHint`. Claude Code now
  auto-approves safe reads and warns before destructive ops.
- **Schema enums × 6** — `relation`, `kind`, `status`, `journal.kind`,
  `phase`, `grade` switched from prose strings to JSON-Schema enums.
  LLMs constrain-sample against these so `"informs"` is verbatim, not
  paraphrased as `"inform"`.
- **`_next_action` on 42/42 tools** — 34 as structured JSON field on
  success, 8 as `_next_action:` prose in error text (via `err_hinted` /
  `artifact_not_found` / `llm_err`). Every response — success or
  error — tells the agent what to do next.

### Security — invisible prompt-injection hardening

- **`sanitize_for_hint()`** strips structural punctuation plus invisible
  Unicode classes: zero-width joiners, bidi overrides/isolates, BOM,
  soft-hyphen, variation selectors, tag characters. Applied at every
  `format!` splice of user-controlled values. 15 new unit tests.
- **`llm_err` no longer echoes upstream error bodies** — provider errors
  sometimes include request IDs and header fragments; now logged only.

### Fixed — silent-failure class

- `unwrap_or(Value::Null)` replaced with `hinted_result<T>()` helper —
  serialization failure surfaces as `McpError::internal_error` instead
  of a `Null` response.
- `forgeplan_blocked.blocked_count` was reporting `cycles.len()` instead
  of `blocked.len()`; fixed.
- `forgeplan_fpf_check` dead match arms (`"deny"/"block"/"warn"`) —
  core emits `EXPLORE`/`INVESTIGATE`/`EXPLOIT`; match rewritten.
- Race-condition panic in `forgeplan_link` when artifact deleted
  concurrently — fixed.

Refs: PROB-039, PRD-048, three audit rounds evidence.

---

## [0.19.0] — 2026-04-16 — One-command MCP install + Clippy 1.95 + website i18n RU

Feature release: `forgeplan mcp install` for frictionless AI agent setup,
website i18n with 144 Russian pages, Mermaid diagrams, and Rust 1.95 clippy compliance.

### Added

- **`forgeplan mcp install --client claude|cursor|windsurf`** — one-command
  MCP server configuration. Smart-merge replaces `command`/`args`/`transport`
  while preserving user `env` (API keys, custom paths). Idempotent, safe to
  re-run. Cross-platform: macOS / Linux / Windows.
- **`forgeplan mcp serve`** — alias for `forgeplan serve` (MCP convention naming).
- **`--use-name [forgeplan|fpl]`** — write the short binary name instead of
  absolute path. For terminal-based clients where `$PATH` is set up.
- **`--scope user|project`** — install to user-global (`~/.claude.json`)
  or project-local (`./.mcp.json`).
- **`--dry-run`** — preview proposed changes without writing.
- **`--binary-path`** — override binary path with validation (absolute, exists,
  executable, no control chars / bidi overrides).
- **Binary detection** prefers PATH-resolved symlink over `current_exe()`.
  Fixes Homebrew upgrade breakage where versioned Cellar path goes stale.
- **Symlink rejection** in atomic write — prevents `.mcp.json -> /etc/passwd`
  type attacks via pre-planted symlinks.
- **Website i18n** — 144 Russian pages via Starlight native i18n + Gemini 2.5
  Flash batch translation. Language switcher EN↔RU. (PRD-047)
- **6 Mermaid diagrams** in EN+RU docs (pipeline, ADI, R_eff, tutorial,
  lifecycle, graph).
- **MCP setup guide** — `docs/guides/mcp-setup` (EN + RU). Covers quick install,
  smart-merge, troubleshooting.
- **Website UI polish** — wider search bar, compact theme toggle + language
  switcher, Cloudflare `/ru/` redirects.

### Fixed

- **Clippy 1.95 compliance** — `collapsible_match` (8 occurrences in
  `forgeplan-core`) and `unnecessary_sort_by` (3 occurrences) converted to
  match guards and `sort_by_key(Reverse(...))`.
- **PROB-026** tag canonicalization + **PROB-027** reindex without `lance/`.
- **PROB-035** + **PROB-036** deprecated (resolved by PRD-046 + PRD-047).

### Stats

- 1194 tests (+44 from v0.18.0 baseline 1150)
- 294 website pages (+2 from v0.18.0 baseline 292)
- 0 clippy warnings on Rust 1.95 (stricter than 1.91 / 1.94)
- PRD-048 R_eff: 0.80 (Adequate), EVID-075 active
- 2 adversarial audit rounds (4 agents), 10 CRITICAL/HIGH/MEDIUM findings, all fixed

---

## [0.18.0] — 2026-04-11 — Production BM25 + Russian morphology + quality gates

Feature release upgrading the search engine and codifying quality rules.

### Added

- **Production BM25 engine** (`bm25` crate v2.3.2). Replaces 140 LOC
  hand-written BM25 with production-quality implementation including
  stemming, stop-word removal, and unicode segmentation.
- **Russian morphology support**. `LanguageMode::Detect` with `whichlang`
  auto-selects Snowball stemmer per document/query. "аутентификация"
  now matches "аутентификации" via shared stem. 17 languages supported.
- **Template noise stripping**. `strip_indexing_noise()` removes YAML
  frontmatter, template placeholder lines `{...}`, markdown table rows
  `|...|`, and HTML comments from BM25 index. Fixes false positives
  where `forgeplan search "auth"` matched unrelated PRDs via `author:`
  in frontmatter.
- **O(N) batch search**. Single-pass `search_scores()` replaces O(N²)
  per-record `.score()` calls. 193-artifact corpus: 0.23s.
- **8-point verification checklist** in CLAUDE.md — mandatory before
  every commit/PR. Covers: unit tests, edge cases, E2E on fresh
  workspace, verbatim template test, dogfood stress test, regression
  guard (A/B), negative tests, cross-language verification.

### Changed

- Health debt resolved: 8 active stubs deprecated/superseded, 5
  duplicate EVID pairs deprecated, 3 orphan NOTEs linked. Health
  dashboard reports "Project looks healthy!" with zero warnings.

### Tests

- 1150 tests pass (+19 from v0.17.2 baseline 1131).
- New regression tests: Russian morphology (2), English stemming (1),
  plural forms (1), stop-word resilience (1), noise stripping (2),
  frontmatter false-positive guard (1).

## [0.17.2] — 2026-04-09 — Quality hotfix: scoring & search integrity

Fixes **five** real bugs found during a dedicated /forge E2E verification
sprint on a fresh workspace (separate from the dogfood audit that produced
v0.17.1). Each bug was reproduced on the v0.17.1 release binary before
fixing, and the fix verified A/B on an identical workspace.

The headline fix is **PROB-034 (CRITICAL)** — a silent trust-calculus
regression present since v0.17.0 that inflated R_eff scores across every
workspace using the default evidence template.

### Fixed

- **PROB-034 (CRITICAL) — Multi-line HTML comments shadowed real
  structured fields in `extract_field`.**
  `crates/forgeplan-core/src/scoring/evidence.rs::extract_field` skipped
  only lines *literally starting* with `<!--`, not lines *inside* a
  multi-line comment block. The evidence template ships with a help
  comment:
  ```markdown
  <!--
       verdict: supports | weakens | refutes
       congruence_level: 0 | 1 | 2 | 3 (CL3=same context, CL0=opposed)
  -->
  ```
  The placeholder line `congruence_level: 0 | 1 | 2 | 3 (CL3=...)` does
  not start with `<!--`, so the parser matched it, `parse::<u8>()` failed
  on the non-numeric string, `explicit_cl` became `None`, and the
  **real** `congruence_level: X` in the Structured Fields section below
  was never inspected. Every evidence artifact ever created via the
  default template silently reset to CL3 (no penalty), artificially
  inflating R_eff across every workspace since v0.17.0.
  - Fix: `extract_field` now implements a proper multi-line comment
    state machine — tracks an `in_multiline_comment` boolean, skipping
    all lines between `<!--` and `-->` when they span multiple lines.
  - Affects all fields parsed via `extract_field`: `verdict`,
    `congruence_level`, `evidence_type`, `source_tier` — all were
    silently defaulted. The fix is transitive.
  - A/B verification on `/tmp/fp-prob034-repro` with identical workspace:
    v0.17.1 binary → `r_eff=1.0000, CL=3`; v0.17.2 binary →
    `r_eff=0.1000, CL=0` (correct for explicit CL0 evidence).
  - Regression tests: `extract_field_ignores_multiline_html_comments`,
    `extract_field_multiline_comment_nested_fields_all_ignored`.

- **PROB-030 — BM25 prefix queries returned 0 results.**
  `crates/forgeplan-core/src/search/smart.rs` computed `keyword_score`
  (substring match) for diagnostics but passed only `bm25_norm` to
  `combined_score`. BM25 is token-based, so `auth` did not match the
  token `authentication`, and prefix queries silently returned nothing.
  - Fix: `let keyword_channel = bm25_norm.max(kw);` — BM25 still wins
    on exact-token matches (richer signal), but substring fallback kicks
    in when BM25 returns 0 for prefix queries.
  - Regression tests: `smart_search_prefix_query_falls_back_to_substring`,
    `smart_search_exact_token_still_wins_over_prefix`.

- **PROB-031 — CLI `score` command had its own divergent evidence
  parser.** The CLI `parse_evidence_from_record` in `score.rs`
  duplicated core's function but with a different default CL (CL0 vs
  CL3), creating a visible contradiction: display said
  `CL0 = 0.1` while the `r_eff_recursive` rollup computed `1.00` via
  core's parser. The local CLI parser also did NOT implement the
  PRD-035 Sprint 13.3 H2 security precedence
  (`min(tier_cl, explicit_cl)`), opening a trust-amplification attack
  surface on the display path.
  - Fix: deleted the local duplicate and `extract_field` helper;
    imported `forgeplan_core::scoring::evidence::parse_evidence_from_record`.
    Display and rollup now read identical values by construction.
  - Regression test:
    `score_uses_core_parser_with_cl3_default_when_no_structured_fields`.

- **PROB-032 — `forgeplan search` breakdown line lied about
  components.** Display showed `kw=0.0 sem=0.0 r=0.0 g=0.0` while total
  was 0.57. Caused by PROB-030: `kw` was computed but never flowed into
  `combined_score`.
  - Auto-fixed as side effect of PROB-030. Breakdown now shows real
    component values.

- **PROB-033 — `forgeplan new evidence` printed confusing session
  warning after `forgeplan route`.** The session state machine
  attempted a `Routing → Evidence` transition, which is disallowed.
  The file WAS created, but stderr showed
  `Session: Cannot go from 'routing' to 'evidence'` — blocking
  legitimate backfill, audit, brownfield, and evidence-import flows
  in perception if not in fact.
  - Fix: `forgeplan new evidence` is now phase-agnostic — it never
    drives the session state machine. Only decision artifacts
    (prd/rfc/adr/epic/spec) advance to Shaping phase. Methodology
    guardrail still enforces at `activate` time via PRD-043 stub
    detection + validation gates.
  - Regression test:
    `new_evidence_works_in_routing_phase_without_session_warning`.

### Tests

- 1137 tests pass (+6 from v0.17.1 baseline 1131).
- 6 new regression tests cover PROB-030 (2), PROB-031 (1), PROB-033 (1),
  PROB-034 (2).
- `cargo fmt --check` clean, `cargo clippy --workspace --all-targets --
  -D warnings` clean on both default and `semantic-search` feature.

### Impact

If you are upgrading from v0.17.0 or v0.17.1 and you have evidence
artifacts in your workspace, your R_eff scores were potentially
inflated by the CL3 default (PROB-034). Re-run `forgeplan score` on
critical PRDs after upgrade — any evidence that explicitly set
`congruence_level` in Structured Fields will now be honored, and weak
CL values may cause R_eff to drop. This is correct behavior; the
previous values were silently wrong.

## [0.17.1] — 2026-04-09 — Post-v0.17.0 dogfood hotfix

Fixes two bugs found during the v0.17.0 final dogfood audit when running
`forgeplan tree` and `forgeplan health` on the dogfood workspace itself.
PRD-043 detection (Sprint 13.1) correctly flagged the issues but two
upstream bugs prevented them from being auto-resolved.

### Fixed

- **PROB-028 — Phantom rows in `forgeplan tree`** (PRD-044).
  `reindex` Phase 2 (orphan cleanup) previously skipped rows whose
  `kind` field failed to parse via `continue`, letting corrupt/empty
  kind rows escape trim forever. Additionally, orphan relations whose
  source or target artifact had been deleted accumulated in the
  relations table and surfaced as `?` phantoms in tree rendering.
  - Fix 1: `Err(_) => continue` changed to treat unparseable kind as
    a definite orphan (no valid kind means no valid directory means
    no possible file). Rows with corrupt kind now get trimmed along
    with normal orphans.
  - Fix 2: new Phase 3 in `reindex` trims orphan relations where
    source or target no longer exists in artifacts.
  - Output now reports removal reason: `corrupt kind field` vs
    `no .md file found` vs `orphan relation (source|target|both missing)`.
  - `reindex` output gains a new counter: "K removed, N orphan relations"

- **PROB-029 — `forgeplan health` verdict contradicted its own warnings**
  (PRD-045). Sprint 13.1 added `active_stubs` and `possible_duplicates`
  detection (PRD-043) and wired them into the warning display, but the
  `generate_next_actions` summary function was never updated to read
  those signals. Result: workspace with 8 stubs + 5 duplicate pairs
  printed "Project looks healthy" at the bottom.
  - Fix: `generate_next_actions` now takes `possible_duplicates` and
    `active_stubs` as parameters; compute order reshuffled so signals
    are available before the summary runs.
  - Next actions for stubs suggest `forgeplan supersede ID --by NEW`
    or `forgeplan deprecate ID --reason "abandoned"` with the concrete
    offending ID.
  - Next actions for duplicates suggest
    `forgeplan deprecate B --reason "duplicate of A"` with the concrete
    pair IDs.
  - "Project looks healthy" message only appears when genuinely no
    warnings of any category exist.

### Methodology (NOTE-044 checklist addition)

- Phase 1 Implementation gains new rule: "Every new CLI flag / command
  / config option ships with ALL of these docs (no feature lands
  without): clap `--help` text, CHANGELOG entry, CLAUDE.md workflow
  section if user-facing, `docs/methodology/` subsection if
  command-level." Red flag: a PR adding a flag/command without
  touching clap help + CHANGELOG is incomplete — block merge.

### Stats

- 1131 tests pass (+3 from v0.17.0 — PRD-045 verdict aggregator tests)
- 0 warnings on both default and `--features semantic-search` builds
- Clippy strict (`-D warnings`) clean on Rust 1.94
- Dogfood verification: `forgeplan tree` on dogfood workspace no
  longer shows `?` phantoms; `forgeplan health` reports 3 concrete
  next actions instead of "looks healthy"

### Refs

- PROB-028 (phantom rows reindex bug)
- PROB-029 (health verdict logic bug)
- PRD-044 (reindex trim orphans — closes PROB-028)
- PRD-045 (health verdict aggregator — closes PROB-029)
- NOTE-044 (sprint checklist framework, docs completeness rule added)
- NOTE-046 (dogfood cleanup task — duplicate EVID pairs, deferred)
- NOTE-047 (dogfood cleanup task — false-active stubs, deferred)

## [0.17.0] — 2026-04-08 — EPIC-003: Search, Discovery, Intelligence

First release of EPIC-003. Adds keyword + semantic search, brownfield
discovery, scoring/routing intelligence, FPF rule surface, methodology
integrity gates, and reusable sprint checklist framework.

### Highlights

- **1109 tests passing** (+280 from v0.16.0), zero failures, zero warnings on
  both default and `--features semantic-search` builds
- **7 PRDs shipped** across 8 sprints (13.0 → 13.7 + post-closeout hotfix)
- **FPF Knowledge Base gains semantic vector search** via BGE-M3 embeddings
- **Methodology integrity gates** catch stub artifacts, duplicates, orphans
- **Sprint checklist framework** (NOTE-044) to prevent regression in future
  releases

### Added

**Smart Search v2** — PRD-039, Sprint 13.2
- BM25 ranking replaces substring scoring in `forgeplan search`
- Composable filter DSL (`--status`, `--depth`, `--since`, `--with-evidence`)
- 1-hop graph neighbor expansion (opt-out via `--no-expand`)
- Extended MCP `search` tool parameters

**Brownfield Discovery** — PRD-035, Sprints 13.3 + 13.4
- Tags system in frontmatter + LanceDB schema (v3→v4 migration)
- `forgeplan tag` / `untag` commands + `list --tag key=value` filter
- SourceTier → Congruence Level mapping (T1→CL3, T2→CL2, T3→CL1)
- `forgeplan discover` CLI command (session state machine)
- MCP tools: `forgeplan_discover_start`, `_scan`, `_next`, `_status`

**Scoring & Routing Intelligence** — PRD-040, Sprint 13.5
- Routing Skills Memory with exponential decay (90-day half-life)
- R_eff confidence intervals heuristic (widens with sparse/stale evidence)
- `forgeplan score` displays `[low — high]` interval alongside point estimate

**FPF Rules Surface** — PRD-041, Sprint 13.6
- `forgeplan fpf rules` — action-grouped tree (EXPLORE/INVESTIGATE/EXPLOIT)
  with `--flat` and `--json` modes
- `forgeplan fpf check <id>` — per-artifact rule match introspection
  with `--verbose` (unmatched list) and `--json` (canonical shape)
- MCP tools: `forgeplan_fpf_rules` (with `action`/`name`/`summary`/`source`
  filters) and `forgeplan_fpf_check`

**FPF KB Vector Search** — PRD-042, Sprint 13.7 (supersedes PRD-018)
- `embedding` column (`FixedSizeList<Float32, 1024>`) added to `fpf_spec`
  table, backward-compatible migration via `NewColumnTransform::AllNulls`
- `LanceStore::search_fpf_by_vector(query_vec, limit)` using LanceDB native
  `vector_search` with `DistanceType::Cosine`
- `forgeplan fpf search <query> --semantic` CLI flag
- MCP `forgeplan_fpf_search` gains `semantic: Option<bool>` param
- **Two-layer graceful fallback** — compile-time (feature off) + runtime
  (Embedder init fail / encode fail / vector search fail) → warning +
  keyword fallback
- NaN/Inf rejection at `insert_fpf_chunks` boundary
- Runtime `Embedder::dim() == EMBEDDING_DIM` assertion

**Methodology Integrity** — PRD-043, Sprint 13.1
- Duplicate guard (`forgeplan new` detects existing similar artifacts)
- Stub detection (blocks `activate` on unfilled templates)
- Health detection (`forgeplan health --ci` exits non-zero on blind spots)
- MCP warning envelope for methodology violations
- State machine: `Phase` enum with `validate_transition` enforcing
  Idle → Routing → Shaping → Coding → Evidence → PR for Standard+ depth

**Sprint Checklist Framework** — NOTE-044 (post-closeout deliverable)
- Reusable quality gate for every future sprint, 7 phases with red flags
- Encodes lessons from Sprint 13.7 retrospective
- Explicit "what not to skip" checklist for planning / implementation /
  audit / fixer / re-audit / manual UX / closeout / meta phases

### Changed

- **FPF KB schema**: backward-compatible migration adds `embedding` column
  (nullable). Existing workspaces work unchanged; re-ingest to populate
  embeddings.
- **MCP tool registry expanded** from ~37 to ~47 tools
- **CI linter**: `forgeplan health --ci` + `validate --ci` land (Sprint 11.3)
- **FpfStorage trait extended** — `insert_fpf_chunks` now accepts optional
  embeddings; `search_fpf_by_vector` added to trait (no default impl,
  forcing explicit backend choice per Sprint 13.7 hotfix re-audit)
- **CLI `fpf search` input validation** — empty / oversized (>8192 chars)
  queries rejected before store access
- **MCP param length bounds** on `forgeplan_fpf_search` and
  `forgeplan_fpf_rules` (id ≤128, name ≤128, action ≤64, source ≤16)
- **ANSI strip** on user-supplied query echoed in error messages
  (`No FPF sections match '{}'` sanitized against control chars)

### Deprecated / Superseded

- **PRD-018 "FPF Knowledge Base — semantic search"** — superseded by PRD-042.
  PRD-018 was a false-active stub with R_eff=1.0 but no real implementation,
  flagged by Sprint 13.1 methodology integrity work. PRD-042 closes the gap
  with actual BGE-M3 integration + supersedes PRD-018 to terminal state.

### Fixed

- **Sprint 13.1.5 hardening**: LazyLock<Regex> for `check_stub`, typed
  `StubReport` return, `forgeplan import` gate for active stubs (security
  bypass closed), configurable `IntegrityConfig` MCP limits
- **Sprint 13.1.7 integrity config wiring**: `IntegrityConfig::validate()`
  now called by CLI command path; `forgeplan health` no longer crashes on
  minimal configs via `#[serde(default)]` on top-level `Config` fields
- **Sprint 13.6 FPF Rules canonical JSON**: CLI and MCP now emit identical
  `{artifact_id, kind, status, matched, unmatched, winning, summary}` shape
  via typed `RuleCheckResult`, replacing hand-rolled `serde_json::json!`
- **Sprint 13.7 post-closeout hotfix** (PR #156):
  - `FpfStorage::search_fpf_by_vector` added to trait (closes asymmetry)
  - MCP handler integration harness at `crates/forgeplan-mcp/tests/`
  - Real BGE-M3 end-to-end test (`#[ignore]`, feature-gated)
  - Real v3 workspace migration test
  - Runtime dim assert + `fpf_spec_schema` rustdoc tying 1024 → BGE-M3
  - `InMemoryStore::search_fpf_by_vector` returns `Err` (not silent empty)
  - Wave 2 completer work re-audited (was originally skipped)

### Stats

- 1109 tests passing (+280 from v0.16.0)
- Core crate: 897 tests; CLI: 99 + 40 integration; MCP: 15 unit + 7 handler
- 42 MB release binary (strip + lto + opt-level=z)
- ~56 CLI commands, ~47 MCP tools
- 7 new PRDs activated, 1 superseded (PRD-018 → PRD-042)
- Sprint retrospective: 19 debts found, 11 fixed in hotfix, 8 backlog
  (NOTE-045), 6 process lessons (NOTE-044)

### Methodology lessons captured

- **Dependent sprint branch base verification** — new CLAUDE.md section
  covering the Sprint 13.1.5 rebase hell that taught us to verify parent
  branches contain expected commits before spawning teammates
- **Sprint Checklist Framework (NOTE-044)** — reusable 7-phase gate to
  prevent planning gaps (was: "user had to ask 'what did we miss'")
- **Sprint 13.7 Deferred Debts (NOTE-045)** — backlog tracking for the
  8 non-blocking items that rolled forward from the retrospective

### Related PRs
PRs #141 → #156. See `git log main..release/v0.17.0` for full list.

[0.39.1]: https://github.com/ForgePlan/forgeplan/releases/tag/v0.39.1
[0.17.0]: https://github.com/ForgePlan/forgeplan/releases/tag/v0.17.0
