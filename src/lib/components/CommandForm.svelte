<script lang="ts">
  // The "Program on this computer" form. Hidden, with its values kept, while
  // the sheet asks to confirm. The sheet owns the footer; the form submits as
  // `add-command`.
  import { api, errorText, type RuntimesStatus } from "$lib/api";
  import {
    batchFolder,
    commandParts,
    envMap,
    envProblem,
    isSetup,
    placeholderProblem,
    programFill,
    quoteWord,
    readSetup,
    suggestCommandName,
    type EnvRow,
  } from "$lib/command";
  import { slugify, validateName } from "$lib/normalize";
  import { commandHint } from "$lib/runtimes";
  import type { ProgramFlow } from "$lib/program.svelte";
  import type { SnippetServer } from "$lib/snippet";
  import { app } from "$lib/state.svelte";
  import { fieldsProblem, toTransport, type TransportFields } from "$lib/transport";
  import { tick } from "svelte";
  import EnvRows from "./EnvRows.svelte";
  import ModeFields from "./ModeFields.svelte";

  let { program, canContinue = $bindable(false) }: { program: ProgramFlow; canContinue?: boolean } = $props();

  let command = $state("");
  let argsText = $state("");
  let rows = $state<EnvRow[]>([]);
  let cwd = $state("");
  /** The folder a chosen file or a setup put in: it goes with that program. */
  let filledCwd = "";
  let name = $state("");
  let nameTouched = $state(false);
  /** The name a pasted setup gave the program it filled in. */
  let named = $state<{ command: string; name: string } | null>(null);
  /** A pasted setup's servers, while one is to be picked. */
  let servers = $state.raw<SnippetServer[]>([]);
  let choosing = $state(false);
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

  // At first, and back from the confirmation.
  $effect(() => commandField?.focus());

  const busy = $derived(program.busy);
  const windows = $derived(app.presence.platform === "windows");
  const parts = $derived(commandParts(command, argsText));
  const envError = $derived(envProblem(rows));
  const nameError = $derived(validateName(name, app.serverNames));
  const showNameError = $derived(nameTouched || name.length > 0);

  const modeError = $derived(fieldsProblem(mode));

  // An empty command can be submitted: the form then says what it needs.
  $effect(() => {
    canContinue =
      envError === null && modeError === null && (nameError === null || parts.command === "") && !busy && !choosing;
  });

  // Keep the suggested name in step with the command until the user edits it.
  $effect(() => {
    if (nameTouched) return;
    const given = named?.command === command ? slugify(named.name) : "";
    name = uniqueName(given || suggestCommandName(parts.command, parts.args));
  });

  function uniqueName(base: string): string {
    if (!base || !app.serverNames.includes(base)) return base;
    for (let i = 2; i < 100; i++) {
      const n = `${base.slice(0, 27)}-${i}`;
      if (!app.serverNames.includes(n)) return n;
    }
    return base;
  }

  async function focusCommand() {
    await tick();
    commandField?.focus();
  }

  function fillFolder(folder: string) {
    if (folder) moreOpen = true;
    if (folder || cwd === filledCwd) cwd = folder;
    filledCwd = folder;
  }

  async function choose() {
    choosing = true;
    try {
      const picked = await api.programPick();
      if (!picked) return;
      servers = [];
      if ("app" in picked) {
        program.error = `mcpwarp can't tell which program inside ${picked.app} is the MCP server. Enter the path from its instructions.`;
        return;
      }
      program.error = null;
      command = quoteWord(picked.path);
      fillFolder(batchFolder(picked.path) ?? "");
    } catch (err) {
      program.error = errorText(err);
    } finally {
      choosing = false;
      await focusCommand();
    }
  }

  function paste(e: ClipboardEvent) {
    const text = e.clipboardData?.getData("text/plain") ?? "";
    if (!isSetup(text)) return;
    e.preventDefault();
    useSetup(text);
  }

  function useSetup(text: string) {
    const setup = readSetup(text);
    servers = [];
    program.error = "error" in setup ? setup.error : null;
    if ("error" in setup) return;
    if (setup.servers.length === 1) fill(setup.servers[0]);
    else servers = setup.servers;
  }

  function fill(server: SnippetServer) {
    const f = programFill(server);
    if ("error" in f) {
      program.error = f.error;
      return;
    }
    program.error = null;
    servers = [];
    command = f.command;
    argsText = f.argsText;
    rows = f.rows;
    fillFolder(f.cwd);
    named = f.name === null ? null : { command: f.command, name: f.name };
    void focusCommand();
  }

  async function review(e: SubmitEvent) {
    e.preventDefault();
    if (!canContinue) return;
    if (isSetup(command)) {
      useSetup(command);
      return;
    }
    const placeholder = placeholderProblem(parts.args, envMap(rows));
    if (parts.command === "") program.error = "Enter a command or choose a program.";
    else if (placeholder !== null) program.error = placeholder;
    else {
      await program.review(name, {
        type: "stdio",
        command: parts.command,
        args: parts.args,
        env: envMap(rows),
        cwd: cwd.trim() || undefined,
        transport: toTransport(mode),
      });
    }
    if (program.error !== null) await focusCommand();
  }
