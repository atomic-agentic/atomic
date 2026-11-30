import { assertEquals, assertNotEquals, assertThrows } from "@std/assert";
import { canonicalJson, inputHash } from "./canonical.ts";
import type { Json } from "./host.ts";

Deno.test("canonical JSON uses UTF-16 key order and JSON number and string encoding", async () => {
  const value = { "2": -0, "\uE000": 1e21, "10": "line\nbreak", "𐀀": [3, { z: 2, a: [1, 0] }] };
  const reordered = { "𐀀": [3, { a: [1, 0], z: 2 }], "10": "line\nbreak", "\uE000": 1e21, "2": -0 };
  assertEquals(canonicalJson(value), '{"10":"line\\nbreak","2":0,"𐀀":[3,{"a":[1,0],"z":2}],"\uE000":1e+21}');
  assertEquals(await inputHash(value), await inputHash(reordered));
  assertNotEquals(await inputHash([1, [2, 3]]), await inputHash([1, [3, 2]]));
  assertEquals(
    await inputHash(null),
    "sha256:74234e98afe7498fb5daf1f36ac2d78acc339464f950703b8c019892f982b90b",
  );
});

Deno.test("canonical JSON refuses non-JSON values and retains shared data", () => {
  const cycle: Json[] = [];
  cycle.push(cycle);
  const getter = {
    get field() {
      throw new Error("Unexpected getter call");
    },
  };
  for (
    const value of [
      NaN,
      Infinity,
      -Infinity,
      undefined,
      1n,
      () => 1,
      Symbol(),
      new Date(0),
      new Map(),
      [, 1],
      [undefined],
      { invalid: () => 1 },
      { [Symbol()]: 1 },
      cycle,
      getter,
    ]
  ) {
    assertThrows(() => canonicalJson(value as Json), TypeError);
  }
  const shared = Object.assign(Object.create(null), { x: 1 });
  assertEquals(canonicalJson([shared, shared]), '[{"x":1},{"x":1}]');
});
