<script lang="ts">
  import { onMount } from "svelte";
  import { api } from "../lib/api";
  import { app, applyTheme, installUpdate, loadSettings, run, toast } from "../lib/store.svelte";

  let history = $state<string[]>([]);
  const s = $derived(app.settings);
  const u = $derived(app.update);

  async function checkUpdate() {
    try {
      app.update = await api.checkUpdate();
      if (app.update.phase === "upToDate") toast(`cswap ${app.update.current} is the latest version.`);
      else if (app.update.phase === "failed") toast(`Couldn't check for updates: ${app.update.error}`, true);
    } catch (e) {
      toast(String(e), true);
    }
  }

  function checkedAt(ts: number | null): string {
    return ts === null ? "not checked yet" : `checked ${new Date(ts * 1000).toLocaleString()}`;
  }

  onMount(async () => {
    await loadSettings();
    history = await api.history().catch(() => []);
  });

  async function toggleService(on: boolean) {
    if (await run(() => api.serviceAction(on ? "install" : "uninstall"))) {
      await loadSettings();
      app.snapshot = (await api.snapshot()) ?? app.snapshot;
    }
  }

  async function set(key: string, value: unknown) {
    if (await run(() => api.setSetting(key, value))) {
      await loadSettings();
      applyTheme();
    }
  }
</script>

