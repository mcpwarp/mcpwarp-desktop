// Plain words for states. No protocol jargon reaches the screen except the
// two names users know: "MCP v1" and "MCP v2".

import type {
  AuthStatus,
  Exit,
  McpVersionSetting,
  Platform,
  ProcessState,
  ServerView,
  Transport,
  TunnelState,
  UpdateFailure,
  UpdateHow,
  UpdateView,
} from "./api";

const PRESENCE_OTHER = {
  launchHint: "mcpwarp starts in the system tray and brings your servers online.",
  launchHintNoIcon: "mcpwarp starts minimized in the taskbar and brings your servers online.",
  icon: "Show in system tray",
  iconHint: "Status and quick actions in the system tray. Without it, closing the window minimizes it.",
  iconLocked: "Stays on while mcpwarp is hidden from the taskbar, so you can still open it.",
  trayOnly: "Hide from taskbar — live in the system tray",
  trayOnlyHint: "No taskbar button. Open mcpwarp from its tray icon.",
} as const;

/**
 * Labels for the app bar and the server row's actions. A server is
 * "Online"; only the app's own link to mcpwarp is "Connected", so nothing
 * in a row says "connect".
 */
export const LABELS = {
  addToAppTitle: "Add this server to an AI app",
  addToAppHelp: "How to add this server to Claude, ChatGPT or another app",
  settings: "Settings",
  signOut: "Sign out",
  signOutTitle: "Sign out of mcpwarp?",
  signOutMessage: "Your servers stop until you sign in again.",
  cancel: "Cancel",
  docs: "Docs",
  dashboard: "Dashboard",
  stopAll: "Stop all traffic",
  allStopped: "All traffic stopped",
  stopAllHint: "Your servers go offline for every app right away. You stay signed in, and nothing is deleted.",
  resume: "Resume traffic",
  reconnect: "Reconnect",
  stayingAwake: "Staying awake",
  checkUpdates: "Check for updates",
  checkUpdatesHint: "Asks GitHub for a newer mcpwarp shortly after launch, then daily (hourly while it gets no answer). Nothing is downloaded until you choose to install.",
  quit: "Quit mcpwarp",
  quitHint: "With the tray icon hidden, quit from here. Your servers go offline.",
  quitHintLinux: "Closing only minimizes mcpwarp. Quit from here; your servers go offline.",
  /** Settings for the tray icon, worded per platform; see `presenceLabels`. */
  presence: {
    macos: {
      launchHint: "mcpwarp starts in the menu bar and brings your servers online.",
      launchHintNoIcon: "mcpwarp starts in the Dock and brings your servers online.",
      icon: "Show in menu bar",
      iconHint: "Status and quick actions in the menu bar.",
      iconLocked: "Stays on while mcpwarp is hidden from the Dock, so you can still open it.",
      trayOnly: "Hide from Dock — live in the menu bar",
      trayOnlyHint: "No Dock icon. Open mcpwarp from its menu-bar icon.",
    },
    other: PRESENCE_OTHER,
    /** Closing always minimizes on Linux: the desktop may have no tray. */
    linux: {
      ...PRESENCE_OTHER,
      launchHint: PRESENCE_OTHER.launchHintNoIcon,
      iconHint: "Status and quick actions in the system tray. Closing the window minimizes it either way.",
    },
  },
} as const;

/** "Menu bar" words on macOS, "system tray" elsewhere; Linux always minimizes. */
export function presenceLabels(platform: Platform) {
  if (platform === "macos") return LABELS.presence.macos;
  return platform === "linux" ? LABELS.presence.linux : LABELS.presence.other;
}

/** The app bar's update button: its label, the shorter ones narrow windows show, and its tooltip. */
export function updateWords(
  version: string,
  how: UpdateHow,
): { label: string; medium: string; short: string; title: string } {
  const leadsTo = {
    install: "Click to install it.",
    move_first: "Click to install it.",
    setup_exe:
      "On the download page, choose the file ending in -setup.exe. After that, updates install with one click.",
    download: "Opens the download page.",
  }[how];
  return {
    label: `Update available: ${version}`,
    medium: "Update available",
    short: "Update",
    title: `mcpwarp ${version} is out. ${leadsTo}`,
  };
}

/** Whether the update button opens the dialog; otherwise it opens the release page. */
export function updateInApp(how: UpdateHow): boolean {
  return how === "install" || how === "move_first";
}

