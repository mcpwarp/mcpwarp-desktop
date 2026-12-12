<script lang="ts">
  import { app } from "$lib/state.svelte";
  import CopyButton from "./CopyButton.svelte";
  import { fly, fade } from "svelte/transition";
  import { cubicOut } from "svelte/easing";
  import { tick } from "svelte";

  let {
    name,
    onclose,
    returnFocus,
  }: { name: string; onclose: () => void; returnFocus?: HTMLElement } = $props();

  let scroller: HTMLElement | undefined = $state();
  let drawer: HTMLElement | undefined = $state();
  let stick = $state(true);

  const lines = $derived(app.logs[name] ?? []);
  const text = $derived(
    lines.map((l) => `${time(l.ts)}  ${l.source === "app" ? "" : `[${l.source}] `}${l.line}`).join("\n"),
  );

  $effect(() => {
    app.loadLogs(name);
    return () => app.dropLogs(name);
  });

  $effect(() => app.layer(() => onclose()));

  $effect(() => {
    const prev = returnFocus ?? (document.activeElement as HTMLElement | null);
    drawer?.focus();
    // After this flush, once the page behind is no longer inert.
    return () => queueMicrotask(() => prev?.focus?.());
  });

  // Follow new lines unless the reader scrolled up.
  $effect(() => {
    void lines.length;
    if (stick) tick().then(() => scroller?.scrollTo({ top: scroller.scrollHeight }));
  });

  function onscroll() {
    if (!scroller) return;
    stick = scroller.scrollHeight - scroller.scrollTop - scroller.clientHeight < 24;
  }

  function time(ts: number): string {
    return new Date(ts).toLocaleTimeString([], { hour12: false });
  }
</script>

<div class="scrim" transition:fade={{ duration: 120 }} onclick={onclose} role="presentation"></div>
<div
  class="drawer"
  role="dialog"
  aria-modal="true"
  aria-label="Logs for {name}"
  tabindex="-1"
  bind:this={drawer}
  transition:fly={{ x: 24, duration: 180, easing: cubicOut }}
>
  <header>
    <div>
      <p class="eyebrow">Logs</p>
      <h2>{name}</h2>
    </div>
    <div class="tools">
      <button class="btn small" type="button" onclick={() => app.clearLogs(name)} disabled={!lines.length}>
        Clear
      </button>
      <CopyButton {text} label="Copy all" />
      <button class="btn quiet small" type="button" onclick={onclose} aria-label="Close">Esc</button>
    </div>
  </header>
  <div class="log selectable" bind:this={scroller} {onscroll}>
    {#each lines as l (l.seq)}
      <div class="ln {l.source}">
        <span class="ts">{time(l.ts)}</span>
        {#if l.source !== "app"}<span class="src" title="From the server's {l.source}">{l.source}</span>{/if}
        <span class="msg">{l.line}</span>
      </div>
    {:else}
      <p class="none">Nothing yet. Requests to this server show up here as they happen.</p>
    {/each}
  </div>
</div>

<style>
  .scrim {
    position: fixed;
    inset: 0;
    background: var(--scrim);
    z-index: 30;
  }
  .drawer {
    position: fixed;
    top: var(--appbar-h);
    right: 0;
    bottom: var(--footer-h);
    width: min(520px, 70vw);
    display: flex;
    flex-direction: column;
    background: var(--surface);
    border-left: 1px solid var(--line);
    box-shadow: var(--shadow-pop);
    z-index: 31;
  }
  .drawer:focus {
    outline: none;
  }
  header {
    display: flex;
    align-items: flex-end;
    justify-content: space-between;
    gap: 12px;
    padding: 16px 14px 12px 18px;
    border-bottom: 1px solid var(--line);
  }
  .eyebrow {
    font-size: 11px;
    font-weight: 600;
    color: var(--muted);
  }
  h2 {
    font-size: 17px;
  }
  .tools {
    display: flex;
    gap: 6px;
  }
  .tools :global(.quiet) {
    font-family: var(--font-mono);
    font-size: 11px;
    color: var(--muted);
  }
  .log {
    flex: 1;
    overflow: auto;
    padding: 10px 0;
    font-family: var(--font-mono);
    font-size: 11.5px;
    line-height: 1.6;
    background: var(--sunken);
  }
  .ln {
    display: flex;
    gap: 12px;
    padding: 0 18px;
  }
  .ln:hover {
    background: color-mix(in srgb, var(--warp-soft) 50%, transparent);
  }
  .ts {
    flex: none;
    color: var(--muted);
  }
  .msg {
    white-space: pre-wrap;
    word-break: break-word;
  }
  /* mcpwarp's own lines read normally; the server's output is dimmed and tagged. */
  .ln.app .msg {
    font-family: var(--font-body);
    font-size: 12.5px;
  }
  .ln.stderr .msg,
  .ln.stdout .msg {
    color: var(--ink-2);
  }
  .src {
    flex: none;
    width: 6ch;
    color: var(--muted);
    font-size: 10.5px;
    text-transform: uppercase;
    letter-spacing: 0.04em;
  }
  .ln.stderr .src {
    color: color-mix(in srgb, var(--bad) 70%, var(--muted));
  }
  .none {
    padding: 18px;
    font-family: var(--font-body);
    font-size: 13px;
    color: var(--muted);
  }
</style>
