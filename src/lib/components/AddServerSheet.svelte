<script lang="ts">
  import { api, errorText, type ProbeResult } from "$lib/api";
  import { chooseUrl, replyText, type Found } from "$lib/addserver";
  import { normalizeLocalUrl, suggestName, validateName } from "$lib/normalize";
  import { ProgramFlow } from "$lib/program.svelte";
  import { app } from "$lib/state.svelte";
  import { tick } from "svelte";
  import CommandForm from "./CommandForm.svelte";
  import PackageForm from "./PackageForm.svelte";
  import ProgramReview from "./ProgramReview.svelte";
  import Sheet from "./Sheet.svelte";
  import SourceCards from "./SourceCards.svelte";

  let { start, onclose }: { start: "choose" | "form" | "command" | "package"; onclose: () => void } = $props();

  // Opened straight on the form when the choice was already made elsewhere;
  // then there is no chooser to go back to.
  // svelte-ignore state_referenced_locally
  const hasChooser = start === "choose";
  // svelte-ignore state_referenced_locally
  let step = $state(start);
  let chooser = $state<HTMLElement>();
  let addressField = $state<HTMLInputElement>();

  // Each step change moves focus to that step's first control.
  $effect(() => {
    if (step === "choose") chooser?.querySelector("button")?.focus();
    else if (step === "form") addressField?.focus();
  });

  const program = new ProgramFlow();
  let programCanContinue = $state(false);
  let programReview = $state<ReturnType<typeof ProgramReview>>();
  let programBack = $state<HTMLButtonElement>();

  // Not on "Run and add": a second Enter must not start the program.
  $effect(() => {
    if (program.check) programBack?.focus();
  });

  // At the end "More below" goes away, maybe with the focus on it.
  $effect(() => {
    if (program.seen && document.activeElement === document.body) programBack?.focus();
  });

  async function addProgram() {
    if (await program.add()) onclose();
  }

  function toChooser() {
    program.error = null;
    step = "choose";
  }

  // Not while adding: its error would be lost, and its end would close the
  // next sheet.
  function close() {
    if (!saving && !packageAdding && !(program.check && program.busy)) onclose();
  }

  let packageForm = $state<ReturnType<typeof PackageForm>>();
  let packageCanTest = $state(false);
  let packageCanAdd = $state(false);
  let packageBusy = $state(false);
  let packagePassed = $state(false);
  let packageAdding = $state(false);
  let packageOfferAnyway = $state(false);
  let packageOfferWeb = $state(false);

  let address = $state("");
  let showPath = $state(false);
  let pathEdited = $state(false);
  let pathField = $state("");
  let name = $state("");
  let nameTouched = $state(false);
  let probe = $state<ProbeResult | null>(null);
  let probedKey = $state<string | null>(null);
  let found = $state<Found | null>(null);
  let probing = $state(false);
  let finding = $state(false);
  let saving = $state(false);
  let saveError = $state<string | null>(null);

  const norm = $derived(address.trim() ? normalizeLocalUrl(address) : null);
  const addressHasPath = $derived(norm?.ok === true && norm.pathExplicit);
  const choice = $derived(chooseUrl(norm, pathEdited, pathField, found));
  const discover = $derived(choice?.mode === "discover");
  const url = $derived(choice?.probeUrl ?? null);
  const saveUrl = $derived(choice?.saveUrl ?? null);
  const foundUrl = $derived(discover && found?.base === url ? found.url : null);
  const probeKey = $derived(url ? `${choice?.mode} ${url}` : null);
  const nameError = $derived(validateName(name, app.serverNames));
  const showNameError = $derived(nameTouched || name.length > 0);
  const probeIsCurrent = $derived(probe !== null && probedKey === probeKey);
  const canSave = $derived(saveUrl !== null && nameError === null && !saving && !probing);

  // Keep the suggested name in step with the address until the user edits it.
  $effect(() => {
    if (!nameTouched && url) name = uniqueName(suggestName(url));
  });

  // A path typed into the address replaces the Path field, and the other way
  // round once it is gone again.
  let lastAddressHasPath = false;
  $effect(() => {
    if (addressHasPath === lastAddressHasPath) return;
    lastAddressHasPath = addressHasPath;
    pathEdited = false;
    showPath = false;
    pathField = "";
  });

  // The Path field shows the current path until it is edited or cleared.
  $effect(() => {
    if (showPath && !pathEdited && pathField.trim() !== "" && saveUrl) {
      pathField = new URL(saveUrl).pathname;
    }
  });

  function revealPath() {
    if (saveUrl) pathField = new URL(saveUrl).pathname;
    showPath = true;
  }

  function pathInput() {
    // An empty field means "no path": back to looking at /mcp, then /.
    pathEdited = pathField.trim() !== "";
  }

  function uniqueName(base: string): string {
    if (!base || !app.serverNames.includes(base)) return base;
    for (let i = 2; i < 100; i++) {
      const n = `${base.slice(0, 27)}-${i}`;
      if (!app.serverNames.includes(n)) return n;
    }
    return base;
  }

  async function test() {
    if (!url || !probeKey) return;
    probing = true;
    const target = url;
    const key = probeKey;
    try {
      if (discover) {
        const d = await api.serverDiscoverHttp(address.trim());
        probe = d.result;
        if (d.result.result === "ok") found = { base: target, url: d.url };
      } else {
        probe = await api.serverProbeHttp(target);
      }
    } catch (e) {
      probe = { result: "unreachable", detail: errorText(e) };
    }
    probedKey = key;
    probing = false;
  }

  async function save(e: SubmitEvent) {
    e.preventDefault();
    if (!canSave || !saveUrl || !url) return;
    saving = true;
    saveError = null;
    let target = saveUrl;
    try {
      if (discover && !(probeIsCurrent && probe?.result === "ok")) {
        // Not found yet: look first, so what's saved is where it answers.
        const key = probeKey;
        finding = true;
        await test();
        finding = false;
        if (probeKey !== key || !saveUrl) return;
        target = saveUrl;
      }
      await api.serverAdd(name, { type: "http", url: target });
      onclose();
    } catch (err) {
      saveError = errorText(err);
      saving = false;
      await tick();
      addressField?.focus();
    } finally {
      finding = false;
      saving = false;
    }
  }
