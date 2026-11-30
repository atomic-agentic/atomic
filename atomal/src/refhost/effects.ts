// The effect ledger and asks: propose, hold, ask, answer and ledger, with dispatch to the configured tools.
//
// A stub: it serves nothing yet, so the methods it will serve reject with `unavailable`. See
// `context.ts` for the module seam.

import type { HostModule } from "./context.ts";

export const effectsModule: HostModule = {
  name: "effects",
  open() {
    return { methods: {} };
  },
};
