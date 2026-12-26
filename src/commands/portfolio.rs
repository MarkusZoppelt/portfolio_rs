//! The commands that show a portfolio, and the start of the terminal UI.

use std::sync::Arc;

use clap::ArgMatches;
use eyre::Result;

use crate::cli::{arg_value, parse_tab};
use crate::commands::{defaulted_arg, load_live_portfolio, resolve_portfolio_file};
use crate::context::{ContextOutputFormat, PortfolioContext};
use crate::services::persistence::store_balance_in_db;
use crate::services::portfolio_loader::create_live_portfolio_with;
use crate::services::quotes::QuoteProvider;
use crate::tui::Tab;
use crate::{AppConfig, Portfolio};

/// Prints the table of positions and records the total value.
///
/// The total is not recorded if a position has no price. `performance` would
/// show the missing part as a gain or a loss.
///
/// # Errors
///
/// Returns an error if the portfolio file is not valid.
pub async fn handle_balances(sub_matches: &ArgMatches, cfg: &AppConfig) -> Result<()> {
    let (mut portfolio, _network_status) = load_live_portfolio(sub_matches, cfg).await?;
    portfolio.sort_positions_by_value_desc();
    portfolio.print(true);
    if !portfolio.positions_without_price().is_empty() {
        eprintln!("Warning: some positions have no price; the total was not stored");
    } else if let Err(e) = store_balance_in_db(&portfolio) {
        eprintln!("Warning: failed to store balance in database: {e:#}");
    }
    Ok(())
}

/// Prints the share of each asset class.
///
/// # Errors
///
/// Returns an error if the portfolio file is not valid.
pub async fn handle_allocation(sub_matches: &ArgMatches, cfg: &AppConfig) -> Result<()> {
    let (mut portfolio, _network_status) = load_live_portfolio(sub_matches, cfg).await?;
    portfolio.sort_positions_by_value_desc();
    portfolio.draw_pie_chart();
    portfolio.print_allocation();
    Ok(())
}

/// Prints the returns for several periods.
///
/// # Errors
///
/// Returns an error if the portfolio file is not valid.
pub async fn handle_performance(sub_matches: &ArgMatches, cfg: &AppConfig) -> Result<()> {
    let (mut portfolio, _network_status) = load_live_portfolio(sub_matches, cfg).await?;
    portfolio.sort_positions_by_value_desc();
    portfolio.print_performance().await;
    Ok(())
}

/// Prints a summary for AI agents.
///
/// # Errors
///
/// Returns an error if the portfolio file is not valid.
pub async fn handle_context(sub_matches: &ArgMatches, cfg: &AppConfig) -> Result<()> {
    let (mut portfolio, network_status) = load_live_portfolio(sub_matches, cfg).await?;
    portfolio.sort_positions_by_value_desc();

    let format = ContextOutputFormat::parse(defaulted_arg(sub_matches, "format"))
        .unwrap_or(ContextOutputFormat::Markdown);
    let context =
        PortfolioContext::from_portfolio(&portfolio, &cfg.currency, &format!("{network_status:?}"));

    match format {
        ContextOutputFormat::Markdown => println!("{}", context.to_markdown()),
        ContextOutputFormat::Json => println!("{}", context.to_json()?),
    }
    Ok(())
}

/// Prints the positions sorted by value. The file does not change.
///
/// # Errors
///
/// Returns an error if the portfolio file is not valid.
pub async fn handle_sort(sub_matches: &ArgMatches, cfg: &AppConfig) -> Result<()> {
    let (mut portfolio, _network_status) = load_live_portfolio(sub_matches, cfg).await?;
    portfolio.sort_positions_by_value_desc();
    println!("Positions sorted by current value (display only, file unchanged):");
    portfolio.print(true);
    Ok(())
}

/// Everything the terminal UI needs to start.
#[derive(Debug)]
pub struct TuiLaunch {
    /// The portfolio with its latest prices.
    pub portfolio: Portfolio,
    /// The base currency.
    pub currency: String,
    /// The text of the portfolio file.
    pub positions_str: String,
    /// The path of the portfolio file.
    pub filename: String,
    /// The first tab to show.
    pub tab: Option<Tab>,
}

/// Loads the portfolio for the terminal UI.
///
/// Prices and exchange rates come from `provider`, and values are in
/// `base_currency`. This does not touch the terminal. See
/// [`crate::commands::tui_io`] for that.
///
/// # Errors
///
/// Returns an error if the portfolio file is not valid.
pub async fn prepare_tui<P: QuoteProvider>(
    matches: &ArgMatches,
    cfg: &AppConfig,
    provider: Arc<P>,
    base_currency: &str,
) -> Result<TuiLaunch> {
    let filename = resolve_portfolio_file(matches, cfg);
    let tab = parse_tab(arg_value(Some(matches), "tab"));

    let positions_str = crate::commands::load_positions_checked(&filename)?;
    let (mut portfolio, _network_status) =
        create_live_portfolio_with(provider, positions_str.clone(), base_currency, false).await;
    portfolio.sort_positions_by_value_desc();
    Ok(TuiLaunch {
        portfolio,
        currency: cfg.currency.clone(),
        positions_str,
        filename,
        tab,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::build_cli;
    use crate::services::quotes::FixtureProvider;

    const EXAMPLE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/example_data.json");

    fn fixture() -> Arc<FixtureProvider> {
        let json = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/quotes_example.json"
        ))
        .unwrap();
        Arc::new(FixtureProvider::from_json(&json).unwrap())
    }

    #[tokio::test]
    async fn prepare_tui_values_and_sorts_the_portfolio() {
        let matches = build_cli().get_matches_from(["portfolio_rs", EXAMPLE, "--tab", "balances"]);
        let cfg = AppConfig {
            currency: "USD".to_string(),
            ..AppConfig::default()
        };
        let t = prepare_tui(&matches, &cfg, fixture(), "EUR").await.unwrap();

        assert_eq!(t.filename, EXAMPLE);
        assert_eq!(t.currency, "USD");
        assert_eq!(t.tab, Some(Tab::Balances));
        assert_eq!(t.positions_str, std::fs::read_to_string(EXAMPLE).unwrap());
        let values: Vec<f64> = t.portfolio.positions.iter().map(|p| p.balance()).collect();
        assert!(values.windows(2).all(|w| w[0] >= w[1]), "{values:?}");
        // Same total as `portfolio_rs balances` with these fixture quotes.
        assert!((t.portfolio.total_value() - 97208.0).abs() < 0.01);
    }

    #[tokio::test]
    async fn prepare_tui_without_a_file_is_an_error() {
        let matches = build_cli().get_matches_from(["portfolio_rs"]);
        assert!(
            prepare_tui(&matches, &AppConfig::default(), fixture(), "EUR")
                .await
                .is_err()
        );
    }
}
