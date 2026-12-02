import type { Key } from "./host.ts";

export class KeyError extends Error {
  override name = "KeyError";
}

const MAX_FIELD_LENGTH = 256;
// deno-lint-ignore no-control-regex
const ESCAPED_CHARACTERS = /[\x00-\x1F\x7F%/#@]/g;

function isKeyString(value: unknown): value is string {
  return typeof value === "string" && value.length > 0 && value.length <= MAX_FIELD_LENGTH;
}

export function checkKey(key: Key): void {
  if (!Array.isArray(key) || key.length === 0) {
    throw new KeyError("A key must be a non-empty array of segments");
  }

  for (const segment of key) {
    if (segment === null || typeof segment !== "object") {
      throw new KeyError("A key segment must be a plain object");
    }
    const prototype = Object.getPrototypeOf(segment);
    if (prototype !== Object.prototype && prototype !== null) {
      throw new KeyError("A key segment must be a plain object");
    }
    if (Reflect.ownKeys(segment).some((field) => field !== "name" && field !== "id" && field !== "attempt")) {
      throw new KeyError("A key segment has an unknown field");
    }

    const name = Object.getOwnPropertyDescriptor(segment, "name");
    const id = Object.getOwnPropertyDescriptor(segment, "id");
    const attempt = Object.getOwnPropertyDescriptor(segment, "attempt");
    if (!isKeyString(name?.value)) {
      throw new KeyError("A segment name must be a string of 1 to 256 UTF-16 code units");
    }
    if (id && !isKeyString(id.value)) {
      throw new KeyError("A segment id must be a string of 1 to 256 UTF-16 code units");
    }
    if (attempt && (!Number.isSafeInteger(attempt.value) || attempt.value < 0)) {
      throw new KeyError("A segment attempt must be a non-negative safe integer");
    }
  }
}

function escapeField(value: string): string {
  return value.replace(
    ESCAPED_CHARACTERS,
    (character) => `%${character.charCodeAt(0).toString(16).toUpperCase().padStart(2, "0")}`,
  );
}

export function encodeKey(key: Key): string {
  checkKey(key);
  return key.map((segment) => {
    let encoded = escapeField(segment.name);
    if (Object.hasOwn(segment, "id")) encoded += `#${escapeField(segment.id!)}`;
    if (Object.hasOwn(segment, "attempt")) encoded += `@${segment.attempt}`;
    return encoded;
  }).join("/");
}

function unescapeField(value: string): string {
  return value.replace(/%([0-9A-F]{2})/g, (_escape, hex: string) => String.fromCharCode(parseInt(hex, 16)));
}

export function decodeKey(s: string): Key {
  if (typeof s !== "string") throw new KeyError("An encoded key must be a string");

  const key: Key = s.split("/").map((encoded) => {
    const match = /^([^#@]+)(?:#([^#@]+))?(?:@([0-9]+))?$/.exec(encoded);
    if (!match) throw new KeyError("Invalid encoded key segment");

    const [, name, id, attempt] = match;
    return {
      name: unescapeField(name),
      ...(id === undefined ? {} : { id: unescapeField(id) }),
      ...(attempt === undefined ? {} : { attempt: Number(attempt) }),
    };
  });

  // Re-encoding checks the decoded values and rejects alternate spellings.
  if (encodeKey(key) !== s) throw new KeyError("Encoded key is not canonical");
  return key;
}

export function isReservedName(name: string): boolean {
  return name.startsWith("$");
}

export function checkAuthorName(name: string): void {
  if (!isKeyString(name)) throw new KeyError("An author name must be a string of 1 to 256 UTF-16 code units");
  if (isReservedName(name)) throw new KeyError("Names beginning with $ are reserved");
}

export function scopeOf(key: Key): Key {
  if (key.length < 2) throw new KeyError("A key needs at least two segments to have an enclosing scope");
  return key.slice(0, -1);
}

export function keyEquals(a: Key, b: Key): boolean {
  return a.length === b.length && a.every((segment, index) => {
    const other = b[index];
    return segment.name === other.name && segment.id === other.id && segment.attempt === other.attempt;
  });
}