function failureWords(why: UpdateFailure, path: string): string {
  switch (why) {
    case "check":
      return "mcpwarp couldn't get the update from GitHub. Check your internet connection, or try again later.";
    case "network":
      return "The download didn't finish. Check your internet connection and try again.";
    case "signature":
      return "The downloaded file didn't pass the safety check, so it was not used. Try again later.";
    case "disk_full":
      return "There isn't enough free space on this computer.";
    case "not_allowed":
      return "mcpwarp doesn't have permission to replace itself in this folder.";
    case "withdrawn":
      return "This version is no longer offered.";
    case "old_app_moved":
      return `The update failed partway. Your previous version is now at ${path}. Move it back to Applications before you quit.`;
    case "other":
      return "Something went wrong.";
  }
}

/** The update dialog in one state. */
export interface UpdateDialogWords {
  title: string;
  lines: string[];
  /** A link to the release page. Never after a failed safety check: that page could be false too. */
  link?: string;
  /** The button that closes the dialog or stops the download. */
  dismiss?: string;
  /** The button that installs. */
  confirm?: string;
}

/** What the update dialog shows; `current` is the running version. `null`: nothing to show. */
export function updateDialog({ available, install }: UpdateView, current: string): UpdateDialogWords | null {
  if (install?.step === "downloading") {
    const mb = (bytes: number) => Math.round(bytes / 1_000_000);
    const of = install.total === null ? "" : ` of ${mb(install.total)}`;
    const amount = install.received > 0 ? ` ${mb(install.received)}${of} MB.` : "";
    return {
      title: "Updating mcpwarp",
      lines: [
        `Downloading ${install.version}…${amount} Your servers keep running. Closing the window doesn't stop the update.`,
      ],
      dismiss: "Cancel",
    };
  }
  if (install?.step === "installing") {
    return { title: "Updating mcpwarp", lines: ["Installing… mcpwarp will open again by itself."] };
  }
  if (install?.step === "failed") {
    return {
      title: "The update wasn't installed",
      lines: [failureWords(install.why, install.path ?? ""), `mcpwarp ${current} keeps running.`],
      link: install.why === "other" && available ? "Download page" : undefined,
      dismiss: "Close",
    };
  }
  if (available?.how === "install") {
    return {
      title: `Update mcpwarp to ${available.version}?`,
      lines: [
        "mcpwarp downloads the update, closes and opens again. Your servers go offline for a moment, and anything they are doing is interrupted. Some apps may need to reconnect.",
      ],
      link: "What's new",
      dismiss: "Not now",
      confirm: "Install and restart",
    };
  }
  if (available?.how === "move_first") {
    return {
      title: "Move mcpwarp to Applications first",
      lines: [
        "mcpwarp can't be updated where it is now. Quit it, drag it to your Applications folder, open it from there, then update.",
      ],
      dismiss: "Close",
    };
  }
  return null;
}

/** `stopped`: all traffic stopped by the user (a hollow red dot). */
export type Tone = "ok" | "busy" | "idle" | "bad" | "stopped";

export interface Status {
  word: string;
  tone: Tone;
  /** A second line explaining the state, if useful. */
  detail?: string;
  /** A fix the user can take. `logs` opens the row's logs. */
  action?: { label: string; target: "dashboard" | "upgrade" | "logs" };
  /** Offer "Try again" (the tunnel rejected it; the cause may be fixed). */
  retry?: boolean;
  /** Offer "Try again" that starts the server's process again. */
  restart?: boolean;
}

/** "(exit code 1)", "(the system stopped it)". */
export function exitWords(e: Exit | null): string {
  if (!e) return "";
  if (e.code !== null) return `(exit code ${e.code})`;
  if (e.signal) return "(the system stopped it)";
  return "";
}

function waitWords(ms: number): string {
  const secs = Math.max(1, Math.ceil(ms / 1000));
  // Whole minutes only, so 90 s never reads "2 min".
  return secs < 60 || secs % 60 !== 0 ? `${secs} s` : `${secs / 60} min`;
}

