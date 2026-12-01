<script lang="ts">
  import { onMount } from "svelte";
  import { api, on, trayName, type EngineView, type Intent, type SettingsView, type SnapshotView, type UpdateView, type ViewName } from "./lib/api";
  import Dialogs from "./lib/Dialogs.svelte";
  import UpdateBanner from "./lib/UpdateBanner.svelte";
  import { app, applyTheme, loadSettings, run, setEngine } from "./lib/store.svelte";
  import Auto from "./views/Auto.svelte";
  import Overview from "./views/Overview.svelte";
  import Settings from "./views/Settings.svelte";
  import Switch from "./views/Switch.svelte";
  import Watch from "./views/Watch.svelte";

  const tabs: { id: ViewName; label: string }[] = [
    { id: "overview", label: "Overview" },
    { id: "switch", label: "Switch" },
    { id: "watch", label: "Watch" },
    { id: "auto", label: "Auto" },
    { id: "settings", label: "Settings" },
  ];
  let view = $state<ViewName>("overview");
  const engine = $derived(app.snapshot?.engine);

  function follow(intent: Intent | null) {
    if (!intent) return;
    view = intent.view;
    if (intent.dialog === "add-token") app.dialog = { kind: "add-token" };
    if (intent.dialog === "remove" && intent.number) app.dialog = { kind: "remove", number: intent.number };
  }

  // Esc and Cmd/Ctrl+W hide the window to the tray (the app menu's
  // Cmd/Ctrl+W does too). Esc closes an open dialog first.
  function onKey(e: KeyboardEvent) {
    const closeKey = (e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "w";
    if (closeKey || (e.key === "Escape" && !app.dialog && !e.defaultPrevented)) {
      e.preventDefault();
      api.hideWindow();
    }
  }

  async function connect() {
    app.ready = true;
    await loadSettings();
    follow(await api.takeIntent());
    app.snapshot = await api.snapshot().catch(() => app.snapshot);
  }

  onMount(() => {
    applyTheme();
    const unlisten = [
      on<SnapshotView>("snapshot", (s) => (app.snapshot = s)),
      on<EngineView>("engine", setEngine),
      on<SettingsView>("settings", (s) => {
        app.settings = s;
        applyTheme();
      }),
      on<Intent>("navigate", () => api.takeIntent().then(follow)),
      on("core-ready", connect),
      on<string>("core-error", (e) => (app.startupError = e)),
      on<UpdateView>("update", (u) => (app.update = u)),
    ];
    api.updateStatus().then((u) => (app.update = u));
    api.status().then((s) => {
      if (s.ready) connect();
      else app.startupError = s.error;
    });
    return () => unlisten.forEach((p) => p.then((f) => f()));
  });
</script>

<div class="shell">
  <header>
    <nav>
      {#each tabs as t (t.id)}
        <button class="tab" class:on={view === t.id} onclick={() => (view = t.id)}>{t.label}</button>
      {/each}
    </nav>
    <div class="status">
      {#if engine}
        <span
          class="badge"
          class:ok={engine.running && !engine.dryRun}
          class:crit={engine.attention}
          title={engine.failure ?? engine.health}
        >
          {engine.host === "service"
            ? engine.running ? "auto: service" : "auto: service stopped"
            : engine.running ? (engine.dryRun ? "auto: dry-run" : "auto: live") : engine.enabled ? "auto: stopped" : "auto: off"}
        </span>
      {/if}
      <button class="ghost" title="Refresh usage" disabled={!app.ready || app.busy} onclick={() => run(async () => (app.snapshot = await api.refresh() ?? app.snapshot))}>↻</button>
      <button class="ghost hide" title="Hide to the {trayName} (Esc, ⌘W / Ctrl+W). cswap keeps running there." onclick={() => api.hideWindow()}>Hide to {trayName}</button>
    </div>
  </header>

  <main>
    <UpdateBanner />
    {#if app.startupError}
      <div class="card error">
        <strong>cswap could not open the account store.</strong>
        <p>{app.startupError}</p>
      </div>
    {:else if !app.ready}
      <p class="muted">Starting…</p>
    {:else if view === "overview"}
      <Overview />
    {:else if view === "switch"}
      <Switch />
    {:else if view === "watch"}
      <Watch />
    {:else if view === "auto"}
      <Auto />
    {:else}
      <Settings />
    {/if}
  </main>

  {#if engine && view !== "auto" && view !== "settings"}
    <footer class="muted">{engine.health}</footer>
  {/if}
</div>

{#if app.toast}
  <div class="toast card" class:error={app.toast.error} role="status">{app.toast.text}</div>
{/if}
<Dialogs />
<svelte:window onkeydown={onKey} />

<style>
  .shell {
    display: flex;
    flex-direction: column;
    height: 100%;
  }
  header {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    padding: 8px 12px;
    border-bottom: 1px solid var(--border);
    background: var(--surface);
  }
  nav {
    display: flex;
    gap: 2px;
    overflow-x: auto;
  }
  .tab {
    border: none;
    background: transparent;
    padding: 4px 10px;
    border-radius: 6px;
    color: var(--muted);
  }
  .tab.on {
    background: var(--accent-soft);
    color: var(--accent);
    font-weight: 600;
  }
  .status {
    display: flex;
    gap: 6px;
    align-items: center;
  }
  .hide {
    white-space: nowrap;
    font-size: 12px;
  }
  main {
    flex: 1;
    overflow-y: auto;
    padding: 12px 16px 20px;
  }
  footer {
    padding: 4px 16px;
    font-size: 11px;
    border-top: 1px solid var(--border);
  }
  .error {
    padding: 14px;
    border-color: var(--crit);
  }
  .toast {
    position: fixed;
    bottom: 28px;
    left: 50%;
    transform: translateX(-50%);
    max-width: min(520px, calc(100vw - 32px));
    padding: 8px 14px;
    white-space: pre-wrap;
    z-index: 20;
  }
  .toast.error {
    border-color: var(--crit);
    color: var(--crit);
  }
</style>
