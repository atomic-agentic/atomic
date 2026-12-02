// Tests for the step-key grammar in keys.ts. A key is the journal id, then each scope above a call,
// then the call's own name; each segment may carry an id and an attempt.
import { assert, assertEquals, assertNotEquals, assertThrows } from "@std/assert";
import type { Key } from "./host.ts";
import {
  checkAuthorName,
  checkKey,
  decodeKey,
  encodeKey,
  isReservedName,
  keyEquals,
  KeyError,
  scopeOf,
} from "./keys.ts";

Deno.test("encode: plain segments join with slashes", () => {
  assertEquals(encodeKey([{ name: "bead-1" }, { name: "coders" }, { name: "scan" }]), "bead-1/coders/scan");
});

Deno.test("encode: id after #, attempt after @, in that order", () => {
  const key: Key = [{ name: "bead-1" }, { name: "triage", attempt: 2 }, {
    name: "scan",
    id: "pkg-a",
    attempt: 0,
  }];
  assertEquals(encodeKey(key), "bead-1/triage@2/scan#pkg-a@0");
});

Deno.test("encode: attempt 0 is not the same key as no attempt", () => {
  assertNotEquals(
    encodeKey([{ name: "b" }, { name: "x", attempt: 0 }]),
    encodeKey([{ name: "b" }, { name: "x" }]),
  );
});

Deno.test("encode: reserved characters and control characters are percent-escaped in upper case", () => {
  const key: Key = [{ name: "b/1" }, { name: "a#b@c%d", id: "x/y#z" }, { name: "line\nbreak\u007f" }];
  assertEquals(encodeKey(key), "b%2F1/a%23b%40c%25d#x%2Fy%23z/line%0Abreak%7F");
});

Deno.test("encode: other characters, including non-ASCII and spaces, pass through", () => {
  assertEquals(encodeKey([{ name: "b" }, { name: "Grüße ü-→ ok" }]), "b/Grüße ü-→ ok");
});

Deno.test("decode inverts encode", () => {
  const keys: Key[] = [
    [{ name: "bead-1" }],
    [{ name: "bead-1" }, { name: "$turn", id: "3" }],
    [{ name: "r" }, { name: "packages" }, { name: "@acme/legacy-billing", id: "h#1", attempt: 12 }],
    [{ name: "b/1" }, { name: "a#b@c%d", id: "x/y#z" }, { name: "line\nbreak\u007f" }],
    [{ name: "b" }, { name: "Grüße" }, { name: "%41" }],
  ];
  for (const key of keys) {
    assertEquals(decodeKey(encodeKey(key)), key);
    assertEquals(encodeKey(decodeKey(encodeKey(key))), encodeKey(key));
  }
});

Deno.test("decode: absent id and attempt are omitted, not undefined", () => {
  const seg = decodeKey("b/x")[1];
  assertEquals(Object.keys(seg), ["name"]);
  assertEquals(Object.keys(decodeKey("b/x#i@1")[1]).sort(), ["attempt", "id", "name"]);
});

Deno.test("encode is injective over tricky neighbours", () => {
  const keys: Key[] = [
    [{ name: "a" }, { name: "b" }],
    [{ name: "a/b" }],
    [{ name: "a" }, { name: "b", id: "c" }],
    [{ name: "a" }, { name: "b#c" }],
    [{ name: "a" }, { name: "b", attempt: 1 }],
    [{ name: "a" }, { name: "b@1" }],
    [{ name: "a" }, { name: "b", id: "1" }],
    [{ name: "a" }, { name: "b", id: "@1" }],
  ];
  const encoded = new Set(keys.map(encodeKey));
  assertEquals(encoded.size, keys.length);
});

