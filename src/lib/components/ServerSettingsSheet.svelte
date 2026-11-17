<script lang="ts">
  // A server's settings (env vars), for servers that run on this computer.
  // Values never come back from Rust: saved ones show as empty fields that
  // keep their value unless something is typed. How it talks to mcpwarp
  // (direct or web server) and, for a direct one, its MCP version are under
  // More options.
  import { api, errorText, type McpVersionSetting, type ServerView, type Transport } from "$lib/api";
  import { envProblem } from "$lib/command";
  import { envChanges, type SettingsRow } from "$lib/packages";
  import { fieldsOf, fieldsProblem, sameTransport, toTransport } from "$lib/transport";
  import { mcpVersion, runsAs } from "$lib/words";
  import EnvRows from "./EnvRows.svelte";
  import McpVersionField from "./McpVersionField.svelte";
  import ModeFields from "./ModeFields.svelte";
  import Sheet from "./Sheet.svelte";

  let { server, onclose }: { server: ServerView; onclose: () => void } = $props();

  // svelte-ignore state_referenced_locally
  const target = server.target;
  const saved: string[] = target.type === "stdio" || target.type === "package" ? (target.env_keys ?? []) : [];
  const savedTransport: Transport | undefined =
    target.type === "stdio" || target.type === "package" ? target.transport : undefined;
  const savedVersion: McpVersionSetting =
    target.type === "stdio" || target.type === "package" ? (target.mcp_version ?? "auto") : "auto";
  // `saved` remembers each row's original name, so a rename keeps its value.
  let rows = $state<SettingsRow[]>(saved.map((name) => ({ name, value: "", saved: name })));
  let mode = $state(fieldsOf(savedTransport));
  let mcpVersionSetting = $state(savedVersion);
  // Open when a direct server's saved MCP version is not Automatic, so the
  // control the row's status points at is in view.
  let moreOpen = $state(savedVersion !== "auto" && savedTransport?.mode !== "http");
  let saving = $state(false);
  let error = $state<string | null>(null);

  const changes = $derived(envChanges(saved, rows));
  const envChanged = $derived(Object.keys(changes.env).length + Object.keys(changes.renames).length > 0);
  const modeError = $derived(fieldsProblem(mode));
  const modeChanged = $derived(modeError === null && !sameTransport(savedTransport, toTransport(mode)));
  // Only a direct server has an MCP version setting.
  const direct = $derived(mode.mode === "stdio");
  const versionChanged = $derived(direct && mcpVersionSetting !== savedVersion);
  const runs = $derived(runsAs(savedTransport));
  const version = $derived(mcpVersion(server));
  const canSave = $derived(
    !saving && envProblem(rows) === null && modeError === null && (envChanged || modeChanged || versionChanged),
  );

  async function save(e: SubmitEvent) {
    e.preventDefault();
    if (!canSave) return;
    saving = true;
    error = null;
    try {
      // One call, so one restart.
      await api.serverSetEnv(
        server.name,
        changes.env,
        changes.renames,
        modeChanged ? toTransport(mode) : undefined,
        versionChanged ? mcpVersionSetting : undefined,
      );
      onclose();
    } catch (err) {
      error = errorText(err);
    } finally {
      saving = false;
    }
  }
</script>

{#snippet footer()}
  <span class="warn">{server.enabled ? "Saving restarts the server." : "Used the next time it starts."}</span>
  <button class="btn quiet" type="button" onclick={onclose}>Cancel</button>
  <button class="btn primary" type="submit" form="server-settings" disabled={!canSave}>
    {saving ? "Saving…" : "Save"}
  </button>
{/snippet}

<Sheet title="Settings for {server.name}" width={540} {footer} {onclose}>
  <form id="server-settings" class="form" onsubmit={save}>
    {#if runs}<p class="runs">{runs}</p>{/if}
    {#if version}<p class="version">{version.dated}</p>{/if}
    <EnvRows
      bind:rows
      kept={saved}
      disabled={saving}
      hint="Keys and tokens the server reads, like GITHUB_TOKEN. Kept in your system keychain; mcpwarp never shows them again."
    />
    <div class="more">
      <button class="link" type="button" aria-expanded={moreOpen} onclick={() => (moreOpen = !moreOpen)}>
        {moreOpen ? "Fewer options" : "More options"}
      </button>
      {#if moreOpen}
        <ModeFields bind:fields={mode} disabled={saving} />
        {#if direct}<McpVersionField bind:value={mcpVersionSetting} disabled={saving} />{/if}
      {/if}
    </div>
    {#if error}<p class="save-error">{error}</p>{/if}
  </form>
</Sheet>

<style>
  .form {
    display: grid;
    gap: 14px;
  }
  .more {
    display: grid;
    gap: 14px;
  }
  .runs,
  .version {
    font-size: 13px;
    color: var(--ink-2);
  }
  .warn {
    margin-right: auto;
    font-size: 12px;
    color: var(--muted);
  }
  .save-error {
    padding: 10px 12px;
    border-radius: var(--r-sm);
    background: var(--bad-soft);
    color: var(--bad);
    font-size: 13px;
  }
</style>
