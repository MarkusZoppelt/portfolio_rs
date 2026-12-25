//! The interface for prices in the terminal UI.

use std::future::Future;

use chrono::{DateTime, Utc};

use super::NetworkStatus;
use crate::portfolio::Portfolio;

/// Loads current and past prices.
///
/// The real implementation is `live_io::ConfiguredLive`. Tests use fixed
/// prices.
pub(crate) trait LiveData: Send + Sync + 'static {
    /// Returns the portfolio in `positions_str` with its latest prices.
    fn portfolio(
        &self,
        positions_str: String,
    ) -> impl Future<Output = (Portfolio, NetworkStatus)> + Send;

    /// Returns `true` if [`LiveData::history`] may be called.
    fn fetches_history(&self) -> bool;

    /// Returns the closing prices of `ticker` from `start` to `end`, oldest
    /// first.
    fn history(
        &self,
        ticker: &str,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> impl Future<Output = Option<Vec<f64>>> + Send;
}
