<script lang="ts">
  import { severity, type WindowView } from "./api";

  let { w, compact = false }: { w: WindowView; compact?: boolean } = $props();
  const pct = $derived(w.pct === null ? 0 : Math.max(0, Math.min(100, w.pct)));
  const sev = $derived(severity(w.pct, w.line));
</script>

<div class="bar" class:compact title={w.ahead ? "Ahead of the weekly pace" : undefined}>
  <span class="label">{w.label}</span>
  <div class="track" role="meter" aria-label="{w.label} usage" aria-valuenow={w.pct ?? undefined} aria-valuemin="0" aria-valuemax="100">
    <div class="fill {sev}" style="width: {pct}%"></div>
    {#if w.pacePct !== null}
      <div class="pace" style="left: {Math.min(100, w.pacePct)}%" title="On schedule: {w.pacePct.toFixed(0)}%"></div>
    {/if}
    {#if w.line < 100}
      <div class="tick" style="left: {w.line}%" title="Switch line {w.line}%"></div>
    {/if}
  </div>
  <span class="figure mono">
    {#if w.resetPassed}?{:else if w.pct !== null}{w.pct.toFixed(0)}%{/if}
    {#if w.ahead}<span class="ahead" title="Ahead of pace">▲</span>{/if}
  </span>
  {#if !compact}
    <span class="reset muted mono">{w.resetPassed ? "reset" : w.resetIn ? `↻ ${w.resetIn}` : ""}</span>
  {/if}
</div>

<style>
  .bar {
    display: grid;
    grid-template-columns: 44px 1fr 48px 72px;
    align-items: center;
    gap: 8px;
    height: 20px;
  }
  .bar.compact {
    grid-template-columns: 28px 1fr 40px;
    gap: 6px;
    height: 16px;
    font-size: 12px;
  }
  .label {
    color: var(--muted);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .track {
    position: relative;
    height: 6px;
    border-radius: 3px;
    background: var(--track);
  }
  .fill {
    height: 100%;
    border-radius: 3px;
    transition: width 0.3s ease;
  }
  .fill.ok {
    background: var(--ok);
  }
  .fill.warn {
    background: var(--warn);
  }
  .fill.crit {
    background: var(--crit);
  }
  .tick {
    position: absolute;
    top: -3px;
    width: 2px;
    height: 12px;
    margin-left: -1px;
    background: var(--tick);
    opacity: 0.7;
    border-radius: 1px;
  }
  .pace {
    position: absolute;
    top: -2px;
    width: 0;
    height: 0;
    margin-left: -4px;
    border-left: 4px solid transparent;
    border-right: 4px solid transparent;
    border-top: 5px solid var(--muted);
  }
  .figure {
    text-align: right;
  }
  .ahead {
    color: var(--warn);
    font-size: 9px;
    margin-left: 2px;
  }
  .reset {
    font-size: 12px;
  }
</style>
