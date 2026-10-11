<script lang="ts">
  import { api } from "$lib/api";
  import { app } from "$lib/state.svelte";

  let {
    text,
    label = "Copy",
    size = "small",
  }: { text: string; label?: string; size?: "small" | "normal" } = $props();

  let copied = $state(false);
  let timer: ReturnType<typeof setTimeout> | undefined;

  async function copy(e: MouseEvent) {
    e.stopPropagation();
    if (await app.attempt(() => api.copyToClipboard(text))) {
      copied = true;
      clearTimeout(timer);
      timer = setTimeout(() => (copied = false), 1400);
    }
  }
</script>

<button
  type="button"
  class="btn"
  class:small={size === "small"}
  class:done={copied}
  onclick={copy}
  aria-live="polite"
>
  {copied ? "Copied" : label}
</button>

<style>
  .done {
    color: var(--ok);
    border-color: color-mix(in srgb, var(--ok) 40%, var(--line-strong));
  }
  button {
    min-width: 58px;
  }
</style>
