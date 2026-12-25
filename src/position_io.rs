//! Live Yahoo Finance requests behind [`crate::services::quotes::YahooProvider`].
//!
//! Excluded from the coverage gate (`*_io.rs`): every function here performs a
//! network request, which tests must not do. Each one only builds the client,
//! makes the request and hands the raw result to a function in
//! `position.rs` (caching, fallback and parsing), which is tested offline.
//! The network tests for these calls are `#[ignore]`d below.

use std::sync::{Arc, OnceLock};

use chrono::{DateTime, Utc};
use time::OffsetDateTime;
use yahoo_finance_api as yahoo;

use crate::services::quotes::{DailyBar, Quote, QuoteError};

/// Return the Yahoo client that the whole process shares.
///
/// Creating a client takes a few milliseconds because it loads the TLS
/// certificates. Sharing one also keeps connections open between requests.
///
/// The connections belong to the Tokio runtime that opened them. Use a single
/// runtime for all quote requests, as the `portfolio_rs` binary does.
pub(crate) fn yahoo_connector() -> Result<&'static yahoo::YahooConnector, yahoo::YahooError> {
    static CONNECTOR: OnceLock<yahoo::YahooConnector> = OnceLock::new();
    if let Some(connector) = CONNECTOR.get() {
        return Ok(connector);
    }
    let connector = yahoo::YahooConnector::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()?;
    Ok(CONNECTOR.get_or_init(|| connector))
}

fn provider_error(e: yahoo::YahooError) -> QuoteError {
    QuoteError::Provider(e.to_string())
}

/// Latest quote, falling back to the last good response.
pub(crate) async fn yahoo_latest(symbol: &str) -> Result<Quote, QuoteError> {
    let connector = yahoo_connector().map_err(provider_error)?;
    super::latest_from(symbol, connector.get_latest_quotes(symbol, "1d").await)
}

/// Previous close from the last 7 days, falling back to the last good one.
pub(crate) async fn yahoo_previous_close(symbol: &str) -> Result<f64, QuoteError> {
    let connector = yahoo_connector().map_err(provider_error)?;
    let end = OffsetDateTime::now_utc();
    let start = end - time::Duration::days(7);
    let fetched = connector.get_quote_history(symbol, start, end).await;
    super::previous_close_from(symbol, fetched, Utc::now())
}

/// Return the daily prices of `ticker` between `from` and `to`.
///
/// If the range ended more than a day ago, its prices are final, and a response
/// that contains prices is reused for a day. In all other cases, every call
/// sends a request, and an earlier response is only used if that request fails.
///
/// # Errors
///
/// Returns the Yahoo error if the request fails and no earlier response for
/// the same ticker and range is cached.
pub async fn fetch_price_history(
    ticker: &str,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> Result<Arc<yahoo::YResponse>, yahoo::YahooError> {
    let now = Utc::now();
    if let Some(history) = super::settled_history(ticker, from, to, now) {
        return Ok(history);
    }
    let connector = yahoo_connector()?;
    let (start, end) = super::offset_range(from, to);
    let fetched = connector.get_quote_history(ticker, start, end).await;
    super::history_from(ticker, from, to, now, fetched)
}

/// Old name of [`fetch_price_history`].
///
/// # Errors
///
/// Returns the same errors as [`fetch_price_history`].
#[deprecated(since = "0.12.0", note = "renamed to `fetch_price_history`")]
pub async fn get_historic_price(
    ticker: &str,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> Result<Arc<yahoo::YResponse>, yahoo::YahooError> {
    fetch_price_history(ticker, from, to).await
}

/// Daily bars in `[from, to]`, dated in the exchange's local time zone.
pub(crate) async fn yahoo_daily_bars(
    symbol: &str,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> Result<Vec<DailyBar>, QuoteError> {
    super::daily_bars_from(symbol, fetch_price_history(symbol, from, to).await)
}

/// Short name of a ticker, falling back to the last good one.
pub(crate) async fn yahoo_name(symbol: &str) -> Option<String> {
    let connector = yahoo_connector().ok()?;
    super::name_from(symbol, connector.search_ticker(symbol).await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::money::{dec, Decimal};
    use crate::position::{handle_position, PortfolioPosition, PriceStatus};
    use chrono::TimeZone;

    #[tokio::test]
    #[ignore = "requires network access to Yahoo Finance"]
    async fn test_yahoo_name() {
        assert_eq!(yahoo_name("AAPL").await.as_deref(), Some("Apple Inc."));
        assert_eq!(yahoo_name("BTC-EUR").await.as_deref(), Some("Bitcoin EUR"));
    }

    #[tokio::test]
    #[ignore = "requires network access to Yahoo Finance"]
    async fn test_yahoo_latest() {
        assert!(yahoo_latest("AAPL").await.unwrap().price > 0.0);
    }

    #[tokio::test]
    #[ignore = "requires network access to Yahoo Finance"]
    async fn test_get_historic_price() {
        let date = Utc.with_ymd_and_hms(2020, 1, 1, 0, 0, 0).unwrap();
        let quote = fetch_price_history("AAPL", date, date + chrono::Duration::days(3))
            .await
            .unwrap();
        assert_eq!(
            quote.quotes().unwrap().last().unwrap().close,
            74.35749816894531
        );
    }

    #[tokio::test]
    #[ignore = "requires network access to Yahoo Finance"]
    async fn test_handle_position() {
        let mut position = PortfolioPosition {
            id: None,
            name: None,
            ticker: Some("AAPL".to_string()),
            asset_class: "Stock".to_string(),
            amount: dec(1.0),
            last_spot: Decimal::ZERO,
            price_status: PriceStatus::Live,
            price_currency: None,
            price_as_of: None,
            price_source: None,
            fx_from_cache: false,
            excluded_estimate: None,
            currency: None,
            runtime: Default::default(),
            fx_rate: None,
            purchases: vec![],
            previous_close: None,
        };

        let updated_position = handle_position(&mut position)
            .await
            .expect("Error handling position");
        assert_eq!(updated_position.display_name(), "Apple Inc.");
        assert_eq!(
            updated_position.balance(),
            updated_position.amount() * updated_position.market_price()
        );
    }
}
