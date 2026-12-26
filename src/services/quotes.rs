//! Sources for prices and exchange rates.
//!
//! [`QuoteProvider`] is the interface that every source implements. Programs
//! normally use [`AnyProvider`], which selects a source at run time. Tests can
//! use [`FixtureProvider`], which needs no network.
//!
//! A request contains only the symbol of a ticker or a currency pair, such as
//! `EURUSD=X`. Exchange rates are requested in the same way as prices.

use std::collections::HashMap;
use std::future::Future;

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Deserializer};

/// The latest price of a symbol.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Quote {
    /// The price. Always positive.
    pub price: f64,
    /// The currency of the price, if it is known.
    #[serde(default)]
    pub currency: Option<String>,
    /// The time of the price as an RFC 3339 string, if it is known.
    #[serde(default, alias = "asOf")]
    pub as_of: Option<String>,
    /// Where the price came from. This is not part of a fixture file.
    #[serde(skip)]
    pub source: PriceSource,
}

/// Where a price came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PriceSource {
    /// A successful request to the quote source.
    #[default]
    Live,
    /// The cache of last known prices.
    Cache,
    /// A fixture with fixed prices.
    Fixture,
}

impl PriceSource {
    /// Returns the source as lowercase text, such as `live`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Cache => "cache",
            Self::Fixture => "fixture",
        }
    }
}

/// The reason why there is no price.
#[derive(Debug, thiserror::Error)]
pub enum QuoteError {
    /// The source has no usable price for this symbol.
    #[error("no quote available for {0}")]
    Unavailable(String),
    /// The request failed. Contains the error message.
    #[error("quote lookup failed: {0}")]
    Provider(String),
}

/// The closing price of one trading day.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
pub struct DailyBar {
    /// The date in the time zone of the exchange.
    #[serde(deserialize_with = "de_date")]
    pub date: NaiveDate,
    /// The closing price.
    pub close: f64,
}

fn de_date<'de, D: Deserializer<'de>>(d: D) -> Result<NaiveDate, D::Error> {
    let s = String::deserialize(d)?;
    NaiveDate::parse_from_str(&s, "%Y-%m-%d").map_err(serde::de::Error::custom)
}

fn usable(bar: &&DailyBar) -> bool {
    bar.close > 0.0 && bar.close.is_finite()
}

/// Returns the closing price of the first trading day on or after `date`.
///
/// This is the price for a purchase on `date`, even if the exchange was closed
/// that day.
///
/// # Examples
///
/// ```
/// use chrono::NaiveDate;
/// use portfolio_rs::services::quotes::{first_close_on_or_after, DailyBar};
///
/// let monday = NaiveDate::from_ymd_opt(2026, 1, 5).unwrap();
/// let sunday = NaiveDate::from_ymd_opt(2026, 1, 4).unwrap();
/// let bars = [DailyBar { date: monday, close: 100.0 }];
/// assert_eq!(first_close_on_or_after(&bars, sunday), Some(100.0));
/// ```
pub fn first_close_on_or_after(bars: &[DailyBar], date: NaiveDate) -> Option<f64> {
    bars.iter()
        .filter(usable)
        .filter(|b| b.date >= date)
        .min_by_key(|b| b.date)
        .map(|b| b.close)
}

/// Returns the closing price of the last trading day before `date`.
///
/// This is the starting value of a period that begins on `date`.
pub fn last_close_before(bars: &[DailyBar], date: NaiveDate) -> Option<f64> {
    bars.iter()
        .filter(usable)
        .filter(|b| b.date < date)
        .max_by_key(|b| b.date)
        .map(|b| b.close)
}

/// A source of prices.
///
/// An implementation must not print anything. The MCP server uses the standard
/// output for its protocol.
pub trait QuoteProvider: Send + Sync + 'static {
    /// Returns the latest price of `symbol`.
    fn latest(&self, symbol: &str) -> impl Future<Output = Result<Quote, QuoteError>> + Send;
    /// Returns the closing price of the previous trading day.
    fn previous_close(&self, symbol: &str) -> impl Future<Output = Result<f64, QuoteError>> + Send;
    /// Returns the closing price for a purchase on `date`.
    ///
    /// This is the first trading day on or after `date`.
    fn close_on(
        &self,
        symbol: &str,
        date: DateTime<Utc>,
    ) -> impl Future<Output = Result<f64, QuoteError>> + Send;
    /// Returns the closing price of the first trading day on or after `date`.
    ///
    /// The default implementation calls [`QuoteProvider::close_on`].
    fn close_on_or_after(
        &self,
        symbol: &str,
        date: DateTime<Utc>,
    ) -> impl Future<Output = Result<f64, QuoteError>> + Send {
        self.close_on(symbol, date)
    }
    /// Returns the closing price of the last trading day before `date`.
    ///
    /// The default implementation calls [`QuoteProvider::close_on`]. A source
    /// that knows past prices should replace it.
    fn close_before(
        &self,
        symbol: &str,
        date: DateTime<Utc>,
    ) -> impl Future<Output = Result<f64, QuoteError>> + Send {
        self.close_on(symbol, date)
    }
    /// Returns the name of the company or fund, if it is known.
    fn name(&self, symbol: &str) -> impl Future<Output = Option<String>> + Send;
    /// Returns the last known price and its currency, no matter how old it is.
    ///
    /// It is only used for estimates and never as a current price. The default
    /// implementation returns `None`.
    fn last_known(&self, _symbol: &str) -> Option<(f64, Option<String>)> {
        None
    }
    /// Returns the time of the price from [`QuoteProvider::last_known`].
    ///
    /// The default implementation returns `None`.
    fn last_known_as_of(&self, _symbol: &str) -> Option<String> {
        None
    }
    /// Returns `true` if the prices come from a fixture.
    ///
    /// The default implementation returns `false`.
    fn is_fixture(&self) -> bool {
        false
    }
}