</script>

{#snippet formFooter()}
  <span class="warn">
    {#if finding}
      Looking for your server…
    {:else if url && !probeIsCurrent && discover}
      Not tested yet. mcpwarp will look for it when you add it.
    {:else if url && !probeIsCurrent}
      Not tested yet. You can still save it.
    {:else if probeIsCurrent && probe?.result !== "ok"}
      The test failed. mcpwarp keeps trying once it's saved.
    {/if}
  </span>
  <button class="btn quiet" type="button" disabled={saving} onclick={close}>Cancel</button>
  <button class="btn primary" type="submit" form="add-server" disabled={!canSave}>
    {finding ? "Looking…" : saving ? "Adding…" : "Add server"}
  </button>
{/snippet}

{#snippet commandFooter()}
  {#if program.check}
    {#if !program.seen}
      <button class="btn more" type="button" onclick={() => programReview?.more()}>More below ↓</button>
    {/if}
    <!-- Enter still held down from the form isn't meant for Back either. -->
    <button
      class="btn quiet"
      type="button"
      disabled={program.busy}
      bind:this={programBack}
      onkeydown={(e) => e.repeat && e.preventDefault()}
      onclick={() => program.back()}>Back</button
    >
    <button class="btn primary" type="button" disabled={!program.canAdd} onclick={addProgram}>
      {program.busy ? "Adding…" : "Run and add"}
    </button>
  {:else}
    <button class="btn quiet" type="button" disabled={program.held} onclick={onclose}>Cancel</button>
    <button class="btn primary" type="submit" form="add-command" disabled={!programCanContinue || program.held}>
      {program.busy ? "Checking…" : "Continue"}
    </button>
  {/if}
{/snippet}

{#snippet packageFooter()}
  <span class="warn">
    {#if packageOfferAnyway}
      mcpwarp will keep trying to start it after you add it.
    {:else if !packageBusy && !packagePassed}
      mcpwarp installs and tests it before adding it.
    {/if}
  </span>
  {#if packageBusy}
    <button class="btn quiet" type="button" disabled={packageAdding} onclick={() => packageForm?.cancel()}>Stop</button>
  {:else}
    <button class="btn quiet" type="button" onclick={onclose}>Cancel</button>
  {/if}
  {#if packageOfferAnyway}
    <button class="btn" type="button" disabled={!packageCanAdd} onclick={() => packageForm?.addAnyway()}>
      Add anyway
    </button>
  {:else}
    <button class="btn quiet" type="button" disabled={!packageCanTest} onclick={() => packageForm?.test()}>
      Test only
    </button>
    <button
      class="btn"
      class:primary={!packageOfferWeb}
      type="button"
      disabled={!packageCanAdd}
      onclick={() => packageForm?.add()}
    >
      {packageAdding ? "Adding…" : "Add server"}
    </button>
  {/if}
{/snippet}

<Sheet
  title={step === "choose"
    ? "Add a server"
    : step === "command"
      ? program.check
        ? "Run this program?"
        : "Program on this computer"
      : step === "package"
        ? "From a package"
        : "Already running"}
  width={step === "choose" ? 640 : step === "command" || step === "package" ? 560 : 520}
  onback={step !== "choose" && hasChooser && !program.check ? toChooser : undefined}
  backDisabled={saving || program.busy || packageBusy}
  describedby={program.check ? "program-warning" : undefined}
  scrimCloses={!program.check && !program.held}
  footer={step === "form"
    ? formFooter
    : step === "command"
      ? commandFooter
      : step === "package"
        ? packageFooter
        : undefined}
  onclose={close}
>
  {#if step === "choose"}
    <div bind:this={chooser}>
      <SourceCards
        onlocal={() => (step = "form")}
        onpackage={() => (step = "package")}
        oncommand={() => (step = "command")}
      />
    </div>
  {:else if step === "command"}
    <CommandForm {program} bind:canContinue={programCanContinue} />
    {#if program.check}
      <ProgramReview
        bind:this={programReview}
        check={program.check}
        env={program.request?.target.env ?? {}}
        bind:seen={program.seen}
      />
    {/if}
  {:else if step === "package"}
    <PackageForm
      bind:this={packageForm}
      {onclose}
      bind:canTest={packageCanTest}
      bind:canAdd={packageCanAdd}
      bind:busy={packageBusy}
      bind:passed={packagePassed}
      bind:adding={packageAdding}
      bind:offerAnyway={packageOfferAnyway}
      bind:offerWeb={packageOfferWeb}
    />
  {:else}
    <form id="add-server" class="form" onsubmit={save}>
      <div class="field">
        <label for="addr">Port or address</label>
        <!-- svelte-ignore a11y_autofocus -->
        <input
          id="addr"
          class="input mono"
          placeholder="3000  or  http://localhost:3000/mcp"
          spellcheck="false"
          autocomplete="off"
          autofocus
          disabled={saving}
          bind:this={addressField}
          bind:value={address}
          aria-invalid={norm && !norm.ok ? "true" : undefined}
        />
        {#if norm && !norm.ok}
          <p class="error-text">{norm.error}</p>
        {:else if norm?.ok}
          <p class="hint">
            mcpwarp will forward to <span class="mono resolved selectable">{saveUrl}</span>
            {#if !showPath && !addressHasPath}
              <button class="link change-path" type="button" disabled={saving} onclick={revealPath}>Change path</button>
            {/if}
            {#if norm.note && !pathEdited}<br />{norm.note}{/if}
          </p>
        {:else}
          <p class="hint">The port your server prints when it starts is enough. mcpwarp adds the rest.</p>
        {/if}
      </div>

      {#if showPath && norm?.ok && !addressHasPath}
        <div class="field">
          <label for="path">Path</label>
          <input
            id="path"
            class="input mono"
            placeholder="/mcp"
            spellcheck="false"
            autocomplete="off"
            disabled={saving}
            bind:value={pathField}
            oninput={pathInput}
          />
        </div>
      {/if}

      <div class="probe">
        <button class="btn" type="button" disabled={!url || probing || saving} onclick={test}>
          {probing ? "Testing…" : "Test connection"}
        </button>
        {#if probing}
          <span class="hint">Asking the server to say hello…</span>
        {:else if probe && probeIsCurrent}
          {#if probe.result === "ok" && foundUrl}
            <span class="verdict ok"
              ><span class="dot ok"></span>Found it at <span class="mono selectable">{foundUrl}</span></span
            >
          {:else if probe.result === "ok"}
            <span class="verdict ok"><span class="dot ok"></span>Speaks MCP</span>
            {#if probe.name}
              <span class="hint">{probe.name}{probe.version ? ` ${probe.version}` : ""}</span>
            {/if}
          {:else if probe.result === "not_mcp"}
            <span class="verdict bad"><span class="dot bad"></span>Something answered, but not as an MCP server</span>
          {:else if probe.result === "unreachable"}
            <span class="verdict bad"><span class="dot bad"></span>Nothing is answering there</span>
          {:else}
            <span class="verdict bad"><span class="dot bad"></span>That address won't work</span>
          {/if}
        {/if}
      </div>
      {#if probe && probeIsCurrent && probe.result !== "ok" && !probing}
        <p class="probe-detail">
          {#if probe.result === "unreachable"}
            Is the server running? Check the port, then test again.
          {:else if probe.result === "not_mcp" && discover}
            {replyText(probe.status)} mcpwarp looked at /mcp and at /. Use Change path if your server lives
            somewhere else.
          {:else if probe.result === "not_mcp"}
            {replyText(probe.status)} Check the path; many servers use /mcp.
          {/if}
          {#if !(probe.result === "not_mcp" && probe.detail === `HTTP ${probe.status}`)}
            <span class="mono selectable">{probe.detail}</span>
          {/if}
        </p>
      {/if}

      <div class="field">
        <label for="name">Name</label>
        <input
          id="name"
          class="input mono"
          spellcheck="false"
          autocomplete="off"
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
  {/if}
</Sheet>

<style>
  .form {
    display: grid;
    gap: 18px;
  }
  .resolved {
    color: var(--ink);
    font-size: 12px;
  }
  .change-path {
    margin-left: 6px;
    font-size: 12px;
  }
  .probe {
    display: flex;
    align-items: center;
    gap: 12px;
    min-height: 30px;
    flex-wrap: wrap;
  }
  .verdict {
    display: inline-flex;
    align-items: center;
    gap: 7px;
    font-weight: 600;
  }
  .verdict.ok {
    color: var(--ok);
  }
  .verdict.bad {
    color: var(--bad);
  }
  .probe-detail {
    margin-top: -8px;
    font-size: 12px;
    color: var(--ink-2);
    display: grid;
    gap: 4px;
  }
  .probe-detail .mono {
    font-size: 11px;
    color: var(--muted);
    word-break: break-word;
  }
  .save-error {
    padding: 10px 12px;
    border-radius: var(--r-sm);
    background: var(--bad-soft);
    color: var(--bad);
    font-size: 13px;
  }
  .more {
    margin-right: auto;
  }
  .warn {
    margin-right: auto;
    font-size: 12px;
    color: var(--muted);
  }
</style>
