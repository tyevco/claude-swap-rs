<script lang="ts">
  import { onDestroy, onMount } from "svelte";
  import { api, on, severity, type LogEntry, type ServiceAction } from "../lib/api";
  import AccountCard from "../lib/AccountCard.svelte";
  import { app, loadSettings, run, setEngine } from "../lib/store.svelte";

  let log = $state<LogEntry[]>([]);
  let showQuiet = $state(false);
  let confirmLive = $state(false);
  let logBox: HTMLDivElement | undefined = $state();

  const snap = $derived(app.snapshot);
  const engine = $derived(snap?.engine);
  const active = $derived(snap?.accounts.find((a) => a.isActive));
  const live = $derived(!!engine?.running && !engine.dryRun);
  const service = $derived(engine?.host === "service" ? engine.service : null);
  const shown = $derived(showQuiet ? log : log.filter((e) => e.role !== "muted" || e.kind === "note"));
  const auto = $derived(app.settings?.autoswitch);

  async function watch(open: boolean) {
    try {
      setEngine(await api.watchAuto(open));
    } catch {
      /* the badge shows the engine's state either way */
    }
  }

  const unlisten = [
    on<LogEntry>("engine-event", (e) => {
      log = [...log.slice(-499), e];
      queueMicrotask(() => logBox?.scrollTo({ top: logBox.scrollHeight }));
    }),
    on<{ view: string }>("navigate", (i) => i.view === "auto" && watch(true)),
    on("window-hidden", () => watch(false)),
  ];

  onMount(async () => {
    log = await api.autoLog().catch(() => []);
    await watch(true);
    logBox?.scrollTo({ top: logBox.scrollHeight });
  });

  onDestroy(() => {
    unlisten.forEach((p) => p.then((f) => f()));
    watch(false);
  });

  async function setLive(on: boolean) {
    confirmLive = false;
    await run(async () => setEngine(await api.setAutoSwitch(on, true)), on ? "Auto-switch is live" : "Back to dry-run");
    loadSettings();
  }

  async function serviceDo(action: ServiceAction) {
    await run(async () => {
      const msg = await api.serviceAction(action);
      app.snapshot = (await api.snapshot()) ?? app.snapshot;
      return msg;
    });
    loadSettings();
  }

  async function checkNow() {
    await run(async () => {
      const entries = await api.checkOnce();
      log = [...log, ...entries].slice(-500);
      queueMicrotask(() => logBox?.scrollTo({ top: logBox.scrollHeight }));
    });
  }

  async function setCore(key: string, value: unknown) {
    if (await run(() => api.setSetting(key, value))) loadSettings();
  }
</script>

