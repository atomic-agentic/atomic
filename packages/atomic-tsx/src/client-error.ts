// Client-bundle safety guard exposed via package.json `"browser"` export condition.
// Replaces the custom Webpack `AtomicServerOnly` plugin from `next-handoff`.

throw new Error(
  "@atomic/tsx can only run on the server (Next.js Server Actions, Server Components, or Route Handlers).",
);
