// `<CodexAgent>` alone, against the scripted turn host: turns until `until` passes, the turn budget,
// a turn killed midway, an output that does not parse, and recovery from the final journal.

import { assert, assertEquals } from "@std/assert";
import type { ReactNode } from "react";
import { z } from "zod";
import {
  type Host,
  HostError,
  type JournalEntry,
  type Json,
  type Key,
  type LifecycleCommand,
  type ReadRequest,
  type ReadResult,
  type TurnPayload,
  type TurnResult,
} from "../host.ts";
import { encodeKey } from "../keys.ts";
import { type AgentOutput, CodexAgent, inputKey, threadKey, untilScope, useBudget } from "./codex_agent.tsx";
import { rendererContextHash } from "./codex_turns.ts";
import { Result } from "./elements.tsx";
import { Output, Section, Session, Stable, Turn, Untrusted } from "./prompt.tsx";
import { shell, step } from "./reads.ts";
import { type AtomalRoot, createRoot, openRoot } from "./root.ts";
import { turnKey } from "./runtime.ts";
import { useAgentState } from "./state.ts";
import { type ScriptedTurn, ScriptedTurns } from "./testing/scripted_turns.ts";

const journal = "coder-bead";
const agent = [{ name: journal }, { name: "coder" }];
const tick = (ms = 5) => new Promise<void>((resolve) => setTimeout(resolve, ms));

async function waitFor(ready: () => boolean, what: string, ms = 8_000): Promise<void> {
  const deadline = performance.now() + ms;
  while (!ready()) {
    assert(performance.now() < deadline, `timed out waiting for ${what}`);
    await tick();
  }
}

/** The scripted turn host, with a `shell` read that passes once the worktree is at `passing`. */
class CoderHost extends ScriptedTurns {
  constructor(script: readonly ScriptedTurn[], passing = "passing") {
    super(script, "base");
    const read: Host["read"] = (req: ReadRequest): Promise<ReadResult> => {
      this.record("read", req);
      const head = this.journalEntries(req.journal).filter((e) => e.kind === "turn")
        .map((e) => e.payload as unknown as TurnPayload).filter((p) => p.status === "completed").at(-1);
      const pass = head?.commit === passing;
      return Promise.resolve({
        connector: "shell",
        code: pass ? 0 : 1,
        stdout: pass ? "ok" : `FAIL test_parse at ${head?.commit ?? "base"}\nexpected 42, got 0`,
        stderr: "",
      });
    };
    (this as unknown as { read: Host["read"] }).read = read;
  }
}

const passes = () => {
  const t = shell(["deno", "test", "--filter", "test_parse"]);
  return t.code === 0 || t.stdout;
};

interface Counts {
  harness: number;
  prompt: number;
}

function Probe({ counts }: { counts: Counts }): ReactNode {
  counts.prompt++;
  return null;
}

function BudgetNote(): ReactNode {
  const { turnsLeft } = useBudget();
  if (turnsLeft > 1) return null;
  return <Section title="Budget">{turnsLeft} turn left. Leave a TODO list and stop.</Section>;
}

/** The agent under a harness that keeps its `onDone` output in agent state and settles the root with it. */
function Harness(
  { counts, maxTurns, maxTokens, schema, until = passes, budget = false, turnNote }: {
    counts: Counts;
    maxTurns: number;
    maxTokens?: number;
    /** Render a budget note in the Turn tier. */
    budget?: boolean;
    schema?: z.ZodType;
    until?: () => Json;
    turnNote?: string;
  },
): ReactNode {
  counts.harness++;
  const [out, setOut] = useAgentState<AgentOutput | null>("out", null);
  return (
    <>
      <CodexAgent
        name="coder"
        role="coder"
        model="gpt-5"
        maxTurns={maxTurns}
        maxTokens={maxTokens}
        worktree="fix-parse"
        until={schema === undefined ? until : undefined}
        onDone={(o) => setOut(o)}
      >
        <Stable>You fix failing tests without weakening them.</Stable>
        <Session>
          <Section title="Task">Make the failing test below pass.</Section>
          <Untrusted source="failing-test">FAIL test_parse</Untrusted>
        </Session>
        <Turn>
          <Probe counts={counts} />
          {budget && <BudgetNote />}
          {turnNote}
        </Turn>
        {schema !== undefined && <Output schema={schema} />}
      </CodexAgent>
      {out !== null && <Result value={out} />}
    </>
  );
}

