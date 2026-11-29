// Copyright 2018-2026 the Deno authors. MIT license.

import { core, internals, primordials } from "ext:core/mod.js";
import {
  op_net_listen_udp,
  op_net_listen_unixpacket,
  op_runtime_cpu_usage,
  op_runtime_memory_usage,
} from "ext:core/ops";

const timers = core.loadExtScript("ext:deno_web/02_timers.js");
const httpClient = core.loadExtScript("ext:deno_fetch/22_http_client.js");
const console = core.loadExtScript("ext:deno_web/01_console.js");
const net = core.loadExtScript("ext:deno_net/01_net.js");
const tls = core.loadExtScript("ext:deno_net/02_tls.js");
const errors = core.loadExtScript("ext:runtime/01_errors.js");
const version = core.loadExtScript("ext:runtime/01_version.ts");
const permissions = core.loadExtScript("ext:runtime/10_permissions.js");
const io = core.loadExtScript("ext:deno_io/12_io.js");
const fs = core.loadExtScript("ext:deno_fs/30_fs.js");
const os = core.loadExtScript("ext:deno_os/30_os.js");
const fsEvents = core.loadExtScript("ext:runtime/40_fs_events.js");
// Deno.Command / Deno.run / etc.: 40_process.js extends ReadableStream at
// module body, which pulls 06_streams.js (208 KB). Defer.
let _processImpl;
function lazyProcess() {
  return _processImpl ??
    (_processImpl = core.loadExtScript("ext:deno_process/40_process.js"));
}
const signals = core.loadExtScript("ext:deno_os/40_signals.js");
const tty = core.loadExtScript("ext:runtime/40_tty.js");
// atomic trimmed runtime: Deno.kv, Deno.cron, Deno.UnsafeWindowSurface,
// Deno.webgpu, Deno.bundle, Deno.serve, Deno.serveHttp, Deno.upgradeWebSocket,
// Deno.dlopen and the FFI classes are left out with their extensions;
// Deno.telemetry is backed by a stub with telemetry off.
let _telemetry;
const lazyTelemetry = () =>
  _telemetry ??
    (_telemetry = core.loadExtScript("ext:deno_telemetry/telemetry.ts"));
import { unstableIds } from "ext:deno_features/flags.js";

const { ObjectDefineProperty, Float64Array } = primordials;

const loadQuic = core.createLazyLoader("ext:deno_net/03_quic.js");
const loadWebTransport = core.createLazyLoader(
  "ext:deno_web/webtransport.js",
);

// Each entry here is a property on `internals` (i.e. `Deno[Deno.internal]`)
// that's defined at module body time by a `lazy_loaded_js` polyfill (e.g.
// `internals.serveHttpOnListener = ...` at the end of `00_serve.ts`). When
// the lazy script hasn't loaded yet, the property is `undefined` and any
// caller that captured it (Deno's own unit tests, user code reaching into
// `Deno[Deno.internal]`) sees `undefined`. Define a configurable accessor
// here so the first read triggers the lazy load and the polyfill's own
// `internals.X = value;` assignment then replaces this accessor with a
// plain data property via the setter. After the first read it costs the
// same as a direct property access.
function defineLazyInternal(name, specifier) {
  ObjectDefineProperty(internals, name, {
    __proto__: null,
    configurable: true,
    enumerable: true,
    get() {
      core.loadExtScript(specifier);
      // The script body's `internals.X = value;` ran during loadExtScript;
      // our setter below replaced this accessor with a data property, so
      // this read goes to that data property and returns the real value.
      return internals[name];
    },
    set(value) {
      ObjectDefineProperty(internals, name, {
        __proto__: null,
        value,
        writable: true,
        enumerable: true,
        configurable: true,
      });
    },
  });
}

// `ext:deno_fetch/23_request.js`.
defineLazyInternal("getCachedAbortSignal", "ext:deno_fetch/23_request.js");
// `ext:deno_process/40_process.js` (registers process internals at module body).
defineLazyInternal("getExtraPipeRids", "ext:deno_process/40_process.js");
defineLazyInternal("getIpcPipeRid", "ext:deno_process/40_process.js");
defineLazyInternal("kExtraStdio", "ext:deno_process/40_process.js");

// the out buffer for `cpuUsage` and `memoryUsage`
const usageBuffer = new Float64Array(4);

