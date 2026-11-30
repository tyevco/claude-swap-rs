<script lang="ts">
  import { displayName, type AccountView } from "./api";
  import Badges from "./Badges.svelte";
  import PolicyEditor from "./PolicyEditor.svelte";
  import UsageBar from "./UsageBar.svelte";
  import type { Snippet } from "svelte";

  let {
    a,
    editable = true,
    onpick,
    action,
  }: { a: AccountView; editable?: boolean; onpick?: () => void; action?: Snippet } = $props();
  let open = $state(false);
  const bars = $derived(a.windows.slice(0, 3));
</script>

<div class="card row" class:active={a.isActive} class:dim={a.disabled}>
  <div class="line">
    <button class="main ghost" onclick={() => (onpick ? onpick() : editable && (open = !open))} disabled={!onpick && !editable}>
      <span class="num mono">{a.number}</span>
      <span class="name">{displayName(a)}</span>
      <span class="badges"><Badges {a} /></span>
    </button>
    <div class="usage">
      {#if a.note}
        <span class="note" title={a.note}>{a.note.split(" — ")[0]}</span>
      {:else if bars.length === 0}
        <span class="muted">usage unavailable</span>
      {:else}
        {#each bars as w (w.label)}<UsageBar {w} compact />{/each}
      {/if}
    </div>
    {@render action?.()}
    {#if editable}
      <button class="ghost more" title="Account settings" aria-expanded={open} onclick={() => (open = !open)}>⋯</button>
    {/if}
  </div>
  {#if open && editable}<PolicyEditor {a} />{/if}
</div>

<style>
  .row.active {
    border-color: var(--accent);
  }
  .row.dim .line {
    opacity: 0.6;
  }
  .line {
    display: flex;
    align-items: center;
    gap: 10px;
    padding: 6px 8px 6px 4px;
  }
  .main {
    display: flex;
    gap: 8px;
    align-items: center;
    flex: 1 1 45%;
    min-width: 0;
    text-align: left;
    padding: 2px 6px;
  }
  .main:disabled {
    opacity: 1;
  }
  .num {
    color: var(--muted);
    width: 16px;
    flex: none;
  }
  .name {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .badges {
    display: flex;
    gap: 4px;
    flex-wrap: wrap;
  }
  .usage {
    flex: 1 1 40%;
    display: grid;
    gap: 2px;
    min-width: 140px;
  }
  .note {
    color: var(--warn);
    font-size: 12px;
  }
  .more {
    font-size: 16px;
    line-height: 1;
    padding: 2px 6px;
  }
</style>
