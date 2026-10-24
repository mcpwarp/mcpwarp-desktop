<script lang="ts">
  import { fly } from "svelte/transition";
  import { app } from "$lib/state.svelte";
  import { LABELS, accountLine } from "$lib/words";

  let {
    id,
    anchor,
    focusFirst,
    onclose,
    onstop,
    stopping,
  }: {
    id: string;
    /** Holds the pill and this popover; clicks inside it don't close. */
    anchor: HTMLElement | undefined;
    /** Opened from the keyboard: move focus in. */
    focusFirst: boolean;
    onclose: () => void;
    onstop: () => void;
    stopping: boolean;
  } = $props();

  let pop: HTMLElement | undefined = $state();

  $effect(() => app.layer(() => onclose()));

  $effect(() => {
    if (focusFirst) pop?.querySelector<HTMLElement>("button")?.focus();
  });

  function onwindowclick(e: MouseEvent) {
    if (!anchor?.contains(e.target as Node | null)) onclose();
  }
</script>

<svelte:window onclick={onwindowclick} />

<div
  class="pop"
  role="dialog"
  {id}
  aria-label="mcpwarp status"
  tabindex="-1"
  bind:this={pop}
  transition:fly={{ y: -4, duration: 120 }}
>
  <p class="who selectable">{accountLine(app.auth)}</p>
  <button
    class="link dash"
    type="button"
    title={app.dashboardUrl}
    onclick={() => {
      app.openTarget("dashboard");
      onclose();
    }}
  >
    {LABELS.openDashboard} <span aria-hidden="true">↗</span>
  </button>
  {#if !app.trafficStopped && !app.needsSignIn}
    <div class="kill">
      <!-- Deliberate, not inviting: outlined in the danger colour, never filled. -->
      <button class="btn small stop" type="button" disabled={stopping} onclick={onstop}>
        <svg viewBox="0 0 10 10" width="8" height="8" aria-hidden="true"><rect width="10" height="10" rx="1.5" fill="currentColor" /></svg>
        {LABELS.stopAll}
      </button>
      <p class="hint">{LABELS.stopAllHint}</p>
    </div>
  {/if}
</div>

<style>
  .pop {
    position: absolute;
    left: 0;
    top: calc(100% + 6px);
    width: 300px;
    padding: 14px;
    display: grid;
    gap: 10px;
    background: var(--surface);
    border: 1px solid var(--line);
    border-radius: var(--r-md);
    box-shadow: var(--shadow-pop);
    z-index: 20;
  }
  .who {
    font-weight: 600;
    overflow-wrap: anywhere;
  }
  .dash {
    justify-self: start;
    font-size: 13px;
  }
  .kill {
    display: grid;
    gap: 6px;
    padding-top: 10px;
    border-top: 1px solid var(--line);
  }
  .stop {
    justify-self: start;
    border-color: color-mix(in srgb, var(--bad) 45%, transparent);
    background: none;
    color: var(--bad);
  }
  .stop:hover:not(:disabled) {
    background: var(--bad-soft);
    border-color: var(--bad);
  }
</style>