const denoNs = {
  Process: undefined,
  run: undefined,
  isatty: tty.isatty,
  writeFileSync: fs.writeFileSync,
  writeFile: fs.writeFile,
  writeTextFileSync: fs.writeTextFileSync,
  writeTextFile: fs.writeTextFile,
  readTextFile: fs.readTextFile,
  readTextFileSync: fs.readTextFileSync,
  readFile: fs.readFile,
  readFileSync: fs.readFileSync,
  watchFs: fsEvents.watchFs,
  chmodSync: fs.chmodSync,
  chmod: fs.chmod,
  chown: fs.chown,
  chownSync: fs.chownSync,
  copyFileSync: fs.copyFileSync,
  cwd: fs.cwd,
  makeTempDirSync: fs.makeTempDirSync,
  makeTempDir: fs.makeTempDir,
  makeTempFileSync: fs.makeTempFileSync,
  makeTempFile: fs.makeTempFile,
  cpuUsage: () => {
    op_runtime_cpu_usage(usageBuffer);
    const { 0: system, 1: user } = usageBuffer;
    return {
      system,
      user,
    };
  },
  memoryUsage: () => {
    op_runtime_memory_usage(usageBuffer);
    const {
      0: rss,
      1: heapTotal,
      2: heapUsed,
      3: external,
    } = usageBuffer;
    return {
      rss,
      heapTotal,
      heapUsed,
      external,
    };
  },
  mkdirSync: fs.mkdirSync,
  mkdir: fs.mkdir,
  chdir: fs.chdir,
  copyFile: fs.copyFile,
  readDirSync: fs.readDirSync,
  readDir: fs.readDir,
  readLinkSync: fs.readLinkSync,
  readLink: fs.readLink,
  realPathSync: fs.realPathSync,
  realPath: fs.realPath,
  removeSync: fs.removeSync,
  remove: fs.remove,
  renameSync: fs.renameSync,
  rename: fs.rename,
  version: version.version,
  build: core.build,
  statSync: fs.statSync,
  lstatSync: fs.lstatSync,
  stat: fs.stat,
  lstat: fs.lstat,
  truncateSync: fs.truncateSync,
  truncate: fs.truncate,
  errors: errors.errors,
  inspect: console.inspect,
  env: os.env,
  exit: os.exit,
  execPath: os.execPath,
  SeekMode: io.SeekMode,
  FsFile: fs.FsFile,
  open: fs.open,
  openSync: fs.openSync,
  create: fs.create,
  createSync: fs.createSync,
  stdin: io.stdin,
  stdout: io.stdout,
  stderr: io.stderr,
  connect: net.connect,
  listen: net.listen,
  loadavg: os.loadavg,
  connectTls: tls.connectTls,
  listenTls: tls.listenTls,
  startTls: tls.startTls,
  symlink: fs.symlink,
  symlinkSync: fs.symlinkSync,
  link: fs.link,
  linkSync: fs.linkSync,
  permissions: permissions.permissions,
  Permissions: permissions.Permissions,
  PermissionStatus: permissions.PermissionStatus,
  resolveDns: net.resolveDns,
  utime: fs.utime,
  utimeSync: fs.utimeSync,
  kill: undefined,
  addSignalListener: signals.addSignalListener,
  removeSignalListener: signals.removeSignalListener,
  refTimer: timers.refTimer,
  unrefTimer: timers.unrefTimer,
  osRelease: os.osRelease,
  osUptime: os.osUptime,
  hostname: os.hostname,
  systemMemoryInfo: os.systemMemoryInfo,
  networkInterfaces: os.networkInterfaces,
  consoleSize: tty.consoleSize,
  gid: os.gid,
  uid: os.uid,
  Command: undefined,
  ChildProcess: undefined,
  spawn: undefined,
  spawnAndWait: undefined,
  spawnAndWaitSync: undefined,
  umask: fs.umask,
  HttpClient: httpClient.HttpClient,
  createHttpClient: httpClient.createHttpClient,
  get telemetry() {
    return lazyTelemetry().telemetry;
  },
};

core.defineGlobalProperties(denoNs, {
  Process: core.propWritableLazyLoaded(
    (process) => process.Process,
    lazyProcess,
  ),
  run: core.propWritableLazyLoaded((process) => process.run, lazyProcess),
  kill: core.propWritableLazyLoaded((process) => process.kill, lazyProcess),
  Command: core.propWritableLazyLoaded(
    (process) => process.Command,
    lazyProcess,
  ),
  ChildProcess: core.propWritableLazyLoaded(
    (process) => process.ChildProcess,
    lazyProcess,
  ),
  spawn: core.propWritableLazyLoaded((process) => process.spawn, lazyProcess),
  spawnAndWait: core.propWritableLazyLoaded(
    (process) => process.spawnAndWait,
    lazyProcess,
  ),
  spawnAndWaitSync: core.propWritableLazyLoaded(
    (process) => process.spawnAndWaitSync,
    lazyProcess,
  ),
});

const denoNsUnstableById = { __proto__: null };

denoNsUnstableById[unstableIds.net] = {
  listenDatagram: net.createListenDatagram(
    op_net_listen_udp,
    op_net_listen_unixpacket,
  ),
};

core.defineGlobalProperties(denoNsUnstableById[unstableIds.net], {
  connectQuic: core.propWritableLazyLoaded((q) => q.connectQuic, loadQuic),
  QuicEndpoint: core.propWritableLazyLoaded((q) => q.QuicEndpoint, loadQuic),
  QuicBidirectionalStream: core.propWritableLazyLoaded(
    (q) => q.QuicBidirectionalStream,
    loadQuic,
  ),
  QuicConn: core.propWritableLazyLoaded((q) => q.QuicConn, loadQuic),
  QuicListener: core.propWritableLazyLoaded((q) => q.QuicListener, loadQuic),
  QuicReceiveStream: core.propWritableLazyLoaded(
    (q) => q.QuicReceiveStream,
    loadQuic,
  ),
  QuicSendStream: core.propWritableLazyLoaded(
    (q) => q.QuicSendStream,
    loadQuic,
  ),
  QuicIncoming: core.propWritableLazyLoaded((q) => q.QuicIncoming, loadQuic),
  upgradeWebTransport: core.propWritableLazyLoaded(
    (wt) => wt.upgradeWebTransport,
    loadWebTransport,
  ),
});

// denoNsUnstableById[unstableIds.unsafeProto] = { __proto__: null }

// denoNsUnstableById[unstableIds.workerOptions] = { __proto__: null }

export { denoNs, denoNsUnstableById, unstableIds };
