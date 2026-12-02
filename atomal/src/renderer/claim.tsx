// `<Claim bead ttl worker?>{child}</Claim>`: claims a bead after its tree commits, heartbeats while
// it holds the claim, renders its child in the bead's own root, and closes the bead with that root's
// `<Result>` (`done`) or fails it on an uncaught error (`failed`).
//
// Issued from the commit phase. The claim is made from a layout effect, which React runs only for a
// tree that committed, so a `<Claim>` in a render React throws away claims nothing. No host element
// is involved: `<Claim>` renders nothing into its parent's tree.
//
// What it records in the parent's journal: nothing. Whether a claim is held, by whom and under which
// epoch lives in the work graph (the host's journal row for the bead), and the child's progress lives
// in the bead's own journal. The parent can be a dispatcher with no journal at all, as a worker pool
// is.
//
// One root per held bead. Once the claim is held, `openRoot` folds the bead's journal under the new
// epoch and only then renders the child into it, so a reclaim continues where the last holder
// stopped and nothing recorded runs again. Heartbeats start as soon as the claim is held, before the
// fold, so a long journal cannot outlast the lease. The child root is its own boundary: a suspension
// or an error in it never reaches the parent's tree.
//
// What the parent tree sees: nothing, in every state. A pending, busy, held or closed `<Claim>`
// renders `null`, and the parent learns about the bead through `useWork` (a held bead stays in the
// list until it closes; a bead someone else holds, and a closed bead, leave it). A host failure the
// claim cannot get past (anything but `unavailable`, or `unavailable` past its retries) is thrown
// into the boundary above the `<Claim>`.
//
// - pending: the claim call is in flight. Nothing is rendered anywhere.
// - busy: another worker's lease has not run out. The claim is tried again when it does, for as long
//   as the `<Claim>` stays mounted. The child is not rendered.
// - held: the child renders in the bead's root, and the lease is renewed every third of the ttl.
// - closed: the child's root settled (closed `done` with its output) or threw an uncaught error
//   (closed `failed` with `{ name, message }`), or the bead was already closed when claimed. The
//   child root is unmounted.
// - lost: a heartbeat or the close was refused (another holder reclaimed the bead), or the host
//   failed in a way the claim cannot get past. The child root is fenced and unmounted, and the claim
//   issues nothing further: no heartbeat, no close. The lease is left to run out.
//
// The fence. Once a claim is closed or lost, every call its child root makes is refused in this
// process with `stale-epoch`, except `append`: a result computed before the loss still reaches the
// host, and the host's epoch check is what refuses it, so a stale holder's late appends are refused
// by the same check whatever this process believes. Unmounting a fenced root holds nothing on the
// host, because its hold calls are refused here.
//
// Unmounting is not release. A `<Claim>` that leaves the tree while the claim is pending or busy
// stops trying. One that leaves while the claim is held carries on, detached, until the bead closes
// or the claim is lost; a `<Claim>` for the same bead and worker mounted again in this process
// attaches to it. Release is a recorded command, never an unmount.

import { type ReactNode, use, useCallback, useLayoutEffect, useState, useSyncExternalStore } from "react";
import {
  type ClaimResult,
  type Epoch,
  type Host,
  HostError,
  type JournalEntry,
  type JournalId,
  type Json,
  type SettlePayload,
  type WorkerId,
} from "../host.ts";
import { errorPayload } from "./error_boundary.tsx";
import { type AtomalRoot, openRoot, type RootOptions } from "./root.ts";
import { currentRuntime, DuplicateKey, settleKey } from "./runtime.ts";
import { type ClaimEvent, WorkContext } from "./work.ts";

export interface ClaimProps {
  /** The bead to claim: the id of its journal. */
  bead: JournalId;
  /** The lease: milliseconds, or a duration such as `"1500ms"`, `"30s"`, `"30m"`, `"2h"`. */
  ttl: number | string;
  /** The claiming worker. Default: the `WorkContext` worker. */
  worker?: WorkerId;
  /** Rendered in the bead's own root once the claim is held. Settles the bead with a root `<Result>`. */
  children?: ReactNode;
}

export type ClaimPhase = "pending" | "busy" | "held" | "closing" | "closed" | "lost";

const UNITS: Record<string, number> = { ms: 1, s: 1_000, m: 60_000, h: 3_600_000 };

