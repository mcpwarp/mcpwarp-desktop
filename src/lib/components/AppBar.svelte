<script lang="ts">
  import { tick } from "svelte";
  import { app } from "$lib/state.svelte";
  import { LABELS, appStatus } from "$lib/words";

  let { onsettings }: { onsettings: () => void } = $props();

  const status = $derived(appStatus(app.auth, app.tunnel, app.servers, app.retryAt, app.now));
  // Stopped for good: nothing reconnects by itself.
  const canReconnect = $derived(app.auth.state === "signed_in" && app.tunnel.state === "closed");
  const stopped = $derived(app.trafficStopped && app.auth.state === "signed_in");
  const canStop = $derived(!app.trafficStopped && !app.needsSignIn);
  // Read out without the per-second countdown.
  const spoken = $derived(
    app.tunnel.state === "backoff" && status.tone === "busy" ? "Reconnecting" : status.word,
  );
  let reconnecting = $state(false);
  let switching = $state(false);
  let height = $state(0);
  let stopBtn: HTMLButtonElement | undefined = $state();
  let resumeBtn: HTMLButtonElement | undefined = $state();

  // Sheets and the logs drawer open just below the bar, whatever its height.
  $effect(() => {
    if (height) document.documentElement.style.setProperty("--appbar-h", `${height}px`);
  });
  $effect(() => () => document.documentElement.style.removeProperty("--appbar-h"));

  async function reconnect() {
    reconnecting = true;
    await app.reconnect();
    reconnecting = false;
  }

  // Stop and Resume replace each other; focus follows if it was on the one that went.
  async function setStopped(stop: boolean) {
    switching = true;
    await app.setTrafficStopped(stop);
    switching = false;
    await tick();
    if (!document.activeElement || document.activeElement === document.body) {
      (stop ? resumeBtn : stopBtn)?.focus();
    }
  }
</script>

