<script lang="ts">
  // A newer release on offer, above every view until installed or dismissed.
  import { app, installUpdate } from "./store.svelte";

  const u = $derived(app.update);
  const shown = $derived(
    !!u?.version &&
      (u.phase === "installing" || (u.phase === "available" && app.updateDismissed !== u.version)),
  );
</script>

{#if u && shown}
  <div class="card banner" role="status">
    {#if u.phase === "installing"}
      <span>Installing cswap {u.version}{u.progress !== null ? ` (${Math.round(u.progress * 100)}%)` : "…"}. cswap restarts when it is done.</span>
    {:else}
      <span>
        cswap {u.version} is available.
        {#if u.error}<span class="error">{u.error}</span>{/if}
      </span>
      <span class="actions">
        {#if u.installable}
          <button class="primary" onclick={installUpdate}>{u.error ? "Try again" : "Install & restart"}</button>
        {:else}
          <button class="primary" title={u.manual ?? ""} onclick={installUpdate}>Release page…</button>
        {/if}
        <button class="ghost" onclick={() => (app.updateDismissed = u.version)}>Later</button>
      </span>
    {/if}
  </div>
{/if}

<style>
  .banner {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding: 8px 12px;
    margin-bottom: 12px;
    border-color: var(--accent);
  }
  .actions {
    display: flex;
    gap: 6px;
    flex-shrink: 0;
  }
  .error {
    display: block;
    color: var(--crit);
    font-size: 12px;
  }
</style>
