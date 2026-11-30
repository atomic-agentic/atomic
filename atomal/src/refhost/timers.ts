// Durable timers: setTimer, and a `timer` entry appended when one fires.

import { HostError, type JournalId } from "../host.ts";
import type { HostModule } from "./context.ts";

export const timersModule: HostModule = {
  name: "timers",
  schema: `
    CREATE TABLE IF NOT EXISTS timers (
      journal TEXT NOT NULL REFERENCES journals(id),
      key TEXT NOT NULL,
      fire_at REAL NOT NULL,
      fired INTEGER NOT NULL DEFAULT 0,
      PRIMARY KEY (journal, key)
    );
    CREATE INDEX IF NOT EXISTS timers_due ON timers(fire_at, journal, key) WHERE fired = 0;
  `,
  open(ctx) {
    const get = ctx.db.prepare("SELECT fire_at FROM timers WHERE journal = ? AND key = ?");
    const insert = ctx.db.prepare("INSERT INTO timers (journal, key, fire_at) VALUES (?, ?, ?)");
    const due = ctx.db.prepare(`
      SELECT journal, key FROM timers
      WHERE fired = 0 AND fire_at <= ?
      ORDER BY fire_at, journal, key
    `);
    const markFired = ctx.db.prepare(`
      UPDATE timers SET fired = 1
      WHERE journal = ? AND key = ? AND fired = 0 AND fire_at <= ?
      RETURNING fire_at
    `);

    return {
      methods: {
        async setTimer({ journal, epoch, key, durationMs }) {
          return ctx.write(() => {
            ctx.checkEpoch(ctx.journal(journal), epoch);
            const storedKey = ctx.encodeKey(key, journal);
            if (!Number.isFinite(durationMs) || durationMs < 0) {
              throw new HostError("invalid", "Timer duration must be a finite nonnegative number");
            }
            const stored = get.get(journal, storedKey) as { fire_at: number } | undefined;
            if (stored) return { status: "existing", fireAt: stored.fire_at };

            const fireAt = ctx.now() + durationMs;
            if (!Number.isFinite(fireAt)) throw new HostError("invalid", "Timer deadline must be finite");
            insert.run(journal, storedKey, fireAt);
            return { status: "new", fireAt };
          });
        },
      },
      tick() {
        const now = ctx.now();
        const candidates = ctx.read(() => due.all(now)) as { journal: JournalId; key: string }[];
        for (const { journal, key } of candidates) {
          ctx.write(() => {
            // The candidate may have fired in another host since the read.
            const fired = markFired.get(journal, key, now) as { fire_at: number } | undefined;
            if (fired) {
              ctx.appendHostEntry(journal, {
                kind: "timer",
                key: ctx.decodeKey(key),
                payload: { fireAt: fired.fire_at },
              });
            }
          });
        }
      },
    };
  },
};
