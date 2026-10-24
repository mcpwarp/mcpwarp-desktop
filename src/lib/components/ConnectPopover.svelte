<script lang="ts">
  import CopyButton from "./CopyButton.svelte";
  import { fly } from "svelte/transition";
  import { CONNECT_GUIDES, type ConnectClient } from "$lib/docs";
  import { app } from "$lib/state.svelte";
  import { LABELS } from "$lib/words";

  let {
    url,
    id,
    anchor,
    focusFirst,
    onclose,
  }: {
    url: string;
    id: string;
    /** Holds the button and this popover; clicks inside it don't close. */
    anchor: HTMLElement | undefined;
    /** Opened from the keyboard: move focus in. */
    focusFirst: boolean;
    onclose: () => void;
  } = $props();

  const uid = $props.id();
  let pop: HTMLElement | undefined = $state();
  const clients: { id: ConnectClient; label: string }[] = [
    { id: "claude", label: "Claude" },
    { id: "chatgpt", label: "ChatGPT" },
    { id: "other", label: "Other" },
  ];
  let tablist: HTMLElement | undefined = $state();

  $effect(() => app.layer(() => onclose()));

  // The last row's popover would open below the fold.
  $effect(() => {
    pop?.scrollIntoView({ block: "nearest" });
  });

  $effect(() => {
    if (focusFirst) pop?.querySelector<HTMLElement>('button:not([tabindex="-1"])')?.focus();
  });

  function onwindowclick(e: MouseEvent) {
    if (!anchor?.contains(e.target as Node | null)) onclose();
  }

  function ontabkeydown(e: KeyboardEvent) {
    const i = clients.findIndex((c) => c.id === app.connectClient);
    const last = clients.length - 1;
    let next: number;
    switch (e.key) {
      case "ArrowRight":
        next = i === last ? 0 : i + 1;
        break;
      case "ArrowLeft":
        next = i <= 0 ? last : i - 1;
        break;
      case "Home":
        next = 0;
        break;
      case "End":
        next = last;
        break;
      default:
        return;
    }
    e.preventDefault();
    app.connectClient = clients[next].id;
    tablist?.querySelectorAll<HTMLElement>('[role="tab"]')[next]?.focus();
  }
</script>

<svelte:window onclick={onwindowclick} />

<div
  class="pop"
  role="dialog"
  {id}
  aria-label={LABELS.addToAppTitle}
  tabindex="-1"
  bind:this={pop}
  transition:fly={{ y: -4, duration: 120 }}
>
  <p class="title">{LABELS.addToAppTitle}</p>
  <div class="segments" role="tablist" aria-label="Client" tabindex="-1" bind:this={tablist} onkeydown={ontabkeydown}>
    {#each clients as c (c.id)}
      <button
        role="tab"
        type="button"
        id="{uid}-tab-{c.id}"
        aria-selected={app.connectClient === c.id}
        aria-controls="{uid}-panel"
        tabindex={app.connectClient === c.id ? 0 : -1}
        onclick={() => (app.connectClient = c.id)}>{c.label}</button
      >
    {/each}
  </div>
  <div class="panel" role="tabpanel" id="{uid}-panel" aria-labelledby="{uid}-tab-{app.connectClient}">
    <p class="steps">
      {#if app.connectClient === "claude"}
        In Claude, open <b>Settings</b> → <b>Connectors</b> → <b>Add custom connector</b>, and paste this address.
      {:else if app.connectClient === "chatgpt"}
        In ChatGPT's settings, find <b>Connectors</b> (you may need to turn on <b>Developer mode</b> first), add a
        custom connector, and paste this address.
      {:else}
        Any MCP client that supports remote servers over Streamable HTTP can use this address.
      {/if}
    </p>
    <div class="url">
      <span class="mono selectable">{url}</span>
      <CopyButton text={url} />
    </div>
    <p class="hint">
      {#if app.connectClient === "claude"}
        Claude asks you to sign in to mcpwarp the first time.
      {:else if app.connectClient === "chatgpt"}
        ChatGPT asks you to sign in to mcpwarp the first time.
      {:else}
        Clients ask you to sign in to mcpwarp the first time.
      {/if}
    </p>
    <button class="link guide" type="button" onclick={() => app.open(CONNECT_GUIDES[app.connectClient])}>
      Step-by-step guide <span aria-hidden="true">↗</span>
    </button>
  </div>
</div>

<style>
  .pop {
    position: absolute;
    right: 0;
    top: calc(100% + 6px);
    width: 340px;
    padding: 14px;
    display: grid;
    gap: 10px;
    background: var(--surface);
    border: 1px solid var(--line);
    border-radius: var(--r-md);
    box-shadow: var(--shadow-pop);
    z-index: 20;
  }
  .title {
    font-family: var(--font-display);
    font-weight: 600;
  }
  .segments {
    display: grid;
    grid-template-columns: repeat(3, 1fr);
    gap: 2px;
    padding: 2px;
    border-radius: var(--r-sm);
    background: var(--sunken);
  }
  .segments button {
    height: 22px;
    border: 0;
    border-radius: calc(var(--r-sm) - 2px);
    background: none;
    font-size: 12px;
    font-weight: 500;
    color: var(--ink-2);
  }
  .segments button[aria-selected="true"] {
    background: var(--surface);
    color: var(--ink);
    box-shadow: 0 0 0 1px var(--line-strong);
  }
  .panel {
    display: grid;
    gap: 10px;
  }
  .steps {
    font-size: 13px;
    color: var(--ink-2);
  }
  .steps b {
    font-weight: 600;
    color: var(--ink);
  }
  .url {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 6px 6px 6px 10px;
    border-radius: var(--r-sm);
    background: var(--sunken);
  }
  .url .mono {
    flex: 1;
    min-width: 0;
    font-size: 11.5px;
    word-break: break-all;
  }
  .guide {
    justify-self: start;
    font-size: 12px;
  }
</style>
