//! `cswap service install|uninstall|start|stop|restart|status [--json]`: the
//! auto-switch background service ([`cswap_core::service`]).
//!
//! `install` pins the running executable (as [`service::resolve_program`]
//! resolves it) and prints it. With `--json`, `status` prints
//! [`ServiceStatus::to_json`] and the actions print `{"schemaVersion",
//! "action", "status"}` (plus `"removed"` for `uninstall`).

use cswap_core::service::{self, Service, ServiceStatus};
use cswap_core::{Platform, pyjson};
use serde_json::{Value, json};

use crate::CommandError;
use crate::commands::Run;
use crate::parse::ServiceAction;

impl Run<'_> {
    pub(crate) fn service(&self, action: ServiceAction, json: bool) -> Result<u8, CommandError> {
        let env = &self.ctx.env;
        if env.platform != Platform::Windows && self.ctx.is_root {
            return Err(CommandError {
                type_name: "ServiceError",
                message: "Install the background service as the user whose accounts it manages, \
                          not as root."
                    .into(),
            });
        }
        let svc = Service::new(env, self.ctx.service_runner.as_ref())?;
        let current = self.ctx.exe.as_deref();
        let mut extra: Option<(&str, Value)> = None;
        let message = match action {
            ServiceAction::Status => {
                let status = svc.status(current);
                if json {
                    self.console.line(&pyjson::dumps_indent2(&status.to_json()));
                } else {
                    self.print_status(&status);
                }
                return Ok(0);
            }
            ServiceAction::Install => {
                let Some(exe) = current else {
                    return Err(CommandError {
                        type_name: "ServiceError",
                        message: "Could not find the running executable to install.".into(),
                    });
                };
                let program = service::resolve_program(env, exe);
                svc.install(&program)?;
                format!(
                    "Background service installed: {} {}\nIt runs now and at every login.",
                    program.display(),
                    service::SERVICE_ARGS.join(" ")
                )
            }
            ServiceAction::Uninstall => {
                let removed = svc.uninstall()?;
                extra = Some(("removed", json!(removed)));
                if removed {
                    "Background service removed.".into()
                } else {
                    "The background service was not installed.".into()
                }
            }
            ServiceAction::Start => {
                svc.start()?;
                "Background service started.".into()
            }
            ServiceAction::Stop => {
                svc.stop()?;
                "Background service stopped; it starts again at the next login \
                 (`cswap service uninstall` removes it)."
                    .into()
            }
            ServiceAction::Restart => {
                svc.restart()?;
                "Background service restarted.".into()
            }
        };
        let status = svc.status(current);
        if json {
            let mut payload = json!({
                "schemaVersion": cswap_core::json_output::SCHEMA_VERSION,
                "action": action.as_str(),
                "status": status.to_json(),
            });
            if let Some((k, v)) = extra {
                payload[k] = v;
            }
            self.console.line(&pyjson::dumps_indent2(&payload));
        } else {
            self.console.line(&self.p().accent(&message));
            if status.installed {
                self.console.line(&running_line(&status));
                self.console.line(&format!("Log: {}", status.log.display()));
            }
            for w in &status.warnings {
                self.warning_line(w);
            }
        }
        Ok(0)
    }

    fn warning_line(&self, msg: &str) {
        self.console.err_line(&self.p().yellowed(msg));
    }

    fn print_status(&self, s: &ServiceStatus) {
        let p = self.p();
        let header = format!(
            "Background service ({}: {})",
            s.manager.as_str(),
            s.manager.service_name()
        );
        self.console.line(&p.accent(&header));
        if !s.installed {
            self.console.line(&format!(
                "  Not installed. `{} service install` runs auto-switch at every login.",
                self.ctx.prog
            ));
            return;
        }
        let row = |k: &str, v: String| self.console.line(&format!("  {k:<10}{v}"));
        row(
            "Installed",
            s.definition
                .as_ref()
                .map_or("yes".into(), |d| format!("yes, {}", d.display())),
        );
        row(
            "Running",
            running_line(s).trim_start_matches("Running: ").into(),
        );
        if let Some(exe) = &s.exe {
            row(
                "Runs",
                format!("{} {}", exe.display(), service::SERVICE_ARGS.join(" ")),
            );
        }
        if let Some(v) = &s.version {
            row("Version", v.clone());
        }
        row("Log", s.log.display().to_string());
        for w in &s.warnings {
            self.warning_line(w);
        }
    }
}

fn running_line(s: &ServiceStatus) -> String {
    match (s.running, s.pid) {
        (true, Some(pid)) => format!("Running: yes (pid {pid})"),
        (true, None) => "Running: yes".into(),
        (false, _) => format!(
            "Running: no{}",
            s.state
                .as_deref()
                .map(|st| format!(" ({st})"))
                .unwrap_or_default()
        ),
    }
}
