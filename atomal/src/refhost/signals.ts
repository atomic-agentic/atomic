// The signal cursor advances in the transaction that records the messages for a reader.

import { HostError, type JournalEntry, type JournalId, type Json } from "../host.ts";
import type { HostModule } from "./context.ts";

interface SignalReader {
  channel: string;
  cursor: number;
}

interface SignalMessage {
  position: number;
  message: string;
}

export const signalsModule: HostModule = {
  name: "signals",
  schema: `
    CREATE TABLE IF NOT EXISTS signal_messages (
      position INTEGER PRIMARY KEY AUTOINCREMENT,
      channel TEXT NOT NULL,
      message TEXT NOT NULL
    );
    CREATE INDEX IF NOT EXISTS signal_messages_by_channel ON signal_messages(channel, position);
    CREATE TABLE IF NOT EXISTS signal_readers (
      journal TEXT NOT NULL REFERENCES journals(id),
      key TEXT NOT NULL,
      channel TEXT NOT NULL,
      cursor INTEGER NOT NULL DEFAULT 0,
      PRIMARY KEY (journal, key)
    );
  `,
  open(ctx) {
    const post = ctx.db.prepare("INSERT INTO signal_messages (channel, message) VALUES (?, ?)");
    const getReader = ctx.db.prepare(
      "SELECT channel, cursor FROM signal_readers WHERE journal = ? AND key = ?",
    );
    const register = ctx.db.prepare("INSERT INTO signal_readers (journal, key, channel) VALUES (?, ?, ?)");
    const messagesAfter = ctx.db.prepare(`
      SELECT position, message FROM signal_messages
      WHERE channel = ? AND position > ?
      ORDER BY position
    `);
    const advance = ctx.db.prepare("UPDATE signal_readers SET cursor = ? WHERE journal = ? AND key = ?");
    const pending = ctx.db.prepare(`
      SELECT reader.journal, reader.key FROM signal_readers AS reader
      JOIN journals ON journals.id = reader.journal
      WHERE journals.status = 'open' AND EXISTS (
        SELECT 1 FROM signal_messages WHERE channel = reader.channel AND position > reader.cursor
      )
    `);

    function deliver(
      journal: JournalId,
      key: string,
      { channel, cursor }: SignalReader,
    ): JournalEntry | null {
      const rows = messagesAfter.all(channel, cursor) as unknown as SignalMessage[];
      const last = rows.at(-1);
      if (!last) return null;

      const entry = ctx.appendHostEntry(journal, {
        kind: "signal",
        key: ctx.decodeKey(key),
        payload: {
          channel,
          messages: rows.map(({ message }) => JSON.parse(message) as Json),
          cursor: last.position,
        },
      });
      advance.run(last.position, journal, key);
      return entry;
    }

    return {
      methods: {
        async post({ channel, from, message }) {
          const channels = ctx.options.channels;
          if (!channels || !Object.hasOwn(channels, channel)) {
            throw new HostError("invalid", `Unknown signal channel: ${channel}`);
          }
          if (!channels[channel].from.includes(from)) {
            throw new HostError("invalid", `Poster ${from} is not allowed on signal channel ${channel}`);
          }
          ctx.write(() => post.run(channel, JSON.stringify(message)), { durable: true });
        },
        async readSignals({ journal, epoch, key, channel }) {
          return ctx.write(() => {
            ctx.checkEpoch(ctx.journal(journal), epoch);
            const storedKey = ctx.encodeKey(key, journal);
            const reader = getReader.get(journal, storedKey) as SignalReader | undefined;
            if (reader && reader.channel !== channel) {
              throw new HostError(
                "invalid",
                "Signal reader key is already registered for a different channel",
              );
            }
            if (!reader) register.run(journal, storedKey, channel);
            return { recorded: deliver(journal, storedKey, reader ?? { channel, cursor: 0 }) };
          });
        },
      },
      tick() {
        const candidates = ctx.read(() => pending.all()) as { journal: JournalId; key: string }[];
        for (const { journal, key } of candidates) {
          ctx.write(() => {
            // Closure and cursor advances by another host can invalidate a candidate.
            if (ctx.journal(journal).status === "closed") return;
            const reader = getReader.get(journal, key) as SignalReader | undefined;
            if (reader) deliver(journal, key, reader);
          });
        }
      },
    };
  },
};
