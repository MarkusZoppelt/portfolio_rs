//! Old names of renamed items.
//!
//! They forward to the new names, so that existing code keeps compiling. The
//! compiler warns about each use and shows the new name.

use chrono::{DateTime, Utc};
use eyre::Result;
use std::collections::HashMap;

use crate::context::PortfolioContext;
use crate::policy::AllocationTarget;
use crate::review::Review;
use crate::services::quotes::QuoteProvider;
use crate::simulate::RebalanceSimulation;
use crate::state::{
    AllocationItemDto, AppState, PerformanceDto, PortfolioSummaryDto, PositionDto, PositionKey,
};
use crate::{Policy, Portfolio, PortfolioPosition, Purchase};

/// Old name of [`crate::position::positions_from_str`].
#[deprecated(since = "0.12.0", note = "renamed to `positions_from_str`")]
pub fn from_string(data: &str) -> Result<Vec<PortfolioPosition>> {
    crate::position::positions_from_str(data)
}

impl AppState {
    /// Old name of [`AppState::positions`].
    #[deprecated(since = "0.12.0", note = "renamed to `positions`")]
    pub async fn get_positions(&self) -> Vec<PositionDto> {
        self.positions().await
    }

    /// Old name of [`AppState::position`].
    #[deprecated(since = "0.12.0", note = "renamed to `position`")]
    pub async fn get_position(&self, index: usize) -> Result<PositionDto> {
        self.position(index).await
    }

    /// Old name of [`AppState::position_by_key`].
    #[deprecated(since = "0.12.0", note = "renamed to `position_by_key`")]
    pub async fn get_position_by_key(&self, key: &PositionKey) -> Result<PositionDto> {
        self.position_by_key(key).await
    }

    /// Old name of [`AppState::portfolio_summary`].
    #[deprecated(since = "0.12.0", note = "renamed to `portfolio_summary`")]
    pub async fn get_portfolio_summary(&self) -> PortfolioSummaryDto {
        self.portfolio_summary().await
    }

    /// Old name of [`AppState::allocation`].
    #[deprecated(since = "0.12.0", note = "renamed to `allocation`")]
    pub async fn get_allocation(&self) -> Vec<AllocationItemDto> {
        self.allocation().await
    }

    /// Old name of [`AppState::performance`].
    #[deprecated(since = "0.12.0", note = "renamed to `performance`")]
    pub async fn get_performance(&self) -> PerformanceDto {
        self.performance().await
    }

    /// Old name of [`AppState::context`].
    #[deprecated(since = "0.12.0", note = "renamed to `context`")]
    pub async fn get_context(&self) -> Result<PortfolioContext> {
        self.context().await
    }

    /// Old name of [`AppState::review`].
    #[deprecated(since = "0.12.0", note = "renamed to `review`")]
    pub async fn get_review(&self) -> Result<Review> {
        self.review().await
    }

    /// Old name of [`AppState::simulation`].
    #[deprecated(since = "0.12.0", note = "renamed to `simulation`")]
    pub async fn get_simulation(&self) -> Result<RebalanceSimulation> {
        self.simulation().await
    }
}

impl Portfolio {
    /// Old name of [`Portfolio::total_value`].
    #[deprecated(since = "0.12.0", note = "renamed to `total_value`")]
    pub fn get_total_value(&self) -> f64 {
        self.total_value()
    }

    /// Old name of [`Portfolio::allocation`].
    #[deprecated(since = "0.12.0", note = "renamed to `allocation`")]
    pub fn get_allocation(&self) -> HashMap<String, f64> {
        self.allocation()
    }

    /// Old name of [`Portfolio::historic_securities_value`].
    #[deprecated(since = "0.12.0", note = "renamed to `historic_securities_value`")]
    pub async fn get_historic_securities_value(&self, date: DateTime<Utc>) -> Result<f64> {
        self.historic_securities_value(date).await
    }

    /// Old name of [`Portfolio::historic_securities_value_with`].
    #[deprecated(since = "0.12.0", note = "renamed to `historic_securities_value_with`")]
    pub async fn get_historic_securities_value_with<P: QuoteProvider>(
        &self,
        provider: &P,
        date: DateTime<Utc>,
    ) -> Result<f64> {
        self.historic_securities_value_with(provider, date).await
    }
}

impl PortfolioPosition {
    /// Old name of [`PortfolioPosition::display_name`].
    #[deprecated(since = "0.12.0", note = "renamed to `display_name`")]
    pub fn get_name(&self) -> &str {
        self.display_name()
    }

    /// Old name of [`PortfolioPosition::name`].
    #[deprecated(since = "0.12.0", note = "renamed to `name`")]
    pub fn get_name_option(&self) -> Option<&str> {
        self.name()
    }

    /// Old name of [`PortfolioPosition::asset_class`].
    #[deprecated(since = "0.12.0", note = "renamed to `asset_class`")]
    pub fn get_asset_class(&self) -> &str {
        self.asset_class()
    }