<div class="top">
  {#if service}
    <span class="mode badge" class:live={service.running} class:accent={!service.running}>{service.running ? "SERVICE" : "SERVICE STOPPED"}</span>
  {:else}
    <span class="mode badge" class:live class:accent={!live}>{live ? "LIVE" : engine?.running ? "DRY-RUN" : "STOPPED"}</span>
  {/if}
  <div class="summary">
    {#if auto}
      <label>Strategy
        <select value={auto.strategy} onchange={(e) => setCore("autoswitch.strategy", e.currentTarget.value)}>
          {#each app.settings?.strategies ?? [] as s (s)}<option value={s}>{s}</option>{/each}
        </select>
      </label>
      <label>Threshold
        <input type="number" min="40" max="99.9" step="1" value={auto.threshold}
          onchange={(e) => setCore("autoswitch.threshold", e.currentTarget.value)} />%
      </label>
      <label>Weekly
        <input type="number" min="40" max="99.9" step="1" placeholder="same" value={auto.weeklyThreshold ?? ""}
          onchange={(e) => setCore("autoswitch.weeklyThreshold", e.currentTarget.value || null)} />%
      </label>
      <span class="muted">poll every {auto.intervalSeconds.toFixed(0)}s</span>
    {/if}
  </div>
  <button onclick={checkNow} disabled={app.busy} title="One dry-run check: what auto-switch would do now">Check now</button>
  {#if service}
    <!-- The service hosts the engine; its controls are below. -->
  {:else if live}
    <button onclick={() => setLive(false)} disabled={app.busy}>Back to dry-run</button>
  {:else}
    <button class="primary" onclick={() => (confirmLive = true)} disabled={app.busy}>Go live…</button>
  {/if}
</div>
{#if service}
  <div class="service card">
    <div class="svc-head">
      <strong>Background service</strong>
      <span class="muted">{service.manager} · {service.running ? `running${service.pid ? ` (pid ${service.pid})` : ""}` : service.state ?? "stopped"}{service.version ? ` · ${service.version}` : ""}</span>
    </div>
    {#if service.exe}<div class="muted path">Runs <code>{service.exe} auto --json</code></div>{/if}
    <div class="muted path">Log <code>{service.log}</code></div>
    {#each service.warnings as w (w)}<p class="failure">{w}</p>{/each}
    <div class="actions">
      {#if service.running}
        <button onclick={() => serviceDo("stop")} disabled={app.busy}>Stop</button>
        <button onclick={() => serviceDo("restart")} disabled={app.busy}>Restart</button>
      {:else}
        <button class="primary" onclick={() => serviceDo("start")} disabled={app.busy}>Start</button>
      {/if}
      <button onclick={() => serviceDo("uninstall")} disabled={app.busy} title="Remove the service; auto-switch moves back into this app">Uninstall</button>
    </div>
    <p class="muted note">Auto-switch runs as <code>cswap service</code>, at login and without this app. This app shows its decisions and never runs a second engine beside it.</p>
  </div>
{/if}
{#if engine?.failure}<p class="failure">Engine stopped: {engine.failure}</p>{/if}

{#if confirmLive}
  <div class="confirm card">
    <p><strong>Go live?</strong> cswap will switch your active account automatically when the threshold is reached — the same behaviour as running <code>cswap auto</code> in a terminal. The choice is kept across restarts.</p>
    <div class="actions">
      <button onclick={() => (confirmLive = false)}>Cancel</button>
      <button class="primary" onclick={() => setLive(true)}>Go live</button>
    </div>
  </div>
{/if}

{#if active}<AccountCard a={active} />{/if}

<div class="cols">
  <section>
    <h2>Next best</h2>
    <ol class="candidates card">
      {#each snap?.candidates ?? [] as c (c.number)}
        <li>
          <span class="num mono">{c.number}</span>
          <span class="name">{c.name}</span>
          <span class="sev {c.pct === null ? 'muted' : severity(c.pct, snap?.threshold ?? 90)}">{c.text}</span>
          {#if c.line}<span class="muted">({c.line})</span>{/if}
        </li>
      {:else}
        <li class="muted">No other switchable accounts</li>
      {/each}
    </ol>
  </section>
  <section class="logcol">
    <div class="loghead">
      <h2>Decisions</h2>
      <label class="muted"><input type="checkbox" bind:checked={showQuiet} /> polls and holds</label>
    </div>
    <div class="log card mono" bind:this={logBox}>
      {#each shown as e, i (i)}
        <div class="entry {e.role}">
          {#if e.ts}<span class="ts">{e.ts.slice(11, 19)}</span>{/if}
          {#if e.dryRun && e.kind === "switch"}<span class="badge">dry-run</span>{/if}
          {e.text}
        </div>
      {:else}
        <div class="muted">Waiting for the engine's first check…</div>
      {/each}
    </div>
  </section>
</div>

<style>
  .top {
    display: flex;
    align-items: center;
    gap: 12px;
    flex-wrap: wrap;
    margin-bottom: 10px;
  }
  .mode {
    font-weight: 700;
    letter-spacing: 0.06em;
  }
  .mode.live {
    background: var(--crit);
    border-color: var(--crit);
    color: #fff;
  }
  .summary {
    display: flex;
    gap: 12px;
    align-items: center;
    flex: 1;
    flex-wrap: wrap;
    font-size: 12px;
  }
  .summary label {
    display: flex;
    gap: 4px;
    align-items: center;
  }
  .summary input {
    width: 60px;
  }
  .failure {
    color: var(--crit);
    margin: 0 0 10px;
  }
  .service {
    padding: 10px 14px;
    margin-bottom: 10px;
  }
  .svc-head {
    display: flex;
    gap: 10px;
    align-items: baseline;
    flex-wrap: wrap;
  }
  .path {
    font-size: 11.5px;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .note {
    font-size: 12px;
    margin: 6px 0 0;
  }
  .confirm {
    padding: 12px 14px;
    margin-bottom: 10px;
    border-color: var(--accent);
  }
  .confirm p {
    margin: 0;
  }
  .actions {
    display: flex;
    justify-content: flex-end;
    gap: 8px;
    margin-top: 10px;
  }
  .cols {
    display: grid;
    grid-template-columns: minmax(220px, 2fr) 3fr;
    gap: 12px;
  }
  @media (max-width: 640px) {
    .cols {
      grid-template-columns: 1fr;
    }
  }
  .candidates {
    list-style: none;
    margin: 0;
    padding: 6px 10px;
  }
  .candidates li {
    display: flex;
    gap: 6px;
    padding: 4px 0;
    align-items: baseline;
    flex-wrap: wrap;
  }
  .candidates .num {
    color: var(--muted);
    width: 16px;
  }
  .candidates .name {
    flex: 1;
    min-width: 100px;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .sev.ok {
    color: var(--ok);
  }
  .sev.warn {
    color: var(--warn);
  }
  .sev.crit {
    color: var(--crit);
  }
  .loghead {
    display: flex;
    justify-content: space-between;
    align-items: baseline;
    font-size: 12px;
  }
  .log {
    height: 280px;
    overflow-y: auto;
    padding: 8px 10px;
    font-size: 11.5px;
  }
  .entry {
    padding: 1px 0;
    word-break: break-word;
  }
  .entry .ts {
    color: var(--muted);
    margin-right: 6px;
  }
  .entry.accent {
    color: var(--accent);
    font-weight: 600;
  }
  .entry.warn {
    color: var(--warn);
  }
  .entry.crit {
    color: var(--crit);
  }
  .entry.muted {
    color: var(--muted);
  }
  code {
    font-size: 11px;
  }
</style>
