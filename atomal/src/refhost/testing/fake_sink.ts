import { DatabaseSync } from "node:sqlite";
import type { EffectTool, Json } from "../../host.ts";

interface SinkOptions {
  name: string;
  dedupesById: boolean;
  reconcile?: boolean;
  failOnce?: boolean;
}

export function openFakeSink(
  path: string,
  opts: SinkOptions,
): EffectTool & { count(operationId: string): number; total(): number; close(): void } {
  const db = new DatabaseSync(path);
  try {
    db.exec(`
      PRAGMA busy_timeout = 5000;
      CREATE TABLE IF NOT EXISTS deliveries (operation_id TEXT NOT NULL, value TEXT NOT NULL);
      CREATE INDEX IF NOT EXISTS delivery_operation ON deliveries(operation_id);
      CREATE TABLE IF NOT EXISTS failures (tool TEXT PRIMARY KEY);
    `);
    const count = db.prepare("SELECT count(*) AS total FROM deliveries WHERE operation_id = ?");
    const total = db.prepare("SELECT count(*) AS total FROM deliveries");
    const delivery = db.prepare("SELECT value FROM deliveries WHERE operation_id = ? ORDER BY rowid LIMIT 1");
    const insert = db.prepare("INSERT INTO deliveries (operation_id, value) VALUES (?, ?)");
    const firstFailure = db.prepare("INSERT INTO failures (tool) VALUES (?) ON CONFLICT DO NOTHING");

    return {
      name: opts.name,
      dedupesById: opts.dedupesById,
      async send(operationId, _binding, input) {
        db.exec("BEGIN IMMEDIATE");
        try {
          const previous = opts.dedupesById ? delivery.get(operationId) : undefined;
          if (previous) {
            db.exec("COMMIT");
            return JSON.parse(previous.value as string) as Json;
          }
          if (opts.failOnce && firstFailure.run(opts.name).changes === 1) {
            db.exec("COMMIT");
            throw new Error("Fake sink failed before delivery");
          }
          insert.run(operationId, JSON.stringify(input));
          db.exec("COMMIT");
          return input;
        } catch (error) {
          if (db.isTransaction) db.exec("ROLLBACK");
          throw error;
        }
      },
      ...(opts.reconcile
        ? {
          async reconcile(operationId: string) {
            const row = delivery.get(operationId);
            return row ? { found: true, value: JSON.parse(row.value as string) as Json } : { found: false };
          },
        }
        : {}),
      count(operationId) {
        return (count.get(operationId) as { total: number }).total;
      },
      total() {
        return (total.get() as { total: number }).total;
      },
      close() {
        db.close();
      },
    };
  } catch (error) {
    db.close();
    throw error;
  }
}
