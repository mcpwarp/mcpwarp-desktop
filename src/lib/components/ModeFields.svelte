<script lang="ts">
  // "How it talks to mcpwarp", for More options only (docs/PHASE3.md §10):
  // Direct (stdio) or Web server (HTTP), and for a web server an optional
  // port and path. Shared by the package form, the custom command form and
  // a server's Settings sheet.
  import { pathProblem, portProblem, type TransportFields } from "$lib/transport";

  let { fields = $bindable(), disabled = false }: { fields: TransportFields; disabled?: boolean } = $props();

  const uid = $props.id();
  const portError = $derived(fields.mode === "http" ? portProblem(fields.port) : null);
  const pathError = $derived(fields.mode === "http" ? pathProblem(fields.path) : null);
</script>

<div class="field">
  <span class="label" id="{uid}-mode">How it talks to mcpwarp</span>
  <div class="segmented" role="radiogroup" aria-labelledby="{uid}-mode">
    {#each [["stdio", "Direct (stdio)"], ["http", "Web server (HTTP)"]] as [value, label] (value)}
      <button
        type="button"
        role="radio"
        aria-checked={fields.mode === value}
        class:on={fields.mode === value}
        {disabled}
        onclick={() => (fields.mode = value as TransportFields["mode"])}>{label}</button
      >
    {/each}
  </div>
  <p class="hint">
    {fields.mode === "stdio"
      ? "Most servers talk to mcpwarp directly. Pick Web server only if it serves a web address instead."
      : "mcpwarp starts it, tells it a port in PORT, and waits for its web address."}
  </p>
</div>

{#if fields.mode === "http"}
  <div class="pair">
    <div class="field">
      <label for="{uid}-port">Port</label>
      <input
        id="{uid}-port"
        class="input mono"
        inputmode="numeric"
        placeholder="mcpwarp picks one"
        spellcheck="false"
        autocomplete="off"
        {disabled}
        bind:value={fields.port}
        aria-invalid={portError ? "true" : undefined}
      />
      {#if portError}
        <p class="error-text">{portError}</p>
      {:else}
        <p class="hint">Only if its instructions say it always uses one port.</p>
      {/if}
    </div>
    <div class="field">
      <label for="{uid}-path">Path</label>
      <input
        id="{uid}-path"
        class="input mono"
        placeholder="mcpwarp finds it"
        spellcheck="false"
        autocomplete="off"
        {disabled}
        bind:value={fields.path}
        aria-invalid={pathError ? "true" : undefined}
      />
      {#if pathError}
        <p class="error-text">{pathError}</p>
      {:else}
        <p class="hint">Where it answers, like /mcp. Empty: mcpwarp tries /mcp, then /.</p>
      {/if}
    </div>
  </div>
{/if}

<style>
  .pair {
    display: grid;
    grid-template-columns: 1fr 1fr;
    gap: 12px;
  }
</style>
