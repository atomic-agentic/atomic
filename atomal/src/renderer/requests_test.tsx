import { assert, assertEquals, assertInstanceOf } from "@std/assert";
import { Activity, Component, type ReactNode, StrictMode, Suspense, use } from "react";
import type { Key } from "../host.ts";
import { Ask, Cancel, Effect, Prompt, Result } from "./elements.tsx";
import { type AtomalRoot, createRoot, openRoot } from "./root.ts";
import { DuplicateKey, EffectConflict, NotAllowed, ScopePath } from "./runtime.ts";
import { RequestsHost } from "./testing/requests_host.ts";

const journal = "bead-1";
const key = (...names: string[]): Key => [journal, ...names].map((name) => ({ name }));
const sink = { name: "sink", binding: null };
const tick = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms));

async function settle(root: AtomalRoot, ms = 60): Promise<void> {
  await tick(ms);
  await root.idle();
}

function setup() {
  const host = new RequestsHost();
  const caught: unknown[] = [];
  const root = createRoot(host, journal, 1, { onCaughtError: (error) => caught.push(error) });
  return { host, root, caught };
}

class Boundary extends Component<{ children?: ReactNode; fallback?: ReactNode }, { failed: boolean }> {
  override state = { failed: false };
  static getDerivedStateFromError() {
    return { failed: true };
  }
  override render() {
    return this.state.failed ? this.props.fallback : this.props.children;
  }
}

Deno.test("discarded Ask, Cancel and Result issue nothing and commit once in StrictMode", async () => {
  const { host, root } = setup();
  const read = Promise.withResolvers<void>();
  let renders = 0;
  function Requests() {
    renders++;
    return (
      <>
        <Ask
          name="review"
          question="Approve?"
          to="reviewer"
          timeoutMs={500}
          about={{ tool: sink, input: 1 }}
        />
        <Cancel scope="loser" reason="settled" />
        <Result value="done" />
      </>
    );
  }
  function Reader() {
    use(read.promise);
    return null;
  }
  try {
    root.render(
      <StrictMode>
        <Suspense fallback={null}>
          <Requests />
          <Reader />
        </Suspense>
      </StrictMode>,
    );
    await settle(root, 100);
    assert(renders >= 2, "StrictMode rendered the requests before committing them");
    assertEquals(host.calls, []);

    read.resolve();
    await settle(root, 400);
    assertEquals(host.requests("ask"), [{
      journal,
      epoch: 1,
      key: key("review"),
      question: "Approve?",
      to: "reviewer",
      timeoutMs: 500,
      about: { tool: sink, input: 1 },
    }]);
    assertEquals(host.requests("command"), [{
      journal,
      epoch: 1,
      key: key("loser"),
      command: "cancel",
      reason: "settled",
    }]);
    assertEquals(host.requests("append").length, 1);
    assertEquals(root.issues, []);
  } finally {
    root.unmount();
    await root.idle();
  }
});

Deno.test("Suspense hides an Ask without holding it, and removal holds it", async () => {
  const { host, root } = setup();
  const later = Promise.withResolvers<void>();
  function Reader({ suspended }: { suspended: boolean }) {
    if (suspended) use(later.promise);
    return null;
  }
  function App({ suspended }: { suspended: boolean }) {
    return (
      <Suspense fallback={null}>
        <Ask name="review" question="Approve?" />
        <Reader suspended={suspended} />
      </Suspense>
    );
  }
  try {
    root.render(<App suspended={false} />);
    await settle(root);
    const [ask] = root.container.children;
    assert(ask);
    root.render(<App suspended />);
    await settle(root, 100);
    assertEquals(root.container.children, [ask]);
    assertEquals(ask.hidden, true);
    assertEquals(host.holds(), []);
    assertEquals(host.askHeld(key("review")), false);

    root.render(null);
    await settle(root);
    assertEquals(host.requests("ask").length, 1);
    assertEquals(host.holds(), ["review:held"]);
    assertEquals(host.askHeld(key("review")), true);

    root.render(<App suspended={false} />);
    await settle(root);
    assertEquals(host.requests("ask").length, 2);
    assertEquals(host.holds(), ["review:held", "review:back"]);
    assertEquals(host.askHeld(key("review")), false);
    assertEquals(root.issues, []);
  } finally {
    root.unmount();
    await root.idle();
  }
});

