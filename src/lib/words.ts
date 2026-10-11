// Plain words for states. No protocol jargon reaches the screen.

import type { ServerView, TunnelState } from "./api";

/** `stopped`: all traffic stopped by the user (a hollow red dot). */
export type Tone = "ok" | "busy" | "idle" | "bad" | "stopped";

export interface Status {
  word: string;
  tone: Tone;
  /** A second line explaining the state, if useful. */
  detail?: string;
  /** A fix the user can take. */
  action?: { label: string; target: "dashboard" | "upgrade" };
  /** Offer "Try again" (the tunnel rejected it; the cause may be fixed). */
  retry?: boolean;
}

const REJECTION: Record<string, string> = {
  INVALID_NAME: "name not allowed",
  USERNAME_REQUIRED: "choose a username first",
  QUOTA_EXCEEDED: "server limit reached",
  CONFLICT: "name already in use",
  INTERNAL: "tunnel error",
};

export function serverStatus(s: ServerView, tunnel: TunnelState): Status {
  // With traffic stopped, the last word from the tunnel no longer applies;
  // states set on this computer still do.
  if (tunnel.state === "stopped" && s.state.state !== "disabled_local" && s.state.state !== "failed") {
    return { word: "Stopped", tone: "idle" };
  }
  switch (s.state.state) {
    case "active":
      return tunnel.state === "connected"
        ? { word: "Online", tone: "ok" }
        : { word: "Connecting", tone: "busy" };
    case "pending":
      return { word: "Connecting", tone: "busy" };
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
      return { word: "Stopped by you", tone: "stopped" };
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
