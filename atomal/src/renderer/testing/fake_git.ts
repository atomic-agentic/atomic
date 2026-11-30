// An in-memory repository for example tests: commits, named worktrees, a main branch, and the few
// read-only commands the examples run against it.
//
// Commits are content addressed (a hash of the files alone, with no parent and no time), so the same
// files give the same commit in every run, whatever order independent work happened in. A worktree
// is cut from the base commit the first time it is used, never from a moving main, for the same
// reason. A merge applies the worktree's changes since the base onto main.

import { createHash } from "node:crypto";
import type { Json } from "../../host.ts";

export type Files = Record<string, string>;

export interface WorkspacePackage {
  name: string;
  path: string;
  deps: string[];
}

export interface ShellOutcome {
  code: number;
  stdout: string;
  stderr: string;
}

function hash(value: string): string {
  return createHash("sha256").update(value).digest("hex").slice(0, 12);
}

function sortedFiles(files: Files): [string, string][] {
  return Object.entries(files).sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0));
}

function under(path: string, dir: string): boolean {
  return path === dir || path.startsWith(dir.endsWith("/") ? dir : `${dir}/`);
}

export class FakeGit {
  readonly #commits = new Map<string, Files>();
  readonly #worktrees = new Map<string, string>();
  readonly base: string;
  #main: string;
  /** Every merge into main, in order: the worktree and the commit merged. */
  readonly merges: { worktree: string; commit: string }[] = [];

  constructor(files: Files, readonly packages: readonly WorkspacePackage[]) {
    this.base = this.#store(files);
    this.#main = this.base;
  }

  #store(files: Files): string {
    const id = `c${hash(JSON.stringify(sortedFiles(files)))}`;
    if (!this.#commits.has(id)) this.#commits.set(id, { ...files });
    return id;
  }

  get main(): string {
    return this.#main;
  }

  /** The files of a commit. */
  files(commit: string): Files {
    const files = this.#commits.get(commit);
    if (files === undefined) throw new Error(`no commit ${commit}`);
    return { ...files };
  }

  /** A worktree's head, cut from the base on first use. Without a worktree: main. */
  head(worktree?: string): string {
    if (worktree === undefined) return this.#main;
    let head = this.#worktrees.get(worktree);
    if (head === undefined) {
      head = this.base;
      this.#worktrees.set(worktree, head);
    }
    return head;
  }

  /** Resets a worktree to a commit, discarding whatever it held. */
  checkout(worktree: string, commit: string): void {
    this.files(commit);
    this.#worktrees.set(worktree, commit);
  }

  /** Applies edits (`null` deletes a file) to a worktree and commits them. Returns the new head. */
  commit(worktree: string, edits: Record<string, string | null>): string {
    const files = this.files(this.head(worktree));
    for (const [path, content] of Object.entries(edits)) {
      if (content === null) delete files[path];
      else files[path] = content;
    }
    const id = this.#store(files);
    this.#worktrees.set(worktree, id);
    return id;
  }

  /** Applies a worktree's changes since the base onto main. Returns the worktree commit merged. */
  merge(worktree: string): string {
    const head = this.head(worktree);
    const base = this.files(this.base);
    const theirs = this.files(head);
    const main = this.files(this.#main);
    for (const path of new Set([...Object.keys(base), ...Object.keys(theirs)])) {
      if (base[path] === theirs[path]) continue;
      if (theirs[path] === undefined) delete main[path];
      else main[path] = theirs[path];
    }
    this.#main = this.#store(main);
    this.merges.push({ worktree, commit: head });
    return head;
  }

  /** The workspace's packages, each with a hash of its files on main. */
  workspace(): Json {
    const files = sortedFiles(this.files(this.#main));
    return this.packages.map((pkg) => ({
      name: pkg.name,
      path: pkg.path,
      deps: [...pkg.deps],
      hash: hash(JSON.stringify(files.filter(([path]) => under(path, pkg.path)))),
    }));
  }

  /**
   * The read-only commands the examples run, in a worktree (or on main):
   *
   * - `rg -l PATTERN DIR`: the files under DIR matching PATTERN; exit 1 when none do.
   * - `rg -n PATTERN DIR`: `file:line:text` for each matching line; exit 1 when none do.
   * - `deno test --check DIR`: fails when a file under DIR still imports `moment` or holds `BROKEN`.
   */
  shell(args: readonly string[], worktree?: string): ShellOutcome {
    const files = sortedFiles(this.files(this.head(worktree)));
    if (args[0] === "rg" && args.length === 4 && (args[1] === "-l" || args[1] === "-n")) {
      const pattern = new RegExp(args[2]);
      const lines: string[] = [];
      for (const [path, content] of files) {
        if (!under(path, args[3])) continue;
        if (args[1] === "-l") {
          if (pattern.test(content)) lines.push(path);
          continue;
        }
        content.split("\n").forEach((text, i) => {
          if (pattern.test(text)) lines.push(`${path}:${i + 1}:${text}`);
        });
      }
      return lines.length === 0
        ? { code: 1, stdout: "", stderr: "" }
        : { code: 0, stdout: `${lines.join("\n")}\n`, stderr: "" };
    }
    if (args[0] === "deno" && args[1] === "test" && args[2] === "--check" && args.length === 4) {
      const broken = files.filter(([path, content]) =>
        under(path, args[3]) && (/from ['"]moment/.test(content) || content.includes("BROKEN"))
      );
      return broken.length === 0
        ? { code: 0, stdout: "ok | all tests passed\n", stderr: "" }
        : { code: 1, stdout: "", stderr: broken.map(([path]) => `error: ${path} does not check\n`).join("") };
    }
    return { code: 127, stdout: "", stderr: `${args[0]}: not available in the fake repository\n` };
  }
}
