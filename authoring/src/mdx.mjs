// SPDX-License-Identifier: Apache-2.0
// The native host supplies source text. Compilation never imports the author's module.
import { compileSync } from '@mdx-js/mdx';
import { GENERATOR } from 'astring';
import sourceMap from 'source-map-js';

export function compileMdx(filename, source, bindings) {
  const imports = new Set();
  // Inspect the emitted program so the graph includes the generated JSX runtime
  // as well as imports and re-exports written by the author.
  function collectImports() {
    return (program) => {
      for (const statement of program.body) {
        if (statement.type === 'ImportDeclaration' || statement.type === 'ExportNamedDeclaration'
            || statement.type === 'ExportAllDeclaration') {
          const specifier = statement.source;
          if (!specifier) continue;
          imports.add(specifier.value);
          if (Object.hasOwn(bindings, specifier.value)) {
            specifier.value = bindings[specifier.value];
            delete specifier.raw;
          }
        }
      }
    };
  }
  let file;
  try {
    file = compileSync({ path: filename, value: source }, {
      format: 'mdx',
      SourceMapGenerator: sourceMap.SourceMapGenerator,
      handlers: {
        // V8 points an Error stack frame at `new`. The default emitter maps only
        // its callee, which can attribute the exception to the preceding line.
        NewExpression(node, state) {
          state.write('', node);
          GENERATOR.NewExpression.call(this, node, state);
        },
      },
      recmaPlugins: [collectImports],
    });
  } catch (error) {
    // VFileMessage stores its source position in its name. The helper protocol
    // transports ordinary Error messages across the process boundary.
    throw new Error(error.reason ? `${filename}:${error.name}: ${error.reason}` : String(error));
  }
  return { code: String(file), map: file.map, imports: [...imports] };
}
