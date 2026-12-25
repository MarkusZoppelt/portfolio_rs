//! The [`QuoteProvider`] implementation for Yahoo Finance.
//!
//! This file is excluded from the coverage gate (`*_io.rs`), because every
//! function here needs the network. Each one only calls a function in
//! [`crate::position`] or `quotes.rs`, where the logic is tested offline.

use chrono::{DateTime, Utc};

use super::quotes::{
    bars_close_before, bars_close_on_or_after, DailyBar, DailyBarSource, Quote, QuoteError,
    QuoteProvider, YahooProvider,
};

impl DailyBarSource for YahooProvider {
    async fn daily_bars(
        &self,
        symbol: &str,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<DailyBar>, QuoteError> {
        crate::position::yahoo_daily_bars(symbol, from, to).await
    }
}

impl QuoteProvider for YahooProvider {
    async fn latest(&self, symbol: &str) -> Result<Quote, QuoteError> {
        crate::position::yahoo_latest(symbol).await
    }

    async fn previous_close(&self, symbol: &str) -> Result<f64, QuoteError> {
        crate::position::yahoo_previous_close(symbol).await
    }

    async fn close_on(&self, symbol: &str, date: DateTime<Utc>) -> Result<f64, QuoteError> {
        bars_close_on_or_after(self, symbol, date).await
    }

    async fn close_before(&self, symbol: &str, date: DateTime<Utc>) -> Result<f64, QuoteError> {
        bars_close_before(self, symbol, date).await
    }

    async fn name(&self, symbol: &str) -> Option<String> {
        crate::position::yahoo_name(symbol).await
    }
}
