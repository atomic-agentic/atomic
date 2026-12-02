import assert from "node:assert/strict";
import { z } from "zod";
import {
  Agent,
  IpcHostClient,
  LocalDurableHost,
  type NativeHostBinding,
  NativeHostClient,
  Output,
  Result,
  run,
  Sequence,
  serveHostOverStream,
  Session,
  Stable,
  stream,
  Tool,
  Untrusted,
} from "../src/index.ts";
import { orders } from "../../../examples/next-integrated/web/lib/pickupOrder.ts";
import { PickupBrief, ShiftBrief } from "../../../examples/next-integrated/web/app/agents/pickup.tsx";
import { draftAction } from "../../../examples/next-integrated/web/app/actions.tsx";

interface CapturedRequest {
  model: string;
  messages: Array<{ role: string; content?: string | null; tool_calls?: unknown[] }>;
  tools?: Array<{ function: { name: string } }>;
  response_format?: { json_schema?: { strict?: boolean; schema?: Record<string, unknown> } };
}

function startMockModelServer(
  handler?: (req: CapturedRequest, index: number, raw: Request) => Promise<Response> | Response,
) {
  const requests: CapturedRequest[] = [];
  const server = Deno.serve({ hostname: "127.0.0.1", port: 0, onListen() {} }, async (raw) => {
    const body = (await raw.json()) as CapturedRequest;
    const idx = requests.length;
    requests.push(body);
    if (handler) return await handler(body, idx, raw);

    const allText = body.messages.map((m) => m.content ?? "").join("\n");
    const hasToolResult = body.messages.some((m) => m.role === "tool");
    const hasInventoryTool = body.tools?.some((t) => t.function.name === "check_inventory") ?? false;

    if (allText.includes("One reel picked. Second reel missing.")) {
      if (!hasToolResult && hasInventoryTool) {
        return Response.json({
          id: `chat-${idx}`,
          choices: [
            {
              message: {
                role: "assistant",
                content: null,
                tool_calls: [
                  {
                    id: "call_inv_1",
                    type: "function",
                    function: { name: "check_inventory", arguments: "{}" },
                  },
                ],
              },
            },
          ],
          usage: { prompt_tokens: 42, completion_tokens: 14 },
        });
      }
      return Response.json({
        id: `chat-${idx}`,
        choices: [
          {
            message: {
              role: "assistant",
              content: JSON.stringify({
                draft:
                  "Inventory lists three reels. Verify the second reel before releasing the pickup.",
                evidence: "One reel picked. Second reel missing.",
              }),
            },
          },
        ],
        usage: { prompt_tokens: 68, completion_tokens: 28 },
      });
    }

    if (allText.includes("Second reel has a bent flange.")) {
      return Response.json({
        id: `chat-${idx}`,
        choices: [
          {
            message: {
              role: "assistant",
              content: JSON.stringify({
                draft: "Inspect the bent flange before the second pick.",
                evidence: "Second reel has a bent flange.",
              }),
            },
          },
        ],
        usage: { prompt_tokens: 40, completion_tokens: 22 },
      });
    }

    if (allText.includes("Both reels picked and labeled.")) {
      return Response.json({
        id: `chat-${idx}`,
        choices: [
          {
            message: {
              role: "assistant",
              content: JSON.stringify({
                draft: "Confirm the two labeled reels with the incoming shift.",
                evidence: "Both reels picked and labeled.",
              }),
            },
          },
        ],
        usage: { prompt_tokens: 38, completion_tokens: 20 },
      });
    }

    return Response.json({ error: "No recorded sample" }, { status: 422 });
  });

  const addr = server.addr as Deno.NetAddr;
  const baseUrl = `http://127.0.0.1:${addr.port}`;
  return {
    baseUrl,
    requests,
    close: () => server.shutdown(),
  };
}

