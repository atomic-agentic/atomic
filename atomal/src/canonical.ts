import type { Json } from "./host.ts";

/** Serialize JSON data with object keys ordered by UTF-16 code unit. */
export function canonicalJson(value: Json): string {
  const ancestors = new Set<object>();

  function encode(value: unknown): string {
    if (value === null || typeof value === "string" || typeof value === "boolean") {
      return JSON.stringify(value);
    }
    if (typeof value === "number" && Number.isFinite(value)) return JSON.stringify(value);
    if (value === null || typeof value !== "object" || ancestors.has(value)) {
      throw new TypeError("Expected a JSON value");
    }

    const prototype = Object.getPrototypeOf(value);
    const keys = Reflect.ownKeys(value);
    ancestors.add(value);
    try {
      if (Array.isArray(value)) {
        if (prototype !== Array.prototype || keys.length !== value.length + 1) {
          throw new TypeError("Expected a dense JSON array");
        }
        const items = [];
        for (let index = 0; index < value.length; index++) items.push(encode(field(value, String(index))));
        return `[${items.join(",")}]`;
      }
      if (prototype !== Object.prototype && prototype !== null) {
        throw new TypeError("Expected a plain JSON object");
      }
      const fields = keys.map((key) => {
        if (typeof key !== "string") throw new TypeError("Expected a string JSON key");
        return key;
      });
      return `{${
        fields.sort().map((key) => `${JSON.stringify(key)}:${encode(field(value, key))}`).join(",")
      }}`;
    } finally {
      ancestors.delete(value);
    }
  }

  return encode(value);
}

function field(value: object, key: string): unknown {
  const descriptor = Object.getOwnPropertyDescriptor(value, key);
  if (!descriptor?.enumerable || !Object.hasOwn(descriptor, "value")) {
    throw new TypeError("Expected a JSON data property");
  }
  return descriptor.value;
}

export async function inputHash(value: Json): Promise<string> {
  const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(canonicalJson(value)));
  return `sha256:${
    Array.from(new Uint8Array(digest), (byte) => byte.toString(16).padStart(2, "0")).join("")
  }`;
}
