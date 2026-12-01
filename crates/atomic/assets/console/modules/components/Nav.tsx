// SPDX-License-Identifier: Apache-2.0

import { useEffect, useState } from '/modules/vendor/react.js';
import { primary, secondary, type Screen } from '../data/navigation.ts';
import { api } from '../lib/session.ts';

export default function Nav({ active }: { active: Screen }) {
  const [collapsed, setCollapsed] = useState<boolean | null>(null);
  const [waiting, setWaiting] = useState(0);

  useEffect(() => {
    setCollapsed(true);
    let live = true;
    Promise.all([api('/api/v0/gates'), api('/api/v0/parks')])
      .then(([gates, parks]) => {
        if (
          live && gates.status === 200 && parks.status === 200 &&
          Array.isArray(gates.body) && Array.isArray(parks.body)
        ) {
          setWaiting(gates.body.length + parks.body.length);
        }
      })
      .catch(() => {});
    return () => { live = false; };
  }, []);

  const link = ({ id, href, label }: typeof primary[number]) => (
    <a href={href} className="nav-link" aria-current={id === active ? 'page' : undefined} key={id}>
      {label}
      {id === 'decisions' && waiting > 0 && <span className="nav-count" data-waiting-count>{waiting}</span>}
    </a>
  );

  return (
    <nav aria-label="Console" className="console-nav" data-console-nav data-collapsed={collapsed || undefined}>
      <div className="nav-top">
        <a href="/" aria-label="Atomal console home" className="brand">
          <svg width="22" height="22" aria-hidden="true" viewBox="0 0 22 22">
            <circle cx="11" cy="11" r="3.2" fill="currentColor" />
            <ellipse cx="11" cy="11" rx="9.5" ry="4" fill="none" stroke="currentColor" strokeWidth="1.4" />
            <ellipse cx="11" cy="11" rx="9.5" ry="4" fill="none" stroke="currentColor" strokeWidth="1.4" transform="rotate(60 11 11)" />
          </svg>
          <span className="wordmark">Atomal</span>
        </a>
        <button type="button" className="nav-toggle" aria-expanded={!collapsed} aria-controls="console-menu"
          hidden={collapsed === null} onClick={() => setCollapsed(!collapsed)}>Menu</button>
      </div>
      <div id="console-menu" className="nav-menu">
        <div className="nav-pages">
          {primary.map(link)}
          <details className="nav-more" data-current={secondary.some((item) => item.id === active) || undefined}>
            <summary className="nav-link">More <span aria-hidden="true">⌄</span></summary>
            <div className="nav-more-menu">{secondary.map(link)}</div>
          </details>
        </div>
        <form className="nav-search" action="/graph/" method="get" role="search" aria-label="Work graph">
          <label htmlFor="nav-graph-search" className="visually-hidden">Search work graph</label>
          <input id="nav-graph-search" className="console-input" name="q" type="search" required placeholder="Search work graph…" />
          <button type="submit" aria-label="Search" className="action-secondary">
            <svg width="16" height="16" viewBox="0 0 16 16" aria-hidden="true">
              <circle cx="7" cy="7" r="5" fill="none" stroke="currentColor" strokeWidth="1.5" />
              <path d="M11 11l3.5 3.5" fill="none" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" />
            </svg>
          </button>
        </form>
      </div>
    </nav>
  );
}
