<script lang="ts">
  // Installing an update: asks first, then follows the download, the
  // install and a failure. The app restarts out of "Installing".
  import { getVersion } from "@tauri-apps/api/app";
  import { HOLD_MS } from "$lib/program.svelte";
  import { app } from "$lib/state.svelte";
  import { updateDialog } from "$lib/words";
  import Sheet from "./Sheet.svelte";

  let { onclose }: { onclose: () => void } = $props();

  let current = $state("");
  let dismissEl: HTMLButtonElement | undefined = $state();
  /** What is under the pointer just changed: the second half of a double click isn't meant for it. */
  let held = $state(true);

  const step = $derived(app.update.install?.step ?? "ask");
  const words = $derived(updateDialog(app.update, current));
  // The question's own buttons aren't where the click was that opened it.
  const dismissHeld = $derived(held && step !== "ask");
  // Read out without the megabytes, which change all the time.
  const spoken = $derived.by(() => {
    const install = app.update.install;
    if (!install) return "";
    const still = install.step === "downloading" ? { ...install, received: 0 } : install;
    const w = updateDialog({ ...app.update, install: still }, current);
    return w ? `${w.title}. ${w.lines.join(" ")}` : "";
  });

  getVersion().then((v) => (current = v));

  // The button that was clicked is gone in the next step.
  $effect(() => {
    void step;
    dismissEl?.focus();
    held = true;
    const timer = setTimeout(() => (held = false), HOLD_MS);
    return () => clearTimeout(timer);
  });

  function dismiss() {
    if (step === "installing") return;
    if (step !== "ask") app.cancelUpdate();
    onclose();
  }
</script>

<span class="sr-only" aria-live="polite">{spoken}</span>
{#if words}
  {@const url = app.update.available?.url}
  <Sheet
    title={words.title}
    centered
    describedby="update-message"
    width={420}
    onclose={dismiss}
    scrimCloses={!held && (step === "ask" || step === "failed")}
    footer={words.dismiss ? footer : undefined}
  >
    <div id="update-message" class="message">
      {#each words.lines as line (line)}
        <p class="selectable">{line}</p>
      {/each}
    </div>
    {#if words.link && url}
      <button class="link more" type="button" onclick={() => app.open(url)}>
        {words.link} <span aria-hidden="true">↗</span>
      </button>
    {/if}
  </Sheet>
{/if}

{#snippet footer()}
  <!-- Not `disabled`, which would lose the focus. -->
  <button
    class="btn"
    type="button"
    bind:this={dismissEl}
    aria-disabled={dismissHeld}
    onclick={() => dismissHeld || dismiss()}>{words?.dismiss}</button
  >
  {#if words?.confirm}
    <button class="btn primary" type="button" onclick={() => app.installUpdate()}>{words.confirm}</button>
  {/if}
{/snippet}

<style>
  .btn[aria-disabled="true"] {
    opacity: 0.45;
  }
  .message {
    display: grid;
    gap: 8px;
    font-size: 13px;
    line-height: 1.5;
    color: var(--ink-2);
    font-variant-numeric: tabular-nums;
    overflow-wrap: anywhere;
  }
  .more {
    margin-top: 10px;
    font-size: 13px;
  }
</style>