Deno.test("decode refuses strings that encode would never produce", () => {
  const bad = [
    "", // no segment
    "a//b", // empty segment
    "a/", // trailing empty segment
    "/a", // leading empty segment
    "a/#x", // empty name
    "a/b#", // empty id
    "a/b@", // empty attempt
    "a/b@01", // leading zero
    "a/b@-1", // sign
    "a/b@+1",
    "a/b@1.5",
    "a/b@1e3",
    "a/b@1@2", // two attempts
    "a/b#x#y", // two ids
    "a/b@1#x", // attempt before id
    "a/b%2f", // lower-case hex
    "a/b%2", // short escape
    "a/b%zz", // not hex
    "a/b%41", // escapes a character that needs no escape
    "a/b\nc", // raw control character
    "a/b@9007199254740992", // above Number.MAX_SAFE_INTEGER
  ];
  for (const s of bad) assertThrows(() => decodeKey(s), KeyError, undefined, JSON.stringify(s));
});

Deno.test("checkKey accepts well-formed keys", () => {
  checkKey([{ name: "b" }]);
  checkKey([{ name: "b" }, { name: "x", id: "1", attempt: 0 }]);
  checkKey([{ name: "b" }, { name: "x".repeat(256), id: "y".repeat(256) }]);
});

Deno.test("checkKey refuses malformed keys", () => {
  const bad: unknown[] = [
    [],
    [{ name: "" }],
    [{ name: "b" }, { name: "x", id: "" }],
    [{ name: "b" }, { name: "x", attempt: -1 }],
    [{ name: "b" }, { name: "x", attempt: 1.5 }],
    [{ name: "b" }, { name: "x", attempt: Number.MAX_SAFE_INTEGER + 1 }],
    [{ name: "b" }, { name: "x", attempt: NaN }],
    [{ name: "b" }, { name: "x", id: 3 }], // ids are strings; the caller stringifies numbers
    [{ name: "b" }, { name: "x", id: undefined }], // omitted, never undefined
    [{ name: "b" }, { name: "x", other: 1 }], // unknown field
    [{ name: "b" }, { name: "x".repeat(257) }],
    [{ name: "b" }, { name: "x", id: "y".repeat(257) }],
    [{ name: "b" }, null],
    "b/x",
  ];
  for (const k of bad) assertThrows(() => checkKey(k as Key), KeyError, undefined, JSON.stringify(k));
});

Deno.test("encodeKey checks its key first", () => {
  assertThrows(() => encodeKey([]), KeyError);
  assertThrows(() => encodeKey([{ name: "b" }, { name: "x", attempt: -1 }]), KeyError);
});

Deno.test("names that begin with $ are reserved for the renderer", () => {
  assert(isReservedName("$turn"));
  assert(isReservedName("$"));
  assert(!isReservedName("turn"));
  assert(!isReservedName("a$"));
  checkAuthorName("scan");
  assertThrows(() => checkAuthorName("$turn"), KeyError);
  assertThrows(() => checkAuthorName(""), KeyError);
  assertThrows(() => checkAuthorName("x".repeat(257)), KeyError);
});

Deno.test("scopeOf drops the last segment and refuses a bare journal key", () => {
  assertEquals(scopeOf([{ name: "b" }, { name: "s", attempt: 1 }, { name: "x" }]), [
    { name: "b" },
    { name: "s", attempt: 1 },
  ]);
  assertThrows(() => scopeOf([{ name: "b" }]), KeyError);
});

Deno.test("keyEquals compares by value, treating an omitted field as absent", () => {
  assert(keyEquals([{ name: "b" }, { name: "x", id: "1" }], [{ name: "b" }, { id: "1", name: "x" }]));
  assert(!keyEquals([{ name: "b" }, { name: "x", attempt: 0 }], [{ name: "b" }, { name: "x" }]));
  assert(!keyEquals([{ name: "b" }], [{ name: "b" }, { name: "x" }]));
});

Deno.test("reordering sibling keys changes no key", () => {
  const scope: Key = [{ name: "b" }, { name: "packages" }];
  const children = ["c", "a", "b"].map((name): Key => [...scope, { name }]);
  const before = new Map(children.map((k) => [k[k.length - 1].name, encodeKey(k)]));
  const after = new Map([...children].reverse().map((k) => [k[k.length - 1].name, encodeKey(k)]));
  assertEquals(after, before);
});
