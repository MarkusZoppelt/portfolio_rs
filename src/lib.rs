//! Local-first portfolio management for humans and AI agents.
//!
//! This crate is both a command-line program and a library. The command line,
//! the terminal UI, the HTTP API and external GUIs all use the same library
//! code.
//!
//! # Where to start
//!
//! - [`AppState`] is the best entry point for an application. It loads a
//!   portfolio, changes positions and runs every analysis.
//! - [`api`] serves the same data over a local HTTP server.
//! - [`mcp`] serves it to AI agents over the Model Context Protocol.
//! - [`Portfolio`] and [`PortfolioPosition`] hold the data and calculate
//!   values.
//! - [`Policy`], [`Review`] and [`simulate_rebalance`] compare a portfolio with
//!   an investment policy.
//!
//! # Examples
//!
//! Load a portfolio file and read its total value:
//!
//! ```no_run
//! use portfolio_rs::AppState;
//!
//! async fn print_total() -> eyre::Result<()> {
//!     let state = AppState::new("EUR".to_string());
//!     state.load_file("positions.json").await?;
//!     let summary = state.portfolio_summary().await;
//!     println!("{:.2} EUR", summary.total_value);
//!     Ok(())
//! }
//! ```
//!
//! # Privacy
//!
//! Quote requests contain only ticker and currency symbols. Names, quantities
//! and values stay on your machine.

use eyre::{Result, WrapErr};

pub mod agent_skill;
pub mod api;
pub mod cli;
pub mod commands;
pub mod config;
pub mod context;
pub mod decision;
mod deprecated;
pub mod doctor;
pub mod document;
pub mod error;
pub mod mcp;
pub mod money;
pub mod policy;
pub mod portfolio;
pub mod position;
pub mod report;
pub mod review;
pub mod services;
pub mod simulate;
pub mod state;
pub mod theme;
pub mod tui;
pub mod validate;
pub mod workspace;

pub use config::{AppConfig, AppMode, ThemeMode};
pub use context::PortfolioContext;
#[allow(deprecated)]
pub use deprecated::from_string;
pub use doctor::WorkspaceHealth;
pub use policy::Policy;
pub use portfolio::Portfolio;
pub use position::{positions_from_str, PortfolioPosition, Purchase};
pub use review::Review;
pub use services::portfolio_loader::{
    check_positions, create_live_portfolio, create_live_portfolio_in, create_live_portfolio_with,
    load_portfolio_file, PositionsParseError,
};
pub use services::quotes::{
    AnyProvider, FixtureProvider, OfflineProvider, Quote, QuoteProvider, YahooProvider,
};
pub use simulate::{simulate_rebalance, RebalanceSimulation};
pub use state::AppState;
pub use tui::NetworkStatus;
pub use validate::ValidationReport;

/// Loads the application configuration.
///
/// Creates the file with default values if it does not exist.
///
/// # Errors
///
/// Returns an error if the file cannot be read, parsed or created.
pub fn load_config() -> Result<AppConfig> {
    AppConfig::load()
}

/// Returns the path of the configuration file.
///
/// # Errors
///
/// Returns an error if the path cannot be determined or is not valid UTF-8.
pub fn config_path() -> Result<String> {
    AppConfig::path()
}

/// Converts positions to formatted JSON, as stored in a portfolio file.
///
/// Use [`position::positions_from_str`] to read them back.
///
/// # Errors
///
/// Returns an error if the positions cannot be serialized.
pub fn positions_to_string(positions: &[PortfolioPosition]) -> Result<String> {
    serde_json::to_string_pretty(positions).wrap_err("failed to serialize positions")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positions_round_trip_through_json() {
        let json = r#"[{"Id":"pos_a","Name":"Cash","AssetClass":"Cash","Amount":1.5}]"#;
        let written = positions_to_string(&position::positions_from_str(json).unwrap()).unwrap();
        let positions = position::positions_from_str(&written).unwrap();
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].id(), Some("pos_a"));
        assert_eq!(positions[0].amount(), 1.5);
    }
}
