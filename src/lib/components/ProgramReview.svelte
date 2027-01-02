<script lang="ts">
  // What a program will run as, in full, to confirm before it is added.
  import type { ProgramCheck } from "$lib/api";
  import { changesWhatRuns, maskLogins, visible } from "$lib/command";

  let {
    check,
    env,
    seen = $bindable(false),
  }: {
    check: ProgramCheck;
    env: Record<string, string>;
    /** The user got past everything that will run. */
    seen?: boolean;
  } = $props();

  const uid = $props.id();
  let shown = $state<Record<string, boolean>>({});
  let root = $state<HTMLElement>();
  let end = $state<HTMLElement>();

  $effect(() => {
    if (!root || !end) return;
    // The sheet keeps the form's scroll position, which could hide the warning.
    root.scrollIntoView();
    const watch = new IntersectionObserver((es) => {
      if (es.some((e) => e.isIntersecting)) seen = true;
    });
    watch.observe(end);
    return () => watch.disconnect();
  });

  /** Scrolls on by most of what shows. */
  export function more() {
    const box = root?.parentElement;
    box?.scrollBy({ top: box.clientHeight * 0.8 });
  }

  const note = $derived.by(() => {
    if (check.kind === "looked_up") return "Looked up when it starts.";
    if (check.kind !== "built_in") return null;
    return check.tool.startsWith("python")
      ? "Uses mcpwarp's built-in Python, not one you installed. To use yours, enter its full path."
      : `Uses mcpwarp's built-in ${check.tool}.`;
  });
</script>

<div class="review" bind:this={root}>
  <div class="text" id="program-warning">
    <p><b>Only continue if you trust where this came from.</b></p>
    <p>
      This program runs as you. It can read and change your files and use the internet. mcpwarp can't check what it
      does. If a stranger or a website you don't know told you to paste this, stop here.
    </p>
  </div>

  <div class="field">
    <span class="label">Program</span>
    <div class="value mono selectable">{visible(check.program)}</div>
    {#if note}<p class="hint">{note}</p>{/if}
  </div>

  {#if check.args.length > 0}
    <div class="field">
      <span class="label" id="{uid}-args">Arguments</span>
      <ol aria-labelledby="{uid}-args">
        {#each check.args as arg, i (i)}
          <li class="value mono selectable">{#if arg}{visible(arg)}{:else}<span class="empty">empty</span>{/if}</li>
        {/each}
      </ol>
    </div>
  {/if}

  {#if check.cwd}
    <div class="field">
      <span class="label">Folder it starts in</span>
      <div class="value mono selectable">{visible(check.cwd)}</div>
    </div>
  {/if}

  {#if Object.keys(env).length > 0}
    <div class="field">
      <span class="label" id="{uid}-env">Settings</span>
      <ul aria-labelledby="{uid}-env">
        {#each Object.entries(env) as [name, value] (name)}
          {@const masked = changesWhatRuns(name) ? maskLogins(value) : "••••"}
          <li class="value env mono selectable">
            <span>{name} = {#if !value}<span class="empty">empty</span>{:else}{visible(shown[name] ? value : masked)}{/if}</span>
            {#if value && masked !== value}
              <button
                class="btn small quiet"
                type="button"
                aria-label="{shown[name] ? 'Hide' : 'Show'} the value of {name}"
                onclick={() => (shown[name] = !shown[name])}>{shown[name] ? "Hide" : "Show"}</button
              >
            {/if}
          </li>
        {/each}
      </ul>
    </div>
  {/if}

  <div class="text" bind:this={end}>
    <p>MCP clients you connect to this server can use what it offers. It starts now, and whenever mcpwarp starts.</p>
    <p>
      Some programs need their own app open, or a setting turned on in it, before their tools work. If tools are missing
      later, disconnect and reconnect it in your MCP client.
    </p>
  </div>
</div>

<style>
  .review {
    display: grid;
    gap: 18px;
  }
  .text {
    display: grid;
    gap: 6px;
    font-size: 13px;
  }
  ol,
  ul {
    display: grid;
    gap: 4px;
    margin: 0;
    padding: 0;
    list-style: none;
  }
  .value {
    min-width: 0;
    padding: 5px 10px;
    border-radius: var(--r-sm);
    background: var(--sunken);
    font-size: 12px;
    white-space: pre-wrap;
    overflow-wrap: anywhere;
  }
  .env {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    white-space: normal;
  }
  .env > span {
    min-width: 0;
    white-space: pre-wrap;
  }
  .empty {
    color: var(--muted);
    font-style: italic;
  }
</style>
