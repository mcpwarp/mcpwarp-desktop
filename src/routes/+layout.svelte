<script lang="ts">
  import "../app.css";
  import { app } from "$lib/state.svelte";
  let { children } = $props();

  // The one Esc handler: closes whatever was opened last.
  function onkeydown(e: KeyboardEvent) {
    if (e.key !== "Escape" || e.defaultPrevented) return;
    if (app.escape()) e.preventDefault();
  }
</script>

<svelte:window {onkeydown} />

{@render children()}
