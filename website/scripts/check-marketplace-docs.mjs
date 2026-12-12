#!/usr/bin/env node
import { createHash } from 'node:crypto';
import { execFileSync } from 'node:child_process';
import { existsSync, readFileSync, writeFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { dirname, resolve, relative } from 'node:path';

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const REPO_ROOT = resolve(ROOT, '..');
function isTrackedRepoPath(path) {
  try {
    execFileSync('git', ['ls-files', '--error-unmatch', '--', path], { cwd: REPO_ROOT, stdio: 'ignore' });
    return true;
  } catch {
    return false;
  }
}
const DATA = resolve(dirname(fileURLToPath(import.meta.url)), 'data');
const MANIFEST_SOURCE = JSON.parse(readFileSync(resolve(DATA, 'marketplace-source.json'), 'utf8'));
const MANIFEST = JSON.parse(readFileSync(resolve(DATA, MANIFEST_SOURCE.snapshot), 'utf8'));
const HASH_FILE = resolve(DATA, 'marketplace-doc-pair-hashes.json');
const PAIRS = [
  ['src/content/docs/docs/marketplace/overview.md', 'src/content/docs/ru/docs/marketplace/overview.md'],
  ['src/content/docs/docs/marketplace/dev-toolkit.md', 'src/content/docs/ru/docs/marketplace/dev-toolkit.md'],
  ['src/content/docs/docs/getting-started/installation.md', 'src/content/docs/ru/docs/getting-started/installation.md']
];
const SOURCE_LINK_FILES = [
  'public/llms.txt',
  ...PAIRS.flat(),
  'src/content/docs/docs/marketplace/catalog.md',
  'src/content/docs/ru/docs/marketplace/catalog.md'
];
const HISTORICAL_MARKETPLACE_REVISION = 'b4e8a1b9bfaa4c9c44e6f8dc1039e09fa1b193f7';
const CORE_DOCS_BASE = 'https://github.com/ForgePlan/forgeplan/blob/dev/website/';
const MARKETPLACE_BASE = `https://github.com/ForgePlan/marketplace`;
const PINNED_MARKETPLACE_BASE = `${MARKETPLACE_BASE}/blob/${MANIFEST_SOURCE.revision}`;
const CORE_DOC_SOURCE_LINKS = PAIRS.flatMap(([en, ru]) => [en, ru].map(path => `${CORE_DOCS_BASE}${path}`));
const REQUIRED_SOURCE_LINKS = {
  'public/llms.txt': [
    ...CORE_DOC_SOURCE_LINKS,
    `${PINNED_MARKETPLACE_BASE}/.claude-plugin/marketplace.json`,
    `${MARKETPLACE_BASE}/blob/${HISTORICAL_MARKETPLACE_REVISION}/.claude-plugin/marketplace.json`
  ],
  'src/content/docs/docs/marketplace/overview.md': [
    `${CORE_DOCS_BASE}src/content/docs/docs/marketplace/overview.md`,
    `${MARKETPLACE_BASE}/blob/${HISTORICAL_MARKETPLACE_REVISION}/.claude-plugin/marketplace.json`
  ],
  'src/content/docs/ru/docs/marketplace/overview.md': [
    `${CORE_DOCS_BASE}src/content/docs/ru/docs/marketplace/overview.md`,
    `${MARKETPLACE_BASE}/blob/${HISTORICAL_MARKETPLACE_REVISION}/.claude-plugin/marketplace.json`
  ],
  'src/content/docs/docs/marketplace/dev-toolkit.md': [
    `${CORE_DOCS_BASE}src/content/docs/docs/marketplace/dev-toolkit.md`,
    `${MARKETPLACE_BASE}/tree/${HISTORICAL_MARKETPLACE_REVISION}`
  ],
  'src/content/docs/ru/docs/marketplace/dev-toolkit.md': [
    `${CORE_DOCS_BASE}src/content/docs/ru/docs/marketplace/dev-toolkit.md`,
    `${MARKETPLACE_BASE}/tree/${HISTORICAL_MARKETPLACE_REVISION}`
  ],
  'src/content/docs/docs/getting-started/installation.md': [
    `${CORE_DOCS_BASE}src/content/docs/docs/getting-started/installation.md`,
    `${MARKETPLACE_BASE}`
  ],
  'src/content/docs/ru/docs/getting-started/installation.md': [
    `${CORE_DOCS_BASE}src/content/docs/ru/docs/getting-started/installation.md`,
    `${MARKETPLACE_BASE}`
  ],
  'src/content/docs/docs/marketplace/catalog.md': [
    `${PINNED_MARKETPLACE_BASE}/.claude-plugin/marketplace.json`,
    `${MARKETPLACE_BASE}/blob/${MANIFEST_SOURCE.revision}/docs/CROSS-CLI.md#L228-L232`,
    ...MANIFEST.plugins.map(plugin => `${MARKETPLACE_BASE}/tree/${MANIFEST_SOURCE.revision}/plugins/${encodeURIComponent(plugin.name)}`)
  ],
  'src/content/docs/ru/docs/marketplace/catalog.md': [
    `${PINNED_MARKETPLACE_BASE}/.claude-plugin/marketplace.json`,
    `${MARKETPLACE_BASE}/blob/${MANIFEST_SOURCE.revision}/docs/CROSS-CLI.md#L228-L232`,
    ...MANIFEST.plugins.map(plugin => `${MARKETPLACE_BASE}/tree/${MANIFEST_SOURCE.revision}/plugins/${encodeURIComponent(plugin.name)}`)
  ]
};
export function validateRequiredSourceLinks(content, sourcePath) {
  return (REQUIRED_SOURCE_LINKS[sourcePath] ?? [])
    .filter(url => !content.includes(`(${url})`))
    .map(url => `${sourcePath}: missing required full source link: ${url}`);
}

export function validateInstallationExamples(content, sourcePath) {
  const errors = [];
  for (const command of ['/laws-of-ux:ux-law fitts', '/skill:structurizr-c4']) {
    if (!content.includes(command)) errors.push(`${sourcePath}: missing required literal command ${command}`);
  }
  const withoutNamespacedFitts = content.replaceAll('/laws-of-ux:ux-law fitts', '');
  if (/\/ux-law fitts\b/.test(withoutNamespacedFitts)) {
    errors.push(`${sourcePath}: obsolete bare /ux-law fitts command`);
  }
  return errors;
}
const HASH = value => createHash('sha256').update(value, 'utf8').digest('hex');

export function validateSourceLinks(content, sourcePath, manifest = MANIFEST) {
  const errors = [];
  const linkPattern = /\[[^\]]*\]\((https?:\/\/github\.com\/ForgePlan\/(?:forgeplan|marketplace)[^\s)]*)\)/g;
  let match;
  while ((match = linkPattern.exec(content)) !== null) {
    const raw = match[1];
    let url;
    try { url = new URL(raw); } catch { errors.push(`${sourcePath}: malformed source URL ${raw}`); continue; }
    const parts = url.pathname.split('/').filter(Boolean);
    if (parts.some(part => /^(?:Users|home|tmp|private|var|workspace|workspaces|CatalogWork|CoreDocs)$/i.test(decodeURIComponent(part)))) {
      errors.push(`${sourcePath}: source link contains a local checkout prefix: ${raw}`);
      continue;
    }
    const owner = parts.shift();
    const repo = parts.shift();
    if (owner !== 'ForgePlan') {
      errors.push(`${sourcePath}: unexpected source owner in GitHub link: ${raw}`);
      continue;
    }
    if (repo === 'forgeplan') {
      if (parts.length === 0 || (parts.length === 1 && parts[0] === 'releases')) continue;
      const [kind, revision, ...resourceParts] = parts;
      const resource = resourceParts.map(decodeURIComponent).join('/');
      if (kind === 'blob' && resource.startsWith('website/src/content/docs/') && /\.mdx?$/.test(resource)) {
        if (revision !== 'dev') {
          errors.push(`${sourcePath}: ForgePlan/forgeplan documentation links must use the dev branch: ${raw}`);
          continue;
        }
        const pagePath = resolve(REPO_ROOT, resource);
        if (pagePath.startsWith(`${ROOT}/`) && existsSync(pagePath) && isTrackedRepoPath(resource)) continue;
        errors.push(`${sourcePath}: ForgePlan/forgeplan source page is missing or not tracked: ${raw}`);
        continue;
      }
      errors.push(`${sourcePath}: unsupported ForgePlan/forgeplan source path: ${raw}`);
      continue;
    }
    if (repo !== 'marketplace') {
      errors.push(`${sourcePath}: unexpected ForgePlan repository in source link: ${raw}`);
      continue;
    }
    if (parts.length === 0) continue;
    const [kind, revision, ...resource] = parts;
    const resourcePath = resource.join('/');
    const legacyManualPage = revision === HISTORICAL_MARKETPLACE_REVISION &&
      ((sourcePath.endsWith('/marketplace/overview.md') && kind === 'blob' && resourcePath === '.claude-plugin/marketplace.json') ||
       (sourcePath.endsWith('/marketplace/dev-toolkit.md') && kind === 'tree' && resource.length === 0) ||
       (sourcePath === 'public/llms.txt' && kind === 'blob' && resourcePath === '.claude-plugin/marketplace.json'));
    if (!['blob', 'tree'].includes(kind) || !/^[0-9a-f]{40}$/.test(revision ?? '') || resource.length === 0 && kind !== 'tree') {
      errors.push(`${sourcePath}: malformed pinned marketplace source link: ${raw}`);
      continue;
    }
    if (revision !== MANIFEST_SOURCE.revision && !legacyManualPage) {
      errors.push(`${sourcePath}: marketplace link does not use the exact pinned revision ${MANIFEST_SOURCE.revision}: ${raw}`);
      continue;
    }
    if (kind === 'blob' && resourcePath === '.claude-plugin/marketplace.json') continue;
    if (kind === 'blob' && resourcePath === 'docs/CROSS-CLI.md') continue;
    if (kind === 'tree' && resource.length === 0) continue;
    if (kind === 'tree' && resource[0] === 'plugins' && resource.length === 2) {
      const pluginName = decodeURIComponent(resource[1]);
      if (manifest.plugins.some(plugin => plugin.name === pluginName)) continue;
      errors.push(`${sourcePath}: marketplace link names a plugin absent from pinned manifest: ${raw}`);
      continue;
    }
    errors.push(`${sourcePath}: unsupported marketplace source path: ${raw}`);
  }
  return errors;
}

