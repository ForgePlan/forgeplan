---
assigned_number: 113
author: null
context: legacy-migration-diagnostic-614
created: 2026-12-15
depth: standard
id: PROB-113
kind: problem
links:
- target: RFC-009
  relation: informs
parent_epic: null
predicted_number: 113
slug: problem-mcp-hides-a-legacy-markdown-mismatch-k532f579e867f47ea7f57b57316026d36
status: draft
tags: []
title: MCP hides a legacy Markdown mismatch during write preparation
valid_until: null
---

---
assigned_number: 113
context: legacy-migration-diagnostic-614
created: 2026-12-15
predicted_number: 113
slug: problem-mcp-hides-a-legacy-markdown-mismatch-k532f579e867f47ea7f57b57316026d36
---

## Signal

В 0.39.2 MCP на 258 документах мог читать список, но при создании доказательства отвечал «write preparation: : index preparation failed; legacy migration may be partial». На копии CLI указал отличие ADR-001 в body. В 4d098e5d migrate.rs:3029 описывает несовпадение строкой, server.rs:1776 готовит запись и теряет причину на границе MCP.

## Constraints

Сохранять отказ до записи. Нельзя отдавать содержимое, пути, исходную цепочку ошибок или неограниченный пользовательский идентификатор. Не перестраивать индекс автоматически.

## Optimization Targets

Указать только проверенный ключ и название расходящегося поля. Отличать известное расхождение от неопределённой ошибки подготовки.

## Observation Indicators

Проверить сообщения stdio на закрытых входных данных, отсутствие записи и новых идентификаторов, успешную запись при совпадающем состоянии.

## Acceptance Criteria

Реальный MCP при расхождении сообщает безопасный идентификатор и поле без содержимого документа; при иной ошибке не придумывает причину. Повторный запуск не исправляет данные за пользователя.

## Blast Radius

Подготовка legacy v4 к идентичности v5 и её представление в MCP. Данные и формат миграции не меняются.

## Reversibility

Возврат к предыдущему бинарнику теряет подробную диагностику, но не требует преобразования данных.

## Related Artifacts

RFC-009. [Условия воспроизведения #614](https://github.com/ForgePlan/forgeplan/issues/614).