Deno.test("a Tool without a schema accepts only an empty argument object", async () => {
  const mock = startMockModelServer((_body, turn) => {
    const tool_calls = ["{}", '{"city":"Bergen"}'].map((args, index) => ({
      id: `call_${index}`,
      type: "function",
      function: { name: "check_weather", arguments: args },
    }));
    const message = turn === 0
      ? { role: "assistant", content: null, tool_calls }
      : { role: "assistant", content: "Done" };
    return Response.json({ choices: [{ message }] });
  });
  const host = new LocalDurableHost({ endpoint: { baseUrl: mock.baseUrl, model: "sample" } });
  let reads = 0;
  try {
    await run(
      <Agent maxTurns={2}>
        <Tool name="check_weather" description="Read sample weather." execute={() => {
          reads++;
          return { temperatureC: 8 };
        }} />
      </Agent>,
      { host },
    );
    assert.equal(reads, 1);
    const replies = mock.requests[1].messages.filter((message) => message.role === "tool");
    assert.equal(replies.length, 2);
    assert.match(replies[0].content!, /"temperatureC":8/);
    assert.match(replies[1].content!, /Invalid arguments.*Unrecognized key.*city/);
  } finally {
    await host.shutdown();
    await mock.close();
  }
});

Deno.test("PickupBrief: two-turn tool call for incomplete pick (CS-1042)", async () => {
  const mock = startMockModelServer();
  const host = new LocalDurableHost({ endpoint: { baseUrl: mock.baseUrl, model: "pickup-sample" } });
  try {
    let inventoryReads = 0;
    const result = await run(
      <PickupBrief
        order={orders[0]}
        note={orders[0].note}
        lookupInventory={async () => {
          inventoryReads++;
          return { onHand: 3 };
        }}
      />,
      { host, schema: ShiftBrief },
    );

    assert.equal(result.turns, 2);
    assert.equal(result.toolCalls, 1);
    assert.equal(inventoryReads, 1);
    assert.equal(result.output.evidence, orders[0].note);
    assert.match(result.output.draft, /three reels/i);
    assert.equal(result.usage.inputTokens, 110);
    assert.equal(result.usage.outputTokens, 42);

    // Both model requests share identical stable instructions & tool definitions (prompt cache safe).
    assert.equal(mock.requests.length, 2);
    assert.equal(mock.requests[0].messages[0].content, mock.requests[1].messages[0].content);
    assert.deepEqual(mock.requests[0].tools, mock.requests[1].tools);
    assert.equal(mock.requests[0].tools?.[0].function.name, "check_inventory");
    // Untrusted data is cryptographically fenced.
    assert.match(mock.requests[0].messages[1].content ?? "", /<<<untrusted [0-9a-f]{16}/);
    // Turn 2 carries the fenced tool output.
    const toolMsg = mock.requests[1].messages.find((m) => m.role === "tool");
    assert.ok(toolMsg?.content?.includes('"onHand":3'));
    assert.match(toolMsg?.content ?? "", /<<<untrusted [0-9a-f]{16}/);
  } finally {
    await host.shutdown();
    await mock.close();
  }
});

Deno.test("PickupBrief: single-turn complete pick omits check_inventory tool (CS-1043)", async () => {
  const mock = startMockModelServer();
  const host = new LocalDurableHost({ endpoint: { baseUrl: mock.baseUrl, model: "pickup-sample" } });
  try {
    const result = await run(<PickupBrief order={orders[1]} note={orders[1].note} />, {
      host,
      schema: ShiftBrief,
    });
    assert.equal(result.turns, 1);
    assert.equal(result.toolCalls, 0);
    assert.equal(result.output.evidence, orders[1].note);
    assert.equal(mock.requests[0].tools, undefined);
  } finally {
    await host.shutdown();
    await mock.close();
  }
});

