// App-wide state: the latest snapshot, settings, toasts and dialogs.
import { api, errorText, type EngineView, type SettingsView, type SnapshotView, type UpdateView } from "./api";

export const app = $state({
  ready: false,
  startupError: null as string | null,
  snapshot: null as SnapshotView | null,
  settings: null as SettingsView | null,
  busy: false,
  toast: null as { text: string; error: boolean } | null,
  dialog: null as { kind: "add" | "add-token" | "remove"; number?: string } | null,
  update: null as UpdateView | null,
  /** The update version whose banner was dismissed this session. */
  updateDismissed: null as string | null,
});

/** Install the update on offer; the app relaunches when it is done. */
export async function installUpdate() {
  try {
    await api.installUpdate();
  } catch (e) {
    toast(`Update failed: ${errorText(e)}`, true);
  }
}

let toastTimer: ReturnType<typeof setTimeout> | undefined;

export function toast(text: string, error = false) {
  app.toast = { text, error };
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => (app.toast = null), error ? 8000 : 3500);
}

/** Run a command, showing its message (or error) as a toast. */
export async function run(action: () => Promise<unknown>, success?: string): Promise<boolean> {
  app.busy = true;
  try {
    const result = await action();
    const message = success ?? (typeof result === "string" && result ? lastLine(result) : null);
    if (message) toast(message);
    return true;
  } catch (e) {
    toast(errorText(e), true);
    return false;
  } finally {
    app.busy = false;
  }
}

function lastLine(text: string): string {
  const lines = text.split("\n").filter((l) => l.trim());
  return lines[lines.length - 1] ?? text;
}

export function setEngine(engine: EngineView) {
  if (app.snapshot) app.snapshot = { ...app.snapshot, engine };
}

export async function loadSettings() {
  try {
    app.settings = await api.getSettings();
    applyTheme();
  } catch (e) {
    toast(errorText(e), true);
  }
}

export function applyTheme() {
  const theme = app.settings?.tray.theme ?? "auto";
  if (theme === "auto") delete document.documentElement.dataset.theme;
  else document.documentElement.dataset.theme = theme;
}
