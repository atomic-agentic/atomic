// SPDX-License-Identifier: Apache-2.0
//
// What the built console must be to be served under atomic's
// Content-Security-Policy (`default-src 'self'`, no 'unsafe-inline'): no
// inline script or style element, no style or event-handler attribute, and
// no URL that names another host. `externalize` moves the inline scripts and
// styles Astro writes into files of their own; `problems` lists what an
// output file still holds that the policy, or the rule against outside
// hosts, would refuse.

import { createHash } from 'node:crypto';

/**
 * Absolute URLs that may appear in the output because nothing fetches them:
 * the XML namespace names React's DOM code compares element namespaces with,
 * and the start of the link React's production build puts in its error
 * messages. Each is matched exactly.
 */
export const NOT_FETCHED = new Set([
  'http://www.w3.org/2000/svg',
  'http://www.w3.org/1998/Math/MathML',
  'http://www.w3.org/1999/xlink',
  'http://www.w3.org/XML/1998/namespace',
  'https://react.dev/errors/',
]);

/** Hosts an absolute URL in the output may name: this machine's loopback. */
const LOOPBACK = new Set(['127.0.0.1', 'localhost', '[::1]']);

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
    if (NOT_FETCHED.has(url)) continue;
    const host = url.replace(/^[^:]+:\/\//, '').split(/[/?#]/)[0].replace(/:\d+$/, '');
    if (/^https?:\/\//i.test(url) && LOOPBACK.has(host.toLowerCase())) continue;
    found.push(`${file}: names another host: ${url}`);
  }
  if (file.endsWith('.css')) {
    for (const [, , target] of text.matchAll(/url\(\s*(["']?)([^"')]*)\1\s*\)/g)) {
      if (!target.startsWith('data:') && !sameOrigin(target)) found.push(`${file}: a stylesheet loads ${target}`);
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
