# Supervise runs in the local console

From v0.3, running atomic in a project also serves a web console on your
machine. It shows the project's runs, the gates, questions and parked runs
waiting for you, the work graph and goals, the atoms and workflows, the eval
reports kept and the resolved settings, and you decide gates in it. The
pages are built into the atomic binary. They read the project's own store
through the same code that prints the matching `--json` commands, and contact
no other host. This guide is a short tour; the
[CLI reference](../reference/cli.md#the-local-console) has every rule.

## Open it

Run `atomic` with no command in a project, or `atomic serve`:

```sh
atomic
```

The console listens on loopback at `http://127.0.0.1:7357/` and atomic names
that address once it has started. When another program holds that port, bare
`atomic` takes a free one and prints it. `atomic serve` then runs without the
console and says so. To choose the address, give
`--console-addr 127.0.0.1:<port>`, where port `0` picks a free one; only a
loopback address is taken. `--no-console` serves runs only. On a shared
PostgreSQL store `atomic serve` serves no console unless `--console-addr` is
given, and bare `atomic` serves one on any store.

On a terminal, atomic also prints a link:

```text
atomic serve: open the console with http://127.0.0.1:7357/open/<token> (it opens once, in one browser, within 10 minutes)
```

Open it in your browser. Nothing is typed, and there is no sign-in: the link
opens a session once, in the browser that follows it first, and the session
lapses after 12 idle hours. A link that was opened already, has expired or was
not made by atomic opens nothing. Run `atomic` again in the project for a fresh
one. Off a terminal atomic prints no link.

When another atomic process already runs the project, bare `atomic` does not
run it twice. If that process serves the console, bare `atomic` names its
address and prints a link to it. Otherwise it serves the console alone,
without executing runs. On Linux and macOS, bare `atomic` also opens Codex's
terminal client when input and output are terminals and the app-server is available.

## What the screens show

| Screen | Where | What it shows |
| --- | --- | --- |
| Overview | `/` | What waits for a decision, and the ten most recent runs |
| Runs | `/runs/`, `/runs/?run=<id>` | One run's executions, its steps with what each step's model calls used, its gates and its recorded turns, as `atomic runs show` reports them |
| Timeline | `/timeline/?run=<id>` | The run's steps and turns on one time axis, each execution's start, and the steps a recovered execution reused from checkpoints |
| Decisions | `/decisions/`, `/decisions/history/` | Waiting gates, questions and parked runs, and the decisions already made |
| Work graph | `/graph/`, `/graph/?item=<id>` | The items ready to claim, a search, and one item with its body, criteria, checks, blockers, edges, handoffs and notes, and who holds its lease |
| Goals | `/goals/`, `/goals/?goal=<name>` | Each goal's limits left this period, its measure, its wakes, its work items and its feedback |
| Atoms and workflows | `/atoms/`, `/atoms/?workflow=<name>`, `/atoms/?atom=<name>` | Each workflow's steps in order, and each atom's kind, file, schemas and permissions, with the variables it sets by name only, as `atomic definitions` lists them |
| Evals | `/evals/`, `/evals/?atom=<name>` | Each atom's newest eval report that `atomic eval` kept, failing atoms first, and for one atom its pass rate against its threshold, where its answers came from and each case's failed assertions and output, as `atomic evals list` lists them |
| Configuration | `/config/`, `/config/?profile=<name>` | Every resolved setting with its source, values masked as `atomic config` masks them |

On the Configuration screen, the profile picker shows the settings of another
of the project's profiles, each an `atomic.<name>.yaml` beside its manifest.
Picking one changes nothing that runs: the process keeps the settings it
started with.

The Overview, Runs, Timeline, Decisions, Work graph and Goals screens read
the console's API again every five seconds, and the Atoms and workflows, Evals
and Configuration screens every 15, so a run that moves on, a gate decided
from a terminal or an edited definition shows up without a reload. What a
record says (a title, a description, a step's output, a handoff) is shown as
text, not as markup.

A run killed and resumed shows both executions on the Runs screen, the steps
the second one took from checkpoints and the ones it ran itself, with the same
numbers as `atomic runs show <id> --json`.

## Decide gates, answer questions and release parks

On Linux and macOS, once you have enrolled the operator credential with
`atomic gates enroll`, the Decisions screen approves or rejects a gate with a
comment, answers a question, and releases a parked run, optionally with a
higher token cap. Each decision goes through the same code as `atomic gates
approve`, `reject` and `answer` and `atomic parks release`. It is recorded
under the operator (`local:<user>`) exactly as the command records it, and
wakes the run. A decision sent twice decides once. A gate whose proposal
changed while you looked at it refuses the decision, and you look again.

If the platform cannot protect the credential, or the credential is unavailable,
the screen disables decisions and shows the reason. On Windows the same
platform restriction applies to the CLI.

While it lasts, a session can decide as the operator. It ends when it has
been idle for 12 hours or when atomic stops; closing the tab does not end it
on the server, so stop atomic when you are done.

## Find work in the graph

The Work graph screen's search box takes a phrase or an exact item id, and a
state: any state, open only, or one other state. It runs the same search as
`atomic graph search`, over committed titles, descriptions and the handoffs
released items carry, so a closed item is found by what its handoff says even
though it is never on the ready list. Each item found shows its matching
excerpt. Opening one shows that item, and the search stays in view beside it.

## What the console refuses

- A request must name the console's bound address or `localhost` at its port.
  Other hosts get 403, so a web page elsewhere cannot read it, even under a name that
  resolves to this machine.
- Every API request needs the session's cookie and the page key the console's
  own tab holds. A write also needs the console's own `Origin` and the
  session's CSRF token.
- On Linux, an atom's commands are denied the project's private state, which
  holds the console's links and records, and the profiles of the browsers
  atomic lists, where a browser can keep a session's cookie; an exec atom's
  command reaches no loopback address at all. So an atom cannot open a session
  or decide a gate using those files. On macOS standalone exec commands run
  under Seatbelt. Use a listed browser in its default profile. A profile
  stored elsewhere can expose the session. See [opening the console](../reference/cli.md#opening-the-console).

## Not in v0.3

The console in v0.3 serves one project, for its operator, on this machine.
Signing in for a team, decisions under SSO, read-only audit roles, live
updates pushed to the page, the fleet view across projects and filing a run as
an eval case come with the team service and the
[web console](../design/human-in-the-loop.md#web-console) of later releases.
The timeline does not link to a trace backend yet.
