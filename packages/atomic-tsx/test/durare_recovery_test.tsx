// End-to-end crash & error recovery verification against the compiled Rust `atomic-host-ipc`
// binary backed by real `atomic-durable::Durare` on SQLite.

import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import { HostError, run, spawnAtomicHost } from "../src/index.ts";
import { orders } from "../../../examples/next-integrated/web/lib/pickupOrder.ts";
import { PickupBrief, ShiftBrief } from "../../../examples/next-integrated/web/app/agents/pickup.tsx";

const HOST_BIN = new URL(
  "../../../target/debug/atomic-host-ipc",
  import.meta.url,
).pathname;

function startFaultyModelServer() {
  let failTurn2 = true;
  const requests: Array<{ turn: number; messages: Array<{ role: string; content?: string | null }> }> = [];

  const server = Deno.serve({ hostname: "127.0.0.1", port: 0, onListen() {} }, async (raw) => {
    const body = (await raw.json()) as {
      messages: Array<{ role: string; content?: string | null }>;
      tools?: Array<{ function: { name: string } }>;
    };
    const hasToolResult = body.messages.some((m) => m.role === "tool");
    const turn = hasToolResult ? 2 : 1;
    requests.push({ turn, messages: body.messages });

    if (turn === 1) {
      return Response.json({
        id: "durare-turn-1",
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

    if (failTurn2) {
      // Trigger a real transient model error on Turn 2 AFTER Turn 1 and check_inventory committed!
      return Response.json(
        { error: "Injected upstream 503 outage on Turn 2" },
        { status: 503 },
      );
    }

    return Response.json({
      id: "durare-turn-2",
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
  });

  const addr = server.addr as Deno.NetAddr;
  return {
    baseUrl: `http://127.0.0.1:${addr.port}`,
    requests,
    setHealthy() {
      failTurn2 = false;
    },
    close: () => server.shutdown(),
  };
}

Deno.test("Real Durare recovery: Turn-2 error + SIGKILL resumes without re-running Turn 1 or check_inventory", async () => {
  const tmpDir = await Deno.makeTempDir({ prefix: "atomic-durare-recovery-" });
  const dbPath = `${tmpDir}/durare.sqlite`;
  const journalId = "pickup-durare-recovery-1";
  const model = startFaultyModelServer();
  let inventoryCalls = 0;

  try {
    // --- PHASE 1: Process 1 executes Turn 1 + check_inventory, fails on Turn 2, then gets SIGKILLed ---
    const proc1 = spawnAtomicHost({
      binaryPath: HOST_BIN,
      dbPath,
      env: {
        ATOMIC_MODEL_BASE_URL: model.baseUrl,
        ATOMIC_MODEL: "durare-test-model",
      },
    });
    const hello1 = await proc1.host.hello({ protocol: 1, worker: "worker-1" });
    assert.equal(hello1.host, "atomic-host-durare");

    await assert.rejects(
      run(
        <PickupBrief
          order={orders[0]}
          note={orders[0].note}
          lookupInventory={async () => {
            inventoryCalls++;
            return { onHand: 3 };
          }}
        />,
        { host: proc1.host, journalId, schema: ShiftBrief },
      ),
      /503/,
    );

    // Hard-kill Process 1 to simulate a sudden server crash right after the Turn-2 error!
    await proc1.kill("SIGKILL");

    assert.equal(inventoryCalls, 1, "check_inventory should have run once in Process 1");
    assert.deepEqual(
      model.requests.map((r) => r.turn),
      [1, 2],
      "Process 1 should have attempted Turn 1 (succeeded) and Turn 2 (503 failed)",
    );

    // Inspect Durare's real SQLite tables directly while no Rust host is running!
    const dbCheck1 = new DatabaseSync(dbPath, { readOnly: true });
    try {
      const wf = dbCheck1
        .prepare("SELECT status, name FROM workflow_status WHERE workflow_uuid = ?")
        .get(journalId) as { status: string; name: string } | undefined;
      assert.ok(wf, "Durare workflow_status row must exist on disk");
      assert.equal(wf.name, "atomic.renderer.journal");
      assert.equal(wf.status, "PENDING", "Unfinished journal must be PENDING in Durare");

      const appendCount = dbCheck1
        .prepare(
          "SELECT COUNT(*) AS n FROM operation_outputs WHERE workflow_uuid = ? AND function_name = 'renderer-append'",
        )
        .get(journalId) as { n: number };
      assert.ok(
        appendCount.n >= 3,
        `Expected >=3 committed Durare renderer-append steps, got ${appendCount.n}`,
      );
    } finally {
      dbCheck1.close();
    }

    // --- PHASE 2: Model recovers; Process 2 starts fresh on the SAME Durare SQLite DB ---
    model.setHealthy();
    const proc2 = spawnAtomicHost({
      binaryPath: HOST_BIN,
      dbPath,
      env: {
        ATOMIC_MODEL_BASE_URL: model.baseUrl,
        ATOMIC_MODEL: "durare-test-model",
      },
    });

    try {
      const hello2 = await proc2.host.hello({ protocol: 1, worker: "worker-2" });
      assert.equal(hello2.host, "atomic-host-durare");
      assert.notEqual(proc1.pid, proc2.pid);

      // Verify Durare actually logged recovering the pending workflow on startup!
      assert.match(
        proc2.stderr(),
        /Durare recovered 1 pending journal workflow/,
        `Expected Durare startup recovery log, got stderr: ${proc2.stderr()}`,
      );

      // Resume the exact same journalId!
      const recovered = await run(
        <PickupBrief
          order={orders[0]}
          note={orders[0].note}
          lookupInventory={async () => {
            inventoryCalls++;
            return { onHand: 999 };
          }}
        />,
        { host: proc2.host, journalId, schema: ShiftBrief },
      );

      // Turn 1 and check_inventory were NEVER re-executed!
      assert.equal(inventoryCalls, 1, "check_inventory MUST NOT re-execute on Durare recovery");
      assert.deepEqual(
        model.requests.map((r) => r.turn),
        [1, 2, 2],
        "Process 2 must skip Turn 1 completely and execute ONLY Turn 2",
      );
      assert.equal(recovered.turns, 2);
      assert.equal(recovered.toolCalls, 1);
      assert.equal(recovered.transport, "ipc");
      assert.equal(recovered.output.evidence, orders[0].note);
      assert.match(recovered.output.draft, /three reels/i);

      // Verify stale epoch (epoch 1 from dead Process 1) is fenced out by Durare!
      await assert.rejects(
        proc2.host.append({
          journal: journalId,
          epoch: 1,
          entries: [{ key: [{ name: journalId }, { name: "stale" }], kind: "read", payload: { value: 1 } }],
        }),
        (err: unknown) => err instanceof HostError && err.code === "stale-epoch",
      );

      // Wait briefly for Durare workflow to flush its final SUCCESS status after root $settle.
      await new Promise((r) => setTimeout(r, 100));
    } finally {
      await proc2.shutdown();
    }

    // Verify Durare workflow transitioned cleanly from PENDING -> SUCCESS!
    const dbCheck2 = new DatabaseSync(dbPath, { readOnly: true });
    try {
      const wf = dbCheck2
        .prepare("SELECT status FROM workflow_status WHERE workflow_uuid = ?")
        .get(journalId) as { status: string } | undefined;
      assert.equal(wf?.status, "SUCCESS", "Completed journal must be SUCCESS in Durare");
    } finally {
      dbCheck2.close();
    }
  } finally {
    await model.close();
    await Deno.remove(tmpDir, { recursive: true }).catch(() => {});
  }
});
