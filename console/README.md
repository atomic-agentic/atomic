# atomic console

The local web console `atomic serve` serves on loopback: an Astro static site
with React islands, built ahead of time and embedded in the atomic binary.
Every page still shows sample records; the sidebar says so ("Sample data").
Approving, rejecting, answering and releasing a cap change only the decision
queue and history of the current browser tab; **Decisions → History → Reset
sample decisions** restores the examples.

## Building

Node only, never in the binary's runtime. From this directory:

```sh
npm ci --ignore-scripts
npm test
npm run build
```

`npm run build` writes the pages to `../crates/atomic/assets/console`, which
the binary embeds, and `../crates/atomic/assets/console-manifest.json`. Commit
both with the source change: CI rebuilds them in its pinned Node container
and fails when they differ. `docs/development.md` ("Local console") says what
the build refuses and why. `npm run dev` serves the pages from source while
you work on them.

## Screens

| Screen | Route | Interaction |
| --- | --- | --- |
| Overview | `/` | Open a waiting decision or recent run |
| Runs | `/runs/`, `/runs/<run>/` | Inspect steps, execution history and recorded turns; follow a run's decision or trace |
| Decisions | `/decisions/`, `/decisions/<panel>/` | Review one approval, question or cap release at a time; `/decisions/history/` lists resolved items |
| Work graph | `/graph/` | Select an item to inspect blockers, checks and handoffs |
| Goals | `/goals/` | Inspect the trend, wakes, work items, feedback and limits |
| Atoms and workflows | `/atoms/` | Select a definition and inspect its workflow steps or atom permissions |
| Evals | `/evals/` | Inspect an atom's report and compare failed assertions with actual output |
| Configuration | `/config/` | Switch profiles, search settings and expand the source explanation |
| Traces | `/traces/`, `/traces/<trace>/` | Select a trace and span; follow the link back to its run |

The islands are `GateActions`, `QuestionActions`, `ParkActions` and
`ProfileSelect` in `src/components/react/`. A fleet view across projects is
not part of this single-project console: its page is kept in `later/fleet/`
and is not built.

Sample records live in `src/data/`. `run-record.ts` uses the CLI's run and
gate JSON shapes, defined in `src/lib/atomic.ts`; `run-view.ts` maps durable
checkpoints to run rows, and `decisions.ts` derives the queue, details and
history. Sample decision outcomes use the browser's session storage through
`src/lib/demo-decisions.ts`.

Funnel Display, Funnel Sans and JetBrains Mono are bundled through their
`@fontsource-variable` packages, so no page requests an outside host. No page
uses an inline script, inline style or style attribute: sizes that come from
data are classes from `src/lib/geometry.ts` and `src/styles/geometry.css`.
