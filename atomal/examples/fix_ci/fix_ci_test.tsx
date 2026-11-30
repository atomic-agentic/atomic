import { assert, assertEquals, assertExists, assertRejects, assertStringIncludes } from "@std/assert";
import type {
  AppendRequest,
  JournalEntry,
  Json,
  OutcomePayload,
  ProposalPayload,
  ProposeRequest,
} from "../../src/host.ts";
import { HostError } from "../../src/host.ts";
import { encodeKey } from "../../src/keys.ts";
import { journalShape, runChaos } from "../../src/renderer/chaos.tsx";
import { createDeliverer } from "../../src/renderer/delivery.ts";
import { createRoot, openRoot } from "../../src/renderer/root.ts";
import { type ScriptedEdit } from "../../src/renderer/testing/example_host.ts";
import { FakeGit, type ShellOutcome } from "../../src/renderer/testing/fake_git.ts";
import { GatedExampleHost } from "../../src/renderer/testing/gated_example_host.ts";
import { FixCI, git, runOptions } from "./fix_ci.tsx";

const journal = "fix-ci";
const alpha = "src/alpha.ts";
const beta = "src/beta.ts";
const shared = "src/shared.ts";
const names = ["alpha", "beta"] as const;
const delay = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms));

class TestGit extends FakeGit {
  constructor() {
    super({ [alpha]: "broken", [beta]: "broken", [shared]: "original" }, []);
  }

  failures(worktree?: string) {
    const files = this.files(this.head(worktree));
    const checks = {
      alpha: files[alpha] === "fixed" && (files[beta] !== "fixed" || files[shared] === "compatible"),
      beta: files[beta] === "fixed",
    };
    return names.filter((id) => !checks[id]).map((id) => ({
      id,
      name: id,
      output: `${id} returned an incorrect result`,
      relatedPaths: [id === "alpha" ? alpha : beta, shared],
    }));
  }

  override shell(args: readonly string[], worktree?: string): ShellOutcome {
    if (args[0] !== "deno" || args[1] !== "test" || args[2] !== "--filter") {
      return super.shell(args, worktree);
    }
    const failed = this.failures(worktree).find(({ name }) => name === args[3]);
    return failed === undefined
      ? { code: 0, stdout: "passed", stderr: "" }
      : { code: 1, stdout: failed.output, stderr: "" };
  }
}

function exampleHost({ exhausted = false, rejected = false } = {}): GatedExampleHost {
  const git = new TestGit();
  const turns: Record<string, ScriptedEdit[]> = {
    "alpha-r0": exhausted ? Array.from({ length: 8 }, () => ({ output: "Still failing." })) : [
      { output: "Fixed alpha.", edits: { [alpha]: "fixed" } },
    ],
    "beta-r0": [
      { output: "Partial beta fix.", edits: { [beta]: "partial" } },
      { output: "Fixed beta.", edits: { [beta]: "fixed" } },
    ],
    // Alpha passes on its own. Once beta is fixed, alpha also needs the shared behavior updated.
    "alpha-r1": [{
      output: "Fixed the interaction with beta.",
      edits: { [alpha]: "fixed", [shared]: "compatible" },
    }],
    [exhausted ? "review@1/reviewer" : "review@2/reviewer"]: [{
      output: JSON.stringify({ ok: !rejected, reasons: rejected ? ["The patch changes behavior."] : [] }),
    }],
  };
  const host = new GatedExampleHost({ git, turns, effects: runOptions.effects, policy: runOptions.policy });
  const read = host.read;
  host.read = async (req) => {
    if (req.connector !== "named" || req.name !== "ci.junit-failures") return await read(req);
    host.record("read", req);
    assertEquals(req.args, { command: ["deno", "test", "--reporter=junit"] });
    return { connector: "named", value: git.failures() };
  };
  return host;
}

function at(host: GatedExampleHost, kind: JournalEntry["kind"], key: string) {
  return host.journalEntries(journal).find((entry) =>
    entry.kind === kind && encodeKey(entry.key) === `${journal}/${key}`
  );
}

function rootResult(host: GatedExampleHost): Json | undefined {
  const entry = at(host, "settle", "$settle");
  return entry === undefined ? undefined : (entry.payload as { output: Json }).output;
}

