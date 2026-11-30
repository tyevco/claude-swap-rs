//! Tests of session mode. Ports `tests/test_session.py`; each file names the
//! Python classes it covers. Tests that run the fake `claude` script or make
//! symlinks are Unix-only.

pub(crate) mod kit;

#[cfg(unix)]
mod bootstrap;
#[cfg(unix)]
mod guards;
mod helpers;
#[cfg(unix)]
mod history;
#[cfg(unix)]
mod mcp;
#[cfg(unix)]
mod run;
#[cfg(unix)]
mod share;
#[cfg(unix)]
mod windows;