function rootResult(host: ScriptedTurns): Json | undefined {
  const entry = host.journalEntries(journal).find((e) =>
    e.kind === "settle" && encodeKey(e.key) === `${journal}/$settle`
  );
  return entry === undefined ? undefined : (entry.payload as { output: Json }).output;
}

function entriesNamed(host: ScriptedTurns, name: string): JournalEntry[] {
  return host.journalEntries(journal).filter((e) => e.key.at(-1)?.name === name);
}

async function runLive(host: ScriptedTurns, element: (counts: Counts) => ReactNode): Promise<Counts> {
  const counts: Counts = { harness: 0, prompt: 0 };
  const root = createRoot(host, journal, 1, { watchMs: 5 });
  try {
    root.render(element(counts));
    try {
      await waitFor(() => rootResult(host) !== undefined, "the agent to settle");
    } catch (e) {
      console.log(
        root.issues,
        host.journalEntries(journal).map((x) => `${x.kind} ${encodeKey(x.key)} ${JSON.stringify(x.payload)}`),
      );
      throw e;
    }
    await root.idle();
    await tick(20);
    assertEquals(root.issues, []);
  } finally {
    root.unmount();
    await root.idle();
  }
  return counts;
}

/** Recovery over the final journal: one render, no turn, no append, nothing added. */
async function assertRecovers(host: ScriptedTurns, element: (counts: Counts) => ReactNode): Promise<void> {
  const before = host.journalEntries(journal).length;
  const calls = host.calls.length;
  const appends = host.requests("append").length;
  const counts: Counts = { harness: 0, prompt: 0 };
  let root: AtomalRoot | undefined;
  try {
    root = await openRoot(host, journal, 1, { watchMs: 5 });
    root.render(element(counts));
    await tick(80);
    await root.idle();
    assertEquals(root.issues, []);
  } finally {
    root?.unmount();
    await root?.idle();
  }
  assertEquals(host.requests("append").slice(appends), [], "recovery makes no append call");
  const others = host.calls.slice(calls).filter((c) => c.method !== "fold" && c.method !== "append");
  assertEquals(others.map((c) => c.method), [], "no turn, read or other host call on recovery");
  assertEquals(host.journalEntries(journal).length, before, "recovery adds no entry");
  assertEquals(counts.harness, 1, "the recovered tree renders once");
  assertEquals(counts.prompt, 0, "a settled agent's prompt does not render again");
}

async function recomposeBeforeTurn(
  entries: readonly JournalEntry[],
  target: JournalEntry,
  turnNote?: string,
): Promise<string> {
  const host = new CoderHost([]);
  for (const entry of entries) {
    if (entry.seq >= target.seq) break;
    host.hostAppend(journal, {
      key: entry.key,
      kind: entry.kind,
      payload: entry.payload,
      epoch: entry.epoch,
      ...(entry.answers === undefined ? {} : { answers: entry.answers }),
    });
  }
  const original = host.journalEntries(journal).length;
  let proposed: string | undefined;
  host.append = (request) => {
    assertEquals(request.entries.map((entry) => entry.key), [target.key]);
    const payload = request.entries[0].payload as { value: { contextHash: string } };
    proposed = payload.value.contextHash;
    // Observe the renderer's proposal without acknowledging or committing an append.
    return new Promise<never>(() => {});
  };
  const root = await openRoot(host, journal, 1);
  try {
    root.render(<Harness counts={{ harness: 0, prompt: 0 }} maxTurns={4} turnNote={turnNote} />);
    await waitFor(() => proposed !== undefined, "a newly rendered input fingerprint");
    assert(proposed !== undefined);
    assertEquals(host.requests("turn"), []);
    assertEquals(host.requests("read"), []);
    assertEquals(host.journalEntries(journal).length, original);
    return proposed;
  } finally {
    root.unmount();
    host.shutdown();
  }
}

