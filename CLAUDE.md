# CLAUDE.md

Instructions for Claude Code when working in this repository.
**Documentation language**: Russian. **Code**: Rust with English identifiers.

---

## 🔴 RED LINES (never do)

1. **DO NOT `rm -rf .forgeplan`** — first `forgeplan export --output backup.json` + `cp -r .forgeplan .forgeplan-backup-$(date +%Y%m%d)`.
2. **DO NOT `git push`** until the user has explicitly approved the PR after review.
3. **DO NOT commit directly to `main` or `dev`** — always `feature branch → PR → merge`.
4. **DO NOT push to a branch after a PR is merged** — squash loses late commits.
5. **DO NOT create a PR before `Code → Audit → Fix → Test → Fmt → Lint → Verify`**. **Verify** означает: unit tests + **РЕАЛЬНЫЙ E2E каждой затронутой surface** (не один tool из 45 — все затронутые). Dogfood with actual user tooling (brew binary, real client). Silent failures (PROB-035, PROB-039) все от того что протестировали только happy path.
6. **DO NOT leave PRD stubs** — `forgeplan new prd` → immediately fill in the MUST sections.
7. **DO NOT activate an artifact without code and evidence** — R_eff must be > 0. Это **дисциплина, а не проверка**: гейт активации не читает score вообще (`collect_activation_gates` — длина тела, наличие связи с эвиденцией, детектор заглушек), поэтому артефакт с R_eff 0.00 активируется молча. Инструмент проверяет, что доказательство *существует*, а не что оно чего-то стоит. **EvidencePack body MUST contain** `verdict:`, `congruence_level:`, `evidence_type:`. Провал здесь идёт в сторону **завышения**, а не занижения: при полном отсутствии полей парсер молча берёт `supports` / CL3 / `measurement` → **R_eff = 1.00** (проверено на чистом workspace). CL0 со штрафом 0.9 — это fail-closed ветка для поля, которое присутствует, но не парсится, и для незакрытого блока `<!--` (PROB-034). Пустой пак не выглядит сломанным — он выглядит идеальным. Recursive score имеет дополнительные modifiers (см. Key formulas).
8. **DO NOT call `LanceStore::create_artifact / update_* / delete_* / add_relation / delete_relation` directly from `commands/*.rs` или `server.rs`** — нарушает ADR-003 (markdown — source of truth). Используй `forgeplan_core::projection::sync_file_to_store` + `render_projection` flow (см. canonical `crates/forgeplan-cli/src/commands/deprecate.rs`). Regression guard: `tests/adr_003_invariant.rs` блокирует рост counts. Migration tracker: PROB-048 + PRD-073.
9. **DO NOT skip the post-release sync step** — после каждого `release/v* → main` PR merge обязательно открывай sync-PR `chore/sync-main-to-dev-after-vX.Y.Z` (branch protection blocks direct push to dev). Без этого dev forever lags `Cargo.toml` version, и следующий release создаст merge conflicts. См. PR #223 как канонический пример flow.
10. **DO NOT ignore Dependabot alerts at release time** — перед каждым `release/v* → main` PR проверь `gh api repos/.../dependabot/alerts` и в release notes пометь: addressed / scheduled / accepted-with-justification. Накопление alerts — отдельный architectural debt (PROB-XXX TBD при первом triage).
11. **STRICT: Forgeplan artifacts мутировать ТОЛЬКО через MCP/CLI** —
  файлы в `.forgeplan/{prds,adrs,specs,rfcs,evidence,notes}/*.md` нельзя
  редактировать через `Edit`/`Write`/`sed` напрямую. Все изменения тела/статуса
  идут через `mcp__forgeplan__forgeplan_update`, `forgeplan_new`,
  `forgeplan_link`, `forgeplan_activate`, `forgeplan_deprecate` (или
  эквивалентный CLI `forgeplan update|new|link|activate|...`). Прямой Edit
  может оставить legacy index и advisory phase state несогласованными с файлом.
  Constellation читает captured Markdown, но это не отменяет запрет прямой
  мутации и не выполняет lifecycle-проверки. Если случайно отредактирован — recover через
  `forgeplan_update id=<ID> body=<full new body>` (читаешь файл, формируешь
  полное новое body без YAML frontmatter, пушишь через MCP). Last-resort
  fallback зависит от раскладки: `forgeplan index` для Constellation;
  `forgeplan reindex` для legacy. **Не** `scan-import`: он импортирует новые
  внешние документы, а не восстанавливает существующий индекс (см. #420).
  Direct Edit OK ТОЛЬКО для не-forgeplan markdown (READMEs, CLAUDE.md,
  KNOWN-ISSUES, src code, .changeset/*.md).

Everything else in this file is guidelines, not red lines.

---

## 🤖 Hint protocol (PRD-071 — agent reading)

Каждый CLI/MCP вывод эмитит **один** контрактный маркер для следующего шага:
- **`Next: <full command>`** — основное действие (run as-is, real IDs, no placeholders)
- **`Or: <command>`** — альтернатива к Next (если primary blocks)
- **`Wait: <condition>`** — async/TTL — retry после condition
- **`Done.`** — workflow complete (terminal)
- **`Fix: <command>`** — error remediation (paired with `Error:`)

JSON: `{"_next_action": "<command>" | null, ...}`. Полный контракт + bad/good примеры:
[`docs/methodology/agent-protocol.md`](docs/methodology/agent-protocol.md).

Это требование протокола, не утверждение о полном текущем покрытии: например,
`score --all` JSON в выбранном срезе не содержит `_next_action`.
Исторический аудит PRD-071 не доказывает соответствие всех нынешних ответов.

---

## 🎯 Terminology precision (reasoning rule)

**Не использовать специализированные термины** (hexagonal, monadic, idempotent,
bounded context, SOLID, и т.д.) если не можешь точно обосновать как техническое
значение термина маппится на текущий контекст. Buzzword-matching звучит умно, но
вводит в заблуждение.

**Правильный порядок**: сначала назвать суть паттерна своими словами, потом
(если уверен) упомянуть official term как cross-reference — не наоборот.

**Пример неправильно**: «это hexagonal principle применённый к памяти» (hexagonal
про изоляцию domain от I/O — не про гранулярность storage).
**Правильно**: «разбиение на фокусированные записи с чёткими границами — это
bounded contexts из DDD, или просто separation of concerns».

---

## What is this project

**Forgeplan** — Rust CLI + MCP server (+ planned Tauri desktop) for running
a project from idea to implementation through structured artifacts: PRD, RFC, ADR,
Epic, Spec + Evidence, Problem, Note. Quality scoring via R_eff (weakest-link),
semantic search via BGE-M3, typed links, lifecycle with validation gates.

**Formula**: `Quint-code (R_eff, evidence) + BMAD (13-step PRD) + OpenSpec (DAG, delta-specs) + FPF (ADI, trust calculus) + git-adr (clap CLI) + LanceDB + Tauri`.

Маппинг "что откуда портировано" (reference repos в `sources/` → наши crates):
[`docs/operations/SOURCE-PORTING.ru.md`](docs/operations/SOURCE-PORTING.ru.md).

**CLI**: `forgeplan` (alias: `fpl`).

**Полный индекс документации**: [`docs/README.md`](docs/README.md) — map всех
гайдов (methodology, operations, schemas) и артефактов в `.forgeplan/`.

## Current status

Версия исходников — `0.39.7`. Записи релизов ниже — датированная история,
а не свежий прогон текущего дерева.
В captured interface этого среза: 120 CLI command paths без root help,
76 full MCP tools и отдельные 9 constellation-read tools.
Регистрация не доказывает поддержку каждого handler: совместимость нужно
проверять реальными сценариями на обоих форматах хранения.

- **v0.39.7** (2026-12-30) — memory-ID allocation supports historical slugless
  `mem-*` IDs; CLI `claim` and `release` share the `cli-<version>` default
  without changing MCP defaults. Validation handles Markdown code/comment
  regions, the pre-PR evidence hook checks selected ranges and intentional
  references, and health/anomalies exclude EvidencePacks from inapplicable
  phase-mismatch reports without hiding unreadable sidecars. Link validation,
  environment handling, docs, and tokenizer metadata reuse are also updated.
  Dependabot alerts #142–#151 (website) and #3 (Rust) remain scheduled for
  separate dependency updates; no remediation is claimed here. Details:
  [CHANGELOG.md](CHANGELOG.md).

- **v0.39.6** (2026-12-28) — the legacy writer rejects an invalid existing
  configuration before preparing identity or history storage; missing-config
  recovery remains possible. `doctor` uses a safe reason for Constellation
  checks; `ci-assign-id` provides a manual, read-only preview for the selected
  checkout and does not write assignments. Automatic writing is not included.
  Dependabot #142–#151 (including two high `domutils` alerts) and #3 (`lru`,
  low) remain open and scheduled for separate, validated updates. Details:
  [CHANGELOG.md](CHANGELOG.md).

- **v0.39.5** (2026-12-27) — обновление индекса после смены Git checkout
  при изменении HEAD; пропускаются checkout отдельного файла и неизменившийся
  HEAD, post-merge поведение сохранено. Устаревший сгенерированный hook можно
  обновить через `forgeplan setup --skip-model --skip-alias`; пользовательские
  hooks и symlinks сохраняются. Убраны лишние подсказки для уже активных и
  опровергающих Evidence; `coverage --backfill` отклоняет JSON-флаги отчёта
  без изменения артефактов. Документация уточняет подтверждение shell-команд
  и ссылку на SPEC-002; состояние артефакта и сохранённые связи не менялись.
  Dependabot #142–#151 (включая два high alert `domutils`) и #3 (`lru`, low)
  остаются открытыми и запланированы к отдельным проверенным обновлениям.
  Подробности — в [CHANGELOG.md](CHANGELOG.md).

- **v0.39.4** (2026-12-27) — `dispatch` исключает из параллельных групп
  работу с неразрешёнными prerequisites, включая циклы и self-dependencies;
  `order` выводит prerequisites до dependents, а `blocked` сохраняет
  unresolved prerequisites, исключённые из ordering. Constellation MCP
  partial reads показывают доступные результаты с явной ошибкой источника,
  если обязательный источник неполон, но не изменился. Dependabot #147 и
  #146 (`domutils`), #145 (`semver`), #142–#144 (`css-what`) и #3 (`lru`)
  остаются открытыми и запланированы к отдельным обновлениям. Подробности —
  в [CHANGELOG.md](CHANGELOG.md).

- **v0.39.3** (2026-12-21) — CLI и MCP возвращают актуальный Markdown,
  пока индекс обрабатывает семантические секции. Обновление тела через MCP
  больше не меняет статус артефакта. В Linux CI интеграции прошли 5 673
  теста, ещё 14 пропущены. Подробности — в [CHANGELOG.md](CHANGELOG.md).

- **v0.39.1** (2026-12-08) — исправления чтения CLI/MCP, семантического
  поиска и запуска Windows; обновлены зависимости Rust и сайта. Локальную
  приёмку можно продолжить без повтора подтверждённых групп. В Linux CI
  интеграции прошли 5 590 тестов в 161 бинарнике, 14 пропущены.
  Подробности и ограничения — в [CHANGELOG.md](CHANGELOG.md).

- **v0.39.0** (2026-11-20) — **Constellation доведён до S1 и индекс теперь
  поддерживает себя сам**. Constellation S1: artifact identity, F11 adapter,
  S14 fault proofs, RU corpus. RFC-021: read-команды сами reconcile'ят
  `.forgeplan/` markdown перед read-lock (`reconciled: N file(s)` на stderr
  только при реальных изменениях), embedding-очередь в `pending_jobs`
  переживает SIGKILL, `embed` и `index --embed-profile` сами качают модель
  на холодном кэше (запросные пути по-прежнему никогда не качают), `--json`
  ошибки отдают `{ok:false,error}`-envelope. Reporting-поверхность получила
  `--json` во всех read-only командах — те же payloads, что у MCP-twins
  (#571). R_eff-семантика разведена явно: `score` — effective-значение,
  `score_raw` + `type_modifier` позволяют восстановить арифметику.

- **v0.38.0** (2026-10-12) — **используем уже оплаченную AI-подписку, не
  превращая ForgePlan в лазейку для произвольных команд**. `codex-cli`,
  `devin-cli`, `gemini-cli` и `cursor-agent` запускают штатные локальные CLI
  через закрытые профили: фиксированные аргументы, приватный временный каталог,
  ограниченные stdout/stderr и время выполнения, отфильтрованное окружение,
  проверенное имя модели и общий с `claude-code` запрет рекурсии. Для OpenAI
  рекомендован `codex-cli`: ephemeral + read-only, реальный ADI подтверждён без
  API-ключа (PRD-087, SPEC-007, RFC-014, ADR-027, EVID-172). Заодно восстановлена
  совместимость с массивом событий `claude --print` 2.x (#493). Security:
  `rustls` 0.23.45 закрывает RUSTSEC-2026-0285, `xxhash-rust` 0.8.16 закрывает
  LOW advisory; остаток разобран в dependabot-triage за 2026-10-12.
- **v0.37.0** (2026-09-08) — **trust the number, the write, and the gate that checks it**.
  An EvidencePack with no `verdict` and no `congruence_level` scored a flat **1.00** —
  the opposite of what every document describing this system says. `forgeplan deprecate`
  printed a reason and put it nowhere a fresh clone could ever see: the `## Deprecation`
  section only reached LanceDB (`.forgeplan/lance/` is gitignored), and the next lifecycle
  command synced the section-less file back over the index — the file/index disagreement
  was temporary, the data loss was not. The embedding correctness oracle
  (`embedding_reference.rs`) had never run in CI since it was written: the file is
  entirely behind `semantic-search`, `check`/`clippy` compile it, `cargo nextest run
  --workspace` does not, so its three assertions against the live engine never even
  entered that build. **None of this looked broken** — each one reported success in the
  right format, right up until someone read the file it claimed to have written to.
  **Breaking**: R_eff for any artifact whose weakest evidence pack lacks `verdict`/
  `congruence_level` drops from 1.0 to 0.1 — **run `forgeplan score --all` after
  upgrading**. Also: a new CI job runs the embedding oracle with a cached model, plus
  `--test-threads=1` for it — on the first cold run, two tests that both need the model
  ran concurrently and raced for the same download. Open: PROB-104 (a leaf pack with an
  evidence neighbour reports the neighbour's score).
- **v0.36.0** (2026-09-04) — **вещи, которые отчитывались об успехе, ничего не проверяя**.
  Каждый дефект релиза вёл себя корректно — поиск возвращал правдоподобное, подсказки
  были исполнимы, сборка была зелёной, — и именно это их скрывало.
  **Поиск отдавал вектор удалённого текста** (PROB-093): заметка, переписанная с
  подлодок на выпечку, находилась по **удалённому** содержимому на 0.80 против 0.62 по
  актуальному. Причина — `compute_body_hash` была определена и **не вызывалась ниоткуда**,
  вся машинерия обнаружения изменений лежала мёртвой. Теперь `update_body` снимает
  устаревший вектор, `embed` инкрементальный, `search` сообщает, скольких артефактов не
  видел. **`git pull` оставлял индекс от состояния «до»** (PROB-097): проверено тремя
  клонами — после чужой правки поиск отдавал **удалённое** содержимое на 0.81. Лечит
  `git-sync`, который **не был задокументирован нигде**; теперь `forgeplan setup` ставит
  хуки `post-merge`/`post-checkout` (1.4 с на 411 артефактов, `embed` намеренно не
  запускают). **Подсказка учила отбирать чужой захват** (PROB-095): `Fix:` предлагал
  `--force`; сам замок был исправен — рабочий замок с инструкцией по его выламыванию.
  **Скилл `/forge` описывал память как key-value** (PROB-094), 2 из 3 команд падали, а
  файл раздаётся всем через `setup-skill`. **`reason` не отрабатывал** (PROB-096):
  замер 18 с пол / 237 с промпт / 303 с полный прогон против жёстких 120 с; бюджеты
  вынесены в `config.yaml`. **`link` печатал `Next: forgeplan score-all`** (#348) —
  команды не существует, и выжил дефект потому, что **тест утверждал сломанную
  подсказку**: чинивший получал красный тест и откатывался.
  Два гейта в CI: стенд на 82 команды и детектор дрейфа (документация **и** эмитируемые
  подсказки). Детектор при первом прогоне дал 18 находок — после проверки самого
  детектора настоящей осталась **одна**; 17 были дефектами инструмента.
  **Breaking-ish**: `forgeplan setup` теперь пишет git-хуки в репозиторий, `embed`
  сменил формат вывода. Новое: `--skip-hooks`, `llm.timeout_seconds`,
  `llm.reason_timeout_seconds`. Открыто: PROB-098 (свежий клон отдаёт ошибку LanceDB),
  PRD-085 (командная готовность), PROB-091 (Mean-пулинг).
- **v0.35.0** (2026-09-03) — **semantic search actually ships**. Движок эмбеддингов
  переехал на `tract` (чистый Rust), и `semantic-search` впервые попал во все пять
  релизных бинарей (PRD-084 / RFC-013 / ADR-023, supersedes ADR-022). До этого
  вектор-поиска не было **ни в одном** опубликованном бинаре: ONNX Runtime линковался
  из чужого prebuilt, который обязан совпасть со средой сборки, и совпадал на 1 таргете
  из 5 (EVID-158); cargo-dist не публикует ничего, если падает хоть один. Rust-зависимость
  компилируется везде, где компилируется наш бинарь — класс отказов снят по построению,
  подтверждено 5/5 (EVID-163). Векторы идентичны старому движку (max 7.0e-07 на шести
  эталонных случаях), индексы валидны, миграции нет. Бинарь **56.5 MB** против 67.2.
  **Breaking**: `embedding.model` принимает только `bge-m3` — пулинг зависит от модели,
  а прогон mean-модели через CLS-пулинг не падает, он тихо считает не то (PROB-091).
  Цена: индексация 2.83x медленнее, холодный старт хуже (~2.0–2.7s, до 8.3s).
  Плюс `forgeplan setup` (модель + `fpl` alias), PROB-092 (`fpf ingest` не находил корпус
  ни у кого), три «неавтоматических» шага установки подняты в начало доков.
  Security: RUSTSEC-2026-0258 h2 — `security` был красным на `dev` три мержа подряд,
  RustSec **опять** не в фиде Dependabot (второй раз после v0.34.0). Два не работавших
  гейта закрыты: CI не компилировал `semantic-search` вовсе, и сайт не собирался с v0.34.0.
  Dependabot: lru LOW carried; 31 alert, все кроме одного — npm сайта, scheduled.
- **v0.34.0** (2026-08-17) — **artifact integrity**. R_eff scores an artifact's
  **current** evidence only (ADR-020, breaking: terminal `superseded`/`deprecated`
  packs leave the weakest-link min; active `refutes` still zeroes; draft still
  counts) + **git-delta provenance** for code-claiming Evidence (PRD-082/#360:
  `base_sha`/`result_sha`/`changed_paths` re-derived against the real delta;
  config `integrity.evidence_provenance_gate` = block|warn|off, default warn) +
  identity/collision class closed (`update --status superseded|deprecated|active`
  now rejected — it was a one-call score-laundering vector; `reindex` reports
  duplicate ids; new `unbacked_displacement` detector; anomalies 140 → 34).
  Security: RUSTSEC-2026-0204 crossbeam-epoch (cargo-deny had been red on `dev`
  for 11 days — RustSec is not mirrored into Dependabot), quinn-proto HIGH,
  serde_with. Dependabot: lru LOW carried; 39 npm alerts scheduled (website-only).
  Migration: run `forgeplan score --all`; expect a small number of artifacts whose
  only evidence was retired to drop to 0 (1 of 89 here) — that is real debt the
  old formula masked.
- **Исторические счётчики до Constellation**: 82 CLI commands (+`setup`; прежние «82» считали авто-`help` от clap), 73 MCP tools, 3349 tests + 9 doc-tests (CI `nextest`; 5 doc-tests pass, 4 ignored), 0 warnings on both feature configs. Не результат проверки текущего дерева. <!-- mcp-count-drift: ignore (pre-Constellation snapshot, сохранён как исторический) -->
- **EPIC-001/002/003 ✅**, **Epic #287 ✅** (brownfield). Phase 5 (Desktop Tauri) — backlog
- FPF KB semantic search via BGE-M3 on `tract` (pure-Rust inference — RFC-013; feature-gated, graceful fallback)

Details: `TODO.md` (priorities), `CHANGELOG.md` (history), `docs/ROADMAP.md` (gap analysis).

---

## Session Start — context priming

Three sources loaded in parallel. `MEMORY.md` is auto-loaded every turn — no command needed.
Call `memory_recall` only for records beyond the index.

| Source | Command | What it gives |
|---|---|---|
| Memory (long-term) | `memory_recall("Forgeplan")` | Prev sessions, lessons (only beyond auto-index) |
| Workspace (current) | `forgeplan health` | Blind spots, orphans, stale artifacts |
| Tasks (ongoing) | `mcp__orch__query_entities(status: "in_progress")` | Who does what now |

**Rules:**
- If a source is unavailable — continue without it, note it in the response.
- **Do NOT read at start**: `TODO.md`, `CHANGELOG.md`, `docs/ROADMAP.md` — only when directly relevant.
- **Re-warm mid-session** when switching area: `forgeplan list <kind>` or read the specific artifact.
- **"Enough context"** = can name current sprint, active PRD/RFC, any blind spots.
- If health shows blind spots (active without evidence) or orphans — **fix them before new work**.

---

## Full cycle (single source, not duplicated)

```
1. Route:    forgeplan route "task"          → determine depth
2. Shape:    forgeplan new prd "Title"       → immediately fill MUST sections
3. Validate: forgeplan validate PRD-XXX      → PASS (0 MUST errors)
4. ADI:      forgeplan reason PRD-XXX        → 3+ hypotheses (Deep/Critical: REQUIRED)
5. Branch:   git checkout dev && git pull && git checkout -b feat/xxx
6. Code:     implementation + test for every pub fn
7. Test:     cargo test                      → 0 failures
8. Fmt:      cargo fmt && cargo fmt --check  → 0 diffs
9. Lint:     cargo check                     → 0 warnings
10. Audit:   /audit (at least 2 agents)      → Fix all HIGH/CRITICAL
11. Evidence: forgeplan new evidence + link  → score > 0
12. Activate: forgeplan activate PRD-XXX
13. PR:      git push && gh pr create --base dev
14. Merge:   gh pr merge (merge commit — feat → dev; release → main)
15. Sync:    Orchestra task → Done + memory_retain
16. Progress: update FR checkboxes in PRD/RFC + TODO.md
```

**Tactical depth** (trivial, reversible, 1 file): Route → Branch → Code → Test → Fmt → Lint → Commit. No artifact, ADI, evidence, PR.

**Work is not done** until: PRD filled + validate PASS + ADI (Standard+) + evidence + R_eff > 0 + activated.

---

## Task List Discipline

**Список задач — единственная долговечная запись работы в полёте.** Чат прокручивается,
агенты уходят в простой, контекст сжимается. Всё, что существует только в прозе —
теряется.

Единица работы становится задачей **до** того, как кто-то трогает код, а не после.
Каждая задача несёт владельца — имя агента или главную сессию. Задача `in_progress`
без владельца означает работу, которую никто не делает.

### Соотношение с forgeplan

Этот репозиторий — сам forgeplan, поэтому `.forgeplan/` здесь и dogfood, и рабочий
граф (`forgeplan` + `hindsight` + `orch` в `.mcp.json`). Разделение слоёв — каждый
факт живёт ровно в одном месте:

| Слой | Где | Что в нём |
| --- | --- | --- |
| Работа в полёте | task list | что делается прямо сейчас, кем, в каком статусе |
| Решения | `.forgeplan/adrs/` | ADR — **единственное** место; `docs/` держит гайды и схемы, не решения |
| Найденные дефекты | `.forgeplan/problems/` | находка + репродьюсер + `file:line`, переживающая сессию |
| Доказательства | `.forgeplan/evidence/` | вердикт прогона со `## Structured Fields`, а не пересказ отчёта агента |
| Дорожная карта | `TODO.md` (приоритеты), `docs/ROADMAP.md` (gap analysis) | долгосрочный бэклог |

Задача **ссылается на артефакт по ID** (`PROB-079`), а не копирует его тело.
Артефакт переживает сессию; задача — нет. Поэтому находка, которая должна дожить
до следующей недели, обязана стать артефактом, **даже если задача по ней закрыта**.

`/smith` читает состояние через `forgeplan_health` / `forgeplan_claims` — пустой
граф означает, что он маршрутизирует вслепую. Если работа велась, а артефактов не
появилось, это дефект процесса, а не экономия.

🔴 Артефакты мутируются **только** через MCP/CLI (RED LINE #11). Задача может
описывать что угодно; породить `.forgeplan/*.md` она обязана через
`forgeplan_new` / `forgeplan_update` / `forgeplan_link`.

### Статусы честные

- `in_progress` ставится **при старте**, не при планировании.
- Заблокированная задача **остаётся** `in_progress` и получает пометку о блокере
  (что именно ждём). Она не откатывается тихо в `pending` — тихий откат выглядит
  как «никто этим не занимался», а не как «застряли на X».
- `completed` означает, что **верификацию перезапустил ты сам**, а не что агент
  отрапортовал об успехе. Перезапуск гейта (`cargo test`, `cargo clippy`,
  `forgeplan validate`) дёшев; ложный зелёный — нет.

### Ничего не теряется

- **Находки по ходу становятся задачами**, а не строчками в отчёте. «Я заметил X,
  пока делал Y» и больше нигде — это ровно то, как X теряется.
- **Отложенная работа получает явный триггер** — в том же виде, в каком это делают
  ADR: *что должно стать правдой, чтобы её взяли*. «Потом» — не триггер. «Когда
  измерим cold-start» — триггер.
- **Описание задачи хранит, что решили и почему**, включая исправления. Если
  заявленная острота находки оказалась завышенной — исправленная версия живёт
  в задаче, чтобы следующий читатель не вывел заново неверный вывод.

### Переоткрывать без колебаний

Агент, помечающий собственную задачу готовой, выносит **утверждение**, а не вердикт
(то же разделение, что generator ≠ verifier в `/audit`). Нет доказательства —
тест не компилировался, гейт не запускался, отчёт не пришёл — верни в `in_progress`
и **назови, какого именно доказательства не хватает**.

### Параллельные агенты

- **Строгое владение файлами, объявленное в задании** — перечисли OWNED и FORBIDDEN
  пути (см. «Worker brief required fields» ниже). При реальной необходимости пересечь
  границу агент **останавливается и спрашивает**, а не правит и упоминает потом.
- **В общих файлах — только точечные правки по совпадению строки, никогда перезапись
  файла целиком.** Точечные правки в непересекающихся местах сосуществуют; целофайловая
  запись молча съедает чужое изменение.
- **Агенты уходят в простой, не отправив отчёт** — проверяй состояние дерева сам
  (`git status`, `git log`, чтение файла). Быстрее и надёжнее повторного запроса.
- **Мутационный тест оставляет в рабочей копии настоящую уязвимость** — держи окно
  коротким, не уходи в простой с ней, проверяй откат самостоятельно.

### Чего не делать

- Не заводить задачу на однострочную правку — Tactical depth не требует трекинга.
- Не держать задачу открытой «на всякий случай».
- Не дублировать в задаче то, что уже записано в ADR/RFC/PRD — задача **ссылается**
  на решение, а не переписывает его.

---

## Routing — one question determines depth

| Complexity | Depth | Artifacts | ADI |
|---|---|---|:---:|
| Trivial, reversible within a day | Tactical | nothing or Note | — |
| Feature 1–3 days, has a choice | Standard | PRD → RFC | recommended |
| Irreversible, 1–2 weeks | Deep | PRD → Spec → RFC → ADR | **required** |
| Cross-team, strategy | Critical | Epic → PRD[] → Spec[] → RFC[] → ADR[] | **required + review** |

**5 artifacts = 5 questions:**

| Question | Artifact | NOT needed if |
|---|---|---|
| WHAT and why? | PRD / Brief | bug-fix, refactor |
| HOW EXACTLY does it work? | Spec | no API / data model changes |
| HOW DO WE BUILD IT? | RFC | architecture is obvious, <1 day |
| WHY exactly this? | ADR | decision is trivial and reversible |
| GROUPING? | Epic | task = single PRD |

Pipeline = guideline, not bureaucracy. Don't create all 10 types for every task.

---

## EvidencePack — structured fields (critical for R_eff)

Без объявленных verdict/CL parser использует CL0 (penalty 0.9): flat score для неистёкшего `supports` = 0.1; recursive score также вычитает evidence-type modifier. Явный `refutes` даёт 0.0 до истечения срока; истёкший пак получает 0.1. `evidence_type` обязателен по проектному протоколу выше, хотя parser при его отсутствии использует `measurement`.

```markdown
## Structured Fields

verdict: supports
congruence_level: 3
evidence_type: measurement
```

Допустимые scoring verdict: `supports` / `weakens` / `refutes`; это не
`review_verdict`. CL — 0..3 (3 — наиболее подходящий контекст, 0 — минимальное
доверие), evidence type — `measurement` / `test` / `benchmark` / `audit`.
Поля должны быть отдельными строками, не таблицей; inline `#`-комментарий
станет частью значения, поэтому пояснения держать вне машинных строк.

**Code-claiming evidence** (пак утверждает, что код изменился) — добавь git-provenance
(PRD-082 / #360). Все три поля или ни одного: частичный claim отвергается как `Incomplete`.

Пример структуры, не свидетельство реальной git-дельты: подставить фактические
коммиты и пути своего изменения, а не копировать значения ниже.

```markdown
base_sha: 92154e19
result_sha: 808db24
changed_paths: src/a.rs, tests/b.rs
```

`forgeplan activate` перепроверяет claim против реальной git-дельты
(`git diff --merge-base`), а не верит самоотчёту исполнителя. Зелёные тесты
поверх **пустой дельты** — NULL-результат, не пройденная проверка. Режим задаётся
`integrity.evidence_provenance_gate` в `.forgeplan/config.yaml`:
`block` (отказать в активации) / `warn` (активировать + показать расхождение, **default**) /
`off`. `--force` обходит гейт. Паки без provenance-полей не затронуты (`NotClaimed`).

**R_eff считает только текущую эвиденцию** (ADR-020): паки с терминальным статусом
(`superseded`/`deprecated`) исключаются из min, но остаются в графе как история.
Неистёкший активный `refutes` обнуляет score; истёкший пак получает 0.1. Вытеснять — через
`supersede <old> --by <new>`, а не правкой вердикта.

---

## Lifecycle commands

```bash
forgeplan review <id>                   # check readiness
forgeplan activate <id>                 # draft → active (validation gate)
forgeplan supersede <id> --by <new>     # active → superseded (TERMINAL)
forgeplan deprecate <id> --reason "..." # → deprecated (TERMINAL)
forgeplan renew <id> --reason "Rechecked" --until YYYY-MM-DD # stale → active
forgeplan reopen <id> --reason "Context changed"           # deprecate + NEW draft
```

**State machine**: `draft → active → {superseded|deprecated|stale}` ; `stale → {active via renew | deprecated + new draft via reopen}`. `superseded`/`deprecated` are terminal.

---

## Working with artifact IDs (PROB-060)

Двухслойная identity: **slug** (`prd-auth-system`) — каноничный, immutable,
пишется в `forgeplan new`. **Display number** (`PRD-074`) действителен только
после фактического присвоения; до этого `Refs:` должен использовать slug.
До merge артефакт может отображаться как `PRD-74?` (маркер `?` означает
«номер предсказан, не финален»). Frontmatter: `slug`, `predicted_number`,
`assigned_number` (`null`, пока номер не присвоен).
`ci-assign-id` workflow выполняет только read-only preview для выбранного
checkout и не записывает присвоения; автоматическая запись #502 не входит
в релиз.

**Три правила для коммитов и refs:**

1. **До merge — только slug в `Refs:`**. Predicted/displayed номер не
   попадает в commit messages — он ещё не финален.
   ```
   ✅ Refs: prd-auth-system, FR-001..003
   ❌ Refs: PRD-74?, FR-001..003
   ❌ Refs: PRD-074, FR-001..003   # broken pointer — номер не assigned
   ```
2. **После merge оба формата работают только если номер действительно
   присвоен**: `Refs: PRD-074` или `Refs: prd-auth-system`. Если присвоения
   нет, используй slug. Резолвер маппит оба допустимых формата в один артефакт.
3. **`assigned_number` — write-once**: не заполняй его по результату preview
   и не считай номер присвоенным, пока присвоение фактически не произошло.
   Workflow `.github/workflows/assign-id.yml` только показывает preview для
   выбранного checkout и ничего не записывает; автоматическая запись (#502)
   не входит в этот релиз. Ручная правка `assigned_number` во frontmatter
   остаётся нарушением контракта (см. §RED LINES #7/#8: целостность артефакта).

**Pre-create check**: `forgeplan new` warning'ит если slug уже существует
в `origin/dev` и предлагает alt-slug. Игнор без явной причины запрещён.

**Legacy artifacts compatibility (Phase 2.3 audit, 2026-05-08)**: артефакты,
созданные **до Phase 1.5** (PRD-001..073, ADR-001..011, RFC-001..008, etc.) **не
имеют** `slug` поля во frontmatter — и это **сознательное решение**. Такие
артефакты работают как **first-class citizens** через display id path и
**миграция не требуется** (она demoted с MUST до OPTIONAL CLEANUP в RFC-009 §4.1).

Resolver, MCP DTOs и hint emission обрабатывают missing slug graceful через
fallback к display id:
- **Resolver**: `crates/forgeplan-core/src/artifact/store.rs` — если `slug` отсутствует,
  lookup идёт по `assigned_number` через display id (`PRD-074`).
- **MCP DTOs**: `slug: Option<String>` с `skip_serializing_if = "Option::is_none"` —
  legacy артефакты возвращаются без поля `slug` в JSON, agent видит только `id` /
  `id_display`.
- **`refs_form_from_body`**: если parse slug fails, возвращается canonical id
  (display number), что валидно для post-merge legacy.
- **E2E coverage**: `crates/forgeplan-cli/tests/legacy_compat_e2e.rs` фиксирует все
  fallback paths (resolver → display id, MCP serialization без slug, refs lookup).

**Практическое следствие**: agent **не должен** добавлять slug в legacy artifact
вручную (через `forgeplan_update`) — миграция, если будет, идёт через cosmetic
script, не как часть feature workflow. Проверяй через resolver, что artifact
доступен по display id (`PRD-074`) — этого достаточно.

Подробности (FAQ, migration, multi-agent dispatch, slug regex):
[`docs/methodology/ID-ASSIGNMENT.ru.md`](docs/methodology/ID-ASSIGNMENT.ru.md).

Cross-refs: PROB-060, PRD-076, ADR-012, SPEC-005, RFC-009.

---

## Validator aliases

The validator accepts section synonyms:
- `## Problem` = `## Motivation` = `## Problem Statement` = `## Background`
- `## Goals` = `## Success Criteria` = `## Objectives`
- `## Non-Goals` = `## Out of Scope` = `## Product Scope`
- `## Related` = `## Related Artifacts` = `## Dependencies`
- `## Target Users` = `## Target Audience` = `## Users`

---

## Git — brief rules

**Branching (dev-based)**: `main` ← `release/v0.x.0` ← `dev` ← `feat/*`, `fix/*`, `docs/*`.

**Commit format** (Conventional Commits + Forgeplan refs):
```
<type>(<scope>): <description>

[body in English]

Refs: RFC-001, FR-001..004
```
Types: `feat`, `docs`, `fix`, `refactor`, `test`, `chore`, `progress`.
Scope: module (`cli`, `core`, `store`) or artifact (`rfc`, `prd`, `adr`).

**🌐 Language rule (commits + PRs always EN)**:
- Commit message subject and body — **English only**, no mixing.
- PR title and description — **English only**.
- Branch names — English kebab-case (already the convention).
- Inline tokens are fine: you can quote Russian filenames/identifiers/strings
  in code spans (e.g. `"Связанные разборы"` block removed), but the surrounding
  narrative stays English.
- Content files (`.mdx`, `.md` blog posts, `.forgeplan/` artifacts) keep their
  source language — the rule applies only to git/GitHub metadata.

**PR rules (minimal)**:
- Title: `[ARTIFACT-ID] description`
- feat/* → dev: **merge commit (NOT squash)** — squash loses late commits
- release/* → main: merge commit
- Before merge: `git log origin/dev..HEAD` — all commits pushed
- After merge: `git checkout dev && git pull`, **do not delete branches** (history)
- Tags: `v{major}.{minor}.{patch}` on main after release PR is merged

**Worktrees**: `git worktree add ../forgeplan-fix fix/xxx` for parallel tasks, delete after merge.

**Full rules + edge cases + lessons learned**: `docs/operations/GIT-WORKFLOW.ru.md`.

---

## Forge Mode — permission zones

| Zone | What | Mode | Examples |
|---|---|---|---|
| 🟢 Green | read-only, build, test, `forgeplan` | auto-allow | `cargo test`, `forgeplan health`, `git status` |
| 🟡 Yellow | files, `git add/commit` | acceptEdits | `Write`, `Edit`, `git commit` |
| 🔴 Red | irreversible | **BLOCKED hook** | `git push --force`, `rm -rf /`, `cargo publish`, `DROP TABLE` |

Hook: `.claude/hooks/forge-safety-hook.sh`. Whitelist: `settings.local.json`.

---

## Rust coding rules

1. **Complex patterns** → activate skills: `rust-expert`, `m01-ownership`, `m06-error-handling`, `m07-concurrency`
2. **Every new `pub fn` = test immediately** — не переходить к следующей функции без теста. Pattern:
   ```
   write pub fn → write test → cargo test → next pub fn
   ```
   НЕ собирать «пачку функций без тестов и потом тесты всем сразу» — теряется изоляция багов.
3. **Before commit** (mandatory order):
   - `cargo fmt` — форматирование
   - `cargo fmt -- --check` — 0 diffs
   - `cargo check` — 0 warnings
   - `cargo test` — все PASS
   - `cargo clippy --workspace --all-targets -- -D warnings` — 0 warnings (строже с Rust 1.95)
4. **After significant changes** — `/audit` с 2+ агентами по [`docs/methodology/QUALITY-GATES.md` §2 — Adversarial Review Protocol](docs/methodology/QUALITY-GATES.md#2-adversarial-review-protocol) (активный поиск контрпримеров, обязательные раунды, HIGH/Critical unresolved → BLOCKER; ноль findings не повод для re-spawn)
5. **Tools**: `/fpf` для архитектурных решений; `/forge` для structured workflow; `/forge-cycle` для полного FPF-aligned цикла

---

## Hooks enforcement (safety net)

Hooks в `.claude/hooks/` блокируют нарушения методологии на уровне shell:

| Hook | Блокирует | Когда |
|------|-----------|-------|
| `forge-safety-hook.sh` | 🔴 команды (rm -rf /, cargo publish, DROP, force-push) | pre-tool-use |
| `pre-commit-fmt.sh` | коммит если `cargo fmt --check` dirty | git commit |
| `commit-test-check.sh` | коммит если новая `pub fn` без теста | git commit |
| `pr-todo-check.sh` | PR с незакрытыми P0 | pre-push |
| `pre-pr-evidence-check.sh` | PR если артефакт без linked evidence | pre-gh-pr-create |

**Hooks — safety net, НЕ замена дисциплины**. LLM должен помнить правила во время работы, а не полагаться что hook остановит.

**Evidence enforcement**: каждый артефакт (PRD, RFC, ADR, EPIC, SPEC, PROB), упомянутый в PR, должен иметь связанное доказательство (`EVID` с `informs` или `based_on` связью). Обход: `FORGEPLAN_SKIP_EVIDENCE=1 gh pr create`, или branch patterns (`docs/*`, `chore/sync-*`). Подробно: [`docs/methodology/EVIDENCE-PROTOCOL.md`](docs/methodology/EVIDENCE-PROTOCOL.md) (EN) и [`docs/methodology/EVIDENCE-PROTOCOL.ru.md`](docs/methodology/EVIDENCE-PROTOCOL.ru.md) (RU).

CI также содержит **drift detector** (`scripts/check-mcp-tool-count.sh`) — блокирует PR если число MCP-инструментов в docs расходится с кодом. Полный CI-гейт reference: [`docs/operations/QUALITY-GATES.ru.md`](docs/operations/QUALITY-GATES.ru.md).

---

## AI-agents (non-interactive hygiene)

- `forgeplan init` — **always** with `-y` (no interactive prompt)
- Config `.forgeplan/config.yaml` — tracked (env var refs only, no hardcoded secrets); shared LLM provider/model settings между членами команды
- **Backup перед reinit** (4-step для LanceDB migration или corruption):
  1. `forgeplan export --output backup-$(date +%Y%m%d).json`
  2. `cp -r .forgeplan .forgeplan-backup-$(date +%Y%m%d)`
  3. `rm -rf .forgeplan && forgeplan init -y`
  4. `forgeplan import backup-ДАТА.json`
- **Dependent sprints**: если новый sprint зависит от кода другого (ещё не merged) — `git log <base> --oneline | grep <PR-id>` перед началом. Если нет — wait for merge или branch from feature branch. Details: `docs/methodology/LESSONS.ru.md`
- **Smoke test после каждого спринта** перед commit:
  ```bash
  cargo fmt && cargo fmt --check && cargo check && cargo test       # Rust pipeline
  forgeplan init -y && forgeplan new prd "Smoke" && forgeplan validate PRD-XXX
  forgeplan score PRD-XXX && forgeplan blocked && forgeplan order   # Methodology
  forgeplan fpf ingest && forgeplan fpf search "trust"              # FPF KB
  ```
  Any fail → **НЕ коммитить**, fix first.

---

## Unified Workflow (Forgeplan × Orchestra × Hindsight)

- **Forgeplan** = WHAT to do and WHY (artifacts, quality, evidence)
- **Orchestra** = WHO does it and WHEN (tasks, deadlines, assignments)
- **Hindsight** = MEMORY (context between sessions)

**Board (who + when lives here):**
- Workspace: `ForgePlan` — `kgYnhWodYw7kNbJMAK5q`
- Project: **Development** — `ZB8WYUpwNskvAZdRK8Jh`
- Two MCP roles: `orch` (`http://localhost:28173/mcp`) is the **global user-MCP** — admin
  (fields, spaces, workspaces), writes as `Eli Rum`. **Task work** (projects/tasks/checklists)
  goes through the workspace's **agent** MCP: `orchestra-beta-forge-agent`
  (`http://127.0.0.1:28174/mcp`, bot `Forge Agent`, `ForgePlan` only). Verify with
  `get_current_context` + `list_workspaces`.
- Tracker contract + field roles: `docs/agents/issue-tracker.md`.

**Synchronization:**
1. New artifact → task in Orchestra (if available)
2. `forgeplan activate` → mark Orchestra task Done
3. PR merged → update Orchestra + `memory_retain` in Hindsight
4. Orchestra unavailable → record in TODO.md what to sync

**Task naming in Orchestra:**
- With artifact: `[ARTIFACT-ID] description` (`[PRD-019] MCP session state machine`)
- Without artifact (bug/feature): description + Tags

**Fields**: Status (Backlog/To Do/Doing/Review/Done), Phase (Shape/Validate/Code/Evidence/Done), Depth, Artifact, Type, Sprint, Branch, Tags.

Full guide: `docs/methodology/UNIFIED-WORKFLOW.ru.md`.

## Multi-agent (v0.24.0+)

При работе 2-5 суб-агентов в одном workspace используй MCP tools
`forgeplan_dispatch`, `forgeplan_claim`, `forgeplan_release`, `forgeplan_claims`.
CLI-эквиваленты (не синтаксис MCP):
- `forgeplan dispatch --agents N` — план (buckets + serial queue)
- `forgeplan claim <id> --agent <name> --ttl-minutes 30` — «я беру этот артефакт»
- `forgeplan release <id> --agent <name>` — «закончил», то же имя владельца
- `forgeplan claims` — кто сейчас что делает

Guide: `docs/operations/MULTI-AGENT.ru.md`.

---

## AgentTeams orchestration patterns

Два паттерна спавна workers для сложных multi-task фаз. Выбор зависит от
координации между задачами.

### Pattern A: Team Lead + Parallel Workers (durable state)

Использовать когда:
- ≥3 задач, требующих cross-worker contracts (CLI signature shared между binary
  и workflow YAML; JSON shape consumed multiple workers)
- State preserve между worker exchanges (lead returns после wave 1, spawns wave 2)
- Конфликты файлов нужны explicit resolution (CD-N protocol, see Phase 0b)

Mechanism:
```
Agent({ subagent_type: "api-scaffolding:backend-architect",
        description: "Phase X team lead",
        prompt: <team-lead-brief> })
# Lead returns 4-6 worker briefs с CD-N decisions
# Затем main thread spawns workers одним сообщением:
Agent({ subagent_type: "systems-programming:rust-pro", prompt: <W1-brief> })
Agent({ subagent_type: "cicd-automation:deployment-engineer", prompt: <W2-brief> })
# ... и т.д.
```

Lead's responsibilities (НЕ пишет код):
1. Read context (handoff doc + ADR + RFC + relevant code)
2. Validate cross-worker contracts (binding CD-N decisions)
3. Worker briefs с file ownership grid
4. Risk register (top 5 рисков + mitigations)
5. After workers complete: integration / conflict resolution / EVID authoring

### Pattern B: Single-message parallel Agent (one-shot)

Использовать когда:
- Independent tasks без shared state
- Lead role не нужен (workers self-sufficient)
- Quick parallel close

Mechanism:
```python
# В одном assistant message:
Agent({ subagent_type: "systems-programming:rust-pro", prompt: <T1-brief> })
Agent({ subagent_type: "agents-pro:documentation-engineer", prompt: <T2-brief> })
```

### Multi-agent worktree pattern (PRD-057 follow-up)

**Lesson из Phase 0b**: shared `.git/HEAD` между параллельными agents в одном
worktree вызывает branch ref corruption (W4's `git update-ref` recovery сбила
W2's branch). Для ≥3 параллельных workers — separate worktrees:

```bash
# Pre-spawn (in main thread):
git worktree add ../forgeplan-w1 feat/prob-060-phase-2-w1
git worktree add ../forgeplan-w2 feat/prob-060-phase-2-w2
# Worker prompt: «Working dir: ../forgeplan-w1»
```

Cleanup после merge: `git worktree remove ../forgeplan-w1 && git branch -D feat/prob-060-phase-2-w1`.

### Worker brief required fields (any pattern)

Каждый worker prompt должен явно содержать:

1. **Working directory** + branch instructions (off which base, naming convention)
2. **OWNED FILES** list (exact paths, mark `(new)` для new files)
3. **FORBIDDEN FILES** list (exact paths + which worker owns each)
4. **CONTRACT spec** (CLI signature / YAML structure / JSON schema / markdown shape)
5. **🔴 RED-LINE #11 reminder** (artifact mutations через MCP/CLI ONLY)
6. **Pipeline gate** command list (cargo fmt + check + test + clippy)
7. **Acceptance criteria** (testable bullets)
8. **Anti-patterns** (что НЕ делать с конкретными warnings)
9. **Final report format** (что worker возвращает)

### Adversarial audit mandate

После significant changes (≥5 commits OR new public API) — 2-agent audit:
- `agents-pro:security-expert` — CWE coverage, injection vectors
- `code-documentation:code-reviewer` или `agents-core:reviewer` — code quality

Apply the core protocol in [`docs/methodology/QUALITY-GATES.md` §2 — Adversarial Review Protocol](docs/methodology/QUALITY-GATES.md#2-adversarial-review-protocol): active counterexample search, mandatory rounds, structured severity/state reporting, no manufactured non-zero count, HIGH / Critical unresolved → BLOCKER.

---

## Sub-agents и forgeplan MCP/CLI tools

**Red-line #11 enforcement в worker prompts**: artifact mutations ИСКЛЮЧИТЕЛЬНО
через MCP tools или CLI — никогда `Edit`/`Write`/`sed` напрямую на
`.forgeplan/{prds,adrs,specs,rfcs,evidence,notes}/*.md`.

### Канонические operations

| Operation | MCP tool | CLI equivalent |
|---|---|---|
| Create artifact | `mcp__forgeplan__forgeplan_new(kind, title)` | `forgeplan new <kind> "Title"` |
| Read | `mcp__forgeplan__forgeplan_get(id)` | `forgeplan get <id>` |
| Update body/metadata | `mcp__forgeplan__forgeplan_update(id, body=...)` | `forgeplan update <id> --body @path` |
| Add typed link | `mcp__forgeplan__forgeplan_link(source, target, relation)` | `forgeplan link <src> <tgt> --relation <r>` |
| Activate | `mcp__forgeplan__forgeplan_activate(id)` | `forgeplan activate <id>` |
| Validate | `mcp__forgeplan__forgeplan_validate(id)` | `forgeplan validate <id>` |
| Score (R_eff) | `mcp__forgeplan__forgeplan_score(id)` | `forgeplan score <id>` |
| ADI reasoning | `mcp__forgeplan__forgeplan_reason(id)` | `forgeplan reason <id>` |
| Health | `mcp__forgeplan__forgeplan_health()` | `forgeplan health` |

### What sub-agents MUST use MCP/CLI for

- Creating EvidencePack (`forgeplan_new evidence` + `forgeplan_update body=...` + `forgeplan_link`)
- Updating PRD/RFC/ADR/Spec progress trackers (`forgeplan_update id=... body=<full new body>`)
- Activating artifact (`forgeplan_activate id=...`)
- Linking artifacts (`forgeplan_link source=... target=... relation=...`)
- Adding/updating Notes, Problems, Solutions, Refresh

### What sub-agents MAY edit directly (NOT in red-line #11 scope)

- `CLAUDE.md` (project-wide instruction file, not artifact)
- `docs/**` (documentation, not artifact)
- `crates/**` (Rust code)
- `.github/workflows/*.yml`, `scripts/*.sh`, `templates/**`
- `README.md`, `CHANGELOG.md`, `KNOWN-ISSUES.md`, `.changeset/*.md`
- Test fixtures NOT under `.forgeplan/`

### Recovery if accidentally Edit'нул artifact

1. Re-Read file to capture current content
2. Strip YAML frontmatter (forgeplan_update body excludes it)
3. `mcp__forgeplan__forgeplan_update(id="<ID>", body=<full body>)`
4. Last-resort fallback зависит от раскладки: `forgeplan index` для
   Constellation, `forgeplan reindex` для legacy. Не `scan-import`: он
   импортирует новые внешние документы, а не синхронизирует существующие (#420).

Document the violation в commit message so reviewer recognizes the pattern was caught.

### Hint protocol reading после fpl calls

После каждого `forgeplan_*` MCP/CLI call agent reads:
- `Next: <command>` — primary action (run as-is)
- `Or: <command>` — alternative
- `Wait: <condition>` — async retry
- `Done.` — workflow complete (terminal)
- `Fix: <command>` — error remediation

JSON: `_next_action` field. Following hints = staying на methodology path
(Shape → Validate → Code → Evidence → Activate).

## Docs — update on every release

**Red line** для методологии: release, который добавляет user-facing MCP tool или CLI flag, **не мерджится в main** без:
- раздела в `CHANGELOG.md`
- соответствующего документа в `docs/operations/` или `docs/methodology/`
- обновлённого индекса `docs/README.md` и `docs/README.ru.md`
- упоминания новой фичи в этом CLAUDE.md (если меняет workflow)

Иначе пользователи читают stale-docs, а фичи висят undocumented. Проверяй в последнем commit перед PR.

---

## Artifacts (17 core kinds; creation interfaces have their own kind schemas)

| Kind | Prefix | Description |
|---|---|---|
| **PRD** | `prd-` | Product Requirements Document |
| **Epic** | `epic-` | Groups PRD[]/RFC[]/ADR[] |
| **Spec** | `spec-` | API contracts, data models |
| **RFC** | `rfc-` | Architectural proposal with phases |
| **ADR** | `adr-` | Architecture Decision Record (deep+: DDR fields) |
| **Note** | `note-` | Micro-decision; expiration requires an explicit `valid_until` |
| Problem | `prob-` | Problem with context |
| Solution | `sol-` | 2–3 options (weakest-link) |
| Evidence | `evid-` | Tests, benchmarks, measurements |
| Refresh | `ref-` | Re-evaluation of stale decisions |
| Memory | `mem-` | Lightweight project memory |
| Use case | `uc-` | Extracted user capability |
| Glossary | `glos-` | Domain term and definition |
| Invariant | `inv-` | Business rule |
| Scenario | `scen-` | Concrete behavioral example |
| Hypothesis | `hyp-` | Inferred knowledge with confidence state |
| Domain model | `dm-` | Aggregate domain description |

**Hierarchy**: Epic → PRD[] → Spec[] + RFC[] + ADR[]. Child references parent.
**Rule**: supersede, do not delete.

---

## Key formulas

### R_eff (scoring)
- `R_eff = min(evidence_scores)` — trust = weakest link, **never average**. Min идёт только по **текущей** эвиденции: пакеты с терминальным статусом (superseded/deprecated) исключаются (ADR-020); draft считается; неистёкший активный `refutes` обнуляет score, истёкший пак получает 0.1.
- Evidence Decay: `valid_until` TTL, expired = 0.1
- CL penalty: CL3=0.0, CL2=0.1, CL1=0.4, CL0=0.9
- `UNDERFRAMED → … → APPLIED` — историческая терминология Quint-code, не persisted lifecycle Forgeplan. Текущий derived display: Stub/Shaped/Validated/Evidenced/Activated; lifecycle отдельно: draft/active/superseded/deprecated/stale.

Уточнение реализации: flat `r_eff`/captured `r_eff_score` считает собственные
eligible evidence без type modifiers. Explicit recursive score также учитывает
type modifiers (`benchmark` 0.1, `audit` 0.2; test/measurement 0), зависимости
и штраф 0.1 для `based_on`/`informs`. Эти поверхности могут дать разные числа.
Product F/G/R (Formality/Granularity/Reliability, 0..1; overall — geometric mean)
не равно upstream FPF F/G/R, где G — ClaimScope; ни одна формула выше не есть
`min(F,G,R)`. Истечение срока выявляется без автоматической перезаписи статуса.

### Smoke test (every sprint)

Automated via `scripts/smoke-test.sh` in CI pipeline (see `smoke-e2e` job in `.github/workflows/ci.yml`).

Manual testing (if CI not available):
```bash
cargo fmt && cargo fmt --check && cargo check && cargo test  # 0 diffs, 0 warnings, all PASS
bash scripts/smoke-test.sh --verbose                          # 13 operations, 8 artifact kinds
```
Covers: init, new (8 kinds), validate, score, list, search, blocked, order, health, link, graph, fpf.

Any fail → do not commit, fix.

---


### Standard flow для фичи (Standard+)

Пример CLI-синтаксиса: заменить placeholder IDs/пути фактическими значениями.
`validate` ниже рассчитан на совместимый legacy layout; на migrated workspace
выбирать поддержанный full MCP validate. Это не разрешает обход gate.

```bash
forgeplan health                                         # observe
forgeplan route "implement ad-account dashboard tile"
forgeplan new prd "Ad-account dashboard tile"            # shape
forgeplan update PRD-NNN --body @/path/to/prd-body.md     # полное body без frontmatter
forgeplan validate PRD-NNN                               # 0 MUST errors
forgeplan reason PRD-NNN                                 # ADI (Standard+)
# write code + tests (через subagent / orchestrator)
forgeplan new evidence "PRD-NNN: implementation verification"
forgeplan update EVID-MMM --body @/path/to/evidence-body.md # реальные результаты + Structured Fields
forgeplan link EVID-MMM PRD-NNN --relation informs
forgeplan score PRD-NNN                                  # R_eff > 0?
forgeplan activate PRD-NNN                               # draft → active
# gh pr create --base dev  (PR body: "Refs: <actual artifact slug>")
```

### Multi-agent (`dispatch → claim → spawn → release`)

```bash
forgeplan dispatch --agents 3 --json    # план по overlap heuristics, НЕ спавнер
forgeplan claim PRD-NNN --agent <subagent-name> --ttl-minutes 60
# … работа …
forgeplan release PRD-NNN --agent <subagent-name>   # ТОТ ЖЕ agent, что и в claim
```

🔴 **`release` обязан назваться тем же именем, что и `claim`** (PROB-095). Без
`--agent` он представляется как `cli/<version>`, не совпадает с владельцем и
отказывает. **`--force` в этом случае — неверный ответ**: он снимает захват
независимо от владельца, то есть отбирает чужую работу. Это escape hatch
оркестратора, а не способ освободить свой собственный захват.

`dispatch` возвращает план, **спавнит main thread / orchestrator** через `Agent({subagent_type, prompt})` (несколько `Agent`-блоков в одном сообщении = параллель). `SendMessage` — НЕ спавнер; адресует только уже запущенные процессы.

Claims — advisory markers, не блокировка доступа к source и не enforced WIP=1.
Dispatch учитывает заявленные файлы и claims; он не гарантирует отсутствие
конфликтов исполнения. Изоляцию source обеспечивают worktree/ownership правила.

### Команды-однострочники (на каждый день)

```bash
forgeplan health              # session-start sanity check
forgeplan list                # все артефакты
forgeplan graph               # mermaid-граф связей
forgeplan stale               # артефакты с истёкшим valid_until
forgeplan blindspots          # решения без evidence
forgeplan claims              # кто что захватил
```


## Storage (ADR-003): Markdown primary, LanceDB derived

```
.forgeplan/
├── adrs/ rfcs/ prds/ epics/ specs/   ← tracked, source of truth
├── evidence/ problems/ solutions/
├── notes/ refresh/ memory/
├── config.yaml         ← tracked (env var refs only, no hardcoded secrets)
├── lance/              ← ⚠️ gitignored (derived index; layout-specific maintenance below)
├── .fastembed_cache/   ← ⚠️ gitignored
└── session.yaml        ← ⚠️ gitignored (per-machine runtime state)
```

**Fresh clone**: определить раскладку существующего workspace; `init -y` при
найденном workspace может ничего не делать. Для Constellation выполнить
`forgeplan index`; для legacy — `forgeplan reindex`; затем `forgeplan list`.

**`index`, `reindex`, `scan-import`** — не взаимозаменяемы:
- `forgeplan index` — проверенный capture → reconcile → publish для Constellation.
- `forgeplan reindex` — legacy files-first sync. В scoped Constellation build также маршрутизируется в maintenance pass, но явный `index` отличает его от старого восстановления legacy-таблиц.
- `forgeplan scan-import` — **находит и импортирует новые** артефакты из произвольного markdown. Существующие не трогает, и в этом репозитории затягивает `templates/` и `docs/` как ложные артефакты (PROB-047).

**Rules**: edit via `forgeplan` CLI/MCP (RED LINE #11); recovery зависит от раскладки, как описано выше. DO NOT commit `lance/` or `session.yaml`.

---

## Rust Architecture

```
crates/
├── forgeplan-core/    ← shared library (не свежий LOC/test count)
│   ├── artifact/ config/ db/ depth/ embed/ fpf/ graph/ health/
│   ├── journal/ lifecycle/ link/ llm/ progress/ projection/
│   ├── routing/ scoring/ search/ stale/ template/ validation/ workspace/
├── forgeplan-cli/     ← clap derive; matching nested help defines command paths
└── forgeplan-mcp/     ← rmcp stdio; full and constellation-read catalogs differ
```

**Project structure**: `docs/README.md` — map of all documentation. Reference repositories in `sources/` (read-only).

---

## Non-Goals

- NOT project management (not Jira/Linear)
- NOT CI/CD, NOT SaaS, NOT a code generator
- Local-first, single binary, git for sync
