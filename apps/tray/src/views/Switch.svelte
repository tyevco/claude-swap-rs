<script lang="ts">
  import { api } from "../lib/api";
  import AccountRow from "../lib/AccountRow.svelte";
  import { app, run } from "../lib/store.svelte";

  function switchTo(number: string, isActive: boolean) {
    if (!isActive) run(() => api.switchTo(number));
  }
</script>

<div class="bar">
  <button disabled={app.busy} onclick={() => run(() => api.switch("best"))} title="The account with the most quota left">Switch to best</button>
  <button disabled={app.busy} onclick={() => run(() => api.switch("next-available"))} title="Next in rotation, skipping accounts at their limit">Next available</button>
  <button disabled={app.busy} onclick={() => run(() => api.switch("rotate"))}>Rotate to next</button>
</div>
<p class="muted hint">Click an account to switch to it. A switch takes effect within ~30s; restart Claude Code to apply it at once.</p>
<div class="list">
  {#each app.snapshot?.accounts ?? [] as a (a.number)}
    <AccountRow {a} editable={false} onpick={() => switchTo(a.number, a.isActive)} />
  {/each}
</div>

<style>
  .bar {
    display: flex;
    gap: 8px;
    flex-wrap: wrap;
  }
  .hint {
    font-size: 12px;
  }
  .list {
    display: grid;
    gap: 6px;
  }
</style>
