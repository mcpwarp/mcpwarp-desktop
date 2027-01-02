// The one app store. Fed by Rust events; `init()` and `resync()` rebuild it
// from one `snapshot` call at any time.

import {
  api,
  errorText,
  on,
  type AuthChanged,
  type AuthStatus,
  type DeviceFlowView,
  type Features,
  type KeepAwakeView,
  type LogLine,
  type PresenceView,
  type ServerView,
  type SettingsView,
  type TunnelState,
  type UpdateView,
} from "./api";
import type { ConnectClient } from "./docs";
import { LayerStack } from "./layers";
import { appendLog, mergeLogs } from "./logs";

const LOG_CAP = 500;

export type SignInPhase =
  | { phase: "idle" }
  | { phase: "starting" }
  | { phase: "waiting"; flow: DeviceFlowView; expiresAt: number }
  | { phase: "failed"; kind: "expired" | "denied" | "network" | "error"; message: string };

class AppStore {
  loaded = $state(false);
  auth = $state<AuthStatus>({ state: "signed_out" });
  tunnel = $state<TunnelState>({ state: "idle" });
  servers = $state<ServerView[]>([]);
  settings = $state<SettingsView | null>(null);
  /** When a backoff ends, in ms since epoch. */
  retryAt = $state<number | null>(null);
  /** Ticks once a second, for countdowns. */
  now = $state(Date.now());
  signIn = $state<SignInPhase>({ phase: "idle" });
  logs = $state<Record<string, LogLine[]>>({});
  /** A transient message for failed actions. */
  notice = $state<string | null>(null);
  /** Messages that stay until dismissed (e.g. the config couldn't be read). */
  banners = $state<string[]>([]);
  keepAwake = $state<KeepAwakeView>({ enabled: false, held: false });
  presence = $state<PresenceView>({
    icon: true,
    tray_only: false,
    tray_only_supported: false,
    platform: "macos",
  });
  features = $state<Features>({ runtimes: false });
  update = $state<UpdateView>({ enabled: true, available: null, install: null });
  /** The client last picked in the Connect popover; this session only. */
  connectClient = $state<ConnectClient>("claude");

  needsSignIn = $derived(this.auth.state !== "signed_in" || this.tunnel.state === "signed_out");
  /** All traffic stopped with the kill switch. */
  trafficStopped = $derived(this.tunnel.state === "stopped");
  /** Signed in, but the tunnel stopped accepting the credentials. */
  signInRejected = $derived(this.auth.state === "signed_in" && this.tunnel.state === "signed_out");

  #noticeTimer: ReturnType<typeof setTimeout> | undefined;
  #started = false;
  #layers = new LayerStack();

