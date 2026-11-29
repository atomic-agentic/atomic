import { useState } from 'react';
import { rows } from '../../data/fleet.ts';

type Row = (typeof rows)[number];
const projects = rows.reduce<{ project: Row; atoms: Row[] }[]>((groups, row) => {
  if (row.project) groups.push({ project: row, atoms: [] });
  else groups.at(-1)?.atoms.push(row);
  return groups;
}, []);
const owners = [...new Set(rows.map(({ owner }) => owner))].sort();

function FleetCells({ row }: { row: Row }) {
  return (
    <>
      <span className="record-stack"><strong>{row.name}</strong><small>{row.owner} · {row.profile}</small></span>
      <span className="fleet-pass" data-state={row.pass < 80 ? 'low' : undefined}>{row.pass}%</span>
      <span className="record-stack fleet-spend"><strong>{row.spend}</strong>{row.costAlert && <small className="amber">$3.20 last week</small>}</span>
      <span className="fleet-gates" data-open={row.gates !== '0' || undefined}>{row.gates}</span>
    </>
  );
}

export default function FleetTable() {
  const [owner, setOwner] = useState('');
  const [profile, setProfile] = useState('');
  const filtering = owner !== '' || profile !== '';
  const matches = (row: Row) => (!owner || row.owner === owner) && (!profile || row.profile === profile);
  const visible = projects.map(({ project, atoms }) => ({ project, atoms: atoms.filter(matches) }))
    .filter(({ project, atoms }) => matches(project) || atoms.length > 0);

  return (
    <div className="fleet-workspace">
      <div aria-label="Fleet filters" className="fleet-tools">
        <label className="filter-field">Owner<select className="console-input" value={owner} onChange={(event) => setOwner(event.target.value)}>
          <option value="">All owners</option>{owners.map((option) => <option key={option}>{option}</option>)}
        </select></label>
        <label className="filter-field">Environment<select className="console-input" value={profile} onChange={(event) => setProfile(event.target.value)}>
          <option value="">All profiles</option>{['dev', 'test', 'prod'].map((option) => <option key={option}>{option}</option>)}
        </select></label>
        <span className="screen-context" role="status">{visible.length} {visible.length === 1 ? 'project' : 'projects'}</span>
      </div>
      <section className="console-panel" aria-label="Projects and atoms">
        <div className="fleet-grid list-labels" aria-hidden="true"><span>Project / atom</span><span>Eval pass</span><span>Spend · 7d</span><span>Gates</span></div>
        {visible.map(({ project, atoms }) => {
          const alert = atoms.find((atom) => atom.costAlert);
          return (
            <details key={`${project.name}:${owner}:${profile}`} className="fleet-project" open={filtering}>
              <summary className="fleet-grid" data-alert={!!alert || undefined}>
                <FleetCells row={project} />
                {alert && <small className="fleet-alert">Spend up · {alert.name}</small>}
              </summary>
              {atoms.map((atom) => <div key={atom.name} className="fleet-grid fleet-atom" data-alert={atom.costAlert || undefined}><FleetCells row={atom} /></div>)}
              {atoms.length === 0 && <p className="empty-state">No matching atoms in this project.</p>}
            </details>
          );
        })}
        {visible.length === 0 && <p className="empty-state">No projects or atoms match these filters.</p>}
      </section>
    </div>
  );
}
