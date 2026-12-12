<script lang="ts">
  // The mcpwarp mark: the same ring-and-centre as the tray icon.
  let { size = 56, live = false }: { size?: number; live?: boolean } = $props();
</script>

<svg width={size} height={size} viewBox="0 0 56 56" aria-hidden="true" class:live>
  <circle cx="28" cy="28" r="22" fill="none" stroke="currentColor" stroke-width="5" opacity="0.22" />
  <path
    class="arc"
    d="M28 6 a22 22 0 0 1 22 22"
    fill="none"
    stroke="var(--warp)"
    stroke-width="5"
    stroke-linecap="round"
  />
  <circle cx="28" cy="28" r="9" fill="var(--warp)" />
</svg>

<style>
  svg {
    display: block;
    color: var(--ink);
  }
  .arc {
    transform-origin: 28px 28px;
  }
  .live .arc {
    animation: orbit 2.4s linear infinite;
  }
  @keyframes orbit {
    to {
      transform: rotate(360deg);
    }
  }
</style>