Deno.test("Output validate triggers automatic bounded repair turn on quote mismatch", async () => {
  const mock = startMockModelServer((body, idx) => {
    if (idx === 0) {
      // Turn 1: model hallucinates a paraphrase instead of quoting verbatim.
      return Response.json({
        id: "repair-1",
        choices: [
          {
            message: {
              role: "assistant",
              content: JSON.stringify({
                draft: "Inspect the bent flange before the second pick.",
                evidence: "Flange looks damaged.",
              }),
            },
          },
        ],
        usage: { prompt_tokens: 30, completion_tokens: 15 },
      });
    }
    // Turn 2: verify corrective feedback arrived, then return valid verbatim quote.
    const feedback = body.messages[body.messages.length - 1]?.content ?? "";
    assert.match(feedback, /Evidence must quote the associate note verbatim/);
    return Response.json({
      id: "repair-2",
      choices: [
        {
          message: {
            role: "assistant",
            content: JSON.stringify({
              draft: "Inspect the bent flange before the second pick.",
              evidence: "Second reel has a bent flange.",
            }),
          },
        },
      ],
      usage: { prompt_tokens: 55, completion_tokens: 18 },
    });
  });
  const host = new LocalDurableHost({ endpoint: { baseUrl: mock.baseUrl, model: "pickup-sample" } });
  try {
    const events: string[] = [];
    const result = await run(
      <PickupBrief order={orders[0]} note="Second reel has a bent flange." />,
      {
        host,
        schema: ShiftBrief,
        onEvent: (e) => events.push(e.type),
      },
    );
    assert.equal(result.turns, 2);
    assert.equal(result.output.evidence, "Second reel has a bent flange.");
    assert.ok(events.includes("repair"));
  } finally {
    await host.shutdown();
    await mock.close();
  }
});

Deno.test("Durability: resuming a journal replays Turn 1 and tool read without re-executing either", async () => {
  const mock = startMockModelServer();
  const host = new LocalDurableHost({ endpoint: { baseUrl: mock.baseUrl, model: "pickup-sample" } });
  const journalId = "durable-pickup-1";
  try {
    // Simulate a crash that happened right after Turn 1 + check_inventory tool read were journaled.
    await host.createJournal({ journal: journalId, durable: true });
    const claim = await host.claim({ journal: journalId, worker: "crashed-worker", ttlMs: 60_000 });
    assert.equal(claim.status, "held");
    await host.append({
      journal: journalId,
      epoch: claim.epoch,
      entries: [
        {
          key: [{ name: journalId }, { name: "pickup-brief" }, { name: "$turn", id: "1" }],
          kind: "turn",
          payload: {
            status: "completed",
            output: "",
            toolCalls: [{ id: "call_inv_1", name: "check_inventory", arguments: {} }],
            usage: { inputTokens: 42, outputTokens: 14 },
            threadId: "t-1",
            turnId: "t-1",
            engine: "lite",
          },
        },
        {
          key: [{ name: journalId }, { name: "pickup-brief" }, { name: "$tool", id: "1:call_inv_1" }],
          kind: "read",
          payload: { toolCallId: "call_inv_1", name: "check_inventory", value: { onHand: 3 } },
        },
      ],
    });

    let inventoryExecutions = 0;
    const result = await run(
      <PickupBrief
        order={orders[0]}
        note={orders[0].note}
        lookupInventory={async () => {
          inventoryExecutions++;
          return { onHand: 999 };
        }}
      />,
      { host, journalId, schema: ShiftBrief },
    );

    // Tool was NEVER re-executed, and ONLY Turn 2 hit the model endpoint!
    assert.equal(inventoryExecutions, 0);
    assert.equal(mock.requests.length, 1);
    assert.equal(result.turns, 2);
    assert.equal(result.toolCalls, 1);
    assert.match(result.output.draft, /three reels/i);
  } finally {
    await host.shutdown();
    await mock.close();
  }
});

