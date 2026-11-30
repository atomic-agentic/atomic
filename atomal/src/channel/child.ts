// A renderer child entry point, for the channel check.
//
// It imports React and react-reconciler, tries three operations the renderer must never have (a
// network request, a file write and a subprocess) and records how each failed, then makes one host
// call (`hello`) over its stdin and stdout and reports what it saw, the host's reply included, as its
// last line. The parent decides its permissions; this file asks for none.

import React from "react";
import Reconciler from "react-reconciler";
import process from "node:process";
import { HOST_PROTOCOL, type HostCall, type HostReply } from "../host.ts";
import { type Attempt, type ChildReport, line, lines } from "./wire.ts";

// stdout is the channel, so console output goes to stderr.
console.log = console.info = console.debug = console.error;

async function attempt(operation: () => unknown): Promise<Attempt> {
  try {
    const value = await operation();
    return typeof value === "string" ? { ok: true, value } : { ok: true };
  } catch (error) {
    const e = error instanceof Error ? error : new Error(String(error));
    return {
      ok: false,
      class: e.constructor.name,
      name: e.name,
      message: e.message,
      notCapable: e instanceof Deno.errors.NotCapable,
    };
  }
}

const nodeEnv = await attempt(() => process.env.NODE_ENV ?? "(unset)");

const globals: Record<string, string> = {
  setTimeout: typeof setTimeout,
  clearTimeout: typeof clearTimeout,
  queueMicrotask: typeof queueMicrotask,
  MessageChannel: typeof MessageChannel,
  setImmediate: typeof (globalThis as { setImmediate?: unknown }).setImmediate,
  console: typeof console,
  performance: typeof performance,
};

// A loopback port that is not on the Fetch standard's list of blocked ports, so the refusal comes
// from the permission check and not from the port block.
const fetched = await attempt(() => fetch("http://127.0.0.1:47/"));
// A directory that does not exist, so a write that got past the permission check would fail too
// rather than leave a file behind.
const written = await attempt(() =>
  Deno.writeTextFile(new URL("./never-written/probe.txt", import.meta.url), "x")
);
// An absolute path: with no PATH in the environment, a bare command name fails to resolve
// (`NotFound`) before the permission check is reached.
const ran = await attempt(() => new Deno.Command(Deno.execPath(), { args: ["--version"] }).output());
const env = await attempt(() => Deno.env.get("HOME") ?? "(unset)");
// Two dynamic imports of local files the child holds no read grant for. A literal specifier
// is part of the module graph deno builds before the program starts, and that read is not checked
// against the child's permissions; a computed one is resolved at run time and is checked.
const importLiteral = await attempt(async () => {
  const module = await import("../../deno.json", { with: { type: "json" } });
  return String(module.default.name);
});
// A different file: once a module is in the graph, a computed import of it is served from there.
const importComputed = await attempt(async () => {
  const url = new URL("../../deno.lock", import.meta.url).href;
  const module = await import(url, { with: { type: "json" } });
  return String(module.default.version);
});

const writer = Deno.stdout.writable.getWriter();
const replies = lines(Deno.stdin.readable);

const call = {
  id: 1,
  method: "hello",
  params: { protocol: HOST_PROTOCOL, worker: "renderer-child" },
} satisfies HostCall;
await writer.write(line(call));
const answered = await replies.next();
if (answered.done) throw new Error("the host closed the channel before it replied to hello");
const reply = JSON.parse(answered.value) as HostReply;

const report: ChildReport = {
  react: React.version,
  reconciler: typeof Reconciler,
  nodeEnv,
  globals,
  fetch: fetched,
  write: written,
  run: ran,
  env,
  importLiteral,
  importComputed,
  reply,
};
await writer.write(line({ report }));
await writer.close();
