// `<Claim>` and `useWork` in one process, on the reference host on a temporary file.

import { assert, assertEquals } from "@std/assert";
import { type ReactNode, use, useLayoutEffect } from "react";
import { DatabaseSync } from "node:sqlite";
import { type Host, HostError, type Json } from "../host.ts";
import { openReferenceHost, type ReferenceHost } from "../refhost/sqlite_host.ts";
import { Claim, claimPhase } from "./claim.tsx";
import { Result } from "./elements.tsx";
import { step } from "./reads.ts";
import { type AtomalRoot, createRoot } from "./root.ts";
import { currentRuntime } from "./runtime.ts";
import { Scope } from "./scope.tsx";
import { type ClaimEvent, sqliteWorkSource, useWork, type WorkItem, WorkProvider } from "./work.ts";

const delay = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms));

async function until(what: string, check: () => boolean, timeoutMs = 5_000): Promise<void> {
  const deadline = Date.now() + timeoutMs;
  while (!check()) {
    if (Date.now() > deadline) throw new Error(`timed out waiting for ${what}`);
    await delay(10);
  }
}

interface Fixture {
  path: string;
  host: ReferenceHost;
  sql: DatabaseSync;
  events: ClaimEvent[];
  /** Renders `element` in a parent root with no journal of its own, as a pool does. */
  mount(element: ReactNode, host?: Host, worker?: string, strict?: boolean): AtomalRoot;
  row(bead: string): { epoch: number; holder: string | null; status: string; close_result: string | null };
  entries(bead: string): string[];
  close(): Promise<void>;
}

async function fixture(beads: string[]): Promise<Fixture> {
  const dir = await Deno.makeTempDir({ prefix: "atomal-claim-" });
  const path = `${dir}/host.sqlite`;
  const host = openReferenceHost({ path });
  for (const bead of beads) await host.createBead({ journal: bead, effects: {} });
  const sql = new DatabaseSync(path);
  const events: ClaimEvent[] = [];
  const roots: AtomalRoot[] = [];
  return {
    path,
    host,
    sql,
    events,
    mount(element, on = host, worker = "w1", strict = false) {
      const root = createRoot(on, "parent", 0, { strict });
      root.render(
        <WorkProvider value={{ worker, onClaim: (e) => events.push(e), root: { watchMs: 20 } }}>
          {element}
        </WorkProvider>,
      );
      roots.push(root);
      return root;
    },
    row(bead) {
      return sql.prepare("SELECT epoch, holder, status, close_result FROM journals WHERE id = ?").get(
        bead,
      ) as {
        epoch: number;
        holder: string | null;
        status: string;
        close_result: string | null;
      };
    },
    entries(bead) {
      return sql.prepare("SELECT kind, key, epoch FROM entries WHERE journal = ? ORDER BY seq").all(bead)
        .map((r) => `${r.kind} ${r.key} @${r.epoch}`);
    },
    async close() {
      for (const root of roots) root.unmount();
      await delay(100); // Let the child roots' last long-polls return.
      sql.close();
      host.closeDatabase();
      await Deno.remove(dir, { recursive: true });
    },
  };
}

function has(events: ClaimEvent[], event: ClaimEvent["event"], bead: string): boolean {
  return events.some((e) => e.event === event && e.bead === bead);
}

/** Records the journal of every root it renders in, and settles that root. */
function Probe({ log, value }: { log: string[]; value: Json }): ReactNode {
  log.push(currentRuntime().journal);
  return <Result value={value} />;
}

Deno.test("a claim mounts its child only once held, and a claim whose tree never commits claims nothing", async () => {
  const f = await fixture(["bead-1", "bead-2"]);
  try {
    const gate = Promise.withResolvers<void>();
    const claims: string[] = [];
    const gated: Host = {
      ...f.host,
      async claim(req) {
        claims.push(req.journal);
        await gate.promise;
        return f.host.claim(req);
      },
    };

    // A sibling that suspends with no boundary above it: the tree never commits.
    const never = new Promise<never>(() => {});
    const Suspends = (): ReactNode => {
      use(never);
      return null;
    };
    const discarded: string[] = [];
    f.mount(
      <>
        <Suspends />
        <Claim bead="bead-2" ttl="1s">
          <Probe log={discarded} value="never" />
        </Claim>
      </>,
      gated,
    );

    const log: string[] = [];
    f.mount(
      <Claim bead="bead-1" ttl="1s">
        <Probe log={log} value="ok" />
      </Claim>,
      gated,
    );
    await until("the claim call", () => claims.includes("bead-1"));
    await delay(100);
    assertEquals(log, [], "nothing renders while the claim is pending");
    assertEquals(f.row("bead-1").epoch, 0);

    gate.resolve();
    await until("the claim to close", () => has(f.events, "claim-closed", "bead-1"));
    assert(
      log.length > 0 && log.every((journal) => journal === "bead-1"),
      "the child renders in the bead's root",
    );
    assertEquals(f.row("bead-1").holder, "w1");
    assertEquals(f.row("bead-1").epoch, 1);

    assertEquals(claims, ["bead-1"], "the claim in the discarded tree was never made");
    assertEquals(discarded, []);
    assertEquals(f.row("bead-2"), { epoch: 0, holder: null, status: "open", close_result: null });
  } finally {
    await f.close();
  }
});

