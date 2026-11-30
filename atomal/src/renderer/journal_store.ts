// The renderer's view of one journal: every entry folded so far, indexed by key and kind.
//
// Entries reach the store three ways: `load` (recovery from a fold, including its snapshot),
// `append` (the entry the host recorded, which on a repeat is the first entry), and `watch`
// (host-written entries, by long-polling `fold`). The store keeps one copy of each seq however it
// arrived, and tells subscribers after each batch.
//
// The fold cursor only advances on what `fold` returned, never on an append's seq, so a host entry
// with a lower seq than an append that came back first is still fetched.

import type {
  AppendEntry,
  EntryKind,
  Epoch,
  Host,
  JournalEntry,
  JournalId,
  Json,
  Key,
  Seq,
} from "../host.ts";
import { checkKey, encodeKey } from "../keys.ts";

const LEGACY_SNAPSHOT_FORMAT = "atomal.entries/1";
export const SNAPSHOT_FORMAT = "atomal.entries/2";

export interface RendererSnapshot {
  format: typeof SNAPSHOT_FORMAT;
  entries: JournalEntry[];
}

const ENTRY_KINDS = {
  read: true,
  state: true,
  delivery: true,
  settle: true,
  error: true,
  admission: true,
  proposal: true,
  ask: true,
  outcome: true,
  timer: true,
  signal: true,
  command: true,
  turn: true,
} satisfies Record<EntryKind, true>;

function decodeSnapshot(
  state: Json,
  upTo: Seq,
  journal: JournalId,
): { entries: JournalEntry[]; format: typeof SNAPSHOT_FORMAT | typeof LEGACY_SNAPSHOT_FORMAT } {
  if (!Number.isSafeInteger(upTo) || upTo < 0) {
    throw new Error(`Invalid renderer snapshot: invalid upTo ${upTo}`);
  }
  if (
    state === null || typeof state !== "object" || Array.isArray(state) ||
    (state.format !== SNAPSHOT_FORMAT && state.format !== LEGACY_SNAPSHOT_FORMAT) ||
    !Array.isArray(state.entries)
  ) {
    throw new Error(`Invalid renderer snapshot: expected ${SNAPSHOT_FORMAT} with entries`);
  }
  const entries = state.entries as unknown as JournalEntry[];
  for (const entry of entries) {
    if (
      entry === null || typeof entry !== "object" ||
      !Number.isSafeInteger(entry.seq) || entry.seq < 1
    ) {
      throw new Error("Invalid renderer snapshot: entry has no valid sequence");
    }
    if (entry.seq > upTo) {
      throw new Error(`Invalid renderer snapshot: entry seq ${entry.seq} exceeds upTo ${upTo}`);
    }
    if (
      entry.journal !== journal || typeof entry.kind !== "string" ||
      !Object.hasOwn(ENTRY_KINDS, entry.kind) ||
      !Number.isSafeInteger(entry.epoch) || entry.epoch < 0 || !Object.hasOwn(entry, "payload") ||
      (entry.kind === "delivery"
        ? entry.answers === undefined || !Number.isSafeInteger(entry.answers) || entry.answers < 1
        : Object.hasOwn(entry, "answers"))
    ) {
      throw new Error(`Invalid renderer snapshot: invalid journal entry at seq ${entry.seq}`);
    }
    try {
      checkKey(entry.key);
    } catch (cause) {
      throw new Error(`Invalid renderer snapshot: invalid key at seq ${entry.seq}`, { cause });
    }
    if (entry.key[0].name !== journal) {
      throw new Error(`Invalid renderer snapshot: key at seq ${entry.seq} is outside journal ${journal}`);
    }
  }
  return { entries, format: state.format };
}

type Listener = () => void;

function slot(key: Key, kind: EntryKind): string {
  return `${kind} ${encodeKey(key)}`;
}