  async init(): Promise<void> {
    if (this.#started) return;
    this.#started = true;
    await Promise.all([
      on("auth:changed", (e) => this.#onAuth(e)),
      on("tunnel:state", (t) => this.#setTunnel(t)),
      on("servers:changed", (s) => {
        this.servers = s.servers;
        this.#setTunnel(s.tunnel);
      }),
      on("server:log", (l) => this.#pushLog(l)),
      on("keep_awake:changed", (k) => (this.keepAwake = k)),
      on("update:changed", (u) => (this.update = u)),
      on("notice", (n) => this.#addBanner(n)),
    ]);
    setInterval(() => (this.now = Date.now()), 1000);
    const [, settings] = await Promise.all([this.resync(), api.settingsGet().catch(() => null)]);
    this.settings = settings;
    this.loaded = true;
  }

  async resync(): Promise<void> {
    const snap = await api.snapshot();
    this.auth = snap.auth;
    this.servers = snap.servers;
    this.#setTunnel(snap.tunnel);
    this.keepAwake = snap.keep_awake;
    this.presence = snap.presence;
    this.features = snap.features;
    this.update = snap.update;
    for (const n of snap.notices) this.#addBanner(n);
  }

  #addBanner(message: string) {
    if (!this.banners.includes(message)) this.banners.push(message);
  }

  dismissBanner(message: string) {
    this.banners = this.banners.filter((b) => b !== message);
  }

  // ---- Esc ----

  /** Registers something Esc should close; call the result when it closes. */
  layer(close: () => void): () => void {
    return this.#layers.push(close);
  }

  /** Closes the most recently opened layer. Returns whether there was one. */
  escape(): boolean {
    return this.#layers.closeTop();
  }

  #setTunnel(t: TunnelState) {
    const prev = this.tunnel;
    this.tunnel = t;
    if (t.state === "backoff") {
      const fresh = prev.state !== "backoff" || prev.retry_in_ms !== t.retry_in_ms;
      if (fresh) this.retryAt = t.retry_in_ms !== null ? Date.now() + t.retry_in_ms : null;
    } else {
      this.retryAt = null;
    }
  }

  #onAuth(e: AuthChanged) {
    this.auth = e.status;
    const flow = e.flow;
    if (!flow) {
      if (e.status.state === "signed_in" && this.signIn.phase === "waiting") {
        this.signIn = { phase: "idle" };
      }
      return;
    }
    switch (flow.result) {
      case "signed_in":
      case "cancelled":
        this.signIn = { phase: "idle" };
        break;
      case "expired":
        this.signIn = {
          phase: "failed",
          kind: "expired",
          message: "The code expired before it was approved. Start again for a new one.",
        };
        break;
      case "denied":
        this.signIn = {
          phase: "failed",
          kind: "denied",
          message: "Sign-in was declined in the browser. If that wasn't you, nothing has changed.",
        };
        break;
      case "network":
        this.signIn = { phase: "failed", kind: "network", message: flow.message };
        break;
      case "error":
        this.signIn = { phase: "failed", kind: "error", message: flow.message };
        break;
    }
  }

  #pushLog(l: LogLine) {
    const cur = this.logs[l.name];
    if (!cur) return; // Only buffered while someone has loaded it.
    appendLog(cur, l, LOG_CAP);
  }

  say(message: string) {
    this.notice = message;
    clearTimeout(this.#noticeTimer);
    this.#noticeTimer = setTimeout(() => (this.notice = null), 6000);
  }

  /** Runs an action; a failure becomes a notice. Returns whether it worked. */
  async attempt(fn: () => Promise<unknown>): Promise<boolean> {
    try {
      await fn();
      return true;
    } catch (e) {
      this.say(errorText(e));
      return false;
    }
  }

  // ---- sign-in ----

  async beginSignIn() {
    this.signIn = { phase: "starting" };
    try {
      const flow = await api.authBeginDeviceFlow();
      this.signIn = { phase: "waiting", flow, expiresAt: Date.now() + flow.expires_in * 1000 };
      api.openUrl(flow.verification_url).catch(() => {});
    } catch (e) {
      this.signIn = { phase: "failed", kind: "network", message: errorText(e) };
    }
  }

  async cancelSignIn() {
    this.signIn = { phase: "idle" };
    await api.authCancel().catch(() => {});
  }

  async usePat(token: string): Promise<string | null> {
    try {
      this.auth = await api.authUsePat(token);
      return null;
    } catch (e) {
      return errorText(e);
    }
  }

  async signOut() {
    if (await this.attempt(() => api.authLogout())) {
      this.auth = { state: "signed_out" };
      this.signIn = { phase: "idle" };
    }
  }

  // ---- servers ----

  serverNames = $derived(this.servers.map((s) => s.name));

  /** Retries a rejected server, e.g. after a fix on the dashboard. */
  async retry(name: string) {
    await this.attempt(() => api.serverRetry(name));
  }

  /** Restarts a server's process and clears "Keeps stopping". */
  async restart(name: string) {
    await this.attempt(() => api.serverRestart(name));
  }

  async reconnect() {
    await this.attempt(() => api.tunnelReconnect());
  }

  /** The kill switch. The new state arrives as `tunnel:state`. */
  async setTrafficStopped(stopped: boolean) {
    await this.attempt(() => api.trafficSetStopped(stopped));
  }

  async setKeepAwake(enabled: boolean) {
    await this.attempt(async () => {
      this.keepAwake = await api.keepAwakeSet(enabled);
    });
  }

  async setPresence(edit: { icon?: boolean; trayOnly?: boolean }) {
    await this.attempt(async () => {
      this.presence = await api.presenceSet(edit);
    });
  }

  async setUpdateCheck(enabled: boolean) {
    await this.attempt(async () => {
      this.update = await api.updateCheckSet(enabled);
    });
  }

  /** The new state arrives as `update:changed`, for `cancelUpdate` too. */
  async installUpdate() {
    await this.attempt(() => api.updateInstall());
  }

  async cancelUpdate() {
    await this.attempt(() => api.updateCancel());
  }

  async loadLogs(name: string) {
    // Buffer events first, so lines sent while fetching aren't lost.
    this.logs[name] = [];
    const fetched = await api.serverLogs(name).catch(() => []);
    const arrived = this.logs[name];
    if (arrived) this.logs[name] = mergeLogs(fetched, arrived, LOG_CAP);
  }

  async clearLogs(name: string) {
    await api.serverLogsClear(name).catch(() => {});
    this.logs[name] = [];
  }

  dropLogs(name: string) {
    delete this.logs[name];
  }

  // ---- links ----

  /** The fallback mirrors the core default; it only applies until `settings_get` resolves. */
  dashboardUrl = $derived(this.settings?.web_url ?? "https://web.mcpwarp.io");

  open(url: string) {
    this.attempt(() => api.openUrl(url));
  }

  openTarget(target: "dashboard" | "upgrade") {
    const base = this.dashboardUrl.replace(/\/+$/, "");
    this.open(target === "upgrade" ? `${base}/settings` : base);
  }
}

export const app = new AppStore();
