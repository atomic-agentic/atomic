// SPDX-License-Identifier: Apache-2.0
//
// The console's session on the page. Opening a link atomic printed sets the
// session's cookie and redirects to `/#k=<key>`: the page key, in a fragment
// no browser sends to any server. The page moves it into this tab's session
// storage, which only pages of the console's own origin, its port included,
// can read, takes it out of the address bar, and sends it with every request
// to the console's API, which refuses one without it. A server on another
// port of 127.0.0.1 receives the cookie but never the key. A browser records
// the address in its history before the page can take the key out of it, so
// the page at once exchanges that key for a new one, which never was in an
// address, and the recorded one opens nothing from then on.

const STORED = 'atomic.console.key';
/** Set once the key the link's address carried has been exchanged. */
const ROTATED = 'atomic.console.key.rotated';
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

function store(key: string, rotated: boolean): void {
  try {
    window.sessionStorage.setItem(STORED, key);
    if (rotated) window.sessionStorage.setItem(ROTATED, 'yes');
    else window.sessionStorage.removeItem(ROTATED);
  } catch {
    // Storage refused: the page has no key, and the API answers it nothing.
  }
}

function isRotated(): boolean {
  try {
    return window.sessionStorage.getItem(ROTATED) === 'yes';
  } catch {
    return false;
  }
}

let rotating: Promise<void> | null = null;

/**
 * Move a page key the address carries into session storage, take it out of
 * the address bar, and exchange it for a new one, so the key the browser
 * recorded with the address opens nothing. Until that exchange succeeds the
 * API answers only the session itself and the exchange, so every request
 * waits for it and, if it failed, tries it again first. Without storage,
 * nothing is kept.
 */
export function adoptKey(): Promise<void> {
  const fromAddress = keyFromFragment(window.location.hash);
  if (fromAddress !== null) {
    store(fromAddress, false);
    window.history.replaceState(null, '', window.location.pathname + window.location.search);
  }
  const key = storedKey();
  if (key === null || isRotated()) return Promise.resolve();
  if (rotating === null) {
    rotating = rotate(key)
      .catch(() => {})
      .finally(() => {
        rotating = null;
      });
  }
  return rotating;
}

/** Exchange the page key `key` for a new one, and keep that. */
async function rotate(key: string): Promise<void> {
  const session = await send('/api/v0/session', key);
  const csrf = (session.body as { csrf?: unknown } | null)?.csrf;
  if (session.status !== 200 || typeof csrf !== 'string') return;
  const rotated = await send('/api/v0/session/key', key, { body: {}, csrf });
  const fresh = (rotated.body as { key?: unknown } | null)?.key;
  if (rotated.status === 200 && typeof fresh === 'string' && /^[0-9a-f]{64}$/.test(fresh)) store(fresh, true);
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
  if (!ownApiPath(path)) throw new Error(`${path} is not the console's own API`);
  await adoptKey();
  const key = storedKey();
  if (key === null) return { status: 401, body: { error: { kind: 'console.no_session' } } };
  return send(path, key, write);
}

async function send(path: string, key: string, write?: { body: unknown; csrf: string }): Promise<Answer> {
  if (!ownApiPath(path)) throw new Error(`${path} is not the console's own API`);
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
