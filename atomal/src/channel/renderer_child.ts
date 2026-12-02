// Entry point for the zero-grant renderer. The parent's preload makes one agent import available.

import { Console } from "node:console";
import process from "node:process";
import { createElement, type FunctionComponent } from "react";
import { HOST_PROTOCOL, type Key, type SettlePayload } from "../host.ts";
import { openRoot } from "../renderer/root.ts";
import { connectHost } from "./host_client.ts";
import { AGENT_LOADER, type AgentLoader, type RendererArgs, type RendererResult } from "./wire.ts";

async function render(host: ReturnType<typeof connectHost>, args: RendererArgs): Promise<RendererResult> {
  await host.hello({ protocol: HOST_PROTOCOL, worker: args.worker });
  let failed: RendererResult | undefined;
  const root = await openRoot(host, args.journal, args.epoch, {
    watchMs: 50,
    onIssue: (issue) => console.error(issue),
    onUncaughtError: (error) => failed ??= { status: "failed", output: String(error) },
  });
  const firstCommit = Promise.withResolvers<void>();
  try {
    try {
      const loader = (globalThis as typeof globalThis & { [AGENT_LOADER]?: AgentLoader })[AGENT_LOADER];
      if (loader?.url !== args.agentUrl) throw new Error("Agent module was not preloaded");
      const module = await loader.load();
      const Agent = module[args.agentExport];
      if (typeof Agent !== "function") throw new Error(`Agent export is not a component: ${args.agentExport}`);
      root.render(createElement(Agent as FunctionComponent, args.props ?? {}), firstCommit.resolve);
    } catch (error) {
      return { status: "failed", output: String(error) };
    }

    const key: Key = [{ name: args.journal }, { name: "$settle" }];
    let committed = false;
    void firstCommit.promise.then(() => {
      committed = true;
    });
    for (;;) {
      if (root.store.errors.length > 0) throw root.store.errors[0];
      if (failed) return failed;
      const settled = root.store.first(key, "settle");
      if (settled && committed) {
        await root.idle();
        return failed ?? { status: "done", output: (settled.payload as unknown as SettlePayload).output };
      }
      await new Promise<void>((resolve) => setTimeout(resolve, 20));
    }
  } finally {
    root.unmount();
    await root.idle().catch(() => {});
  }
}

if (import.meta.main) {
  globalThis.console = new Console(process.stderr, process.stderr) as typeof console;
  const args = JSON.parse(Deno.args[0]) as RendererArgs;
  const host = connectHost(Deno.stdin.readable, Deno.stdout.writable);
  const result = await render(host, args);
  await host.finish(result);
  Deno.exit(result.status === "done" ? 0 : 1);
}
