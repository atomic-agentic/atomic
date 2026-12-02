// The renderer child under plain deno: what it can import with no permissions, how the operations it
// must never have fail, and one host call over stdin and stdout.
//
// Run with `--allow-run` (the parent starts the child) and `--allow-read`.

import { assert, assertEquals, assertStringIncludes } from "@std/assert";
import { HOST_PROTOCOL, type HostCall } from "../host.ts";
import { answer, type ChildRun, HOST_NAME, runChild } from "./parent.ts";
import type { Attempt, ChildReport } from "./wire.ts";

function reported(run: ChildRun): ChildReport {
  assert(!run.timedOut, "the child was killed at its time limit");
  assertEquals(run.code, 0, `the child failed:\n${run.stderr}`);
  assertEquals(run.stray, []);
  assert(run.report, `the child sent no report:\n${run.stderr}`);
  return run.report;
}

function refused(attempt: Attempt, message: string) {
  assert(!attempt.ok, `expected a refusal, but the operation completed: ${JSON.stringify(attempt)}`);
  assertEquals(attempt.class, "NotCapable");
  assertEquals(attempt.name, "NotCapable");
  assert(attempt.notCapable, "the error is not Deno.errors.NotCapable");
  assertStringIncludes(attempt.message, message);
}

function grants(run: ChildRun): string[] {
  return run.args.filter((arg) => arg.startsWith("--allow"));
}

// What every child that gets as far as its report must show.
function refusesAndCompletesHello(run: ChildRun) {
  const report = reported(run);
  assertEquals(report.react, "19.2.0");
  assertEquals(report.reconciler, "function");
  refused(report.fetch, 'Requires net access to "127.0.0.1:47"');
  refused(report.write, "Requires write access to");
  refused(report.run, "Requires run access to");
  refused(report.env, 'Requires env access to "HOME"');
  assertEquals(
    run.calls,
    [
      { id: 1, method: "hello", params: { protocol: HOST_PROTOCOL, worker: "renderer-child" } },
    ] satisfies HostCall[],
  );
  assertEquals(report.reply, { id: 1, result: { protocol: HOST_PROTOCOL, host: HOST_NAME } });
  assertEquals(report.nodeEnv, { ok: true, value: "production" });
  // The scheduler takes setImmediate when it exists; React's own code uses the rest.
  for (const name of ["setTimeout", "clearTimeout", "queueMicrotask", "MessageChannel", "setImmediate"]) {
    assertEquals(report.globals[name], "function", name);
  }
  return report;
}

Deno.test("with no permission flags at all, the child cannot import React: it reads NODE_ENV", async () => {
  const run = await runChild({ mode: "none" });
  assertEquals(grants(run), []);
  assert(!run.timedOut);
  assertEquals(run.code, 1);
  assertEquals(run.report, undefined);
  assertEquals(run.calls, []);
  assertStringIncludes(run.stderr, 'NotCapable: Requires env access to "NODE_ENV"');
  assertStringIncludes(run.stderr, "react/19.2.0/index.js");
});

Deno.test("with no grants and the env shim preloaded, React loads, the three operations are refused and hello completes", async () => {
  const run = await runChild({ mode: "shim" });
  assertEquals(grants(run), []);
  assertEquals(run.envNames, ["DENO_DIR", "DENO_NO_UPDATE_CHECK", "NO_COLOR"]);
  refusesAndCompletesHello(run);
});

Deno.test("with --allow-env=NODE_ENV as the only grant, React loads and everything else is refused", async () => {
  const run = await runChild({ mode: "node-env" });
  assertEquals(grants(run), ["--allow-env=NODE_ENV"]);
  assertEquals(run.envNames, ["DENO_DIR", "DENO_NO_UPDATE_CHECK", "NODE_ENV", "NO_COLOR"]);
  refusesAndCompletesHello(run);
});

// Not a property the renderer may rely on, but one the design must account for: deno reads every
// module a literal specifier names while it builds the module graph, before the program runs, and
// that read is not checked against the child's permissions. A child with no read grant therefore
// loads any local file its source names literally, as code or as JSON. The same import with a
// computed specifier is checked, and refused.
Deno.test("finding: with no read grant, a literal import() still reads a local file; a computed one is refused", async () => {
  const report = reported(await runChild({ mode: "shim" }));
  assertEquals(report.importLiteral, { ok: true, value: "@atomal/spike" });
  const computed = report.importComputed;
  assert(!computed.ok, "the computed import was not refused");
  // Not NotCapable: the module loader wraps the refusal in a TypeError.
  assertEquals(computed.class, "TypeError");
  assertStringIncludes(computed.message, "Requires read access to");
});

Deno.test("the parent answers hello only, and only in its own protocol", () => {
  assertEquals(answer({ id: 7, method: "hello", params: { protocol: HOST_PROTOCOL, worker: "w" } }), {
    id: 7,
    result: { protocol: HOST_PROTOCOL, host: HOST_NAME },
  });
  assertEquals(answer({ id: 8, method: "hello", params: { protocol: HOST_PROTOCOL + 1, worker: "w" } }), {
    id: 8,
    error: {
      code: "protocol",
      message: `this host speaks protocol ${HOST_PROTOCOL}, not ${HOST_PROTOCOL + 1}`,
    },
  });
  const reply = answer({ id: 9, method: "heartbeat", params: { journal: "j", epoch: 1, ttlMs: 1 } });
  assertEquals("error" in reply && reply.error.code, "unavailable");
});