Deno.test("Cancellation: AbortSignal cancels in-flight model turn immediately across Host IPC", async () => {
  const started = Promise.withResolvers<void>();
  const backendAborted = Promise.withResolvers<void>();
  const releaseServer = Promise.withResolvers<void>();
  const mock = startMockModelServer(async () => {
    started.resolve();
    await releaseServer.promise;
    return Response.json({ error: "closed" }, { status: 499 });
  });
  const baseHost = new LocalDurableHost({ endpoint: { baseUrl: mock.baseUrl, model: "pickup-sample" } });
  // Wrap `turn` to observe the backend Host's AbortSignal firing via IPC `cancel(callId)`.
  const observedHost = {
    ...baseHost,
    hello: baseHost.hello.bind(baseHost),
    createJournal: baseHost.createJournal.bind(baseHost),
    claim: baseHost.claim.bind(baseHost),
    append: baseHost.append.bind(baseHost),
    fold: baseHost.fold.bind(baseHost),
    close: baseHost.close.bind(baseHost),
    cancel: baseHost.cancel.bind(baseHost),
    subscribe: baseHost.subscribe.bind(baseHost),
    shutdown: baseHost.shutdown.bind(baseHost),
    turn(req: Parameters<typeof baseHost.turn>[0], signal?: AbortSignal) {
      signal?.addEventListener("abort", () => backendAborted.resolve(), { once: true });
      return baseHost.turn(req, signal);
    },
  };

  const c2s = new TransformStream<Uint8Array, Uint8Array>();
  const s2c = new TransformStream<Uint8Array, Uint8Array>();
  const serverLoop = serveHostOverStream(observedHost, c2s.readable, s2c.writable);
  const ipcHost = new IpcHostClient(s2c.readable, c2s.writable);

  try {
    const controller = new AbortController();
    const pending = run(<PickupBrief order={orders[1]} note={orders[1].note} />, {
      host: ipcHost,
      signal: controller.signal,
    });
    await started.promise;
    controller.abort(new Error("Caller cancelled request"));
    await assert.rejects(pending, /Caller cancelled request/);
    // Proves `IpcHostClient` sent `cancel(callId)` and aborted the backend turn immediately!
    await backendAborted.promise;
  } finally {
    releaseServer.resolve();
    await ipcHost.shutdown();
    await serverLoop;
    await baseHost.shutdown();
    await mock.close();
  }
});

Deno.test("Concurrency: simultaneous runs have isolated journals and failures do not leak", async () => {
  const mock = startMockModelServer();
  const host = new LocalDurableHost({ endpoint: { baseUrl: mock.baseUrl, model: "pickup-sample" } });
  try {
    const [missing, unknown, complete] = await Promise.allSettled([
      run(<PickupBrief order={orders[0]} note={orders[0].note} />, { host, schema: ShiftBrief }),
      run(<PickupBrief order={orders[0]} note="Unrecorded note" />, { host, schema: ShiftBrief }),
      run(<PickupBrief order={orders[1]} note={orders[1].note} />, { host, schema: ShiftBrief }),
    ]);

    assert.equal(missing.status, "fulfilled");
    assert.equal(unknown.status, "rejected");
    assert.equal(complete.status, "fulfilled");
    if (missing.status === "fulfilled" && complete.status === "fulfilled") {
      assert.notEqual(missing.value.journalId, complete.value.journalId);
      assert.equal(missing.value.turns, 2);
      assert.equal(complete.value.turns, 1);
    }
  } finally {
    await host.shutdown();
    await mock.close();
  }
});

Deno.test("Streaming + Canonical IPC Host transport: full 2-turn PickupBrief over NDJSON wire", async () => {
  const mock = startMockModelServer();
  const backend = new LocalDurableHost({ endpoint: { baseUrl: mock.baseUrl, model: "pickup-sample" } });

  const clientToServer = new TransformStream<Uint8Array, Uint8Array>();
  const serverToClient = new TransformStream<Uint8Array, Uint8Array>();
  const serverLoop = serveHostOverStream(backend, clientToServer.readable, serverToClient.writable);
  const ipcHost = new IpcHostClient(serverToClient.readable, clientToServer.writable);

  try {
    const hello = await ipcHost.hello({ protocol: 1, worker: "next-integrated-test" });
    assert.equal(hello.host, "atomic-local-sqlite");

    const seenEvents: string[] = [];
    let finalOutput: z.infer<typeof ShiftBrief> | undefined;
    let transport: string | undefined;

    for await (const item of stream(<PickupBrief order={orders[0]} note={orders[0].note} />, {
      host: ipcHost,
      schema: ShiftBrief,
    })) {
      if (item.kind === "event") {
        seenEvents.push(item.event.type);
      } else {
        finalOutput = item.result.output;
        transport = item.result.transport;
      }
    }

    assert.equal(transport, "ipc");
    assert.equal(finalOutput?.evidence, orders[0].note);
    assert.ok(seenEvents.includes("turn:start"));
    assert.ok(seenEvents.includes("tool:call"));
    assert.ok(seenEvents.includes("tool:result"));
    assert.ok(seenEvents.includes("turn:done"));
    assert.ok(seenEvents.includes("run:done"));
  } finally {
    await ipcHost.shutdown();
    await serverLoop;
    await backend.shutdown();
    await mock.close();
  }
});