Deno.test("a coder that fails its check once passes on its second turn, which carries the check's output", async () => {
  const host = new CoderHost([
    { status: "completed", output: "first edit", commit: "first" },
    { status: "completed", output: "test fixed", commit: "passing" },
  ]);
  const element = (counts: Counts) => <Harness counts={counts} maxTurns={4} />;
  try {
    await runLive(host, element);
    const turns = host.requests("turn");
    assertEquals(turns.map((t) => t.key), [turnKey(agent, 1), turnKey(agent, 2)]);
    const [first, second] = turns;
    assertEquals(first.agent, {
      model: "gpt-5",
      worktree: "fix-parse",
      sandbox: "workspace-write",
      instructions:
        "You fix failing tests without weakening them.\n\n## Task\nMake the failing test below pass.",
    });
    assertEquals(second.agent, first.agent, "the instructions are fixed once the thread starts");
    assert(first.input.startsWith('Session\nUntrusted data from "failing-test" follows'), first.input);
    assert(first.input.includes("\nFAIL test_parse\n"), first.input);
    assert(first.input.endsWith("\n\nTurn\n"), "the turn content is empty on the first turn");
    assertEquals(first.after, undefined);
    assertEquals(second.input, "Until\nFAIL test_parse at first\nexpected 42, got 0");
    assertEquals(second.after, { threadId: "thread-1", turnId: "turn-1", commit: "first" });

    // The check ran once per completed turn, each in its own scope.
    const checks = host.journalEntries(journal).filter((e) =>
      e.kind === "read" && e.key.at(-1)?.name === "shell"
    );
    assertEquals(checks.map((e) => encodeKey(e.key.slice(0, -1))), [
      encodeKey(untilScope(agent, 1)),
      encodeKey(untilScope(agent, 2)),
    ]);
    assertEquals(entriesNamed(host, "$thread").map((e) => e.key), [threadKey(agent)]);
    const inputs = entriesNamed(host, "$input");
    assertEquals(inputs.map((e) => e.key), [
      inputKey(turnKey(agent, 1)),
      inputKey(turnKey(agent, 2)),
    ]);
    const originalContext = rendererContextHash(second.agent.instructions, second.input);
    assertEquals(
      (inputs[1].payload as { value: { contextHash: string } }).value.contextHash,
      originalContext,
    );
    assertEquals(await recomposeBeforeTurn(host.journalEntries(journal), inputs[1]), originalContext);
    const changed = await recomposeBeforeTurn(
      host.journalEntries(journal),
      inputs[1],
      "Use a different path.",
    );
    assert(
      changed !== originalContext,
      "changing the prompt against the same prefix changes its fingerprint",
    );
    const settled = host.journalEntries(journal).find((e) => encodeKey(e.key) === `${journal}/coder/$settle`);
    assertEquals(settled?.payload, {
      status: "done",
      output: { status: "done", output: "test fixed", commit: "passing" },
      commit: "passing",
    });
    assertEquals(rootResult(host), { status: "done", output: "test fixed", commit: "passing" });
    await assertRecovers(host, element);
  } finally {
    host.shutdown();
  }
});

Deno.test("a recovered draft whose input disagrees with its fingerprint makes no turn call", async () => {
  const host = new CoderHost([]);
  const instructions = "Pinned instructions.";
  const key = turnKey(agent, 1);
  host.hostAppend(journal, {
    key: threadKey(agent),
    kind: "read",
    payload: { value: { model: "gpt-5", worktree: "fix-parse", sandbox: "read-only", instructions } },
  });
  host.hostAppend(journal, {
    key: inputKey(key),
    kind: "read",
    payload: {
      value: {
        turn: "",
        input: "changed prompt",
        contextHash: rendererContextHash(instructions, "original"),
      },
    },
  });
  const errors: unknown[] = [];
  const root = await openRoot(host, journal, 1, { onUncaughtError: (error) => errors.push(error) });
  try {
    root.render(<Harness counts={{ harness: 0, prompt: 0 }} maxTurns={4} />);
    await waitFor(() => errors.length > 0, "the mismatched fingerprint to be rejected");
    assert(errors[0] instanceof HostError);
    assertEquals(errors[0].code, "invalid");
    assertEquals(
      errors[0].message,
      `Renderer context fingerprint does not match the frozen turn ${encodeKey(key)}`,
    );
    assertEquals(host.requests("turn"), []);
  } finally {
    root.unmount();
    host.shutdown();
  }
});