Deno.test("Cancel addresses relative and absolute targets and only updates for a new target", async () => {
  const { host, root } = setup();
  let recovered: AtomalRoot | undefined;
  const render = (scope: string | Key | Key[number], reason?: string, target?: Key, reactKey = "first") =>
    root.render(
      <ScopePath segment={{ name: "race" }}>
        <Cancel key={reactKey} scope={scope} target={target} reason={reason} />
      </ScopePath>,
    );
  try {
    render("loser", "first");
    await settle(root);
    render([{ name: "loser" }], "changed");
    await settle(root);
    render({ name: "loser", id: "2" }, "second");
    await settle(root);
    render("ignored", undefined, key("peer"));
    await settle(root);
    render("ignored", "replayed", key("peer"), "remount");
    await settle(root);
    root.render(null);
    await settle(root);

    assertEquals(host.requests("command"), [
      { journal, epoch: 1, key: key("race", "loser"), command: "cancel", reason: "first" },
      {
        journal,
        epoch: 1,
        key: [...key("race"), { name: "loser", id: "2" }],
        command: "cancel",
        reason: "second",
      },
      { journal, epoch: 1, key: key("peer"), command: "cancel" },
      { journal, epoch: 1, key: key("peer"), command: "cancel", reason: "replayed" },
    ]);
    assertEquals(host.journalEntries(journal).map(({ kind, payload }) => ({ kind, payload })), [
      { kind: "command", payload: { command: "cancel", from: "renderer", reason: "first" } },
      { kind: "command", payload: { command: "cancel", from: "renderer", reason: "second" } },
      { kind: "command", payload: { command: "cancel", from: "renderer" } },
    ]);
    assertEquals(host.holds(), []);
    assertEquals(root.issues, []);

    host.setEpoch(journal, 2);
    recovered = await openRoot(host, journal, 2);
    recovered.render(<Cancel scope="ignored" target={key("peer")} reason="recovered" />);
    await settle(recovered);
    assertEquals(host.requests("command").length, 4, "recovery sends no command for the recorded cancel");
    assertEquals(recovered.issues, []);
  } finally {
    root.unmount();
    await root.idle();
    recovered?.unmount();
    await recovered?.idle();
  }
});

Deno.test("Result uses the first settlement on re-render and remount", async () => {
  const { host, root } = setup();
  const settleKey = key("child", "$settle");
  const render = (reactKey: string, value: { a: number; b: number }) =>
    root.render(
      <ScopePath segment={{ name: "child" }}>
        <Result key={reactKey} value={value} />
      </ScopePath>,
    );
  try {
    render("first", { a: 1, b: 2 });
    await settle(root);
    render("first", { b: 2, a: 1 });
    await settle(root);
    assertEquals(host.requests("append").length, 1);
    render("first", { a: 9, b: 2 });
    await settle(root);
    assertEquals(root.issues, [{ kind: "resettled", key: settleKey }]);
    render("remount", { b: 2, a: 1 });
    await settle(root);
    assertEquals(host.requests("append").length, 1, "the recorded settlement handles updates and remounts");
    assertEquals(host.journalEntries(journal).map(({ key, kind, payload }) => ({ key, kind, payload })), [
      { key: settleKey, kind: "settle", payload: { status: "done", output: { a: 1, b: 2 } } },
    ]);
    assertEquals(root.issues, [{ kind: "resettled", key: settleKey }]);
    assertEquals(host.holds(), []);
  } finally {
    root.unmount();
    await root.idle();
  }
});

for (const kind of ["effect", "ask"] as const) {
  Deno.test(`a committed ${kind} conflict renders a boundary fallback and holds the original request`, async () => {
    const { host, root, caught } = setup();
    const render = (value: number) =>
      root.render(
        <>
          <Effect name="outside" tool={sink} input={0} />
          <Boundary fallback={<Effect name="fallback" tool={sink} input={0} />}>
            <Prompt>
              {kind === "effect"
                ? <Effect name="request" tool={sink} input={value} />
                : <Ask name="request" question={value} />}
            </Prompt>
          </Boundary>
        </>,
      );
    try {
      render(1);
      await settle(root);
      render(2);
      await settle(root);
      assertEquals(caught.length, 1);
      assertInstanceOf(caught[0], EffectConflict);
      assertEquals(caught[0].key, key("request"));
      assertEquals(
        host.keys("propose"),
        kind === "effect" ? ["outside", "request", "request", "fallback"] : [
          "outside",
          "fallback",
        ],
      );
      assertEquals(host.requests("ask").map(({ question }) => question), kind === "ask" ? [1, 2] : []);
      assertEquals(host.holds(), ["request:held"]);
      assertEquals(
        kind === "effect" ? host.stage(key("request")) : host.askHeld(key("request")),
        kind === "effect" ? "held" : true,
      );
      assertEquals(root.issues.map(({ kind }) => kind), ["conflict"]);
    } finally {
      root.unmount();
      await root.idle();
    }
  });
}

