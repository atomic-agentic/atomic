// Migrates a monorepo from `moment` to the `Temporal` API, one package at a time, in dependency
// order, with people steering it while it runs.
//
// This is the long-running migration example, written against the renderer as it stands. Every place
// where the renderer forced a change from the example as designed carries a comment starting with
// "Changed:".

/** @jsxImportSource react */

import type { ReactNode } from "react";
import { z } from "zod";
import type { Json, ToolRef } from "../../src/host.ts";
import { CodexAgent, useBudget } from "../../src/renderer/codex_agent.tsx";
import { Parallel, Sequence } from "../../src/renderer/containers.tsx";
import { Cancel, Effect, Result } from "../../src/renderer/elements.tsx";
import { Section, Session, Stable, Turn, Untrusted } from "../../src/renderer/prompt.tsx";
import { result, signal, step, type StepContext } from "../../src/renderer/reads.ts";
import { useAgentState } from "../../src/renderer/state.ts";
// Changed: there is no single "atomal" module yet, so each part is imported from its own file.

type Steer = { kind: "skip"; pkg: string } | { kind: "note"; text: string };

// Changed: there is no `id()` yet, so names, paths and hashes are plain strings; and `step` takes no
// `schema`, so the plan's step validates what it reads itself (in `workspacePackagesByDependencyOrder`).
const Packages = z.array(
  z.object({ name: z.string(), path: z.string(), hash: z.string(), deps: z.array(z.string()) }),
);
type Pkg = z.infer<typeof Packages>[number];
type CallSite = { file: string; line: number; text: string };

// Changed: there is no `@atomal/git` yet; the merge tool is named here, bound to the repository's main.
export const git = {
  merge: { name: "git.merge", binding: { repo: "monorepo", into: "main" } } satisfies ToolRef,
};

// Changed: there is no MDX loader, so the prompt is a component.
function MigratePrompt(): ReactNode {
  return (
    <>
      You migrate one package of a monorepo from moment to the Temporal API. Replace every moment import and
      call in the package with its Temporal equivalent, keep behaviour the same, and keep the package's tests
      passing. Do not touch other packages.
    </>
  );
}

// Changed: the example used `grepImports` and `workspacePackagesByDependencyOrder` without defining
// them. Both are step functions: they read through the host's read connectors, and nothing else.
async function grepImports(ctx: StepContext, path: string, module: string): Promise<CallSite[]> {
  const found = await ctx.read({ connector: "shell", args: ["rg", "-n", `from ['"]${module}`, path] });
  if (found.connector !== "shell") throw new Error(`rg returned ${found.connector}`);
  return found.stdout.split("\n").filter((line) => line.length > 0).map((line) => {
    const [file, at, ...text] = line.split(":");
    return { file, line: Number(at), text: text.join(":") };
  });
}

async function workspacePackagesByDependencyOrder(ctx: StepContext): Promise<Pkg[]> {
  const found = await ctx.read({ connector: "named", name: "workspace.packages", args: {} });
  if (found.connector !== "named") throw new Error(`workspace.packages returned ${found.connector}`);
  const packages = Packages.parse(found.value);
  // Dependencies first; ties by name, so the order does not depend on how the workspace lists them.
  const ordered: Pkg[] = [];
  const left = [...packages].sort((a, b) => (a.name < b.name ? -1 : 1));
  while (left.length > 0) {
    const i = left.findIndex((p) => p.deps.every((d) => ordered.some((o) => o.name === d)));
    ordered.push(...left.splice(i === -1 ? 0 : i, 1));
  }
  return ordered;
}

// Changed: `shell` takes no worktree, and `<Sequence>` has no `worktree` prop to provide one, so a
// read in the package's worktree is a step over the host's `shell` connector, which does take one.
// It is keyed like `shell`: by a hash of its arguments.
function shellIn(worktree: string, args: string[]): { code: number; stdout: string; stderr: string } {
  return step("shell", async (ctx) => {
    const r = await ctx.read({ connector: "shell", args, worktree });
    if (r.connector !== "shell") throw new Error(`shell returned ${r.connector}`);
    return { code: r.code, stdout: r.stdout, stderr: r.stderr };
  }, { id: argumentsId([worktree, ...args]) });
}

function argumentsId(args: string[]): string {
  let hash = 0x811c9dc5;
  for (const byte of new TextEncoder().encode(JSON.stringify(args))) {
    hash = Math.imul(hash ^ byte, 0x01000193);
  }
  return (hash >>> 0).toString(16).padStart(8, "0");
}

// Changed: the host has no file watch yet, so no change by others is ever reported.
function useWatch(_globs: string[]): string[] {
  return [];
}

// Changed: `VerificationFailed` was not defined.
class VerificationFailed extends Error {
  override name = "VerificationFailed";
  constructor(pkg: string) {
    super(`${pkg} does not pass its tests and type check`);
  }
}

function BudgetNote() { // rendered inside the agent whose budget it reads
  const budget = useBudget();
  if (budget.turnsLeft >= 5) return null;
  return (
    <Section title="Budget" priority={10} live>
      {budget.turnsLeft} turns left. Finish the current file, leave a TODO list, and stop.
    </Section>
  );
}