{#if s}
  <h2>Appearance</h2>
  <div class="card group">
    <label class="row">
      <span>Theme</span>
      <select value={s.tray.theme} onchange={(e) => set("tray.theme", e.currentTarget.value)}>
        <option value="auto">Follow system</option>
        <option value="light">Light</option>
        <option value="dark">Dark</option>
      </select>
    </label>
  </div>

  <h2>Tray</h2>
  <div class="card group">
    <label class="row"><span>Show account name in title</span>
      <input type="checkbox" checked={s.tray.show_account_name} onchange={(e) => set("tray.show_account_name", e.currentTarget.checked)} /></label>
    <label class="row"><span>Title percentage</span>
      <select value={s.tray.title_pct} onchange={(e) => set("tray.title_pct", e.currentTarget.value)}>
        <option value="off">None</option>
        <option value="5h">Session (5h)</option>
        <option value="7d">Weekly (7d)</option>
        <option value="both">Both (5h · 7d)</option>
      </select></label>
    <label class="row"><span>Show reset countdown in title</span>
      <input type="checkbox" checked={s.tray.title_countdown} onchange={(e) => set("tray.title_countdown", e.currentTarget.checked)} /></label>
    <label class="row"><span>Show model limits in title</span>
      <input type="checkbox" checked={s.tray.title_scoped} onchange={(e) => set("tray.title_scoped", e.currentTarget.checked)} /></label>
    <label class="row"><span>Refresh interval</span>
      <select value={s.tray.refresh_interval} onchange={(e) => set("tray.refresh_interval", Number(e.currentTarget.value))}>
        <option value={30}>30 seconds</option>
        <option value={60}>60 seconds</option>
        <option value={300}>5 minutes</option>
      </select></label>
    <label class="row"><span>Start at login</span>
      <input type="checkbox" checked={s.startAtLogin} onchange={(e) => set("startAtLogin", e.currentTarget.checked)} /></label>
  </div>

  <h2>Auto-switch</h2>
  <div class="card group">
    <label class="row"><span>Auto-switch accounts <span class="muted">({s.service?.installed ? "the background service" : "runs while this app runs"})</span></span>
      <input type="checkbox" checked={s.service?.installed ? s.service.running : s.tray.auto_switch_enabled} onchange={(e) => set("tray.auto_switch_enabled", e.currentTarget.checked)} /></label>
    <label class="row"><span>Run auto-switch as a background service <span class="muted">(starts at login, without this app)</span></span>
      <input type="checkbox" checked={!!s.service?.installed} disabled={app.busy} onchange={(e) => toggleService(e.currentTarget.checked)} /></label>
    <label class="row"><span>Threshold</span>
      <span class="choices">
        {#each [80, 90, 95, 98] as pct (pct)}
          <button class:primary={s.autoswitch.threshold === pct} onclick={() => set("autoswitch.threshold", pct)}>{pct}%</button>
        {/each}
        <input type="number" min="40" max="99.9" value={s.autoswitch.threshold} onchange={(e) => set("autoswitch.threshold", e.currentTarget.value)} />
      </span></label>
    <label class="row"><span>Weekly threshold <span class="muted">(7d and model windows)</span></span>
      <input type="number" min="40" max="99.9" placeholder="same" value={s.autoswitch.weeklyThreshold ?? ""}
        onchange={(e) => set("autoswitch.weeklyThreshold", e.currentTarget.value || null)} /></label>
    <label class="row"><span>Strategy</span>
      <select value={s.autoswitch.strategy} onchange={(e) => set("autoswitch.strategy", e.currentTarget.value)}>
        {#each s.strategies as st (st)}<option value={st}>{st}</option>{/each}
      </select></label>
    <label class="row"><span>Model limits <span class="muted">(e.g. Fable, or all)</span></span>
      <input placeholder="none" value={s.autoswitch.model ?? ""} onchange={(e) => set("autoswitch.model", e.currentTarget.value.trim() || null)} /></label>
    <p class="muted note">Cooldown {s.autoswitch.cooldownSeconds.toFixed(0)}s · hysteresis {s.autoswitch.hysteresisPct}% · poll every {s.autoswitch.intervalSeconds.toFixed(0)}s. Shared with <code>cswap auto</code> and <code>cswap config</code>.</p>
  </div>

  <h2>Updates</h2>
  <div class="card group">
    <label class="row"><span>Check for updates automatically <span class="muted">(at launch and every 6 hours)</span></span>
      <input type="checkbox" checked={s.tray.check_for_updates} onchange={(e) => set("tray.check_for_updates", e.currentTarget.checked)} /></label>
    {#if u}
      <div class="row">
        <span>
          cswap {u.current}
          <span class="muted">
            · {u.phase === "checking" ? "checking…"
              : u.phase === "installing" ? `installing ${u.version}…`
              : u.phase === "available" ? `${u.version} is available`
              : u.phase === "upToDate" ? "up to date"
              : u.phase === "failed" ? "the last check failed"
              : "not checked yet"}
            {#if u.phase !== "checking" && u.phase !== "idle"}({checkedAt(u.checkedAt)}){/if}
          </span>
        </span>
        <span class="choices">
          {#if u.phase === "available"}
            <button class="primary" onclick={installUpdate}>{u.installable ? "Install & restart" : "Release page…"}</button>
          {/if}
          <button disabled={u.phase === "checking" || u.phase === "installing"} onclick={checkUpdate}>Check for updates</button>
        </span>
      </div>
      {#if u.error}<p class="note error">{u.error}</p>{/if}
      {#if u.manual}<p class="muted note">{u.manual}</p>{/if}
      {#if u.serviceNote}<p class="muted note">{u.serviceNote}</p>{/if}
    {/if}
  </div>

  <h2>Switch history</h2>
  <div class="card group">
    {#each history as h (h)}<div class="mono hist">{h}</div>{:else}<div class="muted">No switches logged yet</div>{/each}
    <div class="row"><span class="muted path">{s.logPath}</span><button onclick={() => run(() => api.openLog())}>Open log…</button></div>
  </div>
{:else}
  <p class="muted">Loading settings…</p>
{/if}

<style>
  .group {
    padding: 4px 12px;
  }
  .row {
    display: flex;
    justify-content: space-between;
    align-items: center;
    gap: 12px;
    padding: 6px 0;
    min-height: 34px;
  }
  .row + .row {
    border-top: 1px solid var(--border);
  }
  .choices {
    display: flex;
    gap: 4px;
    align-items: center;
  }
  input[type="number"] {
    width: 70px;
  }
  .note {
    font-size: 12px;
    margin: 6px 0;
  }
  .hist {
    padding: 3px 0;
    font-size: 12px;
  }
  .path {
    font-size: 11px;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  code {
    font-size: 11px;
  }
  .error {
    color: var(--crit);
  }
</style>
