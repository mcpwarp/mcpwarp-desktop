<script lang="ts">
  import { disable, enable, isEnabled } from "@tauri-apps/plugin-autostart";
  import { api, errorText, type RuntimesStatus, type UrlEdit, type UrlSet } from "$lib/api";
  import { runtimesLine } from "$lib/runtimes";
  import { app } from "$lib/state.svelte";
  import Sheet from "./Sheet.svelte";

  let { onclose }: { onclose: () => void } = $props();

  let launchAtLogin = $state<boolean | null>(null);
  let launchError = $state<string | null>(null);
  let confirmAwake = $state(false);
  let savingAwake = $state(false);
  let awakeInput: HTMLInputElement | undefined = $state();

  const initial: UrlSet = {
    auth_url: app.settings?.auth_url ?? "",
    connect_url: app.settings?.connect_url ?? "",
    web_url: app.settings?.web_url ?? "",
  };
  let urls = $state<UrlSet>({ ...initial });
  let savingUrls = $state(false);
  let urlMessage = $state<{ ok: boolean; text: string } | null>(null);

  /** Set by an `MCPWARP_*` environment variable: shown, never saved. */
  const pinned = (k: keyof UrlSet) => app.settings?.env_overrides.includes(k) ?? false;
  const editable = $derived(
    (["auth_url", "connect_url", "web_url"] as const).filter((k) => !pinned(k)),
  );
  const dirty = $derived(editable.some((k) => urls[k] !== app.settings?.[k]));
  const isDefault = $derived(
    !!app.settings &&
      app.settings.auth_url === app.settings.defaults.auth_url &&
      app.settings.connect_url === app.settings.defaults.connect_url &&
      app.settings.web_url === app.settings.defaults.web_url,
  );

  let runtimes = $state<RuntimesStatus | null>(null);
  let runtimesFailed = $state(false);
  const runtimesText = $derived(runtimesFailed ? "unknown" : runtimesLine(runtimes));

  $effect(() => {
    isEnabled()
      .then((v) => (launchAtLogin = v))
      .catch(() => (launchAtLogin = false));
  });

  $effect(() => {
    api
      .runtimesStatus()
      .then((r) => (runtimes = r))
      .catch(() => (runtimesFailed = true));
  });

  async function setLaunch(on: boolean) {
    launchError = null;
    try {
      if (on) await enable();
      else await disable();
      launchAtLogin = await isEnabled();
    } catch (e) {
      launchError = `Couldn't change this: ${errorText(e)}`;
    }
  }

  // Turning it on asks first; the switch flips once confirmed.
  function onAwakeChange(e: Event & { currentTarget: HTMLInputElement }) {
    if (e.currentTarget.checked) {
      e.currentTarget.checked = false;
      confirmAwake = true;
    } else {
      setAwake(false);
    }
  }

  async function setAwake(on: boolean) {
    confirmAwake = false;
    savingAwake = true;
    await app.setKeepAwake(on);
    savingAwake = false;
    // The click already moved the box; a failed save leaves the value as
    // it was, which Svelte won't re-apply.
    if (awakeInput) awakeInput.checked = app.keepAwake.enabled;
  }

  async function applyUrls(next: UrlSet | null) {
    savingUrls = true;
    urlMessage = null;
    let edit: UrlEdit | null = null;
    if (next) {
      edit = {};
      for (const k of editable) edit[k] = next[k];
    }
    try {
      app.settings = await api.settingsSet(edit);
      urls = {
        auth_url: app.settings.auth_url,
        connect_url: app.settings.connect_url,
        web_url: app.settings.web_url,
      };
      urlMessage = { ok: true, text: "Saved. mcpwarp reconnected with these addresses." };
      await app.resync();
    } catch (e) {
      urlMessage = { ok: false, text: errorText(e) };
    } finally {
      savingUrls = false;
    }
  }

  const fields: { key: keyof UrlSet; label: string }[] = [
    { key: "connect_url", label: "Tunnel" },
    { key: "auth_url", label: "Sign-in" },
    { key: "web_url", label: "Dashboard" },
  ];
</script>

