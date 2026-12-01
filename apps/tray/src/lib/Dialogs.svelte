<script lang="ts">
  import { api, displayName } from "./api";
  import { app, run } from "./store.svelte";

  let email = $state("");
  let token = $state("");

  const target = $derived(
    app.dialog?.kind === "remove" ? app.snapshot?.accounts.find((a) => a.number === app.dialog?.number) : undefined,
  );

  function close() {
    app.dialog = null;
    email = "";
    token = "";
  }

  async function addToken(e: SubmitEvent) {
    e.preventDefault();
    if (await run(() => api.addToken(email, token))) close();
  }

  async function remove() {
    const number = app.dialog?.number;
    if (number && (await run(() => api.remove(number)))) close();
  }

  function onKey(e: KeyboardEvent) {
    // preventDefault tells the window's Esc-to-hide that this Esc was used.
    if (e.key === "Escape" && app.dialog) {
      e.preventDefault();
      close();
    }
  }
</script>

<svelte:window onkeydown={onKey} />

{#if app.dialog}
  <div class="scrim" role="presentation" onclick={(e) => e.target === e.currentTarget && close()}>
    <div class="dialog card" role="dialog" aria-modal="true">
      {#if app.dialog.kind === "add"}
        <h3>Add account</h3>
        <div class="choices">
          <button onclick={() => run(() => api.login(), "Finish the sign-in in the terminal window.").then((ok) => ok && close())}>
            <strong>Sign in to another account…</strong>
            <span class="muted">Opens a terminal running <code>cswap login</code></span>
          </button>
          <button onclick={() => run(() => api.addFromCurrent()).then((ok) => ok && close())}>
            <strong>From current login</strong>
            <span class="muted">Stores the account Claude Code is signed in to</span>
          </button>
          <button onclick={() => (app.dialog = { kind: "add-token" })}>
            <strong>From setup-token…</strong>
            <span class="muted">A token from <code>claude setup-token</code></span>
          </button>
        </div>
        <div class="actions"><button onclick={close}>Cancel</button></div>
      {:else if app.dialog.kind === "add-token"}
        <h3>Add account from setup-token</h3>
        <form onsubmit={addToken}>
          <label>Email for this token <input bind:value={email} type="email" placeholder="you@example.com" /></label>
          <label>Setup token <input bind:value={token} type="password" placeholder="sk-ant-oat01-…" autocomplete="off" /></label>
          <div class="actions">
            <button type="button" onclick={close}>Cancel</button>
            <button class="primary" type="submit" disabled={app.busy || !token.trim()}>Add</button>
          </div>
        </form>
      {:else if app.dialog.kind === "remove"}
        <h3>Remove account {app.dialog.number}?</h3>
        <p>
          {#if target}<strong>{displayName(target)}</strong>{#if target.alias} ({target.email}){/if}<br />{/if}
          <span class="muted">Its stored login is deleted. Claude Code's own login is not touched.</span>
        </p>
        <div class="actions">
          <button onclick={close}>Cancel</button>
          <button class="primary" disabled={app.busy} onclick={remove}>Remove</button>
        </div>
      {/if}
    </div>
  </div>
{/if}

<style>
  .scrim {
    position: fixed;
    inset: 0;
    background: rgb(0 0 0 / 0.35);
    display: grid;
    place-items: center;
    z-index: 10;
  }
  .dialog {
    width: min(420px, calc(100vw - 32px));
    padding: 16px 18px;
  }
  h3 {
    margin: 0 0 12px;
    font-size: 15px;
  }
  .choices {
    display: grid;
    gap: 8px;
  }
  .choices button {
    display: grid;
    text-align: left;
    padding: 8px 12px;
    gap: 2px;
  }
  form {
    display: grid;
    gap: 10px;
  }
  label {
    display: grid;
    gap: 4px;
    font-size: 12px;
  }
  .actions {
    display: flex;
    justify-content: flex-end;
    gap: 8px;
    margin-top: 14px;
  }
  p {
    margin: 0;
  }
  code {
    font-size: 11px;
  }
</style>