Deno.test("an agent that reaches maxTurns settles out-of-budget, and its budget note reaches the last turn", async () => {
  const host = new CoderHost([
    { status: "completed", output: "tried once", commit: "c1" },
    { status: "completed", output: "tried twice", commit: "c2" },
    { status: "completed", output: "tried three times", commit: "c3" },
  ]);
  const element = (counts: Counts) => <Harness counts={counts} maxTurns={3} budget />;
  try {
    await runLive(host, element);
    const inputs = host.requests("turn").map((t) => t.input);
    assertEquals(inputs.length, 3);
    assertEquals(inputs[1], "Until\nFAIL test_parse at c1\nexpected 42, got 0");
    assertEquals(
      inputs[2],
      "Turn\n## Budget\n1 turn left. Leave a TODO list and stop.\n\nUntil\nFAIL test_parse at c2\nexpected 42, got 0",
    );
    assertEquals(rootResult(host), { status: "out-of-budget", output: "tried three times", commit: "c3" });
    await assertRecovers(host, element);
  } finally {
    host.shutdown();
  }
});

Deno.test("a turn killed midway is retried from the last completed turn's commit and thread position", async () => {
  const host = new CoderHost([
    { status: "completed", output: "first edit", commit: "first" },
    { status: "interrupted", killedMidway: true, output: "partial transcript", commit: "partial edit" },
    { status: "completed", output: "test fixed", commit: "passing" },
  ]);
  const element = (counts: Counts) => <Harness counts={counts} maxTurns={4} />;
  try {
    await runLive(host, element);
    const turns = host.requests("turn");
    assertEquals(turns.map((t) => t.key), [
      turnKey(agent, 1),
      turnKey(agent, 2),
      [...agent, { name: "$turn", id: "2", attempt: 1 }],
    ]);
    const [, killed, retried] = turns;
    assertEquals(retried.input, killed.input, "the retry sends exactly what the killed attempt was sent");
    assertEquals(retried.after, { threadId: "thread-1", turnId: "turn-1", commit: "first" });
    assertEquals(killed.after, retried.after);
    assertEquals(host.discardedPartialWork, [turnKey(agent, 2)]);
    const interrupted = host.journalEntries(journal).find((e) =>
      e.kind === "turn" && e.key.at(-1)?.id === "2"
    )!;
    assertEquals((interrupted.payload as unknown as TurnPayload).commit, "first", "the partial edit is gone");
    assertEquals(rootResult(host), { status: "done", output: "test fixed", commit: "passing" });
    await assertRecovers(host, element);
  } finally {
    host.shutdown();
  }
});