<header class="bar" bind:offsetHeight={height}>
  <span class="sr-only" aria-live="polite">{spoken}{status.detail ? `. ${status.detail}` : ""}</span>
  <div class="line">
    <p class="status">
      <span class="dot {status.tone}" aria-hidden="true"></span>
      <!-- Stopped: line 2 says so, next to Resume. -->
      {#if !stopped}<span class="word">{status.word}</span>{/if}
      {#if status.account}<span class="part account" title={status.account}>{status.account}</span>{/if}
      {#if status.count}<span class="part">{status.count}</span>{/if}
    </p>
    {#if canReconnect}
      <button class="btn" type="button" disabled={reconnecting} onclick={reconnect}>{LABELS.reconnect}</button>
    {/if}
    {#if status.detail}
      <span class="detail" title={status.detail} aria-hidden="true">{status.detail}</span>
    {/if}
    <span class="end">
      {#if app.keepAwake.held}
        <span class="awake" title="mcpwarp keeps this computer from going to sleep while idle">{LABELS.stayingAwake}</span>
      {/if}
      <button class="btn" type="button" title={app.dashboardUrl} onclick={() => app.openTarget("dashboard")}>
        {LABELS.dashboard} <span aria-hidden="true">↗</span>
      </button>
      <button class="btn" type="button" onclick={onsettings}>
        <svg
          viewBox="0 0 24 24"
          width="16"
          height="16"
          fill="none"
          stroke="currentColor"
          stroke-width="1.75"
          stroke-linecap="round"
          stroke-linejoin="round"
          aria-hidden="true"
        >
          <path
            d="M12.22 2h-.44a2 2 0 0 0-2 2v.18a2 2 0 0 1-1 1.73l-.43.25a2 2 0 0 1-2 0l-.15-.08a2 2 0 0 0-2.73.73l-.22.38a2 2 0 0 0 .73 2.73l.15.1a2 2 0 0 1 1 1.72v.51a2 2 0 0 1-1 1.74l-.15.09a2 2 0 0 0-.73 2.73l.22.38a2 2 0 0 0 2.73.73l.15-.08a2 2 0 0 1 2 0l.43.25a2 2 0 0 1 1 1.73V20a2 2 0 0 0 2 2h.44a2 2 0 0 0 2-2v-.18a2 2 0 0 1 1-1.73l.43-.25a2 2 0 0 1 2 0l.15.08a2 2 0 0 0 2.73-.73l.22-.39a2 2 0 0 0-.73-2.73l-.15-.08a2 2 0 0 1-1-1.74v-.5a2 2 0 0 1 1-1.74l.15-.09a2 2 0 0 0 .73-2.73l-.22-.38a2 2 0 0 0-2.73-.73l-.15.08a2 2 0 0 1-2 0l-.43-.25a2 2 0 0 1-1-1.73V4a2 2 0 0 0-2-2z"
          />
          <circle cx="12" cy="12" r="3" />
        </svg>
        {LABELS.settings}
      </button>
    </span>
  </div>
  {#if stopped}
    <div class="line">
      <p class="status">
        <span class="dot stopped" aria-hidden="true"></span>
        <span class="word">{LABELS.allStopped}</span>
      </p>
      <button class="btn primary" type="button" disabled={switching} bind:this={resumeBtn} onclick={() => setStopped(false)}>
        {LABELS.resume}
      </button>
    </div>
  {:else if canStop}
    <div class="line">
      <!-- Deliberate, not inviting: outlined in the danger colour, never filled. -->
      <button class="btn stop" type="button" disabled={switching} bind:this={stopBtn} onclick={() => setStopped(true)}>
        <svg viewBox="0 0 10 10" width="8" height="8" aria-hidden="true"><rect width="10" height="10" rx="1.5" fill="currentColor" /></svg>
        {LABELS.stopAll}
      </button>
      <p class="hint" title={LABELS.stopAllHint}>{LABELS.stopAllHint}</p>
    </div>
  {/if}
</header>

<style>
  /* Solid and above the content, so it reads as the app's own bar. */
  .bar {
    position: relative;
    z-index: 10;
    flex: none;
    display: flex;
    flex-direction: column;
    gap: 8px;
    padding: 10px 14px;
    border-bottom: 1px solid var(--line);
    background: var(--paper);
    font-size: 13px;
    color: var(--ink-2);
  }
  .line {
    display: flex;
    align-items: center;
    gap: 10px;
    min-width: 0;
  }
  .status {
    display: flex;
    align-items: center;
    gap: 8px;
    min-width: 0;
    white-space: nowrap;
    font-variant-numeric: tabular-nums;
  }
  .status .dot.ok {
    box-shadow: none;
  }
  .word {
    flex: none;
    color: var(--ink);
    font-weight: 500;
  }
  .part {
    color: var(--muted);
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .part::before {
    content: "·";
    margin-right: 8px;
  }
  .dot + .part::before {
    content: none;
  }
  .account {
    max-width: 22ch;
  }
  .detail,
  .hint {
    color: var(--muted);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
    min-width: 0;
  }
  .end {
    margin-left: auto;
    flex: none;
    display: flex;
    align-items: center;
    gap: 8px;
  }
  .awake {
    color: var(--muted);
    font-size: 12px;
    white-space: nowrap;
    margin-right: 4px;
  }
  /* One header button style; Resume keeps its primary colours. */
  .bar .btn {
    flex: none;
    display: inline-flex;
    align-items: center;
    height: 32px;
    padding: 0 12px;
    gap: 6px;
    font-size: 13px;
  }
  .bar .btn:not(.primary) {
    background: var(--surface);
    border-color: var(--line-strong);
  }
  .bar .btn:not(.primary):hover:not(:disabled) {
    background: var(--sunken);
  }
  .bar .btn svg {
    flex: none;
    color: var(--ink-2);
  }
  .bar .btn.stop {
    border-color: color-mix(in srgb, var(--bad) 45%, transparent);
    color: var(--bad);
  }
  .bar .btn.stop svg {
    color: currentColor;
  }
  .bar .btn.stop:hover:not(:disabled) {
    background: var(--bad-soft);
    border-color: var(--bad);
  }
</style>