/// Prices from Yahoo Finance.
///
/// If a request fails, the last successful response of the same process is
/// used.
#[derive(Debug, Clone, Copy, Default)]
pub struct YahooProvider;

/// A source of daily closing prices. This is all that the lookups of past
/// prices need.
pub(crate) trait DailyBarSource: Sync {
    /// Returns the closing prices from `from` to `to`, with dates in the time
    /// zone of the exchange.
    fn daily_bars(
        &self,
        symbol: &str,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> impl Future<Output = Result<Vec<DailyBar>, QuoteError>> + Send;
}

/// Returns the first close in the week after `date`, from a request to `source`.
///
/// The request starts a day earlier. In Sydney, for example, a trading day can
/// start before midnight UTC.
pub(crate) async fn bars_close_on_or_after(
    source: &impl DailyBarSource,
    symbol: &str,
    date: DateTime<Utc>,
) -> Result<f64, QuoteError> {
    let bars = source
        .daily_bars(
            symbol,
            date - chrono::Duration::days(1),
            date + chrono::Duration::days(7),
        )
        .await?;
    first_close_on_or_after(&bars, date.date_naive())
        .ok_or_else(|| QuoteError::Unavailable(symbol.to_string()))
}

/// Returns the last close in the ten days before `date`, from a request to
/// `source`.
pub(crate) async fn bars_close_before(
    source: &impl DailyBarSource,
    symbol: &str,
    date: DateTime<Utc>,
) -> Result<f64, QuoteError> {
    // Start at midnight. Every lookup on the same day then asks for the same
    // range, and `fetch_price_history` can answer it from its cache.
    let date = date.date_naive().and_time(chrono::NaiveTime::MIN).and_utc();
    let bars = source
        .daily_bars(
            symbol,
            date - chrono::Duration::days(10),
            date + chrono::Duration::days(1),
        )
        .await?;
    last_close_before(&bars, date.date_naive())
        .ok_or_else(|| QuoteError::Unavailable(symbol.to_string()))
}

/// Fixed prices for tests and demos.
///
/// Every field is a map with the symbol as its key. A lookup of a past price
/// uses `history` if the symbol is in it, and `close_on` otherwise.
///
/// # Examples
///
/// ```
/// use portfolio_rs::{FixtureProvider, QuoteProvider};
///
/// # #[tokio::main(flavor = "current_thread")]
/// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let quotes = FixtureProvider::from_json(
///     r#"{
///         "latest": {"FAKE": {"price": 100.0, "currency": "EUR"}},
///         "previous_close": {"FAKE": 99.0},
///         "names": {"FAKE": "Fake Fund"},
///         "history": {"FAKE": [{"date": "2025-01-02", "close": 80.0}]}
///     }"#,
/// )?;
/// assert_eq!(quotes.latest("FAKE").await?.price, 100.0);
/// assert!(quotes.latest("OTHER").await.is_err());
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone, Default, Deserialize)]
pub struct FixtureProvider {
    /// The latest prices.
    #[serde(default)]
    pub latest: HashMap<String, Quote>,
    /// The closing prices of the previous trading day.
    #[serde(default)]
    pub previous_close: HashMap<String, f64>,
    /// Past closing prices for symbols without a `history`. They apply to every
    /// date.
    #[serde(default)]
    pub close_on: HashMap<String, f64>,
    /// The names of the symbols.
    #[serde(default)]
    pub names: HashMap<String, String>,
    /// Closing prices by date.
    #[serde(default)]
    pub history: HashMap<String, Vec<DailyBar>>,
}

