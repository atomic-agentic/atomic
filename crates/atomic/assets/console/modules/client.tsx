// SPDX-License-Identifier: Apache-2.0

import { hydrateRoot } from '/modules/vendor/react-dom-client.js';
import App from './App.tsx';
import { adoptKey } from './lib/session.ts';
import { isRoute } from './routes.ts';

const root = document.getElementById('console');
const route = root?.dataset.route;
if (root && route && isRoute(route)) {
  void adoptKey();
  hydrateRoot(root, <App route={route} />);
}
