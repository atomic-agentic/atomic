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
  outDir: '../crates/atomic/assets/console',
  build: { format: 'directory', inlineStylesheets: 'never', assets: '_astro' },
  vite: { build: { assetsInlineLimit: 0 } },
  devToolbar: { enabled: false },
});
