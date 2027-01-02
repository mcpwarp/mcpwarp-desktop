<script lang="ts">
  import { onMount } from "svelte";
  import { fade } from "svelte/transition";
  import { on } from "$lib/api";
  import { app } from "$lib/state.svelte";
  import SignIn from "$lib/components/SignIn.svelte";
  import EmptyState from "$lib/components/EmptyState.svelte";
  import ServerRow from "$lib/components/ServerRow.svelte";
  import AppBar from "$lib/components/AppBar.svelte";
  import TrafficFooter from "$lib/components/TrafficFooter.svelte";
  import AddServerSheet from "$lib/components/AddServerSheet.svelte";
  import SettingsSheet from "$lib/components/SettingsSheet.svelte";
  import LogsDrawer from "$lib/components/LogsDrawer.svelte";
  import ServerSettingsSheet from "$lib/components/ServerSettingsSheet.svelte";
  import Sheet from "$lib/components/Sheet.svelte";
  import UpdateDialog from "$lib/components/UpdateDialog.svelte";
  import { LABELS, updateInApp } from "$lib/words";

  /** The Add server sheet, and the step it opens on. */
  let adding = $state<"choose" | "form" | "command" | "package" | null>(null);
  let settingsOpen = $state(false);
  let settingsPending = $state(false);
  /** The server whose Settings (env values) sheet is open. */
  let serverSettings = $state<string | null>(null);
  let logsFor = $state<string | null>(null);
  let logsReturn = $state<HTMLElement | undefined>();
  let confirmSignOut = $state(false);
  let signingOut = $state(false);
  let askUpdate = $state(false);
  let failed = $state<string | null>(null);

  onMount(() => {
    app.init().catch((e) => (failed = String(e)));
    // The tray's Settings…: opens over whatever is open, which keeps its
    // input; before the window has loaded, once it has.
    const unlisten = on("settings:open", () => (settingsPending = true));
    return () => unlisten.then((f) => f());
  });
  $effect(() => {
    if (settingsPending && app.loaded && !failed) {
      settingsPending = false;
      settingsOpen = true;
    }
  });

  // A server removed elsewhere closes its logs and settings.
  $effect(() => {
    if (logsFor && !app.serverNames.includes(logsFor)) logsFor = null;
    if (serverSettings && !app.serverNames.includes(serverSettings)) serverSettings = null;
  });
  // Signing out closes whatever was open.
  $effect(() => {
    if (app.needsSignIn) {
      adding = null;
      logsFor = null;
      serverSettings = null;
      confirmSignOut = false;
    }
  });

  // An install shows its dialog whether or not this window asked for it.
  const updateOpen = $derived(
    app.update.install !== null ||
      (askUpdate && app.update.available !== null && updateInApp(app.update.available.how)),
  );
  // The notice went away while the dialog was asking: it must not come
  // back by itself with the next one.
  $effect(() => {
    if (!updateOpen) askUpdate = false;
  });

  async function signOut() {
    signingOut = true;
    await app.signOut();
    signingOut = false;
    confirmSignOut = false;
  }

  const settingsServer = $derived(app.servers.find((s) => s.name === serverSettings) ?? null);
</script>

<div
  class="app"
  inert={adding !== null ||
    settingsOpen ||
    logsFor !== null ||
    serverSettings !== null ||
    confirmSignOut ||
    updateOpen}