function currentPairHashes() {
  return Object.fromEntries(PAIRS.map(([en, ru]) => [en, {
    en: HASH(readFileSync(resolve(ROOT, en))),
    ru: HASH(readFileSync(resolve(ROOT, ru)))
  }]));
}

export function checkPairHashes(current, recorded) {
  const errors = [];
  for (const [en, ru] of PAIRS) {
    const prior = recorded?.pairs?.[en];
    if (!prior) {
      errors.push(`missing locale-pair hash record for ${en} ↔ ${ru}`);
      continue;
    }
    if (current[en]?.en !== prior.en) errors.push(`English page changed since paired hash update: ${en}`);
    if (current[en]?.ru !== prior.ru) errors.push(`Russian page changed since paired hash update: ${ru}`);
  }
  return errors;
}

function updatePairHashes(current) {
  let recorded = null;
  if (existsSync(HASH_FILE)) recorded = JSON.parse(readFileSync(HASH_FILE, 'utf8'));
  if (recorded) {
    for (const [en, ru] of PAIRS) {
      const old = recorded.pairs?.[en];
      if (!old) continue;
      const enChanged = current[en].en !== old.en;
      const ruChanged = current[en].ru !== old.ru;
      if (enChanged !== ruChanged) throw new Error(`refusing to update hashes: only one locale changed (${en} ↔ ${ru}); update both translations before refreshing hashes`);
    }
  }
  const next = { algorithm: 'sha256', pairs: current };
  writeFileSync(HASH_FILE, `${JSON.stringify(next, null, 2)}\n`);
  console.log(`[docs] updated ${PAIRS.length} EN/RU pair hashes in ${relative(ROOT, HASH_FILE)}`);
}