impl FixtureProvider {
    /// Reads a fixture from JSON. All fields are optional.
    ///
    /// # Errors
    ///
    /// Returns an error if `json` is not valid or a field has the wrong type.
    pub fn from_json(json: &str) -> serde_json::Result<Self> {
        serde_json::from_str(json)
    }
}

impl TryFrom<serde_json::Map<String, serde_json::Value>> for FixtureProvider {
    type Error = serde_json::Error;

    fn try_from(map: serde_json::Map<String, serde_json::Value>) -> Result<Self, Self::Error> {
        serde_json::from_value(serde_json::Value::Object(map))
    }
}

/// Returns the price of `symbol` in `map`, if it is usable.
fn lookup(map: &HashMap<String, f64>, symbol: &str) -> Result<f64, QuoteError> {
    map.get(symbol)
        .copied()
        .filter(|v| *v > 0.0 && v.is_finite())
        .ok_or_else(|| QuoteError::Unavailable(symbol.to_string()))
}

impl QuoteProvider for FixtureProvider {
    async fn latest(&self, symbol: &str) -> Result<Quote, QuoteError> {
        self.latest
            .get(symbol)
            .filter(|q| q.price > 0.0 && q.price.is_finite())
            .cloned()
            .map(|q| Quote {
                source: PriceSource::Fixture,
                ..q
            })
            .ok_or_else(|| QuoteError::Unavailable(symbol.to_string()))
    }

    async fn previous_close(&self, symbol: &str) -> Result<f64, QuoteError> {
        lookup(&self.previous_close, symbol)
    }

    async fn close_on(&self, symbol: &str, date: DateTime<Utc>) -> Result<f64, QuoteError> {
        match self.history.get(symbol) {
            Some(bars) => first_close_on_or_after(bars, date.date_naive())
                .ok_or_else(|| QuoteError::Unavailable(symbol.to_string())),
            None => lookup(&self.close_on, symbol),
        }
    }

    async fn close_before(&self, symbol: &str, date: DateTime<Utc>) -> Result<f64, QuoteError> {
        match self.history.get(symbol) {
            Some(bars) => last_close_before(bars, date.date_naive())
                .ok_or_else(|| QuoteError::Unavailable(symbol.to_string())),
            None => lookup(&self.close_on, symbol),
        }
    }

    async fn name(&self, symbol: &str) -> Option<String> {
        self.names.get(symbol).cloned()
    }
}

/// A quote source that is selected at run time.
///
/// [`QuoteProvider`] cannot be used as a trait object. This enum wraps all
/// sources that the program supports.
#[derive(Debug, Clone, Default)]
pub enum AnyProvider {
    /// Prices from Yahoo Finance.
    #[default]
    Yahoo,
    /// No prices at all. Never uses the network.
    Offline,
    /// Fixed prices for tests and demos.
    Fixture(Box<FixtureProvider>),
    /// Another source, with a cache for prices that cannot be loaded.
    Cached(std::sync::Arc<crate::services::quote_cache::CachedProvider>),
}

/// The environment variable that selects the quote source.
///
/// - `yahoo`, or no value: Yahoo Finance.
/// - `offline`: no prices and no network access.
/// - `fixture:<path>`: the prices in a JSON file. See [`FixtureProvider`] for
///   the format.
pub const QUOTES_ENV: &str = "PORTFOLIO_RS_QUOTES";

impl AnyProvider {
    /// Returns `yahoo`, `offline` or `fixture`. For a cached source, this is the
    /// name of the source behind the cache.
    pub fn source_name(&self) -> &'static str {
        match self {
            Self::Yahoo => "yahoo",
            Self::Offline => "offline",
            Self::Fixture(_) => "fixture",
            Self::Cached(c) => c.inner().source_name(),
        }
    }

    /// Saves the cache of last known prices, if there is one.
    ///
    /// A failure is printed as a warning.
    pub fn flush_cache(&self) {
        if let Self::Cached(c) = self {
            if let Err(e) = c.flush() {
                eprintln!("Warning: quote cache not written: {e:#}");
            }
        }
    }

    /// Parses a value of the environment variable in [`QUOTES_ENV`].
    ///
    /// # Errors
    ///
    /// Returns a message if `spec` is not a known value or the fixture file
    /// cannot be read.
    ///
    /// # Examples
    ///
    /// ```
    /// use portfolio_rs::AnyProvider;
    ///
    /// assert_eq!(AnyProvider::from_spec("offline")?.source_name(), "offline");
    /// assert!(AnyProvider::from_spec("unknown").is_err());
    /// # Ok::<(), String>(())
    /// ```
    pub fn from_spec(spec: &str) -> Result<Self, String> {
        let spec = spec.trim();
        match spec {
            "" | "yahoo" => Ok(Self::Yahoo),
            "offline" => Ok(Self::Offline),
            _ => match spec.strip_prefix("fixture:") {
                Some(path) if !path.is_empty() => {
                    let json = std::fs::read_to_string(path)
                        .map_err(|e| format!("cannot read quote fixture {path}: {e}"))?;
                    let fixture = FixtureProvider::from_json(&json)
                        .map_err(|e| format!("invalid quote fixture {path}: {e}"))?;
                    Ok(Self::Fixture(Box::new(fixture)))
                }
                _ => Err(format!(
                    "unknown {QUOTES_ENV} value {spec:?} (expected yahoo, offline or fixture:<path>)"
                )),
            },
        }
    }

    /// Returns the source that the user selected with [`QUOTES_ENV`].
    ///
    /// The variable is read once. If its value is not valid, this prints a
    /// warning and returns [`AnyProvider::Offline`], so that a typo never
    /// causes network requests.
    pub fn configured() -> &'static AnyProvider {
        static CONFIGURED: std::sync::OnceLock<AnyProvider> = std::sync::OnceLock::new();
        CONFIGURED.get_or_init(|| {
            let spec = std::env::var(QUOTES_ENV).unwrap_or_default();
            Self::from_spec(&spec).unwrap_or_else(|err| {
                eprintln!("Warning: {err}; using offline quotes");
                Self::Offline
            })
        })
    }
}