/** Words for a process that isn't running; `null` when it is. */
export function processStatus(p: ProcessState): Status | null {
  switch (p.state) {
    case "running":
      return null;
    case "installing":
      return {
        word: "Installing…",
        tone: "busy",
        detail: "Downloading the package. The first time can take a minute.",
      };
    case "starting":
      return { word: "Starting…", tone: "busy" };
    case "restarting": {
      const why = exitWords(p.last_exit);
      return {
        word: `Restarting in ${waitWords(p.in_ms)}`,
        tone: "busy",
        detail: p.message ?? `It stopped unexpectedly${why ? ` ${why}` : ""}. mcpwarp is starting it again.`,
      };
    }
    case "crashed":
      if (p.gave_up && p.last_exit) {
        return {
          word: "Keeps stopping",
          tone: "bad",
          detail: "It stopped 5 times in a few minutes, so mcpwarp stopped trying. The logs may say why.",
          action: { label: "Open logs", target: "logs" },
          restart: true,
        };
      }
      if (p.gave_up) return { word: "Couldn't start", tone: "bad", detail: p.message, restart: true };
      {
        const why = p.message || "Check that this computer is online.";
        return {
          word: "Couldn't install",
          tone: "bad",
          detail: p.retry_in_ms !== null ? `${why} Trying again in ${waitWords(p.retry_in_ms)}.` : why,
          restart: true,
        };
      }
    case "stopped":
      return { word: "Stopped", tone: "idle" };
  }
}

/**
 * How a server that runs here is reached, for its Settings: "Runs as: web
 * server on port 3000". `null` for one that talks to mcpwarp directly (the
 * usual case says nothing).
 */
export function runsAs(t: Transport | undefined): string | null {
  if (!t || t.mode === "stdio") return null;
  const where = t.port !== undefined ? `on port ${t.port}` : "on a port mcpwarp picks";
  return `Runs as: web server ${where}${t.path ? `, at ${t.path}` : ""}`;
}

const MCP_VERSION = {
  v1: { label: "MCP v1", dated: "MCP v1 (2025-11-25 and earlier)" },
  v2: { label: "MCP v2", dated: "MCP v2 (2026-07-28)" },
} as const;

/**
 * The MCP version a server's process speaks: `label` for its row, `dated`
 * where there is room. `null` unless the process runs and the version is known.
 */
export function mcpVersion(s: ServerView): { label: string; dated: string } | null {
  if (s.process?.state !== "running" || (s.mcp_version !== "v1" && s.mcp_version !== "v2")) return null;
  return MCP_VERSION[s.mcp_version];
}

/** The Settings sheet's "MCP version" choice for a direct server, with one hint per option. */
export const MCP_VERSION_SETTING: {
  label: string;
  options: { value: McpVersionSetting; label: string; hint: string }[];
} = {
  label: "MCP version",
  options: [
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
  ],
};

const REJECTION: Record<string, string> = {
  INVALID_NAME: "name not allowed",
  USERNAME_REQUIRED: "choose a username first",
  QUOTA_EXCEEDED: "server limit reached",
  CONFLICT: "name already in use",
  INTERNAL: "tunnel error",
};

export function serverStatus(s: ServerView, tunnel: TunnelState): Status {
  if (s.target.type === "unknown") {
    return {
      word: "Needs a newer version of mcpwarp",
      tone: "bad",
      detail: "A newer mcpwarp added this server. Update mcpwarp to run it here.",
    };
  }
  // A process that isn't running says so first, traffic stopped or not.
  if (s.enabled && s.process && s.state.state !== "failed") {
    const p = processStatus(s.process);
    if (p) return p;
    if (s.mcp_version === "not_v1") {
      return {
        word: "Needs attention",
        tone: "bad",
        detail: "This server doesn't speak MCP v1. Set its MCP version to Automatic in Settings.",
      };
    }
  }
  // With traffic stopped, the last word from the tunnel no longer applies;
  // states set on this computer still do.
  if (tunnel.state === "stopped" && s.state.state !== "disabled_local" && s.state.state !== "failed") {
    return { word: "Stopped", tone: "idle" };
  }
  // Nothing brings the tunnel back by itself from closed or signed out.
  const down = tunnel.state === "closed" || tunnel.state === "signed_out";
  switch (s.state.state) {
    case "active":
      if (tunnel.state === "connected") return { word: "Online", tone: "ok" };
      return down ? { word: "Offline", tone: "idle" } : { word: "Going online", tone: "busy" };
    case "pending":
      return down ? { word: "Offline", tone: "idle" } : { word: "Going online", tone: "busy" };
    case "disabled_local":
      return { word: "Paused", tone: "idle" };
    case "disabled_remote":
      return {
        word: "Paused from dashboard",
        tone: "idle",
        detail: s.state.reason || "Turned off on the mcpwarp dashboard.",
        action: { label: "Open dashboard", target: "dashboard" },
      };
    case "rejected": {
      const { code, message } = s.state;
      const reason = REJECTION[code] ?? (message || "not accepted");
      if (code === "USERNAME_REQUIRED") {
        return {
          word: `Rejected: ${reason}`,
          tone: "bad",
          detail:
            "Your account needs a username before servers can go online. It's a one-time step. Choose one, then try again.",
          action: { label: "Choose a username", target: "dashboard" },
          retry: true,
        };
      }
      if (code === "QUOTA_EXCEEDED") {
        return {
          word: `Rejected: ${reason}`,
          tone: "bad",
          detail:
            "Your plan's server limit is reached. Upgrade, or pause or remove another server, then try again.",
          action: { label: "Upgrade", target: "upgrade" },
          retry: true,
        };
      }
      if (code === "CONFLICT") {
        return {
          word: `Rejected: ${reason}`,
          tone: "bad",
          detail: "Another server on your account already uses this name. Remove this one and add it under a new name.",
          retry: true,
        };
      }
      if (code === "TAKEN_OVER") {
        return {
          word: "Taken over by another copy of mcpwarp",
          tone: "idle",
          detail:
            "Another copy of mcpwarp on your account put a server with this name online, so it runs there now. Try again to bring it back here.",
          retry: true,
        };
      }
      return { word: `Rejected: ${reason}`, tone: "bad", detail: message || undefined, retry: true };
    }
    case "failed":
      return { word: "Needs attention", tone: "bad", detail: s.state.message };
  }
}

