// SPDX-License-Identifier: Apache-2.0
//
// What the built console must be to be served under atomic's
// Content-Security-Policy (`default-src 'self'`, no 'unsafe-inline'): no
// inline script or style element, no style or event-handler attribute, and
// no URL that names another host. `externalize` moves the inline scripts and
// styles Astro writes into files of their own; `problems` lists what an
// output file still holds that the policy, or the rule against outside
// hosts, would refuse: an absolute URL is allowed only as one of
// ALLOWED_URLS, in its file.

import { createHash } from 'node:crypto';

/**
 * The absolute URLs the built output may hold, each exactly, in the one file
 * it appears in (the React DOM chunk by its name before Rollup's hash), and
 * why nothing fetches it. Any other absolute URL, or one of these in any
 * other file, is refused.
 */
export const ALLOWED_URLS = [
  { file: /^_astro\/client\.[A-Za-z0-9_-]+\.js$/, url: 'http://www.w3.org/2000/svg', reason: 'the SVG namespace name React DOM compares elements with' },
  { file: /^_astro\/client\.[A-Za-z0-9_-]+\.js$/, url: 'http://www.w3.org/1998/Math/MathML', reason: 'the MathML namespace name React DOM compares elements with' },
  { file: /^_astro\/client\.[A-Za-z0-9_-]+\.js$/, url: 'http://www.w3.org/1999/xlink', reason: 'the XLink namespace name React DOM sets xlink: attributes in' },
  { file: /^_astro\/client\.[A-Za-z0-9_-]+\.js$/, url: 'http://www.w3.org/XML/1998/namespace', reason: 'the XML namespace name React DOM sets xml: attributes in' },
  { file: /^_astro\/client\.[A-Za-z0-9_-]+\.js$/, url: 'https://react.dev/errors/', reason: 'the start of the link React prints in a production error message' },
  { file: /^favicon\.svg$/, url: 'http://www.w3.org/2000/svg', reason: 'the icon\'s xmlns, the SVG namespace name' },
  { file: /^config\/index\.html$/, url: 'http://127.0.0.1:11434/v1', reason: 'sample configuration text, a loopback model endpoint shown as text' },
];

/** Attributes whose value the browser loads or navigates to. */
const URL_ATTRIBUTES = new Set(['href', 'src', 'srcset', 'action', 'formaction', 'poster', 'data', 'xlink:href', 'ping', 'background', 'manifest', 'icon']);

const TAG = /<[a-zA-Z][^\s>/]*(?:\s+[^\s=>/]+(?:\s*=\s*(?:"[^"]*"|'[^']*'|[^\s>]+))?)*\s*\/?>/g;
const ATTRIBUTE = /\s([^\s=>/]+)(?:\s*=\s*("[^"]*"|'[^']*'|[^\s>]+))?/g;
const ABSOLUTE = /[a-zA-Z][a-zA-Z0-9+.-]*:\/\/[^\s"'`<>)\\]*/g;

function digest(text) {
  return createHash('sha256').update(text).digest('hex').slice(0, 16);
}

function unquote(value) {
  if (value === undefined) return '';
  return /^["']/.test(value) ? value.slice(1, -1) : value;
}

/** The attributes of one start tag, names lowercased. */
export function attributes(tag) {
  const body = tag.replace(/^<[^\s>/]+/, '').replace(/\/?>$/, '');
  return [...` ${body}`.matchAll(ATTRIBUTE)].map(([, name, value]) => [name.toLowerCase(), unquote(value)]);
}

/**
 * `html` with each inline `<script>` and `<style>` element replaced by a
 * reference to a file under `/_astro/`, named by its content's digest.
 * `write(name, text)` is given each file's name and contents.
 */
export function externalize(html, write) {
  const scripts = html.replace(/<script\b([^>]*)>([\s\S]*?)<\/script>/gi, (whole, attrs, body) => {
    if (/\ssrc\s*=/i.test(attrs)) return whole;
    const type = attributes(`<script${attrs}>`).find(([name]) => name === 'type')?.[1] ?? '';
    if (type !== '' && type !== 'module') throw new Error(`an inline script of type ${JSON.stringify(type)} cannot be moved to a file`);
    const name = `inline.${digest(body)}.js`;
    write(name, body);
    return `<script${attrs} src="/_astro/${name}"></script>`;
  });
  return scripts.replace(/<style\b([^>]*)>([\s\S]*?)<\/style>/gi, (whole, attrs, body) => {
    if (attrs.trim() !== '') throw new Error(`an inline style with attributes (${attrs.trim()}) cannot be moved to a file`);
    const name = `inline.${digest(body)}.css`;
    write(name, body);
    return `<link rel="stylesheet" href="/_astro/${name}">`;
  });
}

/** Whether a URL-valued attribute's value stays on the console's own origin. */
function sameOrigin(value) {
  for (const candidate of value.split(',').map((part) => part.trim().split(/\s+/)[0] ?? '')) {
    if (candidate.startsWith('//') || candidate.startsWith('\\')) return false;
    if (/^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(candidate)) return false;
  }
  return true;
}

/** What `text`, the output file `file`, holds that the console may not serve. */
export function problems(file, text) {
  const found = [];
  for (const url of text.match(ABSOLUTE) ?? []) {
    if (ALLOWED_URLS.some((allowed) => allowed.url === url && allowed.file.test(file))) continue;
    found.push(`${file}: names another host: ${url}`);
  }
  if (file.endsWith('.css')) {
    for (const [, , target] of text.matchAll(/url\(\s*(["']?)([^"')]*)\1\s*\)/g)) {
      if (/^\s*data:/i.test(target)) found.push(`${file}: a stylesheet loads a data: URL, which the policy blocks`);
      else if (!sameOrigin(target)) found.push(`${file}: a stylesheet loads ${target}`);
    }
    if (/@import\b/.test(text)) found.push(`${file}: a stylesheet imports another`);
  }
  if (!file.endsWith('.html')) return found;
  for (const tag of text.match(TAG) ?? []) {
    const name = tag.slice(1).split(/[\s>/]/)[0].toLowerCase();
    const attrs = attributes(tag);
    if (name === 'script' && !attrs.some(([attr]) => attr === 'src')) found.push(`${file}: an inline script`);
    if (name === 'style') found.push(`${file}: an inline style element`);
    for (const [attr, value] of attrs) {
      if (attr === 'style') found.push(`${file}: a style attribute on <${name}>`);
      if (attr.startsWith('on')) found.push(`${file}: an event-handler attribute ${attr} on <${name}>`);
      if (URL_ATTRIBUTES.has(attr) && !sameOrigin(value)) found.push(`${file}: <${name} ${attr}> leaves the console: ${value}`);
      if (/^\s*javascript:/i.test(value)) found.push(`${file}: a javascript: URL on <${name}>`);
    }
  }
  return found;
}