/** A ttl in milliseconds. Throws on anything but a positive finite duration. */
export function ttlMs(ttl: number | string): number {
  let ms: number;
  if (typeof ttl === "number") ms = ttl;
  else {
    const match = /^(\d+(?:\.\d+)?)(ms|s|m|h)$/.exec(ttl);
    if (!match) throw new TypeError(`<Claim> ttl "${ttl}" is not a duration such as "30s" or "30m"`);
    ms = Number(match[1]) * UNITS[match[2]];
  }
  if (!Number.isFinite(ms) || ms <= 0) throw new TypeError(`<Claim> ttl must be positive, not ${ttl}`);
  return Math.ceil(ms);
}

// ---------------------------------------------------------------------------------------------------
// Host failures

/** How often a call that failed with `unavailable` is tried again before the claim gives up on it. */
const RETRIES = 20;

function transient(error: unknown): boolean {
  return error instanceof HostError && error.code === "unavailable";
}

function backoff(attempt: number): number {
  return Math.min(500, 10 * 2 ** attempt);
}

function message(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

function refusal<T>(journal: JournalId): Promise<T> {
  return Promise.reject(new HostError("stale-epoch", `The claim on ${journal} is no longer held here`));
}

/** The child root's host: once `fenced()`, every call but `append` is refused in this process. */
function fence(host: Host, journal: JournalId, fenced: () => boolean): Host {
  const guard = <T,>(call: () => Promise<T>): Promise<T> => fenced() ? refusal<T>(journal) : call();
  return {
    hello: (req) => guard(() => host.hello(req)),
    append: (req) => host.append(req),
    fold: (req) => guard(() => host.fold(req)),
    snapshot: (req) => guard(() => host.snapshot(req)),
    ready: (req) => guard(() => host.ready(req)),
    claim: (req) => guard(() => host.claim(req)),
    heartbeat: (req) => guard(() => host.heartbeat(req)),
    close: (req) => guard(() => host.close(req)),
    read: (req) => guard(() => host.read(req)),
    propose: (req) => guard(() => host.propose(req)),
    hold: (req) => guard(() => host.hold(req)),
    ask: (req) => guard(() => host.ask(req)),
    setTimer: (req) => guard(() => host.setTimer(req)),
    readSignals: (req) => guard(() => host.readSignals(req)),
    command: (req) => guard(() => host.command(req)),
    turn: (req) => guard(() => host.turn(req)),
  };
}

// ---------------------------------------------------------------------------------------------------
// One claim, per process

interface SessionConfig {
  host: Host;
  bead: JournalId;
  worker: WorkerId;
  ttlMs: number;
  root?: RootOptions;
  onClaim?: (event: ClaimEvent) => void;
}

/** Claims, by host, then by worker and bead. */
const sessions = new WeakMap<Host, Map<string, ClaimSession>>();

function sessionKey(worker: WorkerId, bead: JournalId): string {
  return JSON.stringify([worker, bead]);
}

function sessionFor(config: SessionConfig): ClaimSession {
  let byKey = sessions.get(config.host);
  if (byKey === undefined) {
    byKey = new Map();
    sessions.set(config.host, byKey);
  }
  const key = sessionKey(config.worker, config.bead);
  let session = byKey.get(key);
  if (session === undefined) {
    session = new ClaimSession(config, () => {
      if (byKey.get(key) === session) byKey.delete(key);
    });
    byKey.set(key, session);
  }
  return session;
}

/** The phase of this process's claim on `bead` for `worker`, if it has one. For tests and logs. */
export function claimPhase(host: Host, worker: WorkerId, bead: JournalId): ClaimPhase | undefined {
  return sessions.get(host)?.get(sessionKey(worker, bead))?.phase;
}

class ClaimSession {
  phase: ClaimPhase = "pending";
  epoch: Epoch = 0;
  /** A host failure the claim could not get past, thrown into the parent tree. */
  failure: Error | undefined;
  #owner: object | null = null;
  #child: ReactNode = null;
  #root: AtomalRoot | undefined;
  #started = false;
  #fenced = false;
  #disposed = false;
  #lastBusy = "";
  readonly #listeners = new Set<() => void>();
  readonly #sleepers = new Set<() => void>();

  constructor(readonly config: SessionConfig, readonly onDispose: () => void) {}

  subscribe(listener: () => void): () => void {
    this.#listeners.add(listener);
    return () => this.#listeners.delete(listener);
  }

  /** Attaches a mounted `<Claim>`. Returns the error to throw when another one is attached. */
  attach(owner: object, child: ReactNode): Error | undefined {
    if (this.#owner !== null && this.#owner !== owner) {
      return new DuplicateKey(
        [{ name: this.config.bead }],
        `two <Claim>s of bead ${this.config.bead} for worker ${this.config.worker} in one process`,
      );
    }
    this.#owner = owner;
    this.update(owner, child);
    if (!this.#started) {
      this.#started = true;
      void this.#run();
    }
    return undefined;
  }

  /** The attached `<Claim>` rendered a new child. */
  update(owner: object, child: ReactNode): void {
    if (this.#owner !== owner || child === this.#child) return;
    this.#child = child;
    if (this.phase === "held" && this.#root !== undefined) this.#root.render(child);
  }

  detach(owner: object): void {
    if (this.#owner !== owner) return;
    this.#owner = null;
    // A remount (or StrictMode's second mount) attaches again within the same commit.
    queueMicrotask(() => {
      if (this.#owner !== null) return;
      if (this.phase === "closed" || this.phase === "lost") this.#dispose();
      else if (this.phase === "pending" || this.phase === "busy") this.#wakeAll();
    });
  }

  // -------------------------------------------------------------------------------------------------

  #emit(event: ClaimEvent): void {
    this.config.onClaim?.(event);
  }

  #notify(): void {
    for (const listener of [...this.#listeners]) listener();
  }

  #sleep(ms: number): Promise<void> {
    return new Promise((resolve) => {
      const wake = () => {
        clearTimeout(timer);
        this.#sleepers.delete(wake);
        resolve();
      };
      const timer = setTimeout(wake, ms);
      this.#sleepers.add(wake);
    });
  }

  #wakeAll(): void {
    for (const wake of [...this.#sleepers]) wake();
  }

  #dispose(): void {
    if (this.#disposed) return;
    this.#disposed = true;
    this.#wakeAll();
    this.onDispose();
  }

  /** Claims until held, closed or given up; tries again while busy, for as long as a `<Claim>` is attached. */
  async #run(): Promise<void> {
    const { host, bead, worker, ttlMs } = this.config;
    let failures = 0;
    for (;;) {
      if (this.#owner === null) return this.#dispose();
      let result: ClaimResult;
      try {
        result = await host.claim({ journal: bead, worker, ttlMs });
        failures = 0;
      } catch (error) {
        if (transient(error) && ++failures < RETRIES) {
          await this.#sleep(backoff(failures));
          continue;
        }
        return this.#fail(error);
      }
      if (result.status === "closed") {
        this.phase = "closed";
        this.#emit({ event: "claim-already-closed", bead });
        this.#notify();
        if (this.#owner === null) this.#dispose();
        return;
      }
      if (result.status === "held") return this.#hold(result.epoch);
      this.phase = "busy";
      if (this.#lastBusy !== result.holder) {
        this.#lastBusy = result.holder;
        this.#emit({ event: "claim-busy", bead, holder: result.holder, leaseUntil: result.leaseUntil });
        this.#notify();
      }
      await this.#sleep(Math.max(10, Math.min(ttlMs, result.leaseUntil - Date.now() + 10)));
    }
  }

  #fail(error: unknown): void {
    this.failure = error instanceof Error ? error : new Error(String(error));
    this.phase = "lost";
    this.#notify();
    if (this.#owner === null) this.#dispose();
  }

  async #hold(epoch: Epoch): Promise<void> {
    const { host, bead } = this.config;
    const options = this.config.root ?? {};
    this.epoch = epoch;
    this.phase = "held";
    void this.#heartbeat();

    const child = fence(host, bead, () => this.#fenced);
    let root: AtomalRoot;
    for (let attempt = 0;; attempt++) {
      try {
        root = await openRoot(child, bead, epoch, {
          ...options,
          watchMs: options.watchMs ?? 50,
          onIssue: (issue) => {
            if (!this.#fenced) options.onIssue?.(issue);
          },
          // Called from inside React's commit: act on it once React is done.
          onUncaughtError: (error) => {
            options.onUncaughtError?.(error);
            setTimeout(() => void this.#uncaught(error), 0);
          },
        });
        break;
      } catch (error) {
        if (this.phase !== "held") return;
        if (transient(error) && attempt < RETRIES) {
          await this.#sleep(backoff(attempt));
          continue;
        }
        return this.#lose(`could not fold ${bead}: ${message(error)}`);
      }
    }
    if (this.phase !== "held") return; // Lost while folding: the child never renders.
    this.#root = root;
    this.#emit({ event: "claim-held", bead, epoch, head: root.store.head });
    this.#notify();
    root.render(this.#child, () => {
      // A replayed settlement is already available when the child first renders.
      void root.store.waitFor(settleKey([{ name: bead }]), "settle").then((entry) => this.#settled(entry));
    });
  }

  async #heartbeat(): Promise<void> {
    const { host, bead, ttlMs } = this.config;
    const interval = Math.max(10, Math.floor(ttlMs / 3));
    while (this.phase === "held" || this.phase === "closing") {
      await this.#sleep(interval);
      if (this.phase !== "held" && this.phase !== "closing") return;
      const stopped = this.#root?.store.errors[0];
      if (stopped !== undefined) {
        // The root's watch loop stopped: host-written entries would no longer arrive.
        return this.#lose(`watching ${bead} failed: ${message(stopped)}`);
      }
      try {
        await host.heartbeat({ journal: bead, epoch: this.epoch, ttlMs });
      } catch (error) {
        if (error instanceof HostError && (error.code === "stale-epoch" || error.code === "not-found")) {
          return this.#lose(`heartbeat refused: ${error.message}`);
        }
        // Anything else is tried again at the next beat; the host decides whether the lease ran out.
      }
    }
  }

  async #settled(entry: JournalEntry): Promise<void> {
    if (this.phase !== "held") return;
    this.phase = "closing";
    const output = (entry.payload as unknown as SettlePayload).output;
    await this.#close("done", output);
  }

  async #uncaught(error: unknown): Promise<void> {
    if (this.phase !== "held") return;
    // A host error is not the agent's failure: a stale epoch means another holder has the bead, and
    // anything else leaves the bead for the next claim once the lease runs out.
    if (error instanceof HostError) {
      return this.#lose(error.code === "stale-epoch" ? error.message : `host failure: ${error.message}`);
    }
    this.phase = "closing";
    await this.#close("failed", { ...errorPayload(error) });
  }

  async #close(status: "done" | "failed", result: Json): Promise<void> {
    const { host, bead } = this.config;
    // Unmount queues holds for detached requests while the claim still permits them.
    await this.#unmount()?.idle();
    for (let attempt = 0;; attempt++) {
      if (this.phase !== "closing") return;
      try {
        await host.close({ journal: bead, epoch: this.epoch, status, result });
        break;
      } catch (error) {
        if (error instanceof HostError && error.code === "stale-epoch") {
          return this.#lose(`close refused: ${error.message}`);
        }
        if (transient(error) && attempt < RETRIES) {
          await this.#sleep(backoff(attempt));
          continue;
        }
        return this.#lose(`close failed: ${message(error)}`);
      }
    }
    this.#stop("closed");
    this.#emit({ event: "claim-closed", bead, epoch: this.epoch, status, result });
    this.#notify();
    if (this.#owner === null) this.#dispose();
  }

  #lose(reason: string): void {
    if (this.phase === "closed" || this.phase === "lost") return;
    this.#stop("lost");
    this.#emit({ event: "claim-lost", bead: this.config.bead, epoch: this.epoch, reason });
    this.#notify();
    if (this.#owner === null) this.#dispose();
  }

  /** Fences and unmounts the child root, and ends the heartbeat. */
  #stop(phase: "closed" | "lost"): void {
    this.phase = phase;
    this.#fenced = true;
    this.#wakeAll();
    this.#unmount();
  }

  #unmount(): AtomalRoot | undefined {
    const root = this.#root;
    this.#root = undefined;
    root?.unmount();
    return root;
  }
}

// ---------------------------------------------------------------------------------------------------
// The component

/**
 * Claims `bead` once its tree commits and renders `children` in the bead's own root while the claim
 * is held. Renders nothing in its parent's tree.
 */
export function Claim({ bead, ttl, worker, children }: ClaimProps): ReactNode {
  const runtime = currentRuntime();
  const work = use(WorkContext);
  if (typeof bead !== "string" || bead === "") throw new TypeError("<Claim> needs a bead id");
  const who = worker ?? work?.worker;
  if (who === undefined) throw new TypeError("<Claim> needs a worker prop or a WorkContext worker");
  const lease = ttlMs(ttl);
  const [owner] = useState(() => ({}));
  const [refused, setRefused] = useState<Error | null>(null);
  const [session, setSession] = useState<ClaimSession | null>(null);

  const subscribe = useCallback(
    (listen: () => void) => session?.subscribe(listen) ?? (() => {}),
    [session],
  );
  const failure = useSyncExternalStore(subscribe, () => session?.failure);

  useLayoutEffect(() => {
    const claim = sessionFor({
      host: runtime.host,
      bead,
      worker: who,
      ttlMs: lease,
      root: work?.root,
      onClaim: work?.onClaim,
    });
    const error = claim.attach(owner, children);
    if (error !== undefined) {
      setRefused(error);
      return;
    }
    setRefused(null);
    setSession(claim);
    return () => claim.detach(owner);
  }, [runtime.host, bead, who, lease]);

  useLayoutEffect(() => {
    session?.update(owner, children);
  }, [session, children]);

  if (refused !== null) throw refused;
  if (failure !== undefined) throw failure;
  return null;
}
