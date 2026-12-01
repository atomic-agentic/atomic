# atomic console

The loopback console served by `atomic serve` uses React on embedded Deno.
The binary renders the page shell, serves its ES modules on the same origin
and reads the project's records through its authenticated API after hydration.

## Packaging and tests

Use Deno 2.9.8 from this directory.

```sh
deno install --frozen
deno task test
deno task build
python3 ../scripts/check-console-assets.py
```

The packaging task writes the embedded sources, modules and static assets
under `../crates/atomic/assets/console`, plus the manifest and dependency
licenses. CI checks that the packaged files reproduce from the lockfile.
Use `atomic serve` from a rebuilt binary to try the console with a project.

## Screens

| Screen | Route | Interaction |
| --- | --- | --- |
| Overview | `/` | Review decisions grouped by request type, see what runs are waiting on, and open recent runs |
| Runs | `/runs/`, `/runs/?run=<id>` | Inspect workflow steps or a renderer run's recorded turns, waits and outcomes |
| Decisions | `/decisions/`, `/decisions/?item=<id>` | Review what waits, one approval, question or parked run at a time; `/decisions/history/` lists resolved gates |
| Work graph | `/graph/`, `/graph/?item=<id>`, `/graph/?q=<phrase>` | Find a ready item, search, and follow a work item's linked renderer runs |
| Goals | `/goals/`, `/goals/?goal=<name>` | Inspect a goal's limits, measure, wakes, work items and feedback, from the project's own records |
| Atoms and workflows | `/atoms/`, `/atoms/?workflow=<name>`, `/atoms/?atom=<name>` | Inspect a workflow's steps, or an atom's kind, schemas and permissions (variables by name only), from the project's definitions as `atomic check` loads them |
| Evals | `/evals/`, `/evals/?atom=<name>` | Inspect an atom's newest kept report: its pass rate against its threshold, where its answers came from, and each case's failed assertions and output |
| Configuration | `/config/`, `/config/?profile=<name>` | See every resolved setting, masked, with its source; search them; pick another profile to see its settings, which changes only the view |
| Timeline | `/timeline/`, `/timeline/?run=<id>` | See a workflow's timed steps, or inspect committed renderer journal entries with the replay scrubber |

`src/server.tsx` renders the shell. `src/client.tsx` hydrates it, and the
screens in `src/components/react/` read from the API using the tab's page
key. The view models in `src/lib/` are tested with the CLI's JSON shapes.
The Fleet sketches live in `later/fleet/`.

The Latin Inter font and its license come from the design export. Fallback
Funnel fonts and JetBrains Mono are packaged from their
`@fontsource-variable` packages, so no page requests an outside host. No page
uses an inline script, inline style or style attribute: sizes that come from
data are classes from `src/lib/geometry.ts` and `src/styles/geometry.css`.