</script>

{#if !program.check}
  <form id="add-command" class="form" onsubmit={review}>
    <div class="field">
      <label for="cmd">Program or command</label>
      <div class="program">
        <!-- svelte-ignore a11y_autofocus -->
        <input
          id="cmd"
          class="input mono"
          placeholder={windows ? "C:\\path\\to\\program.exe" : "/path/to/program"}
          spellcheck="false"
          autocomplete="off"
          autofocus
          disabled={busy}
          bind:this={commandField}
          bind:value={command}
          oninput={() => {
            program.error = null;
            servers = [];
          }}
          onpaste={paste}
          aria-invalid={program.error ? "true" : undefined}
        />
        <button class="btn" type="button" disabled={busy || choosing} onclick={choose}>Choose…</button>
      </div>
      {#if program.error}
        <p class="error-text" role="alert">{program.error}</p>
      {:else if servers.length === 0}
        <p class="hint">
          Choose the program, type its command, or paste the JSON setup from its instructions. Put quotes around a path
          with spaces.
        </p>
      {/if}
      {#if servers.length > 0}
        <div class="servers" role="group" aria-labelledby="cmd-servers">
          <p id="cmd-servers">This setup has several servers. Which one do you want to add?</p>
          {#each servers as s (s.name)}
            <button class="btn small" type="button" disabled={busy} onclick={() => fill(s)}>{s.name}</button>
          {/each}
        </div>
      {/if}
    </div>

    <div class="field">
      <label for="args">More arguments</label>
      <textarea
        id="args"
        class="input mono"
        rows="3"
        placeholder="one per line"
        spellcheck="false"
        disabled={busy}
        bind:value={argsText}
      ></textarea>
      <p class="hint">
        Optional, one per line. Put keys and tokens below if the program can read them there. If it only takes a key as
        an argument, you can put it here, but mcpwarp saves it as plain text and other programs on this computer can see
        it.
      </p>
    </div>

    <EnvRows
      bind:rows
      disabled={busy}
      label="Keys and tokens"
      hint="Settings it reads by name, like GITHUB_TOKEN. Kept in your system keychain."
    />

    <div class="more">
      <button class="link" type="button" aria-expanded={moreOpen} onclick={() => (moreOpen = !moreOpen)}>
        {moreOpen ? "Fewer options" : "More options"}
      </button>
      {#if moreOpen}
        <p class="hint">{commandHint(runtimes, app.presence.platform)}</p>
        <div class="field">
          <label for="cmd-cwd">Folder it starts in</label>
          <input
            id="cmd-cwd"
            class="input mono"
            placeholder="mcpwarp's own folder for this server"
            spellcheck="false"
            autocomplete="off"
            disabled={busy}
            bind:value={cwd}
          />
          <p class="hint">Optional. Use the full path.</p>
        </div>
        <ModeFields bind:fields={mode} disabled={busy} />
      {/if}
    </div>

    <div class="field">
      <label for="cmd-name">Name</label>
      <input
        id="cmd-name"
        class="input mono"
        spellcheck="false"
        autocomplete="off"
        disabled={busy}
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
  </form>
{/if}

<style>
  .form {
    display: grid;
    gap: 18px;
  }
  .program {
    display: flex;
    align-items: center;
    gap: 8px;
  }
  .program .btn {
    flex: none;
  }
  .error-text {
    overflow-wrap: anywhere;
  }
  .servers {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
  }
  .servers p {
    flex-basis: 100%;
    font-size: 13px;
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
</style>
