<script lang="ts">
  import { app } from "$lib/state.svelte";
  import { tunnelStatus } from "$lib/words";

  let { onsettings }: { onsettings: () => void } = $props();

  const status = $derived(
    app.auth.state === "signed_out"
      ? { word: "Signed out", tone: "idle" as const, detail: undefined }
      : tunnelStatus(app.tunnel, app.retryAt, app.now),
  );
  const online = $derived(app.servers.filter((s) => s.state.state === "active").length);
  // Stopped for good: nothing reconnects by itself.
  const canReconnect = $derived(app.auth.state === "signed_in" && app.tunnel.state === "closed");
  // Read out without the per-second countdown.
  const spoken = $derived(
    app.tunnel.state === "backoff" && status.tone === "busy" ? "Reconnecting" : status.word,
  );
  let reconnecting = $state(false);
  let switching = $state(false);

  async function reconnect() {
    reconnecting = true;
    await app.reconnect();
    reconnecting = false;
  }

  async function setStopped(stopped: boolean) {
    switching = true;
    await app.setTrafficStopped(stopped);
    switching = false;
  }
</script>

<footer class="bar">
  <span class="dot {status.tone}" aria-hidden="true"></span>
  <span class="sr-only" aria-live="polite">{spoken}{status.detail ? `. ${status.detail}` : ""}</span>
  <span class="word" title={status.detail} aria-hidden="true">{status.word}</span>
  {#if status.detail}
    <span class="detail" aria-hidden="true">{status.detail}</span>
  {/if}
  {#if canReconnect}
    <button class="btn small" type="button" disabled={reconnecting} onclick={reconnect}>Reconnect</button>
  {/if}
  {#if app.trafficStopped && app.auth.state === "signed_in"}
    <button class="btn small" type="button" disabled={switching} onclick={() => setStopped(false)}>
      Start traffic
    </button>
  {/if}
  {#if app.tunnel.state === "connected" && app.servers.length > 0}
    <span class="detail">{online} of {app.servers.length} online</span>
  {/if}
  <span class="end">
    {#if app.keepAwake.held}
      <span class="awake" title="mcpwarp keeps this computer from going to sleep while idle">Staying awake</span>
    {/if}
    <button class="dash" type="button" onclick={() => app.openTarget("dashboard")} title={app.dashboardUrl}>
      Dashboard <span aria-hidden="true">↗</span>
    </button>
    {#if !app.trafficStopped && !app.needsSignIn}
      <button
        class="stop"
        type="button"
        disabled={switching}
        onclick={() => setStopped(true)}
        title="Cut every connection to your servers now. You stay signed in, and your servers stay as they are."
      >
        <svg viewBox="0 0 10 10" width="8" height="8" aria-hidden="true"><rect width="10" height="10" rx="1.5" fill="currentColor" /></svg>
        Stop all traffic
      </button>
    {/if}
  </span>
  <button class="gear" type="button" onclick={onsettings} aria-label="Settings" title="Settings">
    <svg viewBox="0 0 20 20" width="15" height="15" aria-hidden="true">
      <path
        fill="currentColor"
        d="M11.3 1.9l.4 2.1c.5.2 1 .5 1.4.8l2-.7 1.3 2.3-1.6 1.4c.1.5.1 1.1 0 1.6l1.6 1.4-1.3 2.3-2-.7c-.4.3-.9.6-1.4.8l-.4 2.1H8.7l-.4-2.1c-.5-.2-1-.5-1.4-.8l-2 .7-1.3-2.3 1.6-1.4a5 5 0 010-1.6L3.6 6.4l1.3-2.3 2 .7c.4-.3.9-.6 1.4-.8l.4-2.1h2.6zM10 7a3 3 0 100 6 3 3 0 000-6z"
      />
    </svg>
  </button>
</footer>

<style>
  .bar {
    height: var(--statusbar-h);
    flex: none;
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 0 6px 0 14px;
    border-top: 1px solid var(--line);
    background: color-mix(in srgb, var(--sunken) 60%, var(--paper));
    font-size: 12px;
    color: var(--ink-2);
  }
  .bar .dot {
    width: 7px;
    height: 7px;
  }
  .bar .dot.ok {
    box-shadow: none;
  }
  .word {
    white-space: nowrap;
  }
  .detail {
    color: var(--muted);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
    min-width: 0;
  }
  .detail::before {
    content: "·";
    margin-right: 8px;
  }
  .end {
    margin-left: auto;
    flex: none;
    display: flex;
    align-items: center;
    gap: 10px;
  }
  .awake {
    color: var(--muted);
    white-space: nowrap;
  }
  .dash {
    border: 0;
    background: none;
    padding: 0 2px;
    color: var(--muted);
    font-size: 12px;
    white-space: nowrap;
  }
  .dash:hover {
    color: var(--ink);
    text-decoration: underline;
  }
  /* Deliberate, not inviting: outlined in the danger colour, never filled. */
  .stop {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    height: 22px;
    padding: 0 9px;
    border: 1px solid color-mix(in srgb, var(--bad) 45%, transparent);
    border-radius: var(--r-sm);
    background: none;
    color: var(--bad);
    font-size: 12px;
    font-weight: 500;
    white-space: nowrap;
  }
  .stop:hover:not(:disabled) {
    background: var(--bad-soft);
    border-color: var(--bad);
  }
  .stop:disabled {
    opacity: 0.45;
  }
  .gear {
    flex: none;
    width: 26px;
    height: 22px;
    display: grid;
    place-items: center;
    border: 0;
    border-radius: var(--r-sm);
    background: none;
    color: var(--muted);
  }
  .gear:hover {
    background: var(--sunken);
    color: var(--ink);
  }
</style>