for (const originalBudget of [120, undefined]) {
  const cap = originalBudget === undefined ? "without a cap" : "with a cap";
  Deno.test(`a crash with a turn in flight ${cap} replays its original reservation`, async () => {
    const host = new CoderHost([
      {
        status: "completed",
        output: "first edit",
        commit: "first",
        usage: { inputTokens: 11, outputTokens: 12 },
        delayMs: 400,
      },
      { status: "completed", output: "test fixed", commit: "passing" },
    ]);
    const counts: Counts = { harness: 0, prompt: 0 };
    const live = createRoot(host, journal, 1, { watchMs: 5 });
    let recovered: AtomalRoot | undefined;
    try {
      live.render(<Harness counts={counts} maxTurns={4} maxTokens={originalBudget} />);
      await waitFor(() => host.requests("turn").length === 1, "the first turn request");
      await live.idle();
      live.unmount(); // The crash: the turn is still running on the host.
      await live.idle();
      assertEquals(host.journalEntries(journal).filter((e) => e.kind === "turn"), []);

      recovered = await openRoot(host, journal, 1, { watchMs: 5 });
      recovered.render(<Harness counts={counts} maxTurns={4} maxTokens={350} />);
      await waitFor(() => rootResult(host) !== undefined, "the recovered agent to settle");
      await recovered.idle();
      assertEquals(recovered.issues, []);
      // The recovered agent asks again under the same key and the host answers with the turn it holds.
      assertEquals(host.requests("turn").map((t) => t.key), [
        turnKey(agent, 1),
        turnKey(agent, 1),
        turnKey(agent, 2),
      ]);
      const [sent, resent, next] = host.requests("turn");
      assertEquals(sent.reserveTokens, originalBudget);
      assertEquals(resent, sent, "the same request, including the original token reservation");
      assertEquals(next.reserveTokens, 327, "a new request uses the new cap minus recorded spend");
      assertEquals(host.journalEntries(journal).filter((e) => e.kind === "turn").length, 2);
      assertEquals(rootResult(host), { status: "done", output: "test fixed", commit: "passing" });
    } finally {
      recovered?.unmount();
      await recovered?.idle();
      host.shutdown();
    }
  });
}

function PausableAgent({ input, maxTokens }: { input: string; maxTokens: number }): ReactNode {
  return (
    <CodexAgent name="coder" model="gpt-5" maxTurns={4} maxTokens={maxTokens}>
      <Session>
        <Untrusted source="task">{input}</Untrusted>
      </Session>
    </CodexAgent>
  );
}

function operatorCommand(host: ScriptedTurns, key: Key, command: LifecycleCommand): JournalEntry {
  return host.hostAppend(journal, { key, kind: "command", payload: { command, from: "operator" } });
}

function seenCommand(root: AtomalRoot, entry: JournalEntry): boolean {
  return root.store.entries(entry.key, "command").some(({ seq }) => seq === entry.seq);
}

for (const stoppedBy of ["pause", "cancel"] as const) {
  Deno.test(`an ancestor ${stoppedBy} folded before the input acknowledgement prevents a turn`, async () => {
    const host = new CoderHost([{ status: "completed", output: "finished", commit: "passing" }]);
    const root = createRoot(host, journal, 1, { watchMs: 5 });
    const releaseInputReply = Promise.withResolvers<void>();
    const parent = agent.slice(0, -1);
    const key = turnKey(agent, 1);
    const append = host.append.bind(host);
    let held = false;
    host.append = async (req) => {
      const result = await append(req);
      if (!held && req.entries.some((entry) => encodeKey(entry.key) === encodeKey(inputKey(key)))) {
        held = true;
        await releaseInputReply.promise;
      }
      return result;
    };

    try {
      root.render(<PausableAgent input="original task" maxTokens={61} />);
      await waitFor(() => held, "the input append to commit without its acknowledgement");
      const [storedInput] = entriesNamed(host, "$input");
      assert(storedInput, "the request input was persisted before the acknowledgement");
      const stopped = operatorCommand(host, parent, stoppedBy);
      await waitFor(() => seenCommand(root, stopped), `the ancestor ${stoppedBy} to fold`);
      root.render(<PausableAgent input="changed task" maxTokens={102} />);
      releaseInputReply.resolve();
      await tick(30);
      assertEquals(
        host.requests("turn"),
        [],
        "the acknowledgement cannot dispatch while an ancestor is stopped",
      );

      const resumedChild = operatorCommand(host, agent, "resume");
      await waitFor(() => seenCommand(root, resumedChild), "the child resume to fold");
      await tick(30);
      assertEquals(host.requests("turn"), [], "a child resume cannot release an ancestor stop");

      const resumedParent = operatorCommand(host, parent, "resume");
      await waitFor(() => seenCommand(root, resumedParent), "the ancestor resume to fold");
      if (stoppedBy === "pause") {
        await waitFor(() => rootResult(host) !== undefined, "the re-armed turn to settle");
        const { value } = storedInput.payload as { value: { input: string; reserveTokens: number } };
        const [{ input, reserveTokens, key: sentKey }] = host.requests("turn");
        assertEquals({ input, reserveTokens, key: sentKey }, {
          input: value.input,
          reserveTokens: 61,
          key,
        });
        assertEquals(host.requests("turn").length, 1);
        assertEquals(entriesNamed(host, "$turn").length, 1);
      } else {
        await tick(30);
        assertEquals(host.requests("turn"), [], "a later resume cannot undo a cancel");
        assertEquals(entriesNamed(host, "$turn"), []);
      }
      assertEquals(entriesNamed(host, "$input"), [storedInput]);
      assertEquals(root.issues, []);
    } finally {
      releaseInputReply.resolve();
      root.unmount();
      await root.idle();
      host.shutdown();
    }
  });
}

