#!/usr/bin/env node
import { createHash } from 'node:crypto';
import { readFileSync, writeFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { dirname, resolve } from 'node:path';

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const DATA = resolve(dirname(fileURLToPath(import.meta.url)), 'data');
const SOURCE = JSON.parse(readFileSync(resolve(DATA, 'marketplace-source.json'), 'utf8'));
const SNAPSHOT = resolve(DATA, SOURCE.snapshot);
const MANIFEST_PATH = SNAPSHOT;
const TRANSLATIONS_PATH = resolve(DATA, 'marketplace-descriptions.ru.json');
const EN_PATH = resolve(ROOT, 'src/content/docs/docs/marketplace/catalog.md');
const RU_PATH = resolve(ROOT, 'src/content/docs/ru/docs/marketplace/catalog.md');
const REPOSITORY_URL = `https://github.com/${SOURCE.repository}`;
const sha256 = value => createHash('sha256').update(value, 'utf8').digest('hex');
const CROSS_CLI_URL = `${REPOSITORY_URL}/blob/${SOURCE.revision}/docs/CROSS-CLI.md#L228-L232`;

export function validateManifest(manifest, source = SOURCE) {
  const errors = [];
  if (!/^[0-9a-f]{40}$/.test(source.revision ?? '')) errors.push('pinned source revision must be a full lowercase Git SHA');
  if (!manifest || manifest.name !== 'ForgePlan-marketplace') errors.push('unexpected marketplace name');
  if (typeof manifest?.metadata?.version !== 'string' || !/^\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?$/.test(manifest.metadata.version)) errors.push('marketplace version is missing or invalid');
  if (source.marketplaceVersion && manifest?.metadata?.version !== source.marketplaceVersion) errors.push('marketplace version does not match pinned source metadata');
  if (source.snapshotSha256 && sha256(readFileSync(SNAPSHOT)) !== source.snapshotSha256) errors.push('pinned manifest snapshot checksum does not match source metadata');
  if (!Array.isArray(manifest?.plugins) || manifest.plugins.length === 0) errors.push('plugins must be a non-empty array');
  const names = new Set();
  for (const plugin of manifest?.plugins ?? []) {
    if (!plugin || typeof plugin.name !== 'string' || !/^[a-z0-9][a-z0-9-]*$/.test(plugin.name)) errors.push('plugin has invalid name');
    else if (names.has(plugin.name)) errors.push(`duplicate plugin name: ${plugin.name}`);
    else names.add(plugin.name);
    if (typeof plugin?.version !== 'string' || !/^\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?$/.test(plugin.version)) errors.push(`invalid version for ${plugin?.name ?? 'unnamed plugin'}`);
    if (typeof plugin?.description !== 'string' || !plugin.description.trim()) errors.push(`missing description for ${plugin?.name ?? 'unnamed plugin'}`);
    if (typeof plugin?.category !== 'string' || !plugin.category.trim()) errors.push(`missing category for ${plugin?.name ?? 'unnamed plugin'}`);
    if (!Array.isArray(plugin?.targets) || plugin.targets.length === 0 || plugin.targets.some(target => typeof target !== 'string' || !target.trim())) errors.push(`missing client targets for ${plugin?.name ?? 'unnamed plugin'}`);
  }
  return errors;
}

export function validateTranslations(manifest, translations) {
  const errors = [];
  const expectedNames = new Set(manifest.plugins.map(plugin => plugin.name));
  for (const plugin of manifest.plugins) {
    const translation = translations?.[plugin.name];
    if (!translation || typeof translation.description !== 'string' || !translation.description.trim()) {
      errors.push(`missing Russian description for ${plugin.name}`);
    } else if (translation.sourceDescriptionSha256 !== sha256(plugin.description)) {
      errors.push(`Russian description for ${plugin.name} is stale: source English description hash changed`);
    }
  }
  for (const name of Object.keys(translations ?? {})) {
    if (!expectedNames.has(name)) errors.push(`orphan Russian description: ${name}`);
  }
  return errors;
}

function escapeMarkdown(value) {
  return String(value).replaceAll('\\', '\\\\').replaceAll('|', '\\|').replaceAll('\n', ' ').trim();
}

function clientLabel(target) {
  return ({ 'claude-code': 'Claude Code', codex: 'Codex', omp: 'OMP' })[target] ?? target;
}

function clientEvidence(plugin, target, locale) {
  const ru = locale === 'ru';
  const client = clientLabel(target);
  if (target === 'omp' && plugin.name === 'structurizr-c4') {
    const evidence = ru ? `[установка описана в CROSS-CLI.md](${CROSS_CLI_URL})` : `[installation procedure documented in CROSS-CLI.md](${CROSS_CLI_URL})`;
    return `${client}: ${evidence}; runtime support not independently verified`;
  }
  if (target === 'omp') return ru
    ? `${client}: цель указана; установка и выполнение не проверены`
    : `${client}: target declared; installation and runtime support unverified`;
  return ru
    ? `${client}: цель указана; выполнение не проверено`
    : `${client}: target declared; runtime support unverified`;
}

export function renderCatalog(manifest, locale, source = SOURCE, translations = null) {
  if (locale !== 'en' && locale !== 'ru') throw new Error(`unsupported locale: ${locale}`);
  const ru = locale === 'ru';
  const copy = ru ? {
    title: 'Каталог плагинов ForgePlan',
    pageDescription: `Каталог плагинов ForgePlan Marketplace версии ${manifest.metadata.version}: версии, описания и заявленные клиенты.`,
    intro: `Снимок каталога Marketplace версии **${manifest.metadata.version}**, зафиксированный на ревизии [\`${source.revision.slice(0, 7)}\`](${REPOSITORY_URL}/tree/${source.revision}). Данные не обновляются автоматически; генерация повторяется только после явного обновления закреплённого входного манифеста. Цели клиентов взяты из манифеста и сами по себе не подтверждают поддержку или успешную установку.`,
    source: 'Исходный манифест', plugin: 'Плагин', version: 'Версия', category: 'Категория', description: 'Краткое описание', targets: 'Заявленные клиенты и проверка поддержки', install: 'Команда установки', installHeading: 'Установка в Claude Code', installText: 'Выполните команды в Claude Code. Добавьте каталог один раз, затем устанавливайте плагин по имени.'
  } : {
    title: 'ForgePlan Marketplace catalog',
    pageDescription: `ForgePlan Marketplace plugin catalog v${manifest.metadata.version}, with plugin versions, descriptions and declared client targets.`,
    intro: `A snapshot of Marketplace version **${manifest.metadata.version}**, pinned to revision [\`${source.revision.slice(0, 7)}\`](${REPOSITORY_URL}/tree/${source.revision}). It is not refreshed automatically; regenerate only after intentionally updating the pinned manifest input. Client targets come from the manifest and do not by themselves prove support or successful installation.`,
    source: 'Source manifest', plugin: 'Plugin', version: 'Version', category: 'Category', description: 'Short description', targets: 'Declared clients and support verification', install: 'Install command', installHeading: 'Install in Claude Code', installText: 'Run these commands in Claude Code. Add the marketplace once, then install a plugin by name.'
  };
  const rows = [...manifest.plugins]
    .sort((a, b) => a.name.localeCompare(b.name))
    .map(plugin => {
      const pluginUrl = `${REPOSITORY_URL}/tree/${source.revision}/plugins/${encodeURIComponent(plugin.name)}`;
      const command = `/plugin install ${plugin.name}@ForgePlan-marketplace`;
      const description = ru ? translations?.[plugin.name]?.description : plugin.description;
      if (!description) throw new Error(`missing ${locale} description for ${plugin.name}`);
      const targetStatuses = plugin.targets.map(target => clientEvidence(plugin, target, locale)).join('; ');
      return `| [${escapeMarkdown(plugin.name)}](${pluginUrl}) | ${escapeMarkdown(plugin.version)} | ${escapeMarkdown(plugin.category)} | ${escapeMarkdown(description)} | ${escapeMarkdown(targetStatuses)} | \`${command}\` |`;
    });
  return `---\ntitle: ${JSON.stringify(copy.title)}\ndescription: ${JSON.stringify(copy.pageDescription)}\n---\n\n${copy.intro}\n\n[${copy.source}](${REPOSITORY_URL}/blob/${source.revision}/${source.manifest}). ${ru ? 'Плагинов' : 'Plugins'}: ${manifest.plugins.length}.\n\n| ${copy.plugin} | ${copy.version} | ${copy.category} | ${copy.description} | ${copy.targets} | ${copy.install} |\n| --- | --- | --- | --- | --- | --- |\n${rows.join('\n')}\n\n## ${copy.installHeading}\n\n${copy.installText}\n\n\`\`\`text\n/plugin marketplace add ForgePlan/marketplace\n/plugin install <plugin-name>@ForgePlan-marketplace\n\`\`\`\n`;
}

export function checkCatalogPage(content, manifest, locale, source = SOURCE, translations = null) {
  const expected = renderCatalog(manifest, locale, source, translations);
  return content === expected ? [] : [`${locale} catalog differs from pinned manifest output (including client targets, verification status, version, install commands, links, or locale copy)`];
}

export function main(args = process.argv.slice(2)) {
  const manifest = JSON.parse(readFileSync(MANIFEST_PATH, 'utf8'));
  const translations = JSON.parse(readFileSync(TRANSLATIONS_PATH, 'utf8'));
  const errors = [...validateManifest(manifest), ...validateTranslations(manifest, translations)];
  if (errors.length) throw new Error(errors.join('\n'));
  const expected = [[EN_PATH, 'en'], [RU_PATH, 'ru']].map(([path, locale]) => [path, renderCatalog(manifest, locale, SOURCE, translations)]);
  if (args.includes('--check')) {
    const stale = expected.filter(([path, content]) => {
      try { return readFileSync(path, 'utf8') !== content; }
      catch { return true; }
    }).map(([path]) => path);
    if (stale.length) throw new Error(`Generated marketplace catalog is missing or stale:\n${stale.join('\n')}\nRun node scripts/generate-marketplace-catalog.mjs`);
    console.log(`[catalog] OK ${manifest.plugins.length} plugins, marketplace ${manifest.metadata.version}, pinned ${SOURCE.revision.slice(0, 7)} (EN/RU)`);
    return;
  }
  for (const [path, content] of expected) writeFileSync(path, content, 'utf8');
  console.log(`[catalog] generated ${expected.length} locale pages for ${manifest.plugins.length} plugins at ${manifest.metadata.version}`);
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  try { main(); } catch (error) { console.error(`[catalog] FAIL ${error.message}`); process.exitCode = 1; }
}
