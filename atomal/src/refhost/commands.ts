// Lifecycle commands: command, from the renderer (a rendered cancel) and from an operator.
//
// A stub: it serves nothing yet, so the methods it will serve reject with `unavailable`. See
// `context.ts` for the module seam.

import type { HostModule } from "./context.ts";

export const commandsModule: HostModule = {
  name: "commands",
  open() {
    return { methods: {} };
  },
};
