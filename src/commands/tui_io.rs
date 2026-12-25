//! Starts the terminal UI, which is the default command.
//!
//! This file is excluded from the coverage gate (`*_io.rs`), because it uses
//! the real quote source and takes over the terminal. The steps before that are
//! in [`prepare_tui`], which is tested.

use std::sync::Arc;

use clap::ArgMatches;
use eyre::Result;

use crate::commands::portfolio::prepare_tui;
use crate::config::configured_base_currency;
use crate::{tui, AnyProvider, AppConfig};

/// Loads the portfolio and runs the terminal UI until the user quits.
///
/// # Errors
///
/// Returns an error if the portfolio file is not valid, a name in
/// `disabled_components` is not known or the terminal cannot be used.
pub async fn handle_tui(
    matches: &ArgMatches,
    cfg: &AppConfig,
    disabled_components: Vec<String>,
) -> Result<()> {
    let provider = Arc::new(AnyProvider::configured().clone());
    let t = prepare_tui(matches, cfg, provider, &configured_base_currency()).await?;
    tui::run_tui(
        t.portfolio,
        t.currency,
        t.positions_str,
        t.filename,
        t.tab,
        disabled_components,
    )
    .await
}
