//! A cache of last known prices.
//!
//! The cache is a small JSON file next to the portfolio file. It is used when a
//! price cannot be loaded, for example without a network connection. It
//! contains symbols, prices, currencies and times. It never contains names or
//! quantities, but the dates of past prices show when something was bought.
//!
//! ```json
//! {"version": 1,
//!  "quotes": {"SPY": {"price": 500.0, "previousClose": 495.0, "currency": "USD",
//!                     "asOf": "2026-01-02T21:00:00Z", "fetchedAt": "2026-01-02T22:00:00Z"}},
//!  "fx": {"EURUSD=X": {"price": 1.1, "currency": "USD", "fetchedAt": "2026-01-02T22:00:00Z"}},
//!  "closes": {"SPY|on|2025-03-03": 480.0}}
//! ```
//!
//! A price from the cache is only used as the current price if it is not too
//! old. The age is measured from `asOf`, or from `fetchedAt` if there is no
//! `asOf`.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chrono::{DateTime, Duration, Utc};
use eyre::Result;
use serde::{Deserialize, Serialize};

use super::quotes::{AnyProvider, PriceSource, Quote, QuoteError, QuoteProvider};

/// The default number of days for which a cached price can replace a current
/// one.
pub const DEFAULT_MAX_AGE_DAYS: i64 = 7;
const VERSION: u32 = 1;

/// The last known price of one symbol.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CacheEntry {
    /// The price.
    pub price: f64,
    /// The closing price of the previous trading day.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_close: Option<f64>,
    /// The currency of the price.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    /// The time of the price as an RFC 3339 string, if the source reported it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub as_of: Option<String>,
    /// The time of the request as an RFC 3339 string.
    pub fetched_at: String,
}

impl CacheEntry {
    /// Returns the time that decides how old the price is.
    fn timestamp(&self) -> Option<DateTime<Utc>> {
        self.as_of
            .as_deref()
            .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
            .or_else(|| DateTime::parse_from_rfc3339(&self.fetched_at).ok())
            .map(|t| t.with_timezone(&Utc))
    }
}

/// The content of a cache file.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CacheFile {
    /// The version of the file format.
    #[serde(default)]
    pub version: u32,
    /// Prices by ticker.
    #[serde(default)]
    pub quotes: BTreeMap<String, CacheEntry>,
    /// Exchange rates by symbol, such as `EURUSD=X`.
    #[serde(default)]
    pub fx: BTreeMap<String, CacheEntry>,
    /// Past closing prices for purchases without a recorded price.
    ///
    /// The key is `SYMBOL|on|YYYY-MM-DD` for a purchase date and
    /// `SYMBOL|before|YYYY-MM-DD` for the start of a period. These prices never
    /// expire.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub closes: BTreeMap<String, f64>,
}

/// How far in the future the time of a price may be, in case a clock is wrong.
const MAX_FUTURE_SKEW: Duration = Duration::days(1);

/// Returns `true` if an entry can be used, no matter how old it is.
///
/// It needs a positive price, a valid time and, except for exchange rates, a
/// currency.
fn usable(symbol: &str, e: &CacheEntry) -> bool {
    e.price > 0.0
        && e.price.is_finite()
        && e.timestamp()
            .is_some_and(|t| t <= Utc::now() + MAX_FUTURE_SKEW)
        && (is_fx(symbol) || e.currency.as_deref().is_some_and(|c| !c.trim().is_empty()))
}

fn close_key(symbol: &str, kind: &str, date: DateTime<Utc>) -> String {
    format!("{symbol}|{kind}|{}", date.format("%Y-%m-%d"))
}

fn is_fx(symbol: &str) -> bool {
    symbol.ends_with("=X")
}

