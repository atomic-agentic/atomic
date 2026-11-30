// SPDX-License-Identifier: Apache-2.0
//
// Which npm packages the built console ships, from the build's own output
// rather than a list kept by hand: every module or asset under node_modules/
// that ends up in a file of the built console names its package. The build
// fails when the packages it finds and the ones SHIPPED lists (whose
// versions, licences and notices the manifest and SBOM carry) differ.

/**
 * The npm packages whose code or fonts the built console holds: the island
 * runtime and React renderer, React and its scheduler, rolldown's module
 * helper, and the three fonts. Their versions and licences go into the
 * manifest, for the SBOM, and their licence files beside it. tools/build.mjs
 * derives the same set from what it emitted and fails when the two differ.
 */
export const SHIPPED = [
  'astro',
  '@astrojs/react',
  '@astrojs/react-renderer',
  'react',
  'react-dom',
  'scheduler',
  'rolldown',
  '@fontsource-variable/funnel-display',
  '@fontsource-variable/funnel-sans',
  '@fontsource-variable/jetbrains-mono',
];

/** The package a module id or file under node_modules/ belongs to, or null. */
export function packageOf(id) {
  const at = id.lastIndexOf('node_modules/');
  if (at < 0) return null;
  const [scope, name] = id.slice(at + 'node_modules/'.length).split('/');
  if (!scope) return null;
  return scope.startsWith('@') ? (name ? `${scope}/${name}` : null) : scope;
}

/**
 * A Vite plugin recording, for each file a build emits, the packages its
 * modules or assets come from. rolldown's own runtime helper, which it writes
 * into a chunk without a node_modules/ path, is rolldown's.
 */
export function recorder(emitted) {
  return {
    name: 'atomic-console-shipped',
    generateBundle(_options, bundle) {
      for (const item of Object.values(bundle)) {
        const ids = item.type === 'chunk' ? item.moduleIds : (item.originalFileNames ?? []);
        const found = emitted.get(item.fileName) ?? new Set();
        for (const id of ids) {
          if (id === '\0rolldown/runtime.js') found.add('rolldown');
          const name = packageOf(id);
          if (name) found.add(name);
        }
        emitted.set(item.fileName, found);
      }
    },
  };
}

/**
 * The packages the built console holds: those of every emitted file that is
 * among `built` (the console's files, by path), and Astro's, whose island
 * loader the pages carry inline when `inlined` is true.
 */
export function shippedPackages(emitted, built, inlined) {
  const names = new Set(inlined ? ['astro'] : []);
  for (const [file, packages] of emitted) {
    if (built.has(file)) for (const name of packages) names.add(name);
  }
  return [...names].sort();
}

/** What a list of shipped packages misses, and what it lists that is not shipped. */
export function differences(derived, listed) {
  const have = new Set(listed);
  const found = new Set(derived);
  return {
    unlisted: derived.filter((name) => !have.has(name)),
    unshipped: listed.filter((name) => !found.has(name)).sort(),
  };
}
