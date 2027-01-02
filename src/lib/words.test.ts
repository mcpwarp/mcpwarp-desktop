import { describe, expect, it } from "vitest";
import type {
  AuthStatus,
  ProcessState,
  ServerView,
  TunnelState,
  UpdateFailure,
  UpdateHow,
  UpdateInstall,
  UpdateView,
} from "./api";
import {
  LABELS,
  MCP_VERSION_SETTING,
  appStatus,
  clock,
  exitWords,
  formatCode,
  mcpVersion,
  presenceLabels,
  runsAs,
  serverStatus,
  tunnelStatus,
  updateDialog,
  updateInApp,
  updateWords,
} from "./words";

const connected: TunnelState = { state: "connected" };

function server(state: ServerView["state"], enabled = true): ServerView {
  return {
    name: "echo",
    target: { type: "http", url: "http://127.0.0.1:3000/mcp" },
    enabled,
    state,
    process: null,
    mcp_version: null,
  };
}

function command(process: ProcessState, state: ServerView["state"] = { state: "pending" }, enabled = true): ServerView {
  return { name: "cmd", target: { type: "stdio", command: "npx" }, enabled, state, process, mcp_version: null };
}

const active: ServerView["state"] = { state: "active", id: "1", url: "u" };
const exit1 = { code: 1, signal: null, uptime_ms: 300 };

describe("process words", () => {
  it("a running process uses the tunnel's words", () => {
    expect(serverStatus(command({ state: "running", pid: 7, since_ms: 0 }, active), connected).word).toBe("Online");
    expect(serverStatus(command({ state: "running", pid: 7, since_ms: 0 }), connected).word).toBe("Going online");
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
        last_exit: { code: null, signal: "SIGTERM", uptime_ms: 25_000 },
        message: "Its web address didn't open within 25 s. mcpwarp is trying again.",
      }),
      connected,
    );
    expect(slow.word).toBe("Restarting in 2 s");
    expect(slow.detail).toBe("Its web address didn't open within 25 s. mcpwarp is trying again.");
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
    const s: ServerView = { name: "pkg", target: { type: "unknown" }, enabled: true, state: { state: "failed", message: "" }, process: null, mcp_version: null };
    expect(serverStatus(s, connected).word).toBe("Needs a newer version of mcpwarp");
  });

  it("names the MCP version only while the process runs and it is known", () => {
    const running: ProcessState = { state: "running", pid: 7, since_ms: 0 };
    expect(mcpVersion({ ...command(running), mcp_version: "v1" })).toEqual({
      label: "MCP v1",
      dated: "MCP v1 (2025-11-25 and earlier)",
    });
    expect(mcpVersion({ ...command(running), mcp_version: "v2" })).toEqual({
      label: "MCP v2",
      dated: "MCP v2 (2026-07-28)",
    });
    expect(mcpVersion(command(running))).toBeNull();
    // A fast verdict comes while the process is still starting.
    expect(mcpVersion({ ...command({ state: "starting" }), mcp_version: "v1" })).toBeNull();
    const restarting: ProcessState = { state: "restarting", in_ms: 1000, attempt: 1, last_exit: exit1, message: null };
    expect(mcpVersion({ ...command(restarting), mcp_version: "v2" })).toBeNull();
    expect(mcpVersion({ ...command({ state: "stopped" }), mcp_version: "v1" })).toBeNull();
    expect(mcpVersion({ ...server(active), mcp_version: "v1" })).toBeNull();
    // Set to v1 and it doesn't speak it: no chip; the status says so instead.
    expect(mcpVersion({ ...command(running), mcp_version: "not_v1" })).toBeNull();
  });

  it("a server set to v1 that doesn't speak it needs attention while it runs", () => {
    const running: ProcessState = { state: "running", pid: 7, since_ms: 0 };
    const notV1 = (process: ProcessState, enabled = true): ServerView => ({
      ...command(process, enabled ? active : { state: "disabled_local" }, enabled),
      mcp_version: "not_v1",
    });
    expect(serverStatus(notV1(running), connected)).toEqual({
      word: "Needs attention",
      tone: "bad",
      detail: "This server doesn't speak MCP v1. Set its MCP version to Automatic in Settings.",
    });
    expect(serverStatus(notV1(running), { state: "stopped" }).word).toBe("Needs attention");
    expect(serverStatus(notV1({ state: "starting" }), connected).word).toBe("Starting…");
    expect(serverStatus(notV1({ state: "stopped" }, false), connected).word).toBe("Paused");
  });

  it("words the MCP version setting with one hint per option", () => {
    expect(MCP_VERSION_SETTING.label).toBe("MCP version");
    expect(MCP_VERSION_SETTING.options).toEqual([
      {
        value: "auto",
        label: "Automatic",
        hint: "mcpwarp uses v1 when the server supports it, so most apps can connect.",
      },
      {
        value: "v1",
        label: "v1",
        hint: "For apps that use MCP v1 (2025-11-25 and earlier). Apps that use only MCP v2 can't connect.",
      },
      {
        value: "v2",
        label: "v2",
        hint: "For apps that use MCP v2 (2026-07-28). Apps that use only MCP v1 can't connect.",
      },
    ]);
  });
});

