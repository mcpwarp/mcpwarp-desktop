<script lang="ts">
  // A modal sheet that drops from the top edge, like a macOS sheet.
  // Esc (via the layer stack) and the scrim close it.
  import type { Snippet } from "svelte";
  import { fly, fade } from "svelte/transition";
  import { cubicOut } from "svelte/easing";
  import { app } from "$lib/state.svelte";

  let {
    title,
    onclose,
    children,
    footer,
    width = 520,
    onback,
    backDisabled = false,
    centered = false,
    describedby,
    scrimCloses = true,
  }: {
    title: string;
    onclose: () => void;
    children: Snippet;
    footer?: Snippet;
    width?: number;
    /** Shows "← Back" in the header, for a sheet with steps. */
    onback?: () => void;
    backDisabled?: boolean;
    /** A small confirmation in the middle of the window, not a sheet from the top. */
    centered?: boolean;
    /** Id of the text that explains the dialog. */
    describedby?: string;
    /** Off where a stray click must not lose what was entered. */
    scrimCloses?: boolean;
  } = $props();

  let panel: HTMLElement | undefined = $state();

  $effect(() => {
    const prev = document.activeElement as HTMLElement | null;
    const first = panel?.querySelector<HTMLElement>("[autofocus], input, button:not([data-close])");
    (first ?? panel)?.focus();
    // After this flush, once the page behind is no longer inert.
    return () => queueMicrotask(() => prev?.focus?.());
  });

  $effect(() => app.layer(() => onclose()));
</script>

<div
  class="scrim"
  transition:fade={{ duration: 140 }}
  onclick={scrimCloses ? onclose : undefined}
  role="presentation"
></div>
<div
  class="sheet"
  class:centered
  role="dialog"
  aria-modal="true"
  aria-label={title}
  aria-describedby={describedby}
  tabindex="-1"
  bind:this={panel}
  style:width="{width}px"
  transition:fly={{ y: -16, duration: 200, easing: cubicOut }}
>
  <header>
    <div class="heading">
      {#if onback}
        <button class="btn quiet small back" type="button" disabled={backDisabled} onclick={onback}>
          <span aria-hidden="true">←</span> Back
        </button>
      {/if}
      <h2>{title}</h2>
    </div>
    {#if !centered}
      <button class="btn quiet small close" data-close type="button" onclick={onclose} aria-label="Close">
        Esc
      </button>
    {/if}
  </header>
  <div class="body">
    {@render children()}
  </div>
  {#if footer}
    <footer>{@render footer()}</footer>
  {/if}
</div>

<style>
  .scrim {
    position: fixed;
    inset: 0;
    background: var(--scrim);
    z-index: 40;
  }
  .sheet {
    position: fixed;
    top: var(--appbar-h);
    left: 50%;
    translate: -50% 0;
    max-width: calc(100vw - 48px);
    max-height: calc(100vh - var(--appbar-h) - var(--footer-h) - 24px);
    display: flex;
    flex-direction: column;
    background: var(--surface);
    border: 1px solid var(--line);
    border-top: 0;
    border-radius: 0 0 var(--r-lg) var(--r-lg);
    box-shadow: var(--shadow-pop);
    z-index: 41;
  }
  .sheet.centered {
    top: 50%;
    translate: -50% -50%;
    border-top: 1px solid var(--line);
    border-radius: var(--r-lg);
  }
  .sheet:focus {
    outline: none;
  }
  header {
    display: flex;
    align-items: center;
    justify-content: space-between;
    padding: 18px 20px 6px 22px;
  }
  .heading {
    display: flex;
    align-items: center;
    gap: 8px;
    min-width: 0;
  }
  h2 {
    font-size: 18px;
  }
  .back {
    margin-left: -9px;
    color: var(--muted);
  }
  .close {
    font-size: 11px;
    color: var(--muted);
    font-family: var(--font-mono);
  }
  .body {
    padding: 10px 22px 18px;
    overflow: auto;
  }
  footer {
    display: flex;
    align-items: center;
    gap: 10px;
    justify-content: flex-end;
    padding: 12px 20px;
    border-top: 1px solid var(--line);
    background: color-mix(in srgb, var(--sunken) 45%, var(--surface));
    border-radius: 0 0 var(--r-lg) var(--r-lg);
  }
</style>