Deno.test("Inline <Agent> TSX and <Sequence> workflow work directly with run()", async () => {
  const mock = startMockModelServer(() =>
    Response.json({
      id: "inline-1",
      choices: [{ message: { role: "assistant", content: JSON.stringify({ summary: "Ready for shift." }) } }],
      usage: { prompt_tokens: 12, completion_tokens: 6 },
    })
  );
  const host = new LocalDurableHost({ endpoint: { baseUrl: mock.baseUrl, model: "pickup-sample" } });
  const Summary = z.object({ summary: z.string() }).strict();
  try {
    // 1. Zero-boilerplate inline <Agent>
    const inline = await run(
      <Agent name="inline-summary" maxTurns={1}>
        <Stable>Summarize in one sentence.</Stable>
        <Session>
          <Untrusted source="note">Both reels picked.</Untrusted>
        </Session>
        <Output schema={Summary} />
      </Agent>,
      { host, schema: Summary },
    );
    assert.equal(inline.output.summary, "Ready for shift.");

    // 2. Multi-step <Sequence> scales up on the exact same runtime
    const seq = await run(
      <Sequence>
        <Result key="prepare" value={{ step: 1 }} />
        <Agent key="summarize" maxTurns={1}>
          <Stable>Summarize.</Stable>
          <Output schema={Summary} />
        </Agent>
      </Sequence>,
      { host, schema: Summary },
    );
    assert.equal(seq.output.summary, "Ready for shift.");
  } finally {
    await host.shutdown();
    await mock.close();
  }
});

Deno.test("NativeHostClient contract: async call(), push subscribe(), and cancel() match crates/atomic-napi", async () => {
  const mock = startMockModelServer();
  const backend = new LocalDurableHost({ endpoint: { baseUrl: mock.baseUrl, model: "pickup-sample" } });
  const cancelledIds: string[] = [];

  // In-memory stub with the exact ABI exposed by `crates/atomic-napi/src/lib.rs`.
  const listeners = new Set<(json: string) => void>();
  const binding: NativeHostBinding = {
    async call(method, paramsJson, callId) {
      try {
        const params = JSON.parse(paramsJson);
        if (typeof params?.journal === "string") {
          backend.subscribe(params.journal, (ev) => {
            const wire = JSON.stringify(ev);
            listeners.forEach((fn) => fn(wire));
          });
        }
        const fn = backend[method as keyof LocalDurableHost] as (arg: unknown) => Promise<unknown>;
        const result = await fn.call(backend, callId ? { ...params, callId } : params);
        return JSON.stringify({ result: result ?? null });
      } catch (err) {
        return JSON.stringify({
          error: { code: "unavailable", message: err instanceof Error ? err.message : String(err) },
        });
      }
    },
    cancel(callId) {
      cancelledIds.push(callId);
      void backend.cancel(callId);
      return true;
    },
    subscribe(cb) {
      listeners.add(cb);
      return () => listeners.delete(cb);
    },
    async close() {
      await backend.shutdown();
    },
  };

  const nativeHost = new NativeHostClient(binding);
  try {
    const events: string[] = [];
    const res = await run(<PickupBrief order={orders[0]} note={orders[0].note} />, {
      host: nativeHost,
      schema: ShiftBrief,
      onEvent: (e) => events.push(e.type),
    });
    assert.equal(res.transport, "napi");
    assert.equal(res.turns, 2);
    assert.equal(res.toolCalls, 1);
    assert.ok(events.includes("turn:done"));
    await nativeHost.cancel("test-call-id");
    assert.deepEqual(cancelledIds, ["test-call-id"]);
  } finally {
    await nativeHost.shutdown();
    await mock.close();
  }
});

