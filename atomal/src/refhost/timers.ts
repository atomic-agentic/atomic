// Durable timers: setTimer, and a `timer` entry appended when one fires.
//
// A stub: it serves nothing yet, so the methods it will serve reject with `unavailable`. See
// `context.ts` for the module seam.

import type { HostModule } from "./context.ts";

export const timersModule: HostModule = {
  name: "timers",
  open() {
    return { methods: {} };
  },
};
