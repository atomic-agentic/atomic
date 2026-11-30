// A minimal parent for the renderer child: it starts `child.ts` under `deno` with a cleared
// environment and a chosen set of permissions, answers the child's `hello` over stdin and stdout, and
// returns what the child reported.
//
// The parent needs `--allow-run` to start the child. It reads nothing from its own environment: the
// child's package cache is found by asking `deno info`, which inherits the parent's environment.

import { HOST_PROTOCOL, type HostCall, type HostReply } from "../host.ts";
import { type ChildReport, type FromChild, line, lines } from "./wire.ts";

/**
 * How the child is started.
 *
 * - `"none"`: no permission flags at all. React cannot be imported (`NODE_ENV`).
 * - `"node-env"`: `--allow-env=NODE_ENV` and nothing else, with `NODE_ENV` passed by the parent.
 * - `"shim"`: no permission flags; `env_shim.ts` is preloaded and defines `process.env`.
 */
export type ChildMode = "none" | "node-env" | "shim";

export interface ChildOptions {
  mode: ChildMode;
  /** The child is killed after this long. */
  timeoutMs?: number;
}

export interface ChildRun {
  /** The `deno` arguments the child was started with. */
  args: string[];
  /** The names of the variables in the child's environment. */
  envNames: string[];
  code: number;
  /** Set when the child was killed at its time limit. */
  timedOut: boolean;
  /** Every call the child made, in order. */
  calls: HostCall[];
  /** The child's last line, if it got that far. */
  report?: ChildReport;
  /** Lines on stdout that were neither a call nor the report. */
  stray: string[];
  stderr: string;
}

const CHILD = new URL("./child.ts", import.meta.url);
const SHIM = new URL("./env_shim.ts", import.meta.url);
const CONFIG = new URL("../../deno.json", import.meta.url);
const ROOT = new URL("../../", import.meta.url);

/** The name this host gives in `hello`. */
export const HOST_NAME = "channel-check";

/** The parent's answer to one call. Only `hello` is served. */
export function answer(call: HostCall): HostReply {
  if (call.method !== "hello") {
    return {
      id: call.id,
      error: { code: "unavailable", message: `this host serves hello only, not ${call.method}` },
    };
  }
  if (call.params.protocol !== HOST_PROTOCOL) {
    return {
      id: call.id,
      error: {
        code: "protocol",
        message: `this host speaks protocol ${HOST_PROTOCOL}, not ${call.params.protocol}`,
      },
    };
  }
  return { id: call.id, result: { protocol: HOST_PROTOCOL, host: HOST_NAME } };
}

/** The flags for each mode, after `run`. None of them grants anything except `--allow-env=NODE_ENV`. */
export function childFlags(mode: ChildMode): string[] {
  // --no-prompt grants nothing: a check that would prompt fails instead.
  const flags = ["--cached-only", "--no-prompt", "--config", CONFIG.pathname];
  if (mode === "node-env") flags.push("--allow-env=NODE_ENV");
  if (mode === "shim") flags.push("--preload", SHIM.pathname);
  return flags;
}

let cache: Promise<string> | undefined;

/** The package cache the parent's own `deno` uses, so a child with a cleared environment finds it. */
export function denoDir(): Promise<string> {
  cache ??= (async () => {
    const output = await new Deno.Command(Deno.execPath(), {
      args: ["info", "--json"],
      stdin: "null",
      stdout: "piped",
      stderr: "piped",
    }).output();
    if (!output.success) throw new Error(`deno info failed: ${new TextDecoder().decode(output.stderr)}`);
    const info = JSON.parse(new TextDecoder().decode(output.stdout)) as { denoDir: string };
    return info.denoDir;
  })();
  return cache;
}

function isCall(message: FromChild): message is HostCall {
  return "method" in message;
}

/** Starts the child, serves its calls until it closes stdout, and returns what it reported. */
export async function runChild(options: ChildOptions): Promise<ChildRun> {
  const env: Record<string, string> = {
    DENO_DIR: await denoDir(),
    DENO_NO_UPDATE_CHECK: "1",
    NO_COLOR: "1",
  };
  if (options.mode === "node-env") env.NODE_ENV = "production";
  const args = ["run", ...childFlags(options.mode), CHILD.pathname];
  const child = new Deno.Command(Deno.execPath(), {
    args,
    cwd: ROOT.pathname,
    clearEnv: true,
    env,
    stdin: "piped",
    stdout: "piped",
    stderr: "piped",
  }).spawn();

  let timedOut = false;
  const timer = setTimeout(() => {
    timedOut = true;
    try {
      child.kill("SIGKILL");
    } catch {
      // Already gone.
    }
  }, options.timeoutMs ?? 30_000);

  const stderr = new Response(child.stderr).text();
  const input = child.stdin.getWriter();
  const calls: HostCall[] = [];
  const stray: string[] = [];
  let report: ChildReport | undefined;
  try {
    for await (const text of lines(child.stdout)) {
      let message: FromChild;
      try {
        message = JSON.parse(text) as FromChild;
      } catch {
        stray.push(text);
        continue;
      }
      if (isCall(message)) {
        calls.push(message);
        await input.write(line(answer(message))).catch(() => {});
      } else if ("report" in message && report === undefined) {
        report = message.report;
      } else {
        stray.push(text);
      }
    }
  } finally {
    await input.close().catch(() => {});
  }
  const status = await child.status;
  clearTimeout(timer);
  return {
    args,
    envNames: Object.keys(env).sort(),
    code: status.code,
    timedOut,
    calls,
    report,
    stray,
    stderr: await stderr,
  };
}
