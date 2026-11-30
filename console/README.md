# atomic console

The local web console `atomic serve` serves on loopback: an Astro static site
with React islands, built ahead of time and embedded in the atomic binary.
The Overview, Runs and Timeline screens show the project's own runs, the Work
graph and Goals screens its items and goals, the Decisions screen its gates,
questions and parked runs, the Atoms and workflows screen its definitions, the
Evals screen the eval reports `atomic eval` kept and the Configuration screen
its resolved settings, all read in the browser from the console's API with the
tab's session. The Decisions screen decides through the API where the console
can (see the CLI reference, "Deciding in the console"). A page that shows
sample records says so in the sidebar ("Sample data"); none is built now.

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
| Overview | `/` | Open a waiting decision or recent run, from the project's own records |
| Runs | `/runs/`, `/runs/?run=<id>` | Inspect a run's executions, its steps with each step's usage, its gates and recorded turns, from the project's own records |
| Decisions | `/decisions/`, `/decisions/?item=<id>` | Review what waits, one approval, question or parked run at a time; `/decisions/history/` lists resolved gates |
| Work graph | `/graph/`, `/graph/?item=<id>`, `/graph/?q=<phrase>` | Find a ready item, or search; inspect an item's blockers, edges and handoffs, from the project's own records |
| Goals | `/goals/`, `/goals/?goal=<name>` | Inspect a goal's limits, measure, wakes, work items and feedback, from the project's own records |
| Atoms and workflows | `/atoms/`, `/atoms/?workflow=<name>`, `/atoms/?atom=<name>` | Inspect a workflow's steps, or an atom's kind, schemas and permissions (variables by name only), from the project's definitions as `atomic check` loads them |
| Evals | `/evals/`, `/evals/?atom=<name>` | Inspect an atom's newest kept report: its pass rate against its threshold, where its answers came from, and each case's failed assertions and output |
| Configuration | `/config/`, `/config/?profile=<name>` | See every resolved setting, masked, with its source; search them; pick another profile to see its settings, which changes only the view |
| Timeline | `/timeline/`, `/timeline/?run=<id>` | See a run's steps and turns on a time axis from their recorded start and finish, each execution's start, and what a recovered execution reused, from the project's own records |

The islands are `Runs`, `Decisions`, `Work` and `Build` in
`src/components/react/` (`Build` reads the API through `Polled.tsx`);
`src/lib/definitions-view.ts`, `evals-view.ts` and `config-view.ts` turn what
the API answers into the Build screens' facts (their tests read
`tests/fixtures/definitions.json`, `evals.json` and `config.json`); `src/lib/runs-view.ts` turns what the API answers
into the Runs screens' rows, `src/lib/timeline.ts` into the timeline's bars, `src/lib/work-view.ts` the
Work graph's and Goals' counts and states (its tests read
`tests/fixtures/graph.json` and `goals.json`),
and recovery points, and `tests/fixtures/run.json` holds a run in the
shape `atomic runs show --json` prints.
The screens of `Runs`, `Decisions` and `Build` are views exported beside
them, drawn from the records they are given, so `tests/escaping.test.mjs` can
render each from the fixtures with markup in every string and show that none
of it comes out as markup (`tests/escaping/pages.tsx` lists the views); the
Work graph and Goals screens are not split out that way yet.
`src/lib/session.ts` keeps the tab's page key and asks the API with it;
`src/lib/decision-view.ts` turns what the API answers into the Decisions
screen's queue and history, and `tests/fixtures/decisions.json` holds records
in the CLI's shapes for its tests. A fleet view across projects is
not part of this single-project console: its page is kept in `later/fleet/`
and is not built.

Sample records live in `src/data/`. `run-record.ts` uses the CLI's run and
gate JSON shapes, defined in `src/lib/atomic.ts`; `run-view.ts` maps durable
checkpoints to run rows, and `decisions.ts` derives the queue, details and
history for the sample pages that still link to decisions.

Funnel Display, Funnel Sans and JetBrains Mono are bundled through their
`@fontsource-variable` packages, so no page requests an outside host. No page
uses an inline script, inline style or style attribute: sizes that come from
data are classes from `src/lib/geometry.ts` and `src/styles/geometry.css`.
