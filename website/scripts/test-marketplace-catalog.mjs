import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { dirname, resolve } from 'node:path';
import { checkCatalogPage, renderCatalog, validateManifest, validateTranslations } from './generate-marketplace-catalog.mjs';
import { checkPairHashes, validateInstallationExamples, validateRequiredSourceLinks, validateSourceLinks } from './check-marketplace-docs.mjs';

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const DATA = resolve(dirname(fileURLToPath(import.meta.url)), 'data');
const source = JSON.parse(readFileSync(resolve(DATA, 'marketplace-source.json'), 'utf8'));
const manifest = JSON.parse(readFileSync(resolve(DATA, source.snapshot), 'utf8'));
const translations = JSON.parse(readFileSync(resolve(DATA, 'marketplace-descriptions.ru.json'), 'utf8'));

assert.deepEqual(validateManifest(manifest, source), []);
assert.deepEqual(validateTranslations(manifest, translations), []);
assert.equal(manifest.metadata.version, source.marketplaceVersion);
assert.equal(manifest.plugins.length, 24);

const en = renderCatalog(manifest, 'en', source);
const ru = renderCatalog(manifest, 'ru', source, translations);
const enPageDescription = JSON.parse(en.match(/^description: (.+)$/m)?.[1] ?? 'null');
const ruPageDescription = JSON.parse(ru.match(/^description: (.+)$/m)?.[1] ?? 'null');
assert.ok(enPageDescription.includes(source.marketplaceVersion));
assert.ok(ruPageDescription.includes(source.marketplaceVersion));
assert.notEqual(enPageDescription, 'Short description');
assert.notEqual(ruPageDescription, 'Краткое описание');
assert.ok(en.includes('| Plugin | Version | Category | Short description | Declared clients and support verification | Install command |'));
assert.ok(ru.includes('| Плагин | Версия | Категория | Краткое описание | Заявленные клиенты и проверка поддержки | Команда установки |'));
assert.match(ru, /Плагинов: 24/);
assert.match(ru, /Кросс-сессионная память Hindsight/);
assert.ok(en.includes('Claude Code: target declared; runtime support unverified'));
assert.ok(en.includes('Codex: target declared; runtime support unverified'));
assert.ok(en.includes('OMP: target declared; installation and runtime support unverified'));
assert.ok(en.includes('installation procedure documented in CROSS-CLI.md'));
assert.ok(en.includes(`https://github.com/ForgePlan/marketplace/blob/${source.revision}/.claude-plugin/marketplace.json`));
assert.ok(en.includes(`https://github.com/ForgePlan/marketplace/tree/${source.revision}/plugins/fpl-skills`));
assert.ok(en.includes('`/plugin install fpl-skills@ForgePlan-marketplace`'));
assert.ok(ru.includes('`/plugin install fpl-skills@ForgePlan-marketplace`'));
assert.equal(checkCatalogPage(en, manifest, 'en', source).length, 0);
assert.equal(checkCatalogPage(ru, manifest, 'ru', source, translations).length, 0);
assert.doesNotMatch(en, / +$/m, 'English output must not contain trailing spaces');
assert.doesNotMatch(ru, / +$/m, 'Russian output must not contain trailing spaces');

