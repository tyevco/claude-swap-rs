<script lang="ts">
  import { displayName, type AccountView } from "./api";
  import Badges from "./Badges.svelte";
  import UsageBar from "./UsageBar.svelte";
  import type { Snippet } from "svelte";

  let { a, actions }: { a: AccountView; actions?: Snippet } = $props();
</script>

<section class="card account" class:active={a.isActive}>
  <header>
    <span class="num mono">{a.number}</span>
    <div class="who">
      <div class="name">{displayName(a)}</div>
      <div class="sub muted">
        {#if a.alias}{a.email} · {/if}{a.org}{#if a.plan} · {a.plan}{/if}
      </div>
    </div>
    <div class="badges"><Badges {a} /></div>
  </header>
  {#if a.note}
    <p class="note">{a.note}</p>
  {:else if a.windows.length === 0}
    <p class="note muted">Usage unavailable</p>
  {:else}
    <div class="bars">
      {#each a.windows as w (w.label)}
        <UsageBar {w} />
      {/each}
    </div>
  {/if}
  <footer class="muted">
    <span>{a.age ? `read ${a.age}` : "not read yet"}</span>
    {#if a.spendPct !== null}<span>· spend {a.spendPct.toFixed(0)}%</span>{/if}
    <span class="spacer"></span>
    {@render actions?.()}
  </footer>
</section>

<style>
  .account {
    padding: 12px 14px;
  }
  .account.active {
    border-color: var(--accent);
  }
  header {
    display: flex;
    gap: 10px;
    align-items: flex-start;
    margin-bottom: 10px;
  }
  .num {
    font-weight: 600;
    color: var(--muted);
    min-width: 16px;
  }
  .who {
    flex: 1;
    min-width: 0;
  }
  .name {
    font-weight: 600;
    font-size: 14px;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .sub {
    font-size: 12px;
  }
  .badges {
    display: flex;
    flex-wrap: wrap;
    gap: 4px;
    justify-content: flex-end;
  }
  .bars {
    display: grid;
    gap: 6px;
  }
  .note {
    margin: 0;
    color: var(--warn);
  }
  footer {
    display: flex;
    gap: 6px;
    align-items: center;
    margin-top: 10px;
    font-size: 12px;
  }
  .spacer {
    flex: 1;
  }
</style>
