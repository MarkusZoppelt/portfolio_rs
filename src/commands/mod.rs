//! The commands of the command line.
//!
//! Each `handle_*` function runs one command. It gets the arguments from
//! [`clap::ArgMatches`] and the user's [`AppConfig`]. An error ends the program
//! with a non-zero exit code.

pub mod agent;
pub mod api;
pub mod decision;
pub mod doctor;
pub mod mcp;
pub mod policy;
pub mod portfolio;
pub mod report;
pub mod review;
pub mod simulate;
pub mod tui_io;
pub mod validate;
pub mod workspace;

use clap::ArgMatches;
use eyre::{Result, WrapErr};

use crate::policy::Policy;
use crate::services::portfolio_loader::{
    check_positions, create_live_portfolio_with_logging, load_portfolio_file,
};
use crate::{AppConfig, NetworkStatus, Portfolio};

/// Reads a portfolio file and checks that it is valid.
///
/// This way, no command shows a broken file as an empty portfolio.
pub(crate) fn load_positions_checked(filename: &str) -> Result<String> {
    let text = load_portfolio_file(filename)?;
    check_positions(filename, &text)?;
    Ok(text)
}

/// Checks a portfolio file, but accept one that is missing or cannot be read.
///
/// Reports and decision drafts also work without a portfolio.
pub(crate) fn check_positions_file(filename: &str) -> Result<()> {
    if filename.is_empty() {
        return Ok(());
    }
    match load_portfolio_file(filename) {
        Ok(text) => Ok(check_positions(filename, &text)?),
        Err(_) => Ok(()),
    }
}

/// Returns the `FILE` argument, or the portfolio file from the config.
pub(crate) fn resolve_portfolio_file(matches: &ArgMatches, cfg: &AppConfig) -> String {
    matches
        .get_one::<String>("FILE")
        .filter(|f| !f.is_empty())
        .cloned()
        .or_else(|| cfg.effective_portfolio_file())
        .unwrap_or_default()
}

/// Returns a text argument that has a default value.
pub(crate) fn defaulted_arg<'a>(matches: &'a ArgMatches, name: &str) -> &'a str {
    matches
        .get_one::<String>(name)
        .map(String::as_str)
        .expect("argument has a default value")
}

/// Loads the portfolio file and its latest prices. Problems are printed.
pub(crate) async fn load_live_portfolio(
    matches: &ArgMatches,
    cfg: &AppConfig,
) -> Result<(Portfolio, NetworkStatus)> {
    let filename = resolve_portfolio_file(matches, cfg);
    let positions_str = load_positions_checked(&filename)?;
    Ok(create_live_portfolio_with_logging(positions_str, true).await)
}

/// Loads the file from the `--policy` option.
pub(crate) fn load_policy(matches: &ArgMatches) -> Result<Policy> {
    let policy_file = defaulted_arg(matches, "policy");
    Policy::from_file(policy_file).wrap_err_with(|| {
        format!(
            "failed to load policy '{policy_file}' (hint: run 'portfolio_rs policy init' to create one)"
        )
    })
}
