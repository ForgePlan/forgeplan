---
title: forgeplan list
description: "Выводит список артефактов с фильтрами - основная команда инвентаризации"
---

Показывает артефакты выбранного workspace с фильтрами типа, статуса и тега.
Фильтра даты создания нет.

## Когда использовать

- В начале сессии, после `forgeplan health`, чтобы просканировать существующие артефакты
- Перед `forgeplan new` - чтобы избежать создания дубликатов
- При составлении объёма спринта ("все активные PRD с тегом `auth`")
- В скриптах CI для перечисления артефактов по статусу для отчётности

## Когда не использовать

- Вам нужно полное содержимое → используйте [`forgeplan get`](/docs/cli/get/)
- Вам нужно нечёткое/семантическое сопоставление → используйте [`forgeplan search`](/docs/cli/search/)
- Вам нужна иерархия (Epic → PRD → RFC) → используйте [`forgeplan tree`](/docs/cli/tree/)
- Вам нужен порядок зависимостей → используйте [`forgeplan order`](/docs/cli/order/)

## Использование

```text
forgeplan list [OPTIONS]
```

## Опции

```text
  -t, --type <TYPE>      Фильтровать по типу (prd, epic, spec, rfc, adr, etc.)
  -s, --status <STATUS>  Фильтровать по статусу (draft, active, etc.)
      --tag <TAG>        Фильтровать по тегу. Поддерживает "ключ=значение" или просто "ключ" (соответствует любому значению). Примеры: --tag source=code, --tag legacy
      --json             Выводить в формате JSON для машинной обработки
  -h, --help             Вывести справку
  -V, --version          Вывести версию
```

## Примеры

Вывести всё (вид по умолчанию в новом рабочем пространстве):

```bash
forgeplan list
```

Только активные PRD - текущий активный объём продукта:

```bash
forgeplan list --type prd --status active
```

Всё с тегом `security`, в формате JSON для скриптов:

```bash
forgeplan list --tag security --json | jq '.[] | .id'
```

## Интерпретация вывода

Вывод по умолчанию представляет собой таблицу из четырёх столбцов:

| Столбец  | Значение                                                  |
|----------|-----------------------------------------------------------|
| `ID`     | Стабильный ID артефакта (например, `PRD-001`, `RFC-002`, `EVID-012`) |
| `KIND`   | Тип артефакта - prd, rfc, adr, epic, note, problem, evidence |
| `STATUS` | Жизненный цикл: draft / active / superseded / deprecated / stale |
| `TITLE`  | Человекочитаемое название из frontmatter                     |

JSON - массив сводок `id`, `kind`, `status`, `title`, не полный frontmatter
и не оценки. Тело читается через `get`. Команда не задаёт отдельную
сортировку по дате создания.

## Как это работает

`list` является точкой входа в цикл исследования только для чтения:

```
list → get → tree → graph   (понять, что существует и как это связано)
```

Для планирования используйте в связке с `order` и `blocked`, чтобы увидеть состояние зависимостей. Для
сортировки качества используйте в паре с [`blindspots`](/docs/cli/blindspots/), чтобы найти
артефакты без доказательств.

## Смотрите также

- [`forgeplan get`](/docs/cli/get/) - прочитать полный markdown одного артефакта
- [`forgeplan tree`](/docs/cli/tree/) - иерархический вид
- [`forgeplan search`](/docs/cli/search/) - умный поиск по ключевым словам + семантический поиск
- [`forgeplan health`](/docs/cli/health/) - дашборд на уровне проекта
- [Руководство по методологии](/docs/methodology/overview/)

<!-- forgeplan-runtime:start -->
## Снимок CLI help

Источник: `forgeplan 0.39.6`, `forgeplan list --help`.

```text
List artifacts

Usage: forgeplan list [OPTIONS]

Options:
      --json-version <VERSION>  Select the machine-output wire version
  -t, --type <TYPE>             Filter by kind (prd, epic, spec, rfc, adr, etc.)
  -s, --status <STATUS>         Filter by status (draft, active, etc.)
      --tag <TAG>               Filter by tag. Supports "key=value" or bare "key" (matches any value). Examples: --tag source=code, --tag legacy
      --json                    Output as JSON for machine consumption
  -h, --help                    Print help
  -V, --version                 Print version
```
<!-- forgeplan-runtime:end -->
