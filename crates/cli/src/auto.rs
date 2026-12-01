//! `cswap auto`: `cli.py`'s `_auto_command`. Runs the auto-switch engine
//! ([`cswap_core::autoswitch`]): a foreground loop by default, or one
//! evaluate-and-maybe-switch tick with `--once`, whose exit code reports the
//! outcome for cron and systemd timers (0 switched, 1 error, 2 no action
//! needed, 3 blocked).
//!
//! Settings come from settings.json in the backup root, with the flags laid
//! over them by `settings::merged_with_cli`. Events print as they happen: with
//! `--json` one compact JSON object per line on stdout (the engine's
//! `to_json`), otherwise a `HH:MM:SS` stamp and the event's human line,
//! coloured by kind.
//!
//! Stopping: SIGTERM (a systemd stop) asks the loop to stop and exits with
//! the loop's own code. Ctrl-C does the same, then prints `Auto-switch
//! stopped` and exits 130; a second Ctrl-C exits at once, for a tick stuck on
//! the network. The engine finishes the tick it is in before it stops, so a
//! switch is never cut off halfway.
//!
//! Under the background service (`CSWAP_SERVICE` set, see
//! [`cswap_core::service`]) the loop records its pid, executable and version
//! in the service stamp while it runs, and removes it when it stops.

use std::sync::Arc;

use cswap_core::autoswitch::{AutoSwitchEngine, AutoSwitchEvent, TickOutcome, pct_label};
use cswap_core::settings::{AutoSwitchSettings, load_settings, merged_with_cli};
use cswap_core::switcher::{Console, Switcher};
use cswap_core::{pyjson, service};

use crate::commands::Run;
use crate::parse::AutoArgs;
use crate::{CommandError, signals};

/// The engine as `cswap auto` drives it. [`AutoSwitchEngine`] is the real
/// one; tests substitute their own through [`crate::Context::auto_engine`].
pub trait AutoRunner: Send + Sync {
    fn tick(&self) -> TickOutcome;
    fn run_loop(&self) -> i32;
    fn stop(&self);
}

impl AutoRunner for AutoSwitchEngine {
    fn tick(&self) -> TickOutcome {
        AutoSwitchEngine::tick(self)
    }
    fn run_loop(&self) -> i32 {
        AutoSwitchEngine::run_loop(self)
    }
    fn stop(&self) {
        AutoSwitchEngine::stop(self)
    }
}

/// Where each event goes.
pub type EventSink = Box<dyn Fn(&AutoSwitchEvent) + Send + Sync>;

/// What an engine is built from.
pub struct EngineSpec {
    pub switcher: Arc<Switcher>,
    /// settings.json with the flags applied.
    pub settings: AutoSwitchSettings,
    pub on_event: EventSink,
    pub dry_run: bool,
}

/// Builds the engine `cswap auto` runs.
pub type EngineFactory = fn(EngineSpec) -> Arc<dyn AutoRunner>;

/// The real engine, with its state file in the backup root.
pub fn real_engine(spec: EngineSpec) -> Arc<dyn AutoRunner> {
    Arc::new(AutoSwitchEngine::new(
        spec.switcher,
        spec.settings,
        spec.on_event,
        spec.dry_run,
        None,
    ))
}

/// The event sink: JSON lines, or stamped human lines.
fn event_sink(console: &Console, env: &cswap_core::Env, json: bool) -> EventSink {
    let console = console.clone();
    if json {
        return Box::new(move |event| console.line(&pyjson::dumps(&event.to_json())));
    }
    let env = env.clone();
    Box::new(move |event| {
        let now: chrono::DateTime<chrono::Local> = env.clock.now().into();
        let p = &console.printer;
        let text = event.human();
        let line = match event.kind_name() {
            "switch" => p.accent(&text),
            "error" | "account-quarantined" => p.yellowed(&text),
            "poll" | "no-switch" | "sleep" => p.dimmed(&text),
            _ => text,
        };
        console.line(&format!("{}  {line}", now.format("%H:%M:%S")));
    })
}

impl Run<'_> {
    /// `cswap auto [--once] [--json] [...]`.
    pub(crate) fn auto(&self, args: &AutoArgs) -> Result<u8, CommandError> {
        let switcher = self.switcher(false)?;
        if let Some(code) = self.refuse_root(&switcher) {
            return Ok(code);
        }
        let backup_dir = switcher.backup_dir.clone();
        let settings = merged_with_cli(&load_settings(&switcher.backup_dir), &args.overrides());
        let engine = (self.ctx.auto_engine)(EngineSpec {
            switcher: Arc::new(switcher),
            settings: settings.clone(),
            on_event: event_sink(self.console, &self.ctx.env, args.json),
            dry_run: args.dry_run,
        });
        let stop = self
            .ctx
            .handle_signals
            .then(|| signals::watch(engine.clone()));

        let code = if args.once {
            engine.tick().exit_code()
        } else {
            if !args.json {
                let weekly = settings
                    .weekly_threshold
                    .map(|w| format!(", weekly {}%", pct_label(w)))
                    .unwrap_or_default();
                let dry = if args.dry_run { " (dry-run)" } else { "" };
                self.console.line(&self.p().dimmed(&format!(
                    "Auto-switch running: threshold {}%{weekly}, every {:.0}s{dry} — Ctrl-C to stop",
                    pct_label(settings.threshold),
                    settings.interval_seconds,
                )));
            }
            let stamped = service::running_under_service(&self.ctx.env)
                && match service::write_stamp(
                    &self.ctx.env,
                    &backup_dir,
                    std::process::id(),
                    self.ctx.exe.as_deref(),
                    crate::VERSION,
                ) {
                    Ok(()) => true,
                    Err(e) => {
                        log::warn!("could not write the service stamp: {e}");
                        false
                    }
                };
            let code = engine.run_loop();
            if stamped {
                service::clear_stamp(&self.ctx.env, &backup_dir, Some(std::process::id()));
            }
            code
        };

        if stop.is_some_and(|s| s.interrupted()) {
            let msg = format!("\n{}", self.p().dimmed("Auto-switch stopped"));
            if args.json {
                self.console.err_line(&msg);
            } else {
                self.console.line(&msg);
            }
            return Ok(130);
        }
        Ok(u8::try_from(code.clamp(0, 255)).unwrap_or(1))
    }
}
