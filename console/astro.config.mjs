// SPDX-License-Identifier: Apache-2.0
import { defineConfig } from 'astro/config';
import react from '@astrojs/react';

// The pages are built into the atomic binary's assets and served under a
// Content-Security-Policy with no 'unsafe-inline': every stylesheet and
// script is its own file. tools/build.mjs moves the few inline scripts and
// styles Astro still writes (its island loader) into files, and refuses an
// output that keeps any.
export default defineConfig({
  integrations: [react()],
  output: 'static',
  // tools/build.mjs copies dist/ into the binary's assets, which CI mounts
  // apart from console/, where a rename across the two would fail.
  outDir: './dist',
  build: { format: 'directory', inlineStylesheets: 'never', assets: '_astro' },
  vite: { build: { assetsInlineLimit: 0 } },
  devToolbar: { enabled: false },
});
