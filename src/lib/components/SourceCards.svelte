<script lang="ts">
  // Where a server comes from. Shared by the empty state and the Add server sheet.
  import { app } from "$lib/state.svelte";

  let {
    onlocal,
    onpackage,
    oncommand,
  }: { onlocal: () => void; onpackage?: () => void; oncommand?: () => void } = $props();

  // The catalog is parked; its card comes back when this flips to true.
  const SHOW_CATALOG = false;

  // Packages need both bundled runtimes.
  const packages = $derived(app.features.runtimes && onpackage !== undefined);
  const dev = $derived(app.features.dev_custom_command && oncommand !== undefined);
  // Up to three across, so the cards that show fill the row.
  const cols = $derived(Math.min(3, 2 + Number(SHOW_CATALOG) + Number(dev)));
</script>

<div class="cards" style:--cols={cols}>
  <button class="card live" type="button" onclick={onlocal}>
    <span class="glyph" aria-hidden="true">
      <svg viewBox="0 0 32 32" width="28" height="28">
        <rect x="4" y="6" width="24" height="16" rx="3" fill="none" stroke="currentColor" stroke-width="2" />
        <path d="M11 27h10M16 22v5" stroke="currentColor" stroke-width="2" stroke-linecap="round" />
        <circle cx="16" cy="14" r="3" fill="var(--warp)" />
      </svg>
    </span>
    <span class="name">Running on my computer</span>
    <span class="desc">A server you already started, at a port like 3000.</span>
  </button>

  <button class="card" class:live={packages} class:soon={!packages} type="button" disabled={!packages} onclick={onpackage}>
    <span class="glyph" aria-hidden="true">
      <svg viewBox="0 0 32 32" width="28" height="28">
        <path d="M16 4l11 6v12l-11 6-11-6V10z" fill="none" stroke="currentColor" stroke-width="2" stroke-linejoin="round" />
        <path d="M5 10l11 6 11-6M16 16v12" fill="none" stroke="currentColor" stroke-width="2" stroke-linejoin="round" />
        {#if packages}<circle cx="16" cy="16" r="3" fill="var(--warp)" />{/if}
      </svg>
    </span>
    <span class="name">From a package</span>
    <span class="desc">Install a server from npm or PyPI and run it here.</span>
    {#if !packages}<span class="tag">Not in this build</span>{/if}
  </button>

  {#if SHOW_CATALOG}
    <button class="card soon" type="button" disabled>
      <span class="glyph" aria-hidden="true">
        <svg viewBox="0 0 32 32" width="28" height="28">
          <rect x="5" y="5" width="9" height="9" rx="2" fill="none" stroke="currentColor" stroke-width="2" />
          <rect x="18" y="5" width="9" height="9" rx="2" fill="none" stroke="currentColor" stroke-width="2" />
          <rect x="5" y="18" width="9" height="9" rx="2" fill="none" stroke="currentColor" stroke-width="2" />
          <rect x="18" y="18" width="9" height="9" rx="2" fill="none" stroke="currentColor" stroke-width="2" />
        </svg>
      </span>
      <span class="name">From our catalog</span>
      <span class="desc">Choose a ready-made server and set it up in a click.</span>
      <span class="tag">Coming soon</span>
    </button>
  {/if}

  {#if dev}
    <button class="card dev" type="button" onclick={oncommand}>
      <span class="glyph" aria-hidden="true">
        <svg viewBox="0 0 32 32" width="28" height="28">
          <rect x="4" y="6" width="24" height="20" rx="3" fill="none" stroke="currentColor" stroke-width="2" />
          <path d="M9 13l4 3-4 3M15 20h7" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" />
        </svg>
      </span>
      <span class="name">Custom command</span>
      <span class="desc">Run a program on this computer. For developers.</span>
    </button>
  {/if}
</div>

<style>
  .cards {
    display: grid;
    grid-template-columns: repeat(var(--cols), 1fr);
    gap: 14px;
  }
  .card {
    position: relative;
    display: flex;
    flex-direction: column;
    align-items: flex-start;
    gap: 6px;
    text-align: left;
    padding: 18px 16px 18px;
    min-height: 168px;
    border-radius: var(--r-lg);
    border: 1px solid var(--line);
    background: var(--surface);
  }
  .live {
    box-shadow: var(--shadow);
    transition: transform 140ms ease, border-color 140ms, box-shadow 140ms;
  }
  .live:hover {
    border-color: var(--warp);
    transform: translateY(-1px);
  }
  .soon {
    background: transparent;
    border-style: dashed;
    color: var(--muted);
  }
  .dev {
    background: transparent;
    border-style: dashed;
    transition: border-color 140ms;
  }
  .dev:hover {
    border-color: var(--warp);
  }
  .glyph {
    color: var(--ink-2);
    margin-bottom: 8px;
  }
  .soon .glyph {
    color: var(--muted);
    opacity: 0.7;
  }
  .name {
    font-family: var(--font-display);
    font-weight: 600;
    font-size: 15px;
    color: var(--ink);
  }
  .soon .name {
    color: var(--muted);
  }
  .desc {
    font-size: 13px;
    color: var(--muted);
  }
  .tag {
    margin-top: auto;
    font-size: 11px;
    font-weight: 600;
    padding: 2px 8px;
    border-radius: 999px;
    background: var(--sunken);
    color: var(--muted);
  }
</style>
