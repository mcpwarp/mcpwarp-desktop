<script lang="ts">
  import { app } from "$lib/state.svelte";
  import { clock, formatCode } from "$lib/words";
  import Mark from "./Mark.svelte";
  import CopyButton from "./CopyButton.svelte";
  import { fade } from "svelte/transition";

  let usePat = $state(false);
  let token = $state("");
  let patError = $state<string | null>(null);
  let patBusy = $state(false);

  async function submitPat(e: SubmitEvent) {
    e.preventDefault();
    patBusy = true;
    patError = await app.usePat(token);
    patBusy = false;
    if (!patError) token = "";
  }

  const failTitle: Record<string, string> = {
    expired: "The code expired",
    denied: "Sign-in was declined",
    network: "Can't reach mcpwarp",
    error: "Sign-in didn't finish",
  };

  const waiting = $derived(app.signIn.phase === "waiting");
  $effect(() => {
    if (waiting) return app.layer(() => app.cancelSignIn());
  });
  $effect(() => {
    if (usePat) return app.layer(() => ((usePat = false), (patError = null)));
  });
</script>

<main class="signin">
  {#if app.signIn.phase === "waiting"}
    {@const flow = app.signIn.flow}
    {@const left = app.signIn.expiresAt - app.now}
    <section class="card" in:fade={{ duration: 160 }}>
      <p class="eyebrow">Approve this computer</p>
      <p class="lead">Check that your browser shows the same code, then approve it.</p>
      <div class="code selectable">{formatCode(flow.user_code)}</div>
      <div class="row">
        <CopyButton text={flow.user_code} label="Copy code" size="normal" />
        <button class="btn primary" type="button" onclick={() => app.open(flow.verification_url)}>
          Open browser
        </button>
      </div>
      <div class="waiting">
        <span class="spinner" aria-hidden="true"></span>
        <span>Waiting for you to approve…</span>
      </div>
      <p class="hint">
        {#if left > 0}Code works for {clock(left)} more.{:else}Code expired.{/if}
        <button class="link" type="button" onclick={() => app.cancelSignIn()}>Cancel</button>
      </p>
    </section>
  {:else if app.signIn.phase === "failed"}
    {@const fail = app.signIn}
    <section class="card" in:fade={{ duration: 160 }}>
      <Mark size={44} />
      <h1 class="title">{failTitle[fail.kind]}</h1>
      <p class="lead">{fail.message}</p>
      <div class="row">
        <button class="btn primary big" type="button" onclick={() => app.beginSignIn()}>Try again</button>
        <button class="btn quiet big" type="button" onclick={() => (app.signIn = { phase: "idle" })}>
          Back
        </button>
      </div>
    </section>
  {:else}
    <section class="card hero" in:fade={{ duration: 160 }}>
      <Mark size={64} live={app.signIn.phase === "starting"} />
      <h1 class="title">mcpwarp</h1>
      {#if app.signInRejected}
        <p class="lead">mcpwarp is no longer signed in on this computer. Sign in again to bring your servers back online.</p>
      {:else}
        <p class="lead">Give the MCP servers on your computer a secure public address, so Claude can use them from anywhere.</p>
      {/if}

      {#if !usePat}
        <button
          class="btn primary big wide"
          type="button"
          disabled={app.signIn.phase === "starting"}
          onclick={() => app.beginSignIn()}
        >
          {app.signIn.phase === "starting" ? "Opening sign-in…" : "Sign in"}
        </button>
        <button class="link small" type="button" onclick={() => (usePat = true)}>
          Use an access token instead
        </button>
      {:else}
        <form class="pat" onsubmit={submitPat}>
          <div class="field">
            <label for="pat">Access token</label>
            <!-- svelte-ignore a11y_autofocus -->
            <input
              id="pat"
              class="input mono"
              type="password"
              placeholder="mcpwarp_pat_…"
              autocomplete="off"
              spellcheck="false"
              autofocus
              bind:value={token}
              aria-invalid={patError ? "true" : undefined}
            />
            {#if patError}
              <p class="error-text">{patError}</p>
            {:else}
              <p class="hint">
                Create one on the
                <button class="link" type="button" onclick={() => app.openTarget("dashboard")}>dashboard</button>.
                It stays in your system keychain.
              </p>
            {/if}
          </div>
          <div class="row">
            <button class="btn primary" type="submit" disabled={!token.trim() || patBusy}>Sign in</button>
            <button class="btn quiet" type="button" onclick={() => ((usePat = false), (patError = null))}>
              Back
            </button>
          </div>
        </form>
      {/if}
    </section>
  {/if}
</main>

<style>
  .signin {
    height: 100%;
    display: grid;
    place-items: center;
    padding: 32px;
  }
  .card {
    width: min(440px, 100%);
    display: flex;
    flex-direction: column;
    align-items: center;
    text-align: center;
    gap: 14px;
  }
  .title {
    font-size: 30px;
    letter-spacing: -0.02em;
    margin-top: 6px;
  }
  .lead {
    color: var(--ink-2);
    font-size: 15px;
    max-width: 36ch;
    text-wrap: balance;
  }
  .hero .lead {
    margin-bottom: 14px;
  }
  .wide {
    min-width: 220px;
  }
  .small {
    font-size: 13px;
  }
  .eyebrow {
    font-family: var(--font-display);
    font-weight: 600;
    font-size: 13px;
    color: var(--warp);
    letter-spacing: 0.02em;
  }
  .code {
    font-family: var(--font-mono);
    font-size: 46px;
    font-weight: 600;
    letter-spacing: 0.12em;
    padding: 18px 28px 18px calc(28px + 0.12em);
    margin: 8px 0 4px;
    border-radius: var(--r-lg);
    background: var(--surface);
    border: 1px solid var(--line);
    box-shadow: var(--shadow);
    cursor: text;
  }
  .row {
    display: flex;
    gap: 10px;
    justify-content: center;
  }
  .waiting {
    display: flex;
    align-items: center;
    gap: 10px;
    margin-top: 18px;
    color: var(--ink-2);
  }
  .spinner {
    width: 14px;
    height: 14px;
    border-radius: 50%;
    border: 2px solid var(--line-strong);
    border-top-color: var(--warp);
    animation: spin 0.9s linear infinite;
  }
  @keyframes spin {
    to {
      transform: rotate(360deg);
    }
  }
  .pat {
    width: 100%;
    display: grid;
    gap: 14px;
    text-align: left;
  }
  .pat .row {
    justify-content: flex-start;
  }
</style>
