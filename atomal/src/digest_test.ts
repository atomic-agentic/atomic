// SPDX-License-Identifier: Apache-2.0
import { assertEquals } from "@std/assert";
import { createHash } from "node:crypto";
import { sha256Text } from "./digest.ts";

Deno.test("captured text digests match the original Node UTF-8 digests", () => {
  const texts = ["", "abc", "run\x00source\x000", "é😀\ud800", "a".repeat(64), "中".repeat(256)];
  for (const text of texts) {
    assertEquals(sha256Text(text), createHash("sha256").update(text).digest("hex"));
  }
});