export class JournalStore {
  /** Every entry, in seq order. */
  readonly #entries: JournalEntry[] = [];
  readonly #bySeq = new Map<Seq, JournalEntry>();
  readonly #bySlot = new Map<string, JournalEntry[]>();
  readonly #byScope = new Map<string, JournalEntry[]>();
  readonly #deliveries = new Map<Seq, JournalEntry>();
  readonly #listeners = new Set<Listener>();
  readonly #waiters = new Map<string, ((entry: JournalEntry) => void)[]>();
  #cursor: Seq = 0;
  #version = 0;
  #snapshot: { upTo: Seq; state: Json } | undefined;
  /** Errors from the watch loop, in order. The loop stops at the first one. */
  readonly errors: unknown[] = [];

  constructor(readonly host: Host, readonly journal: JournalId, readonly epoch: Epoch) {}

  /** Bumped by every batch that added at least one entry. */
  get version(): number {
    return this.#version;
  }

  /** The highest seq this store holds, or 0. */
  get head(): Seq {
    return this.#entries.length === 0 ? 0 : this.#entries[this.#entries.length - 1].seq;
  }

  /** The snapshot recovery started from, if the host had one. */
  get snapshot(): { upTo: Seq; state: Json } | undefined {
    return this.#snapshot;
  }

  /** Every entry, in seq order. */
  all(): readonly JournalEntry[] {
    return this.#entries;
  }

  /** Recovery: folds the whole journal (from the latest snapshot, if any) into the store. */
  async load(): Promise<void> {
    const folded = await this.host.fold({ journal: this.journal });
    const snapshot = folded.snapshot;
    let entries = folded.entries;
    if (snapshot) {
      const decoded = decodeSnapshot(snapshot.state, snapshot.upTo, this.journal);
      if (decoded.format === LEGACY_SNAPSHOT_FORMAT) {
        // Older snapshots could skip entries that the renderer had yet to fold.
        entries = (await this.host.fold({ journal: this.journal, after: 0 })).entries;
      } else {
        entries = [...decoded.entries, ...entries];
        this.#cursor = Math.max(this.#cursor, snapshot.upTo);
      }
    }
    this.#snapshot = snapshot;
    this.#advance(entries);
    this.apply(entries);
  }

