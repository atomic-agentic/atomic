// Signal channels: post, readSignals, and a cursor per reading scope that advances with the entry that records the messages.
//
// A stub: it serves nothing yet, so the methods it will serve reject with `unavailable`. See
// `context.ts` for the module seam.

import type { HostModule } from "./context.ts";

export const signalsModule: HostModule = {
  name: "signals",
  open() {
    return { methods: {} };
  },
};
