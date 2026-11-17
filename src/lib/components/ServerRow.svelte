<script lang="ts">
  import { api, type ServerView } from "$lib/api";
  import { shortLocal } from "$lib/normalize";
  import { packageLabel } from "$lib/packages";
  import { app } from "$lib/state.svelte";
  import { LABELS, mcpVersion, serverStatus } from "$lib/words";
  import CopyButton from "./CopyButton.svelte";
  import ConnectPopover from "./ConnectPopover.svelte";
  import Tooltip from "./Tooltip.svelte";
  import { tick } from "svelte";

  let {
    server,
    onlogs,
    onsettings,
  }: {
    server: ServerView;
    onlogs: (name: string, returnFocus?: HTMLElement) => void;
    /** Opens the env settings of a server that runs on this computer. */
    onsettings: (name: string) => void;
  } = $props();

  const uid = $props.id();
  let confirming = $state(false);
  let removing = $state(false);
  let connectOpen = $state(false);
  let connectByKeyboard = $state(false);
  let busy = $state(false);
  let connectAnchor: HTMLElement | undefined = $state();
  let connectBtn: HTMLButtonElement | undefined = $state();
  let removeBtn: HTMLButtonElement | undefined = $state();
  let keepBtn: HTMLButtonElement | undefined = $state();
  let confirmEl: HTMLElement | undefined = $state();
  let blurTimer: ReturnType<typeof setTimeout> | undefined;

  $effect(() => () => clearTimeout(blurTimer));

  const status = $derived(serverStatus(server, app.tunnel));
  const version = $derived(mcpVersion(server));
  const publicUrl = $derived(server.state.state === "active" ? server.state.url : null);
  const local = $derived(
    server.target.type === "http"
      ? shortLocal(server.target.url)
      : server.target.type === "stdio"
        ? `command · ${server.target.command.split(/[\\/]/).pop()}`
        : server.target.type === "package"
          ? packageLabel(server.target)
          : "unknown kind",
  );
  const localTitle = $derived(
    server.target.type === "package"
      ? `${server.target.package} ${server.target.version}, on this computer`
      : "On this computer",
  );
  const hasSettings = $derived(server.target.type === "stdio" || server.target.type === "package");
  const online = $derived(status.tone === "ok");
  const tunnelUp = $derived(app.tunnel.state === "connected");

  async function toggle() {
    busy = true;
    await app.attempt(() => api.serverSetEnabled(server.name, !server.enabled));
    busy = false;
  }

  // On success the row goes away with the next server list.
  async function remove() {
    busy = removing = true;
    const ok = await app.attempt(() => api.serverRemove(server.name));
    if (ok) {
      app.dropLogs(server.name);
      return;
    }
    busy = removing = false;
    keep(true);
  }

  async function retry() {
    busy = true;
    await app.retry(server.name);
    busy = false;
  }

  async function restart() {
    busy = true;
    await app.restart(server.name);
    busy = false;
  }

  function act(target: "dashboard" | "upgrade" | "logs", el: HTMLElement) {
    if (target === "logs") onlogs(server.name, el);
    else app.openTarget(target);
  }

  async function keep(refocus: boolean) {
    clearTimeout(blurTimer);
    confirming = false;
    if (!refocus) return;
    await tick();
    removeBtn?.focus();
  }

  // Asking to remove focuses "Keep"; Esc or "Keep" goes back to the button.
  $effect(() => {
    if (!confirming) return;
    keepBtn?.focus();
    return app.layer(() => {
      if (!removing) keep(true);
    });
  });

  // Focus leaving the confirmation backs out of it, after a moment.
  function onconfirmfocusout(e: FocusEvent) {
    if (confirmEl?.contains(e.relatedTarget as Node | null)) return;
    clearTimeout(blurTimer);
    blurTimer = setTimeout(() => {
      if (!removing && !confirmEl?.contains(document.activeElement)) keep(false);
    }, 200);
  }

  // The popover goes with its button (asking to remove, or the address
  // going away), so it can't come back by itself. Focus is left alone.
  $effect(() => {
    if (confirming || !publicUrl) connectOpen = false;
  });

  // Esc leaves focus in the popover; hand it back to the button.
  function closeConnect() {
    const inside = connectAnchor?.contains(document.activeElement);
    connectOpen = false;
    if (inside) connectBtn?.focus();
  }
