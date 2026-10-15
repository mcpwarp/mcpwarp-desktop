import { describe, expect, it } from "vitest";
import type { ProcessState, ServerView, TunnelState } from "./api";
import { clock, exitWords, formatCode, runsAs, serverStatus, tunnelStatus } from "./words";

const connected: TunnelState = { state: "connected" };

function server(state: ServerView["state"], enabled = true): ServerView {
  return {
    name: "echo",
    target: { type: "http", url: "http://127.0.0.1:3000/mcp" },
    enabled,
    state,
    process: null,
  };
}

function command(process: ProcessState, state: ServerView["state"] = { state: "pending" }, enabled = true): ServerView {
  return { name: "cmd", target: { type: "stdio", command: "npx" }, enabled, state, process };
}

const active: ServerView["state"] = { state: "active", id: "1", url: "u" };
const exit1 = { code: 1, signal: null, uptime_ms: 300 };

describe("process words", () => {
  it("a running process uses the tunnel's words", () => {
    expect(serverStatus(command({ state: "running", pid: 7, since_ms: 0 }, active), connected).word).toBe("Online");
    expect(serverStatus(command({ state: "running", pid: 7, since_ms: 0 }), connected).word).toBe("Connecting");
  });

  it("covers every state that isn't running", () => {
    expect(serverStatus(command({ state: "starting" }, active), connected)).toEqual({ word: "Starting…", tone: "busy" });
    const r = serverStatus(
      command({ state: "restarting", in_ms: 4200, attempt: 2, last_exit: exit1, message: null }, active),
      connected,
    );
    expect(r.word).toBe("Restarting in 5 s");
    expect(r.detail).toBe("It stopped unexpectedly (exit code 1). mcpwarp is starting it again.");
    const k = serverStatus(
      command({ state: "crashed", last_exit: exit1, message: "x", gave_up: true, retry_in_ms: null }),
      connected,
    );
    expect(k.word).toBe("Keeps stopping");
    expect(k.tone).toBe("bad");
    expect(k.action).toEqual({ label: "Open logs", target: "logs" });
    expect(k.restart).toBe(true);
    expect(k.retry).toBeUndefined();
    const c = serverStatus(
      command({ state: "crashed", last_exit: null, message: "Couldn't find the program", gave_up: true, retry_in_ms: null }),
      connected,
    );
    expect(c.word).toBe("Couldn't start");
    expect(c.detail).toBe("Couldn't find the program");
    const i = serverStatus(
      command({ state: "crashed", last_exit: null, message: "", gave_up: false, retry_in_ms: 60_000 }),
      connected,
    );
    expect(i.word).toBe("Couldn't install");
    expect(i.detail).toContain("Trying again in 1 min.");
    const ninety = serverStatus(
      command({ state: "crashed", last_exit: null, message: "Couldn't install x 1.0.0.", gave_up: false, retry_in_ms: 90_000 }),
      connected,
    );
    expect(ninety.detail).toBe("Couldn't install x 1.0.0. Trying again in 90 s.");
    expect(
      serverStatus(command({ state: "restarting", in_ms: 300_000, attempt: 9, last_exit: exit1, message: null }), connected)
        .word,
    ).toBe("Restarting in 5 min");
    // A web address that didn't open: said as such, not as "it stopped".
    const slow = serverStatus(
      command({
        state: "restarting",
        in_ms: 2000,
        attempt: 1,
        last_exit: { code: null, signal: "SIGTERM", uptime_ms: 20_000 },
        message: "Its web address didn't open within 20 s. mcpwarp is trying again.",
      }),
      connected,
    );
    expect(slow.word).toBe("Restarting in 2 s");
    expect(slow.detail).toBe("Its web address didn't open within 20 s. mcpwarp is trying again.");
    const never = serverStatus(
      command({
        state: "crashed",
        last_exit: null,
        message: "Its web address never opened, so mcpwarp stopped trying.",
        gave_up: true,
        retry_in_ms: null,
      }),
      connected,
    );
    expect(never.word).toBe("Couldn't start");
    expect(never.detail).toBe("Its web address never opened, so mcpwarp stopped trying.");
    expect(serverStatus(command({ state: "stopped" }), connected).word).toBe("Stopped");
    expect(serverStatus(command({ state: "installing", phase: "downloading" }), connected).word).toBe("Installing…");
  });

  it("paused is paused, and local failures show while traffic is stopped", () => {
    expect(serverStatus(command({ state: "stopped" }, { state: "disabled_local" }, false), connected).word).toBe(
      "Paused",
    );
    const stopped: TunnelState = { state: "stopped" };
    expect(
      serverStatus(command({ state: "crashed", last_exit: exit1, message: "", gave_up: true, retry_in_ms: null }), stopped)
        .word,
    ).toBe("Keeps stopping");
    // A running child behind stopped traffic reads Stopped, like any server.
    expect(serverStatus(command({ state: "running", pid: 1, since_ms: 0 }, active), stopped).word).toBe("Stopped");
  });

  it("names how it stopped", () => {
    expect(exitWords({ code: 3, signal: null, uptime_ms: 0 })).toBe("(exit code 3)");
    expect(exitWords({ code: null, signal: "SIGKILL", uptime_ms: 0 })).toBe("(the system stopped it)");
    expect(exitWords(null)).toBe("");
  });

  it("says how a web server is reached, and nothing for a direct one", () => {
    expect(runsAs(undefined)).toBeNull();
    expect(runsAs({ mode: "stdio" })).toBeNull();
    expect(runsAs({ mode: "http", port: 3000 })).toBe("Runs as: web server on port 3000");
    expect(runsAs({ mode: "http" })).toBe("Runs as: web server on a port mcpwarp picks");
    expect(runsAs({ mode: "http", path: "/api/mcp" })).toBe("Runs as: web server on a port mcpwarp picks, at /api/mcp");
  });

  it("a target from a newer app", () => {
    const s: ServerView = { name: "pkg", target: { type: "unknown" }, enabled: true, state: { state: "failed", message: "" }, process: null };
    expect(serverStatus(s, connected).word).toBe("Needs a newer version of mcpwarp");
  });
});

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

  it("says a server taken over by another copy of mcpwarp, without blame", () => {
    const s = serverStatus(server({ state: "rejected", code: "TAKEN_OVER", message: "detail" }), connected);
    expect(s.word).toBe("Taken over by another copy of mcpwarp");
    expect(s.tone).toBe("idle");
    expect(s.detail).toContain("Try again");
  });

  it("offers Try again on every rejection, and nowhere else", () => {
    for (const code of ["USERNAME_REQUIRED", "QUOTA_EXCEEDED", "CONFLICT", "INVALID_NAME", "TAKEN_OVER", "NEW_CODE"]) {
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