/// Returns the path of the cache that belongs to a portfolio file.
///
/// Returns `None` if `data_file` has no file name.
///
/// # Examples
///
/// ```
/// use portfolio_rs::services::quote_cache::cache_path_for;
/// use std::path::Path;
///
/// let path = cache_path_for(Path::new("finance/positions.json")).unwrap();
/// assert_eq!(path, Path::new("finance/.positions.json.quotes-cache.json"));
/// ```
pub fn cache_path_for(data_file: &Path) -> Option<PathBuf> {
    let name = data_file.file_name()?.to_string_lossy();
    Some(data_file.with_file_name(format!(".{name}.quotes-cache.json")))
}

#[derive(Default)]
struct Inner {
    file: CacheFile,
    dirty: bool,
    /// Symbols whose latest price was served from the cache this process.
    served: HashSet<String>,
}

/// A quote source that uses the last known price if a request fails.
///
/// Changes are kept in memory until [`CachedProvider::flush`] is called.
pub struct CachedProvider {
    /// The source behind the cache.
    inner: AnyProvider,
    /// The path of the cache file. `None` keeps the cache in memory only.
    path: Option<PathBuf>,
    max_age: Duration,
    /// Whether the file may be changed.
    write: bool,
    state: Mutex<Inner>,
}

impl std::fmt::Debug for CachedProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CachedProvider")
            .field("inner", &self.inner)
            .field("path", &self.path)
            .field("max_age", &self.max_age)
            .field("write", &self.write)
            .finish()
    }
}

impl CachedProvider {
    /// Adds a cache to the source `inner`.
    ///
    /// `path` is the cache file. Without one, the cache is only kept in memory.
    /// Prices older than `max_age_days` do not count as current. If `write` is
    /// `false`, the file is never changed.
    ///
    /// A file that cannot be read is ignored. If it exists but does not parse,
    /// a warning is printed.
    pub fn new(inner: AnyProvider, path: Option<PathBuf>, max_age_days: i64, write: bool) -> Self {
        let file = path
            .as_deref()
            .and_then(|p| match std::fs::read_to_string(p) {
                Ok(json) => match serde_json::from_str::<CacheFile>(&json) {
                    Ok(f) if f.version == VERSION => Some(f),
                    Ok(f) => {
                        eprintln!(
                            "Warning: ignoring quote cache {} with unknown version {}",
                            p.display(),
                            f.version
                        );
                        None
                    }
                    Err(e) => {
                        eprintln!("Warning: ignoring invalid quote cache {}: {e}", p.display());
                        None
                    }
                },
                Err(_) => None,
            })
            .unwrap_or_default();
        Self {
            inner,
            path,
            max_age: Duration::days(max_age_days.max(0)),
            write,
            state: Mutex::new(Inner {
                file,
                ..Default::default()
            }),
        }
    }

    /// Returns the source behind the cache.
    pub fn inner(&self) -> &AnyProvider {
        &self.inner
    }

    /// Returns the path of the cache file, if there is one.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Returns the last known price of `symbol` and its currency, no matter how
    /// old it is.
    pub fn last_known_entry(&self, symbol: &str) -> Option<(f64, Option<String>)> {
        let st = self.lock();
        let map = if is_fx(symbol) {
            &st.file.fx
        } else {
            &st.file.quotes
        };
        map.get(symbol)
            .filter(|e| usable(symbol, e))
            .map(|e| (e.price, e.currency.clone()))
    }

    /// Returns the time of the price from [`CachedProvider::last_known_entry`].
    pub fn last_known_as_of(&self, symbol: &str) -> Option<String> {
        let st = self.lock();
        let map = if is_fx(symbol) {
            &st.file.fx
        } else {
            &st.file.quotes
        };
        map.get(symbol)
            .filter(|e| usable(symbol, e))
            .map(|e| e.as_of.clone().unwrap_or_else(|| e.fetched_at.clone()))
    }

    fn cached_close(
        &self,
        symbol: &str,
        kind: &str,
        date: DateTime<Utc>,
        fetched: Result<f64, QuoteError>,
    ) -> Result<f64, QuoteError> {
        let key = close_key(symbol, kind, date);
        match fetched {
            Ok(v) if v > 0.0 && v.is_finite() => {
                let mut st = self.lock();
                if st.file.closes.get(&key) != Some(&v) {
                    st.file.closes.insert(key, v);
                    st.dirty = true;
                }
                Ok(v)
            }
            other => self
                .lock()
                .file
                .closes
                .get(&key)
                .copied()
                .filter(|v| *v > 0.0 && v.is_finite())
                .map_or(other, Ok),
        }
    }

