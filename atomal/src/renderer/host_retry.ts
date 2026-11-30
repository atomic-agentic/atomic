import { type Host, HostError } from "../host.ts";

const wrappedHosts = new WeakMap<Host, Host>();
const defaultWrappers = new WeakMap<Host, Host>();

/** The host identity roots use to share an in-flight delivery. */
export function hostIdentity(host: Host): Host {
  return wrappedHosts.get(host) ?? host;
}

/** Retries temporarily unavailable calls with exponential backoff. */
export function retryingHost(host: Host, opts?: {
  attempts?: number;
  baseMs?: number;
}): Host {
  // Runtime users also key shared sessions by Host identity.
  if (opts === undefined) {
    const existing = defaultWrappers.get(host);
    if (existing !== undefined) return existing;
  }
  const { attempts = 5, baseMs = 25 } = opts ?? {};
  const wrapped = new Proxy(host, {
    get(target, property) {
      const method: unknown = Reflect.get(target, property, target);
      if (typeof method !== "function") return method;
      return async (...args: unknown[]) => {
        let waitMs = baseMs;
        for (let attempt = 1;; attempt++) {
          try {
            return await Reflect.apply(method, target, args);
          } catch (error) {
            if (!(error instanceof HostError && error.code === "unavailable") || attempt >= attempts) {
              throw error;
            }
            await new Promise<void>((resolve) => setTimeout(resolve, waitMs));
            waitMs *= 2;
          }
        }
      };
    },
  });
  wrappedHosts.set(wrapped, hostIdentity(host));
  if (opts === undefined) {
    defaultWrappers.set(host, wrapped);
    defaultWrappers.set(wrapped, wrapped);
  }
  return wrapped;
}
