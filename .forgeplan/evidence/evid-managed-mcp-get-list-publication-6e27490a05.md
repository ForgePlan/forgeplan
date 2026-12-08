---
assigned_number: null
created: 2026-12-07
depth: standard
id: EVID-234
kind: evidence
links:
- target: spec-self-maintaining-index-behavioral-kb75e8c4dd214d20a5a0c66be7f58e3b6
  relation: informs
- target: prd-self-maintaining-derived-index-lazy-sync-kff438581336d5e91e7a2662055c61575
  relation: informs
predicted_number: 234
slug: evid-managed-mcp-get-list-publication-6e27490a05
status: draft
title: Managed MCP get and list publish after external edits
updated: 2026-12-07
---

## Structured Fields

verdict: supports
congruence_level: 3
evidence_type: test

base_sha: 52a90ee185295d9746073d4e2320dc6aa06a5efb
result_sha: 6e27490a05856aaeb8ffb79d468e12dee02ea6cb
changed_paths: crates/forgeplan-cli/src/commands/common.rs, crates/forgeplan-core/src/constellation/facade.rs, crates/forgeplan-core/src/constellation/read_selection.rs, crates/forgeplan-mcp/src/server.rs, crates/forgeplan-mcp/tests/constellation_migrated_read.rs

## Measurement

Два профиля сборки (с `semantic-search` и без него), три Rust-группы в каждом: `cli_lazy_sync`, `constellation_migrated_read`, `federation_lazy_sync`. Отдельно проверены настоящие процессы `forgeplan-mcp` и `forgeplan serve` для каждого профиля. Оба процесса запущены без фонового издателя; управляемый проект задаётся явно в запросе.

## Result

В каждом профиле прошли 6 + 14 + 1 тестов, 0 падений, 0 пропусков. Всего 42 теста. Четыре stdio-сессии прошли. После внешней правки `get` и `list` опубликовали новое поколение до ответа. Неизменившийся запрос оставил `CURRENT` прежним; тесты отдельно проверили отсутствующий артефакт и неизменность федеративного read-only профиля. Старые Lance-таблицы не появились.

Квитанции из каталога `mcp-managed-read-0v2DDWlO` и SHA-256:

- `no-semantic/targeted-tests.log` — `88029c98873ba17a323f8ba9e3689d654a6865e5f4cd676c7ec0f25a34ba8a8f`
- `semantic-continuation-Ivrz1opm/targeted-tests.log` — `9c1d8b2664dddfe91d7549a6c8ba2664f93b4219aa10eb984900bd1d5ea95105`
- `no-semantic/serial-stdio-StT9GSsC/receipts/result.json` — `9254a406924bd01d8c5260917012bda9bd157d39212229be0da140f15e39dd51`
- `semantic-continuation-Ivrz1opm/stdio-receipts/result.json` — `63019fe63cb782d7beb60512f3c79053442783f982dc17c7a9ed1fa4d770fcd5`

## Interpretation

Подтверждена гарантия публикации управляемого индекса перед полными MCP-чтениями и отсутствие лишней публикации. Это адресная проверка изменённого поведения, не свидетельство полного релизного прогона или достижимости цели по задержке.

## Congruence Level Justification

Проверены реальные обработчики, транспорт и сохранённое на диске поколение на тех же Rust-исходниках и зависимостях. Бинарники прогона имели метку 0.39.1, интеграционный коммит сохраняет метку 0.39.0 до отдельного bump. Нативный Windows, Linux CI и проверка опубликованных артефактов относятся к своим SHA и не засчитываются по этой квитанции.
