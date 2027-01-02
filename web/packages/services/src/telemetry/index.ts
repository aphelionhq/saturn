/**
 * Saturn only (not in Plane): frontend errors, web vitals and traces sent to a Grafana Faro collector.
 * Off unless the server returns a collector URL (`FARO_URL`). No session replay, no console capture.
 */

type TConfig = { faro_url?: string | null; environment?: string; version?: string };

/** Ids that must survive scrubbing so browser and server spans join. */
const KEEP = new Set(["traceId", "spanId", "parentSpanId", "trace_id", "span_id"]);

const scrubText = (s: string) =>
  s
    // query strings and fragments: search terms, tokens, emails
    .replace(/(?<=\S)[?#][^\s"'<>()]+/g, "")
    .replace(/[^\s/"'<>()=:,]+(@|%40)[^\s/"'<>()]+\.[a-z]{2,}/gi, "[email]")
    .replace(/((?:reset|set)-password\/)[^\s"'<>()]+/g, "$1[redacted]")
    .replace(/plane_api_\w+/g, "[redacted]")
    // ponytail: a length cap is the only guard against content quoted inside an error message
    .slice(0, 1000);

export function scrub<T>(value: T): T {
  if (typeof value === "string") return scrubText(value) as T;
  if (Array.isArray(value)) return value.map(scrub) as T;
  if (value && typeof value === "object")
    return Object.fromEntries(Object.entries(value).map(([k, v]) => [k, KEEP.has(k) ? v : scrub(v)])) as T;
  return value;
}

let pushError: ((error: Error) => void) | undefined;

/** For React's `onCaughtError`: errors caught by an error boundary never reach `window.onerror`. */
export function captureCaughtError(error: unknown) {
  console.error(error);
  pushError?.(error instanceof Error ? error : new Error(String(error)));
}

export async function startTelemetry(app: "web" | "admin" | "space", apiBaseUrl = ""): Promise<boolean> {
  try {
    const res = await fetch(`${apiBaseUrl}/api/instances/telemetry/`);
    const config: TConfig = res.ok ? await res.json() : {};
    if (!config.faro_url) return false;

    const [sdk, tracing] = await Promise.all([import("@grafana/faro-web-sdk"), import("@grafana/faro-web-tracing")]);
    const faro = sdk.initializeFaro({
      app: { name: `saturn-${app}`, version: config.version, environment: config.environment },
      // "omit": a same-origin collector must never receive the Saturn session cookie
      transports: [new sdk.FetchTransport({ url: config.faro_url, requestOptions: { credentials: "omit" } })],
      instrumentations: [
        new sdk.ErrorsInstrumentation(),
        new sdk.WebVitalsInstrumentation(),
        new sdk.SessionInstrumentation(),
        new tracing.TracingInstrumentation(),
      ],
      beforeSend: (item) => scrub(item),
    });
    pushError = (error) => faro.api.pushError(error);
    return true;
  } catch {
    return false; // telemetry must never break the app
  }
}
