<script lang="ts">
  import { tick } from "svelte";
  import { app } from "$lib/state.svelte";
  import { LABELS, appStatus } from "$lib/words";

  let { onsettings }: { onsettings: () => void } = $props();

  const status = $derived(appStatus(app.auth, app.tunnel, app.servers, app.retryAt, app.now));
  // Stopped for good: nothing reconnects by itself.
  const canReconnect = $derived(app.auth.state === "signed_in" && app.tunnel.state === "closed");
  // Read out without the per-second countdown.
  const spoken = $derived(
    app.tunnel.state === "backoff" && status.tone === "busy" ? "Reconnecting" : status.word,
  );
  const uid = $props.id();
  let reconnecting = $state(false);
  let signingOut = $state(false);
  let confirming = $state(false);
  let height = $state(0);
  let signOutBtn: HTMLButtonElement | undefined = $state();
  let cancelBtn: HTMLButtonElement | undefined = $state();
  let confirmEl: HTMLElement | undefined = $state();
  let blurTimer: ReturnType<typeof setTimeout> | undefined;

  $effect(() => () => clearTimeout(blurTimer));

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

  // On success the bar loses Sign out with the signed-in state.
  async function signOut() {
    signingOut = true;
    await app.signOut();
    signingOut = false;
    if (app.auth.state === "signed_in") cancel(true);
    else confirming = false;
  }

  async function cancel(refocus: boolean) {
    clearTimeout(blurTimer);
    confirming = false;
    if (!refocus) return;
    await tick();
    signOutBtn?.focus();
  }

  // Asking focuses "Cancel"; Esc or "Cancel" goes back to the button.
  $effect(() => {
    if (!confirming) return;
    cancelBtn?.focus();
    return app.layer(() => {
      if (!signingOut) cancel(true);
    });
  });

  // Focus leaving the confirmation backs out of it, after a moment.
  function onconfirmfocusout(e: FocusEvent) {
    if (confirmEl?.contains(e.relatedTarget as Node | null)) return;
    clearTimeout(blurTimer);
    blurTimer = setTimeout(() => {
      if (!signingOut && !confirmEl?.contains(document.activeElement)) cancel(false);
    }, 200);
  }
</script>

<header class="bar" bind:offsetHeight={height}>
  <span class="sr-only" aria-live="polite">{spoken}{status.detail ? `. ${status.detail}` : ""}</span>
  <div class="line">
    <p class="status">
      <span class="dot {status.tone}" aria-hidden="true"></span>
      <span class="word">{status.word}</span>
      {#if status.account}<span class="part account" title={status.account}>{status.account}</span>{/if}
      {#if status.count}<span class="part count">{status.count}</span>{/if}
    </p>
    {#if canReconnect}
      <button class="btn" type="button" disabled={reconnecting} onclick={reconnect}>{LABELS.reconnect}</button>
    {/if}
    {#if app.auth.state === "signed_in"}
      <button
        class="btn"
        type="button"
        aria-expanded={confirming}
        aria-controls={confirming ? `${uid}-signout` : undefined}
        bind:this={signOutBtn}
        onclick={() => (confirming ? cancel(false) : (confirming = true))}>{LABELS.signOut}</button
      >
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
  {#if confirming && app.auth.state === "signed_in"}
    <!-- Mouse presses keep focus inside, so only leaving it (Tab, a click elsewhere) backs out. -->
    <!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
    <div
      class="confirm"
      role="group"
      id="{uid}-signout"
      aria-labelledby="{uid}-signout-text"
      bind:this={confirmEl}
      onfocusout={onconfirmfocusout}
      onmousedown={(e) => e.preventDefault()}
    >
      <p id="{uid}-signout-text">{LABELS.signOutConfirm}</p>
      <button class="btn sign-out" type="button" disabled={signingOut} onclick={signOut}>{LABELS.signOut}</button>
      <button class="btn" type="button" disabled={signingOut} bind:this={cancelBtn} onclick={() => cancel(true)}
        >{LABELS.cancel}</button
      >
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
  .account {
    max-width: 22ch;
  }
  /* Only the account gives way when space runs out. */
  .count {
    flex: none;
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
    gap: 8px;
  }
  .awake {
    color: var(--muted);
    font-size: 12px;
    white-space: nowrap;
    margin-right: 4px;
  }
  /* Asking to sign out opens a strip under the line, like a row's Remove. */
  .confirm {
    display: flex;
    align-items: center;
    gap: 6px;
    min-width: 0;
    padding: 3px 3px 3px 10px;
    border-radius: var(--r-sm);
    background: var(--bad-soft);
  }
  .confirm p {
    flex: 1;
    min-width: 0;
    color: var(--ink);
  }
  /* One header button style; the footer's buttons match it. */
  .bar .btn {
    flex: none;
    display: inline-flex;
    align-items: center;
    height: 32px;
    padding: 0 12px;
    gap: 6px;
    font-size: 13px;
    background: var(--surface);
    border-color: var(--line-strong);
  }
  .bar .btn:hover:not(:disabled) {
    background: var(--sunken);
  }
  .bar .btn svg {
    flex: none;
    color: var(--ink-2);
  }
  .bar .btn.sign-out {
    border-color: color-mix(in srgb, var(--bad) 45%, transparent);
    color: var(--bad);
  }
  .bar .btn.sign-out:hover:not(:disabled) {
    border-color: var(--bad);
  }
</style>