for (const replyAfterResume of [false, true]) {
  Deno.test(
    `a paused turn reply ${replyAfterResume ? "after" : "before"} resume folds re-arms the recorded key once`,
    async () => {
      const host = new CoderHost([{ status: "completed", output: "finished", commit: "passing" }]);
      const uncaught: unknown[] = [];
      const root = createRoot(host, journal, 1, { onUncaughtError: (error) => uncaught.push(error) });
      const reply = Promise.withResolvers<TurnResult>();
      const parent = agent.slice(0, -1);
      const turn = host.turn;
      host.turn = (request) => {
        if (host.requests("turn").length > 0) return turn(request);
        host.record("turn", request);
        return reply.promise;
      };

      try {
        root.render(<PausableAgent input="original task" maxTokens={61} />);
        await waitFor(() => host.requests("turn").length === 1, "the first request to reach the host");
        const [first] = host.requests("turn");
        const storedInputs = entriesNamed(host, "$input");
        assertEquals(storedInputs.length, 1);
        const pause = operatorCommand(host, parent, "pause");
        if (!replyAfterResume) {
          reply.resolve({ status: "paused", commandSeq: pause.seq });
          await tick(30);
          root.render(<PausableAgent input="changed task" maxTokens={102} />);
          await tick(30);
          assert(!seenCommand(root, pause), "the renderer has not started polling the journal");
          assertEquals(host.requests("turn"), [first], "a render before folding the pause cannot retry");
        }

        root.watch(5);
        await waitFor(() => seenCommand(root, pause), "the host's blocking pause to fold");
        root.render(<PausableAgent input="changed task" maxTokens={102} />);
        await tick(30);
        assertEquals(host.requests("turn"), [first], "the ancestor remains paused");

        const resume = operatorCommand(host, parent, "resume");
        await waitFor(() => seenCommand(root, resume), "the ancestor resume to fold");
        if (replyAfterResume) {
          await tick(30);
          assertEquals(host.requests("turn"), [first], "the first acknowledgement is still pending");
          reply.resolve({ status: "paused", commandSeq: pause.seq });
        }

        await waitFor(() => rootResult(host) !== undefined, "the admitted turn to settle");
        assertEquals(host.requests("turn"), [first, first], "retry reuses the frozen turn request");
        assertEquals(entriesNamed(host, "$input"), storedInputs);
        assertEquals(entriesNamed(host, "$turn").length, 1);
        assertEquals(root.issues, []);
        assertEquals(uncaught, []);
      } finally {
        reply.resolve({ status: "cancelled" });
        root.unmount();
        await root.idle();
        host.shutdown();
      }
    },
  );
}