    /// Old name of [`PortfolioPosition::balance`].
    #[deprecated(since = "0.12.0", note = "renamed to `balance`")]
    pub fn get_balance(&self) -> f64 {
        self.balance()
    }

    /// Old name of [`PortfolioPosition::amount`].
    #[deprecated(since = "0.12.0", note = "renamed to `amount`")]
    pub fn get_amount(&self) -> f64 {
        self.amount()
    }

    /// Old name of [`PortfolioPosition::ticker`].
    #[deprecated(since = "0.12.0", note = "renamed to `ticker`")]
    pub fn get_ticker(&self) -> Option<&str> {
        self.ticker()
    }

    /// Old name of [`PortfolioPosition::purchases`].
    #[deprecated(since = "0.12.0", note = "renamed to `purchases`")]
    pub fn get_purchases(&self) -> &[Purchase] {
        self.purchases()
    }

    /// Old name of [`PortfolioPosition::previous_close`].
    #[deprecated(since = "0.12.0", note = "renamed to `previous_close`")]
    pub fn get_previous_close(&self) -> Option<f64> {
        self.previous_close()
    }
}

impl Policy {
    /// Old name of [`Policy::allocation_target`].
    #[deprecated(since = "0.12.0", note = "renamed to `allocation_target`")]
    pub fn get_allocation(&self, asset_class: &str) -> Option<&AllocationTarget> {
        self.allocation_target(asset_class)
    }
}

#[cfg(test)]
#[allow(deprecated)]
mod tests {
    use super::*;
    use crate::services::quotes::{AnyProvider, FixtureProvider};

    const POSITIONS: &str = r#"[
        {"Name": "Fund", "Ticker": "FAKE", "AssetClass": "Stocks", "Amount": 2,
         "Purchases": [{"Date": "2025-03-01", "Quantity": 2, "Price": 80}]},
        {"AssetClass": "Cash", "Amount": 100}]"#;

    fn fixture() -> FixtureProvider {
        FixtureProvider::from_json(
            r#"{"latest": {"FAKE": {"price": 100.0, "currency": "EUR"}},
                "previous_close": {"FAKE": 90.0}, "close_on": {"FAKE": 50.0}}"#,
        )
        .unwrap()
    }

    async fn state() -> AppState {
        let quotes = AnyProvider::Fixture(Box::new(fixture()));
        let state = AppState::with_quotes("EUR".to_string(), quotes);
        state.set_positions_json(POSITIONS.to_string()).await;
        state
    }

    #[tokio::test]
    async fn app_state_aliases_return_the_loaded_portfolio() {
        let state = state().await;
        assert_eq!(state.get_positions().await.len(), 2);
        let fund = state.get_position(0).await.unwrap();
        assert_eq!(fund.name.as_deref(), Some("Fund"));
        let key = PositionKey::Id(fund.position_id.unwrap());
        assert_eq!(state.get_position_by_key(&key).await.unwrap().id, 0);
        assert_eq!(state.get_portfolio_summary().await.total_value, 300.0);
        assert_eq!(state.get_allocation().await[0].asset_class, "Stocks");
        assert_eq!(state.get_performance().await.unrealized_pnl, 40.0);
        let context = state.get_context().await.unwrap().to_markdown();
        assert!(context.contains("Total Value: 300.00 EUR"), "{context}");

        let policy = crate::policy::default_balanced_growth_policy();
        state
            .set_policy_from_toml(&policy.to_toml().unwrap())
            .await
            .unwrap();
        let review = state.get_review().await.unwrap();
        assert_eq!(review.policy_name, "Balanced Growth");
        let simulation = state.get_simulation().await.unwrap();
        assert_eq!(simulation.policy_name, "Balanced Growth");
        assert_eq!(
            policy.get_allocation("stocks").unwrap().target_percent,
            55.0
        );
    }

    #[tokio::test]
    async fn portfolio_aliases_return_the_same_values() {
        assert_eq!(from_string(POSITIONS).unwrap().len(), 2);
        let portfolio = state().await.portfolio().await;
        assert_eq!(portfolio.get_total_value(), 300.0);
        assert_eq!(portfolio.get_allocation(), portfolio.allocation());
        let date = Utc::now();
        let quotes = fixture();
        let value = portfolio.get_historic_securities_value_with(&quotes, date);
        assert_eq!(value.await.unwrap(), 100.0);
        // Without tickers, there is nothing to look up.
        let empty = Portfolio::new();
        let value = empty.get_historic_securities_value(date);
        assert_eq!(value.await.unwrap(), 0.0);

        let fund = &portfolio.positions[0];
        assert_eq!(fund.get_name(), "Fund");
        assert_eq!(fund.get_name_option(), Some("Fund"));
        assert_eq!(fund.get_asset_class(), "Stocks");
        assert_eq!(fund.get_balance(), 200.0);
        assert_eq!(fund.get_amount(), 2.0);
        assert_eq!(fund.get_ticker(), Some("FAKE"));
        assert_eq!(fund.get_purchases().len(), 1);
        assert_eq!(fund.get_previous_close(), Some(90.0));
    }
}
