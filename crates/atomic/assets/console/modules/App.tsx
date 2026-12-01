// SPDX-License-Identifier: Apache-2.0

import { useEffect, useState } from '/modules/vendor/react.js';
import Nav from './components/Nav.tsx';
import Build from './components/react/Build.tsx';
import Decisions from './components/react/Decisions.tsx';
import Runs from './components/react/Runs.tsx';
import Work from './components/react/Work.tsx';
import { routes, type Route } from './routes.ts';

function Page({ route }: { route: Route }) {
  const page = routes[route];
  const [interactive, setInteractive] = useState(false);
  useEffect(() => setInteractive(true), []);
  const history = route === '/decisions/history/';
  const heading = history ? 'History' : page.title;
  const headingInView = page.screen === 'overview' || page.screen === 'runs' || page.screen === 'timeline';

  return (
    <>
      {(!headingInView || !interactive) && (
        <header className="screen-header">
          <div className="screen-heading">
            {history && <a className="screen-parent" href="/decisions/">Decisions<span aria-hidden="true">/</span></a>}
            <h1>{heading}</h1>
          </div>
          <div className="screen-actions">
            {route === '/decisions/' && <a className="action-secondary" href="/decisions/history/">History</a>}
          </div>
        </header>
      )}
      {interactive ? <Records route={route} /> : (
        <p className="console-panel empty-state" role="status">Reading the project's records…</p>
      )}
    </>
  );
}

function Records({ route }: { route: Route }) {
  const { screen } = routes[route];
  switch (screen) {
    case 'overview':
    case 'runs':
    case 'timeline':
      return <Runs mode={screen} />;
    case 'graph':
    case 'goals':
      return <Work mode={screen} />;
    case 'decisions':
      return <Decisions mode={route === '/decisions/history/' ? 'history' : 'queue'} />;
    case 'atoms':
    case 'evals':
    case 'config':
      return <Build mode={screen} />;
  }
}

export default function App({ route }: { route: Route }) {
  return (
    <>
      <a className="skip-link" href="#workspace">Skip to workspace</a>
      <div className="console-shell">
        <div className="nav-column"><Nav active={routes[route].screen} /></div>
        <main className="console-main" id="workspace"><Page route={route} /></main>
      </div>
    </>
  );
}
