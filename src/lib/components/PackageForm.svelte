<script lang="ts">
  // "From a package": one input for a name or a pasted setup snippet (with
  // npm suggestions as you type), the registry, a pinned version, options,
  // settings, a name, the trust warning, and the test panel. The sheet owns
  // the footer and calls `test()`, `add()`, `addAnyway()` and `cancel()`
  // through `bind:this`.
  import {
    api,
    errorText,
    on,
    type PackageInput,
    type PackageLookup,
    type PackageSuggestion,
    type PackageTestResult,
    type ProgressPhase,
    type Registry,
    type Transport,
  } from "$lib/api";
  import { envMap, envProblem, type EnvRow } from "$lib/command";
  import { slugify, validateName } from "$lib/normalize";
  import {
    STEPS,
    canAddAnyway,
    exactVersion,
    listKey,
    lookupLine,
    nextVersion,
    offersWebServer,
    parseInput,
    refill,
    registryLabel,
    snippetFill,
    stepOf,
    stepState,
    suggestPackageName,
    suggestText,
    textForRegistry,
    validPackageName,
    verdict,
    versionFromLookup,
    type SnippetFill,
    type VersionSource,
    type VersionState,
  } from "$lib/packages";
  import { app } from "$lib/state.svelte";
  import { fieldsProblem, toTransport, type TransportFields } from "$lib/transport";
  import CopyButton from "./CopyButton.svelte";
  import EnvRows from "./EnvRows.svelte";
  import ModeFields from "./ModeFields.svelte";

  let {
    onclose,
    canTest = $bindable(false),
    canAdd = $bindable(false),
    busy = $bindable(false),
    passed = $bindable(false),
    adding = $bindable(false),
    offerAnyway = $bindable(false),
    offerWeb = $bindable(false),
  }: {
    onclose: () => void;
    canTest?: boolean;
    canAdd?: boolean;
    busy?: boolean;
    passed?: boolean;
    adding?: boolean;
    offerAnyway?: boolean;
    /** The panel offers "Run as web server", the one primary button then. */
    offerWeb?: boolean;
  } = $props();

  const uid = $props.id();
  const listId = `${uid}-suggestions`;
  const LINES = 200;
  /** A miss ("No npm package called …") shows only after this long without typing. */
  const MISS_PAUSE_MS = 800;
  const SUGGEST_MS = 300;
  /** "Add server" runs the test steps, then this one. */
  const ADD_STEP = { label: "Adding it", phases: [] as ProgressPhase[] };

  let input = $state("");
  let registry = $state<Registry>("npm");
  let version = $state("");
  let versionTouched = $state(false);
  let argsText = $state("");
  let rows = $state<EnvRow[]>([]);
  let command = $state("");
  let cwd = $state("");
  /** Direct or web server; only More options shows it. */
  let mode = $state<TransportFields>({ mode: "stdio", port: "", path: "" });
  /** The port a "web server" diagnosis named, watched on the next test. */
  let portHint: number | null = null;
  /** The package "Run as web server" switched the mode for; another one switches it back. */
  let modeFor: string | null = null;
  let moreOpen = $state(false);
  let name = $state("");
  let nameTouched = $state(false);
  let suggestedFrom = $state<string | null>(null);
  let trusted = $state(false);
  /** What the fields below were last filled from: leaving the field again keeps edits made since. */
  let filled: SnippetFill | null = null;
  /** What the Version field last followed in the input (`VersionState`). */
  let versionFrom: VersionSource | null = null;
  let latestFor: string | null = null;

  // The Package field starts focused (autofocus).
  let focused = $state(true);
  let suggestions = $state<PackageSuggestion[]>([]);
  let listOpen = $state(false);
  let active = $state(-1);
  let suggestSeq = 0;
  /** The name just picked from the list: not asked about again. */
  let chosen: string | null = null;

  /** Whether a lookup miss may show: after a pause in typing, on leaving the field, or on Test/Add. */
  let revealMiss = $state(false);
  let missTimer: ReturnType<typeof setTimeout> | undefined;

  let lookup = $state<PackageLookup | null>(null);
  let lookupFor = $state<string | null>(null);
  let lookingUp = $state(false);
  /** The lookup in flight, so Test can wait for it. */
  let pending: Promise<void> | null = null;
  let lookupSeq = 0;
  let testError = $state<string | null>(null);

  let testId = $state<string | null>(null);
  let running = $state(false);
  /** Whether the running test reached Rust yet (it waits for the lookup first). */
  let started = false;
  /** What the last run was for: "Test only", or the test inside "Add server". */
  let flow = $state<"test" | "add" | null>(null);
  let phase = $state<ProgressPhase | null>(null);
  let lines = $state<string[]>([]);
  let result = $state<PackageTestResult | null>(null);
  let resultKey = $state<string | null>(null);
  /** The programs a test listed, and the `registry package` they belong to. */
  let picked = $state<{ for: string; options: string[] } | null>(null);
  let showDetails = $state(false);
  let saveError = $state<string | null>(null);

  const parsed = $derived(input.trim() ? parseInput(input) : null);
  const pkg = $derived(parsed?.ok ? parsed.value.package : "");
  /** The exact version the input names. */
  const pin = $derived(parsed?.ok ? parsed.value.version : null);
  const args = $derived(
    argsText
      .split("\n")
      .map((a) => a.trim())
      .filter((a) => a.length > 0),
  );
  const envError = $derived(envProblem(rows));
  const nameError = $derived(validateName(name, app.serverNames));
  const showNameError = $derived(nameTouched || name.length > 0);
  const versionError = $derived(
    version.trim() && version.trim() !== "latest" && !exactVersion(registry, version.trim())
      ? registry === "npm"
        ? "Use an exact version, like 1.2.3, or leave it empty for the latest."
        : "Use an exact version, like 2025.4.7, or leave it empty for the latest."
      : null,
  );
  // The input decides the registry when it says (`npx`, `uvx`, a scope).
  const inputRegistry = $derived(parsed?.ok ? parsed.value.registry : null);
  const lookupKey = $derived(`${registry} ${input.trim()}`);
  const found = $derived(
    lookup?.found && lookupFor === lookupKey && lookup.registry === registry ? lookup : null,
  );
  const line = $derived(lookup && lookupFor === lookupKey ? lookupLine(lookup, version, pin) : null);
  // What the input becomes when each registry is picked by hand; `null`: it can't be.
  const textFor = $derived({
    npm: textForRegistry(input, parsed, "npm"),
    pypi: textForRegistry(input, parsed, "pypi"),
  });
  const cwdError = $derived(
    cwd.trim() && !/^(\/|[A-Za-z]:[\\/]|\\\\)/.test(cwd.trim())
      ? "Use a full path, like /Users/you/Documents."
      : null,
  );
  const modeError = $derived(fieldsProblem(mode));
  const transport = $derived<Transport>(modeError ? { mode: "stdio" } : toTransport(mode));
  // A choice to make only after a test said the package has several.
  const packageKey = $derived(`${registry} ${pkg}`);
  // Only for the package a test listed them for.
  const options = $derived(picked?.for === packageKey ? picked.options : []);
  const mustPick = $derived(options.length > 1 && command.trim() === "");
  const specKey = $derived(
    JSON.stringify([registry, pkg, version.trim(), command.trim(), args, envMap(rows), cwd.trim(), transport]),
  );
  const current = $derived(result !== null && resultKey === specKey ? result : null);
  const steps = $derived(flow === "add" ? [...STEPS, ADD_STEP] : STEPS);
  const outcome = $derived(current ? verdict(current, registry) : null);
  // Inside "Add server" a passed test is a step on the way, not the result.
  const passedOnTheWay = $derived(flow === "add" && current?.result === "ok");
  const tail = $derived(current && "log_tail" in current ? current.log_tail : []);
  const details = $derived(lines.length > 0 ? lines : tail);
  const query = $derived(registry === "npm" ? suggestText(input) : null);

  $effect(() => {
    const working = running || adding;
    busy = working;
    passed = current?.result === "ok";
    offerAnyway = !working && flow === "add" && current !== null && canAddAnyway(current);
    offerWeb = !working && offersWebServer(current);
    canTest =
      pkg !== "" &&
      trusted &&
      envError === null &&
      versionError === null &&
      cwdError === null &&
      modeError === null &&
      !mustPick &&
      !working;
    canAdd = canTest && nameError === null;
  });

  // A pasted name or snippet picks the registry when it says.
  $effect(() => {
    if (inputRegistry) registry = inputRegistry;
  });

  // The version follows the input (`nextVersion`): it belongs to one
  // package, so Add can never pin one package's version on another.
  $effect(() => {
    setVersion(nextVersion(versionState(), parsed && !parsed.ok ? null : { key: packageKey, pin }));
  });

  // "Run as web server" was about one package: another one runs directly
  // again (a mode picked by hand under More options stays). Text that
  // doesn't parse, for now, isn't another package.
  $effect(() => {
    if (parsed && !parsed.ok) return;
    if (modeFor !== null && packageKey !== modeFor) {
      modeFor = null;
      portHint = null;
      mode = { mode: "stdio", port: "", path: "" };
    }
  });

  // npm suggestions for a partly typed name, debounced; only the newest
  // answer counts. PyPI has no search, so nothing shows there.
  $effect(() => {
    const q = query;
    const seq = ++suggestSeq;
    // The old list belongs to the old text: gone at once, not after the
    // debounce, so neither it nor Down can show it again.
    suggestions = [];
    listOpen = false;
    active = -1;
    if (!q || q === chosen || !focused || busy) return;
    const timer = setTimeout(async () => {
      let found: PackageSuggestion[] = [];
      try {
        found = (await api.packageSuggest("npm", q)).filter((s) => validPackageName("npm", s.name));
      } catch {
        // No suggestions is fine: typing the name still works.
      }
      if (seq !== suggestSeq) return;
      suggestions = found;
      listOpen = found.length > 0;
      active = -1;
    }, SUGGEST_MS);
    return () => clearTimeout(timer);
  });

  $effect(() => () => clearTimeout(missTimer));

  // Another package: its programs are unknown again, and a program picked
  // from the old list doesn't carry over. Text that doesn't parse, for
  // now, isn't another package.
  $effect(() => {
    if (parsed && !parsed.ok) return;
    if (picked && picked.for !== packageKey) {
      if (picked.options.includes(command.trim())) command = "";
      picked = null;
    }
  });

  // Keep the suggested name in step with the package until the user edits it.
  $effect(() => {
    if (!nameTouched) name = uniqueName(suggestedFrom ? slugify(suggestedFrom) : pkg ? suggestPackageName(pkg) : "");
  });

  // Look the input up as you type, debounced. Rust reads the raw input too,
  // so a version or a snippet in it counts.
  $effect(() => {
    const key = lookupKey;
    const reg = registry;
    const raw = input.trim();
    if (!pkg) {
      lookup = null;
      lookupFor = null;
      lookingUp = false;
      pending = null;
      return;
    }
    const seq = ++lookupSeq;
    lookingUp = true;
    let release: () => void = () => {};
    const mine: Promise<void> = new Promise((r) => (release = r));
    pending = mine;
    const timer = setTimeout(async () => {
      try {
        const r = await api.packageLookup(reg, raw);
        if (seq !== lookupSeq) return;
        lookup = r;
        lookupFor = key;
        setVersion(versionFromLookup(versionState(), r.found ? r.version : null));
      } catch (e) {
        if (seq !== lookupSeq) return;
        lookup = { found: false, reason: "offline", detail: errorText(e), parsed: null };
        lookupFor = key;
        setVersion(versionFromLookup(versionState(), null));
      } finally {
        // Only the newest lookup says when looking is over.
        if (seq === lookupSeq) {
          lookingUp = false;
          pending = null;
        }
        release();
      }
    }, 400);
    return () => {
      clearTimeout(timer);
      if (pending === mine) pending = null;
      release();
    };
  });

  // Progress of the test (or install) this form started.
  $effect(() => {
    let unlisten: (() => void) | undefined;
    let gone = false;
    on("package:progress", (p) => {
      if (p.test_id === null || p.test_id !== testId) return;
      phase = p.phase;
      if (p.line) {
        lines.push(p.line);
        if (lines.length > LINES) lines.splice(0, lines.length - LINES);
      }
    }).then((u) => (gone ? u() : (unlisten = u)));
    return () => {
      gone = true;
      unlisten?.();
    };
  });

  // Closing the sheet mid-test stops it.
  $effect(() => () => stop());

  function uniqueName(base: string): string {
    if (!base || !app.serverNames.includes(base)) return base;
    for (let i = 2; i < 100; i++) {
      const n = `${base.slice(0, 27)}-${i}`;
      if (!app.serverNames.includes(n)) return n;
    }
    return base;
  }

  function versionState(): VersionState {
    return { version, touched: versionTouched, from: versionFrom, latestFor };
  }

  function setVersion(s: VersionState) {
    version = s.version;
    versionTouched = s.touched;
    versionFrom = s.from;
    latestFor = s.latestFor;
  }

  /** A pasted command or snippet fills the fields below (`refill`); the input keeps the text. */
  function fill() {
    const f = snippetFill(input);
    if (!f) return;
    const r = refill(filled, f, rows);
    filled = f;
    if (f.registry) registry = f.registry;
    if (r.args !== undefined) argsText = r.args;
    if (r.rows) rows = r.rows;
    if (r.command !== undefined) command = r.command;
    if (r.command) moreOpen = true;
    if (r.name !== undefined && !nameTouched) suggestedFrom = r.name;
  }

  function oninput(e: Event) {
    // Typing again: a miss waits for the next pause.
    revealMiss = false;
    clearTimeout(missTimer);
    missTimer = setTimeout(() => (revealMiss = true), MISS_PAUSE_MS);
    // A paste: `input` already holds the pasted text here.
    if ((e as InputEvent).inputType === "insertFromPaste") fill();
  }

  /** The toggle by hand: a command that said the other registry gives way to its package name. */
  function pickRegistry(to: Registry) {
    const text = textFor[to];
    if (text === null) return;
    input = text;
    registry = to;
  }

  function onblur() {
    focused = false;
    listOpen = false;
    active = -1;
    revealMiss = true;
    fill();
  }

  function onkeydown(e: KeyboardEvent) {
    // Down on a closed list brings it back.
    if (!listOpen && e.key === "ArrowDown" && suggestions.length > 0) {
      e.preventDefault();
      listOpen = true;
      return;
    }
    if (!listOpen) return;
    const m = listKey(e.key, active, suggestions.length);
    if (!m.handled) return;
    // The list isn't a layer: Esc stops here, so it closes the list and
    // not the sheet.
    e.preventDefault();
    e.stopPropagation();
    active = m.active;
    if (m.close) listOpen = false;
    if (m.pick !== undefined) pick(suggestions[m.pick]);
  }

  /** A suggestion fills the name and its version, then the usual lookup runs. */
  function pick(s: PackageSuggestion) {
    chosen = s.name;
    input = s.name;
    setVersion({ version: s.version, touched: false, from: { key: packageKey, pin }, latestFor: null });
    listOpen = false;
    suggestions = [];
    active = -1;
    clearTimeout(missTimer);
    revealMiss = true;
  }

  function spec(pinned?: string, how: Transport = transport): Omit<PackageInput, "port_hint"> {
    return {
      registry,
      package: found?.package ?? pkg,
      version: pinned ?? (version.trim() || undefined),
      command: command.trim() || undefined,
      args,
      env: envMap(rows),
      cwd: cwd.trim() || undefined,
      transport: how,
    };
  }

  async function run(kind: "test" | "add"): Promise<PackageTestResult | null> {
    const id = crypto.randomUUID();
    testId = id;
    running = true;
    started = false;
    flow = kind;
    phase = null;
    lines = [];
    result = null;
    showDetails = false;
    saveError = null;
    testError = null;
    // The lookup may still change the version or the name's spelling.
    while (pending) await pending;
    // Stopped (or the sheet closed) while waiting: never start it.
    if (testId !== id) return null;
    let r: PackageTestResult;
    started = true;
    const hint = transport.mode === "http" && portHint !== null ? { port_hint: portHint } : {};
    try {
      r = await api.packageTest(id, { ...spec(), ...hint });
    } catch (e) {
      // The command refused (a bad folder, no runtimes): say it as it is.
      if (testId === id) {
        testError = errorText(e);
        running = false;
      }
      return null;
    }
    if (testId !== id) return null;
    if ((r.result === "ok" || r.result === "choose_command") && !versionTouched) {
      version = r.version;
    }
    if (r.result === "choose_command") {
      picked = { for: packageKey, options: r.options };
      moreOpen = true;
    }
    // Their fix (a port or a path) is under More options.
    if (r.result === "not_listening" || r.result === "no_endpoint" || r.result === "port_in_use") moreOpen = true;
    result = r;
    resultKey = specKey;
    running = false;
    return r;
  }

  /** "Test only": install and test, don't add. */
  export async function test() {
    revealMiss = true;
    if (canTest) await run("test");
  }

  /** "Add server": install, test, and add once it works. */
  export async function add() {
    revealMiss = true;
    if (!canAdd) return;
    // Already passed for exactly this form: add the version it resolved.
    if (current?.result === "ok") {
      flow = "add";
      await save(current.version, current.transport);
      return;
    }
    const r = await run("add");
    if (r?.result === "ok") await save(r.version, r.transport);
  }

  /**
   * After a test found a web server: test it again as one and, inside
   * "Add server", add it once it works, like a test that passed.
   */
  export async function runAsWebServer() {
    if (!offersWebServer(current) || running || adding) return;
    portHint = current.port;
    modeFor = packageKey;
    mode = { mode: "http", port: "", path: "" };
    if (flow === "add") await add();
    else await test();
  }

  /** After "Add server" found it installed but not working. */
  export async function addAnyway() {
    if (!canAdd || !offerAnyway) return;
    const v = version.trim();
    // The version it tested; for an empty field Rust resolves the latest.
    await save(exactVersion(registry, v) ? v : undefined);
  }

  /** `how`: what the test found (a web server's path), else the form's choice. */
  async function save(pinned?: string, how?: Transport) {
    adding = true;
    saveError = null;
    try {
      await api.serverAdd(name, { type: "package", ...spec(pinned, how) });
      onclose();
    } catch (e) {
      saveError = errorText(e);
    } finally {
      adding = false;
    }
  }

  export function cancel() {
    stop();
  }

  /**
   * Stops the run in progress. Before the test reached Rust (it waits for
   * the lookup first) there's nothing to cancel there: forgetting its id
   * makes `run` bail out after the wait instead of starting it unseen.
   */
  function stop() {
    if (!testId || !running) return;
    if (started) {
      api.packageTestCancel(testId).catch(() => {});
    } else {
      testId = null;
      running = false;
    }
  }