</script>

{#snippet icon(d: string)}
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
    <path {d} />
  </svg>
{/snippet}

<li class="row" class:paused={!server.enabled}>
  <div class="head">
    <span class="dot {status.tone}" aria-hidden="true"></span>
    <h3 class="name" title={server.name}>{server.name}</h3>
    {#if !confirming}<span class="word {status.tone}">{status.word}</span>{/if}
    {#if publicUrl && !confirming}
      <div class="anchor" bind:this={connectAnchor}>
        <button
          class="btn help"
          type="button"
          aria-label="{LABELS.addToAppHelp}: {server.name}"
          aria-expanded={connectOpen}
          aria-haspopup="dialog"
          aria-controls={connectOpen ? `${uid}-use` : undefined}
          title={LABELS.addToAppHelp}
          bind:this={connectBtn}
          onclick={(e) => {
            // A click from Enter or Space has no pointer detail.
            connectByKeyboard = e.detail === 0;
            connectOpen = !connectOpen;
          }}
        >
          <svg viewBox="0 0 16 16" width="13" height="13" aria-hidden="true">
            <path
              d="M5.8 6a2.2 2.2 0 1 1 3.1 2c-.5.2-.9.7-.9 1.3v.6"
              fill="none"
              stroke="currentColor"
              stroke-width="1.75"
              stroke-linecap="round"
              stroke-linejoin="round"
            />
            <circle cx="8" cy="12.4" r="0.95" fill="currentColor" />
          </svg>
        </button>
        {#if connectOpen}
          <ConnectPopover
            url={publicUrl}
            id="{uid}-use"
            anchor={connectAnchor}
            focusFirst={connectByKeyboard}
            onclose={closeConnect}
          />
        {/if}
      </div>
    {/if}
  </div>

  <div class="actions">
    {#if confirming}
      <!-- Mouse presses keep focus inside, so only leaving it (Tab, a click elsewhere) backs out. -->
      <!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
      <div
        class="confirm"
        role="group"
        aria-labelledby="{uid}-confirm"
        bind:this={confirmEl}
        onfocusout={onconfirmfocusout}
        onmousedown={(e) => e.preventDefault()}
      >
        <p id="{uid}-confirm">Remove <strong>{server.name}</strong>? Any app using it will lose access.</p>
        <button class="btn small danger" type="button" disabled={busy} onclick={remove}>Remove</button>
        <button class="btn small" type="button" disabled={removing} bind:this={keepBtn} onclick={() => keep(true)}
          >Keep</button
        >
      </div>
    {:else}
      <Tooltip text={server.enabled ? "Pause" : "Resume"}>
        {#snippet children()}
          <button
            class="btn quiet icon {server.enabled ? 'pause' : 'resume'}"
            type="button"
            aria-label="{server.enabled ? 'Pause' : 'Resume'} {server.name}"
            disabled={busy}
            onclick={toggle}
          >
            {@render icon(
              server.enabled
                ? "M7 6a1 1 0 0 1 1-1h2a1 1 0 0 1 1 1v12a1 1 0 0 1-1 1H8a1 1 0 0 1-1-1zM13 6a1 1 0 0 1 1-1h2a1 1 0 0 1 1 1v12a1 1 0 0 1-1 1h-2a1 1 0 0 1-1-1z"
                : "M7 5.2v13.6a1 1 0 0 0 1.52.85l10.9-6.8a1 1 0 0 0 0-1.7L8.52 4.35A1 1 0 0 0 7 5.2z",
            )}
          </button>
        {/snippet}
      </Tooltip>
      <Tooltip text="Logs">
        {#snippet children()}
          <button
            class="btn quiet icon"
            type="button"
            aria-label="Logs for {server.name}"
            onclick={(e) => onlogs(server.name, e.currentTarget)}
          >
            {@render icon("M14 3H7a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h10a2 2 0 0 0 2-2V8zM14 3v5h5M9 13h6M9 17h6")}
          </button>
        {/snippet}
      </Tooltip>
      {#if hasSettings}
        <Tooltip text="Settings">
          {#snippet children()}
            <button
              class="btn quiet icon"
              type="button"
              aria-label="Settings for {server.name}"
              disabled={busy}
              onclick={() => onsettings(server.name)}
            >
              {@render icon("M4 7h9M17 7h3M4 17h3M11 17h9M17 7a2 2 0 1 1-4 0 2 2 0 0 1 4 0zM11 17a2 2 0 1 1-4 0 2 2 0 0 1 4 0z")}
            </button>
          {/snippet}
        </Tooltip>
      {/if}
      <Tooltip text="Remove">
        {#snippet children()}
          <button
            class="btn quiet icon remove"
            type="button"
            aria-label="Remove {server.name}"
            disabled={busy}
            bind:this={removeBtn}
            onclick={() => (confirming = true)}
          >
            {@render icon("M4 7h16M9 7V4h6v3M6 7l1 12a2 2 0 0 0 2 2h6a2 2 0 0 0 2-2l1-12M10 11v6M14 11v6")}
          </button>
        {/snippet}
      </Tooltip>
    {/if}
  </div>

  <div class="route">
    <span class="local mono" title={localTitle}>{local}</span>
    {#if version}<span class="version mono" title={version.dated}>{version.label}</span>{/if}
    <span class="warp" class:on={online} aria-hidden="true"><i></i></span>
    {#if publicUrl}
      <div class="pill">
        <span class="url mono selectable" title={publicUrl}>{publicUrl}</span>
        <CopyButton text={publicUrl} />
      </div>
    {:else}
      <span class="pill empty mono">{server.enabled ? "public address appears once online" : "paused, no public address"}</span>
    {/if}
  </div>

  {#if status.detail || status.action || status.retry || status.restart}
    <div class="detail">
      {#if status.detail}<p>{status.detail}</p>{/if}
      {#if status.action}
        <button
          class="btn small"
          type="button"
          disabled={confirming}
          onclick={(e) => act(status.action!.target, e.currentTarget)}
        >
          {status.action.label}
        </button>
      {/if}
      {#if status.restart}
        <button class="btn small" type="button" disabled={busy || confirming} onclick={restart}>Try again</button>
      {:else if status.retry}
        <button
          class="btn small"
          type="button"
          disabled={busy || confirming || !tunnelUp}
          title={tunnelUp ? undefined : "Available once mcpwarp is back online"}
          onclick={retry}>Try again</button
        >
      {/if}
    </div>
  {/if}
</li>

<style>
  .row {
    display: grid;
    /* Buttons share the title line; the address line below takes the full width. */
    grid-template-columns: minmax(120px, 1fr) auto;
    align-items: center;
    gap: 10px 16px;
    padding: 16px 18px;
    background: var(--surface);
    border: 1px solid var(--line);
    border-radius: var(--r-lg);
  }
  .route,
  .detail {
    grid-column: 1 / -1;
  }
  /* Holds the connect popover, so it opens from the row's left edge and stays in the window. */
  .head {
    position: relative;
    display: flex;
    align-items: center;
    gap: 9px;
    min-width: 0;
  }
  .name {
    font-size: 16px;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .word {
    font-size: 13px;
    color: var(--muted);
    white-space: nowrap;
    flex-shrink: 0;
  }
  .word.ok {
    color: var(--ok);
  }
  .word.bad {
    color: var(--bad);
  }
  .paused .name {
    color: var(--ink-2);
  }

  /* The warp line: local address → public address. */
  .route {
    display: flex;
    align-items: center;
    gap: 0;
    min-width: 0;
    padding-left: 17px;
  }
  .local {
    font-size: 12px;
    color: var(--muted);
    white-space: nowrap;
    flex: none;
    max-width: 30%;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  /* Short and fixed, so it never truncates; the public address gives way first.
     A hairline chip, so it never reads as part of the command beside it. */
  .version {
    font-size: 11px;
    color: var(--muted);
    white-space: nowrap;
    flex: none;
    margin-left: 8px;
    padding: 1px 7px;
    border: 1px solid var(--line);
    border-radius: 999px;
  }
  .warp {
    position: relative;
    flex: 0 0 44px;
    height: 10px;
    margin: 0 8px;
  }
  .warp::before {
    content: "";
    position: absolute;
    left: 0;
    right: 4px;
    top: 50%;
    border-top: 1.5px dashed var(--line-strong);
  }
  .warp::after {
    content: "";
    position: absolute;
    right: 0;
    top: 50%;
    width: 6px;
    height: 6px;
    border-top: 1.5px solid var(--line-strong);
    border-right: 1.5px solid var(--line-strong);
    transform: translateY(-50%) rotate(45deg);
  }
  .warp.on::before {
    border-top: 1.5px solid color-mix(in srgb, var(--warp) 55%, transparent);
  }
  .warp.on::after {
    border-color: var(--warp);
  }
  .warp i {
    display: none;
  }
  .warp.on i {
    display: block;
    position: absolute;
    top: 50%;
    left: 0;
    width: 5px;
    height: 5px;
    margin-top: -2.5px;
    border-radius: 50%;
    background: var(--warp);
    box-shadow: 0 0 6px var(--warp);
    animation: travel 2.2s cubic-bezier(0.6, 0, 0.4, 1) infinite;
  }
  @keyframes travel {
    0% {
      transform: translateX(0);
      opacity: 0;
    }
    15% {
      opacity: 1;
    }
    80% {
      opacity: 1;
    }
    100% {
      transform: translateX(34px);
      opacity: 0;
    }
  }
  .pill {
    min-width: 0;
    display: inline-flex;
    align-items: center;
    gap: 8px;
    padding: 3px 3px 3px 10px;
    border-radius: 999px;
    background: var(--warp-soft);
    border: 1px solid color-mix(in srgb, var(--warp) 22%, transparent);
  }
  .pill .url {
    font-size: 12px;
    color: var(--ink);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
    min-width: 0;
  }
  .pill :global(.btn) {
    border-radius: 999px;
    flex: none;
  }
  .pill :global(.btn:focus-visible) {
    border-radius: 999px;
  }
  .pill.empty {
    background: transparent;
    border: 1px dashed var(--line-strong);
    color: var(--muted);
    font-size: 11px;
    padding: 4px 10px;
  }

  .detail {
    padding-left: 17px;
    display: flex;
    align-items: center;
    gap: 12px;
    font-size: 12px;
    color: var(--ink-2);
  }
  .detail p {
    max-width: 60ch;
  }

  .actions {
    display: flex;
    align-items: center;
    justify-content: flex-end;
    gap: 2px;
    min-width: 0;
  }
  /* Amber is darkened toward the ink so the icon keeps 3:1 against the light surface. */
  .btn.pause {
    color: color-mix(in srgb, var(--busy) 85%, var(--ink));
  }
  .btn.pause:hover:not(:disabled) {
    background: color-mix(in srgb, var(--busy) 14%, transparent);
  }
  .btn.resume {
    color: var(--ok);
  }
  .btn.resume:hover:not(:disabled) {
    background: color-mix(in srgb, var(--ok) 14%, transparent);
  }
  /* Calm at rest; only says "destructive" once pointed at. */
  .btn.remove:hover:not(:disabled) {
    color: var(--bad);
    background: var(--bad-soft);
  }
  .anchor {
    flex: none;
    display: flex;
  }
  .anchor :global(.pop) {
    left: 0;
    right: auto;
  }
  .help {
    width: 22px;
    height: 22px;
    padding: 0;
    border-radius: 50%;
    border-color: var(--line-strong);
    background: var(--paper);
    color: var(--ink);
  }
  .head .help:hover:not(:disabled),
  .head .help[aria-expanded="true"] {
    background: var(--sunken);
    border-color: var(--muted);
  }
  .help:focus-visible {
    border-color: var(--line-strong);
    border-radius: 50%;
  }

  .confirm {
    display: flex;
    align-items: center;
    gap: 6px;
    min-width: 0;
    padding: 3px 3px 3px 10px;
    border-radius: var(--r-sm);
    background: var(--bad-soft);
    font-size: 12px;
  }
  .confirm p {
    min-width: 0;
    margin-right: 4px;
    overflow-wrap: anywhere;
  }
  .confirm strong {
    overflow-wrap: normal;
  }
  .confirm .btn {
    flex: none;
  }
</style>
