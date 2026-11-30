// SPDX-License-Identifier: Apache-2.0
//
// What the renderer child's modules may use, installed before any of them runs: a frozen
// `process.env` from the host, local timers for React's scheduler, a monotonic clock, a console on
// stderr, UTF-8 codecs and the channel to the host. It takes the runtime's core object and the
// environment, keeps private references to the few core functions it needs, and removes everything
// else the runtime installs (`Deno`, which holds the core and its operations, and `__bootstrap`), so
// no module can reach an operation. `WebAssembly`, `SharedArrayBuffer` and resizable ArrayBuffers
// are removed too: V8 allocates their memory outside the ArrayBuffer budget.
((core, env) => {
  const ops = core.ops, g = globalThis;
  const recv = ops.op_renderer_recv, send = ops.op_renderer_send, print = ops.op_renderer_print;
  const now = ops.op_renderer_now, encode = ops.op_renderer_encode, decode = ops.op_renderer_decode;
  const createTimer = core.createTimer, cancelTimer = core.cancelTimer;
  const freeze = Object.freeze, define = Object.defineProperty, keys = Object.keys;
  const parse = JSON.parse, stringify = JSON.stringify;
  const fixed = (name, value) =>
    define(g, name, { value, writable: false, configurable: false, enumerable: false });

  delete g.Deno;
  delete g.__bootstrap;
  delete g.WebAssembly;
  delete g.SharedArrayBuffer;
  const Original = g.ArrayBuffer, prototype = Original.prototype, construct = Reflect.construct;
  const Guarded = function ArrayBuffer(length) {
    if (new.target === undefined) throw new TypeError("Constructor ArrayBuffer requires 'new'");
    if (arguments.length > 1 && arguments[1] !== undefined) {
      throw new RangeError('the renderer has no resizable ArrayBuffers');
    }
    return construct(Original, [length], new.target === Guarded ? Original : new.target);
  };
  Guarded.prototype = prototype;
  Guarded.isView = Original.isView;
  define(prototype, 'constructor', { value: Guarded, writable: true, configurable: true, enumerable: false });
  define(g, 'ArrayBuffer', { value: Guarded, writable: true, configurable: true, enumerable: false });
  delete prototype.resize;

  // process.env: only what the host passed, as data. Other names read as undefined; the
  // operating system's environment is not reachable.
  const environment = Object.create(null);
  for (const name of keys(env)) environment[name] = String(env[name]);
  fixed('process', freeze({ env: freeze(environment) }));

  // stdout is the channel, so every console method writes to stderr.
  const show = (value) => {
    if (typeof value === 'string') return value;
    if (value instanceof Error) return value.stack ?? String(value);
    try {
      return typeof value === 'object' && value !== null ? stringify(value) : String(value);
    } catch {
      return String(value);
    }
  };
  const log = (...args) => print(`${args.map(show).join(' ')}\n`);
  fixed('console', freeze({ log, info: log, warn: log, error: log, debug: log, trace: log }));

  // Local timers. They are the scheduler's, not durable: a durable wait is a host call.
  const timers = new Map();
  let nextTimer = 1;
  const schedule = (callback, delay, args) => {
    if (typeof callback !== 'function') throw new TypeError('a timer takes a function');
    const id = nextTimer++;
    const run = () => {
      if (timers.delete(id)) callback(...args);
    };
    timers.set(id, createTimer(run, delay, undefined, false, true));
    return id;
  };
  const cancel = (id) => {
    const timer = timers.get(id);
    if (timer === undefined) return;
    timers.delete(id);
    cancelTimer(timer);
  };
  fixed('setTimeout', (callback, delay, ...args) => schedule(callback, Math.max(0, Number(delay) || 0), args));
  fixed('clearTimeout', cancel);
  fixed('setImmediate', (callback, ...args) => schedule(callback, 0, args));
  fixed('clearImmediate', cancel);

  // A monotonic clock, in milliseconds since the child started.
  fixed('performance', freeze({ now: () => now() }));

  // UTF-8 only.
  const bytes = (input) => {
    if (input === undefined) return new Uint8Array(0);
    if (input instanceof Original) return new Uint8Array(input);
    if (Original.isView(input)) return new Uint8Array(input.buffer, input.byteOffset, input.byteLength);
    throw new TypeError('expected an ArrayBuffer or a view of one');
  };
  const utf8 = (label) => {
    const name = String(label ?? 'utf-8').trim().toLowerCase();
    if (name !== 'utf-8' && name !== 'utf8' && name !== 'unicode-1-1-utf-8') {
      throw new RangeError(`unsupported encoding ${label}`);
    }
  };
  fixed('TextEncoder', class TextEncoder {
    get encoding() { return 'utf-8'; }
    encode(text = '') { return encode(String(text)); }
  });
  fixed('TextDecoder', class TextDecoder {
    constructor(label, options) {
      utf8(label);
      if (options?.fatal || options?.ignoreBOM) throw new RangeError('unsupported TextDecoder options');
    }
    get encoding() { return 'utf-8'; }
    decode(input, options) {
      if (options?.stream) throw new RangeError('streaming TextDecoder is not supported');
      return decode(bytes(input));
    }
  });

  // The channel to the host: one JSON value per line, stdout to the host and stdin from it.
  // `receive` resolves to the next message, or null when the host has closed the channel.
  fixed('__atomicChannel', freeze({
    send(message) {
      send(stringify(message));
    },
    async receive() {
      const line = await recv();
      return line === null ? null : parse(line);
    },
  }));
})
