// Evaluated before the renderer child's entry point (`deno run --preload`), so the child can import
// React with no permissions at all.
//
// React and its scheduler read `process.env.NODE_ENV` when they are first evaluated. Reading it goes
// through Deno's environment, which a child with no `--allow-env` grant may not read, so the import
// throws `NotCapable`. This replaces `process.env` with a frozen object holding the environment the
// host passes in, and nothing else: a package that reads any other variable sees `undefined` instead
// of throwing, and `Deno.env` stays refused.

import process from "node:process";

/** The renderer's whole environment. */
export const RENDERER_ENV: Readonly<Record<string, string>> = Object.freeze({ NODE_ENV: "production" });

Object.defineProperty(process, "env", {
  value: RENDERER_ENV,
  writable: false,
  enumerable: true,
  configurable: false,
});
