import { spike } from "./harness.ts";

const blocked = "requires an integrated renderer Host.turn that restores the recorded worktree, forks the " +
  "completed Codex transcript and reapplies the original host policy after process loss";

spike(7, "retry resumes at the recorded commit and thread position without partial work", () => {
  return Promise.reject(new Error(blocked));
}, { blocked });
