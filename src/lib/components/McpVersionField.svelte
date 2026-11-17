<script lang="ts">
  // "MCP version" for a direct server, in its Settings sheet's More options:
  // Automatic, v1 or v2, built like the mode choice in ModeFields.
  import type { McpVersionSetting } from "$lib/api";
  import { MCP_VERSION_SETTING } from "$lib/words";

  let { value = $bindable(), disabled = false }: { value: McpVersionSetting; disabled?: boolean } = $props();

  const uid = $props.id();
  const hint = $derived(MCP_VERSION_SETTING.options.find((o) => o.value === value)?.hint);
</script>

<div class="field">
  <span class="label" id="{uid}-version">{MCP_VERSION_SETTING.label}</span>
  <div class="segmented" role="radiogroup" aria-labelledby="{uid}-version">
    {#each MCP_VERSION_SETTING.options as option (option.value)}
      <button
        type="button"
        role="radio"
        aria-checked={value === option.value}
        class:on={value === option.value}
        {disabled}
        onclick={() => (value = option.value)}>{option.label}</button
      >
    {/each}
  </div>
  <p class="hint">{hint}</p>
</div>
