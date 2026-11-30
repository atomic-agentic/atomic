// Copyright 2018-2026 the Deno authors. MIT license.
//
// atomic trimmed runtime: a stand-in for deno_telemetry's telemetry.ts with
// the same exports and `internals.__telemetry` slot, tracing and metrics
// permanently off and no ops behind it. Every caller in the kept extensions
// (deno_fetch, deno_node's http, https and http2) reads TRACING_ENABLED or
// METRICS_ENABLED before touching a tracer or meter, so with both false none
// of the functions below that throw is reached.

(function () {
const { internals, primordials } = __bootstrap;
const { Error, ObjectFreeze, SymbolFor } = primordials;

function unavailable() {
  throw new Error("atomic: OpenTelemetry is not available in this runtime");
}

const DID_NOT_ENTER = {};
const SPAN_KEY = SymbolFor("OpenTelemetry Context Key SPAN");

const ROOT_CONTEXT = ObjectFreeze({
  getValue() {
    return undefined;
  },
  setValue() {
    return ROOT_CONTEXT;
  },
  deleteValue() {
    return ROOT_CONTEXT;
  },
});

const ContextManager = {
  active() {
    return ROOT_CONTEXT;
  },
  with(_context, fn, thisArg, ...args) {
    return fn.call(thisArg, ...args);
  },
  bind(_context, target) {
    return target;
  },
  enable() {
    return ContextManager;
  },
  disable() {
    return ContextManager;
  },
};

function builtinTracer() {
  unavailable();
}
function enterSpan(_span) {
  return DID_NOT_ENTER;
}
function exitSpan(_snapshot) {}
function currentSnapshot() {
  return undefined;
}
function restoreSnapshot(_snapshot) {}
function bootstrap(_config) {}

class Span {
  constructor() {
    unavailable();
  }
}
class W3CBaggagePropagator {
  constructor() {
    unavailable();
  }
}
class CompositePropagator {
  constructor() {
    unavailable();
  }
}
function baggageEntryMetadataFromString() {
  unavailable();
}

const otelState = {
  TRACING_ENABLED: false,
  METRICS_ENABLED: false,
  PROPAGATORS: [],
  getOtelSpan: undefined,
};

internals.__telemetry = {
  builtinTracer,
  ContextManager,
  DID_NOT_ENTER,
  enterSpan,
  exitSpan,
  PROPAGATORS: [],
  restoreSnapshot,
  TRACING_ENABLED: false,
};

const telemetry = {
  get tracerProvider() {
    return unavailable();
  },
  contextManager: ContextManager,
  get meterProvider() {
    return unavailable();
  },
};

return {
  otelState,
  enterSpan,
  exitSpan,
  currentSnapshot,
  restoreSnapshot,
  SPAN_KEY,
  Span,
  ContextManager,
  baggageEntryMetadataFromString,
  W3CBaggagePropagator,
  CompositePropagator,
  builtinTracer,
  bootstrap,
  telemetry,
};
})();
