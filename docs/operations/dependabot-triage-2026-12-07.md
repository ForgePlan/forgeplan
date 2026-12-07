# Dependabot перед 0.39.1 — 2026-12-07

Снимок перед выпуском. На дату сверки GitHub показывал 72 открытых
предупреждения в `main`. Ниже указано, что исправлено в зависимостях кандидата,
а не какие предупреждения уже закрыл GitHub.

- Сайт: `website/package-lock.json`, SHA-256 `f2e1c480f4f97d77070cc0a5b42dbd4f5866bfb5b8316fb0b295331ac63437de`.
  Все 70 известных уязвимых диапазонов версий исключены из нового lockfile.
  `npm ci`, `npm run build`, `npm audit --omit=dev` (0), рендер Mermaid на всех
  18 страницах и кодирование с повторным чтением WebP через Sharp прошли локально.
- Rust: `cookie 0.18.3`, `url 2.5.9`, `form_urlencoded 1.2.3`, `pin-project-lite 0.2.19`,
  `serde_json 1.0.157`. Два новых RustSec для `serde_json`
  ([0649](https://rustsec.org/advisories/RUSTSEC-2026-0649),
  [0650](https://rustsec.org/advisories/RUSTSEC-2026-0650)) появились после сверки Dependabot
  и не входят в её 72 предупреждения. SHA-256 `Cargo.lock` кандидата:
  `6356a6259151348404bb4e4f9f3f79b71f66dbed035d859ba05bb5108d7e575f`.
  `cargo-deny --locked --all-features` прошёл на этом lockfile без новых исключений.
  Проверка не заменяет security CI итогового коммита.
- `lru`: запланировано, целевой выпуск ForgePlan 0.39.2 при наличии совместимой цепочки. Сейчас `lance-index → tantivy 0.24.2 → lru ^0.12`; исправление в `lru >=0.16.3` вне этого диапазона. Пересмотреть после обновления `lance-index` на Tantivy с исправленным диапазоном. Это предложенный план, не принятие риска.

| Alert | Важность | Пакет | Решение |
|---:|---|---|---|
| [#87](https://github.com/ForgePlan/forgeplan/security/dependabot/87) | critical | `astro` | исправлено в локальном патче: `7.4.13` |
| [#45](https://github.com/ForgePlan/forgeplan/security/dependabot/45) | high | `astro` | исправлено в локальном патче: `7.4.13` |
| [#46](https://github.com/ForgePlan/forgeplan/security/dependabot/46) | high | `astro` | исправлено в локальном патче: `7.4.13` |
| [#64](https://github.com/ForgePlan/forgeplan/security/dependabot/64) | high | `sharp` | исправлено в локальном патче: `0.35.6` |
| [#74](https://github.com/ForgePlan/forgeplan/security/dependabot/74) | high | `js-yaml` | исправлено в локальном патче: пакет исключён из lockfile |
| [#78](https://github.com/ForgePlan/forgeplan/security/dependabot/78) | high | `nanoid` | исправлено в локальном патче: `3.3.20` |
| [#80](https://github.com/ForgePlan/forgeplan/security/dependabot/80) | high | `browserslist` | исправлено в локальном патче: `4.29.6` |
| [#81](https://github.com/ForgePlan/forgeplan/security/dependabot/81) | high | `browserslist` | исправлено в локальном патче: `4.29.6` |
| [#82](https://github.com/ForgePlan/forgeplan/security/dependabot/82) | high | `svgo` | исправлено в локальном патче: `4.1.0` |
| [#90](https://github.com/ForgePlan/forgeplan/security/dependabot/90) | high | `smol-toml` | исправлено в локальном патче: `1.9.1` |
| [#91](https://github.com/ForgePlan/forgeplan/security/dependabot/91) | high | `sharp` | исправлено в локальном патче: `0.35.6` |
| [#92](https://github.com/ForgePlan/forgeplan/security/dependabot/92) | high | `js-yaml` | исправлено в локальном патче: пакет исключён из lockfile |
| [#100](https://github.com/ForgePlan/forgeplan/security/dependabot/100) | high | `devalue` | исправлено в локальном патче: `5.9.4, 6.0.4` |
| [#101](https://github.com/ForgePlan/forgeplan/security/dependabot/101) | high | `devalue` | исправлено в локальном патче: `5.9.4, 6.0.4` |
| [#107](https://github.com/ForgePlan/forgeplan/security/dependabot/107) | high | `devalue` | исправлено в локальном патче: `5.9.4, 6.0.4` |
| [#111](https://github.com/ForgePlan/forgeplan/security/dependabot/111) | high | `source-map-js` | исправлено в локальном патче: `1.3.0` |
| [#115](https://github.com/ForgePlan/forgeplan/security/dependabot/115) | high | `sharp` | исправлено в локальном патче: `0.35.6` |
| [#116](https://github.com/ForgePlan/forgeplan/security/dependabot/116) | high | `devalue` | исправлено в локальном патче: `5.9.4, 6.0.4` |
| [#118](https://github.com/ForgePlan/forgeplan/security/dependabot/118) | high | `vite` | исправлено в локальном патче: `7.3.8, 8.4.1` |
| [#130](https://github.com/ForgePlan/forgeplan/security/dependabot/130) | high | `zod` | исправлено в локальном патче: `4.6.7` |
| [#141](https://github.com/ForgePlan/forgeplan/security/dependabot/141) | high | `dompurify` | исправлено в локальном патче: `3.5.1` |
| [#38](https://github.com/ForgePlan/forgeplan/security/dependabot/38) | medium | `dompurify` | исправлено в локальном патче: `3.5.1` |
| [#39](https://github.com/ForgePlan/forgeplan/security/dependabot/39) | medium | `dompurify` | исправлено в локальном патче: `3.5.1` |
| [#41](https://github.com/ForgePlan/forgeplan/security/dependabot/41) | medium | `dompurify` | исправлено в локальном патче: `3.5.1` |
| [#42](https://github.com/ForgePlan/forgeplan/security/dependabot/42) | medium | `dompurify` | исправлено в локальном патче: `3.5.1` |
| [#44](https://github.com/ForgePlan/forgeplan/security/dependabot/44) | medium | `vite` | исправлено в локальном патче: `7.3.8, 8.4.1` |
| [#47](https://github.com/ForgePlan/forgeplan/security/dependabot/47) | medium | `astro` | исправлено в локальном патче: `7.4.13` |
| [#48](https://github.com/ForgePlan/forgeplan/security/dependabot/48) | medium | `vite` | исправлено в локальном патче: `7.3.8, 8.4.1` |
| [#49](https://github.com/ForgePlan/forgeplan/security/dependabot/49) | medium | `dompurify` | исправлено в локальном патче: `3.5.1` |
| [#55](https://github.com/ForgePlan/forgeplan/security/dependabot/55) | medium | `@astrojs/rss` | исправлено в локальном патче: `4.0.20` |
| [#56](https://github.com/ForgePlan/forgeplan/security/dependabot/56) | medium | `astro` | исправлено в локальном патче: `7.4.13` |
| [#60](https://github.com/ForgePlan/forgeplan/security/dependabot/60) | medium | `astro` | исправлено в локальном патче: `7.4.13` |
| [#68](https://github.com/ForgePlan/forgeplan/security/dependabot/68) | medium | `mermaid` | исправлено в локальном патче: `12.4.1` |
| [#69](https://github.com/ForgePlan/forgeplan/security/dependabot/69) | medium | `mermaid` | исправлено в локальном патче: `12.4.1` |
| [#70](https://github.com/ForgePlan/forgeplan/security/dependabot/70) | medium | `mermaid` | исправлено в локальном патче: `12.4.1` |
| [#71](https://github.com/ForgePlan/forgeplan/security/dependabot/71) | medium | `mermaid` | исправлено в локальном патче: `12.4.1` |
| [#73](https://github.com/ForgePlan/forgeplan/security/dependabot/73) | medium | `dompurify` | исправлено в локальном патче: `3.5.1` |
| [#83](https://github.com/ForgePlan/forgeplan/security/dependabot/83) | medium | `svgo` | исправлено в локальном патче: `4.1.0` |
| [#86](https://github.com/ForgePlan/forgeplan/security/dependabot/86) | medium | `astro` | исправлено в локальном патче: `7.4.13` |
| [#88](https://github.com/ForgePlan/forgeplan/security/dependabot/88) | medium | `baseline-browser-mapping` | исправлено в локальном патче: `2.11.42` |
| [#99](https://github.com/ForgePlan/forgeplan/security/dependabot/99) | medium | `devalue` | исправлено в локальном патче: `5.9.4, 6.0.4` |
| [#105](https://github.com/ForgePlan/forgeplan/security/dependabot/105) | medium | `devalue` | исправлено в локальном патче: `5.9.4, 6.0.4` |
| [#108](https://github.com/ForgePlan/forgeplan/security/dependabot/108) | medium | `devalue` | исправлено в локальном патче: `5.9.4, 6.0.4` |
| [#113](https://github.com/ForgePlan/forgeplan/security/dependabot/113) | medium | `smol-toml` | исправлено в локальном патче: `1.9.1` |
| [#117](https://github.com/ForgePlan/forgeplan/security/dependabot/117) | medium | `vite` | исправлено в локальном патче: `7.3.8, 8.4.1` |
| [#119](https://github.com/ForgePlan/forgeplan/security/dependabot/119) | medium | `vite` | исправлено в локальном патче: `7.3.8, 8.4.1` |
| [#120](https://github.com/ForgePlan/forgeplan/security/dependabot/120) | medium | `vite` | исправлено в локальном патче: `7.3.8, 8.4.1` |
| [#123](https://github.com/ForgePlan/forgeplan/security/dependabot/123) | medium | `astro` | исправлено в локальном патче: `7.4.13` |
| [#133](https://github.com/ForgePlan/forgeplan/security/dependabot/133) | medium | `astro` | исправлено в локальном патче: `7.4.13` |
| [#136](https://github.com/ForgePlan/forgeplan/security/dependabot/136) | medium | `postcss-selector-parser` | исправлено в локальном патче: `7.2.1` |
| [#137](https://github.com/ForgePlan/forgeplan/security/dependabot/137) | medium | `i18next` | исправлено в локальном патче: `27.2.11` |
| [#139](https://github.com/ForgePlan/forgeplan/security/dependabot/139) | medium | `fast-xml-parser` | исправлено в локальном патче: `5.12.1` |
| [#140](https://github.com/ForgePlan/forgeplan/security/dependabot/140) | medium | `dompurify` | исправлено в локальном патче: `3.5.1` |
| [#35](https://github.com/ForgePlan/forgeplan/security/dependabot/35) | low | `esbuild` | исправлено в локальном патче: `0.28.2` |
| [#37](https://github.com/ForgePlan/forgeplan/security/dependabot/37) | low | `dompurify` | исправлено в локальном патче: `3.5.1` |
| [#40](https://github.com/ForgePlan/forgeplan/security/dependabot/40) | low | `dompurify` | исправлено в локальном патче: `3.5.1` |
| [#43](https://github.com/ForgePlan/forgeplan/security/dependabot/43) | low | `dompurify` | исправлено в локальном патче: `3.5.1` |
| [#51](https://github.com/ForgePlan/forgeplan/security/dependabot/51) | low | `@babel/core` | исправлено в локальном патче: `7.29.17` |
| [#58](https://github.com/ForgePlan/forgeplan/security/dependabot/58) | low | `astro` | исправлено в локальном патче: `7.4.13` |
| [#62](https://github.com/ForgePlan/forgeplan/security/dependabot/62) | low | `dompurify` | исправлено в локальном патче: `3.5.1` |
| [#72](https://github.com/ForgePlan/forgeplan/security/dependabot/72) | low | `mermaid` | исправлено в локальном патче: `12.4.1` |
| [#79](https://github.com/ForgePlan/forgeplan/security/dependabot/79) | low | `postcss-selector-parser` | исправлено в локальном патче: `7.2.1` |
| [#106](https://github.com/ForgePlan/forgeplan/security/dependabot/106) | low | `devalue` | исправлено в локальном патче: `5.9.4, 6.0.4` |
| [#112](https://github.com/ForgePlan/forgeplan/security/dependabot/112) | low | `katex` | исправлено в локальном патче: `0.18.10` |
| [#114](https://github.com/ForgePlan/forgeplan/security/dependabot/114) | low | `dompurify` | исправлено в локальном патче: `3.5.1` |
| [#121](https://github.com/ForgePlan/forgeplan/security/dependabot/121) | low | `vite` | исправлено в локальном патче: `7.3.8, 8.4.1` |
| [#124](https://github.com/ForgePlan/forgeplan/security/dependabot/124) | low | `dompurify` | исправлено в локальном патче: `3.5.1` |
| [#125](https://github.com/ForgePlan/forgeplan/security/dependabot/125) | low | `dompurify` | исправлено в локальном патче: `3.5.1` |
| [#131](https://github.com/ForgePlan/forgeplan/security/dependabot/131) | low | `fast-xml-parser` | исправлено в локальном патче: `5.12.1` |
| [#135](https://github.com/ForgePlan/forgeplan/security/dependabot/135) | low | `astro` | исправлено в локальном патче: `7.4.13` |
| [#138](https://github.com/ForgePlan/forgeplan/security/dependabot/138) | medium | `cookie` | исправлено в подготовленном lockfile: `0.18.3` |
| [#3](https://github.com/ForgePlan/forgeplan/security/dependabot/3) | low | `lru` | запланировано: `>=0.16.3` через совместимую версию Tantivy, цель ForgePlan 0.39.2 |
