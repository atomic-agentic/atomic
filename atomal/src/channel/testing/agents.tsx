import type { ReactNode } from "react";
import { Result } from "../../renderer/elements.tsx";
import { sleep, step } from "../../renderer/reads.ts";
import { Scope } from "../../renderer/scope.tsx";

function RecoverableBody({ pauseMs }: { pauseMs: number }): ReactNode {
  const first = step("first", async ({ read }) => {
    const result = await read({ connector: "named", name: "counted", args: null });
    if (result.connector !== "named" || typeof result.value !== "number") {
      throw new Error("Expected a numeric read");
    }
    return result.value;
  });
  sleep("pause", pauseMs);
  const second = step("second", () => Promise.resolve(first + 1));
  return <Result value={{ first, second }} />;
}

export function Recoverable({ pauseMs }: { pauseMs: number }): ReactNode {
  return (
    <Scope name="main">
      <RecoverableBody pauseMs={pauseMs} />
    </Scope>
  );
}

async function attempt(fn: () => Promise<unknown>) {
  try {
    await fn();
    return { notCapable: false, message: "Operation completed" };
  } catch (error) {
    return { notCapable: error instanceof Deno.errors.NotCapable, message: String(error) };
  }
}

export function Permissions(): ReactNode {
  const result = step("permissions", async () => ({
    fetch: await attempt(() => fetch("http://127.0.0.1:47/")),
    write: await attempt(() =>
      Deno.writeTextFile(new URL("./never-written/probe.txt", import.meta.url), "x")
    ),
    run: await attempt(() => new Deno.Command(Deno.execPath(), { args: ["--version"] }).output()),
  }));
  return <Result value={result} />;
}

export function Broken(): never {
  console.log("render diagnostic");
  throw new Error("uncaught fixture render error");
}
