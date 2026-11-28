// SPDX-License-Identifier: Apache-2.0
//
// Build the console into the atomic binary's assets: Astro's static build,
// then its inline scripts and styles moved into files, then a refusal of any
// output the console's Content-Security-Policy or the rule against outside
// hosts would refuse, then a manifest of what was built from what. CI runs
// this in its pinned Node container and fails when the committed assets
// differ (scripts/check-console-assets.py checks the manifest without Node).

import { createHash } from 'node:crypto';
import { cp, mkdir, readdir, readFile, rm, writeFile } from 'node:fs/promises';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { externalize, problems } from './strict.mjs';

process.env.ASTRO_TELEMETRY_DISABLED = '1';

const here = path.dirname(fileURLToPath(import.meta.url));
const root = path.resolve(here, '..');
const repo = path.resolve(root, '..');
const out = path.join(repo, 'crates/atomic/assets/console');
const manifest = path.join(repo, 'crates/atomic/assets/console-manifest.json');
const licenses = path.join(repo, 'crates/atomic/assets/console-licenses');

/**
 * The npm packages whose code or fonts the built console holds: the island
 * runtime and React renderer, React and its scheduler, rolldown's module
 * helper, and the three fonts. Their versions and licences go into the
 * manifest, for the SBOM, and their licence files beside it.
 */
export const SHIPPED = [
  'astro',
  '@astrojs/react',
  '@astrojs/react-renderer',
  'react',
  'react-dom',
  'scheduler',
  'rolldown',
  '@fontsource-variable/funnel-display',
  '@fontsource-variable/funnel-sans',
  '@fontsource-variable/jetbrains-mono',
];

/** Directories under console/ that are not its source. */
export const NOT_SOURCE = new Set(['node_modules', '.astro', 'dist']);

async function files(dir, skip = new Set()) {
  const found = [];
  for (const entry of await readdir(dir, { withFileTypes: true })) {
    if (skip.has(entry.name)) continue;
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) found.push(...(await files(full)));
    else if (entry.isFile()) found.push(full);
    else throw new Error(`${full} is neither a file nor a directory`);
  }
  return found.sort();
}

function sha256(bytes) {
  return createHash('sha256').update(bytes).digest('hex');
}

function relative(from, file) {
  return path.relative(from, file).split(path.sep).join('/');
}

const dist = path.join(root, 'dist');
await rm(dist, { recursive: true, force: true });
const { build } = await import('astro');
await build({ root, logLevel: 'warn' });
await rm(out, { recursive: true, force: true });
await cp(dist, out, { recursive: true });

const moved = new Map();
for (const file of await files(out)) {
  if (!file.endsWith('.html')) continue;
  const html = await readFile(file, 'utf8');
  const rewritten = externalize(html, (name, text) => moved.set(name, text));
  if (rewritten !== html) await writeFile(file, rewritten);
}
await mkdir(path.join(out, '_astro'), { recursive: true });
for (const [name, text] of moved) await writeFile(path.join(out, '_astro', name), text);

const refused = [];
const assets = {};
for (const file of await files(out)) {
  const name = relative(out, file);
  const bytes = await readFile(file);
  if (!/\.(woff2?|png|jpe?g|gif|webp|ico)$/.test(name)) refused.push(...problems(name, bytes.toString('utf8')));
  assets[name] = sha256(bytes);
}
if (refused.length > 0) {
  console.error(refused.join('\n'));
  throw new Error(`the built console holds ${refused.length} thing(s) its Content-Security-Policy would refuse`);
}

await rm(licenses, { recursive: true, force: true });
await mkdir(licenses);
const shipped = {};
const licenseFiles = {};
for (const name of SHIPPED) {
  const dir = path.join(root, 'node_modules', name);
  const pkg = JSON.parse(await readFile(path.join(dir, 'package.json'), 'utf8'));
  if (typeof pkg.license !== 'string' || pkg.version === undefined) throw new Error(`${name} names no version or licence`);
  const text = await readFile(path.join(dir, (await readdir(dir)).find((file) => /^licen[cs]e(\.md|\.txt)?$/i.test(file)) ?? 'LICENSE'));
  const file = `${name.replace(/^@/, '').replace('/', '-')}-LICENSE.txt`;
  await writeFile(path.join(licenses, file), text);
  shipped[name] = { version: pkg.version, license: pkg.license };
  licenseFiles[file] = sha256(text);
}

const sources = {};
for (const file of await files(root, NOT_SOURCE)) sources[relative(repo, file)] = sha256(await readFile(file));
await writeFile(manifest, `${JSON.stringify({ shipped, sources, assets, licenses: licenseFiles }, null, 2)}\n`);
console.log(`built ${Object.keys(assets).length} console files into ${relative(repo, out)}`);
