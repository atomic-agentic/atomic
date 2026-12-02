type Node = Deno.lint.Node;
type Opening = Deno.lint.JSXOpeningElement;

const reactHooks = ["useState", "useReducer", "useRef"];
const containers = new Set(["Sequence", "Parallel", "Race"]);
const scopes = new Set(["Scope", "CodexAgent", "Agent", ...containers]);
const retryState = new Set(["attempt", "retry", "round"]);
const hookName = /^use[A-Z]/;

type HookFunction =
  | Deno.lint.FunctionDeclaration
  | Deno.lint.FunctionExpression
  | Deno.lint.ArrowFunctionExpression;

function literal(node: Node | null | undefined): string | number | undefined {
  if (node?.type === "Literal" && (typeof node.value === "string" || typeof node.value === "number")) {
    return node.value;
  }
}

function callName(node: Deno.lint.Expression, namespaces: Set<string>): string | undefined {
  if (node.type === "Identifier") return node.name;
  if (
    node.type === "MemberExpression" && node.object.type === "Identifier" &&
    namespaces.has(node.object.name)
  ) {
    if (!node.computed && node.property.type === "Identifier") return node.property.name;
    const name = literal(node.property);
    if (typeof name === "string") return name;
  }
}

function isComponentOrHook(node: HookFunction, namespaces: Set<string>): boolean {
  const { parent } = node;
  if (node.id) return /^[A-Z]/.test(node.id.name) || hookName.test(node.id.name);
  if (parent?.type === "ExportDefaultDeclaration") return true;
  if (parent?.type === "CallExpression") {
    const wrapper = callName(parent.callee, namespaces);
    return (wrapper === "memo" || wrapper === "forwardRef") &&
      parent.arguments[0]?.range[0] === node.range[0];
  }
  const binding = parent?.type === "VariableDeclarator"
    ? parent.id
    : parent?.type === "Property" && !parent.computed
    ? parent.key
    : undefined;
  return binding?.type === "Identifier" && (/^[A-Z]/.test(binding.name) || hookName.test(binding.name));
}

// Scan statements only. A return in a callback, component or other function does not exit this one.
function hasReturn(statement: Deno.lint.Statement): boolean {
  switch (statement.type) {
    case "ReturnStatement":
      return true;
    case "BlockStatement":
      return statement.body.some(hasReturn);
    case "IfStatement":
      return hasReturn(statement.consequent) ||
        (statement.alternate !== null && hasReturn(statement.alternate));
    case "SwitchStatement":
      return statement.cases.some((branch) => branch.consequent.some(hasReturn));
    case "TryStatement":
      return hasReturn(statement.block) ||
        (statement.handler != null && hasReturn(statement.handler.body)) ||
        (statement.finalizer != null && hasReturn(statement.finalizer));
    case "LabeledStatement":
    case "WithStatement":
    case "ForStatement":
    case "ForInStatement":
    case "ForOfStatement":
    case "WhileStatement":
    case "DoWhileStatement":
      return hasReturn(statement.body);
    default:
      return false;
  }
}

function hookViolation(call: Deno.lint.CallExpression, namespaces: Set<string>): string | undefined {
  let reason: string | undefined;
  let prev: Node | Deno.lint.TSParameterProperty = call;
  let childStart = call.range[0];
  for (let node: Node | Deno.lint.TSParameterProperty = call.parent; node && "parent" in node;) {
    switch (node.type) {
      case "FunctionDeclaration":
      case "FunctionExpression":
      case "ArrowFunctionExpression":
        return isComponentOrHook(node, namespaces) ? reason : "Call hooks inside a component or custom hook.";
      case "IfStatement":
      case "SwitchCase":
        reason ??= "Hook called conditionally.";
        break;
      case "ConditionalExpression":
        if (node.test !== prev) {
          reason ??= "Hook called conditionally.";
        }
        break;
      case "LogicalExpression":
        if (node.left !== prev) {
          reason ??= "Hook called conditionally.";
        }
        break;
      case "ForStatement":
      case "ForInStatement":
      case "ForOfStatement":
      case "WhileStatement":
      case "DoWhileStatement":
        reason ??= "Hook called inside a loop.";
        break;
      case "TryStatement":
        reason ??= "Hook called inside try, catch or finally.";
        break;
      case "BlockStatement":
        if (!reason && node.body.some((s) => s.range[1] <= childStart && hasReturn(s))) {
          reason = "Hook called after an early return.";
        }
        break;
    }
    prev = node;
    childStart = node.range[0];
    node = node.parent;
  }
  return "Call hooks inside a component or custom hook.";
}

function tag(node: Opening): string {
  return node.name.type === "JSXIdentifier" ? node.name.name : "";
}

function attribute(node: Opening, name: string): Deno.lint.JSXAttribute | undefined {
  return node.attributes.find((prop): prop is Deno.lint.JSXAttribute =>
    prop.type === "JSXAttribute" && prop.name.type === "JSXIdentifier" && prop.name.name === name
  );
}

function literalProp(prop: Deno.lint.JSXAttribute | undefined): string | number | undefined {
  const value = prop?.value;
  return literal(value?.type === "JSXExpressionContainer" ? value.expression : value);
}

function scopeIdentity(node: Opening): [string, string | null, number | null] | undefined {
  if (!scopes.has(tag(node))) return;
  const name = literalProp(attribute(node, "name"));
  if (typeof name !== "string") return;
  const idProp = attribute(node, "id");
  const id = literalProp(idProp);
  const attemptProp = attribute(node, "attempt");
  const attempt = literalProp(attemptProp);
  if ((idProp && id === undefined) || (attemptProp && typeof attempt !== "number")) return;
  return [name, id === undefined ? null : String(id), typeof attempt === "number" ? attempt : null];
}