impl QuoteProvider for AnyProvider {
    async fn latest(&self, symbol: &str) -> Result<Quote, QuoteError> {
        match self {
            Self::Cached(c) => c.latest(symbol).await,
            _ => self.base(&YahooProvider).latest(symbol).await,
        }
    }

    async fn previous_close(&self, symbol: &str) -> Result<f64, QuoteError> {
        match self {
            Self::Cached(c) => c.previous_close(symbol).await,
            _ => self.base(&YahooProvider).previous_close(symbol).await,
        }
    }

    async fn close_on(&self, symbol: &str, date: DateTime<Utc>) -> Result<f64, QuoteError> {
        match self {
            Self::Cached(c) => c.close_on(symbol, date).await,
            _ => self.base(&YahooProvider).close_on(symbol, date).await,
        }
    }

    async fn close_on_or_after(
        &self,
        symbol: &str,
        date: DateTime<Utc>,
    ) -> Result<f64, QuoteError> {
        // Dispatch, so a fixture's date-aware override is not skipped.
        match self {
            Self::Cached(c) => c.close_on(symbol, date).await,
            _ => self.base(&YahooProvider).close_on(symbol, date).await,
        }
    }

    async fn close_before(&self, symbol: &str, date: DateTime<Utc>) -> Result<f64, QuoteError> {
        match self {
            Self::Cached(c) => c.close_before(symbol, date).await,
            _ => self.base(&YahooProvider).close_before(symbol, date).await,
        }
    }

    async fn name(&self, symbol: &str) -> Option<String> {
        match self {
            Self::Cached(c) => c.name(symbol).await,
            _ => self.base(&YahooProvider).name(symbol).await,
        }
    }

    fn last_known(&self, symbol: &str) -> Option<(f64, Option<String>)> {
        match self {
            Self::Cached(c) => c.last_known_entry(symbol),
            _ => None,
        }
    }
    fn last_known_as_of(&self, symbol: &str) -> Option<String> {
        match self {
            Self::Cached(c) => c.last_known_as_of(symbol),
            _ => None,
        }
    }
    fn is_fixture(&self) -> bool {
        match self {
            Self::Fixture(_) => true,
            Self::Cached(c) => c.is_fixture(),
            _ => false,
        }
    }
}

/// A source without a cache. `Y` is [`YahooProvider`] everywhere except in
/// tests.
enum Base<'a, Y> {
    Yahoo(&'a Y),
    Offline,
    Fixture(&'a FixtureProvider),
}

impl<Y: QuoteProvider> Base<'_, Y> {
    async fn latest(&self, symbol: &str) -> Result<Quote, QuoteError> {
        match self {
            Self::Yahoo(y) => y.latest(symbol).await,
            Self::Offline => OfflineProvider.latest(symbol).await,
            Self::Fixture(f) => f.latest(symbol).await,
        }
    }

    async fn previous_close(&self, symbol: &str) -> Result<f64, QuoteError> {
        match self {
            Self::Yahoo(y) => y.previous_close(symbol).await,
            Self::Offline => OfflineProvider.previous_close(symbol).await,
            Self::Fixture(f) => f.previous_close(symbol).await,
        }
    }

    async fn close_on(&self, symbol: &str, date: DateTime<Utc>) -> Result<f64, QuoteError> {
        match self {
            Self::Yahoo(y) => y.close_on(symbol, date).await,
            Self::Offline => OfflineProvider.close_on(symbol, date).await,
            Self::Fixture(f) => f.close_on(symbol, date).await,
        }
    }

    async fn close_before(&self, symbol: &str, date: DateTime<Utc>) -> Result<f64, QuoteError> {
        match self {
            Self::Yahoo(y) => y.close_before(symbol, date).await,
            Self::Offline => OfflineProvider.close_before(symbol, date).await,
            Self::Fixture(f) => f.close_before(symbol, date).await,
        }
    }

    async fn name(&self, symbol: &str) -> Option<String> {
        match self {
            Self::Yahoo(y) => y.name(symbol).await,
            Self::Offline => OfflineProvider.name(symbol).await,
            Self::Fixture(f) => f.name(symbol).await,
        }
    }
}

