// Repair failing tests in separate worktrees, review the combined changes, and ask before landing.

/** @jsxImportSource react */

import type { ReactNode } from "react";
import { z } from "zod";
import type { Json, ToolRef } from "../../src/host.ts";
// Changed: import the renderer's pieces directly until it has a single atomal module.
import { type AgentOutput, CodexAgent } from "../../src/renderer/codex_agent.tsx";
import { Parallel } from "../../src/renderer/containers.tsx";
import { Effect, Result } from "../../src/renderer/elements.tsx";
import { Output, Section, Session, Stable, Untrusted } from "../../src/renderer/prompt.tsx";
import { files, result, step, type StepContext } from "../../src/renderer/reads.ts";
import { Scope } from "../../src/renderer/scope.tsx";
import { useAgentState } from "../../src/renderer/state.ts";

const Verdict = z.object({ ok: z.boolean(), reasons: z.array(z.string()) });
const Failures = z.array(z.object({
  id: z.string().min(1).max(200),
  name: z.string().min(1),
  output: z.string(),
  relatedPaths: z.array(z.string()),
})).refine((failures) => new Set(failures.map(({ id }) => id)).size === failures.length, {
  message: "Test ids must be unique",
});
type Failure = z.infer<typeof Failures>[number];

const MAX_ROUNDS = 3;

// Changed: define the tool refs locally and use named host reads until there is a git module.
export const git = {
  merge: { name: "git.merge", binding: { repo: "workspace", into: "integration" } } satisfies ToolRef,
  land: { name: "git.land", binding: { repo: "workspace", into: "main" } } satisfies ToolRef,
};

async function named(ctx: StepContext, name: string, args: Json = {}): Promise<Json> {
  const read = await ctx.read({ connector: "named", name, args });
  if (read.connector !== "named") throw new Error(`Expected a named read for ${name}, got ${read.connector}`);
  return read.value;
}

// Changed: render prompt components until MDX prompts can be loaded.
function CoderPrompt() {
  return <>Repair the code responsible for this failure. Leave tests/fixtures unchanged.</>;
}

function ReviewerPrompt() {
  return <>Review the combined patch for regressions, weakened tests, and changes to tests/fixtures.</>;
}

// Changed: declare onDone and onError on the child element for Parallel to collect.
// The container receives the agent result envelope, including its status and commit.
export function FixFailure({ failure, round }: {
  failure: Failure;
  round: number;
  onDone?: (out: Json) => void;
  onError?: () => void;
}) {
  // Changed: the agent names its worktree. The renderer cannot request a starting commit for a new thread.
  const worktree = `${failure.id}-r${round}`;
  const related = files(failure.relatedPaths);
  const passes = () => {
    // Changed: shell() has no worktree option. The shell connector on a named step takes one.
    // The agent gives each turn's until check its own scope, so every completed turn is tested.
    const test = step("test", async (ctx) => {
      const checked = await ctx.read({
        connector: "shell",
        args: ["deno", "test", "--filter", failure.name],
        worktree,
      });
      if (checked.connector !== "shell") throw new Error(`Test command returned ${checked.connector}`);
      return { code: checked.code, stdout: checked.stdout, stderr: checked.stderr };
    });
    return test.code === 0 || test.stdout || test.stderr || `Test command exited ${test.code}`;
  };
  return (
    <CodexAgent name="coder" role="coder" model="gpt-5" maxTurns={8} worktree={worktree} until={passes}>
      <Stable>
        <CoderPrompt />
      </Stable>
      <Session>
        <Section title="Task" priority={10}>
          Fix the failure while keeping the test's assertions intact.
        </Section>
        {/* Changed: combine the name and output explicitly so React inserts a separator. */}
        <Untrusted source="failing-test" priority={10}>{`${failure.name}\n${failure.output}`}</Untrusted>
        <Untrusted source="files" priority={7} overflow="summarize">{related}</Untrusted>
      </Session>
    </CodexAgent>
  );
}

export function Reviewer({ diff }: { diff: { text: string } }) {
  return (
    <CodexAgent name="reviewer" role="reviewer" model="gpt-5-mini" maxTurns={2} sandbox="read-only">
      <Stable>
        <ReviewerPrompt />
      </Stable>
      <Session>
        <Untrusted source="diff" priority={10}>{diff.text}</Untrusted>
      </Session>
      <Output schema={Verdict} />
    </CodexAgent>
  );
}

type Report = { status: "fixed"; commit: string } | { status: "skipped" };
type Reporter = {
  failure: Failure;
  report: Report | null;
  setReport: (report: Report) => void;
};

// Changed: give each test its own state key. Parallel callbacks can collect sets before another
// delivery is recorded, so updates to a shared array or map could overwrite one another.
function RoundReports({ round, failures, reporters = [], children }: {
  round: number;
  failures: Failure[];
  reporters?: Reporter[];
  children: (reporters: Reporter[]) => ReactNode;
}): ReactNode {
  const failure = failures[reporters.length];
  const [report, setReport] = useAgentState<Report | null>(`report-${failure.id}-r${round}`, null);
  const next = [...reporters, { failure, report, setReport }];
  if (next.length === failures.length) return children(next);
  return <RoundReports round={round} failures={failures} reporters={next}>{children}</RoundReports>;
}

