---
assigned_number: 112
author: null
context: constellation-ordinary-read-615
created: 2026-12-15
depth: standard
id: PROB-112
kind: problem
links:
- target: rfc-self-maintaining-index-implementation-lazy-kf0d0b22cb8397eec7c48495bb3005577
  relation: informs
parent_epic: null
predicted_number: 112
slug: problem-stable-markdown-reads-blocked-by-kb4b691b19fa995f35d334c6051ddf308
status: draft
tags: []
title: Stable Markdown reads blocked by derived section deadlines
valid_until: null
---

---
assigned_number: 112
context: constellation-ordinary-read-615
created: 2026-12-15
predicted_number: 112
slug: problem-stable-markdown-reads-blocked-by-kb4b691b19fa995f35d334c6051ddf308
---

## Signal

На 0.39.2 при стабильном Markdown из 528 документов обновление через get, forgeplan_get и index возвращало source_busy через 5000 мс. В другом случае health сообщил 0 мс. Числа не равнозначны: read_selection.rs:25 в 4d098e5d подставляет ноль, verify_matching_capture:561 заново строит секции. В capture.rs:3880 после подтверждения двух проходов build_view продолжает расходовать время проверки исходника. В facade.rs:2290 и publisher.rs:1490 локальный лимит ограничивает и явное обслуживание.

## Constraints

Два прохода по всем байтам и конфигурации, не более двух попыток, без увеличения окна 5000 мс. Не публиковать непроверенные секции или устаревшие векторы. Не менять модель и кэш пользователя.

## Optimization Targets

Отделить время работы с подтверждённым содержимым от проверки, менялся ли исходник. Не блокировать доступ к текущему Markdown, когда работа с секциями отложена.

## Observation Indicators

Сравнить один набор данных без метаданных токенизатора, с частичным набором и со всеми тремя файлами. Различать смену байтов, срок проверки и срок построения секций.

## Acceptance Criteria

CLI и долгоживущий MCP возвращают изменённый текст и не выдают отложенный индекс за актуальный. Повреждение не маскируется. Индекс с достаточным временем совпадает с полной перестройкой; отказ сохраняет прежнюю публикацию.

## Blast Radius

Локальное чтение, bootstrap, обновление индекса, общая диагностика дедлайнов. Машинный код source_busy требуется сохранить.

## Reversibility

Формат хранения не изменять. При откате бинарника предыдущие поколения должны остаться читаемыми.

## Related Artifacts

RFC-021, SPEC-013, SPEC-008. [Условия воспроизведения #615](https://github.com/ForgePlan/forgeplan/issues/615).