Deno.test("a busy bead's child is not rendered", async () => {
  const f = await fixture(["bead-1"]);
  try {
    const other = await f.host.claim({ journal: "bead-1", worker: "other", ttlMs: 60_000 });
    assertEquals(other.status, "held");
    const log: string[] = [];
    const root = f.mount(
      <Claim bead="bead-1" ttl={1_000}>
        <Probe log={log} value="ok" />
      </Claim>,
    );
    await until("the busy claim", () => has(f.events, "claim-busy", "bead-1"));
    await delay(200);
    assertEquals(log, []);
    const { host } = root.runtime;
    assertEquals(claimPhase(host, "w1", "bead-1"), "busy");
    assertEquals(f.row("bead-1").holder, "other");
    assertEquals(f.entries("bead-1"), []);

    root.unmount();
    await until("the claim to stop", () => claimPhase(host, "w1", "bead-1") === undefined);
  } finally {
    await f.close();
  }
});

function Counted({ log }: { log: string[] }): ReactNode {
  const n = step("count", () => Promise.resolve(41));
  log.push("rendered");
  return <Result value={{ n: n + 1 }} />;
}

Deno.test("a held bead's child settles and the bead closes done with its result", async () => {
  const f = await fixture(["bead-1"]);
  try {
    const log: string[] = [];
    const root = f.mount(
      <Claim bead="bead-1" ttl="1s">
        <Scope name="main">
          <Counted log={log} />
        </Scope>
      </Claim>,
    );
    await until("the close", () => has(f.events, "claim-closed", "bead-1"));
    const closed = f.events.find((e) => e.event === "claim-closed");
    assertEquals(closed, {
      event: "claim-closed",
      bead: "bead-1",
      epoch: 1,
      status: "done",
      result: { n: 42 },
    });
    const row = f.row("bead-1");
    assertEquals(row.status, "closed");
    assertEquals(JSON.parse(row.close_result!), { status: "done", result: { n: 42 } });
    assertEquals(f.entries("bead-1"), [
      "read bead-1/main/count @1",
      "settle bead-1/main/$settle @1",
      "settle bead-1/$settle @1",
    ]);
    assertEquals(claimPhase(root.runtime.host, "w1", "bead-1"), "closed");
  } finally {
    await f.close();
  }
});

function Throws(): ReactNode {
  throw new Error("boom");
}

Deno.test("under StrictMode's double render and double effects, a bead is claimed once and closed once", async () => {
  const f = await fixture(["bead-1"]);
  try {
    const claims: string[] = [];
    const counted: Host = {
      ...f.host,
      claim(req) {
        claims.push(req.journal);
        return f.host.claim(req);
      },
    };
    const log: string[] = [];
    f.mount(
      <Claim bead="bead-1" ttl="1s">
        <Scope name="main">
          <Counted log={log} />
        </Scope>
      </Claim>,
      counted,
      "w1",
      true,
    );
    await until("the close", () => has(f.events, "claim-closed", "bead-1"));
    assertEquals(claims, ["bead-1"]);
    assertEquals(f.events.map((e) => e.event), ["claim-held", "claim-closed"]);
    assertEquals(f.row("bead-1").epoch, 1);
  } finally {
    await f.close();
  }
});

Deno.test("an uncaught error in the child closes the bead failed", async () => {
  const f = await fixture(["bead-1"]);
  try {
    f.mount(
      <Claim bead="bead-1" ttl="1s">
        <Scope name="main">
          <Throws />
        </Scope>
      </Claim>,
    );
    await until("the close", () => has(f.events, "claim-closed", "bead-1"));
    const row = f.row("bead-1");
    assertEquals(row.status, "closed");
    assertEquals(JSON.parse(row.close_result!), {
      status: "failed",
      result: { name: "Error", message: "boom" },
    });
    assertEquals(f.entries("bead-1"), ["error bead-1/main/$error @1"]);
  } finally {
    await f.close();
  }
});

