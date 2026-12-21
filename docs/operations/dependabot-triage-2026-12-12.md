# Dependabot перед 0.39.3 — 2026-12-12

Сверка открытых предупреждений для `main`. На дату сверки GitHub показывал четыре предупреждения. Этот отчёт не закрывает предупреждения и не заменяет security CI итогового коммита.

Повторная сверка перед 0.39.3 (2026-12-21): те же четыре предупреждения, новых нет. Целевой выпуск для обновлений — 0.40.0, если совместимые версии зависимостей будут доступны.

| Alert | Важность | Где | Решение |
|---|---|---|---|
| [#3](https://github.com/ForgePlan/forgeplan/security/dependabot/3) | low | Rust: `lru 0.12.5` | Запланировано. Поставить исправленный `lru` через поддерживаемую связку Lance/Tantivy и проверить чтение существующих индексов, миграцию и поиск. |
| [#142](https://github.com/ForgePlan/forgeplan/security/dependabot/142), [#143](https://github.com/ForgePlan/forgeplan/security/dependabot/143), [#144](https://github.com/ForgePlan/forgeplan/security/dependabot/144) | medium | Сайт: `css-what 7.0.0` | Запланировано. После выхода совместимой цепочки пересобрать lockfile сайта, прогнать `npm audit`, сборку и проверить SVG на уже опубликованных страницах. |

- **Rust.** [Lance 4.0.0](https://github.com/lance-format/lance/blob/v4.0.0/Cargo.toml) требует Tantivy `^0.24.1`. Последний релиз этой ветки, [Tantivy 0.24.2](https://github.com/quickwit-oss/tantivy/blob/0.24.2/Cargo.toml), требует `lru ^0.12.0`. Исправление доступно с `lru 0.16.3`, вне допустимого диапазона. Самостоятельное обновление lockfile не исправляет предупреждение.
- **Сайт.** Astro подтягивает `svgo ^4.1.0`. Опубликованный [SVGO 4.1.0](https://github.com/svg/svgo/blob/v4.1.0/package.json) требует `css-select ^6.0.0` и `css-what ^7.0.0`; установленный `css-select 6.0.0` тоже требует `css-what ^7.0.0`. Исправление доступно с `css-what 8.1.0`. Не подменяем несовместимый major через `overrides`. Пересмотреть, когда совместимый с Astro релиз SVGO перейдёт на `css-what ^8` и совместимый `css-select`, либо Astro заменит эту цепочку.
