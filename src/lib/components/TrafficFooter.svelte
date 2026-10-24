<script lang="ts">
  import { tick } from "svelte";
  import { app } from "$lib/state.svelte";
  import { LABELS } from "$lib/words";

  const stopped = $derived(app.trafficStopped && app.auth.state === "signed_in");
  const canStop = $derived(!app.trafficStopped && !app.needsSignIn);
  let switching = $state(false);
  let height = $state(0);
  let stopBtn: HTMLButtonElement | undefined = $state();
  let resumeBtn: HTMLButtonElement | undefined = $state();

  // Sheets and the logs drawer stop just above the footer; nothing to clear when it's hidden.
  $effect(() => {
    document.documentElement.style.setProperty("--footer-h", `${stopped || canStop ? height : 0}px`);
  });
  $effect(() => () => document.documentElement.style.removeProperty("--footer-h"));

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

{#if stopped || canStop}
  <footer class="foot" bind:offsetHeight={height}>
    {#if stopped}
      <p class="status">
        <span class="dot stopped" aria-hidden="true"></span>
        <span class="word">{LABELS.allStopped}</span>
      </p>
      <button class="btn primary" type="button" disabled={switching} bind:this={resumeBtn} onclick={() => setStopped(false)}>
        {LABELS.resume}
      </button>
    {:else}
      <!-- Deliberate, not inviting: outlined in the danger colour, never filled. -->
      <button class="btn stop" type="button" disabled={switching} bind:this={stopBtn} onclick={() => setStopped(true)}>
        <svg viewBox="0 0 10 10" width="8" height="8" aria-hidden="true"><rect width="10" height="10" rx="1.5" fill="currentColor" /></svg>
        {LABELS.stopAll}
      </button>
      <p class="hint" title={LABELS.stopAllHint}>{LABELS.stopAllHint}</p>
    {/if}
  </footer>
{/if}

<style>
  /* Solid, like the app bar, so the kill switch reads as part of the window. */
  .foot {
    flex: none;
    display: flex;
    align-items: center;
    gap: 10px;
    min-width: 0;
    padding: 10px 14px;
    border-top: 1px solid var(--line);
    background: var(--paper);
    font-size: 13px;
    color: var(--ink-2);
  }
  .status {
    display: flex;
    align-items: center;
    gap: 8px;
    white-space: nowrap;
  }
  .word {
    color: var(--ink);
    font-weight: 500;
  }
  .hint {
    color: var(--muted);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
    min-width: 0;
  }
  /* Same size as the app bar's buttons. */
  .btn {
    flex: none;
    display: inline-flex;
    align-items: center;
    height: 32px;
    padding: 0 12px;
    gap: 6px;
    font-size: 13px;
  }
  .btn.stop {
    background: var(--surface);
    border-color: color-mix(in srgb, var(--bad) 45%, transparent);
    color: var(--bad);
  }
  .btn.stop:hover:not(:disabled) {
    background: var(--bad-soft);
    border-color: var(--bad);
  }
</style>
