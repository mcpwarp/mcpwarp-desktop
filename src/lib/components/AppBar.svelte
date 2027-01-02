<script lang="ts">
  import { flushSync, tick } from "svelte";
  import { DOCS_URL } from "$lib/docs";
  import { app } from "$lib/state.svelte";
  import { LABELS, appStatus, updateInApp, updateWords } from "$lib/words";

  let {
    onsettings,
    onsignout,
    onupdate,
  }: {
    onsettings: () => void;
    /** Asks to sign out; the page shows the confirmation. */
    onsignout: () => void;
    /** Asks to install the update; the page shows the dialog. */
    onupdate: () => void;
  } = $props();

  const status = $derived(appStatus(app.auth, app.tunnel, app.servers, app.retryAt, app.now));
  // Stopped for good: nothing reconnects by itself.
  const canReconnect = $derived(app.auth.state === "signed_in" && app.tunnel.state === "closed");
  // Read out without the per-second countdown.
  const spoken = $derived(
    app.tunnel.state === "backoff" && status.tone === "busy" ? "Reconnecting" : status.word,
  );
  // Plain values, so the progress of a download doesn't measure the bar again.
  const updateVersion = $derived(app.update.available?.version);
  const updateHow = $derived(app.update.available?.how);
  const updateText = $derived(updateVersion && updateHow ? updateWords(updateVersion, updateHow) : null);
  const updateAsks = $derived(updateHow !== undefined && updateInApp(updateHow));
  let reconnecting = $state(false);
  let height = $state(0);

  // While an update is shown, what gives way when the line is full, one
  // step at a time: 1 the label without the version, 2 the short label, 3
  // also "Staying awake", 4 the update button's icon only. Measured, not
  // guessed from breakpoints.
  const MOST_SQUEEZED = 4;
  let squeeze = $state(0);
  let lineWidth = $state(0);
  let line: HTMLDivElement | undefined = $state();
  let statusEl: HTMLParagraphElement | undefined = $state();
  let accountEl: HTMLSpanElement | undefined = $state();
  let detailEl: HTMLSpanElement | undefined = $state();
  // A string, so the per-second clock only counts when the text changes.
  const lineText = $derived([status.word, status.account, status.count, status.detail].join("\n"));

  /**
   * Something spills over, the explanation is cut short, or the account is
   * cut shorter than its own cap.
   */
  function crowded(): boolean {
    if (!line || !statusEl) return false;
    if (line.scrollWidth > line.clientWidth || statusEl.scrollWidth > statusEl.clientWidth) return true;
    if (detailEl && detailEl.scrollWidth > detailEl.clientWidth) return true;
    if (!accountEl) return false;
    const cap = parseFloat(getComputedStyle(accountEl).maxWidth);
    return accountEl.clientWidth < Math.min(accountEl.scrollWidth, cap) - 1;
  }

  $effect(() => {
    // Everything that changes the line's width or contents.
    void [lineWidth, lineText, canReconnect, app.auth.state, app.keepAwake.held, updateText];
    squeeze = 0;
    if (!updateText) return;
    tick().then(() => {
      while (squeeze < MOST_SQUEEZED && crowded()) {
        squeeze++;
        flushSync();
      }
    });
  });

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

  function onUpdateClick() {
    if (updateAsks) onupdate();
    else if (app.update.available) app.open(app.update.available.url);
  }
</script>

<header class="bar" bind:offsetHeight={height}>
  <span class="sr-only" aria-live="polite">{spoken}{status.detail ? `. ${status.detail}` : ""}</span>
  <div class="line" bind:this={line} bind:clientWidth={lineWidth}>
    <p class="status" bind:this={statusEl}>
      <span class="dot {status.tone}" aria-hidden="true"></span>
      <span class="word">{status.word}</span>
      {#if status.account}<span class="part account" title={status.account} bind:this={accountEl}>{status.account}</span>{/if}
      {#if status.count}<span class="part count">{status.count}</span>{/if}
    </p>
    {#if canReconnect}
      <button class="btn" type="button" disabled={reconnecting} onclick={reconnect}>{LABELS.reconnect}</button>
    {/if}
    {#if app.auth.state === "signed_in"}
      <button class="btn" type="button" aria-haspopup="dialog" onclick={onsignout}>{LABELS.signOut}</button>
    {/if}
    {#if status.detail}
      <span class="detail" title={status.detail} aria-hidden="true" bind:this={detailEl}>{status.detail}</span>
    {/if}
    <span class="end">
      {#if updateText}
        <button
          class="btn update"
          type="button"
          title={updateText.title}
          aria-label={updateText.label}
          aria-haspopup={updateAsks ? "dialog" : undefined}
          onclick={onUpdateClick}
        >
          {#if squeeze < MOST_SQUEEZED}
            {[updateText.label, updateText.medium, updateText.short][squeeze]}
            {#if !updateAsks}<span aria-hidden="true">↗</span>{/if}
          {:else}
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
              <circle cx="12" cy="12" r="10" />
              <path d="m16 12-4-4-4 4" />
              <path d="M12 16V8" />
            </svg>
          {/if}
        </button>
      {/if}
      {#if app.keepAwake.held && squeeze < 3}
        <span class="awake" title="mcpwarp keeps this computer from going to sleep while idle">{LABELS.stayingAwake}</span>
      {/if}
      <button class="btn" type="button" title={app.dashboardUrl} onclick={() => app.openTarget("dashboard")}>
        {LABELS.dashboard} <span aria-hidden="true">↗</span>
      </button>
      <button class="btn" type="button" title={DOCS_URL} onclick={() => app.open(DOCS_URL)}>
        {LABELS.docs} <span aria-hidden="true">↗</span>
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
  /* Tinted, not filled: a notice that leaves "Add server" the one primary. */
  .bar .btn.update {
    background: var(--warp-soft);
    border-color: color-mix(in srgb, var(--warp) 45%, transparent);
    color: var(--warp);
  }
  .bar .btn.update:hover:not(:disabled) {
    background: color-mix(in srgb, var(--warp) 6%, var(--warp-soft));
    border-color: var(--warp);
  }
  .bar .btn.update svg {
    color: inherit;
  }
</style>
