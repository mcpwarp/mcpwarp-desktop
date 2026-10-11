import { describe, expect, it } from "vitest";
import type { ServerView, TunnelState } from "./api";
import { clock, formatCode, serverStatus, tunnelStatus } from "./words";

const connected: TunnelState = { state: "connected" };

function server(state: ServerView["state"], enabled = true): ServerView {
  return { name: "echo", target: { type: "http", url: "http://127.0.0.1:3000/mcp" }, enabled, state };
}

describe("serverStatus", () => {
  it("uses the brief's words", () => {
    expect(serverStatus(server({ state: "pending" }), connected).word).toBe("Connecting");
    expect(serverStatus(server({ state: "active", id: "1", url: "u" }), connected).word).toBe("Online");
    expect(serverStatus(server({ state: "disabled_local" }, false), connected).word).toBe("Paused");
    expect(serverStatus(server({ state: "disabled_remote", reason: "" }), connected).word).toBe(
      "Paused from dashboard",
    );
    expect(serverStatus(server({ state: "failed", message: "x" }), connected).word).toBe(
      "Needs attention",
    );
  });

  it("offers fixes for account problems", () => {
    const u = serverStatus(server({ state: "rejected", code: "USERNAME_REQUIRED", message: "" }), connected);
    expect(u.word).toBe("Rejected: choose a username first");
    expect(u.action?.target).toBe("dashboard");
    const q = serverStatus(server({ state: "rejected", code: "QUOTA_EXCEEDED", message: "" }), connected);
    expect(q.action).toEqual({ label: "Upgrade", target: "upgrade" });
    expect(q.detail).toContain("try again");
    const other = serverStatus(server({ state: "rejected", code: "NEW_CODE", message: "Nope" }), connected);
    expect(other.word).toBe("Rejected: Nope");
  });

  it("offers Try again on every rejection, and nowhere else", () => {
    for (const code of ["USERNAME_REQUIRED", "QUOTA_EXCEEDED", "CONFLICT", "INVALID_NAME", "NEW_CODE"]) {
      expect(serverStatus(server({ state: "rejected", code, message: "" }), connected).retry).toBe(true);
    }
    expect(serverStatus(server({ state: "pending" }), connected).retry).toBeUndefined();
    expect(serverStatus(server({ state: "disabled_remote", reason: "" }), connected).retry).toBeUndefined();
  });

  it("says Stopped while traffic is stopped, but keeps local states", () => {
    const stopped: TunnelState = { state: "stopped" };
    for (const st of [
      { state: "active", id: "1", url: "u" },
      { state: "pending" },
      { state: "rejected", code: "QUOTA_EXCEEDED", message: "" },
      { state: "disabled_remote", reason: "" },
    ] as ServerView["state"][]) {
      const s = serverStatus(server(st), stopped);
      expect(s).toEqual({ word: "Stopped", tone: "idle" });
    }
    expect(serverStatus(server({ state: "disabled_local" }, false), stopped).word).toBe("Paused");
    expect(serverStatus(server({ state: "failed", message: "x" }), stopped).word).toBe("Needs attention");
  });

  it("an active server is not online while the tunnel is down", () => {
    const s = server({ state: "active", id: "1", url: "u" });
    expect(serverStatus(s, { state: "dialing" }).word).toBe("Connecting");
  });
});

describe("tunnelStatus", () => {
  it("counts down a reconnect", () => {
    const t: TunnelState = { state: "backoff", retry_in_ms: 12000, hint: null };
    expect(tunnelStatus(t, 12_000, 0).word).toBe("Reconnecting in 12 s");
    expect(tunnelStatus(t, 12_000, 12_000).word).toBe("Reconnecting");
  });

  it("explains the connection limit", () => {
    const t: TunnelState = {
      state: "backoff",
      retry_in_ms: 5000,
      hint: { kind: "connection_limit", message: "" },
    };
    expect(tunnelStatus(t, 5000, 0).word).toBe("Too many devices connected on this account");
  });

  it("covers the rest", () => {
    expect(tunnelStatus(connected, null, 0).word).toBe("Connected");
    expect(tunnelStatus({ state: "signed_out" }, null, 0).word).toBe("Signed out");
    expect(tunnelStatus({ state: "stopped" }, null, 0)).toEqual({ word: "Stopped by you", tone: "stopped" });
    expect(
      tunnelStatus({ state: "closed", fatal: true, hint: { kind: "unsupported_version", message: "" } }, null, 0)
        .tone,
    ).toBe("bad");
  });
});

describe("formatting", () => {
  it("groups device codes", () => {
    expect(formatCode("ABCDEFGH")).toBe("ABCD-EFGH");
    expect(formatCode("WDJB-MJHT")).toBe("WDJB-MJHT");
  });
  it("formats a countdown clock", () => {
    expect(clock(600_000)).toBe("10:00");
    expect(clock(61_000)).toBe("1:01");
    expect(clock(-5)).toBe("0:00");
  });
});
