<script lang="ts">
  // Env var rows (NAME = masked value), shared by the add forms and a
  // server's Settings sheet. Values never come back from Rust, so a saved
  // one shows as an empty field marked as kept.
  import { envProblem, type EnvRow } from "$lib/command";

  let {
    rows = $bindable([]),
    disabled = false,
    label = "Settings",
    hint,
    kept = [],
  }: { rows?: EnvRow[]; disabled?: boolean; label?: string; hint: string; kept?: string[] } = $props();

  const uid = $props.id();
  let shown = $state<boolean[]>([]);
  const error = $derived(envProblem(rows));

  function add() {
    rows.push({ name: "", value: "" });
    shown.push(false);
  }

  function remove(i: number) {
    rows.splice(i, 1);
    shown.splice(i, 1);
  }
</script>

<div class="field">
  <span class="label" id="{uid}-label">{label}</span>
  {#each rows as row, i (i)}
    <div class="env" role="group" aria-labelledby="{uid}-label">
      <input
        class="input mono"
        placeholder="NAME"
        aria-label="Setting name"
        spellcheck="false"
        autocomplete="off"
        {disabled}
        bind:value={row.name}
      />
      <span class="eq" aria-hidden="true">=</span>
      <input
        class="input mono"
        placeholder={kept.includes(row.name.trim()) ? "saved; type to replace" : "value"}
        aria-label="Value of {row.name || 'this setting'}"
        type={shown[i] ? "text" : "password"}
        spellcheck="false"
        autocomplete="off"
        {disabled}
        bind:value={row.value}
      />
      <button
        class="btn small quiet"
        type="button"
        aria-label={shown[i] ? "Hide value" : "Show value"}
        aria-pressed={shown[i] ?? false}
        onclick={() => (shown[i] = !shown[i])}>{shown[i] ? "Hide" : "Show"}</button
      >
      <button class="btn small quiet" type="button" aria-label="Remove setting" {disabled} onclick={() => remove(i)}
        >Remove</button
      >
    </div>
  {/each}
  <div>
    <button class="link" type="button" {disabled} onclick={add}>+ Add setting</button>
  </div>
  {#if error}
    <p class="error-text">{error}</p>
  {:else}
    <p class="hint">{hint}</p>
  {/if}
</div>

<style>
  .env {
    display: grid;
    grid-template-columns: minmax(0, 1fr) auto minmax(0, 1.4fr) auto auto;
    align-items: center;
    gap: 6px;
  }
  .eq {
    color: var(--muted);
  }
</style>
