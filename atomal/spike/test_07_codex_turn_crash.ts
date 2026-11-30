import { spike } from "./harness.ts";

const blocked =
  "the reference host does not serve turn; an integrated host with Codex is required for a real crash. " +
  "The CodexAgent retry logic has scripted evidence in src/renderer/codex_turns_test.ts";

spike(7, "retry resumes at the recorded commit and thread position without partial work", async () => {
  throw new Error(blocked);
}, { blocked });