async function waitFor(ready: () => boolean, what: string): Promise<void> {
  const deadline = performance.now() + 12_000;
  while (!ready()) {
    assert(performance.now() < deadline, `timed out waiting for ${what}`);
    await delay(5);
  }
}

async function atLandGate(host: GatedExampleHost) {
  const key = [{ name: journal }, { name: "land" }];
  await waitFor(() => host.stage(key) === "gated", "landing approval");
  const land = host.requests("propose").find((req) => req.tool.name === git.land.name);
  assertExists(land);
  const proposal = await host.propose(land);
  assert(proposal.status === "existing");
  assertEquals(proposal.stage, "gated");
  assertExists(proposal.gateId);
  assertEquals(host.sink.deliveries.has(proposal.operationId), false);
  assertEquals(host.lands, []);
  assertEquals(at(host, "outcome", "land"), undefined);
  assertEquals(at(host, "settle", "$settle"), undefined);
  return { gateId: proposal.gateId, request: land };
}

async function runLive(
  host: GatedExampleHost,
  answer: "done" | "declined" | "rejected",
): Promise<JournalEntry[]> {
  const errors: unknown[] = [];
  const root = createRoot(host, journal, 1, { watchMs: 5, onUncaughtError: (error) => errors.push(error) });
  try {
    root.render(<FixCI />);
    if (answer !== "rejected") {
      const { gateId } = await atLandGate(host);
      await host.answer({ gateId, status: answer, by: "operator" });
    }
    await waitFor(() => rootResult(host) !== undefined, "Fix CI to settle");
    await root.idle();
    assertEquals([...root.issues, ...root.store.errors, ...errors], []);
  } finally {
    root.unmount();
    await root.idle();
  }
  return [...host.journalEntries(journal)];
}

function checkDeliveries(host: GatedExampleHost, merges: number, landed: boolean) {
  const effects = host.journalEntries(journal).filter((entry) => entry.kind === "proposal");
  assertEquals(
    effects.map(({ key }) => key.at(-1)),
    [...Array.from({ length: merges }, (_, attempt) => ({ name: "merge", attempt })), { name: "land" }],
  );
  for (const [index, entry] of effects.entries()) {
    const { operationId } = entry.payload as unknown as ProposalPayload;
    assertEquals(host.sink.deliveries.get(operationId), index < merges || landed ? 1 : undefined);
  }
  assertEquals(host.sink.deliveries.size, merges + Number(landed));
  assertEquals(host.lands, landed ? [host.git.main] : []);
}

function checkRoundDeliveries(host: GatedExampleHost, rounds: number, lastSkipped: string[] = []) {
  for (let round = 0; round < rounds; round++) {
    const outcome = at(host, "outcome", `merge@${round}`);
    assertExists(outcome);
    const deliveries = host.journalEntries(journal).filter((entry) =>
      entry.kind === "delivery" && entry.answers === outcome.seq
    );
    assertEquals(deliveries.map(({ payload }) => payload), [{
      sets: [
        {
          key: [{ name: journal }, { name: "$state", id: "skipped" }],
          value: round === rounds - 1 ? lastSkipped : [],
        },
        { key: [{ name: journal }, { name: "$state", id: "round" }], value: round + 1 },
      ],
    }]);
  }
}

Deno.test("Fix CI merges each round, reviews the combined diff, and waits for landing approval", async () => {
  const host = exampleHost();
  try {
    await runLive(host, "done");
    assertEquals(rootResult(host), { status: "committed", sha: host.git.main });
    checkDeliveries(host, 2, true);
    checkRoundDeliveries(host, 2);
    const turns = host.requests("turn");
    assertEquals(turns.filter(({ agent }) => agent.worktree === "alpha-r0").length, 1);
    const betaTurns = turns.filter(({ agent }) => agent.worktree === "beta-r0");
    assertEquals(betaTurns.length, 2);
    assertStringIncludes(betaTurns[1].input, "beta returned an incorrect result");
    assertEquals(turns.filter(({ agent }) => agent.worktree === "alpha-r1").length, 1);
    const reviewers = turns.filter(({ agent }) => agent.worktree === "review@2/reviewer");
    assertEquals(reviewers.length, 1);
    const [reviewer] = reviewers;
    assertEquals(reviewer.agent.sandbox, "read-only");
    for (const path of [alpha, beta, shared]) assertStringIncludes(reviewer.input, path);
    const land = host.requests("propose").find((req) => req.tool.name === git.land.name);
    assertExists(land);
    assertEquals(land.input, {
      tree: host.git.main,
      message: "fix: failing tests",
      skipped: [],
      unresolved: [],
    });
    assertEquals((host.git as TestGit).failures(), []);
  } finally {
    host.shutdown();
  }
});

