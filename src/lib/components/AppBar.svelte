<script lang="ts">
  import { app } from "$lib/state.svelte";
  import { LABELS, appStatus } from "$lib/words";
  import StatusPopover from "./StatusPopover.svelte";

  let { onsettings }: { onsettings: () => void } = $props();

  const status = $derived(appStatus(app.auth, app.tunnel, app.servers, app.retryAt, app.now));
  // Stopped for good: nothing reconnects by itself.
  const canReconnect = $derived(app.auth.state === "signed_in" && app.tunnel.state === "closed");
  const stopped = $derived(app.trafficStopped && app.auth.state === "signed_in");
  // Read out without the per-second countdown.
  const spoken = $derived(
    app.tunnel.state === "backoff" && status.tone === "busy" ? "Reconnecting" : status.word,
  );
  const pillLabel = $derived([spoken, status.account, status.count].filter(Boolean).join(", "));
  let reconnecting = $state(false);
  let switching = $state(false);
  const uid = $props.id();
  let open = $state(false);
  let byKeyboard = $state(false);
  let anchor: HTMLElement | undefined = $state();
  let pill: HTMLButtonElement | undefined = $state();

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

  // Esc leaves focus in the popover; hand it back to the pill.
  function close() {
    const inside = anchor?.contains(document.activeElement);
    open = false;
    if (inside) pill?.focus();
  }
</script>

<header class="bar">
  <span class="sr-only" aria-live="polite">{spoken}{status.detail ? `. ${status.detail}` : ""}</span>
  <div class="anchor" bind:this={anchor}>
    <button
      class="pill {status.tone}"
      type="button"
      aria-label={pillLabel}
      aria-expanded={open}
      aria-haspopup="dialog"
      aria-controls={open ? `${uid}-status` : undefined}
      bind:this={pill}
      onclick={(e) => {
        // A click from Enter or Space has no pointer detail.
        byKeyboard = e.detail === 0;
        open = !open;
      }}
    >
      <span class="dot {status.tone}" aria-hidden="true"></span>
      <span class="word">{status.word}</span>
      {#if status.account}<span class="part account">{status.account}</span>{/if}
      {#if status.count}<span class="part">{status.count}</span>{/if}
      <svg class="caret" viewBox="0 0 10 6" width="9" height="6" aria-hidden="true">
        <path d="M1 1l4 4 4-4" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" />
      </svg>
    </button>
    {#if open}
      <StatusPopover
        id="{uid}-status"
        {anchor}
        focusFirst={byKeyboard}
        onclose={close}
        stopping={switching}
        onstop={() => {
          open = false;
          pill?.focus();
          setStopped(true);
        }}
      />
    {/if}
  </div>
  {#if stopped}
    <button class="btn primary" type="button" disabled={switching} onclick={() => setStopped(false)}>
      {LABELS.resume}
    </button>
  {/if}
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
    <button class="btn" type="button" onclick={onsettings}>
      <svg viewBox="0 0 20 20" width="16" height="16" aria-hidden="true">
        <path
          fill="currentColor"
          d="M11.3 1.9l.4 2.1c.5.2 1 .5 1.4.8l2-.7 1.3 2.3-1.6 1.4c.1.5.1 1.1 0 1.6l1.6 1.4-1.3 2.3-2-.7c-.4.3-.9.6-1.4.8l-.4 2.1H8.7l-.4-2.1c-.5-.2-1-.5-1.4-.8l-2 .7-1.3-2.3 1.6-1.4a5 5 0 010-1.6L3.6 6.4l1.3-2.3 2 .7c.4-.3.9-.6 1.4-.8l.4-2.1h2.6zM10 7a3 3 0 100 6 3 3 0 000-6z"
        />
      </svg>
      {LABELS.settings}
    </button>
  </span>
</header>

<style>
  /* Solid and above the content, so it reads as the app's own bar. */
  .bar {
    position: relative;
    z-index: 10;
    height: var(--appbar-h);
    flex: none;
    display: flex;
    align-items: center;
    gap: 10px;
    padding: 0 12px 0 14px;
    border-bottom: 1px solid var(--line);
    background: var(--paper);
    font-size: 13px;
    color: var(--ink-2);
  }
  .anchor {
    position: relative;
    min-width: 0;
  }
  .pill {
    display: inline-flex;
    align-items: center;
    gap: 8px;
    max-width: 100%;
    height: 36px;
    padding: 0 12px 0 14px;
    border: 1px solid var(--line-strong);
    border-radius: 999px;
    background: var(--surface);
    color: var(--ink);
    font-weight: 500;
    font-variant-numeric: tabular-nums;
    white-space: nowrap;
    transition: background 120ms, border-color 120ms;
  }
  .pill:hover {
    background: var(--sunken);
  }
  .pill[aria-expanded="true"] {
    border-color: var(--ink-2);
  }
  /* Everything is off: say so without opening anything. */
  .pill.stopped {
    border-color: var(--bad);
    background: var(--bad-soft);
    color: var(--ink);
  }
  .pill.bad {
    border-color: color-mix(in srgb, var(--bad) 45%, transparent);
  }
  .pill .dot.ok {
    box-shadow: none;
  }
  .word {
    flex: none;
  }
  .part {
    color: var(--muted);
    font-weight: 400;
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .part::before {
    content: "·";
    margin-right: 8px;
  }
  .account {
    max-width: 22ch;
  }
  .caret {
    flex: none;
    color: var(--muted);
  }
  .detail {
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
    gap: 12px;
  }
  .awake {
    color: var(--muted);
    font-size: 12px;
    white-space: nowrap;
  }
  /* Bar buttons are a size up from .btn so they read as buttons, not text. */
  .bar .btn {
    height: 36px;
    padding: 0 13px;
    gap: 7px;
    font-size: 14px;
  }
  /* Settings and Reconnect: white on the grey bar. */
  .bar .btn:not(.primary) {
    background: var(--surface);
    border-color: var(--line-strong);
  }
  .bar .btn:not(.primary):hover:not(:disabled) {
    background: var(--sunken);
    border-color: var(--ink-2);
  }
  .bar .btn:not(.primary):focus-visible {
    border-color: var(--ink-2);
  }
  .end .btn svg {
    color: var(--ink-2);
  }
</style>
