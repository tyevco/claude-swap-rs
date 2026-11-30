<script lang="ts">
  import type { AccountView } from "./api";

  let { a }: { a: AccountView } = $props();
</script>

{#if a.isActive}<span class="badge accent">active</span>{/if}
{#if a.disabled}<span class="badge">disabled</span>{/if}
{#if a.fallback}<span class="badge warn">fallback</span>{/if}
{#if a.threshold !== null}<span class="badge">th {a.threshold}%</span>{/if}
{#if a.priority !== 0}<span class="badge">priority {a.priority}</span>{/if}
{#if a.kind === "api_key"}<span class="badge">API key</span>{/if}
{#if a.rejected !== null}<span class="badge crit">rejected{a.rejected ? ` · ${a.rejected}` : ""}</span>{/if}
{#if a.loginNote}<span class="badge crit">{a.loginNote}</span>{/if}
