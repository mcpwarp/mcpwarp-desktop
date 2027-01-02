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
  /** Another connection took this name; it stays stopped until "Try again". */
  | "TAKEN_OVER"
  | (string & {});

export type ServerState =
  | { state: "pending" }
  | { state: "active"; id: string; url: string }
  | { state: "rejected"; code: ServiceErrorCode; message: string }
  | { state: "disabled_remote"; reason: string }
  | { state: "disabled_local" }
  | { state: "failed"; message: string };

export type Registry = "npm" | "pypi";

/**
 * How a server that runs here talks MCP: directly over stdio, or as a web
 * server on a port (`port` left out: mcpwarp picks one at every start;
 * `path` left out: found at start).
 */
export type Transport = { mode: "stdio" } | { mode: "http"; port?: number; path?: string };

/** Who decides the MCP version a direct (stdio) server is served as: mcpwarp (v1 if the server supports it), or the setting. */
export type McpVersionSetting = "auto" | "v1" | "v2";

/** Empty `args` / `env_keys`, a missing `command` / `cwd`, a stdio `transport` and an `auto` `mcp_version` are left out. */
export type Target =
  | { type: "http"; url: string }
  | {
      type: "stdio";
      command: string;
      args?: string[];
      env_keys?: string[];
      cwd?: string;
      transport?: Transport;
      mcp_version?: McpVersionSetting;
    }
  | {
      type: "package";
      registry: Registry;
      package: string;
      /** Exact, pinned when it was added. */
      version: string;
      command?: string;
      args?: string[];
      env_keys?: string[];
      cwd?: string;
      transport?: Transport;
      mcp_version?: McpVersionSetting;
    }
  /** Written by a newer mcpwarp; kept, but it doesn't run here. */
  | { type: "unknown" };

/** A package as the form describes it (`server_add` and `package_test`). */
export interface PackageInput {
  registry: Registry;
  package: string;
  /** Left out or a tag: the latest, resolved in Rust. */
  version?: string;
  command?: string;
  args?: string[];
  env?: Record<string, string>;
  cwd?: string;
  /** Left out: stdio. */
  transport?: Transport;
  /** `package_test` only: a port the last test saw it announce. */
  port_hint?: number;
}

/** What `server_add` takes. Env values go to the keychain, never back to the UI. */
export type TargetInput =
  | { type: "http"; url: string }
  | {
      type: "stdio";
      command: string;
      args?: string[];
      env?: Record<string, string>;
      cwd?: string;
      transport?: Transport;
    }
  | ({ type: "package" } & Omit<PackageInput, "port_hint">);

/** What `package_lookup` read from the input (mirrors `src/lib/packages.ts`). */
export interface ParsedInput {
  registry: Registry | null;
  package: string;
  version: string | null;
  command: string | null;
  args: string[];
  env: Record<string, string>;
  name: string | null;
}

export type PackageLookup = (
  | {
      found: true;
      registry: Registry;
      package: string;
      version: string;
      latest: string;
      /** Recent stable versions, newest first. */
      versions: string[];
      description: string | null;
      homepage: string | null;
      /** npm's program names; null for PyPI. */
      bins: string[] | null;
    }
  | { found: false; reason: "not_found" | "no_version" | "offline" | "invalid"; detail: string }
) & { parsed: ParsedInput | null };

export type ProgressPhase = "resolving" | "downloading" | "installing" | "starting" | "hello" | "listing";

export interface PackageProgress {
  test_id: string | null;
  name: string | null;
  phase: ProgressPhase;
  line?: string;
}

export type PackageTestResult =
  | {
      result: "ok";
      package: string;
      version: string;
      server_info: McpServerInfo;
      tool_count: number;
      tool_names: string[];
      /** How it ran, to save with it (a web server's path; its port only if fixed). */
      transport: Transport;
    }
  | { result: "choose_command"; package: string; version: string; options: string[] }
  | { result: "not_found"; detail: string }
  | { result: "install_failed"; detail: string; log_tail: string[] }
  /** The computer wouldn't start a program: the installer (`install`, mcpwarp's own tools) or the package's (`start`). */
  | { result: "start_failed"; phase: "install" | "start"; detail: string }
  | { result: "exited"; exit: Exit; log_tail: string[] }
  | { result: "not_mcp"; detail: string; log_tail: string[] }
  | { result: "timeout"; phase: "install" | "hello" | "listing"; log_tail: string[] }
  /** No hello, still running, and its output reads like a web server's. */
  | { result: "looks_like_http"; port: number | null; log_tail: string[] }
  /** Web server mode: the fixed `port` is another program's; nothing was started. */
  | { result: "port_in_use"; port: number }
  /** Web server mode: nothing listened on `port` in time. */
  | { result: "not_listening"; port: number; log_tail: string[] }
  /** Web server mode: it listens on `port`, but no path `tried` answered like MCP. */
  | { result: "no_endpoint"; port: number; tried: string[]; log_tail: string[] }
  | { result: "cancelled" };