    fn fresh(&self, entry: &CacheEntry) -> bool {
        entry
            .timestamp()
            .is_some_and(|t| Utc::now() - t <= self.max_age)
    }

    fn store(&self, symbol: &str, quote: &Quote) {
        let mut st = self.lock();
        st.served.remove(symbol);
        let map = if is_fx(symbol) {
            &mut st.file.fx
        } else {
            &mut st.file.quotes
        };
        map.insert(
            symbol.to_string(),
            CacheEntry {
                price: quote.price,
                // Set by the matching previous_close fetch.
                previous_close: None,
                currency: quote.currency.clone(),
                as_of: quote.as_of.clone(),
                fetched_at: Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            },
        );
        st.dirty = true;
    }

    /// Saves the cache file if anything changed.
    ///
    /// This does nothing if there is no path or the cache may not be written.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be written.
    pub fn flush(&self) -> Result<()> {
        let (Some(path), true) = (&self.path, self.write) else {
            return Ok(());
        };
        let json = {
            let mut st = self.lock();
            if !st.dirty {
                return Ok(());
            }
            st.dirty = false;
            st.file.version = VERSION;
            serde_json::to_vec_pretty(&st.file)?
        };
        super::atomic_write::write_atomic_private(path, &json)
    }

    /// Returns a copy of the current content.
    pub fn snapshot(&self) -> CacheFile {
        self.lock().file.clone()
    }
}

impl QuoteProvider for CachedProvider {
    async fn latest(&self, symbol: &str) -> Result<Quote, QuoteError> {
        match self.inner.base_latest(symbol).await {
            Ok(quote) => {
                self.store(symbol, &quote);
                Ok(quote)
            }
            Err(err) => {
                let mut st = self.lock();
                let map = if is_fx(symbol) {
                    &st.file.fx
                } else {
                    &st.file.quotes
                };
                match map
                    .get(symbol)
                    .filter(|e| usable(symbol, e) && self.fresh(e))
                    .cloned()
                {
                    Some(e) => {
                        st.served.insert(symbol.to_string());
                        Ok(Quote {
                            price: e.price,
                            currency: e.currency,
                            as_of: e.as_of.or(Some(e.fetched_at)),
                            source: PriceSource::Cache,
                        })
                    }
                    _ => Err(err),
                }
            }
        }
    }

    async fn previous_close(&self, symbol: &str) -> Result<f64, QuoteError> {
        // A cached previous close only pairs with a cached price.
        let served = self.lock().served.contains(symbol);
        if served {
            return self
                .lock()
                .file
                .quotes
                .get(symbol)
                .and_then(|e| e.previous_close)
                .filter(|v| *v > 0.0 && v.is_finite())
                .ok_or_else(|| QuoteError::Unavailable(symbol.to_string()));
        }
        let close = self.inner.base_previous_close(symbol).await?;
        let mut st = self.lock();
        if let Some(e) = st.file.quotes.get_mut(symbol) {
            e.previous_close = Some(close);
            st.dirty = true;
        }
        Ok(close)
    }

    async fn close_on(&self, symbol: &str, date: DateTime<Utc>) -> Result<f64, QuoteError> {
        let fetched = self.inner.base_close_on(symbol, date).await;
        self.cached_close(symbol, "on", date, fetched)
    }

    async fn close_on_or_after(
        &self,
        symbol: &str,
        date: DateTime<Utc>,
    ) -> Result<f64, QuoteError> {
        let fetched = self.inner.base_close_on(symbol, date).await;
        self.cached_close(symbol, "on", date, fetched)
    }

    async fn close_before(&self, symbol: &str, date: DateTime<Utc>) -> Result<f64, QuoteError> {
        let fetched = self.inner.base_close_before(symbol, date).await;
        self.cached_close(symbol, "before", date, fetched)
    }

