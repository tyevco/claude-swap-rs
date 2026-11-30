<script lang="ts">
  import { api, type AccountView, type PolicyField } from "./api";
  import { app, run } from "./store.svelte";

  let { a }: { a: AccountView } = $props();

  // Text fields edit a local copy, committed on Enter or blur.
  let alias = $state("");
  let threshold = $state("");
  let priority = $state("");
  $effect(() => {
    alias = a.alias;
    threshold = a.threshold === null ? "" : String(a.threshold);
    priority = a.priority ? String(a.priority) : "";
  });

  function set(field: PolicyField, value: unknown) {
    return run(() => api.setPolicy(a.number, field, value));
  }

  function commitNumber(field: "threshold" | "priority", text: string, current: number | null) {
    const trimmed = text.trim();
    const value = trimmed === "" ? null : Number(trimmed);
    if (value === current || (field === "priority" && value === null && current === 0)) return;
    if (value !== null && Number.isNaN(value)) return;
    set(field, value);
  }

  function onKey(e: KeyboardEvent) {
    if (e.key === "Enter") (e.currentTarget as HTMLInputElement).blur();
  }
</script>

<div class="policy">
  <label class="toggle">
    <input type="checkbox" checked={a.disabled} disabled={app.busy} onchange={(e) => set("disabled", e.currentTarget.checked)} />
    Disabled <span class="muted">(out of rotation)</span>
  </label>
  <label class="toggle">
    <input type="checkbox" checked={a.fallback} disabled={app.busy} onchange={(e) => set("fallback", e.currentTarget.checked)} />
    Fallback <span class="muted">(last resort)</span>
  </label>
  <label>
    Alias
    <input bind:value={alias} placeholder="none" onkeydown={onKey} onblur={() => alias.trim() !== a.alias && set("alias", alias.trim() || null)} />
  </label>
  <label>
    Threshold %
    <input class="num" bind:value={threshold} inputmode="decimal" placeholder="global" onkeydown={onKey}
      onblur={() => commitNumber("threshold", threshold, a.threshold)} />
  </label>
  <label>
    Priority
    <input class="num" bind:value={priority} inputmode="numeric" placeholder="0" onkeydown={onKey}
      onblur={() => commitNumber("priority", priority, a.priority)} />
  </label>
  <button class="danger ghost" onclick={() => (app.dialog = { kind: "remove", number: a.number })}>Remove…</button>
</div>

<style>
  .policy {
    display: flex;
    flex-wrap: wrap;
    gap: 8px 16px;
    align-items: center;
    padding: 10px 12px;
    border-top: 1px solid var(--border);
    background: var(--surface-2);
    border-radius: 0 0 var(--radius) var(--radius);
    font-size: 12px;
  }
  label {
    display: flex;
    gap: 6px;
    align-items: center;
  }
  input:not([type]) {
    width: 110px;
  }
  input.num {
    width: 64px;
  }
  button {
    margin-left: auto;
  }
</style>