Deno.test("Next.js Server Action (draftAction) works end-to-end", async () => {
  const mock = startMockModelServer();
  const prevUrl = Deno.env.get("ATOMIC_MODEL_BASE_URL");
  const prevModel = Deno.env.get("ATOMIC_MODEL");
  Deno.env.set("ATOMIC_MODEL_BASE_URL", mock.baseUrl);
  Deno.env.set("ATOMIC_MODEL", "test-model");
  // Reset cached default host so it binds to the test server endpoint cleanly.
  delete (globalThis as Record<symbol, unknown>)[Symbol.for("atomic.tsx.defaultHostPromise")];

  try {
    const form = new FormData();
    form.set("orderId", orders[0].id);
    form.set("note", orders[0].note);
    const rendered = await draftAction(null, form);
    const serialized = JSON.stringify(rendered);
    assert.match(serialized, /Shift brief/);
    assert.match(serialized, /Inventory lists three reels/);
    assert.match(serialized, /One reel picked\. Second reel missing\./);
    assert.match(serialized, /2.*agent turn\(s\).*1.*inventory read\(s\)/);
  } finally {
    const cached = await (globalThis as Record<symbol, Promise<{ shutdown?: () => Promise<void> }> | undefined>)[
      Symbol.for("atomic.tsx.defaultHostPromise")
    ];
    await cached?.shutdown?.();
    delete (globalThis as Record<symbol, unknown>)[Symbol.for("atomic.tsx.defaultHostPromise")];
    if (prevUrl === undefined) Deno.env.delete("ATOMIC_MODEL_BASE_URL");
    else Deno.env.set("ATOMIC_MODEL_BASE_URL", prevUrl);
    if (prevModel === undefined) Deno.env.delete("ATOMIC_MODEL");
    else Deno.env.set("ATOMIC_MODEL", prevModel);
    await mock.close();
  }
});

Deno.test("CodexAgent settles after a live turn and provides useBudget()", async () => {
  const { CodexAgent, useBudget, HostError } = await import("../src/index.ts");
  const { encodeKey } = await import("../src/protocol.ts");
  const base = new LocalDurableHost();
  let observedBudget: { turnsLeft: number; tokensLeft: number } | undefined;

  const codexHost: import("../src/protocol.ts").Host = {
    transport: "local",
    hello: base.hello.bind(base),
    createJournal: base.createJournal.bind(base),
    claim: base.claim.bind(base),
    append: base.append.bind(base),
    fold: base.fold.bind(base),
    close: base.close.bind(base),
    subscribe: base.subscribe.bind(base),
    async turn(req: import("../src/protocol.ts").TurnRequest) {
      await base.append({
        journal: req.journal,
        epoch: req.epoch,
        entries: [
          {
            key: req.key,
            kind: "turn",
            payload: {
              status: "completed",
              output: "Patched the bug.",
              usage: { inputTokens: 10, outputTokens: 5 },
              engine: "codex",
            },
          },
        ],
      });
      return { status: "started" };
    },
  };

  function BudgetReader() {
    observedBudget = useBudget();
    return null;
  }

  try {
    const res = await run(
      <CodexAgent name="fixer">
        <BudgetReader />
        Fix the failing test.
      </CodexAgent>,
      { host: codexHost },
    );
    assert.equal(res.output, "Patched the bug.");
    assert.ok(observedBudget !== undefined);
    assert.notEqual(
      encodeKey([{ name: "a", id: "b/c" }]),
      encodeKey([{ name: "a#b" }, { name: "c" }]),
    );
    // Verify serveHostOverStream rejects disallowed RPC methods.
    const c2s = new TransformStream<Uint8Array, Uint8Array>();
    const s2c = new TransformStream<Uint8Array, Uint8Array>();
    const serverDone = serveHostOverStream(base, c2s.readable, s2c.writable);
    const writer = c2s.writable.getWriter();
    const reader = s2c.readable.getReader();
    await writer.write(new TextEncoder().encode(JSON.stringify({ id: 1, method: "shutdown", params: {} }) + "\n"));
    const chunk = await reader.read();
    const reply = JSON.parse(new TextDecoder().decode(chunk.value).trim());
    assert.equal(reply.error?.code, "invalid");
    await writer.close();
    reader.releaseLock();
    await serverDone;
    assert.ok(HostError);
  } finally {
    await base.shutdown();
  }
});