</script>

<div class="form">
  <div class="field">
    <label for="pkg">Package</label>
    <div class="combo">
      <!-- svelte-ignore a11y_autofocus -->
      <input
        id="pkg"
        class="input mono"
        placeholder="npx -y @modelcontextprotocol/server-filesystem ~/Documents"
        spellcheck="false"
        autocomplete="off"
        autofocus
        disabled={busy}
        role="combobox"
        aria-autocomplete="list"
        aria-expanded={listOpen}
        aria-controls={listOpen ? listId : undefined}
        aria-activedescendant={listOpen && active >= 0 ? `${listId}-${active}` : undefined}
        bind:value={input}
        {oninput}
        {onkeydown}
        onfocus={() => (focused = true)}
        {onblur}
        aria-invalid={parsed && !parsed.ok ? "true" : undefined}
      />
      {#if listOpen}
        <!-- Mouse down keeps focus in the input, so picking doesn't count as leaving it. -->
        <ul
          id={listId}
          class="suggestions"
          role="listbox"
          aria-label="Packages on npm"
          tabindex="-1"
          onmousedown={(e) => e.preventDefault()}
        >
          {#each suggestions as s, i}
            <!-- Keys are handled on the input (focus stays there, as in a combobox). -->
            <!-- svelte-ignore a11y_click_events_have_key_events -->
            <li
              id="{listId}-{i}"
              role="option"
              aria-selected={i === active}
              class:active={i === active}
              onclick={() => pick(s)}
              onmouseenter={() => (active = i)}
            >
              <span class="name mono">{s.name}</span>
              <span class="ver mono">{s.version}</span>
              {#if s.description}<span class="about">{s.description}</span>{/if}
            </li>
          {/each}
        </ul>
      {/if}
    </div>
    {#if parsed && !parsed.ok}
      <p class="error-text">{parsed.message}</p>
    {:else if pkg && line && !lookingUp && (line.ok || revealMiss)}
      <p class={line.ok ? "hint" : "error-text"}>{line.text}</p>
    {:else if pkg && lookingUp}
      <p class="hint">Looking it up on {registryLabel(registry)}…</p>
    {:else}
      <p class="hint">
        A package name, or paste the setup from the server's instructions (an npx or uvx line, or the JSON
        block).
      </p>
    {/if}
  </div>

  <div class="field">
    <span class="label" id="registry-label">Where it's from</span>
    <div class="segmented" role="radiogroup" aria-labelledby="registry-label">
      {#each [["npm", "npm (JavaScript)"], ["pypi", "PyPI (Python)"]] as [value, label] (value)}
        <button
          type="button"
          role="radio"
          aria-checked={registry === value}
          class:on={registry === value}
          disabled={busy || textFor[value as Registry] === null}
          onclick={() => pickRegistry(value as Registry)}>{label}</button
        >
      {/each}
    </div>
    {#if textFor.npm === null || textFor.pypi === null}<p class="hint">Set by what you typed.</p>{/if}
  </div>

  <div class="field">
    <label for="pkg-version">Version</label>
    <input
      id="pkg-version"
      class="input mono version"
      placeholder="latest"
      spellcheck="false"
      autocomplete="off"
      disabled={busy}
      bind:value={version}
      oninput={() => (versionTouched = version.trim() !== "")}
      aria-invalid={versionError ? "true" : undefined}
    />
    {#if versionError}
      <p class="error-text">{versionError}</p>
    {:else}
      <p class="hint">
        mcpwarp keeps this version and never updates it by itself. For another version, remove the server and add it
        again.
      </p>
    {/if}
  </div>

  <div class="field">
    <label for="pkg-args">Options for the server</label>
    <textarea
      id="pkg-args"
      class="input mono"
      rows="2"
      placeholder="one per line"
      spellcheck="false"
      disabled={busy}
      bind:value={argsText}
    ></textarea>
    <p class="hint">Most servers need none. Don't put keys here; use Settings below.</p>
  </div>

  <EnvRows
    bind:rows
    disabled={busy}
    hint="Keys and tokens the server's instructions mention, like GITHUB_TOKEN. Kept in your system keychain."
  />

  <div class="more">
    <button class="link" type="button" aria-expanded={moreOpen} onclick={() => (moreOpen = !moreOpen)}>
      {moreOpen ? "Fewer options" : "More options"}
    </button>
    {#if moreOpen}
      <div class="field">
        <label for="pkg-program">Program to run</label>
        {#if options.length > 1}
          <select id="pkg-program" class="input mono" disabled={busy} bind:value={command}>
            <option value="">Pick one</option>
            {#each options as p (p)}<option value={p}>{p}</option>{/each}
          </select>
          {#if mustPick}<p class="error-text">Pick the program to run, then test again.</p>{/if}
        {:else}
          <input
            id="pkg-program"
            class="input mono"
            placeholder="the package's own"
            spellcheck="false"
            autocomplete="off"
            disabled={busy}
            bind:value={command}
          />
          <p class="hint">
            Only for packages with more than one program{#if found?.bins && found.bins.length > 1}: {found.bins.join(
                ", ",
              )}{/if}.
          </p>
        {/if}
      </div>
      <div class="field">
        <label for="pkg-cwd">Working folder</label>
        <input
          id="pkg-cwd"
          class="input mono"
          placeholder="mcpwarp's own folder for this server"
          spellcheck="false"
          autocomplete="off"
          disabled={busy}
          bind:value={cwd}
          aria-invalid={cwdError ? "true" : undefined}
        />
        {#if cwdError}<p class="error-text">{cwdError}</p>{/if}
      </div>
      <ModeFields bind:fields={mode} disabled={busy} />
    {/if}
  </div>

  <div class="field">
    <label for="pkg-name">Name</label>
    <input
      id="pkg-name"
      class="input mono"
      spellcheck="false"
      autocomplete="off"
      maxlength="40"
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

  {#if running || current}
    <div class="panel" aria-live="polite">
      <ol class="steps">
        {#each steps as s, i (s.label)}
          {@const st = stepState(i, {
            running,
            adding,
            at: stepOf(phase),
            ok: outcome ? outcome.ok : null,
            saveFailed: saveError !== null,
          })}
          <li class={st}>
            <span class="mark" aria-hidden="true"></span>
            <span>{s.label}</span>
            {#if passedOnTheWay && outcome && i === STEPS.length - 1}<span class="step-note">{outcome.line}</span>{/if}
            {#if st === "done"}<span class="sr-only">done</span>{/if}
          </li>
        {/each}
      </ol>
      {#if running}
        <p class="hint">{flow === "add" ? "Testing it before adding it…" : "Testing…"}</p>
      {:else if current && outcome}
        {#if adding}
          <p class="hint">Adding it…</p>
        {:else if !passedOnTheWay}
          <p class="verdict" class:ok={outcome.ok}><span class="dot {outcome.ok ? 'ok' : 'bad'}"></span>{outcome.line}</p>
        {/if}
        {#if current.result === "ok"}
          <p class="tools mono selectable">
            {current.tool_names.slice(0, 8).join(", ")}{current.tool_count > 8 ? "…" : ""}
          </p>
          {#if current.server_info.name}
            <p class="hint">{current.server_info.name}{current.server_info.version ? ` ${current.server_info.version}` : ""}</p>
          {/if}
        {:else}
          {#if (current.result === "exited" || current.result === "looks_like_http") && tail.length > 0}
            <p class="detail">Its last words:</p>
            <pre class="lines selectable">{tail.slice(-6).join("\n")}</pre>
          {/if}
          {#if outcome.detail}<p class="detail">{outcome.detail}</p>{/if}
          {#if offersWebServer(current) && !adding}
            <div class="next">
              <button class="btn primary" type="button" onclick={runAsWebServer}>Run as web server</button>
            </div>
          {/if}
        {/if}
      {/if}
      {#if details.length > 0}
        <div class="disclosure">
          <button class="link" type="button" aria-expanded={showDetails} onclick={() => (showDetails = !showDetails)}>
            {showDetails ? "Hide details" : "Show details"}
          </button>
          {#if !running && !outcome?.ok}<CopyButton text={details.join("\n")} label="Copy details" />{/if}
        </div>
        {#if showDetails}<pre class="lines selectable">{details.join("\n")}</pre>{/if}
      {/if}
    </div>
  {/if}

  {#if testError ?? saveError}
    <p class="save-error">{testError ?? saveError}</p>
  {/if}

  <div class="trust" role="group" aria-labelledby="trust-title">
    <p id="trust-title"><strong>This runs someone else's code on your computer.</strong></p>
    <p>
      A package can read and change your files and use your internet connection, just like an app you install.
      mcpwarp can't check what it does. Only add packages from people you trust.
    </p>
    <label class="check">
      <input type="checkbox" bind:checked={trusted} disabled={busy} />
      I trust this package
    </label>
  </div>
</div>

<style>
  .form {
    display: grid;
    gap: 18px;
  }
  textarea {
    height: auto;
    padding: 6px 10px;
    resize: vertical;
    min-height: 52px;
  }
  .version {
    max-width: 200px;
  }
  .combo {
    position: relative;
  }
  .suggestions {
    position: absolute;
    z-index: 5;
    top: calc(100% + 4px);
    left: 0;
    right: 0;
    margin: 0;
    padding: 4px;
    list-style: none;
    max-height: 288px;
    overflow: auto;
    border: 1px solid var(--line);
    border-radius: var(--r-md);
    background: var(--surface);
    box-shadow: var(--shadow-pop);
  }
  .suggestions li {
    display: grid;
    grid-template-columns: 1fr auto;
    column-gap: 10px;
    padding: 6px 8px;
    border-radius: var(--r-sm);
    cursor: default;
  }
  .suggestions li.active {
    background: var(--warp-soft);
  }
  .suggestions .name {
    font-size: 12.5px;
    color: var(--ink);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .suggestions .ver {
    font-size: 11px;
    color: var(--muted);
  }
  .suggestions .about {
    grid-column: 1 / -1;
    font-size: 12px;
    color: var(--ink-2);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .step-note {
    margin-left: 4px;
    font-weight: 600;
    color: var(--ok);
  }
  .more {
    display: grid;
    gap: 14px;
  }
  .panel {
    display: grid;
    gap: 8px;
    padding: 12px 14px;
    border-radius: var(--r-md);
    background: color-mix(in srgb, var(--sunken) 60%, var(--surface));
  }
  .steps {
    list-style: none;
    margin: 0;
    padding: 0;
    display: grid;
    gap: 4px;
    font-size: 13px;
  }
  .steps li {
    display: flex;
    align-items: center;
    gap: 9px;
    color: var(--muted);
  }
  .steps li.done,
  .steps li.active {
    color: var(--ink);
  }
  .mark {
    width: 8px;
    height: 8px;
    border-radius: 50%;
    box-shadow: inset 0 0 0 1.5px var(--line-strong);
  }
  .done .mark {
    background: var(--ok);
    box-shadow: none;
  }
  .active .mark {
    background: var(--busy);
    box-shadow: none;
    animation: breathe 1.6s ease-in-out infinite;
  }
  .failed .mark {
    background: var(--bad);
    box-shadow: none;
  }
  .verdict {
    display: inline-flex;
    align-items: center;
    gap: 7px;
    font-weight: 600;
    color: var(--bad);
  }
  .verdict.ok {
    color: var(--ok);
  }
  .tools {
    font-size: 12px;
    color: var(--ink-2);
    word-break: break-word;
  }
  .detail {
    font-size: 12px;
    color: var(--ink-2);
  }
  .next {
    display: flex;
  }
  .disclosure {
    display: flex;
    align-items: center;
    gap: 10px;
    font-size: 12px;
  }
  .lines {
    margin: 0;
    max-height: 180px;
    overflow: auto;
    padding: 8px 10px;
    border-radius: var(--r-sm);
    background: var(--sunken);
    font-family: var(--font-mono);
    font-size: 11px;
    line-height: 1.5;
    color: var(--ink-2);
    white-space: pre-wrap;
    word-break: break-word;
  }
  .trust {
    display: grid;
    gap: 6px;
    padding: 12px 14px;
    border-radius: var(--r-md);
    border: 1px solid color-mix(in srgb, var(--busy) 45%, var(--line));
    background: color-mix(in srgb, var(--busy) 8%, var(--surface));
    font-size: 13px;
    color: var(--ink-2);
  }
  .trust strong {
    color: var(--ink);
  }
  .check {
    display: inline-flex;
    align-items: center;
    gap: 8px;
    font-weight: 600;
    color: var(--ink);
  }
  .save-error {
    padding: 10px 12px;
    border-radius: var(--r-sm);
    background: var(--bad-soft);
    color: var(--bad);
    font-size: 13px;
  }
</style>
