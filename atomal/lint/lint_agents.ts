import { assert, assertEquals } from "@std/assert";

const projectDir = new URL("../", import.meta.url);

export async function lintAgents(paths: string[], flags: string[] = []): Promise<Deno.CommandOutput> {
  return await new Deno.Command(Deno.execPath(), {
    cwd: projectDir,
    // The lint subcommand has no --cached-only flag. The plugin is local and imports nothing.
    args: ["lint", "--deny-import", "--config", "lint/agents.json", ...flags, ...paths],
    stdout: "piped",
    stderr: "piped",
    env: { NO_COLOR: "1" },
  }).output();
}

export async function assertAgentsLint(paths: string[]): Promise<void> {
  const result = await lintAgents(paths);
  const stderr = new TextDecoder().decode(result.stderr).trim();
  assertEquals(result.code, 0, stderr);
  assertEquals(stderr, `Checked ${paths.length} file${paths.length === 1 ? "" : "s"}`);
}

export function assertNoSuppressions(path: string, source: string): void {
  const directives: string[] = [];
  Deno.lint.runPlugin(
    {
      name: "test",
      rules: {
        "no-suppressions": {
          create(context) {
            return {
              Program() {
                for (const comment of context.sourceCode.getAllComments()) {
                  if (/^\s*deno-lint-ignore(?:-file)?\b/m.test(comment.value)) {
                    directives.push(comment.value.trim());
                  }
                }
              },
            };
          },
        },
      },
    },
    path,
    source,
  );
  assert(directives.length === 0, `${path} has lint suppressions: ${directives.join(", ")}`);
}
