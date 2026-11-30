// SPDX-License-Identifier: Apache-2.0
//
// The console's session on the page. Opening a link atomic printed sets the
// session's cookie and redirects to `/#k=<key>`: the page key, in a fragment
// no browser sends to any server. The page moves it into this tab's session
// storage, which only pages of the console's own origin, its port included,
// can read, takes it out of the address and history, and sends it with every
// request to the console's API, which refuses one without it. A server on
// another port of 127.0.0.1 receives the cookie but never the key.

const STORED = 'atomic.console.key';
const KEY_HEADER = 'X-Atomic-Key';
const CSRF_HEADER = 'X-Atomic-Csrf';

/** The page key in a location's fragment, `#k=<64 hex digits>`, or null. */
export function keyFromFragment(hash: string): string | null {
  const found = /^#k=([0-9a-f]{64})$/.exec(hash);
  return found ? found[1] : null;
}

/** Whether `path` is one of the console's own API paths, and nothing else. */
export function ownApiPath(path: string): boolean {
  return /^\/api\/v0\/[A-Za-z0-9._~%/?=&+-]*$/.test(path) && !path.startsWith('//');
}

/**
 * Move a page key the address carries into session storage, and take it out
 * of the address bar and the tab's history. Without storage, nothing is kept.
 */
export function adoptKey(): void {
  const key = keyFromFragment(window.location.hash);
  if (key === null) return;
  try {
    window.sessionStorage.setItem(STORED, key);
  } catch {
    // Storage refused: the page has no key, and the API answers it nothing.
  }
  window.history.replaceState(null, '', window.location.pathname + window.location.search);
}

function storedKey(): string | null {
  try {
    return window.sessionStorage.getItem(STORED);
  } catch {
    return null;
  }
}

export interface Answer {
  status: number;
  body: unknown;
}

/**
 * Ask the console's API, at `path` on this page's own origin only, with the
 * session's cookie and page key; a write also with the session's CSRF token.
 * A path that is not the console's own API is refused before anything is
 * sent, so the key never leaves for another host.
 */
export async function api(path: string, write?: { body: unknown; csrf: string }): Promise<Answer> {
  adoptKey();
  if (!ownApiPath(path)) throw new Error(`${path} is not the console's own API`);
  const key = storedKey();
  if (key === null) return { status: 401, body: { error: { kind: 'console.no_session' } } };
  const headers: Record<string, string> = { [KEY_HEADER]: key };
  if (write) {
    headers[CSRF_HEADER] = write.csrf;
    headers['Content-Type'] = 'application/json';
  }
  const response = await fetch(path, {
    method: write ? 'POST' : 'GET',
    headers,
    body: write ? JSON.stringify(write.body) : undefined,
    credentials: 'same-origin',
    cache: 'no-store',
    redirect: 'error',
    referrerPolicy: 'no-referrer',
  });
  let body: unknown = null;
  try {
    body = await response.json();
  } catch {
    body = null;
  }
  return { status: response.status, body };
}
