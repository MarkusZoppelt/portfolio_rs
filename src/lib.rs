//! portfolio_rs — local-first portfolio management for humans and AI agents.
//!
//! This crate is both a binary (CLI + TUI) and a library. The library layer
//! powers the CLI, the HTTP API server, and external GUIs (e.g. a Tauri app).
//!
//! # Entry points
//!
//! - [`state::AppState`]: embedding-friendly facade used by GUIs and the
//!   HTTP API — load portfolios/workspaces/policies, CRUD positions, and run
//!   analyses (context, review, simulate, doctor, validate, reports).
//! - [`api`]: the local Axum HTTP server (`portfolio_rs api`).
//! - [`cli`]: clap command definitions and dispatch for the binary.
//! - Domain modules: [`portfolio`], [`position`], [`policy`], [`review`],
//!   [`simulate`], [`context`], [`doctor`], [`validate`], [`workspace`].
//!
//! All DTOs in [`state`] serialize as camelCase JSON for direct consumption
//! by web frontends.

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

/// Load the application configuration.
pub fn load_config() -> Result<AppConfig> {
    AppConfig::load()
}

/// Returns the path to the configuration file.
pub fn config_path() -> Result<String> {
    AppConfig::path()
}

/// Serialize a list of positions to pretty-printed JSON.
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