/// The non-cached providers [`CachedProvider`](crate::services::quote_cache::CachedProvider)
/// wraps (a cached provider inside a cache is treated as offline). Kept
/// separate from [`AnyProvider`]'s impl so the future types are not recursive.
impl AnyProvider {
    /// Returns the source behind the cache, with `yahoo` as the Yahoo source. A
    /// cache inside a cache counts as offline.
    fn base<'a, Y>(&'a self, yahoo: &'a Y) -> Base<'a, Y> {
        match self {
            Self::Yahoo => Base::Yahoo(yahoo),
            Self::Fixture(f) => Base::Fixture(f),
            Self::Offline | Self::Cached(_) => Base::Offline,
        }
    }

    pub(crate) async fn base_latest(&self, symbol: &str) -> Result<Quote, QuoteError> {
        self.base(&YahooProvider).latest(symbol).await
    }

    pub(crate) async fn base_previous_close(&self, symbol: &str) -> Result<f64, QuoteError> {
        self.base(&YahooProvider).previous_close(symbol).await
    }

    pub(crate) async fn base_close_on(
        &self,
        symbol: &str,
        date: DateTime<Utc>,
    ) -> Result<f64, QuoteError> {
        self.base(&YahooProvider).close_on(symbol, date).await
    }

    pub(crate) async fn base_close_before(
        &self,
        symbol: &str,
        date: DateTime<Utc>,
    ) -> Result<f64, QuoteError> {
        self.base(&YahooProvider).close_before(symbol, date).await
    }

    pub(crate) async fn base_name(&self, symbol: &str) -> Option<String> {
        self.base(&YahooProvider).name(symbol).await
    }
}

/// A source that has no prices and never uses the network.
#[derive(Debug, Clone, Copy, Default)]
pub struct OfflineProvider;

impl QuoteProvider for OfflineProvider {
    async fn latest(&self, symbol: &str) -> Result<Quote, QuoteError> {
        Err(QuoteError::Unavailable(symbol.to_string()))
    }

    async fn previous_close(&self, symbol: &str) -> Result<f64, QuoteError> {
        Err(QuoteError::Unavailable(symbol.to_string()))
    }

    async fn close_on(&self, symbol: &str, _date: DateTime<Utc>) -> Result<f64, QuoteError> {
        Err(QuoteError::Unavailable(symbol.to_string()))
    }

    async fn name(&self, _symbol: &str) -> Option<String> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    // Fri 2025-01-03, Mon 2025-01-06, Tue 2025-01-07 (weekend in between).
    fn bars() -> Vec<DailyBar> {
        vec![
            DailyBar {
                date: d(2025, 1, 7),
                close: 12.0,
            },
            DailyBar {
                date: d(2025, 1, 3),
                close: 10.0,
            },
            DailyBar {
                date: d(2025, 1, 6),
                close: 11.0,
            },
        ]
    }

    #[test]
    fn test_purchase_uses_first_bar_on_or_after_date() {
        assert_eq!(first_close_on_or_after(&bars(), d(2025, 1, 3)), Some(10.0));
        // Saturday buy -> Monday close, not the last bar of the window.
        assert_eq!(first_close_on_or_after(&bars(), d(2025, 1, 4)), Some(11.0));
        assert_eq!(first_close_on_or_after(&bars(), d(2025, 1, 8)), None);
    }

    #[test]
    fn test_period_start_uses_last_bar_before_date() {
        // Period starting Monday is measured from Friday's close.
        assert_eq!(last_close_before(&bars(), d(2025, 1, 6)), Some(10.0));
        assert_eq!(last_close_before(&bars(), d(2025, 1, 8)), Some(12.0));
        assert_eq!(last_close_before(&bars(), d(2025, 1, 3)), None);
    }

