---
title: forgeplan recall
description: "Поиск и фильтрация сохранённых воспоминаний (не артефактов)"
---

Ищите в **хранилище воспоминаний** - специальных наблюдениях, уроках и фрагментах контекста, сохранённых с помощью `forgeplan remember`. Это легковесный инструмент Forgeplan для личных заметок, отдельный от артефактов. Используйте `recall`, когда вы помните, что «мы что-то узнали о X», но нет официального PRD или Note.

## Когда использовать

- «Мы договорились не использовать крейт X - почему?»
- Восстановить контекст в начале сессии («recall 'sprint 13'»)
- Извлечь предыдущие уроки перед ретроспективой или анализом после инцидента
- Подпитать ИИ-агента ситуативной памятью

## Когда не использовать

- Вам нужны артефакты (PRD, RFC, ADR) → используйте [`forgeplan search`](/docs/cli/search/)
- Вам нужны решения → используйте [`forgeplan journal`](/docs/cli/journal/)

## Использование

```text
forgeplan recall [OPTIONS] [QUERY]
```

## Аргументы

```text
  [QUERY]  Поисковый запрос (совпадение подстроки в заголовке/теле)
```

## Опции

```text
  -c, --category <CATEGORY>  Фильтр по категории
  -n, --limit <LIMIT>        Максимальное количество результатов (по умолчанию: 10) [по умолчанию: 10]
      --json                 Вывод в формате JSON для машинной обработки
  -h, --help                 Вывести справку
  -V, --version              Вывести версию
```

## Примеры

Извлечь всё, что соответствует фразе:

```bash
forgeplan recall "branch workflow"
```

Все воспоминания в категории:

```bash
forgeplan recall --category build
```

Вывести до 1000 воспоминаний в формате JSON (это не гарантия полного экспорта):

```bash
forgeplan recall --json --limit 1000 > memories.json
```

## Интерпретация вывода

Иллюстрация содержания карточки, не transcript и не правило работы с ветками:

```
[2026-04-05]  build    Do not delete feature branches after merge
   PRs to dev are merge-commit, squash loses late commits. Keep the
   branch until the PR is closed for at least a week.
```

Текстовый вывод содержит дату, категорию и текст. JSON содержит массив `memories` с полями `id`, `category`, `author`, `created_at`, `text`.

В отличие от [`search`](/docs/cli/search/), `recall` выполняет чистое совпадение подстроки с фильтрацией по категориям - быстро и предсказуемо, без BM25 или семантического ранжирования.

Это локальная память Forgeplan, отдельная от внешней памяти Hindsight.

## Как это вписывается

Forgeplan разделяет **артефакты** (решения с жизненным циклом) и **воспоминания** (специальные заметки без жизненного цикла):

```
artifacts   →  list, get, search, graph
memories    →  remember, recall
```

Если воспоминание упоминается несколько раз, повысьте его до артефакта `Note` и свяжите его - именно тогда оно получает жизненный цикл и доказательство.

## См. также

- [`forgeplan search`](/docs/cli/search/) - поиск артефактов
- [`forgeplan journal`](/docs/cli/journal/) - хронология решений
- [`forgeplan new note`](/docs/cli/new/) - повысить воспоминание до Note

<!-- forgeplan-runtime:start -->
## Снимок CLI help

Источник: `forgeplan 0.39.6`, `forgeplan recall --help`.

```text
Recall memories — search, filter, list

Usage: forgeplan recall [OPTIONS] [QUERY]

Arguments:
  [QUERY]  Search query (substring match in title/body)

Options:
  -c, --category <CATEGORY>     Filter by category
      --json-version <VERSION>  Select the machine-output wire version
  -n, --limit <LIMIT>           Max results (default: 10) [default: 10]
      --json                    Output as JSON for machine consumption
  -h, --help                    Print help
  -V, --version                 Print version
```
<!-- forgeplan-runtime:end -->