/** One autocomplete entry under the Package field (npm only). */
export interface PackageSuggestion {
  name: string;
  version: string;
  description?: string;
}

export interface Exit {
  code: number | null;
  signal: string | null;
  uptime_ms: number;
}

/** The server's own process, for servers that run on this computer. */
export type ProcessState =
  | { state: "installing"; phase: "downloading" | "installing" }
  | { state: "starting" }
  | { state: "running"; pid: number; since_ms: number }
  /** `message`: why, when it isn't just "it stopped" (a web address that didn't open in time). */
  | { state: "restarting"; in_ms: number; attempt: number; last_exit: Exit; message: string | null }
  | { state: "crashed"; last_exit: Exit | null; message: string; gave_up: boolean; retry_in_ms: number | null }
  | { state: "stopped" };

export interface ServerView {
  name: string;
  target: Target;
  enabled: boolean;
  state: ServerState;
  /** `null` for servers mcpwarp doesn't run itself. */
  process: ProcessState | null;
  /**
   * The MCP version a stdio server's process speaks; `null` until known, and for every other server.
   * `not_v1`: set to v1, it rejected the MCP v1 handshake.
   */
  mcp_version: "v1" | "v2" | "not_v1" | null;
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

/**
 * What a newer release leads to for this copy: `install` replaces it,
 * `move_first` can't where the app is now (macOS), `setup_exe` and
 * `download` open the release page.
 */
export type UpdateHow = "install" | "move_first" | "setup_exe" | "download";

/** A newer mcpwarp release; `url` is its release page. */
export interface AvailableUpdate {
  version: string;
  url: string;
  how: UpdateHow;
}

export type UpdateFailure =
  | "check"
  | "network"
  | "signature"
  | "disk_full"
  | "not_allowed"
  | "withdrawn"
  | "old_app_moved"
  | "other";

/** An update being installed; `received` and `total` in bytes, `path` where the previous app is now. */
export type UpdateInstall =
  | { step: "downloading"; version: string; received: number; total: number | null }
  | { step: "installing" }
  | { step: "failed"; why: UpdateFailure; path?: string };

/** The daily update check, what it found, and the install. Turning it off clears `available`. */
export interface UpdateView {
  enabled: boolean;
  available: AvailableUpdate | null;
  install: UpdateInstall | null;
}

/** Rust's `std::env::consts::OS` for the platforms mcpwarp ships on. */
export type Platform = "macos" | "windows" | "linux";

/** The tray icon and "tray only" (no Dock icon / taskbar button). */
export interface PresenceView {
  /** Always true while `tray_only` is. */
  icon: boolean;
  tray_only: boolean;
  /** macOS and Windows. */
  tray_only_supported: boolean;
  platform: Platform;
}

export interface Features {
  /** Both bundled runtimes (Node.js and uv) are in this copy; false if either is missing. */
  runtimes: boolean;
}

/** `program_check`: what would run, with `~` and %NAME% filled in. */
export type ProgramCheck = {
  program: string;
  args: string[];
  cwd: string | null;
} & (
  | { kind: "path" }
  /** A bare name: which file it is shows only when it starts. */
  | { kind: "looked_up" }
  /** `tool`: the bundled tool it runs, like `npx`. */
  | { kind: "built_in"; tool: string }
);

/** `program_pick`: a program's path, or the name of a macOS app without one clear MCP server inside. */
export type PickedProgram = { path: string } | { app: string };

/** One bundled runtime: `version` and `path` are null when it's missing. */
export interface RuntimeView {
  present: boolean;
  version: string | null;
  path: string | null;
}

export interface RuntimesStatus {
  node: RuntimeView;
  uv: RuntimeView;
  /** A debug build: a missing runtime means `pnpm runtimes` wasn't run. */
  debug_build: boolean;
}

/** `snapshot`: one consistent read to rebuild the UI from. */
export interface AppSnapshot extends EngineSnapshot {
  auth: AuthStatus;
  /** Startup notices not yet shown. */
  notices: string[];
  keep_awake: KeepAwakeView;
  presence: PresenceView;
  features: Features;
  update: UpdateView;
}

/** `app`: mcpwarp itself; `stderr` / `stdout`: the server's own process. */
export type LogSource = "app" | "stderr" | "stdout";

export interface LogLine {
  /** Increases by one per line across all servers. */
  seq: number;
  name: string;
  /** Unix milliseconds. */
  ts: number;
  line: string;
  source: LogSource;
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
  serverAdd: (name: string, target: TargetInput) => invoke<void>("server_add", { name, target }),
  serverRemove: (name: string) => invoke<void>("server_remove", { name }),
  serverSetEnabled: (name: string, enabled: boolean) =>
    invoke<void>("server_set_enabled", { name, enabled }),
  serverRetry: (name: string) => invoke<void>("server_retry", { name }),
  /** Restarts the server's process now ("Try again" after it kept stopping). */
  serverRestart: (name: string) => invoke<void>("server_restart", { name }),
  /**
   * The Settings sheet's Save: upserts env values (`null` deletes one) and,
   * when given, sets direct or web server (port, path) and the MCP version
   * setting. Anything changed restarts the process once if it runs.
   */
  serverSetEnv: (
    name: string,
    env: Record<string, string | null>,
    renames?: Record<string, string>,
    transport?: Transport,
    mcpVersion?: McpVersionSetting,
  ) =>
    invoke<void>("server_set_env", {
      name,
      env,
      renames: renames ?? null,
      transport: transport ?? null,
      mcpVersion: mcpVersion ?? null,
    }),
  features: () => invoke<Features>("features"),
  runtimesStatus: () => invoke<RuntimesStatus>("runtimes_status"),
  serverProbeHttp: (url: string) => invoke<ProbeResult>("server_probe_http", { url }),
  /** `input` is what the user typed, not a normalised URL. */
  serverDiscoverHttp: (input: string) => invoke<Discovery>("server_discover_http", { input }),
  /** Checks a program before it's added; rejects with what to fix. */
  programCheck: (command: string, args: string[], cwd: string) =>
    invoke<ProgramCheck>("program_check", { command, args, cwd }),
  /** The system's file picker; `null` when it was cancelled. */
  programPick: () => invoke<PickedProgram | null>("program_pick"),
  /** `input`: a name or a pasted snippet; what it says beats `registry` (the toggle). */
  packageLookup: (registry: Registry | null, input: string) =>
    invoke<PackageLookup>("package_lookup", { registry, input }),
  /** npm's search, at most 8, MCP packages first; always empty for PyPI or offline. */
  packageSuggest: (registry: Registry, text: string) =>
    invoke<PackageSuggestion[]>("package_suggest", { registry, text }),
  /** Resolves when the test ends; progress comes as `package:progress` with `testId`. */
  packageTest: (testId: string, spec: PackageInput) =>
    invoke<PackageTestResult>("package_test", { testId, spec }),
  packageTestCancel: (testId: string) => invoke<void>("package_test_cancel", { testId }),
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
  /** A field left out keeps its value. Hiding the icon while tray only is on is refused. */
  presenceSet: (edit: { icon?: boolean; trayOnly?: boolean }) =>
    invoke<PresenceView>("presence_set", { icon: edit.icon ?? null, trayOnly: edit.trayOnly ?? null }),
  /** Off stops the checks and clears a shown notice; on checks again shortly. */
  updateCheckSet: (enabled: boolean) => invoke<UpdateView>("update_check_set", { enabled }),
  /** Downloads and installs the update, then restarts mcpwarp; follow it with `update:changed`. */
  updateInstall: () => invoke<UpdateView>("update_install"),
  /** Stops the download, or clears the failure. */
  updateCancel: () => invoke<UpdateView>("update_cancel"),

  /** Same as the tray's Quit: closes the tunnel, stops servers, exits. */
  appQuit: () => invoke<void>("app_quit"),

  copyToClipboard:(text: string) => invoke<void>("copy_to_clipboard", { text }),
  openUrl: (url: string) => invoke<void>("open_url", { url }),
};

// ---- events ----

export interface EventMap {
  "auth:changed": AuthChanged;
  "tunnel:state": TunnelState;
  "servers:changed": EngineSnapshot;
  "server:log": LogLine;
  "keep_awake:changed": KeepAwakeView;
  "update:changed": UpdateView;
  /** The tray's Settings…: open the Settings sheet. */
  "settings:open": null;
  notice: string;
  "package:progress": PackageProgress;
}

export function on<K extends keyof EventMap>(
  name: K,
  handler: (payload: EventMap[K]) => void,
): Promise<UnlistenFn> {
  return listen<EventMap[K]>(name, (e) => handler(e.payload));
}