>
  {#if app.loaded && !failed}
    <AppBar
      onsettings={() => (settingsOpen = true)}
      onsignout={() => (confirmSignOut = true)}
      onupdate={() => (askUpdate = true)}
    />
  {/if}
  <div class="content">
    {#each app.banners as b (b)}
      <div class="banner" role="alert">
        <span class="selectable">{b}</span>
        <button class="btn quiet small" type="button" onclick={() => app.dismissBanner(b)}>Dismiss</button>
      </div>
    {/each}
    {#if failed}
      <div class="center"><p class="error-text">mcpwarp couldn't start its window: {failed}</p></div>
    {:else if !app.loaded}
      <div class="center"></div>
    {:else if app.needsSignIn}
      <SignIn />
    {:else if app.servers.length === 0}
      <EmptyState
        onadd={() => (adding = "form")}
        onpackage={() => (adding = "package")}
        oncommand={() => (adding = "command")}
      />
    {:else}
      <main class="list" in:fade={{ duration: 140 }}>
        <header class="top">
          <div>
            <h1>Servers</h1>
            <p class="sub">Each one gets its own public address while mcpwarp is running.</p>
          </div>
          <button class="btn primary" type="button" onclick={() => (adding = "choose")}>Add server</button>
        </header>
        <ul>
          {#each app.servers as s (s.name)}
            <ServerRow
              server={s}
              onlogs={(n, el) => {
                logsReturn = el;
                logsFor = n;
              }}
              onsettings={(n) => (serverSettings = n)}
            />
          {/each}
        </ul>
      </main>
    {/if}

    {#if app.notice}
      <div class="notice" role="status" transition:fade={{ duration: 140 }}>
        <span>{app.notice}</span>
        <button class="btn quiet small" type="button" onclick={() => (app.notice = null)}>Dismiss</button>
      </div>
    {/if}
  </div>
  {#if app.loaded && !failed}
    <TrafficFooter />
  {/if}
</div>

<!-- The tray's Settings… can open over any of these; they keep their input. -->
<div inert={settingsOpen}>
  {#if adding}
    <AddServerSheet start={adding} onclose={() => (adding = null)} />
  {/if}
  {#if logsFor}
    <LogsDrawer name={logsFor} returnFocus={logsReturn} onclose={() => (logsFor = null)} />
  {/if}
  {#if settingsServer}
    <ServerSettingsSheet server={settingsServer} onclose={() => (serverSettings = null)} />
  {/if}
  {#if confirmSignOut}
    <Sheet
      title={LABELS.signOutTitle}
      centered
      describedby="signout-message"
      width={400}
      onclose={() => {
        if (!signingOut) confirmSignOut = false;
      }}
    >
      <p id="signout-message" class="confirm-body">{LABELS.signOutMessage}</p>
      {#snippet footer()}
        <button class="btn" type="button" disabled={signingOut} onclick={() => (confirmSignOut = false)}>
          {LABELS.cancel}
        </button>
        <button class="btn danger" type="button" disabled={signingOut} onclick={signOut}>{LABELS.signOut}</button>
      {/snippet}
    </Sheet>
  {/if}
  {#if updateOpen}
    <UpdateDialog onclose={() => (askUpdate = false)} />
  {/if}
</div>
{#if settingsOpen}
  <SettingsSheet onclose={() => (settingsOpen = false)} />
{/if}

<style>
  .confirm-body {
    font-size: 13px;
    line-height: 1.5;
    color: var(--ink-2);
  }
  .app {
    height: 100vh;
    display: flex;
    flex-direction: column;
  }
  .content {
    position: relative;
    flex: 1;
    min-height: 0;
    overflow: auto;
  }
  .center {
    height: 100%;
    display: grid;
    place-items: center;
  }
  .list {
    max-width: 820px;
    margin: 0 auto;
    padding: 32px 32px 40px;
  }
  .top {
    display: flex;
    align-items: flex-end;
    justify-content: space-between;
    gap: 16px;
    margin-bottom: 20px;
  }
  h1 {
    font-size: 24px;
  }
  .sub {
    color: var(--muted);
    font-size: 13px;
    margin-top: 2px;
  }
  ul {
    list-style: none;
    margin: 0;
    padding: 0;
    display: grid;
    gap: 10px;
  }
  .banner {
    display: flex;
    align-items: center;
    gap: 12px;
    width: min(756px, calc(100% - 64px));
    margin: 16px auto 0;
    padding: 8px 8px 8px 14px;
    border-radius: var(--r-md);
    background: var(--bad-soft);
    color: var(--ink);
    font-size: 13px;
  }
  .banner span {
    margin-right: auto;
    word-break: break-word;
  }
  .notice {
    position: sticky;
    bottom: 12px;
    margin: 0 auto;
    width: fit-content;
    max-width: calc(100% - 48px);
    display: flex;
    align-items: center;
    gap: 12px;
    padding: 8px 8px 8px 14px;
    border-radius: var(--r-md);
    background: var(--ink);
    color: var(--paper);
    box-shadow: var(--shadow-pop);
    font-size: 13px;
  }
  .notice :global(.btn.quiet) {
    color: var(--paper);
  }
  .notice :global(.btn.quiet:hover) {
    background: color-mix(in srgb, var(--paper) 15%, transparent);
  }
</style>
