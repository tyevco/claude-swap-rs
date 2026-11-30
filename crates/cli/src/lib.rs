//! `cswap` / `claude-swap`: the command line. Parses input and renders output;
//! account logic lives in `cswap-core`.

use std::process::ExitCode;

use clap::Parser;

#[derive(Parser, Debug)]
#[command(
    name = "cswap",
    version,
    about = "Multi-account switcher for Claude Code"
)]
struct Cli {
    /// Verbose logging to stderr.
    #[arg(long, global = true)]
    debug: bool,
}

/// Entry point shared by the `cswap` and `claude-swap` binaries.
pub fn run() -> ExitCode {
    let _cli = Cli::parse();
    eprintln!("cswap (Rust) is under construction: no commands are ported yet.");
    ExitCode::from(1)
}
