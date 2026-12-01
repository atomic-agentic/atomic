// SPDX-License-Identifier: Apache-2.0
//
// The console's packaged modules and rendered pages must satisfy the
// same-origin Content-Security-Policy without inline scripts or styles.

/**
 * The absolute URLs the built output may hold, each exactly, in the one file
 * it appears in, and
 * why nothing fetches it. Any other absolute URL, or one of these in any
 * other file, is refused.
 */
export const ALLOWED_URLS = [
  { file: /^modules\/vendor\/react-dom-client\.js$/, url: 'http://www.w3.org/2000/svg', reason: 'the SVG namespace name React DOM compares elements with' },
  { file: /^modules\/vendor\/react-dom-client\.js$/, url: 'http://www.w3.org/1998/Math/MathML', reason: 'the MathML namespace name React DOM compares elements with' },
  { file: /^modules\/vendor\/react-dom-client\.js$/, url: 'http://www.w3.org/1999/xlink', reason: 'the XLink namespace name React DOM sets xlink: attributes in' },
  { file: /^modules\/vendor\/react-dom-client\.js$/, url: 'http://www.w3.org/XML/1998/namespace', reason: 'the XML namespace name React DOM sets xml: attributes in' },
  { file: /^modules\/vendor\/react-dom-client\.js$/, url: 'https://react.dev/errors/', reason: 'the start of the link React prints in a production error message' },
  { file: /^(?:modules\/vendor\/(?:react|react-dom)|server\/react-dom-server)\.js$/, url: 'https://react.dev/errors/', reason: 'React production error text' },
  { file: /^favicon\.svg$/, url: 'http://www.w3.org/2000/svg', reason: 'the icon\'s xmlns, the SVG namespace name' },
];

/** Attributes whose value the browser loads or navigates to. */
const URL_ATTRIBUTES = new Set(['href', 'src', 'srcset', 'action', 'formaction', 'poster', 'data', 'xlink:href', 'ping', 'background', 'manifest', 'icon']);

const TAG = /<[a-zA-Z][^\s>/]*(?:\s+[^\s=>/]+(?:\s*=\s*(?:"[^"]*"|'[^']*'|[^\s>]+))?)*\s*\/?>/g;
const ATTRIBUTE = /\s([^\s=>/]+)(?:\s*=\s*("[^"]*"|'[^']*'|[^\s>]+))?/g;
const ABSOLUTE = /[a-zA-Z][a-zA-Z0-9+.-]*:\/\/[^\s"'`<>)\\]*/g;

function unquote(value) {
  if (value === undefined) return '';
  return /^["']/.test(value) ? value.slice(1, -1) : value;
}

/** The attributes of one start tag, names lowercased. */
export function attributes(tag) {
  const body = tag.replace(/^<[^\s>/]+/, '').replace(/\/?>$/, '');
  return [...` ${body}`.matchAll(ATTRIBUTE)].map(([, name, value]) => [name.toLowerCase(), unquote(value)]);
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