const sourceUrl = `https://github.com/ForgePlan/marketplace/tree/${source.revision}/plugins/slopocop`;
assert.deepEqual(validateSourceLinks(`[plugin](${sourceUrl})`, 'fixture.md', manifest), []);
assert.ok(validateSourceLinks(`[missing](https://github.com/ForgePlan/marketplace/tree/${source.revision}/plugins/not-a-plugin)`, 'fixture.md', manifest).some(error => error.includes('absent from pinned manifest')));
assert.ok(validateSourceLinks('[local](https://github.com/ForgePlan/forgeplan/blob/5a95f64/Users/user/CatalogWork/file.md)', 'fixture.md', manifest).some(error => error.includes('local checkout prefix')));
const docsSourceUrl = 'https://github.com/ForgePlan/forgeplan/blob/dev/website/src/content/docs/docs/marketplace/overview.md';
assert.deepEqual(validateSourceLinks(`[doc](${docsSourceUrl})`, 'fixture.md', manifest), [], 'tracked website source pages are valid ForgePlan links');
assert.ok(validateSourceLinks('[missing](https://github.com/ForgePlan/forgeplan/blob/dev/website/src/content/docs/docs/marketplace/not-real.md)', 'fixture.md', manifest).some(error => error.includes('missing or not tracked')));
assert.ok(validateSourceLinks('[local](https://github.com/ForgePlan/forgeplan/blob/dev/website/src/content/docs/Users/user/overview.md)', 'fixture.md', manifest).some(error => error.includes('local checkout prefix')));
assert.ok(validateSourceLinks('[doc](https://github.com/ForgePlan/forgeplan/blob/main/website/src/content/docs/docs/marketplace/overview.md)', 'fixture.md', manifest).some(error => error.includes('must use the dev branch')));
assert.ok(validateSourceLinks('[manifest](https://github.com/ForgePlan/marketplace/blob/b4e8a1b9bfaa4c9c44e6f8dc1039e09fa1b193f7/.claude-plugin/marketplace.json)', 'fixture.md', manifest).some(error => error.includes('exact pinned revision')));
const llms = readFileSync(resolve(ROOT, 'public/llms.txt'), 'utf8');
assert.deepEqual(validateRequiredSourceLinks(llms, 'public/llms.txt'), []);
assert.ok(validateRequiredSourceLinks(llms.replace(docsSourceUrl, ''), 'public/llms.txt').some(error => error.includes('missing required full source link')), 'removing an llms source link must fail');
assert.deepEqual(validateRequiredSourceLinks(en, 'src/content/docs/docs/marketplace/catalog.md'), [], 'English catalog retains all pinned full source links');
assert.deepEqual(validateRequiredSourceLinks(ru, 'src/content/docs/ru/docs/marketplace/catalog.md'), [], 'Russian catalog retains all pinned full source links');
for (const path of ['src/content/docs/docs/getting-started/installation.md', 'src/content/docs/ru/docs/getting-started/installation.md']) {
  const page = readFileSync(resolve(ROOT, path), 'utf8');
  assert.deepEqual(validateInstallationExamples(page, path), [], `${path} keeps namespaced verification commands`);
  assert.ok(validateInstallationExamples(page.replaceAll('/laws-of-ux:ux-law fitts', '/ux-law fitts'), path).some(error => error.includes('obsolete bare /ux-law fitts')), `${path} rejects the bare Fitts command`);
  assert.ok(validateRequiredSourceLinks(page, path).length === 0, `${path} keeps required full source links`);
}
const pairs = {
  'src/content/docs/docs/marketplace/overview.md': { en: 'en-overview', ru: 'ru-overview' },
  'src/content/docs/docs/marketplace/dev-toolkit.md': { en: 'en-toolkit', ru: 'ru-toolkit' },
  'src/content/docs/docs/getting-started/installation.md': { en: 'en-install', ru: 'ru-install' }
};
assert.deepEqual(checkPairHashes(pairs, { pairs }), [], 'matching EN/RU hashes pass');
const englishOnlyEdit = { ...pairs, 'src/content/docs/docs/marketplace/overview.md': { en: 'changed-en-overview', ru: 'ru-overview' } };
assert.ok(checkPairHashes(englishOnlyEdit, { pairs }).some(error => error.includes('English page changed')), 'English-only edits must fail paired hash check');

// Negative probes cover version, command, pinned link, client-label, locale-copy and source drift.
assert.equal(checkCatalogPage(en.replace(source.marketplaceVersion, '0.0.0'), manifest, 'en', source).length, 1, 'stale version must fail');
assert.equal(checkCatalogPage(en.replace('/plugin install fpl-skills@ForgePlan-marketplace', '/plugin install fpl-skills@wrong'), manifest, 'en', source).length, 1, 'install-command drift must fail');
const changedClientTarget = { ...manifest, plugins: manifest.plugins.map((plugin, index) => index ? plugin : { ...plugin, targets: ['another-client'] }) };
assert.equal(checkCatalogPage(en, changedClientTarget, 'en', source).length, 1, 'client target drift must fail');
assert.equal(checkCatalogPage(ru.replace('Плагинов: 24', 'Плагинов: 23'), manifest, 'ru', source, translations).length, 1, 'Russian count regression must fail');
assert.equal(checkCatalogPage(ru.replace('Каталог плагинов ForgePlan', 'Plugin catalog'), manifest, 'ru', source, translations).length, 1, 'locale-copy regression must fail');
const changedSource = { ...manifest, plugins: manifest.plugins.map((plugin, index) => index ? plugin : { ...plugin, description: `${plugin.description} revised` }) };
assert.ok(validateTranslations(changedSource, translations).some(error => error.includes('source English description hash changed')), 'changed English source must stale the linked Russian translation');
assert.ok(validateManifest({ ...manifest, plugins: [...manifest.plugins, manifest.plugins[0]] }, source).some(error => error.includes('duplicate plugin name')));
assert.ok(validateManifest({ ...manifest, plugins: manifest.plugins.map((plugin, index) => index ? plugin : { ...plugin, version: 'latest' }) }, source).some(error => error.includes('invalid version')));

console.log(`[catalog-test] PASS ${manifest.plugins.length} entries, per-client status, source-hash-pinned RU copy, link checks and stale-pair detection`);