Deno.test("a refused heartbeat stops the child: it renders no more, and its late append is refused", async () => {
  const f = await fixture(["bead-1"]);
  const thief = openReferenceHost({ path: f.path, now: () => Date.now() + 600_000 });
  try {
    const refused: string[] = [];
    const watched: Host = {
      ...f.host,
      async append(req) {
        try {
          return await f.host.append(req);
        } catch (error) {
          if (error instanceof HostError) refused.push(`${req.journal} @${req.epoch} ${error.code}`);
          throw error;
        }
      },
    };
    const second = Promise.withResolvers<number>();
    let started = false;
    const renders: string[] = [];
    const TwoSteps = (): ReactNode => {
      const first = step("first", () => Promise.resolve(1));
      renders.push(`after first ${first}`);
      const next = step("second", () => {
        started = true;
        return second.promise;
      });
      renders.push(`after second ${next}`);
      return <Result value={first + next} />;
    };
    const root = f.mount(
      <Claim bead="bead-1" ttl={1_000}>
        <Scope name="main">
          <TwoSteps />
        </Scope>
      </Claim>,
      watched,
    );
    await until("the second step to start", () => started);
    assertEquals(f.entries("bead-1"), ["read bead-1/main/first @1"]);

    // Another worker reclaims the bead, as if the lease had run out.
    const stolen = await thief.claim({ journal: "bead-1", worker: "w2", ttlMs: 60_000 });
    assertEquals(stolen.status === "held" && stolen.epoch, 2);
    await until("the claim to be lost", () => has(f.events, "claim-lost", "bead-1"));
    assertEquals(claimPhase(root.runtime.host, "w1", "bead-1"), "lost");
    const rendered = renders.length;

    // The step that was in flight finishes: its append reaches the host, which refuses it.
    second.resolve(2);
    await until("the refused append", () => refused.length > 0);
    await delay(150);
    assertEquals(refused, ["bead-1 @1 stale-epoch"]);
    assertEquals(renders.length, rendered, "the child renders no more");
    assertEquals(f.entries("bead-1"), ["read bead-1/main/first @1"]);
    assertEquals(f.row("bead-1"), { epoch: 2, holder: "w2", status: "open", close_result: null });
    assertEquals(f.events.filter((e) => e.bead === "bead-1").map((e) => e.event), [
      "claim-held",
      "claim-lost",
    ]);
  } finally {
    thief.closeDatabase();
    await f.close();
  }
});

Deno.test("useWork lists ready beads and this worker's held beads, and drops beads others hold or that closed", async () => {
  const f = await fixture(["a", "b", "c", "x-1"]);
  const source = sqliteWorkSource(f.path);
  try {
    const seen: WorkItem[][] = [];
    const prefixed: WorkItem[][] = [];
    // What each list committed: React may render a component more than once per commit.
    const List = (): ReactNode => {
      const work = useWork();
      useLayoutEffect(() => void seen.push(work));
      return null;
    };
    const Prefixed = (): ReactNode => {
      const work = useWork({ prefix: "x-" });
      useLayoutEffect(() => void prefixed.push(work));
      return null;
    };
    const last = () => JSON.stringify(seen.at(-1));
    assertEquals((await f.host.claim({ journal: "c", worker: "other", ttlMs: 60_000 })).status, "held");
    const root = createRoot(f.host, "pool", 0);
    root.render(
      <WorkProvider value={{ worker: "w1", source, pollMs: 20 }}>
        <List />
        <Prefixed />
      </WorkProvider>,
    );
    await until("the first poll", () => seen.length > 1 && prefixed.length > 1);
    assertEquals(seen.at(-1), [{ id: "a", held: false }, { id: "b", held: false }, {
      id: "x-1",
      held: false,
    }]);
    assertEquals(prefixed.at(-1), [{ id: "x-1", held: false }]);

    const held = await f.host.claim({ journal: "a", worker: "w1", ttlMs: 60_000 });
    assert(held.status === "held");
    await until(
      "a held by w1",
      () =>
        last() ===
          JSON.stringify([{ id: "a", held: true }, { id: "b", held: false }, { id: "x-1", held: false }]),
    );

    await f.host.close({ journal: "a", epoch: held.epoch, status: "done", result: null });
    await until(
      "a closed",
      () => last() === JSON.stringify([{ id: "b", held: false }, { id: "x-1", held: false }]),
    );
    const commits = seen.length;
    await delay(100);
    assertEquals(seen.length, commits, "an unchanged poll commits nothing");
    root.unmount();
  } finally {
    source.close();
    await f.close();
  }
});
