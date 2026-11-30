<script lang="ts">
  import { api } from "../lib/api";
  import AccountCard from "../lib/AccountCard.svelte";
  import { app, run } from "../lib/store.svelte";

  // Hands-off by default; "Switch" arms one click, then you keep watching.
  let selecting = $state(false);

  function pick(number: string) {
    selecting = false;
    run(() => api.switchTo(number));
  }
</script>

<div class="bar">
  <span class="muted">{selecting ? "Switch to which account?" : "Watching all accounts"}{app.snapshot ? ` · ${app.snapshot.engine.health}` : ""}</span>
  <button onclick={() => (selecting = !selecting)} class:primary={selecting}>{selecting ? "Cancel" : "Switch…"}</button>
</div>
<div class="grid">
  {#each app.snapshot?.accounts ?? [] as a (a.number)}
    <div class="cell" class:pickable={selecting && !a.isActive}>
      <AccountCard {a}>
        {#snippet actions()}
          {#if selecting && !a.isActive}<button class="primary" onclick={() => pick(a.number)}>Switch here</button>{/if}
        {/snippet}
      </AccountCard>
    </div>
  {/each}
</div>

<style>
  .bar {
    display: flex;
    justify-content: space-between;
    align-items: center;
    margin-bottom: 10px;
    gap: 8px;
  }
  .grid {
    display: grid;
    grid-template-columns: repeat(auto-fill, minmax(320px, 1fr));
    gap: 8px;
  }
  .cell.pickable :global(.account) {
    border-style: dashed;
  }
</style>