function roundWork(
  round: number,
  reporters: Reporter[],
  advance: (skipped: string[]) => void,
) {
  const waiting = reporters.filter(({ report }) => report === null);
  if (waiting.length > 0) {
    // Changed: key the container by attempt so each round has its own admissions.
    return (
      <Parallel name="coders" attempt={round} limit={3}>
        {waiting.map(({ failure, setReport }) => (
          <FixFailure
            key={`${failure.id}-r${round}`}
            failure={failure}
            round={round}
            onDone={(out) => {
              const { status, commit } = out as AgentOutput;
              setReport(
                status === "done" && commit !== undefined
                  ? { status: "fixed", commit }
                  : { status: "skipped" },
              );
            }}
            onError={() => setReport({ status: "skipped" })}
          />
        ))}
      </Parallel>
    );
  }

  // Changed: wait for every report before filtering out this round's skipped tests. This includes
  // the case where all coders skipped and the merge receives an empty batch.
  const commits = reporters.flatMap(({ report }) => report?.status === "fixed" ? [report.commit] : []);
  return (
    <Effect
      name="merge"
      attempt={round}
      tool={git.merge}
      input={{ commits }}
      onResult={({ status }) => {
        advance(
          reporters.filter(({ report }) => report?.status === "skipped" || status !== "done")
            .map(({ failure }) => failure.id),
        );
      }}
    />
  );
}

export function FixCI() {
  const [round, setRound] = useAgentState<number>("round", 0);
  const [skipped, setSkipped] = useAgentState<string[]>("skipped", []);
  const [verdict, setVerdict] = useAgentState<z.infer<typeof Verdict> | "unavailable" | null>(
    "verdict",
    null,
  );

  // Changed: shell() has no JUnit parser. The named suite read returns parsed failures, which the
  // renderer validates and records once for each round.
  const failures = step(
    "suite",
    async (ctx) =>
      Failures.parse(
        await named(ctx, "ci.junit-failures", { command: ["deno", "test", "--reporter=junit"] }),
      ),
    {
      id: round,
    },
  );
  const failing = failures.filter(({ id }) => !skipped.includes(id));
  if (failing.length > 0 && round < MAX_ROUNDS) {
    return (
      <RoundReports key={round} round={round} failures={failing}>
        {(reports) =>
          roundWork(round, reports, (nextSkipped) => {
            setSkipped((previous) => [...previous, ...nextSkipped]);
            setRound(round + 1);
          })}
      </RoundReports>
    );
  }

  if (!verdict) {
    const diff = step(
      "diff",
      async (ctx) => z.object({ text: z.string() }).parse(await named(ctx, "git.diff", { against: "base" })),
      { id: round },
    );
    // Changed: give the review scope an attempt, as required for a scope with an error handler.
    return (
      <Scope
        name="review"
        attempt={round}
        onDone={(out) => {
          const { status, output } = out as AgentOutput;
          const parsed = Verdict.safeParse(output);
          setVerdict(status === "done" && parsed.success ? parsed.data : "unavailable");
        }}
        onError={() => setVerdict("unavailable")}
      >
        <Reviewer diff={diff} />
      </Scope>
    );
  }
  // Changed: an exhausted reviewer can settle without a valid verdict. Treat that as needing attention.
  if (verdict === "unavailable") return <Result value={{ status: "needs-attention" }} />;
  if (!verdict.ok) return <Result value={{ status: "rejected", reasons: verdict.reasons }} />;

  const landed = result("land");
  if (!landed) {
    const tree = step("tree", async (ctx) => z.string().min(1).parse(await named(ctx, "git.tree")), {
      id: round,
    });
    // Changed: the renderer does not forward approval="always". The host policy in runOptions requires
    // approval for git.land and binds the approval to this proposal's tree.
    return (
      <Effect
        name="land"
        tool={git.land}
        input={{ tree, message: "fix: failing tests", skipped, unresolved: failing.map(({ id }) => id) }}
      />
    );
  }
  // Changed: Result takes JSON. Include a SHA only when a successful outcome supplies one.
  const sha = z.object({ sha: z.string().min(1) }).safeParse(landed.value);
  if (landed.status === "done" && sha.success) {
    return <Result value={{ status: "committed", sha: sha.data.sha }} />;
  }
  return <Result value={{ status: landed.status === "declined" ? "declined" : "needs-attention" }} />;
}

// Changed: the host takes the exported run options and renders FixCI in a root until run() exists.
// The fixture restriction is in the prompts until the renderer supports Policy.
export const runOptions = {
  permissions: { read: ["."], write: ["./src", "./tests"], run: ["deno", "git"], net: false },
  effects: { "git.merge": { max: MAX_ROUNDS }, "git.land": { max: 1 } },
  policy: ({ tool }: { tool: ToolRef }): "allow" | "ask" => tool.name === git.land.name ? "ask" : "allow",
};
