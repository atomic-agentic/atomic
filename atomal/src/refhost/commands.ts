// Lifecycle commands: command, from the renderer (a rendered cancel) and from an operator.

import { HostError, type Json } from "../host.ts";
import type { HostModule } from "./context.ts";

interface RecordedCommand {
  seq: number;
  epoch: number;
  payload: string;
}

export const commandsModule: HostModule = {
  name: "commands",
  schema: `
    CREATE TABLE IF NOT EXISTS renderer_commands (
      journal TEXT NOT NULL REFERENCES journals(id),
      key TEXT NOT NULL,
      command TEXT NOT NULL,
      seq INTEGER NOT NULL REFERENCES entries(seq),
      PRIMARY KEY (journal, key, command)
    );
  `,
  open(ctx) {
    const get = ctx.db.prepare(`
      SELECT entries.seq, entries.epoch, entries.payload
      FROM renderer_commands JOIN entries USING (seq)
      WHERE renderer_commands.journal = ? AND renderer_commands.key = ? AND renderer_commands.command = ?
    `);
    const remember = ctx.db.prepare(
      "INSERT INTO renderer_commands (journal, key, command, seq) VALUES (?, ?, ?, ?)",
    );

    return {
      methods: {
        async command(req) {
          const renderer = "epoch" in req;
          return ctx.write(() => {
            const { journal, key, command, reason } = req;
            const state = ctx.journal(journal);
            const payload = { command, ...(reason === undefined ? {} : { reason }) };
            if (renderer) {
              ctx.checkEpoch(state, req.epoch);
              const storedKey = ctx.encodeKey(key, journal);
              const recorded = get.get(journal, storedKey, command) as RecordedCommand | undefined;
              if (recorded) {
                return {
                  entry: {
                    journal,
                    key: ctx.decodeKey(storedKey),
                    kind: "command",
                    seq: recorded.seq,
                    epoch: recorded.epoch,
                    payload: JSON.parse(recorded.payload) as Json,
                  },
                  existing: true,
                };
              }
              const entry = ctx.appendHostEntry(journal, {
                kind: "command",
                key,
                payload: { ...payload, from: "renderer" },
              });
              remember.run(journal, storedKey, command, entry.seq);
              return { entry, existing: false };
            }

            if (state.status === "closed") throw new HostError("invalid", `Journal is closed: ${journal}`);
            if (typeof req.from !== "string") {
              throw new HostError("invalid", "Operator command requires a sender");
            }
            const entry = ctx.appendHostEntry(journal, {
              kind: "command",
              key,
              payload: { ...payload, from: req.from },
            });
            return { entry, existing: false };
          }, { durable: !renderer });
        },
      },
    };
  },
};