describe("serverStatus", () => {
  it("uses the brief's words", () => {
    expect(serverStatus(server({ state: "pending" }), connected).word).toBe("Going online");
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
    expect(serverStatus(s, { state: "dialing" }).word).toBe("Going online");
  });

  it("is Offline, not on its way, while nothing brings the tunnel back", () => {
    const limit: TunnelState = { state: "closed", fatal: true, hint: { kind: "connection_limit", message: "" } };
    for (const t of [{ state: "closed", fatal: false, hint: null }, limit, { state: "signed_out" }] as TunnelState[]) {
      expect(serverStatus(server({ state: "active", id: "1", url: "u" }), t)).toEqual({ word: "Offline", tone: "idle" });
      expect(serverStatus(server({ state: "pending" }), t)).toEqual({ word: "Offline", tone: "idle" });
    }
    const backoff: TunnelState = { state: "backoff", retry_in_ms: 1000, hint: null };
    expect(serverStatus(server({ state: "pending" }), backoff).word).toBe("Going online");
  });

  it("never uses the tunnel's words", () => {
    const tunnels: TunnelState[] = [
      connected,
      { state: "dialing" },
      { state: "idle" },
      { state: "stopped" },
      { state: "backoff", retry_in_ms: 1000, hint: null },
      { state: "closed", fatal: false, hint: null },
      { state: "closed", fatal: true, hint: { kind: "connection_limit", message: "" } },
      { state: "signed_out" },
    ];
    const states: ServerView["state"][] = [
      { state: "pending" },
      { state: "active", id: "1", url: "u" },
      { state: "disabled_local" },
      { state: "disabled_remote", reason: "" },
      { state: "failed", message: "" },
      { state: "rejected", code: "CONFLICT", message: "" },
    ];
    const rows: ServerView[] = [
      ...states.map((st) => server(st)),
      command({ state: "installing", phase: "downloading" }),
      command({ state: "restarting", in_ms: 2000, attempt: 1, last_exit: exit1, message: null }),
      command({ state: "crashed", last_exit: exit1, message: "", gave_up: true, retry_in_ms: null }),
      command({ state: "crashed", last_exit: null, message: "", gave_up: true, retry_in_ms: null }),
      command({ state: "crashed", last_exit: null, message: "", gave_up: false, retry_in_ms: 60_000 }),
      command({ state: "stopped" }),
    ];
    for (const t of tunnels) {
      for (const row of rows) {
        const s = serverStatus(row, t);
        expect(`${s.word} ${s.detail ?? ""} ${s.action?.label ?? ""}`).not.toMatch(/connect/i);
      }
    }
  });
});

