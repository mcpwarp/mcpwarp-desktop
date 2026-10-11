// Typed wrappers over the Tauri commands and events in src-tauri.
// Types mirror the serde shapes of mcpwarp-core / src-tauri exactly
// (snake_case keys, `state` / `kind` / `result` / `type` tags).

import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";

// ---- auth ----

export type AuthMethod = "browser" | "access_token";

export type AuthStatus =
  | { state: "signed_out" }
  | { state: "signed_in"; method: AuthMethod; account: string | null };

export interface DeviceFlowView {
  verification_url: string;
  user_code: string;
  /** Seconds. */
  expires_in: number;
}

export type FlowOutcome =
  | { result: "signed_in" }
  | { result: "expired" }
  | { result: "denied" }
  | { result: "cancelled" }
  | { result: "network"; message: string }
  | { result: "error"; message: string };

export interface AuthChanged {
  status: AuthStatus;
  flow?: FlowOutcome;
}

// ---- tunnel / servers ----

export type TunnelHint =
  | { kind: "connection_limit"; message: string }
  | { kind: "unsupported_version"; message: string }
  | { kind: "error"; message: string };

export type TunnelState =
  | { state: "idle" }
  | { state: "dialing" }
  | { state: "connected" }
  | { state: "backoff"; retry_in_ms: number | null; hint: TunnelHint | null }
  | { state: "closed"; fatal: boolean; hint: TunnelHint | null }
  | { state: "signed_out" }
  /** The user stopped all traffic; nothing dials until they start it. */
  | { state: "stopped" };

export type ServiceErrorCode =
  | "INVALID_NAME"
  | "USERNAME_REQUIRED"
  | "SERVER_DISABLED"
  | "QUOTA_EXCEEDED"
  | "CONFLICT"
  | "INTERNAL"
  | (string & {});

export type ServerState =
  | { state: "pending" }
  | { state: "active"; id: string; url: string }
  | { state: "rejected"; code: ServiceErrorCode; message: string }
  | { state: "disabled_remote"; reason: string }
  | { state: "disabled_local" }
  | { state: "failed"; message: string };

export type Target =
  | { type: "http"; url: string }
  | {
      type: "stdio";
      command: string;
      args?: string[];
      env?: Record<string, string>;
      cwd?: string | null;
    };

export interface ServerView {
  name: string;
  target: Target;
  enabled: boolean;
  state: ServerState;
}

export interface EngineSnapshot {
  tunnel: TunnelState;
  servers: ServerView[];
}

/** The keep-awake setting, and whether the computer is kept awake right now. */
export interface KeepAwakeView {
  enabled: boolean;
  held: boolean;
}

/** `snapshot`: one consistent read to rebuild the UI from. */
export interface AppSnapshot extends EngineSnapshot {
  auth: AuthStatus;
  /** Startup notices not yet shown. */
  notices: string[];
  keep_awake: KeepAwakeView;
}

export interface LogLine {
  /** Increases by one per line across all servers. */
  seq: number;
  name: string;
  /** Unix milliseconds. */
  ts: number;
  line: string;
}

export interface McpServerInfo {
  name: string | null;
  version: string | null;
  protocol_version: string | null;
}

export type ProbeResult =
  | ({ result: "ok" } & McpServerInfo)
  | { result: "not_mcp"; status: number; detail: string }
  | { result: "unreachable"; detail: string }
  | { result: "invalid"; detail: string };

/** `server_discover_http`: where an address typed without a path answers MCP. */
export interface Discovery {
  /** The URL that answered `ok`; otherwise the first one tried (`/mcp`). */
  url: string;
  result: ProbeResult;
  /** Every URL probed, in order. */
  tried: string[];
}

// ---- settings ----

export interface UrlSet {
  auth_url: string;
  connect_url: string;
  web_url: string;
}

export interface SettingsView extends UrlSet {
  defaults: UrlSet;
  env_overrides: (keyof UrlSet)[];
  keep_awake: KeepAwakeView;
}

/** A field left out (or null) keeps its saved value. */
export type UrlEdit = { [K in keyof UrlSet]?: string | null };

// ---- commands ----

/** Command errors arrive as plain user-readable strings. */
export function errorText(e: unknown): string {
  if (typeof e === "string") return e;
  if (e instanceof Error) return e.message;
  return "Something went wrong.";
}

export const api = {
  authStatus: () => invoke<AuthStatus>("auth_status"),
  authBeginDeviceFlow: () => invoke<DeviceFlowView>("auth_begin_device_flow"),
  authCancel: () => invoke<void>("auth_cancel"),
  authUsePat: (token: string) => invoke<AuthStatus>("auth_use_pat", { token }),
  authLogout: () => invoke<void>("auth_logout"),

  snapshot: () => invoke<AppSnapshot>("snapshot"),
  serversList: () => invoke<ServerView[]>("servers_list"),
  serverAdd: (name: string, target: { type: "http"; url: string }) =>
    invoke<void>("server_add", { name, target }),
  serverRemove: (name: string) => invoke<void>("server_remove", { name }),
  serverSetEnabled: (name: string, enabled: boolean) =>
    invoke<void>("server_set_enabled", { name, enabled }),
  serverRetry: (name: string) => invoke<void>("server_retry", { name }),
  serverProbeHttp: (url: string) => invoke<ProbeResult>("server_probe_http", { url }),
  /** `input` is what the user typed, not a normalised URL. */
  serverDiscoverHttp: (input: string) => invoke<Discovery>("server_discover_http", { input }),
  serverLogs: (name: string) => invoke<LogLine[]>("server_logs", { name }),
  serverLogsClear: (name: string) => invoke<void>("server_logs_clear", { name }),

  tunnelStatus: () => invoke<TunnelState>("tunnel_status"),
  tunnelReconnect: () => invoke<void>("tunnel_reconnect"),
  /** The kill switch: closes the tunnel and keeps it closed, or dials again. */
  trafficSetStopped: (stopped: boolean) => invoke<void>("traffic_set_stopped", { stopped }),

  settingsGet: () => invoke<SettingsView>("settings_get"),
  /** `null` resets to defaults. Reconnects with the new addresses. */
  settingsSet: (urls: UrlEdit | null) => invoke<SettingsView>("settings_set", { urls }),
  /** Returns what took effect: it comes back off if this system can't hold it. */
  keepAwakeSet: (enabled: boolean) => invoke<KeepAwakeView>("keep_awake_set", { enabled }),

  copyToClipboard: (text: string) => invoke<void>("copy_to_clipboard", { text }),
  openUrl: (url: string) => invoke<void>("open_url", { url }),
};

// ---- events ----

export interface EventMap {
  "auth:changed": AuthChanged;
  "tunnel:state": TunnelState;
  "servers:changed": EngineSnapshot;
  "server:log": LogLine;
  "keep_awake:changed": KeepAwakeView;
  notice: string;
}

export function on<K extends keyof EventMap>(
  name: K,
  handler: (payload: EventMap[K]) => void,
): Promise<UnlistenFn> {
  return listen<EventMap[K]>(name, (e) => handler(e.payload));
}
