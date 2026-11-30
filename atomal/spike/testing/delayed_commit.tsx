// Recovery fixture for a root whose settlement already exists before its first React commit.
import { use, useLayoutEffect } from "react";

let delay: Promise<void> | undefined;

export function DelayedCommit({ audit }: { audit: string }): null {
  delay ??= new Promise<void>((resolve) => setTimeout(resolve, 600));
  use(delay);
  useLayoutEffect(() => {
    Deno.writeTextFileSync(audit, "committed");
  }, [audit]);
  return null;
}