<Sheet title="Settings" {onclose} width={540}>
  <div class="sections" inert={confirmAwake}>
    <section>
      <h3>Account</h3>
      <div class="line">
        {#if app.auth.state === "signed_in"}
          <div class="who">
            <span class="account selectable">
              {app.auth.account ?? (app.auth.method === "access_token" ? "Access token" : "Signed in")}
            </span>
            <span class="hint">
              {app.auth.method === "access_token" ? "Signed in with an access token" : "Signed in with your browser"}
            </span>
          </div>
          <button class="btn" type="button" onclick={async () => { await app.signOut(); onclose(); }}>
            Sign out
          </button>
        {:else}
          <span class="hint">Not signed in.</span>
        {/if}
      </div>
      <button class="link small" type="button" onclick={() => app.openTarget("dashboard")}>Open dashboard</button>
    </section>

    <section>
      <h3>General</h3>
      <label class="line toggle">
        <span>
          Launch at login
          <span class="hint block">mcpwarp starts in the menu bar and brings your servers online.</span>
        </span>
        <input
          type="checkbox"
          role="switch"
          checked={launchAtLogin ?? false}
          disabled={launchAtLogin === null}
          onchange={(e) => setLaunch(e.currentTarget.checked)}
        />
      </label>
      {#if launchError}<p class="error-text">{launchError}</p>{/if}
      <label class="line toggle">
        <span>
          Keep this computer awake
          <span class="hint block">
            {#if app.keepAwake.enabled && !app.keepAwake.held}
              On, but paused while you're signed out or traffic is stopped.
            {:else}
              Stops idle sleep so your servers keep answering while you're away.
            {/if}
          </span>
        </span>
        <input
          type="checkbox"
          role="switch"
          checked={app.keepAwake.enabled}
          bind:this={awakeInput}
          disabled={savingAwake}
          onchange={onAwakeChange}
        />
      </label>
      <div class="line">
        <span>
          Runtimes
          <span class="hint block">Built-in tools for servers from npm and PyPI.</span>
        </span>
        <span class="hint selectable">{runtimesText}</span>
      </div>
    </section>

    <details>
      <summary>Advanced</summary>
      <p class="hint">
        Addresses mcpwarp connects to. Change these only to use a test environment. Saving reconnects
        at once; a different sign-in address may ask you to sign in again.
      </p>
      <form
        class="urls"
        onsubmit={(e) => {
          e.preventDefault();
          if (dirty) applyUrls(urls);
        }}
      >
        {#each fields as f (f.key)}
          <div class="field">
            <label for="url-{f.key}">{f.label}</label>
            <input
              id="url-{f.key}"
              class="input mono"
              spellcheck="false"
              autocomplete="off"
              readonly={pinned(f.key)}
              bind:value={urls[f.key]}
              placeholder={app.settings?.defaults[f.key]}
            />
            {#if pinned(f.key)}
              <p class="hint">Set by an environment variable. Change it there; saving here leaves it alone.</p>
            {/if}
          </div>
        {/each}
        {#if urlMessage}
          <p class={urlMessage.ok ? "hint" : "error-text"}>{urlMessage.text}</p>
        {/if}
        <div class="url-actions">
          <button
            class="btn quiet"
            type="button"
            disabled={savingUrls || isDefault}
            onclick={() => applyUrls(null)}
          >
            Reset to defaults
          </button>
          <button class="btn primary" type="submit" disabled={!dirty || savingUrls}>
            {savingUrls ? "Reconnecting…" : "Save and reconnect"}
          </button>
        </div>
      </form>
    </details>
  </div>
</Sheet>

{#if confirmAwake}
  <Sheet title="Keep this computer awake?" onclose={() => (confirmAwake = false)} width={440}>
    <p class="confirm-body">
      Your computer will stay awake while mcpwarp is running, so your servers keep answering even when
      you're away. It uses more battery. Closing a laptop lid still puts it to sleep, and the screen can
      still turn off.
    </p>
    {#snippet footer()}
      <button class="btn quiet" type="button" onclick={() => (confirmAwake = false)}>Not now</button>
      <button class="btn primary" type="button" onclick={() => setAwake(true)}>Keep awake</button>
    {/snippet}
  </Sheet>
{/if}

<style>
  .sections {
    display: grid;
    gap: 22px;
  }
  section {
    display: grid;
    gap: 10px;
  }
  h3 {
    font-size: 12px;
    font-family: var(--font-body);
    font-weight: 600;
    color: var(--muted);
    letter-spacing: 0.02em;
  }
  .line {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 16px;
    padding: 12px 14px;
    border-radius: var(--r-md);
    background: color-mix(in srgb, var(--sunken) 55%, var(--surface));
  }
  .who {
    display: grid;
    min-width: 0;
  }
  .account {
    font-weight: 600;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .small {
    font-size: 12px;
    justify-self: start;
  }
  .block {
    display: block;
  }
  .toggle {
    cursor: default;
  }
  input[type="checkbox"][role="switch"] {
    appearance: none;
    flex: none;
    width: 34px;
    height: 20px;
    border-radius: 999px;
    background: var(--line-strong);
    position: relative;
    transition: background 140ms;
    margin: 0;
  }
  input[type="checkbox"][role="switch"]::after {
    content: "";
    position: absolute;
    top: 2px;
    left: 2px;
    width: 16px;
    height: 16px;
    border-radius: 50%;
    background: #fff;
    box-shadow: 0 1px 2px rgb(0 0 0 / 0.25);
    transition: translate 140ms;
  }
  input[type="checkbox"][role="switch"]:checked {
    background: var(--warp);
  }
  input[type="checkbox"][role="switch"]:checked::after {
    translate: 14px 0;
  }
  details {
    border-top: 1px solid var(--line);
    padding-top: 14px;
  }
  summary {
    font-size: 13px;
    font-weight: 600;
    color: var(--ink-2);
    margin-bottom: 10px;
  }
  .urls {
    display: grid;
    gap: 12px;
    margin-top: 12px;
  }
  .url-actions {
    display: flex;
    justify-content: flex-end;
    gap: 8px;
  }
  .confirm-body {
    font-size: 13px;
    line-height: 1.5;
    color: var(--ink-2);
  }
</style>
