// SPDX-License-Identifier: Apache-2.0
//
// Reading the console's API every few seconds with the tab's session, and
// what a screen shows while it cannot: no session, an error, or nothing yet.

import { useEffect, useState } from '/modules/vendor/react.js';
import { api } from '../../lib/session.ts';

const POLL = 5000;

export type Loaded = { state: 'loading' } | { state: 'no-session' } | { state: 'error'; message: string } | { state: 'ready'; value: unknown[] };

function problem(status: number, body: unknown): string {
  const error = (body as { error?: { description?: unknown } } | null)?.error;
  return typeof error?.description === 'string' ? error.description : `the console answered ${status}`;
}

/** The answers to `paths` (null for none), read again every `every` ms. */
export function usePolled(paths: (string | null)[], every = POLL): Loaded {
  const [loaded, setLoaded] = useState<Loaded>({ state: 'loading' });
  const key = paths.join(' ');
  useEffect(() => {
    let live = true;
    const refresh = () => {
      Promise.all(paths.map((path) => (path === null ? Promise.resolve({ status: 200, body: null }) : api(path))))
        .then((answers) => {
          if (!live) return;
          if (answers.some((a) => a.status === 401)) return setLoaded({ state: 'no-session' });
          const failed = answers.find((a) => a.status !== 200);
          if (failed) return setLoaded({ state: 'error', message: problem(failed.status, failed.body) });
          setLoaded({ state: 'ready', value: answers.map((a) => a.body) });
        })
        .catch((e: unknown) => { if (live) setLoaded({ state: 'error', message: String(e) }); });
    };
    refresh();
    const timer = window.setInterval(refresh, every);
    return () => { live = false; window.clearInterval(timer); };
  }, [key, every]);
  return loaded;
}

export function Blocked({ loaded, what }: { loaded: Loaded; what: string }) {
  if (loaded.state === 'no-session') {
    return <p className="console-panel empty-state" role="alert">This tab holds no console session. Open the console with the link atomic printed on its terminal, or run <code>atomic</code> in this project from a terminal for a new one.</p>;
  }
  if (loaded.state === 'error') return <p className="console-panel empty-state" role="alert">The {what} could not be read: {loaded.message}</p>;
  return <p className="console-panel empty-state" role="status">Reading the project's {what}…</p>;
}