function checkSiblings(
  context: Deno.lint.RuleContext,
  children: Deno.lint.JSXChild[],
  container: string | undefined,
): void {
  const seen = new Set<string>();
  for (const child of children) {
    if (child.type !== "JSXElement") continue;
    const node = child.openingElement;
    if (node.attributes.some((prop) => prop.type === "JSXSpreadAttribute")) continue;
    if (container !== undefined) {
      // A container gives each child its own scope using its element key.
      const key = literalProp(attribute(node, "key"));
      if (key === undefined) continue;
      const text = String(key);
      if (seen.has(text)) {
        context.report({ node, message: `Duplicate child key ${JSON.stringify(text)} in <${container}>.` });
      }
      seen.add(text);
    } else {
      const identity = scopeIdentity(node);
      if (identity === undefined) continue;
      const key = JSON.stringify(identity);
      if (seen.has(key)) {
        context.report({
          node,
          message: `Duplicate sibling scope ${
            JSON.stringify(identity[0])
          }. Give it a distinct name, id or attempt.`,
        });
      }
      seen.add(key);
    }
  }
}

interface RetryFunction {
  tracksRetry: boolean;
  missingAttempts: Opening[];
}

export default {
  name: "atomal",
  rules: {
    "rules-of-hooks": {
      create(context) {
        const namespaces = new Set(["React"]);
        for (const statement of context.sourceCode.ast.body) {
          if (statement.type !== "ImportDeclaration" || statement.importKind === "type") continue;
          for (const specifier of statement.specifiers) {
            if (
              specifier.type === "ImportNamespaceSpecifier" ||
              (specifier.type === "ImportDefaultSpecifier" && statement.source.value === "react")
            ) {
              namespaces.add(specifier.local.name);
            }
          }
        }
        return {
          CallExpression(node) {
            const name = callName(node.callee, namespaces);
            if (name === undefined || !hookName.test(name)) return;
            const message = hookViolation(node, namespaces);
            if (message !== undefined) context.report({ node, message });
          },
        };
      },
    },
    "no-react-state": {
      create(context) {
        const bare = new Map(reactHooks.map((hook) => [hook, hook]));
        const namespaces = new Set(["React"]);
        for (const statement of context.sourceCode.ast.body) {
          if (statement.type !== "ImportDeclaration" || statement.source.value !== "react") continue;
          if (statement.importKind === "type") continue;
          for (const specifier of statement.specifiers) {
            if (specifier.type === "ImportSpecifier") {
              const imported = specifier.imported;
              const hook = imported.type === "Identifier" ? imported.name : imported.value;
              if (specifier.importKind === "value" && reactHooks.includes(hook)) {
                bare.set(specifier.local.name, hook);
              }
              if (specifier.importKind === "value" && hook === "default") {
                namespaces.add(specifier.local.name);
              }
            } else {
              namespaces.add(specifier.local.name);
            }
          }
        }
        return {
          CallExpression(node) {
            const { callee } = node;
            let hook: string | number | undefined;
            if (callee.type === "Identifier") {
              hook = bare.get(callee.name);
            } else if (
              callee.type === "MemberExpression" && callee.object.type === "Identifier" &&
              namespaces.has(callee.object.name)
            ) {
              hook = callee.computed
                ? literal(callee.property)
                : callee.property.type === "Identifier"
                ? callee.property.name
                : undefined;
            }
            if (typeof hook === "string" && reactHooks.includes(hook)) {
              context.report({ node, message: `Use useAgentState for journaled state instead of ${hook}.` });
            }
          },
        };
      },
    },
    "duplicate-scope-name": {
      create(context) {
        return {
          JSXElement(node) {
            const name = tag(node.openingElement);
            checkSiblings(context, node.children, containers.has(name) ? name : undefined);
          },
          JSXFragment(node) {
            checkSiblings(context, node.children, undefined);
          },
        };
      },
    },
    "retry-without-attempt": {
      create(context) {
        const functions: RetryFunction[] = [];
        const enter = () => functions.push({ tracksRetry: false, missingAttempts: [] });
        const leave = () => {
          const state = functions.pop();
          if (!state?.tracksRetry) return;
          for (const node of state.missingAttempts) {
            context.report({
              node,
              message: "Pass attempt to this scope so a retry gets a fresh journal key.",
            });
          }
        };

        return {
          FunctionDeclaration: enter,
          "FunctionDeclaration:exit": leave,
          FunctionExpression: enter,
          "FunctionExpression:exit": leave,
          ArrowFunctionExpression: enter,
          "ArrowFunctionExpression:exit": leave,
          CallExpression(node) {
            const state = functions.at(-1);
            if (!state || node.callee.type !== "Identifier" || node.callee.name !== "useAgentState") return;
            const name = literal(node.arguments[0]);
            if (typeof name === "string" && retryState.has(name)) state.tracksRetry = true;
          },
          JSXOpeningElement(node) {
            const state = functions.at(-1);
            const name = tag(node);
            if (!state || !scopes.has(name) || attribute(node, "attempt")) return;
            if (containers.has(name) && !attribute(node, "name")) return;
            state.missingAttempts.push(node);
          },
        };
      },
    },
  },
} satisfies Deno.lint.Plugin;
