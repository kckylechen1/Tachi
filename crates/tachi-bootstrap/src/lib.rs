//! CLI contract and startup helpers for the Tachi server binary.

pub mod antigravity_mcp;
pub mod build_info;
pub mod cli;
pub mod injection_surface_cli;
pub mod instruction_drift_sentinel;
pub mod instruction_manifest;
pub mod instruction_sync;
pub mod manifest_audit;
pub mod recall_coverage_cli;
pub mod rescue_cli;

use clap::Parser;
use std::error::Error;

pub use build_info::{build_version_string, git_sha_short, BUILD_TIME, GIT_SHA, PKG_VERSION};
pub use cli::Cli;

pub fn parse_cli() -> Cli {
    Cli::parse()
}

pub type RunError = Box<dyn Error>;

pub fn run_cli_with<F, E>(run: F, exit_code_for_error: E)
where
    F: FnOnce(Cli) -> Result<(), RunError>,
    E: FnOnce(&(dyn Error + 'static)) -> Option<i32>,
{
    let cli = parse_cli();
    if let Err(error) = run(cli) {
        if let Some(code) = exit_code_for_error(error.as_ref()) {
            std::process::exit(code);
        }
        eprintln!("Fatal: {error}");
        std::process::exit(1);
    }
}
