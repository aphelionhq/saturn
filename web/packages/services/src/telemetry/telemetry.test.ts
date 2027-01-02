import { afterEach, describe, expect, it, vi } from "vitest";
import { scrub, startTelemetry } from "./index";

afterEach(() => vi.unstubAllGlobals());

const config = (body: unknown, ok = true) =>
  vi.stubGlobal("fetch", vi.fn().mockResolvedValue({ ok, json: async () => body }));

describe("startTelemetry", () => {
  it("stays off when no collector URL is configured", async () => {
    config({ faro_url: null, environment: "production", version: "1.0.0" });
    expect(await startTelemetry("web")).toBe(false);
  });

  it("stays off when the config request fails", async () => {
    vi.stubGlobal("fetch", vi.fn().mockRejectedValue(new Error("offline")));
    expect(await startTelemetry("web")).toBe(false);
    config({}, false);
    expect(await startTelemetry("web")).toBe(false);
  });
});

describe("scrub", () => {
  it("drops query strings and fragments from URLs", () => {
    expect(scrub("https://s.test/acme/search?search=secret+issue&token=abc#frag")).toBe("https://s.test/acme/search");
    expect(scrub("at f (https://s.test/assets/a.js?v=1:10:5)")).toBe("at f (https://s.test/assets/a.js)");
    expect(scrub("GET /api/x/?q=a failed")).toBe("GET /api/x/ failed");
  });

  it("redacts emails, reset tokens and API keys", () => {
    expect(scrub("no user bob@example.com")).toBe("no user [email]");
    expect(scrub("/auth/reset-password/MTIz/c1a2-ff00/")).toBe("/auth/reset-password/[redacted]");
    expect(scrub("key plane_api_0123456789abcdef")).toBe("key [redacted]");
  });

  it("walks nested payloads but keeps trace ids and non-strings", () => {
    const item = {
      payload: { value: "x@y.io", n: 2, spans: [{ traceId: "a".repeat(32), url: "/p?a=1" }] },
    };
    expect(scrub(item)).toEqual({
      payload: { value: "[email]", n: 2, spans: [{ traceId: "a".repeat(32), url: "/p" }] },
    });
  });

  it("caps long messages", () => {
    expect((scrub("x".repeat(5000)) as string).length).toBe(1000);
  });
});
