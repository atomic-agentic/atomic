// SPDX-License-Identifier: Apache-2.0

import { renderToString } from '/server/react-dom-server.js';
import App from './App.tsx';
import { isRoute, routes } from './routes.ts';

export function render(path: string): string {
  if (!isRoute(path)) throw new Error('Unknown console route');
  return '<!doctype html>' + renderToString(
    <html lang="en">
      <head>
        <meta charSet="utf-8" />
        <meta name="viewport" content="width=device-width, initial-scale=1" />
        <title>{routes[path].title + ' · Atomic'}</title>
        <link rel="icon" type="image/svg+xml" href="/favicon.svg" />
        <link rel="stylesheet" href="/styles/global.css" />
        <link rel="stylesheet" href="/styles/console.css" />
        <link rel="stylesheet" href="/styles/geometry.css" />
      </head>
      <body>
        <div id="console" data-route={path}><App route={path} /></div>
        <script type="module" src="/modules/client.tsx"></script>
      </body>
    </html>,
  );
}

/** Every shell is independent of project, session and query-string values. */
export function renderPages(): Record<string, string> {
  return Object.fromEntries(Object.keys(routes).map((route) => [route, render(route)]));
}
