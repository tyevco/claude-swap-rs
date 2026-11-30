<script lang="ts">
  import AccountCard from "../lib/AccountCard.svelte";
  import AccountRow from "../lib/AccountRow.svelte";
  import PolicyEditor from "../lib/PolicyEditor.svelte";
  import { app } from "../lib/store.svelte";

  const active = $derived(app.snapshot?.accounts.find((a) => a.isActive));
  const others = $derived(app.snapshot?.accounts.filter((a) => !a.isActive) ?? []);
  let editActive = $state(false);
</script>

{#if !app.snapshot}
  <p class="muted">Reading accounts…</p>
{:else if app.snapshot.accounts.length === 0}
  <div class="empty card">
    <p>No managed accounts yet.</p>
    <button class="primary" onclick={() => (app.dialog = { kind: "add" })}>Add account…</button>
  </div>
{:else}
  {#if active}
    <AccountCard a={active}>
      {#snippet actions()}
        <button class="ghost" onclick={() => (editActive = !editActive)} aria-expanded={editActive}>Settings</button>
      {/snippet}
    </AccountCard>
    {#if editActive}<div class="editor card"><PolicyEditor a={active} /></div>{/if}
  {:else}
    <p class="muted">No managed account is active in Claude Code.</p>
  {/if}
  <div class="head">
    <h2>Other accounts</h2>
    <button class="ghost" onclick={() => (app.dialog = { kind: "add" })}>+ Add account</button>
  </div>
  <div class="list">
    {#each others as a (a.number)}
      <AccountRow {a} />
    {:else}
      <p class="muted">None.</p>
    {/each}
  </div>
{/if}

<style>
  .head {
    display: flex;
    align-items: baseline;
    justify-content: space-between;
  }
  .list {
    display: grid;
    gap: 6px;
  }
  .editor {
    margin-top: -1px;
    overflow: hidden;
  }
  .empty {
    padding: 24px;
    text-align: center;
  }
</style>