Deno.test("Fix CI records the exhausted coder as skipped and lands the other fix", async () => {
  const host = exampleHost({ exhausted: true });
  try {
    await runLive(host, "done");
    assertEquals(rootResult(host), { status: "committed", sha: host.git.main });
    checkDeliveries(host, 1, true);
    checkRoundDeliveries(host, 1, ["alpha"]);
    const coder = at(host, "settle", "coders@0/alpha-r0/coder/$settle");
    assertExists(coder);
    assertEquals((coder.payload as { status: string }).status, "out-of-budget");
    assertEquals(host.requests("turn").filter(({ agent }) => agent.worktree === "alpha-r0").length, 8);
    const land = host.requests("propose").find(({ tool }) => tool.name === git.land.name);
    assertExists(land);
    assertEquals(land.input, {
      tree: host.git.main,
      message: "fix: failing tests",
      skipped: ["alpha"],
      unresolved: [],
    });
  } finally {
    host.shutdown();
  }
});

Deno.test("Fix CI records a declined gate without a landing delivery", async () => {
  const host = exampleHost();
  try {
    await runLive(host, "declined");
    assertEquals(rootResult(host), { status: "declined" });
    checkDeliveries(host, 2, false);
    const outcome = at(host, "outcome", "land");
    assertExists(outcome);
    assertEquals((outcome.payload as unknown as OutcomePayload).status, "declined");
  } finally {
    host.shutdown();
  }
});

Deno.test("Fix CI records a rejected review without proposing a landing", async () => {
  const host = exampleHost({ rejected: true });
  try {
    await runLive(host, "rejected");
    assertEquals(rootResult(host), { status: "rejected", reasons: ["The patch changes behavior."] });
    assertEquals(at(host, "proposal", "land"), undefined);
    assertEquals([...host.sink.deliveries.values()], [1, 1]);
    assertEquals(host.lands, []);
  } finally {
    host.shutdown();
  }
});

Deno.test("Fix CI replays without turns, reads, proposals, new entries, or another callback", async () => {
  const host = exampleHost();
  let replay: Awaited<ReturnType<typeof openRoot>> | undefined;
  try {
    const before = await runLive(host, "done");
    const calls = host.calls.length;
    let callbacks = 0;
    replay = await openRoot(host, journal, 1, {
      watchMs: 5,
      deliver: (store) => {
        const deliver = createDeliverer(store);
        return (entry, callback) =>
          deliver(entry, () => {
            callbacks++;
            callback();
          });
      },
    });
    replay.render(<FixCI />);
    await waitFor(
      () => host.calls.slice(calls).some(({ method }) => method === "append"),
      "root result replay",
    );
    await replay.idle();
    assertEquals(replay.issues, []);
    assertEquals(replay.store.errors, []);
    assertEquals(host.journalEntries(journal), before);
    assertEquals(callbacks, 0);
    checkDeliveries(host, 2, true);

    // The host config currently repeats the root Result append when it mounts on a recovered root.
    const made = host.calls.slice(calls).filter(({ method }) => method !== "fold");
    assertEquals(made.map(({ method }) => method), ["append"]);
    assertEquals((made[0].req as unknown as AppendRequest).entries, [{
      key: [{ name: journal }, { name: "$settle" }],
      kind: "settle",
      payload: { status: "done", output: { status: "committed", sha: host.git.main } },
    }]);
  } finally {
    replay?.unmount();
    await replay?.idle();
    host.shutdown();
  }
});