    #[tokio::test]
    async fn test_fixture_history_is_date_aware() {
        let fixture = FixtureProvider::from_json(
            r#"{"history": {"FAKE": [{"date": "2025-01-03", "close": 10.0},
                                     {"date": "2025-01-06", "close": 11.0}]}}"#,
        )
        .unwrap();
        let sat = Utc.with_ymd_and_hms(2025, 1, 4, 0, 0, 0).unwrap();
        assert_eq!(fixture.close_on("FAKE", sat).await.unwrap(), 11.0);
        assert_eq!(fixture.close_on_or_after("FAKE", sat).await.unwrap(), 11.0);
        assert_eq!(fixture.close_before("FAKE", sat).await.unwrap(), 10.0);
    }

    #[test]
    fn test_quotes_spec_parsing() {
        assert!(matches!(AnyProvider::from_spec(""), Ok(AnyProvider::Yahoo)));
        assert!(matches!(
            AnyProvider::from_spec("yahoo"),
            Ok(AnyProvider::Yahoo)
        ));
        assert!(matches!(
            AnyProvider::from_spec("offline"),
            Ok(AnyProvider::Offline)
        ));
        assert!(AnyProvider::from_spec("live").is_err());
        assert!(AnyProvider::from_spec("fixture:").is_err());
        assert!(AnyProvider::from_spec("fixture:/nonexistent/fake.json").is_err());

        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("quotes.json");
        std::fs::write(
            &path,
            r#"{"latest": {"FAKE": {"price": 2.5, "currency": "EUR"}}}"#,
        )
        .unwrap();
        let parsed = AnyProvider::from_spec(&format!("fixture:{}", path.display())).unwrap();
        assert!(matches!(&parsed, AnyProvider::Fixture(f) if f.latest["FAKE"].price == 2.5));
        std::fs::write(&path, "not json").unwrap();
        assert!(AnyProvider::from_spec(&format!("fixture:{}", path.display())).is_err());
    }

    #[test]
    fn test_price_source_names() {
        assert_eq!(PriceSource::Live.as_str(), "live");
        assert_eq!(PriceSource::Cache.as_str(), "cache");
        assert_eq!(PriceSource::Fixture.as_str(), "fixture");
        assert_eq!(PriceSource::default(), PriceSource::Live);
    }

    fn at(y: i32, m: u32, day: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, m, day, 0, 0, 0).unwrap()
    }

    /// Serves fixed bars (or fails) and records every requested window.
    struct Bars {
        bars: Option<Vec<DailyBar>>,
        windows: std::sync::Mutex<Vec<(DateTime<Utc>, DateTime<Utc>)>>,
    }

    impl Bars {
        fn new(bars: Option<Vec<DailyBar>>) -> Self {
            Self {
                bars,
                windows: Default::default(),
            }
        }

        fn windows(&self) -> Vec<(DateTime<Utc>, DateTime<Utc>)> {
            self.windows.lock().unwrap().clone()
        }
    }

    impl DailyBarSource for Bars {
        async fn daily_bars(
            &self,
            _symbol: &str,
            from: DateTime<Utc>,
            to: DateTime<Utc>,
        ) -> Result<Vec<DailyBar>, QuoteError> {
            self.windows.lock().unwrap().push((from, to));
            self.bars
                .clone()
                .ok_or_else(|| QuoteError::Provider("down".to_string()))
        }
    }

    #[tokio::test]
    async fn test_bars_close_on_or_after_fetches_a_week_around_the_date() {
        let source = Bars::new(Some(bars()));
        let sat = at(2025, 1, 4);
        assert_eq!(
            bars_close_on_or_after(&source, "FAKE", sat).await.unwrap(),
            11.0
        );
        assert_eq!(source.windows(), vec![(at(2025, 1, 3), at(2025, 1, 11))]);

        let late = bars_close_on_or_after(&source, "FAKE", at(2025, 1, 8)).await;
        assert!(matches!(late, Err(QuoteError::Unavailable(s)) if s == "FAKE"));

        let down = Bars::new(None);
        let err = bars_close_on_or_after(&down, "FAKE", sat).await;
        assert!(matches!(err, Err(QuoteError::Provider(m)) if m == "down"));
    }

    #[tokio::test]
    async fn test_bars_close_before_fetches_ten_days_back() {
        let source = Bars::new(Some(bars()));
        let mon = at(2025, 1, 6);
        let noon = mon + chrono::Duration::hours(12);
        assert_eq!(
            bars_close_before(&source, "FAKE", noon).await.unwrap(),
            10.0
        );
        assert_eq!(source.windows(), vec![(at(2024, 12, 27), at(2025, 1, 7))]);

        let early = bars_close_before(&source, "FAKE", at(2025, 1, 3)).await;
        assert!(matches!(early, Err(QuoteError::Unavailable(s)) if s == "FAKE"));

        let down = Bars::new(None);
        assert!(matches!(
            bars_close_before(&down, "FAKE", mon).await,
            Err(QuoteError::Provider(_))
        ));
    }

    /// Stand-in for the Yahoo backend with distinct values per lookup.
    struct StubYahoo;

    impl QuoteProvider for StubYahoo {
        async fn latest(&self, _symbol: &str) -> Result<Quote, QuoteError> {
            Ok(Quote {
                price: 7.0,
                currency: Some("USD".to_string()),
                as_of: None,
                source: PriceSource::Live,
            })
        }
        async fn previous_close(&self, _symbol: &str) -> Result<f64, QuoteError> {
            Ok(6.0)
        }
        async fn close_on(&self, _symbol: &str, _date: DateTime<Utc>) -> Result<f64, QuoteError> {
            Ok(5.0)
        }
        async fn close_before(
            &self,
            _symbol: &str,
            _date: DateTime<Utc>,
        ) -> Result<f64, QuoteError> {
            Ok(4.0)
        }
        async fn name(&self, symbol: &str) -> Option<String> {
            Some(format!("Stub {symbol}"))
        }
    }

    #[tokio::test]
    async fn test_yahoo_resolves_to_the_yahoo_backend() {
        let any = AnyProvider::Yahoo;
        let base = any.base(&StubYahoo);
        let date = at(2025, 1, 6);
        assert_eq!(base.latest("X").await.unwrap().price, 7.0);
        assert_eq!(base.previous_close("X").await.unwrap(), 6.0);
        assert_eq!(base.close_on("X", date).await.unwrap(), 5.0);
        assert_eq!(base.close_before("X", date).await.unwrap(), 4.0);
        assert_eq!(base.name("X").await.as_deref(), Some("Stub X"));
    }

    fn cached(inner: AnyProvider, path: Option<std::path::PathBuf>) -> AnyProvider {
        AnyProvider::Cached(std::sync::Arc::new(
            crate::services::quote_cache::CachedProvider::new(inner, path, 7, true),
        ))
    }

    #[tokio::test]
    async fn test_fixture_resolves_to_itself_not_the_backend() {
        let any = fixture();
        let base = any.base(&StubYahoo);
        let sat = at(2025, 1, 4);
        assert_eq!(base.latest("FAKE").await.unwrap().price, 2.5);
        assert_eq!(base.previous_close("FAKE").await.unwrap(), 2.0);
        assert_eq!(base.close_on("HIST", sat).await.unwrap(), 11.0);
        assert_eq!(base.close_before("HIST", sat).await.unwrap(), 10.0);
        assert_eq!(base.name("FAKE").await.as_deref(), Some("Fake Co"));
    }

    #[tokio::test]
    async fn test_offline_and_nested_cache_never_reach_the_backend() {
        let date = at(2025, 1, 6);
        let nested = cached(AnyProvider::Offline, None);
        for any in [AnyProvider::Offline, nested] {
            let base = any.base(&StubYahoo);
            assert!(matches!(
                base.latest("X").await,
                Err(QuoteError::Unavailable(_))
            ));
            assert!(base.previous_close("X").await.is_err());
            assert!(base.close_on("X", date).await.is_err());
            assert!(base.close_before("X", date).await.is_err());
            assert_eq!(base.name("X").await, None);
        }
    }

    const FIXTURE: &str = r#"{
        "latest": {"FAKE": {"price": 2.5, "currency": "EUR", "asOf": "2025-01-06T17:00:00Z"},
                   "ZERO": {"price": 0.0, "currency": "EUR"}},
        "previous_close": {"FAKE": 2.0, "NEG": -1.0},
        "close_on": {"FAKE": 1.5},
        "names": {"FAKE": "Fake Co"},
        "history": {"HIST": [{"date": "2025-01-03", "close": 10.0},
                             {"date": "2025-01-06", "close": 11.0}]}
    }"#;

    fn fixture() -> AnyProvider {
        AnyProvider::Fixture(Box::new(FixtureProvider::from_json(FIXTURE).unwrap()))
    }

    #[tokio::test]
    async fn test_fixture_lookups_through_any_provider() {
        let any = fixture();
        let sat = at(2025, 1, 4);
        let q = any.latest("FAKE").await.unwrap();
        assert_eq!(q.price, 2.5);
        assert_eq!(q.currency.as_deref(), Some("EUR"));
        assert_eq!(q.as_of.as_deref(), Some("2025-01-06T17:00:00Z"));
        assert_eq!(q.source, PriceSource::Fixture);
        assert!(any.latest("ZERO").await.is_err(), "non-positive price");
        assert_eq!(any.previous_close("FAKE").await.unwrap(), 2.0);
        assert!(any.previous_close("NEG").await.is_err());
        // Without history, close_on ignores the date.
        assert_eq!(any.close_on("FAKE", sat).await.unwrap(), 1.5);
        assert_eq!(any.close_before("FAKE", sat).await.unwrap(), 1.5);
        assert_eq!(any.close_on_or_after("HIST", sat).await.unwrap(), 11.0);
        assert_eq!(any.close_before("HIST", sat).await.unwrap(), 10.0);
        assert!(any.close_on("HIST", at(2025, 1, 7)).await.is_err());
        assert!(any.close_before("HIST", at(2025, 1, 3)).await.is_err());
        assert_eq!(any.name("FAKE").await.as_deref(), Some("Fake Co"));
        assert_eq!(any.name("OTHER").await, None);
        assert!(any.is_fixture());
        assert_eq!(any.last_known("FAKE"), None);
        assert_eq!(any.last_known_as_of("FAKE"), None);
    }

    #[tokio::test]
    async fn test_offline_any_provider_fails_every_lookup() {
        let any = AnyProvider::Offline;
        let date = at(2025, 1, 6);
        assert!(matches!(any.latest("X").await, Err(QuoteError::Unavailable(s)) if s == "X"));
        assert!(any.previous_close("X").await.is_err());
        assert!(any.close_on("X", date).await.is_err());
        assert!(any.close_on_or_after("X", date).await.is_err());
        assert!(any.close_before("X", date).await.is_err());
        assert_eq!(any.name("X").await, None);
        assert!(!any.is_fixture());
        assert_eq!(any.last_known("X"), None);
        assert_eq!(any.last_known_as_of("X"), None);
    }

    #[tokio::test]
    async fn test_cached_any_provider_dispatches_to_the_cache() {
        let any = cached(fixture(), None);
        let sat = at(2025, 1, 4);
        assert_eq!(any.latest("FAKE").await.unwrap().price, 2.5);
        assert_eq!(any.previous_close("FAKE").await.unwrap(), 2.0);
        assert_eq!(any.close_on("HIST", sat).await.unwrap(), 11.0);
        assert_eq!(any.close_on_or_after("HIST", sat).await.unwrap(), 11.0);
        assert_eq!(any.close_before("HIST", sat).await.unwrap(), 10.0);
        assert_eq!(any.name("FAKE").await.as_deref(), Some("Fake Co"));
        assert!(any.is_fixture());
        // The successful fetch above is now the last known price.
        assert_eq!(any.last_known("FAKE"), Some((2.5, Some("EUR".to_string()))));
        assert_eq!(
            any.last_known_as_of("FAKE").as_deref(),
            Some("2025-01-06T17:00:00Z")
        );
        assert!(!cached(AnyProvider::Offline, None).is_fixture());
    }

    #[test]
    fn test_source_names() {
        assert_eq!(AnyProvider::Yahoo.source_name(), "yahoo");
        assert_eq!(AnyProvider::Offline.source_name(), "offline");
        assert_eq!(fixture().source_name(), "fixture");
        assert_eq!(cached(AnyProvider::Yahoo, None).source_name(), "yahoo");
        assert_eq!(cached(fixture(), None).source_name(), "fixture");
    }

    #[tokio::test]
    async fn test_flush_cache_writes_and_survives_failures() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".p.json.quotes-cache.json");
        let ok = cached(fixture(), Some(path.clone()));
        ok.latest("FAKE").await.unwrap();
        ok.flush_cache();
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(written.contains("\"FAKE\""), "{written}");

        // An unwritable cache only warns.
        let missing = tmp.path().join("missing").join(".p.json.quotes-cache.json");
        let bad = cached(fixture(), Some(missing.clone()));
        bad.latest("FAKE").await.unwrap();
        bad.flush_cache();
        assert!(!missing.exists());

        // Providers without a cache have nothing to write.
        fixture().flush_cache();
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 1);
    }

    /// Bars of an exchange that opens at 23:00 UTC on the day before, like
    /// Sydney in summer. The source only returns bars inside the window.
    struct Sydney;

    impl DailyBarSource for Sydney {
        async fn daily_bars(
            &self,
            _symbol: &str,
            from: DateTime<Utc>,
            to: DateTime<Utc>,
        ) -> Result<Vec<DailyBar>, QuoteError> {
            let days = (6..=10).map(|day| (at(2025, 1, day), f64::from(day)));
            Ok(days
                .filter(|(day, _)| (from..to).contains(&(*day - chrono::Duration::hours(1))))
                .map(|(day, close)| DailyBar {
                    date: day.date_naive(),
                    close,
                })
                .collect())
        }
    }

    /// The close of Tuesday the 7th, not the one of Wednesday the 8th.
    #[tokio::test]
    async fn test_close_on_finds_bars_that_start_on_the_day_before_in_utc() {
        let tuesday = at(2025, 1, 7);
        let close = bars_close_on_or_after(&Sydney, "FAKE.AX", tuesday).await;
        assert_eq!(close.unwrap(), 7.0);
        let before = bars_close_before(&Sydney, "FAKE.AX", tuesday).await;
        assert_eq!(before.unwrap(), 6.0);
    }
}
