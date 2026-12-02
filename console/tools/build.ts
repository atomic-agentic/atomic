// SPDX-License-Identifier: Apache-2.0

// Package individual source and dependency modules for the embedded console.
import { createHash } from 'node:crypto';
import { copyFile, mkdir, readFile, readdir, rm, writeFile } from 'node:fs/promises';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { problems } from './strict.mjs';
import { routes } from '../src/routes.ts';
import { renderPages } from '../src/server.tsx';

const root = fileURLToPath(new URL('../', import.meta.url));
const repo = path.resolve(root, '..');
const assets = path.join(repo, 'crates/atomic/assets');
const output = path.join(assets, 'console');
const licenses = path.join(assets, 'console-licenses');
const packages = path.join(root, 'node_modules');
const fontPackages = ['funnel-display', 'funnel-sans', 'jetbrains-mono'].map((name) => '@fontsource-variable/' + name);

async function files(dir: string, skip: ReadonlySet<string> = new Set()): Promise<string[]> {
  const found: string[] = [];
  for (const entry of await readdir(dir, { withFileTypes: true })) {
    if (skip.has(entry.name)) continue;
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) found.push(...await files(full, skip));
    else if (entry.isFile()) found.push(full);
    else throw new Error(`${full} is neither a file nor a directory`);
  }
  return found.sort();
}

function relative(from: string, file: string): string {
  return path.relative(from, file).split(path.sep).join('/');
}

async function write(name: string, contents: string | Uint8Array) {
  const dest = path.join(output, name);
  await mkdir(path.dirname(dest), { recursive: true });
  await writeFile(dest, contents);
}

async function module(
  pkg: string,
  source: string,
  dest: string,
  imports: Record<string, string>,
  named: string[] = [],
) {
  const body = await readFile(path.join(packages, pkg, 'cjs', source + '.production.js'), 'utf8');
  const seen = new Set([...body.matchAll(/\brequire\(["']([^"']+)["']\)/g)].map((match) => match[1]));
  const entries = Object.entries(imports);
  if (seen.size !== entries.length || entries.some(([name]) => !seen.has(name))) {
    throw new Error(`${source} imports ${[...seen].join(', ')}`);
  }
  const declarations = entries.map(([, url], index) => `import dep${index} from ${JSON.stringify(url)};`);
  const cases = entries.map(([name], index) => `case ${JSON.stringify(name)}: return dep${index};`);
  const require = entries.length === 0 ? '' :
    `function require(name) { switch (name) { ${cases.join(' ')} default: throw new Error(name); } }\n`;
  const exports = named.length === 0 ? '' : `export const { ${named.join(', ')} } = exports;\n`;
  await write(dest, `${declarations.join('\n')}\nconst exports = {};\n${require}${body}\nexport default exports;\n${exports}`);
}

async function inventory(dir: string, base: string, skip?: Set<string>) {
  const entries = [];
  for (const file of await files(dir, skip)) {
    const bytes = await readFile(file);
    entries.push([relative(base, file), createHash('sha256').update(bytes).digest('hex')]);
  }
  return Object.fromEntries(entries);
}

await rm(output, { recursive: true, force: true });
await rm(licenses, { recursive: true, force: true });
await mkdir(licenses, { recursive: true });

const react = '/modules/vendor/react.js';
const reactDom = '/modules/vendor/react-dom.js';
await module('react', 'react', 'modules/vendor/react.js', {}, ['useEffect', 'useRef', 'useState']);
await module('react', 'react-jsx-runtime', 'modules/vendor/react/jsx-runtime.js', {}, ['jsx', 'jsxs', 'Fragment']);
await module('scheduler', 'scheduler', 'modules/vendor/scheduler.js', {});
await module('react-dom', 'react-dom', 'modules/vendor/react-dom.js', { react });
await module('react-dom', 'react-dom-client', 'modules/vendor/react-dom-client.js', {
  react, 'react-dom': reactDom, scheduler: '/modules/vendor/scheduler.js',
}, ['hydrateRoot']);
await module('react-dom', 'react-dom-server-legacy.browser', 'server/react-dom-server.js', {
  react, 'react-dom': reactDom,
}, ['renderToString']);

const src = path.join(root, 'src');
const firstParty = ['App.tsx', 'client.tsx', 'routes.ts', 'data/navigation.ts', 'components/Nav.tsx'];
for (const dir of ['components/react', 'lib']) {
  for (const file of await files(path.join(src, dir))) {
    if (/\.tsx?$/.test(file) && !file.endsWith('/run-view.ts')) firstParty.push(relative(src, file));
  }
}
for (const name of firstParty) await write('modules/' + name, await readFile(path.join(src, name)));
await write('server/routes.json', JSON.stringify(Object.keys(routes)) + '\n');
await write('server/server.tsx', await readFile(path.join(src, 'server.tsx')));
await write('favicon.svg', await readFile(path.join(root, 'public/favicon.svg')));
await write('fonts/inter-latin.woff2', await readFile(path.join(root, 'public/fonts/inter-latin.woff2')));
await copyFile(path.join(root, 'public/licenses/Inter-LICENSE.txt'), path.join(licenses, 'Inter-LICENSE.txt'));

const fonts = [];
for (const font of fontPackages) {
  const dir = path.join(packages, font);
  const css = await readFile(path.join(dir, 'index.css'), 'utf8');
  const sources = [...new Set([...css.matchAll(/url\(\.\/files\/([a-z0-9-]+\.woff2)\)/g)].map((match) => match[1]))];
  if (sources.length === 0) throw new Error(`${font} has no WOFF2 sources`);
  for (const file of sources) await write('fonts/' + file, await readFile(path.join(dir, 'files', file)));
  fonts.push(css.replaceAll('url(./files/', 'url(/fonts/'));
}
for (const name of ['global.css', 'console.css', 'geometry.css']) {
  const css = await readFile(path.join(src, 'styles', name), 'utf8');
  await write('styles/' + name, name === 'global.css' ? fonts.join('\n') + '\n' + css : css);
}

const refused = [];
for (const file of await files(output)) {
  const name = relative(output, file);
  if (!name.endsWith('.woff2')) refused.push(...problems(name, await readFile(file, 'utf8')));
}
for (const [route, html] of Object.entries(renderPages())) {
  const page = route === '/' ? 'index.html' : route.replace(/^\//, '') + 'index.html';
  refused.push(...problems(page, html));
}
if (refused.length > 0) throw new Error(refused.join('\n'));

const shipped: Record<string, { version: string; license: string }> = {};
for (const name of [...fontPackages, 'react', 'react-dom', 'scheduler']) {
  const dir = path.join(packages, name);
  const { version, license } = JSON.parse(await readFile(path.join(dir, 'package.json'), 'utf8'));
  if (typeof version !== 'string' || typeof license !== 'string') throw new Error(`${name} has no version or licence`);
  await copyFile(path.join(dir, 'LICENSE'), path.join(licenses, name.replace(/^@/, '').replace('/', '-') + '-LICENSE.txt'));
  shipped[name] = { version, license };
}
const manifest = {
  shipped,
  sources: await inventory(root, repo, new Set(['node_modules'])),
  assets: await inventory(output, output),
  licenses: await inventory(licenses, licenses),
};
await writeFile(path.join(assets, 'console-manifest.json'), JSON.stringify(manifest, null, 2) + '\n');
console.log(`Packaged ${Object.keys(manifest.assets).length} console files.`);
