<script lang="ts">
  import SourceCards from "./SourceCards.svelte";

  let {
    onadd,
    onpackage,
    oncommand,
  }: { onadd: () => void; onpackage?: () => void; oncommand?: () => void } = $props();
</script>

<section class="empty">
  <h1>Add your first server</h1>
  <p class="lead">Pick where your MCP server comes from. mcpwarp gives it an address Claude, ChatGPT and other clients can reach.</p>

  <div class="cards">
    <SourceCards onlocal={onadd} {onpackage} {oncommand} />
  </div>
</section>

<style>
  .empty {
    max-width: 680px;
    margin: 0 auto;
    padding: 56px 32px 32px;
  }
  h1 {
    font-size: 26px;
  }
  .lead {
    margin-top: 6px;
    color: var(--ink-2);
    font-size: 15px;
  }
  .cards {
    margin-top: 28px;
  }
</style>
