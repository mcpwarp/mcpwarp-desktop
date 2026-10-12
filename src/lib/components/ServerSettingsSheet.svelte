<script lang="ts">
  // A server's settings (env vars), for servers that run on this computer.
  // Values never come back from Rust: saved ones show as empty fields that
  // keep their value unless something is typed.
  import { api, errorText, type ServerView } from "$lib/api";
  import { envProblem } from "$lib/command";
  import { envChanges, type SettingsRow } from "$lib/packages";
  import EnvRows from "./EnvRows.svelte";
  import Sheet from "./Sheet.svelte";

  let { server, onclose }: { server: ServerView; onclose: () => void } = $props();

  // svelte-ignore state_referenced_locally
  const saved: string[] =
    server.target.type === "stdio" || server.target.type === "package" ? (server.target.env_keys ?? []) : [];
  // `saved` remembers each row's original name, so a rename keeps its value.
  let rows = $state<SettingsRow[]>(saved.map((name) => ({ name, value: "", saved: name })));
  let saving = $state(false);
  let error = $state<string | null>(null);

  const changes = $derived(envChanges(saved, rows));
  const canSave = $derived(
    !saving &&
      envProblem(rows) === null &&
      Object.keys(changes.env).length + Object.keys(changes.renames).length > 0,
  );

  async function save(e: SubmitEvent) {
    e.preventDefault();
    if (!canSave) return;
    saving = true;
    error = null;
    try {
      await api.serverSetEnv(server.name, changes.env, changes.renames);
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
    <EnvRows
      bind:rows
      kept={saved}
      disabled={saving}
      hint="Keys and tokens the server reads, like GITHUB_TOKEN. Kept in your system keychain; mcpwarp never shows them again."
    />
    {#if error}<p class="save-error">{error}</p>{/if}
  </form>
</Sheet>

<style>
  .form {
    display: grid;
    gap: 14px;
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