describe("app bar", () => {
  const signedIn: AuthStatus = { state: "signed_in", method: "browser", account: "anna" };
  const two = [server({ state: "active", id: "1", url: "u" }), server({ state: "pending" })];

  it("names the tunnel, the account and the count", () => {
    expect(appStatus(signedIn, connected, two, null, 0)).toEqual({
      word: "Connected",
      tone: "ok",
      account: "anna",
      count: "1 of 2 online",
    });
  });

  it("drops the count unless connected with servers", () => {
    expect(appStatus(signedIn, connected, [], null, 0).count).toBeUndefined();
    const r = appStatus(signedIn, { state: "backoff", retry_in_ms: 3000, hint: null }, two, 3000, 0);
    expect(r.word).toBe("Reconnecting in 3 s");
    expect(r.count).toBeUndefined();
  });

  it("keeps the existing words for every other state", () => {
    expect(appStatus({ state: "signed_out" }, connected, two, null, 0)).toEqual({ word: "Signed out", tone: "idle" });
    expect(appStatus(signedIn, { state: "stopped" }, two, null, 0)).toMatchObject({
      word: "All traffic stopped",
      tone: "stopped",
    });
    expect(appStatus(signedIn, { state: "closed", fatal: false, hint: null }, two, null, 0).word).toBe("Not connected");
    expect(appStatus(signedIn, { state: "idle" }, two, null, 0)).toMatchObject({ word: "Starting", tone: "busy" });
    expect(appStatus(signedIn, { state: "dialing" }, two, null, 0)).toMatchObject({ word: "Connecting", tone: "busy" });
    const limit = appStatus(
      signedIn,
      { state: "closed", fatal: true, hint: { kind: "connection_limit", message: "" } },
      two,
      null,
      0,
    );
    expect(limit).toMatchObject({ word: "Too many devices connected on this account", tone: "bad" });
    expect(limit.count).toBeUndefined();
    const noName = appStatus({ state: "signed_in", method: "access_token", account: null }, connected, two, null, 0);
    expect(noName.account).toBeUndefined();
  });

  it("labels", () => {
    expect(LABELS.addToAppHelp).toBe("How to add this server to Claude, ChatGPT or another app");
    expect(LABELS.addToAppTitle).toBe("Add this server to an AI app");
    expect(LABELS.addToAppTitle).not.toMatch(/connect/i);
    expect(LABELS.addToAppHelp).not.toMatch(/connect/i);
    expect(LABELS.settings).toBe("Settings");
    expect(LABELS.dashboard).toBe("Dashboard");
    expect(LABELS.signOut).toBe("Sign out");
    expect(LABELS.signOutTitle).toBe("Sign out of mcpwarp?");
    expect(LABELS.signOutMessage).toBe("Your servers stop until you sign in again.");
    expect(LABELS.cancel).toBe("Cancel");
    expect(LABELS.stopAll).toBe("Stop all traffic");
    expect(LABELS.allStopped).toBe("All traffic stopped");
    expect(LABELS.resume).toBe("Resume traffic");
    expect(LABELS.stopAllHint).toBe(
      "Your servers go offline for every app right away. You stay signed in, and nothing is deleted.",
    );
  });

  it("words the tray per platform", () => {
    expect(LABELS.quit).toBe("Quit mcpwarp");
    expect(presenceLabels("macos").icon).toBe("Show in menu bar");
    expect(presenceLabels("macos").trayOnly).toBe("Hide from Dock — live in the menu bar");
    for (const p of ["windows", "linux"] as const) {
      expect(presenceLabels(p).icon).toBe("Show in system tray");
      expect(presenceLabels(p).trayOnly).toBe("Hide from taskbar — live in the system tray");
      expect(presenceLabels(p).launchHintNoIcon).toMatch(/minimized in the taskbar/);
      expect(Object.values(presenceLabels(p)).join(" ")).not.toMatch(/menu bar|Dock/);
    }
    expect(presenceLabels("linux").launchHint).toMatch(/minimized in the taskbar/);
    expect(presenceLabels("windows").launchHint).toMatch(/system tray/);
    expect(LABELS.quitHintLinux).not.toMatch(/hidden/);
  });

  it("names the newer version and what the button does", () => {
    const w = updateWords("0.1.6", "install");
    expect(w.label).toBe("Update available: 0.1.6");
    expect(w.medium).toBe("Update available");
    expect(w.short).toBe("Update");
    expect(w.title).toBe("mcpwarp 0.1.6 is out. Click to install it.");
    expect(updateWords("0.1.6", "move_first").title).toBe(w.title);
    expect(updateWords("0.1.6", "setup_exe").title).toBe(
      "mcpwarp 0.1.6 is out. On the download page, choose the file ending in -setup.exe. After that, updates install with one click.",
    );
    expect(updateWords("0.1.6", "download").title).toBe("mcpwarp 0.1.6 is out. Opens the download page.");
    expect((["install", "move_first", "setup_exe", "download"] as const).filter(updateInApp)).toEqual([
      "install",
      "move_first",
    ]);
    expect(LABELS.checkUpdates).toBe("Check for updates");
    expect(LABELS.checkUpdatesHint).toBe(
      "Asks GitHub for a newer mcpwarp shortly after launch, then daily (hourly while it gets no answer). Nothing is downloaded until you choose to install.",
    );
  });
});

