// Checks that the pinned dependencies load from the cache, at the versions deno.json pins.
import { assertEquals } from "@std/assert";
import React from "react";
import Reconciler from "react-reconciler";
import { ConcurrentRoot } from "react-reconciler/constants";
import { z } from "zod";
import { HOST_PROTOCOL } from "./host.ts";

Deno.test("pinned dependencies load", () => {
  assertEquals(React.version, "19.2.0");
  assertEquals(typeof Reconciler, "function");
  assertEquals(ConcurrentRoot, 1);
  assertEquals(z.object({ a: z.string() }).parse({ a: "x" }), { a: "x" });
  assertEquals(HOST_PROTOCOL, 1);
  const el = <section title="t">x</section>;
  assertEquals(el.props.title, "t");
});