Deno.test("a cancelled turn reply remains terminal while the command is missing and after a resume", async () => {
  const host = new CoderHost([{ status: "completed", output: "finished", commit: "passing" }]);
  const uncaught: unknown[] = [];
  const root = createRoot(host, journal, 1, { onUncaughtError: (error) => uncaught.push(error) });
  const parent = agent.slice(0, -1);
  const cancelled = operatorCommand(host, parent, "cancel");
  host.turn = (request) => {
    host.record("turn", request);
    return Promise.resolve({ status: "cancelled" });
  };
  try {
    root.render(<PausableAgent input="original task" maxTokens={61} />);
    await waitFor(() => host.requests("turn").length === 1, "the cancelled request to reach the host");
    root.render(<PausableAgent input="changed task" maxTokens={102} />);
    await tick(30);
    assert(!seenCommand(root, cancelled), "the renderer has not started polling the journal");
    assertEquals(host.requests("turn").length, 1);

    const resumed = operatorCommand(host, parent, "resume");
    root.watch(5);
    await waitFor(() => seenCommand(root, resumed), "the resume after cancellation to fold");
    await tick(30);
    assert(seenCommand(root, cancelled));
    assertEquals(host.requests("turn").length, 1);
    assertEquals(entriesNamed(host, "$input").length, 1);
    assertEquals(entriesNamed(host, "$turn"), []);
    assertEquals(root.issues, []);
    assertEquals(uncaught, []);
  } finally {
    root.unmount();
    await root.idle();
    host.shutdown();
  }
});

const turnReplyFailures = [
  {
    name: "a lost follow-up reply cannot overwrite a folded turn",
    code: "unavailable",
    published: true,
  },
  {
    name: "a lost follow-up reply still fails without its matching turn",
    code: "unavailable",
    published: false,
  },
  {
    name: "a stale-epoch refusal is surfaced for a folded turn",
    code: "stale-epoch",
    published: true,
  },
] as const;

for (const { name, code, published } of turnReplyFailures) {
  Deno.test(name, async () => {
    const host = new CoderHost([
      { status: "completed", output: "first edit", commit: "first" },
      { status: "completed", output: "test fixed", commit: "passing" },
    ]);
    const uncaught: unknown[] = [];
    const root = createRoot(host, journal, 1, {
      watchMs: 5,
      retry: false,
      onUncaughtError: (error) => uncaught.push(error),
    });
    const key = turnKey(agent, 2);
    const checkStarted = Promise.withResolvers<void>();
    const releaseCheck = Promise.withResolvers<boolean>();
    const refusal = new HostError(code, "fixture reply error");
    let replyLost = false;
    const turn = host.turn;
    host.turn = async (request) => {
      if (encodeKey(request.key) !== encodeKey(key)) return turn(request);
      if (published) {
        await turn(request);
        await root.store.waitFor(key, "turn");
        await checkStarted.promise;
      } else {
        host.record("turn", request);
      }
      replyLost = true;
      throw refusal;
    };
    const until = () => {
      const result = passes();
      if (result !== true) return result;
      return step("finish-check", () => {
        checkStarted.resolve();
        return releaseCheck.promise;
      });
    };
    try {
      root.render(<Harness counts={{ harness: 0, prompt: 0 }} maxTurns={3} until={until} />);
      await waitFor(() => replyLost, "the failed follow-up reply");
      assertEquals(root.store.first(key, "turn") !== undefined, published);
      assertEquals(rootResult(host), undefined, "the completion check is still pending");
      releaseCheck.resolve(true);
      await waitFor(
        () =>
          rootResult(host) !== undefined || uncaught.length > 0 ||
          host.journalEntries(journal).some((entry) => entry.kind === "error"),
        "settlement or a recorded failure",
      );
      if (published && code === "unavailable") {
        assertEquals(uncaught, []);
        assertEquals(host.journalEntries(journal).filter((entry) => entry.kind === "error"), []);
        assertEquals(rootResult(host), { status: "done", output: "test fixed", commit: "passing" });
        const settlements = host.requests("append").flatMap(({ entries }) => entries)
          .filter((entry) => entry.kind === "settle" && encodeKey(entry.key) === `${journal}/$settle`);
        assertEquals(settlements.length, 1);
        assertEquals(root.issues, []);
      } else {
        assertEquals(uncaught, [refusal]);
        assertEquals(rootResult(host), undefined);
      }
      assertEquals(host.requests("turn").map((request) => request.key), [turnKey(agent, 1), key]);
    } finally {
      checkStarted.resolve();
      releaseCheck.resolve(true);
      root.unmount();
      await root.idle();
      host.shutdown();
    }
  });
}

