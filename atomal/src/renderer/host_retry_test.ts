import { assert, assertEquals, assertStrictEquals } from "@std/assert";
import { type FoldRequest, HostError, type HostErrorCode } from "../host.ts";
import { retryingHost } from "./host_retry.ts";
import { FakeHost } from "./testing/fake_host.ts";

const req = { journal: "retry" };

Deno.test("retryingHost waits between unavailable failures and returns the successful result", async () => {
  const result = { journal: req.journal, epoch: 1, head: 0, entries: [] };
  class TimedHost extends FakeHost {
    readonly times: number[] = [];
    override async fold(request: FoldRequest) {
      this.times.push(performance.now());
      this.record("fold", request);
      return result;
    }
  }
  const host = new TimedHost();
  host.failNext("fold");
  host.failNext("fold");
  const baseMs = 30;
  assertStrictEquals(await retryingHost(host, { baseMs }).fold(req), result);
  assertEquals(host.requests("fold"), [req, req, req]);
  const [first, second, third] = host.times;
  assert(second - first >= baseMs - 1, "first retry waits for the base delay");
  assert(third - second >= 2 * baseMs - 1, "second retry waits for twice the base delay");
});

for (const attempts of [1, 3, undefined]) {
  Deno.test(`retryingHost preserves the last unavailable error after ${attempts ?? 5} total attempts`, async () => {
    const host = new FakeHost();
    const expectedAttempts = attempts ?? 5;
    for (let i = 1; i < expectedAttempts; i++) host.failNext("fold");
    const last = new HostError("unavailable", "final failure");
    host.failNext("fold", last);
    const error = await retryingHost(host, { attempts, baseMs: 0 }).fold(req)
      .then(() => undefined, (error) => error);
    assertStrictEquals(error, last);
    assertEquals(host.requests("fold").length, expectedAttempts);
  });
}

Deno.test("retryingHost passes other failures through on the first attempt", async () => {
  const codes: HostErrorCode[] = ["stale-epoch", "not-found", "invalid", "protocol", "read-failed"];
  const failures = [
    ...codes.map((code) => new HostError(code, "host failure")),
    Object.assign(new Error("plain error"), { code: "unavailable" }),
  ];
  for (const failure of failures) {
    const host = new FakeHost();
    host.failNext("fold", failure);
    const error = await retryingHost(host, { baseMs: 0 }).fold(req).then(() => undefined, (error) => error);
    assertStrictEquals(error, failure);
    assertEquals(host.requests("fold"), [req]);
  }
});