for (const mode of ["hidden", "visible"] as const) {
  const requests = {
    Effect: <Effect name="send" tool={sink} input={1} />,
    Ask: <Ask name="review" question="Approve?" />,
    Cancel: <Cancel scope="loser" />,
    Result: <Result value="done" />,
  };
  for (const [name, request] of Object.entries(requests)) {
    Deno.test(`${name} under a ${mode} Activity throws NotAllowed before issuing`, async () => {
      const { host, root, caught } = setup();
      try {
        root.render(
          <Boundary fallback={<Prompt>Activity refused</Prompt>}>
            <Activity mode={mode}>{request}</Activity>
          </Boundary>,
        );
        await settle(root, 100);
        assertEquals(host.calls, []);
        assertEquals(caught.length, 1);
        assertInstanceOf(caught[0], NotAllowed);
        assertEquals(root.container.children[0]?.kind, "prompt");
      } finally {
        root.unmount();
        await root.idle();
      }
    });
  }
}

Deno.test("only the second committed request with a duplicate key throws DuplicateKey", async () => {
  const { host, root, caught } = setup();
  try {
    root.render(
      <>
        <Boundary fallback={<Effect name="wrong-fallback" tool={sink} input={1} />}>
          <Effect name="shared" tool={sink} input={1} />
        </Boundary>
        <Boundary fallback={<Prompt>Duplicate refused</Prompt>}>
          <Effect name="shared" tool={sink} input={2} />
        </Boundary>
      </>,
    );
    await settle(root);
    assertEquals(host.requests("propose").map(({ input }) => input), [1]);
    assertEquals(root.issues, [{ kind: "duplicate", key: key("shared") }]);
    assertEquals(caught.length, 1);
    assertInstanceOf(caught[0], DuplicateKey);
    assertEquals(caught[0].key, key("shared"));
    assertEquals(root.container.children.map(({ kind }) => kind), ["request", "prompt"]);
    assertEquals(host.holds(), [], "the rejected instance never owns or holds the winner's proposal");
  } finally {
    root.unmount();
    await root.idle();
  }
});

Deno.test("two attached requests can swap keys when both owners release them in one commit", async () => {
  const { host, root, caught } = setup();
  const render = (swap: boolean) =>
    root.render(
      <>
        <Effect name={swap ? "b" : "a"} tool={sink} input={1} />
        <Effect name={swap ? "a" : "b"} tool={sink} input={1} />
      </>,
    );
  try {
    render(false);
    await settle(root);
    render(true);
    await settle(root);
    assertEquals(host.keys("propose").sort(), ["a", "a", "b", "b"]);
    for (const name of ["a", "b"]) {
      assertEquals(host.holds().filter((hold) => hold.startsWith(name)), [`${name}:held`, `${name}:back`]);
      assertEquals(host.stage(key(name)), "proposed");
    }
    assertEquals(root.issues, []);
    assertEquals(caught, []);
  } finally {
    root.unmount();
    await root.idle();
  }
});

Deno.test("a late conflict does not reach the replacement under the same request key", async () => {
  const { host, root, caught } = setup();
  const propose = host.propose.bind(host);
  const pending = Promise.withResolvers<void>();
  host.propose = async (req) => {
    const result = await propose(req);
    if (req.input === 2) await pending.promise;
    return result;
  };
  const render = (reactKey: string, input: number) =>
    root.render(
      <Boundary fallback={<Prompt>Unexpected conflict</Prompt>}>
        <Effect key={reactKey} name="send" tool={sink} input={input} />
      </Boundary>,
    );
  try {
    render("first", 1);
    await settle(root);
    render("first", 2);
    await tick(60);
    assertEquals(host.requests("propose").map(({ input }) => input), [1, 2]);
    const [removed] = root.container.children;
    render("next", 1);
    await tick(60);
    const [replacement] = root.container.children;
    assert(replacement && replacement !== removed, "the first instance was replaced before the reply");
    pending.resolve();
    await settle(root);
    assertEquals(root.issues.map(({ kind }) => kind), ["conflict"]);
    assertEquals(caught, []);
    assertEquals(root.container.children, [replacement]);
    assertEquals(host.holds(), ["send:held", "send:back"]);
    assertEquals(host.stage(key("send")), "proposed");
  } finally {
    pending.resolve();
    root.unmount();
    await root.idle();
  }
});