Deno.test("a legacy in-flight turn can recover with its recorded input and current cap", async () => {
  const host = new CoderHost([{ status: "completed", output: "test fixed", commit: "passing" }]);
  const counts: Counts = { harness: 0, prompt: 0 };
  let root: AtomalRoot | undefined;
  try {
    const spec = {
      model: "original-model",
      worktree: "original-worktree",
      sandbox: "read-only" as const,
      instructions: "Original durable instructions.",
      allowHosts: [],
    };
    host.hostAppend(journal, { key: threadKey(agent), kind: "read", payload: { value: spec } });
    const key = turnKey(agent, 1);
    host.hostAppend(journal, {
      key: inputKey(key),
      kind: "read",
      payload: { value: { turn: "", input: "recorded prompt" } },
    });

    root = await openRoot(host, journal, 1, { watchMs: 5 });
    root.render(<Harness counts={counts} maxTurns={4} maxTokens={90} />);
    await waitFor(() => rootResult(host) !== undefined, "the legacy turn to settle");
    assertEquals(host.requests("turn"), [{
      journal,
      epoch: 1,
      key,
      agent: spec,
      input: "recorded prompt",
      reserveTokens: 90,
    }]);
    assertEquals(rootResult(host), { status: "done", output: "test fixed", commit: "passing" });
    assertEquals(root.issues, []);
  } finally {
    root?.unmount();
    await root?.idle();
    host.shutdown();
  }
});

Deno.test("an output that does not parse gives the agent another turn", async () => {
  const Verdict = z.object({ ok: z.boolean(), reasons: z.array(z.string()) });
  const host = new CoderHost([
    { status: "completed", output: "Looks good to me.", commit: "base" },
    { status: "completed", output: '```json\n{"ok":true,"reasons":[]}\n```', commit: "base" },
  ]);
  const element = (counts: Counts) => <Harness counts={counts} maxTurns={3} schema={Verdict} />;
  try {
    await runLive(host, element);
    const [first, second] = host.requests("turn");
    assert(first.agent.instructions.includes("only a JSON value matching this JSON Schema"));
    assert(first.agent.instructions.includes('"reasons"'));
    assertEquals(second.input, "Output\nThe last turn's output did not match the schema.");
    assertEquals(rootResult(host), { status: "done", output: { ok: true, reasons: [] }, commit: "base" });
    await assertRecovers(host, element);
  } finally {
    host.shutdown();
  }
});

/** Suspends the agent's prompt for good once a turn is recorded: the agent is hidden from then on. */
function HoldAfterFirstTurn({ maxTurns }: { maxTurns: number }): ReactNode {
  const { turnsLeft } = useBudget();
  if (turnsLeft < maxTurns) step("hold", () => new Promise<Json>(() => {}));
  return null;
}

Deno.test("a hidden agent starts no new turn", async () => {
  const host = new CoderHost([
    { status: "completed", output: "first edit", commit: "first" },
    { status: "completed", output: "test fixed", commit: "passing" },
  ]);
  const root = createRoot(host, journal, 1, { watchMs: 5 });
  try {
    root.render(
      <CodexAgent name="coder" model="gpt-5" maxTurns={4} worktree="fix-parse" until={passes}>
        <Turn>
          <HoldAfterFirstTurn maxTurns={4} />
        </Turn>
      </CodexAgent>,
    );
    await waitFor(() => host.journalEntries(journal).some((e) => e.kind === "turn"), "the first turn");
    await tick(150);
    await root.idle();
    assertEquals(root.issues, []);
    const check = host.journalEntries(journal).find((e) =>
      e.kind === "read" && encodeKey(e.key.slice(0, -1)) === encodeKey(untilScope(agent, 1))
    );
    assertEquals(
      (check?.payload as { value: { code: number } } | undefined)?.value.code,
      1,
      "the check failed",
    );
    assertEquals(
      host.requests("turn").length,
      1,
      "the check failed, but the hidden agent took no second turn",
    );
    assertEquals(host.journalEntries(journal).filter((e) => e.kind === "settle"), []);
  } finally {
    root.unmount();
    await root.idle();
    host.shutdown();
  }
});
