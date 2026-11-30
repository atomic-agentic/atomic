# Run the 0.3 operator acceptance workflow

Use the candidate Linux binary, a reachable model that supports Codex commands,
Python 3 and a browser. Record the candidate commit and `atomic --version`.
Use a fresh copy of the project for each attempt. The triage atom imports a
captured TypeScript helper from the templating example.

From the root of the release checkout, in Bash:

```sh
walk=$(mktemp -d "$HOME/atomic-v03-walk.XXXXXXXX")
cp -R examples/08-templating "$walk/project"
cp -R scripts/fixtures/v03-operator/{atoms,evals,schemas,tools,workflows} "$walk/project/"
cd "$walk/project"
atomic check --json
atomic render atoms/triage-findings.records.atom.astro \
  --input fixtures/triage-findings/blocker.input.json --preview-helpers
```

The check should find five atoms and one workflow. The preview should show
the findings grouped by file. Configure `ATOMIC_MODEL_BASE_URL` and
`ATOMIC_MODEL` for both terminals. Enroll your operator credential for this
project with `atomic gates enroll`.

## Interrupt the run and recover it

Start the workflow in this shell and keep its process ID:

```sh
atomic run release-walk --run-id v03-walk \
  --input fixtures/triage-findings/blocker.input.json &
run_pid=$!
pstree -apl "$run_pid"
```

Watch that process tree until the Python interpreter is running
`tools/v03-checkpoint-window.py`. That step waits 45 seconds, then returns
the triage summary. At this point triage has finished and the pause is still
in progress. In the same shell:

```sh
atomic runs show v03-walk --json > "$walk/before.json"
kill -KILL "$run_pid"
wait "$run_pid"
atomic
```

The killed run exits by signal. Bare `atomic` takes over the project, serves
the console and opens the terminal client. Open the one-time loopback link
in the browser. In your own project session in the terminal client's
composer, type `!atomic runs show v03-walk --json`. Compare the attempts'
`ran` and `replayed` counts there with the browser Timeline. In `steps`,
`triage.turn` still belongs to attempt 1 and its `usage.calls` matches
`before.json`. Its result was reused and only the interrupted pause needed
to run again. After the pause finishes,
the first gate appears in Decisions.

## Decide both gates and inspect the record

1. In the browser, approve **Accept the recovered summary in the browser**.
   The workflow starts the attended `confirm` step.
2. In the terminal client, open `/resume` and follow
   `confirm · v03-walk`. Read the atom's transcript. Approve the single
   `python3 -c 'print(17 + 25)'` command shown there. It runs in the atom's
   sandbox and prints `42`.
3. Return to your own coding session in the project, opening a second bare
   `atomic` in the project if needed. In that session's composer, enter
   `!atomic gates list` and then `!atomic gates approve <gate-id>` with the
   ID for **Confirm the result from the terminal**. Use your own session
   for the gate command. The running holder receives it through
   `atomic-admin`.
4. In your own terminal client session, type
   `!atomic runs show v03-walk --json` and `!atomic gates list --all --json`.
   Check that the workflow succeeded with `{"text":"42"}`, that triage still
   has one execution that made a model call, and that each gate decision
   identifies your enrolled principal. Compare the two entries in Decision
   history with the CLI records. Record the run ID, candidate commit,
   recovery evidence, browser and terminal observations, and both gate IDs
   on the phase gate.