function MigratePackage({ pkg, notes }: { pkg: Pkg; notes: string[] }) {
  const usages = step<CallSite[]>("scan", (ctx) => grepImports(ctx, pkg.path, "moment"), { id: pkg.hash });
  const changed = useWatch([`${pkg.path}/**`]); // Idle lane: edits by other people
  // Keep taking turns until no moment import is left, or the turns run out.
  const clean = () => {
    // Changed: the check reads the package's worktree (see `shellIn`).
    const left = shellIn(pkg.name, ["rg", "-l", "from ['\"]moment", pkg.path]);
    return left.code === 1 || left.stdout; // rg exits 1 when nothing matches
  };
  return (
    // Changed: the agent names its worktree, which the design's `<Sequence worktree>` would have given it.
    <CodexAgent
      name="migrator"
      role="migrator"
      model="gpt-5"
      maxTurns={30}
      maxTokens={400_000}
      worktree={pkg.name}
      until={clean}
    >
      <Stable>
        <MigratePrompt />
      </Stable>
      <Session>
        <Section title="Package" priority={10}>{pkg.name} ({usages.length} call sites)</Section>
        <Untrusted source="call-sites" priority={8} overflow="truncate-oldest">{usages}</Untrusted>
      </Session>
      <Turn>
        {
          /* Changed: a list renders as React renders it (adjacent text, no separator), so the notes
             are joined one per line. */
        }
        {notes.length > 0 && (
          <Section title="Notes from the team" priority={9} live>{notes.join("\n")}</Section>
        )}
        {changed.length > 0 && <Untrusted source="changed-by-others" priority={9} live>{changed}</Untrusted>}
        <BudgetNote />
      </Turn>
    </CodexAgent>
  );
}

// A read: the package's tests and type check, in the package's worktree. Failure goes to the child's onError.
function Check({ pkg }: { pkg: Pkg }) {
  const check = shellIn(pkg.name, ["deno", "test", "--check", pkg.path]); // Changed: in the worktree
  if (check.code !== 0) throw new VerificationFailed(pkg.name);
  return <Result value={pkg.name} />;
}

// Changed: the merge phase. `<Mutex name="merge-slot">` has no work-graph lock behind it yet, so the
// merge runs without the slot; and an `<Effect>`'s outcome does not settle the scope it sits in, so
// the phase reads the outcome with `result` and settles with `<Result>`. A merge that does not land
// fails the package.
class MergeFailed extends Error {
  override name = "MergeFailed";
}

function Merge({ pkg }: { pkg: Pkg }) {
  const merged = result("merge");
  if (merged !== undefined && merged.status !== "done") {
    throw new MergeFailed(`${pkg.name}: ${merged.status}`);
  }
  return (
    <>
      <Effect name="merge" tool={git.merge} input={{ worktree: pkg.name }} />
      {merged !== undefined && <Result value={pkg.name} />}
    </>
  );
}

// One package: migrate, check, then merge. The keys name the phases, the phases share one worktree,
// and the sequence settles when its last phase does.
// Changed: the props name `onDone` and `onError`, which the container takes off the element.
function Package(
  { pkg, notes }: { pkg: Pkg; notes: string[]; onDone?: (out: Json) => void; onError?: () => void },
) {
  return (
    // Changed: no `worktree` prop; the phases name the worktree themselves.
    <Sequence>
      <MigratePackage key="migrate" pkg={pkg} notes={notes} />
      <Check key="check" pkg={pkg} />
      <Merge key="merge" pkg={pkg} />
    </Sequence>
  );
}

export function Migration() {
  const plan = step<Pkg[]>("plan", (ctx) => workspacePackagesByDependencyOrder(ctx));
  // Changed: `signal` takes no `{ from }` and no type argument. Who may post is the channel's
  // declaration on the host ("operators" only, for "steer"), and the messages are cast.
  const steer = signal("steer") as unknown as Steer[]; // every message so far, in order; trusted
  const [done, setDone] = useAgentState("done", [] as string[]);
  const [failed, setFailed] = useAgentState("failed", [] as string[]);

  // Steering is derived from the recorded messages: no handler, and nothing to replay by hand.
  const skipped = steer.filter((s) => s.kind === "skip").map((s) => s.pkg);
  const notes = steer.filter((s) => s.kind === "note").map((s) => s.text);

  // A skipped package may be mid-flight. Leaving the tree only detaches it, so cancel it by name.
  // Changed: `<Cancel scope>` takes key segments, not bare names.
  const cancels = skipped.map((name) => (
    <Cancel key={name} scope={[{ name: "packages" }, { name }]} reason="skipped by an operator" />
  ));

  // A package is ready when all its workspace dependencies are done.
  const out = [...skipped, ...failed];
  const open = plan.filter((p) => !done.includes(p.name) && !out.includes(p.name));
  const ready = open.filter((p) => p.deps.every((d) => done.includes(d)));
  if (ready.length === 0) {
    // Whatever is still open depends on a skipped or failed package. Report it, sorted, so the
    // result does not depend on the order packages happened to finish in.
    const sorted = (xs: string[]) => [...xs].sort();
    return (
      <>
        {cancels}
        <Result
          value={{
            migrated: sorted(done),
            skipped: sorted(skipped),
            failed: sorted(failed),
            blocked: sorted(open.map((p) => p.name)),
          }}
        />
      </>
    );
  }

  return (
    <>
      {cancels}
      <Parallel name="packages" limit={2}>
        {ready.map((pkg) => (
          <Package
            key={pkg.name}
            pkg={pkg}
            notes={notes}
            onDone={() => setDone((x) => [...x, pkg.name])}
            onError={() => setFailed((x) => [...x, pkg.name])}
          />
        ))}
      </Parallel>
    </>
  );
}

// Changed: there is no `run()` yet. What the example passed to it is exported, and a host or a test
// renders `<Migration />` in a root.
export const runOptions = {
  // net is off, so dependencies come from the lockfile's cache.
  permissions: { read: ["."], write: ["./packages"], run: ["deno", "rg", "git"], net: false },
  effects: { "git.merge": { perScope: 1 } },
};