function main(args = process.argv.slice(2)) {
  const files = SOURCE_LINK_FILES.map(path => [path, readFileSync(resolve(ROOT, path), 'utf8')]);
  const linkErrors = files.flatMap(([path, text]) => [
    ...validateSourceLinks(text, path),
    ...validateRequiredSourceLinks(text, path),
    ...(path.endsWith('/getting-started/installation.md') ? validateInstallationExamples(text, path) : [])
  ]);
  if (linkErrors.length) throw new Error(linkErrors.join('\n'));
  console.log(`[docs] source links OK across ${files.length} llms/catalog/paired documentation files`);

  const current = currentPairHashes();
  if (args.includes('--update-pair-hashes')) {
    updatePairHashes(current);
    return;
  }
  const recorded = JSON.parse(readFileSync(HASH_FILE, 'utf8'));
  const hashErrors = checkPairHashes(current, recorded);
  if (hashErrors.length) throw new Error(`${hashErrors.join('\n')}\nAfter updating both EN/RU pages, run: node scripts/check-marketplace-docs.mjs --update-pair-hashes`);
  console.log(`[docs] OK ${PAIRS.length} hand-written EN/RU page pairs match their recorded SHA-256 snapshots`);
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  try { main(); } catch (error) { console.error(`[docs] FAIL ${error.message}`); process.exitCode = 1; }
}