Deno.test("Fix CI under chaos records the same journal shape and sink deliveries", async () => {
  const plainHost = exampleHost();
  const chaosHost = exampleHost();
  try {
    const plain = await runLive(plainHost, "done");
    const [chaos] = await Promise.all([
      runChaos({
        host: chaosHost,
        journal,
        epoch: 1,
        element: <FixCI />,
        seed: 7,
        remounts: 1,
        remountEveryMs: 40,
        settleMs: 6_000,
      }),
      (async () => {
        const { gateId } = await atLandGate(chaosHost);
        await chaosHost.answer({ gateId, status: "done", by: "operator" });
      })(),
    ]);
    assertEquals(chaos.issues, []);
    assert(chaos.remounts >= 1, "the tree was remounted");
    assertEquals(rootResult(chaosHost), { status: "committed", sha: chaosHost.git.main });
    assertEquals(journalShape(chaos.entries), journalShape(plain));
    checkDeliveries(chaosHost, 2, true);
  } finally {
    plainHost.shutdown();
    chaosHost.shutdown();
  }
});

Deno.test("the example ledger checks the intent cap on new proposals and after gate answers", async () => {
  const host = new GatedExampleHost({ git: new TestGit(), effects: runOptions.effects, turns: {} });
  function request(name: string, tool: ProposeRequest["tool"], input: Json): ProposeRequest {
    return { journal, epoch: 1, key: [{ name: journal }, { name }], tool, input };
  }

  try {
    const tree = host.git.main;
    const land = request("land", git.land, { tree });
    const gated = await host.propose({ ...land, approval: "always" });
    assert(gated.status === "new");
    assertEquals(gated.stage, "gated");
    assertExists(gated.gateId);
    const conflict = await host.propose({ ...land, input: { tree: "changed" } });
    assertEquals(conflict.status, "conflict");
    assertEquals(host.sink.deliveries.size, 0);
    const second = await host.propose({ ...request("second", git.land, { tree }), approval: "always" });
    assert(second.status === "new");
    assertEquals(second.stage, "gated");
    assertExists(second.gateId);
    await host.answer({ gateId: gated.gateId, status: "done", by: "operator" });
    await assertRejects(
      () => host.answer({ gateId: gated.gateId!, status: "done", by: "operator" }),
      HostError,
      `Gate has already been answered: ${gated.gateId}`,
    );
    await host.answer({ gateId: second.gateId, status: "done", by: "operator" });
    assertEquals(host.sink.deliveries.get(gated.operationId), 1);
    assertEquals(host.sink.deliveries.has(second.operationId), false);
    assertEquals(host.lands, [tree]);

    for (let index = 0; index < 4; index++) {
      const proposed = await host.propose(request(`merge-${index}`, git.merge, { commits: [] }));
      assert(proposed.status === "new");
      assertEquals(proposed.stage, index < 3 ? "done" : "refused");
      assertEquals(host.sink.deliveries.get(proposed.operationId), index < 3 ? 1 : undefined);
    }
    for (const name of ["second", "merge-3"]) {
      const refusal = at(host, "outcome", name);
      assertExists(refusal);
      const { status, reason } = refusal.payload as unknown as OutcomePayload;
      assertEquals({ status, reason }, { status: "refused", reason: "Effect max cap reached" });
    }
  } finally {
    host.shutdown();
  }
});

Deno.test("changed integration tree fails the approved landing and needs attention", async () => {
  const host = exampleHost();
  const root = createRoot(host, journal, 1, { watchMs: 5 });
  try {
    root.render(<FixCI />);
    const { gateId } = await atLandGate(host);
    host.git.checkout("unexpected-change", host.git.main);
    host.git.commit("unexpected-change", { "src/unreviewed.ts": "unexpected change" });
    host.git.merge("unexpected-change");
    await host.answer({ gateId, status: "done", by: "operator" });
    await waitFor(() => rootResult(host) !== undefined, "Fix CI to settle");
    assertEquals(rootResult(host), { status: "needs-attention" });
    const outcome = at(host, "outcome", "land");
    assertExists(outcome);
    const { status, reason } = outcome.payload as unknown as OutcomePayload;
    assertEquals({ status, reason }, {
      status: "failed",
      reason: "Error: git.land tree does not match the approved tree",
    });
    assertEquals(host.lands, []);
    assertEquals([...host.sink.deliveries.values()], [1, 1, 1]);
  } finally {
    root.unmount();
    await root.idle();
    host.shutdown();
  }
});