    fn last_known(&self, symbol: &str) -> Option<(f64, Option<String>)> {
        self.last_known_entry(symbol)
    }
    fn last_known_as_of(&self, symbol: &str) -> Option<String> {
        CachedProvider::last_known_as_of(self, symbol)
    }
    fn is_fixture(&self) -> bool {
        self.inner.is_fixture()
    }

    async fn name(&self, symbol: &str) -> Option<String> {
        self.inner.base_name(symbol).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::quotes::FixtureProvider;

    fn fixture(json: &str) -> AnyProvider {
        AnyProvider::Fixture(Box::new(FixtureProvider::from_json(json).unwrap()))
    }

    #[tokio::test]
    async fn test_fetch_updates_cache_and_failure_falls_back() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("positions.json");
        let path = cache_path_for(&data).unwrap();
        assert!(path.ends_with(".positions.json.quotes-cache.json"));

        let live = CachedProvider::new(
            fixture(
                r#"{"latest": {"FAKE": {"price": 2.5, "currency": "EUR"}, "EURUSD=X": {"price": 1.1}},
                    "previous_close": {"FAKE": 2.0}}"#,
            ),
            Some(path.clone()),
            7,
            true,
        );
        assert_eq!(live.latest("FAKE").await.unwrap().price, 2.5);
        assert_eq!(live.previous_close("FAKE").await.unwrap(), 2.0);
        live.latest("EURUSD=X").await.unwrap();
        live.flush().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let snap: CacheFile =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(snap.quotes["FAKE"].previous_close, Some(2.0));
        assert!(snap.fx.contains_key("EURUSD=X"));
        assert!(!data.exists(), "only the cache file is written");

        let offline = CachedProvider::new(AnyProvider::Offline, Some(path.clone()), 7, false);
        let q = offline.latest("FAKE").await.unwrap();
        assert_eq!((q.price, q.source), (2.5, PriceSource::Cache));
        assert!(q.as_of.is_some());
        assert_eq!(offline.previous_close("FAKE").await.unwrap(), 2.0);
        assert!(offline.latest("OTHER").await.is_err());

