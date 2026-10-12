<script lang="ts">
  // The developer-only "Custom command" form. The sheet owns the footer;
  // this submits as form `add-command`.
  import { api, errorText, type RuntimesStatus } from "$lib/api";
  import { commandParts, envMap, envProblem, suggestCommandName, type EnvRow } from "$lib/command";
  import { validateName } from "$lib/normalize";
  import { commandHint } from "$lib/runtimes";
  import { app } from "$lib/state.svelte";
  import { fieldsProblem, toTransport, type TransportFields } from "$lib/transport";
  import { tick } from "svelte";
  import EnvRows from "./EnvRows.svelte";
  import ModeFields from "./ModeFields.svelte";

  let {
    onclose,
    canSave = $bindable(false),
    saving = $bindable(false),
  }: { onclose: () => void; canSave?: boolean; saving?: boolean } = $props();

  let command = $state("");
  let argsText = $state("");
  let rows = $state<EnvRow[]>([]);
  let name = $state("");
  let nameTouched = $state(false);
  let saveError = $state<string | null>(null);
  let commandField = $state<HTMLInputElement>();
  let runtimes = $state<RuntimesStatus | null>(null);
  let mode = $state<TransportFields>({ mode: "stdio", port: "", path: "" });
  let moreOpen = $state(false);

  $effect(() => {
    api
      .runtimesStatus()
      .then((r) => (runtimes = r))
      .catch(() => (runtimes = null));
  });

  const parts = $derived(commandParts(command, argsText));
  const envError = $derived(envProblem(rows));
  const nameError = $derived(validateName(name, app.serverNames));
  const showNameError = $derived(nameTouched || name.length > 0);

  const modeError = $derived(fieldsProblem(mode));

  $effect(() => {
    canSave = parts.command !== "" && envError === null && nameError === null && modeError === null && !saving;
  });

  // Keep the suggested name in step with the command until the user edits it.
  $effect(() => {
    if (!nameTouched) name = uniqueName(suggestCommandName(parts.command, parts.args));
  });

  function uniqueName(base: string): string {
    if (!base || !app.serverNames.includes(base)) return base;
    for (let i = 2; i < 100; i++) {
      const n = `${base.slice(0, 27)}-${i}`;
      if (!app.serverNames.includes(n)) return n;
    }
    return base;
  }

  async function save(e: SubmitEvent) {
    e.preventDefault();
    if (!canSave || saving) return;
    saving = true;
    saveError = null;
    try {
      await api.serverAdd(name, {
        type: "stdio",
        command: parts.command,
        args: parts.args,
        env: envMap(rows),
        transport: toTransport(mode),
      });
      onclose();
    } catch (err) {
      saveError = errorText(err);
      await tick();
      commandField?.focus();
    } finally {
      saving = false;
    }
  }
</script>

<form id="add-command" class="form" onsubmit={save}>
  <div class="field">
    <label for="cmd">Command</label>
    <!-- svelte-ignore a11y_autofocus -->
    <input
      id="cmd"
      class="input mono"
      placeholder="npx -y @modelcontextprotocol/server-everything"
      spellcheck="false"
      autocomplete="off"
      autofocus
      disabled={saving}
      bind:this={commandField}
      bind:value={command}
    />
    <p class="hint">Runs exactly this on your computer, as you. {commandHint(runtimes)}</p>
  </div>

  <div class="field">
    <label for="args">More arguments</label>
    <textarea
      id="args"
      class="input mono"
      rows="3"
      placeholder="one per line"
      spellcheck="false"
      disabled={saving}
      bind:value={argsText}
    ></textarea>
    <p class="hint">Optional. Each line is passed as one argument, spaces and all. Don't put keys here; use Settings.</p>
  </div>

  <EnvRows
    bind:rows
    disabled={saving}
    hint="Keys and tokens it reads from its environment, like GITHUB_TOKEN. Kept in your system keychain."
  />

  <div class="more">
    <button class="link" type="button" aria-expanded={moreOpen} onclick={() => (moreOpen = !moreOpen)}>
      {moreOpen ? "Fewer options" : "More options"}
    </button>
    {#if moreOpen}<ModeFields bind:fields={mode} disabled={saving} />{/if}
  </div>

  <div class="field">
    <label for="cmd-name">Name</label>
    <input
      id="cmd-name"
      class="input mono"
      spellcheck="false"
      autocomplete="off"
      maxlength="40"
      disabled={saving}
      bind:value={name}
      oninput={() => (nameTouched = true)}
      onblur={() => (nameTouched = true)}
      aria-invalid={showNameError && nameError ? "true" : undefined}
    />
    {#if showNameError && nameError}
      <p class="error-text">{nameError}</p>
    {:else}
      <p class="hint">Part of the public address. Lowercase letters, numbers and hyphens.</p>
    {/if}
  </div>

  {#if saveError}
    <p class="save-error">{saveError}</p>
  {/if}
</form>

<style>
  .form {
    display: grid;
    gap: 18px;
  }
  textarea {
    height: auto;
    padding: 6px 10px;
    resize: vertical;
    min-height: 64px;
  }
  .more {
    display: grid;
    gap: 14px;
  }
  .save-error {
    padding: 10px 12px;
    border-radius: var(--r-sm);
    background: var(--bad-soft);
    color: var(--bad);
    font-size: 13px;
  }
</style>
