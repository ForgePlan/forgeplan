---
title: forgeplan deprecate
description: "Вывести из эксплуатации активный или просроченный артефакт без замены - терминальный переход, фиксирующий, почему он больше не актуален."
---

`forgeplan deprecate` переводит артефакт из состояния `active` (или `stale`) в `deprecated` - терминальное состояние. В отличие от supersede, отмена не указывает на замену: вы заявляете, что "это решение больше не актуально, и ничто не занимает его место". Флаг `--reason` обязателен, чтобы будущие читатели понимали, почему артефакт был выведен из эксплуатации, а сам артефакт сохраняется, чтобы исторические ссылки продолжали разрешаться.

## Когда использовать

- Изменение бизнес-стратегии сделало PRD неактуальным: функция была отменена, и нет последующего PRD.
- ProblemCard была закрыта, потому что основная проблема исчезла (изменилась среда, временное решение стало постоянным), и SolutionPortfolio не требуется.
- Ограничивающий ADR больше не актуален: технология, которой он управлял, была полностью удалена из стека.
- Артефакт в состоянии `stale` был пересмотрен, и команда решила, что его не следует продлевать - срок действия действительно истёк.

## Когда НЕ использовать

- Есть прямая замена — используйте [`forgeplan supersede`](/ru/docs/cli/supersede/) с `--by`.
- Нужен новый черновик для переоценки — используйте [`forgeplan reopen`](/ru/docs/cli/reopen/).
- Артефакт всё ещё находится в состоянии `draft` - черновики, которые никогда не были активированы, могут быть удалены или переписаны, но не отменены.
- Нужно лишь продление — изучите допустимый переход [`forgeplan renew`](/ru/docs/cli/renew/) с учётом сохранённого статуса.

## Использование

```text
forgeplan deprecate --reason <REASON> <ID>
```

## Аргументы

```text
  <ID>  ID артефакта
```

## Опции

```text
      --reason <REASON>  Причина отмены
  -h, --help             Вывести справку
  -V, --version          Вывести версию
```

## Примеры

### Пример 1: Вывод из эксплуатации отменённого PRD

```bash
forgeplan deprecate PRD-011 --reason "feature cancelled after Q1 roadmap review, no successor"
```

`PRD-011` переходит в состояние `deprecated`. Отчёты о состоянии исключают его из расчётов слепых пятен, но он остаётся читаемым.

### Пример 2: Закрытие устаревшей ProblemCard

```bash
forgeplan deprecate PROB-018 --reason "root cause removed by infra migration, problem no longer reproducible"
```

ProblemCard не проходят гейт MUST при активации, но отмена всё равно фиксирует терминальную причину.

### Пример 3: Отмена просроченного ADR, который не будет продлён

```bash
forgeplan stale
forgeplan deprecate ADR-009 --reason "valid_until expired 2026-03; architecture replaced by RFC-014 scope"
```

Используйте `forgeplan stale` для поиска просроченных артефактов, затем отмените те, которые не должны быть продлены.

## Как это вписывается в рабочий процесс

Отмена сохраняет причину и выводит решение из набора действующих без преемника. Оно больше не считается слепым пятном, но может оставаться в других находках `health`, например среди изолированных артефактов или записей с истёкшей датой. Обычные переходы из terminal-состояния запрещены; восстановление `restore` по действительному receipt — отдельная операция.

## Распространённые ошибки

| Ошибка | Причина | Исправление |
|---|---|---|
| `--reason обязателен` | Флаг опущен | Передайте `--reason "..."` с удобочитаемым объяснением |
| `Невозможно отменить из черновика` | Артефакт никогда не был активирован | Вместо этого удалите или перепишите черновик |
| Уже terminal | Уже `deprecated` или `superseded` | Изучите существующую отмену; восстановление по receipt не является обычным переходом |
| Зависимые решения ещё ссылаются на артефакт | Отмена не переписывает их | Пересмотрите зависимые решения и обновите осознанно |

## См. также

- [`forgeplan supersede`](/ru/docs/cli/supersede/) - вывод со ссылкой на замену
- [`forgeplan reopen`](/ru/docs/cli/reopen/) - новый черновик для переоценки
- [`forgeplan renew`](/ru/docs/cli/renew/) - продление с учётом статуса
- [`forgeplan stale`](/ru/docs/cli/stale/) - записи с истёкшим `valid_until`
- [`forgeplan health`](/ru/docs/cli/health/) - диагностика после отмены
- [Жизненный цикл v2](/ru/docs/guides/lifecycle-v2/)
- [Методология: жизненный цикл](/ru/docs/methodology/lifecycle/)

<!-- forgeplan-runtime:start -->
## Снимок CLI help

Источник: `forgeplan 0.39.6`, `forgeplan deprecate --help`.

```text
Deprecate an artifact (active/stale → deprecated) with reason

Usage: forgeplan deprecate [OPTIONS] --reason <REASON> <ID>

Arguments:
  <ID>  Artifact ID

Options:
      --json-version <VERSION>  Select the machine-output wire version
      --reason <REASON>         Reason for deprecation
  -h, --help                    Print help
  -V, --version                 Print version
```
<!-- forgeplan-runtime:end -->
