// The renderer's view of one journal: every entry folded so far, indexed by key and kind.
//
// Entries reach the store three ways: `load` (recovery: fold from the start), `append` (what the
// renderer computed, applied as the host recorded it, which on a repeat is the first entry and not
// the one just sent), and `watch` (host-written entries, by long-polling `fold`). The store keeps one
// copy of each seq however it arrived, and tells subscribers after each batch.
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
import { encodeKey } from "../keys.ts";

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
    this.#snapshot = folded.snapshot;
    if (folded.snapshot) this.#cursor = Math.max(this.#cursor, folded.snapshot.upTo);
    this.#advance(folded.entries);
    this.apply(folded.entries);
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
