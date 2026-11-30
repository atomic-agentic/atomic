import { assertEquals, assertRejects } from "@std/assert";
import { type HostCall, HostError } from "../host.ts";
import { connectHost, connectHostObjects } from "./host_client.ts";

function fixture(mode: "stdio" | "native", expectedCalls: number) {
  const calls: HostCall[] = [];
  const sent = Promise.withResolvers<void>();
  function send(call: HostCall): void {
    calls.push(call);
    if (calls.length === expectedCalls) sent.resolve();
  }

  let reads = 0;
  if (mode === "native") {
    let input!: ReadableStreamDefaultController<unknown>;
    const stream = new ReadableStream({ start: (controller) => input = controller });
    const reader = stream.getReader();
    const host = connectHostObjects({
      send,
      async receive() {
        reads++;
        const next = await reader.read();
        return next.done ? null : next.value;
      },
    });
    return {
      host,
      calls,
      sent: sent.promise,
      reply: (message: unknown) => input.enqueue(message),
      eof: () => input.close(),
      reads: () => reads,
    };
  }

  let input!: ReadableStreamDefaultController<Uint8Array>;
  const stream = new ReadableStream({ start: (controller) => input = controller });
  const host = connectHost(
    stream,
    new WritableStream({
      write(bytes) {
        send(JSON.parse(new TextDecoder().decode(bytes)));
      },
    }),
  );
  return {
    host,
    calls,
    sent: sent.promise,
    reply: (message: unknown) => input.enqueue(new TextEncoder().encode(JSON.stringify(message) + "\n")),
    eof: () => input.close(),
    reads: () => reads,
  };
}

for (const mode of ["stdio", "native"] as const) {
  Deno.test(`${mode} replies resolve the matching call in either order`, async () => {
    const { host, calls, sent, reply, eof, reads } = fixture(mode, 2);
    const first = host.fold({ journal: "first" });
    const second = host.fold({ journal: "second" });
    await sent;
    assertEquals(calls, [
      { id: 1, method: "fold", params: { journal: "first" } },
      { id: 2, method: "fold", params: { journal: "second" } },
    ]);
    const firstResult = { journal: "first", epoch: 1, head: 0, entries: [] };
    const secondResult = { journal: "second", epoch: 1, head: 0, entries: [] };
    reply({ id: 2, result: secondResult });
    reply({ id: 1, result: firstResult });
    assertEquals(await Promise.all([first, second]), [firstResult, secondResult]);
    if (mode === "native") assertEquals(reads(), 2, "the native client stops reading when the calls finish");
    eof();
  });

  Deno.test(`${mode} rejects both pending calls on a malformed reply`, async () => {
    const { host, sent, reply, eof } = fixture(mode, 2);
    const reject = (journal: string) =>
      assertRejects(() => host.fold({ journal }), HostError, "Invalid host reply");
    const first = reject("first");
    const second = reject("second");
    await sent;
    reply({ id: 1, result: null, error: { code: "invalid", message: "mutually exclusive" } });
    eof();
    const errors = await Promise.all([first, second]);
    await host.closed;
    assertEquals(errors.map((error) => error.code), ["protocol", "protocol"]);
  });

  Deno.test(`${mode} rejects an unmatched reply id`, async () => {
    const { host, sent, reply } = fixture(mode, 1);
    const pending = assertRejects(
      () => host.fold({ journal: "first" }),
      HostError,
      "Unexpected host reply id: 2",
    );
    await sent;
    reply({ id: 2, result: null });
    await host.closed;
    assertEquals((await pending).code, "protocol");
  });

  Deno.test(`${mode} classifies an oversized UTF-8 call without closing the channel`, async () => {
    const { host, calls, sent, reply, eof } = fixture(mode, 1);
    const reject = await Promise.race([
      assertRejects(
        () => host.fold({ journal: "🧪".repeat(2_100_000) }),
        HostError,
        "Renderer channel frame exceeds 8 MiB",
      ),
      sent.then(() => {
        throw new Error("An oversized call crossed the transport");
      }),
    ]);
    assertEquals(reject.code, "invalid");
    assertEquals(calls, []);
    const pending = host.fold({ journal: "healthy" });
    await sent;
    const result = { journal: "healthy", epoch: 1, head: 0, entries: [] };
    reply({ id: calls[0].id, result });
    assertEquals(await pending, result);
    eof();
  });

  Deno.test(`${mode} rejects pending and future calls when the host closes`, async () => {
    const { host, calls, sent, eof } = fixture(mode, 2);
    const reject = (journal: string) =>
      assertRejects(() => host.fold({ journal }), HostError, "Host channel closed");
    const first = reject("first");
    const second = reject("second");
    await sent;
    eof();
    await host.closed;
    assertEquals((await first).code, "unavailable");
    assertEquals((await second).code, "unavailable");
    assertEquals((await reject("after-close")).code, "unavailable");
    assertEquals(calls.length, 2);
  });
}