  /** Captures a complete journal prefix, including host entries not yet seen by the watcher. */
  async snapshotState(upTo: Seq): Promise<RendererSnapshot> {
    if (!Number.isSafeInteger(upTo) || upTo < 0) throw new RangeError(`Invalid snapshot cursor: ${upTo}`);
    if (upTo > this.#cursor) {
      const folded = await this.host.fold({ journal: this.journal, after: this.#cursor });
      this.#advance(folded.entries);
      this.apply(folded.entries);
      if (upTo > this.#cursor) {
        throw new RangeError(`Snapshot cursor ${upTo} is beyond the confirmed journal`);
      }
    }
    return { format: SNAPSHOT_FORMAT, entries: this.#entries.filter((entry) => entry.seq <= upTo) };
  }

  /** Adds entries the store does not hold yet, then tells subscribers once. */
  apply(entries: readonly JournalEntry[]): void {
    let added = 0;
    for (const entry of [...entries].sort((a, b) => a.seq - b.seq)) {
      if (this.#bySeq.has(entry.seq)) continue;
      this.#insert(entry);
      added++;
    }
    if (added === 0) return;
    this.#version++;
    for (const entry of entries) this.#wake(entry);
    for (const listener of [...this.#listeners]) listener();
  }

  /** Every entry under exactly this key, optionally of one kind, in seq order. */
  entries(key: Key, kind?: EntryKind): readonly JournalEntry[] {
    if (kind !== undefined) return this.#bySlot.get(slot(key, kind)) ?? [];
    const text = encodeKey(key);
    return this.#entries.filter((e) => encodeKey(e.key) === text);
  }

  /** The first entry under this key and kind: for one-per-key kinds, the recorded one. */
  first(key: Key, kind: EntryKind): JournalEntry | undefined {
    return this.#bySlot.get(slot(key, kind))?.[0];
  }

  /** The last entry under this key and kind. */
  last(key: Key, kind: EntryKind): JournalEntry | undefined {
    const list = this.#bySlot.get(slot(key, kind));
    return list?.[list.length - 1];
  }

  /** Every entry whose enclosing scope (`key.slice(0, -1)`) is `scope`, optionally of one kind. */
  within(scope: Key, kind?: EntryKind): readonly JournalEntry[] {
    const list = this.#byScope.get(encodeKey(scope)) ?? [];
    return kind === undefined ? list : list.filter((e) => e.kind === kind);
  }

  /** The delivery entry that answers `seq`, if one was recorded. */
  deliveryFor(seq: Seq): JournalEntry | undefined {
    return this.#deliveries.get(seq);
  }

  /** Resolves with the first entry under this key and kind, now or when it arrives. */
  waitFor(key: Key, kind: EntryKind): Promise<JournalEntry> {
    const found = this.first(key, kind);
    if (found) return Promise.resolve(found);
    const s = slot(key, kind);
    return new Promise((resolve) => {
      const list = this.#waiters.get(s) ?? [];
      list.push(resolve);
      this.#waiters.set(s, list);
    });
  }

  /**
   * Appends through the host under this store's epoch, applies what the host recorded, and returns
   * the recorded entries in request order. On a repeat the recorded entry is the first one, and its
   * payload may differ from what was sent: callers must use it.
   */
  async append(entries: AppendEntry[]): Promise<JournalEntry[]> {
    const result = await this.host.append({ journal: this.journal, epoch: this.epoch, entries });
    const recorded = result.entries.map((e) => e.entry);
    this.apply(recorded);
    return recorded;
  }

  subscribe(listener: Listener): () => void {
    this.#listeners.add(listener);
    return () => this.#listeners.delete(listener);
  }

  /**
   * Long-polls the host for entries after the fold cursor and applies them, until stopped or until a
   * call fails (recorded in `errors`). Returns the stop function.
   */
  watch(waitMs = 1_000): () => void {
    let stopped = false;
    const loop = async () => {
      while (!stopped) {
        try {
          const folded = await this.host.fold({ journal: this.journal, after: this.#cursor, waitMs });
          if (stopped) return;
          this.#advance(folded.entries);
          this.apply(folded.entries);
        } catch (error) {
          if (!stopped) this.errors.push(error);
          return;
        }
      }
    };
    loop();
    return () => {
      stopped = true;
    };
  }

  #advance(entries: readonly JournalEntry[]): void {
    for (const entry of entries) this.#cursor = Math.max(this.#cursor, entry.seq);
  }

  #insert(entry: JournalEntry): void {
    this.#bySeq.set(entry.seq, entry);
    let i = this.#entries.length;
    while (i > 0 && this.#entries[i - 1].seq > entry.seq) i--;
    this.#entries.splice(i, 0, entry);
    push(this.#bySlot, slot(entry.key, entry.kind), entry);
    if (entry.key.length > 1) push(this.#byScope, encodeKey(entry.key.slice(0, -1)), entry);
    if (entry.kind === "delivery" && entry.answers !== undefined && !this.#deliveries.has(entry.answers)) {
      this.#deliveries.set(entry.answers, entry);
    }
  }

  #wake(entry: JournalEntry): void {
    const s = slot(entry.key, entry.kind);
    const list = this.#waiters.get(s);
    if (!list) return;
    this.#waiters.delete(s);
    const first = this.first(entry.key, entry.kind)!;
    for (const resolve of list) resolve(first);
  }
}

/** Inserts in seq order: entries usually arrive in order, so this is an append. */
function push(map: Map<string, JournalEntry[]>, k: string, entry: JournalEntry): void {
  const list = map.get(k) ?? [];
  let i = list.length;
  while (i > 0 && list[i - 1].seq > entry.seq) i--;
  list.splice(i, 0, entry);
  map.set(k, list);
}
