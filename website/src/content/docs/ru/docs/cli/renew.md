---
title: forgeplan renew
description: "Продлевает срок действия просроченного артефакта и возвращает его в активное состояние - ответ «всё ещё актуально» на истечение срока valid_until."
---

`forgeplan renew` возвращает артефакт с сохранённым статусом `stale` в `active`, обновляет `valid_until` и записывает причину в раздел `Renewal`. Параметр `--until <YYYY-MM-DD>` обязателен, даже если у артефакта не было срока действия. Истечение срока само по себе не сохраняет статус `stale`. Перед продлением проверьте, что решение всё ещё актуально.

## Когда использовать

- Срок `valid_until` для ADR истёк, но ежеквартальный архитектурный обзор подтвердил, что решение всё ещё действует - продлите срок действия, указав причину со ссылкой на обзор.
- PRD стал просроченным во время медленного спринта, но требования не изменились и всё ещё точны.
- Окно измерения EvidencePack истекло, но повторный запуск того же бенчмарка дал эквивалентные результаты.
- RefreshReport пришёл к выводу «изменения не требуются», и вы хотите, чтобы исходный артефакт отражал этот результат.

## Когда НЕ использовать

- Решение фактически изменилось - создайте черновик преемника и используйте [`forgeplan supersede`](/docs/cli/supersede/) вместо этого.
- Вы хотите переоценить проблему с нуля - используйте [`forgeplan reopen`](/docs/cli/reopen/), чтобы отменить старый артефакт и начать новый черновик.
- Артефакт больше не актуален вообще - используйте [`forgeplan deprecate`](/docs/cli/deprecate/).
- Артефакт в черновике. Используйте [`forgeplan activate`](/ru/docs/cli/activate/), чтобы пройти проверки активации.

## Использование

```text
forgeplan renew --reason <REASON> --until <UNTIL> <ID>
```

## Аргументы

```text
  <ID>  Идентификатор артефакта
```

## Опции

```text
      --reason <REASON>  Причина продления
      --until <UNTIL>    Новая дата valid_until (YYYY-MM-DD)
  -h, --help             Вывести справку
  -V, --version          Вывести версию
```

## Примеры

Даты ниже иллюстративны. Выберите срок по результатам реальной проверки; эти примеры не подтверждают актуальность перечисленных артефактов.

### Пример 1: Продление ADR после архитектурного обзора

```bash
forgeplan renew ADR-001 --reason "still valid after Q2 architecture review, no changes" --until 2026-10-01
```

Канонический вариант использования: обзор подтвердил, что решение остаётся в силе, поэтому продлите срок действия и зафиксируйте доказательства этого обзора в причине.

### Пример 2: Найти и продлить все просроченные артефакты, которые вы хотите сохранить

```bash
forgeplan stale
forgeplan renew PRD-004 --reason "requirements unchanged, confirmed with product" --until 2026-12-31
forgeplan renew RFC-006 --reason "implementation phases still on track" --until 2026-09-15
```

`forgeplan stale` показывает истёкшие сроки. Перед продлением проверьте и актуальность решения, и сохранённый статус.

### Пример 3: Краткосрочное продление, пока готовится последующий документ

```bash
forgeplan renew ADR-007 --reason "temporary extension until RFC-018 is ratified" --until 2026-05-01
```

Полезный промежуточный шаг, когда вы знаете, что замена готовится, но текущее решение должно оставаться авторитетным тем временем.

## Как это вписывается в рабочий процесс

Продление относится к поддержке решений рядом с циклом `Shape → Validate → Code → Evidence → Activate`. Диагностика истёкшего `valid_until` не означает автоматической смены сохранённого статуса. После проверки можно продлить, заместить, вывести из использования или переоткрыть решение. `renew` меняет не только метаданные: причина попадает в раздел Renewal тела.

## Распространённые ошибки

| Ошибка | Причина | Исправление |
|---|---|---|
| Переход в `active` отклонён | У артефакта нет сохранённого статуса `stale` | Проверьте сохранённый статус: истечение срока не меняет его автоматически |
| `Invalid date format` | Дата не соответствует `YYYY-MM-DD` | Используйте ISO-формат; обработчик проверяет формат, но не требует будущую дату |

## См. также

- [`forgeplan stale`](/docs/cli/stale/) - список артефактов с истёкшим сроком `valid_until`
- [`forgeplan reopen`](/docs/cli/reopen/) - если решение требует переоценки, а не просто продления
- [`forgeplan deprecate`](/docs/cli/deprecate/) - если решение больше не применимо
- [`forgeplan supersede`](/docs/cli/supersede/) - если замена уже существует
- [`forgeplan health`](/docs/cli/health/) - выявляет просроченные артефакты, требующие внимания
- [Руководство по жизненному циклу v2](/docs/guides/lifecycle-v2/)
- [Методология: Жизненный цикл артефакта](/docs/methodology/lifecycle/)

<!-- forgeplan-runtime:start -->
## Снимок CLI help

Источник: `forgeplan 0.39.6`, `forgeplan renew --help`.

```text
Renew a stale artifact (stale → active) with extended validity

Usage: forgeplan renew [OPTIONS] --reason <REASON> --until <UNTIL> <ID>

Arguments:
  <ID>  Artifact ID

Options:
      --json-version <VERSION>  Select the machine-output wire version
      --reason <REASON>         Reason for renewal
      --until <UNTIL>           New valid_until date (YYYY-MM-DD)
  -h, --help                    Print help
  -V, --version                 Print version
```
<!-- forgeplan-runtime:end -->