        // Too old: does not count.
        let expired = CachedProvider::new(AnyProvider::Offline, Some(path.clone()), 0, false);
        std::thread::sleep(std::time::Duration::from_millis(1100));
        assert!(expired.latest("FAKE").await.is_err());
    }

    /// A previous close fetched before any price for the symbol is returned
    /// but not cached: a cached previous close only pairs with a cached price.
    #[tokio::test]
    async fn previous_close_without_a_cached_price_is_not_cached() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".p.json.quotes-cache.json");
        let live = CachedProvider::new(
            fixture(
                r#"{"latest": {"FAKE": {"price": 2.5, "currency": "EUR"}},
                    "previous_close": {"FAKE": 2.0}}"#,
            ),
            Some(path.clone()),
            7,
            true,
        );
        assert_eq!(live.previous_close("FAKE").await.unwrap(), 2.0);
        live.flush().unwrap();
        assert!(!path.exists(), "nothing to write");
    }

    fn write(path: &Path, json: &str) {
        std::fs::write(path, json).unwrap();
    }

    /// Future timestamps beyond a day, entries
    /// without a currency and unknown versions are not served.
    #[tokio::test]
    async fn test_invalid_entries_and_versions_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".p.json.quotes-cache.json");
        let now = Utc::now();
        let ts = |d: Duration| (now + d).to_rfc3339();
        let file = serde_json::json!({
            "version": 1,
            "quotes": {
                "OK": {"price": 1.0, "currency": "EUR", "asOf": ts(Duration::hours(-1)), "fetchedAt": ts(Duration::zero())},
                "SKEW": {"price": 1.0, "currency": "EUR", "asOf": ts(Duration::hours(12)), "fetchedAt": ts(Duration::zero())},
                "FUTURE": {"price": 1.0, "currency": "EUR", "asOf": "2030-01-01T00:00:00Z", "fetchedAt": "2030-01-01T00:00:00Z"},
                "NOCCY": {"price": 1.0, "asOf": ts(Duration::hours(-1)), "fetchedAt": ts(Duration::zero())},
                "BLANKCCY": {"price": 1.0, "currency": " ", "asOf": ts(Duration::hours(-1)), "fetchedAt": ts(Duration::zero())}
            },
            "fx": {"EURUSD=X": {"price": 1.1, "asOf": ts(Duration::hours(-1)), "fetchedAt": ts(Duration::zero())}}
        });
        write(&path, &file.to_string());
        let c = CachedProvider::new(AnyProvider::Offline, Some(path.clone()), 7, false);
        assert!(c.latest("OK").await.is_ok());
        assert!(c.latest("SKEW").await.is_ok(), "small skew is tolerated");
        assert!(c.latest("FUTURE").await.is_err());
        assert!(c.latest("NOCCY").await.is_err());
        assert!(c.latest("BLANKCCY").await.is_err());
        assert!(
            c.latest("EURUSD=X").await.is_ok(),
            "FX pairs need no currency"
        );
        assert!(c.last_known_entry("FUTURE").is_none());

        let mut v99 = file.clone();
        v99["version"] = 99.into();
        write(&path, &v99.to_string());
        let c = CachedProvider::new(AnyProvider::Offline, Some(path.clone()), 7, false);
        assert!(c.latest("OK").await.is_err(), "unknown version is ignored");
        assert!(c.last_known_entry("OK").is_none());
    }

    /// Historic closes are cached for offline cost basis. The last
    /// known price is available beyond the max age.
    #[tokio::test]
    async fn test_closes_cached_and_last_known_ignores_age() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".p.json.quotes-cache.json");
        let date = DateTime::parse_from_rfc3339("2025-01-02T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let live = CachedProvider::new(
            fixture(
                r#"{"latest": {"FAKE": {"price": 2.5, "currency": "EUR"}}, "close_on": {"FAKE": 2.0}}"#,
            ),
            Some(path.clone()),
            7,
            true,
        );
        live.latest("FAKE").await.unwrap();
        assert_eq!(live.close_on_or_after("FAKE", date).await.unwrap(), 2.0);
        live.flush().unwrap();
        let offline = CachedProvider::new(AnyProvider::Offline, Some(path.clone()), 0, false);
        assert_eq!(offline.close_on_or_after("FAKE", date).await.unwrap(), 2.0);
        assert!(offline
            .close_on_or_after("FAKE", date + Duration::days(1))
            .await
            .is_err());
        std::thread::sleep(std::time::Duration::from_millis(1100));
        assert!(
            offline.latest("FAKE").await.is_err(),
            "expired for current values"
        );
        assert_eq!(offline.last_known_entry("FAKE").map(|e| e.0), Some(2.5));
    }

    #[test]
    fn test_debug_accessors_and_invalid_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".p.json.quotes-cache.json");
        write(&path, "{not json");
        let c = CachedProvider::new(AnyProvider::Offline, Some(path.clone()), -3, false);
        // An invalid cache is ignored and starts empty.
        let snap = c.snapshot();
        assert!(snap.quotes.is_empty() && snap.fx.is_empty() && snap.closes.is_empty());
        assert!(matches!(c.inner(), AnyProvider::Offline));
        assert_eq!(c.path(), Some(path.as_path()));
        let debug = format!("{c:?}");
        assert!(debug.starts_with("CachedProvider"), "{debug}");
        assert!(debug.contains("inner: Offline"), "{debug}");
        assert!(debug.contains("write: false"), "{debug}");
        // A negative max age is clamped to zero.
        assert!(debug.contains("max_age: TimeDelta { secs: 0"), "{debug}");

        let no_path = CachedProvider::new(AnyProvider::Offline, None, 7, true);
        assert_eq!(no_path.path(), None);
        assert!(no_path.flush().is_ok(), "no path: nothing to write");
    }

    #[tokio::test]
    async fn test_flush_only_writes_when_dirty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".p.json.quotes-cache.json");
        let c = CachedProvider::new(
            fixture(r#"{"latest": {"FAKE": {"price": 2.5, "currency": "EUR"}}}"#),
            Some(path.clone()),
            7,
            true,
        );
        c.flush().unwrap();
        assert!(!path.exists(), "nothing changed yet");
        c.latest("FAKE").await.unwrap();
        c.flush().unwrap();
        assert!(path.exists());
        std::fs::remove_file(&path).unwrap();
        c.flush().unwrap();
        assert!(!path.exists(), "already flushed");
    }

    #[tokio::test]
    async fn test_trait_lookups_close_before_name_and_last_known() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".p.json.quotes-cache.json");
        let date = DateTime::parse_from_rfc3339("2025-01-06T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let live = CachedProvider::new(
            fixture(
                r#"{"latest": {"EURUSD=X": {"price": 1.1, "asOf": "2025-01-06T17:00:00Z"}},
                    "names": {"FAKE": "Fake Co"},
                    "history": {"FAKE": [{"date": "2025-01-03", "close": 10.0}]}}"#,
            ),
            Some(path.clone()),
            7,
            true,
        );
        assert!(live.is_fixture());
        assert_eq!(live.name("FAKE").await.as_deref(), Some("Fake Co"));
        assert_eq!(live.close_before("FAKE", date).await.unwrap(), 10.0);
        live.latest("EURUSD=X").await.unwrap();
        // FX entries are looked up in the fx map.
        assert_eq!(
            QuoteProvider::last_known_as_of(&live, "EURUSD=X").as_deref(),
            Some("2025-01-06T17:00:00Z")
        );
        assert_eq!(
            QuoteProvider::last_known(&live, "EURUSD=X"),
            Some((1.1, None))
        );
        assert_eq!(QuoteProvider::last_known_as_of(&live, "OTHER=X"), None);
        live.flush().unwrap();
        assert_eq!(live.snapshot().closes["FAKE|before|2025-01-06"], 10.0);

        // Offline, the cached close is served. Other dates are unavailable.
        let offline = CachedProvider::new(AnyProvider::Offline, Some(path), 7, false);
        assert!(!offline.is_fixture());
        assert_eq!(offline.name("FAKE").await, None);
        assert_eq!(offline.close_before("FAKE", date).await.unwrap(), 10.0);
        assert!(offline
            .close_before("FAKE", date + Duration::days(1))
            .await
            .is_err());
        // close_on shares the purchase-price key with close_on_or_after.
        assert!(offline.close_on("FAKE", date).await.is_err());
    }

    #[tokio::test]
    async fn test_last_known_as_of_falls_back_to_fetched_at() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".p.json.quotes-cache.json");
        write(
            &path,
            r#"{"version": 1, "quotes": {"FAKE": {"price": 3.0, "currency": "EUR",
                "fetchedAt": "2025-01-02T22:00:00Z"}}}"#,
        );
        let c = CachedProvider::new(AnyProvider::Offline, Some(path), 7, false);
        assert_eq!(
            c.last_known_as_of("FAKE").as_deref(),
            Some("2025-01-02T22:00:00Z")
        );
        assert_eq!(
            c.last_known_entry("FAKE"),
            Some((3.0, Some("EUR".to_string())))
        );
    }

    #[tokio::test]
    async fn test_cache_stays_usable_after_a_panic_while_locked() {
        let c = CachedProvider::new(
            fixture(r#"{"latest": {"FAKE": {"price": 2.5, "currency": "EUR"}}}"#),
            None,
            7,
            false,
        );
        c.latest("FAKE").await.unwrap();
        let poisoned = std::thread::scope(|s| {
            s.spawn(|| {
                let _guard = c.lock();
                panic!("poison the cache lock");
            })
            .join()
        });
        assert!(poisoned.is_err());
        assert!(c.state.is_poisoned());
        assert_eq!(c.last_known_entry("FAKE").map(|e| e.0), Some(2.5));
    }
}
