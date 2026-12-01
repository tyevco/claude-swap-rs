// The tray's commands and events. Shapes mirror `src-tauri/src/view.rs`,
// `state.rs` and `app.rs`; the Rust side makes every display decision.
import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";

export type ViewName = "overview" | "switch" | "watch" | "auto" | "settings";

export interface WindowView {
  label: string;
  pct: number | null;
  resetIn: string | null;
  resetPassed: boolean;
  line: number;
  pacePct: number | null;
  ahead: boolean;
}

export interface AccountView {
  number: string;
  email: string;
  alias: string;
  org: string;
  kind: string;
  isActive: boolean;
  switchable: boolean;
  disabled: boolean;
  fallback: boolean;
  threshold: number | null;
  priority: number;
  plan: string | null;
  note: string | null;
  windows: WindowView[];
  rejected: string | null;
  spendPct: number | null;
  age: string | null;
  loginNote: string | null;
  summary: string;
}

export interface CandidateView {
  number: string;
  name: string;
  text: string;
  line: string | null;
  pct: number | null;
}

export interface ServiceView {
  manager: string;
  installed: boolean;
  running: boolean;
  state: string | null;
  pid: number | null;
  exe: string | null;
  log: string;
  version: string | null;
  warnings: string[];
}

export interface EngineView {
  enabled: boolean;
  running: boolean;
  dryRun: boolean;
  failure: string | null;
  health: string;
  attention: boolean;
  /** Who hosts the engine: this app, or the background service. */
  host: "app" | "service";
  service: ServiceView | null;
}

export type ServiceAction = "install" | "uninstall" | "start" | "stop" | "restart";

/** Time on fallback accounts (Overview card); null while none is marked. */
export interface FallbackView {
  active: boolean;
  text: string;
  entries7d: number;
  lastEntry: string | null;
}

export interface SnapshotView {
  takenAt: number;
  activeNumber: string | null;
  accounts: AccountView[];
  candidates: CandidateView[];
  threshold: number;
  weeklyThreshold: number | null;
  strategy: string;
  engine: EngineView;
  fallback: FallbackView | null;
}

export interface LogEntry {
  ts: string;
  kind: string;
  text: string;
  dryRun: boolean;
  role: "accent" | "warn" | "crit" | "muted" | "normal";
}

export interface Intent {
  view: ViewName;
  dialog: "add-token" | "remove" | null;
  number: string | null;
}

export interface TraySettings {
  show_account_name: boolean;
  title_pct: "off" | "5h" | "7d" | "both";
  title_scoped: boolean;
  title_countdown: boolean;
  refresh_interval: number;
  auto_switch_enabled: boolean;
  theme: "auto" | "light" | "dark";
  check_for_updates: boolean;
}

export interface SettingsView {
  tray: TraySettings;
  autoswitch: {
    threshold: number;
    weeklyThreshold: number | null;
    strategy: string;
    intervalSeconds: number;
    cooldownSeconds: number;
    hysteresisPct: number;
    model: string | null;
  };
  strategies: string[];
  startAtLogin: boolean;
  logPath: string;
  service: ServiceView | null;
}

/** Self-update state: `src-tauri/src/update.rs`'s `UpdateView`. */
export interface UpdateView {
  phase: "idle" | "checking" | "upToDate" | "available" | "installing" | "failed";
  current: string;
  version: string | null;
  notes: string | null;
  installable: boolean;
  /** Why this copy cannot install it, and what to do instead. */
  manual: string | null;
  serviceNote: string | null;
  error: string | null;
  checkedAt: number | null;
  progress: number | null;
  auto: boolean;
  releasesPage: string;
}

export type PolicyField = "disabled" | "fallback" | "threshold" | "priority" | "alias";

export const api = {
  status: () => invoke<{ ready: boolean; error: string | null }>("status"),
  takeIntent: () => invoke<Intent | null>("take_intent"),
  snapshot: () => invoke<SnapshotView | null>("snapshot"),
  refresh: () => invoke<SnapshotView | null>("refresh"),
  switchTo: (number: string) => invoke<string>("switch_to", { number }),
  switch: (strategy: "rotate" | "best" | "next-available") => invoke<string>("switch", { strategy }),
  setPolicy: (number: string, field: PolicyField, value: unknown) =>
    invoke<string>("set_policy", { number, field, value }),
  getSettings: () => invoke<SettingsView>("get_settings"),
  setSetting: (key: string, value: unknown) => invoke<SettingsView>("set_setting", { key, value }),
  login: () => invoke<void>("login"),
  addFromCurrent: () => invoke<string>("add_from_current"),
  addToken: (email: string, token: string) => invoke<string>("add_token", { email, token }),
  remove: (number: string) => invoke<string>("remove", { number }),
  history: () => invoke<string[]>("history"),
  openLog: () => invoke<void>("open_log"),
  autoLog: () => invoke<LogEntry[]>("auto_log"),
  watchAuto: (open: boolean) => invoke<EngineView>("watch_auto", { open }),
  setAutoSwitch: (enabled: boolean, keepWatching: boolean) =>
    invoke<EngineView>("set_auto_switch", { enabled, keepWatching }),
  hideWindow: () => invoke<void>("hide_window"),
  serviceAction: (action: ServiceAction) => invoke<string>("service_action", { action }),
  checkOnce: () => invoke<LogEntry[]>("check_once"),
  updateStatus: () => invoke<UpdateView>("update_status"),
  checkUpdate: () => invoke<UpdateView>("check_update"),
  installUpdate: () => invoke<void>("install_update"),
};

/** "menu bar" on macOS, "tray" elsewhere. */
export const trayName = navigator.userAgent.includes("Mac") ? "menu bar" : "tray";

export function on<T>(event: string, handler: (payload: T) => void): Promise<UnlistenFn> {
  return listen<T>(event, (e) => handler(e.payload));
}

export function displayName(a: AccountView): string {
  return a.alias || a.email;
}

/** Severity of a usage figure against its line: the bar's colour. */
export function severity(pct: number | null, line: number): "ok" | "warn" | "crit" {
  if (pct === null) return "ok";
  if (pct >= Math.min(100, line)) return "crit";
  if (pct >= line - 15) return "warn";
  return "ok";
}

export function errorText(e: unknown): string {
  return typeof e === "string" ? e : e instanceof Error ? e.message : JSON.stringify(e);
}