export function tunnelStatus(t: TunnelState, retryAt: number | null, now: number): Status {
  switch (t.state) {
    case "idle":
      return { word: "Starting", tone: "busy" };
    case "dialing":
      return { word: "Connecting", tone: "busy" };
    case "connected":
      return { word: "Connected", tone: "ok" };
    case "signed_out":
      return { word: "Signed out", tone: "idle" };
    case "stopped":
      return { word: LABELS.allStopped, tone: "stopped" };
    case "backoff": {
      if (t.hint?.kind === "connection_limit") {
        return {
          word: "Too many devices connected on this account",
          tone: "bad",
          detail: "Quit mcpwarp on another computer, and this one connects by itself.",
        };
      }
      if (retryAt !== null) {
        const secs = Math.max(0, Math.ceil((retryAt - now) / 1000));
        return { word: secs > 0 ? `Reconnecting in ${secs} s` : "Reconnecting", tone: "busy" };
      }
      return { word: "Reconnecting", tone: "busy" };
    }
    case "closed":
      if (t.hint?.kind === "unsupported_version") {
        return {
          word: "This version of mcpwarp is too old",
          tone: "bad",
          detail: "Install the latest version to reconnect.",
        };
      }
      if (t.hint?.kind === "connection_limit") {
        return { word: "Too many devices connected on this account", tone: "bad" };
      }
      return {
        word: "Not connected",
        tone: "bad",
        detail: t.hint?.message,
      };
  }
}

export interface AppStatus extends Status {
  /** Who is signed in, when the account has a name. */
  account?: string;
  /** "1 of 2 online", only while connected and there are servers. */
  count?: string;
}

/** The app bar's status pill: "Connected · anna · 1 of 2 online". */
export function appStatus(
  auth: AuthStatus,
  tunnel: TunnelState,
  servers: ServerView[],
  retryAt: number | null,
  now: number,
): AppStatus {
  if (auth.state === "signed_out") return { word: "Signed out", tone: "idle" };
  const s: AppStatus = { ...tunnelStatus(tunnel, retryAt, now) };
  if (auth.account) s.account = auth.account;
  if (tunnel.state === "connected" && servers.length > 0) {
    const online = servers.filter((v) => v.state.state === "active").length;
    s.count = `${online} of ${servers.length} online`;
  }
  return s;
}

/** `ABCDEFGH` → `ABCD-EFGH`; codes that already have a separator stay. */
export function formatCode(code: string): string {
  if (/[-\s]/.test(code) || code.length < 6) return code;
  const mid = Math.ceil(code.length / 2);
  return `${code.slice(0, mid)}-${code.slice(mid)}`;
}

export function clock(ms: number): string {
  const total = Math.max(0, Math.ceil(ms / 1000));
  const m = Math.floor(total / 60);
  const s = total % 60;
  return `${m}:${s.toString().padStart(2, "0")}`;
}