describe("updateDialog", () => {
  const view = (install: UpdateInstall | null, how: UpdateHow = "install"): UpdateView => ({
    enabled: true,
    available: { version: "0.1.6", url: "https://example.com", how },
    install,
  });
  const dialog = (install: UpdateInstall | null, how?: UpdateHow) => updateDialog(view(install, how), "0.1.5");

  it("asks before it installs", () => {
    expect(dialog(null)).toEqual({
      title: "Update mcpwarp to 0.1.6?",
      lines: [
        "mcpwarp downloads the update, closes and opens again. Your servers go offline for a moment, and anything they are doing is interrupted. Some apps may need to reconnect.",
      ],
      link: "What's new",
      dismiss: "Not now",
      confirm: "Install and restart",
    });
  });

  it("asks to move the app first, and shows nothing where the button opens a page", () => {
    expect(dialog(null, "move_first")).toEqual({
      title: "Move mcpwarp to Applications first",
      lines: [
        "mcpwarp can't be updated where it is now. Quit it, drag it to your Applications folder, open it from there, then update.",
      ],
      dismiss: "Close",
    });
    expect(dialog(null, "setup_exe")).toBeNull();
    expect(dialog(null, "download")).toBeNull();
    expect(updateDialog({ enabled: true, available: null, install: null }, "0.1.5")).toBeNull();
  });

  it("counts the download in megabytes once it knows them", () => {
    const line = (received: number, total: number | null) =>
      dialog({ step: "downloading", version: "0.1.7", received, total })?.lines[0];
    const rest = "Your servers keep running. Closing the window doesn't stop the update.";
    expect(line(0, null)).toBe(`Downloading 0.1.7… ${rest}`);
    expect(line(12_003_000, 63_900_000)).toBe(`Downloading 0.1.7… 12 of 64 MB. ${rest}`);
    expect(line(12_003_000, null)).toBe(`Downloading 0.1.7… 12 MB. ${rest}`);
    expect(dialog({ step: "downloading", version: "0.1.7", received: 0, total: null })?.dismiss).toBe("Cancel");
  });

  it("can't be stopped while installing", () => {
    expect(dialog({ step: "installing" })).toEqual({
      title: "Updating mcpwarp",
      lines: ["Installing… mcpwarp will open again by itself."],
    });
  });

  it("says why it failed and that the app keeps running", () => {
    const why: Record<UpdateFailure, string> = {
      check: "mcpwarp couldn't get the update from GitHub. Check your internet connection, or try again later.",
      network: "The download didn't finish. Check your internet connection and try again.",
      signature: "The downloaded file didn't pass the safety check, so it was not used. Try again later.",
      disk_full: "There isn't enough free space on this computer.",
      not_allowed: "mcpwarp doesn't have permission to replace itself in this folder.",
      withdrawn: "This version is no longer offered.",
      old_app_moved:
        "The update failed partway. Your previous version is now at /Users/a/mcpwarp (previous version).app. Move it back to Applications before you quit.",
      other: "Something went wrong.",
    };
    for (const [k, text] of Object.entries(why) as [UpdateFailure, string][]) {
      const path = k === "old_app_moved" ? "/Users/a/mcpwarp (previous version).app" : undefined;
      expect(dialog({ step: "failed", why: k, path })).toEqual({
        title: "The update wasn't installed",
        lines: [text, "mcpwarp 0.1.5 keeps running."],
        link: k === "other" ? "Download page" : undefined,
        dismiss: "Close",
      });
    }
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
    expect(tunnelStatus({ state: "stopped" }, null, 0)).toEqual({ word: "All traffic stopped", tone: "stopped" });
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
