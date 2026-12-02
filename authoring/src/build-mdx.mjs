// SPDX-License-Identifier: Apache-2.0
import { build } from 'esbuild';
import { readFile, readdir, writeFile } from 'node:fs/promises';
import path from 'node:path';

export async function buildMdx(root, out) {
  const result = await build({
    absWorkingDir: root,
    entryPoints: ['src/mdx.mjs'],
    outfile: path.join(out, 'mdx-compiler.mjs'),
    bundle: true,
    format: 'esm',
    platform: 'browser',
    conditions: ['worker'],
    target: 'es2022',
    minify: true,
    legalComments: 'inline',
    metafile: true,
  });

  // Capture the SDK, JSX runtime and Zod as ES modules. Shared chunks keep a
  // single React instance in both the authored component and the reconciler.
  const renderer = await build({
    absWorkingDir: root,
    entryPoints: {
      sdk: 'src/native-mdx-agent.mjs',
      zod: 'renderer-zod',
      jsx: 'src/native-jsx-runtime.mjs',
    },
    outdir: path.join(root, 'native-modules'),
    write: false,
    splitting: true,
    bundle: true,
    format: 'esm',
    platform: 'browser',
    target: 'es2022',
    jsx: 'automatic',
    minify: true,
    legalComments: 'inline',
    metafile: true,
    define: { 'process.env.NODE_ENV': '"production"' },
    alias: {
      react: path.join(root, 'node_modules/react'),
      'react-reconciler': path.join(root, 'node_modules/react-reconciler'),
      zod: path.join(root, 'node_modules/renderer-zod'),
    },
    nodePaths: [path.join(root, 'node_modules')],
    plugins: [{
      name: 'renderer-sha256',
      setup(builder) {
        builder.onResolve({ filter: /^\.\/sha256\.ts$/ }, () => ({
          path: path.resolve(root, '../atomal/src/digest.ts'),
        }));
      },
    }],
  });
  const sortedFiles = [...renderer.outputFiles].sort((a, b) =>
    path.basename(a.path).localeCompare(path.basename(b.path)));
  const graph = Object.fromEntries(sortedFiles.map(file =>
    [`atomic-renderer:///builtin/${path.basename(file.path)}`, file.text]));
  await writeFile(path.join(out, 'mdx-runtime.json'), JSON.stringify(graph) + '\n');
  const sources = Object.keys(renderer.metafile.inputs)
    .filter(file => !file.includes('node_modules/'))
    .map(file => path.relative(path.dirname(path.resolve(root)), path.resolve(root, file)).split(path.sep).join('/'))
    .sort();

  // Include the licences of dependencies whose code made it into the binary.
  const packages = new Set();
  for (const output of Object.values({ ...result.metafile.outputs, ...renderer.metafile.outputs })) {
    for (const [input, { bytesInOutput }] of Object.entries(output.inputs)) {
      const match = /^(.*\bnode_modules\/(?:@[^/]+\/)?[^/]+)\//.exec(input);
      if (match && bytesInOutput) packages.add(match[1]);
    }
  }
  const notices = [];
  const shipped = [];
  for (const pkg of [...packages].sort()) {
    const dir = path.join(root, pkg);
    const { name, version, license } = JSON.parse(await readFile(path.join(dir, 'package.json'), 'utf8'));
    const files = (await readdir(dir)).filter(file => /^(licen[cs]e|copying|notice)([.-]|$)/i.test(file)).sort();
    if (!files.length) throw new Error(`Missing licence for ${name}@${version}`);
    shipped.push({ name, version, license });
    notices.push(`${name}@${version}`);
    for (const file of files) notices.push((await readFile(path.join(dir, file), 'utf8')).trim());
  }
  await writeFile(path.join(out, 'MDX-LICENSES.txt'), notices.join('\n\n') + '\n');
  return { shipped, sources };
}
