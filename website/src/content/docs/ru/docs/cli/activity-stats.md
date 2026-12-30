---
title: forgeplan activity-stats
description: "Сводка записанных вызовов MCP по инструментам: число вызовов, ошибки, длительности p50/p95 и суммарное время."
---

`forgeplan activity-stats` сводит лог активности в таблицу: одна строка на каждый инструмент с количеством вызовов, количеством ошибок и длительностями (медиана / 95-й перцентиль / суммарно). Читает те же лог-файлы, что и [`forgeplan activity`](/ru/docs/cli/activity/), но агрегирует их - так можно одним взглядом ответить на «какой инструмент съел время?» вместо пролистывания сотен отдельных вызовов.

Область данных: лог фиксирует вызовы MCP-инструментов. Команды, запущенные вами напрямую из шелла, в него не попадают, поэтому числа описывают трафик инструментов, а не всю сессию.

Это CLI-вариант [`forgeplan_activity_stats`](/ru/docs/mcp/forgeplan_activity_stats/) - оба агрегируют одни и те же записи по одной формуле.

Про перцентили: значения берутся по ближайшему рангу — элемент на позиции `ceil(p/100 × n)` в отсортированных длительностях. **p50** — центральный элемент при нечётном количестве и нижний из двух центральных при чётном; **p95** — медленный хвост. Если p95 высокий, а p50 низкий, большинство вызовов быстрые, но несколько долгих портят картину.

## Когда использовать

- Начало отладочной сессии - найти самый медленный или часто вызываемый инструмент за последние 24 часа.
- Пользователь жалуется «медленно» - нужна точка старта для расследования.
- Pre-release проверка - сравнить число ошибок с прошлой неделей, чтобы заметить регрессию.
- После долгой агентской сессии - подтвердить, что число записанных вызовов совпадает с ожиданиями.

## Когда НЕ использовать

- Нужно увидеть отдельные вызовы (timestamp, аргументы) - используйте [`forgeplan activity`](/ru/docs/cli/activity/), он не агрегирует.
- Нужен методологический гейт (блокировать работу до выполнения условия) - статистика это наблюдаемость, не валидация.

## Использование

```text
forgeplan activity-stats [OPTIONS]
```

## Опции

```text
      --since-hours <SINCE_HOURS>  Time window in hours (1..=720, default 24) [default: 24]
      --json                       Output as JSON for machine consumption
  -h, --help                       Print help
  -V, --version                    Print version
```

## Примеры

### Пример 1: Сводка за 24 часа по умолчанию

```bash
forgeplan activity-stats
```

Печатает строки, отсортированные по суммарному времени (от большего к меньшему) - самый затратный по времени инструмент первым. Быстрый ответ на вопрос «какой инструмент съел время?».

### Пример 2: Месячный обзор

```bash
forgeplan activity-stats --since-hours 720
```

Используйте для месячных ретроспектив или при расследовании медленного workflow, начавшегося несколько дней назад. 720 часов (30 дней) — максимальное окно; значения ниже 1 поднимаются до 1 часа.

### Пример 3: Найти медленные инструменты (p95 больше 1 секунды)

```bash
forgeplan activity-stats --json | jq '.stats[] | select(.p95_ms > 1000)'
```

Фильтрует инструменты, у которых медленный хвост (p95) превышает 1000 мс. Типичный первый срез при «агент сегодня тормозит» - это те инструменты, которые портят впечатление.

Если в окне нет записей, команда сообщает, что активности за указанные часы не зафиксировано, и завершается успешно.

## Место в рабочем процессе

Связка с [`forgeplan activity`](/ru/docs/cli/activity/) - двухшаговое расследование: сначала `activity-stats`, чтобы найти медленный или падающий инструмент, потом `activity --tool <имя>` для конкретных вызовов. Если проблема в ошибках - добавьте `--status tool_err`.

## См. также

- [`forgeplan_activity_stats`](/ru/docs/mcp/forgeplan_activity_stats/) - MCP-эквивалент
- [`forgeplan activity`](/ru/docs/cli/activity/) - дрилл-даун до отдельных записей
- [`forgeplan undo-last`](/ru/docs/cli/undo-last/) - совмещать со статистикой для отката misfire
- [Обзор CLI](/ru/docs/cli/)

<!-- forgeplan-runtime:start -->
## Снимок CLI help

Источник: `forgeplan 0.39.6`, `forgeplan activity-stats --help`.

```text
Aggregate statistics from the activity log grouped by tool name: count, error count, p50/p95 duration, total time. Use to attribute LLM-token spend and identify slow tools

Usage: forgeplan activity-stats [OPTIONS]

Options:
      --json-version <VERSION>         Select the machine-output wire version
      --since-hours <SINCE_HOURS>      Time window in hours (1..=720, default 24) [default: 24]
      --constellation <CONSTELLATION>  Query the journal for a named constellation instead of a project
      --server                         Query the server-wide journal
      --json                           Output as JSON for machine consumption
  -h, --help                           Print help
  -V, --version                        Print version
```
<!-- forgeplan-runtime:end -->
