//! Positions, purchases and their values.
//!
//! A [`PortfolioPosition`] is one holding in a portfolio file. There are three
//! kinds:
//!
//! - A market position has a ticker. Its value is the quantity times the latest
//!   price.
//! - A cash position has no ticker and the asset class `Cash`. Its value is the
//!   balance.
//! - A manual position has no ticker and any other asset class, for example a
//!   house. Its value is the amount in the file.
//!
//! # Currencies
//!
//! Prices are in the currency of the quote. Values and invested amounts are in
//! the base currency of the user. Purchase prices are converted with the
//! current exchange rate, because past rates are not known.
//!
//! Functions return `None` for a profit or cost that is not known.

use std::borrow::Borrow;
use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{Arc, LazyLock, Mutex};

use chrono::prelude::*;
use eyre::{Result, WrapErr};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use yahoo_finance_api as yahoo;

use crate::money::{dec, div, percent_change, saturating_sum, to_f64, Decimal};
use crate::services::quotes::{DailyBar, Quote, QuoteError, QuoteProvider};

#[path = "position_io.rs"]
mod io;
#[allow(deprecated)]
pub use crate::deprecated::from_string;
pub use io::fetch_price_history;
pub(crate) use io::{
    yahoo_connector, yahoo_daily_bars, yahoo_latest, yahoo_name, yahoo_previous_close,
};

// Caches for Yahoo API requests: the last successful response, used when a fetch fails.
type Cache<K, V> = LazyLock<Mutex<HashMap<K, V>>>;
static QUOTE_CACHE: Cache<String, Arc<yahoo::YResponse>> = LazyLock::new(Default::default);
static PREV_CLOSE_CACHE: Cache<String, f64> = LazyLock::new(Default::default);
/// Ticker, start and end of a price history.
type HistoryKey = (String, i64, i64);
/// A price history and the time it was fetched.
type FetchedHistory = (DateTime<Utc>, Arc<yahoo::YResponse>);
static HISTORIC_CACHE: Cache<HistoryKey, FetchedHistory> = LazyLock::new(Default::default);
static NAME_CACHE: Cache<String, String> = LazyLock::new(Default::default);

/// Stores a fetched value, so that a later failed request can use it.
fn remember<K: Eq + Hash, V>(cache: &Mutex<HashMap<K, V>>, key: K, value: V) {
    if let Ok(mut cache) = cache.lock() {
        cache.insert(key, value);
    }
}

/// Returns the stored value for `key`, or `err` if there is none.
fn recall<K, Q, V, E>(cache: &Mutex<HashMap<K, V>>, key: &Q, err: E) -> Result<V, E>
where
    K: Eq + Hash + Borrow<Q>,
    Q: Eq + Hash + ?Sized,
    V: Clone,
{
    cache
        .lock()
        .ok()
        .and_then(|cache| cache.get(key).cloned())
        .ok_or(err)
}

/// How the value of a position without a price was estimated.
///
/// The estimate only shows how much is missing from a total. It is never part
/// of the total.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExcludedBasis {
    /// The last known price, which may be old.
    LastPrice,
    /// The purchase cost of the position.
    CostBasis,
    /// The purchase cost of a position whose currency is not known. It is
    /// assumed to be in the base currency.
    CostBasisAssumedBase,
}

impl ExcludedBasis {
    /// Returns the name that the MCP server uses, such as `last_price`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LastPrice => "last_price",
            Self::CostBasis => "cost_basis",
            Self::CostBasisAssumedBase => "cost_basis_assumed_base",
        }
    }
}

/// A purchase or sale of a position.
///
/// A sale has a negative quantity.
#[derive(Debug, Serialize, Deserialize, Clone, Default, PartialEq)]
#[serde(rename_all = "PascalCase")]
pub struct Purchase {
    /// The date as written in the file, normally `YYYY-MM-DD`.
    ///
    /// Use [`parse_purchase_date`] to read it.
    pub date: Option<String>,
    /// The number of units. Negative for a sale.
    #[serde(with = "rust_decimal::serde::float")]
    pub quantity: Decimal,
    /// The price per unit in the currency of the quote.
    #[serde(default, with = "rust_decimal::serde::float_option")]
    pub price: Option<Decimal>,
    /// The fees for the whole purchase.
    #[serde(default, with = "rust_decimal::serde::float_option")]
    pub fees: Option<Decimal>,
    /// The closing price on the date of the purchase, if no price was recorded.
    ///
    /// It is used for calculations and never saved to the file.
    #[serde(skip)]
    pub estimated_price: Option<Decimal>,
}

impl Purchase {
    /// Returns the price to calculate with.
    ///
    /// This is the recorded price if it is positive. Otherwise it is the
    /// estimated price, if there is one.
    pub fn effective_price(&self) -> Option<Decimal> {
        match self.price {
            Some(p) if p > Decimal::ZERO => Some(p),
            _ => self.estimated_price.or(self.price),
        }
    }

    /// Returns the price to show to the user.
    ///
    /// This is only the recorded price. Returns `None` if
    /// [`Purchase::effective_price`] would return an estimate.
    pub fn recorded_price(&self) -> Option<Decimal> {
        match self.price {
            Some(p) if p > Decimal::ZERO => Some(p),
            _ if self.estimated_price.is_some() => None,
            other => other,
        }
    }
}

/// Whether a market position has a usable price.
///
/// A new position is [`PriceStatus::Live`], even before a quote was loaded. Use
/// [`PortfolioPosition::has_market_price`] to check whether it really has a
/// price.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PriceStatus {
    /// The price is usable, or no quote was requested yet.
    #[default]
    Live,
    /// No quote could be loaded.
    Unavailable,
    /// There is a quote in a foreign currency, but no exchange rate for it. The
    /// position is not part of any total.
    FxUnavailable,
}

/// Returns the Yahoo symbol and the factor to convert `quote_ccy` into `base`.
///
/// The price of the symbol is the amount of quote currency for one unit of
/// `base`. The exchange rate is the factor divided by that price.
///
/// The factor is 0.01 for prices in a smaller unit, such as British pence
/// (`GBp`), and 1 for everything else. The symbol is empty if both are the same
/// currency and only the unit differs. The factor alone is the exchange rate
/// then.
///
/// Returns `None` if no conversion is needed or one of the currencies is empty.
///
/// # Examples
///
/// ```
/// use portfolio_rs::position::fx_symbol;
///
/// assert_eq!(fx_symbol("EUR", "USD"), Some(("EURUSD=X".to_string(), 1.0)));
/// assert_eq!(fx_symbol("GBP", "GBp"), Some((String::new(), 0.01)));
/// assert_eq!(fx_symbol("EUR", "eur"), None);
/// ```
pub fn fx_symbol(base: &str, quote_ccy: &str) -> Option<(String, f64)> {
    let base = base.trim().to_uppercase();
    let quote_ccy = quote_ccy.trim();
    if base.is_empty() || quote_ccy.is_empty() {
        return None;
    }
    let (major, scale) = match quote_ccy {
        "GBp" | "GBX" | "GBx" => ("GBP".to_string(), 0.01),
        "ZAc" | "ZAC" => ("ZAR".to_string(), 0.01),
        "ILA" => ("ILS".to_string(), 0.01),
        other => (other.to_uppercase(), 1.0),
    };
    if major == base {
        if scale == 1.0 {
            return None;
        }
        // Same currency in minor units: empty symbol means no FX request,
        // the rate is just the scale.
        return Some((String::new(), scale));
    }
    Some((format!("{base}{major}=X"), scale))
}

/// Facts about the current quote of a position. They are never saved.
#[derive(Debug, Clone, Default)]
pub struct PositionRuntime {
    /// The price or the exchange rate is older than the user allows.
    pub stale: bool,
    /// The date of the exchange rate, if it came from the cache.
    pub fx_as_of: Option<String>,
    /// The date of the old price that an estimate is based on, or `unknown`.
    ///
    /// Only set if [`PortfolioPosition::excluded_estimate`] uses a price that
    /// is too old to count as current.
    pub estimate_assumed_as_of: Option<String>,
    /// The estimate converts a foreign purchase cost with the current exchange
    /// rate.
    pub estimate_current_fx: bool,
}

/// One holding in a portfolio.
///
/// Create positions with [`positions_from_str`], and load their prices with
/// [`handle_position_with`] or
/// [`create_live_portfolio`](crate::create_live_portfolio).
///
/// # Examples
///
/// ```
/// use portfolio_rs::position::positions_from_str;
///
/// let json = r#"[{"Name": "Savings", "AssetClass": "Cash", "Amount": 250.0}]"#;
/// let positions = positions_from_str(json)?;
/// assert_eq!(positions[0].display_name(), "Savings");
/// assert_eq!(positions[0].balance(), 250.0);
/// # Ok::<(), eyre::Report>(())
/// ```
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct PortfolioPosition {
    /// The stable id (`pos_<uuid>`), if the file contains one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) id: Option<String>,
    /// The name, if the file contains one or a quote provided it.
    pub(crate) name: Option<String>,
    /// The ticker symbol. Cash and manual positions have none.
    pub(crate) ticker: Option<String>,
    /// The asset class, such as `Stocks` or `Cash`.
    pub(crate) asset_class: String,
    /// The `Amount` field of the file.
    #[serde(with = "rust_decimal::serde::float")]
    pub(crate) amount: Decimal,

    /// The currency of the purchase prices, if the file contains one.
    ///
    /// It is only used to estimate a position that has no quote at all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) currency: Option<String>,

    /// Not saved. See [`PositionRuntime`].
    #[serde(skip_serializing, skip_deserializing)]
    pub(crate) runtime: PositionRuntime,

    /// Not saved. The latest price in the currency of the quote.
    #[serde(skip_serializing, skip_deserializing)]
    pub(crate) last_spot: Decimal,

    /// Not saved. Whether the price is usable.
    #[serde(skip_serializing, skip_deserializing)]
    pub(crate) price_status: PriceStatus,

    /// Not saved. The currency of the quote. `None` counts as the base
    /// currency.
    #[serde(skip_serializing, skip_deserializing)]
    pub(crate) price_currency: Option<String>,

    /// Not saved. The time of the quote as an RFC 3339 string.
    #[serde(skip_serializing, skip_deserializing)]
    pub(crate) price_as_of: Option<String>,

    /// Not saved. Where the price came from.
    #[serde(skip_serializing, skip_deserializing)]
    pub(crate) price_source: Option<crate::services::quotes::PriceSource>,

    /// Not saved. Whether the exchange rate came from the cache.
    #[serde(skip_serializing, skip_deserializing)]
    pub(crate) fx_from_cache: bool,

    /// Not saved. The estimated value of a position without a price, in the
    /// base currency.
    #[serde(skip_serializing, skip_deserializing)]
    pub(crate) excluded_estimate: Option<(Decimal, ExcludedBasis)>,

    /// Not saved. The value of one unit of the quote currency in the base
    /// currency. `None` if no conversion is needed or the rate is not known.
    #[serde(skip_serializing, skip_deserializing)]
    pub(crate) fx_rate: Option<Decimal>,

    /// The purchases and sales, in the order of the file.
    #[serde(default)]
    pub(crate) purchases: Vec<Purchase>,

    /// Not saved. The closing price of the previous trading day.
    #[serde(skip_serializing, skip_deserializing)]
    pub(crate) previous_close: Option<Decimal>,
}

/// Creates a new unique position id.
///
/// It starts with `pos_`. The rest contains only the creation time and random
/// data.
pub fn new_position_id() -> String {
    format!("pos_{}", uuid::Uuid::now_v7().simple())
}

/// The namespace for ids that are derived from a position. Never change it, or
/// all derived ids change.
const POSITION_ID_NAMESPACE: uuid::Uuid =
    uuid::Uuid::from_u128(0x7c1e_4a5b_9d2f_4e60_8b3a_1f0c_d5e2_9a47);

/// Calculates the id of a position that has none in the file.
///
/// The same input always gives the same id. This way, a program that only reads
/// the file sees the same ids each time.
///
/// - With a ticker, the id depends on the ticker and the asset class. The user
///   can rename the position or add purchases without changing it.
/// - Without a ticker, it depends on the name, the asset class and the date and
///   quantity of `first_purchase`.
///
/// `occurrence` tells apart positions that are otherwise the same. The first
/// one is 0.
pub fn derived_position_id(
    name: Option<&str>,
    ticker: Option<&str>,
    asset_class: &str,
    first_purchase: Option<(Option<&str>, Decimal)>,
    occurrence: usize,
) -> String {
    let ticker = ticker.map(str::trim).filter(|t| !t.is_empty());
    if let Some(ticker) = ticker {
        let key = format!(
            "v2\u{1f}{}\u{1f}{}\u{1f}{occurrence}",
            ticker.to_uppercase(),
            asset_class.trim().to_lowercase(),
        );
        return format!(
            "pos_{}",
            uuid::Uuid::new_v5(&POSITION_ID_NAMESPACE, key.as_bytes()).simple()
        );
    }
    let (date, quantity) = match first_purchase {
        Some((d, q)) => (d.unwrap_or(""), q.normalize().to_string()),
        None => ("", String::new()),
    };
    let key = format!(
        "v1\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{date}\u{1f}{quantity}\u{1f}{occurrence}",
        name.unwrap_or("").trim(),
        "",
        asset_class.trim().to_lowercase(),
    );
    format!(
        "pos_{}",
        uuid::Uuid::new_v5(&POSITION_ID_NAMESPACE, key.as_bytes()).simple()
    )
}

/// Gives an id to every position that has none.
///
/// Existing ids are never changed. Returns `true` if any position was changed.
/// See [`derived_position_id`] for how the ids are made.
pub fn ensure_position_ids(positions: &mut [PortfolioPosition]) -> bool {
    let keyed: Vec<(String, usize)> = {
        let mut seen: std::collections::HashMap<String, usize> = Default::default();
        positions
            .iter()
            .map(|p| {
                let first = p
                    .purchases
                    .first()
                    .map(|pu| (pu.date.as_deref(), pu.quantity));
                let base = derived_position_id(
                    p.name.as_deref(),
                    p.ticker.as_deref(),
                    &p.asset_class,
                    first,
                    0,
                );
                let n = if p.id.is_none() {
                    let e = seen.entry(base.clone()).or_default();
                    *e += 1;
                    *e - 1
                } else {
                    0
                };
                (base, n)
            })
            .collect()
    };
    let mut changed = false;
    for (p, (_, n)) in positions.iter_mut().zip(keyed) {
        if p.id.is_none() {
            let first = p
                .purchases
                .first()
                .map(|pu| (pu.date.as_deref(), pu.quantity));
            p.id = Some(derived_position_id(
                p.name.as_deref(),
                p.ticker.as_deref(),
                &p.asset_class,
                first,
                n,
            ));
            changed = true;
        }
    }
    changed
}

/// Gives an id to every position in raw JSON that has none.
///
/// This works like [`ensure_position_ids`] and keeps all other fields,
/// including unknown ones.
pub fn ensure_json_position_ids(positions: &mut [serde_json::Value]) -> bool {
    let mut seen: std::collections::HashMap<String, usize> = Default::default();
    let mut changed = false;
    for obj in positions.iter_mut().filter_map(|v| v.as_object_mut()) {
        if obj.get("Id").is_some_and(|id| id.is_string()) {
            continue;
        }
        let s = |k: &str| obj.get(k).and_then(|v| v.as_str()).map(String::from);
        let first = obj
            .get("Purchases")
            .and_then(|p| p.as_array())
            .and_then(|a| a.first())
            .map(|pu| {
                let q = pu
                    .get("Quantity")
                    .and_then(|q| q.as_f64())
                    .and_then(|q| Decimal::try_from(q).ok())
                    .unwrap_or_default();
                (pu.get("Date").and_then(|d| d.as_str()).map(String::from), q)
            });
        let (name, ticker, class) = (s("Name"), s("Ticker"), s("AssetClass").unwrap_or_default());
        let fp = first.as_ref().map(|(d, q)| (d.as_deref(), *q));
        let base = derived_position_id(name.as_deref(), ticker.as_deref(), &class, fp, 0);
        let n = seen.entry(base).or_default();
        let id = derived_position_id(name.as_deref(), ticker.as_deref(), &class, fp, *n);
        *n += 1;
        obj.insert("Id".to_string(), serde_json::Value::String(id));
        changed = true;
    }
    changed
}

impl PortfolioPosition {
    /// Returns the stable id, which starts with `pos_`.
    ///
    /// Returns `None` if the position was read from a file without ids. See
    /// [`ensure_position_ids`].
    pub fn id(&self) -> Option<&str> {
        self.id.as_deref()
    }

    fn update_price(&mut self, last_spot: f64) {
        self.last_spot = dec(last_spot);
    }

    /// Returns a name to show to the user.
    ///
    /// This is the name, or the ticker if there is no name, or `Unknown` if
    /// there is neither.
    pub fn display_name(&self) -> &str {
        if let Some(name) = &self.name {
            name
        } else if let Some(ticker) = &self.ticker {
            ticker
        } else {
            "Unknown"
        }
    }

    /// Returns the asset class, such as `Stocks` or `Cash`.
    pub fn asset_class(&self) -> &str {
        &self.asset_class
    }

    /// Returns the current value in the base currency.
    ///
    /// Returns 0 if a market position has no usable price. Use
    /// [`PortfolioPosition::has_market_price`] to tell this apart from a
    /// position that is worth nothing.
    pub fn balance(&self) -> f64 {
        to_f64(self.balance_dec())
    }

    /// Returns [`PortfolioPosition::balance`] as a [`Decimal`].
    pub fn balance_dec(&self) -> Decimal {
        if let Some(_ticker) = &self.ticker {
            // An unavailable quote or FX rate is not a real zero-value holding. Never guess.
            if self.price_status != PriceStatus::Live {
                return Decimal::ZERO;
            }
            // Use purchased quantity if available, otherwise fall back to amount
            self.value_at(self.last_spot)
        } else {
            self.amount
        }
    }

    /// Returns the value of the position in the base currency if one unit cost
    /// `price`.
    ///
    /// `price` is in the currency of the quote.
    pub(crate) fn value_at(&self, price: Decimal) -> Decimal {
        price
            .saturating_mul(self.quantity_dec())
            .saturating_mul(self.fx_factor_dec())
    }

    /// Returns the amount as defined by the file format.
    ///
    /// This is the sum of the purchase quantities, or the `Amount` field if
    /// there are no purchases. For cash it is the balance, and for a manual
    /// position it is the value. Use [`PortfolioPosition::quantity_dec`] for
    /// the number of units.
    ///
    /// # Examples
    ///
    /// ```
    /// use portfolio_rs::position::positions_from_str;
    ///
    /// let json = r#"[{"Name": "Fund", "Ticker": "FAKE", "AssetClass": "Stocks", "Amount": 1,
    ///                 "Purchases": [{"Quantity": 5}, {"Quantity": -2}]}]"#;
    /// let positions = positions_from_str(json)?;
    /// // Five units were bought and two were sold.
    /// assert_eq!(positions[0].amount(), 3.0);
    /// # Ok::<(), eyre::Report>(())
    /// ```
    pub fn amount(&self) -> f64 {
        to_f64(self.amount_dec())
    }

    fn amount_dec(&self) -> Decimal {
        if self.purchases.is_empty() {
            self.amount
        } else {
            saturating_sum(self.purchases.iter().map(|p| p.quantity))
        }
    }

    /// Returns the number of units.
    ///
    /// This is the sum of the purchase quantities, or the `Amount` field if
    /// there are no purchases. A manual position without purchases counts as
    /// one unit.
    pub fn quantity_dec(&self) -> Decimal {
        if self.purchases.is_empty() && self.ticker.is_none() && !self.is_cash() {
            Decimal::ONE
        } else {
            self.amount_dec()
        }
    }

    /// Returns the ticker symbol, if the position has one.
    pub fn ticker(&self) -> Option<&str> {
        self.ticker.as_deref()
    }

    /// Returns `true` for a cash position.
    ///
    /// It has no ticker and the asset class `Cash`, in upper or lower case.
    pub fn is_cash(&self) -> bool {
        self.ticker.is_none() && self.asset_class.eq_ignore_ascii_case("cash")
    }

    /// Returns the name, if the position has one.
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// Sets the `Amount` field.
    ///
    /// This has no effect on [`PortfolioPosition::amount`] if there are
    /// purchases.
    pub fn set_amount(&mut self, amount: f64) {
        self.amount = dec(amount);
    }

    /// Returns the latest price in the currency of the quote, or 0 if there is
    /// none.
    pub fn market_price(&self) -> f64 {
        to_f64(self.last_spot)
    }

    /// Returns the currency of [`PortfolioPosition::market_price`], if it is
    /// known.
    pub fn price_currency(&self) -> Option<&str> {
        self.price_currency.as_deref()
    }

    /// Returns the time of the latest price as an RFC 3339 string, if it is
    /// known.
    pub fn price_as_of(&self) -> Option<&str> {
        self.price_as_of.as_deref()
    }

    /// Returns the estimated value in the base currency, if the position has no
    /// price.
    ///
    /// The estimate only shows how much is missing from a total. Do not use it
    /// as the value of the position.
    pub fn excluded_estimate(&self) -> Option<(Decimal, ExcludedBasis)> {
        self.excluded_estimate
    }

    /// Returns where the latest price came from, or `None` if there is no price.
    pub fn price_source(&self) -> Option<crate::services::quotes::PriceSource> {
        self.price_source
    }

    /// Returns `true` if the price or the exchange rate is too old.
    ///
    /// See [`mark_stale`]. A price from the cache is not stale just because it
    /// was cached.
    pub fn is_stale(&self) -> bool {
        self.runtime.stale
    }

    /// Returns the date of the old price behind
    /// [`PortfolioPosition::excluded_estimate`].
    ///
    /// Returns `unknown` if the price has no date, and `None` if the estimate
    /// does not use an old price.
    pub fn estimate_assumed_as_of(&self) -> Option<&str> {
        self.runtime.estimate_assumed_as_of.as_deref()
    }

    /// Returns the value of one unit of the quote currency in the base currency.
    ///
    /// Returns `None` if no conversion is needed or the rate is not known.
    pub fn fx_rate(&self) -> Option<f64> {
        self.fx_rate.map(to_f64)
    }

    /// Returns `true` if purchase prices can be converted to the base currency.
    ///
    /// If not, [`PortfolioPosition::total_invested`] returns `None`.
    pub fn invested_fx_known(&self) -> bool {
        self.ticker.is_none()
            || (self.price_status != PriceStatus::FxUnavailable
                && (self.price_currency.is_some() || self.has_market_price()))
    }

    /// Returns `true` if the invested amount was converted from a foreign
    /// currency.
    ///
    /// The conversion uses the current exchange rate and not the one on the day
    /// of the purchase.
    pub fn cost_basis_at_current_fx(&self) -> bool {
        (self.fx_rate.is_some() && self.total_invested_dec().is_some())
            || self.runtime.estimate_current_fx
    }

    /// Returns the factor from the quote currency to the base currency.
    ///
    /// This is 1 if no conversion is needed or the rate is not known.
    pub fn fx_factor_dec(&self) -> Decimal {
        self.fx_rate.unwrap_or(Decimal::ONE)
    }

    /// Returns whether the price is usable.
    pub fn price_status(&self) -> PriceStatus {
        self.price_status
    }

    /// Returns `true` if there is a price in the currency of the quote.
    ///
    /// This is also the case if the exchange rate is missing. The value in the
    /// base currency is not known then.
    pub fn has_native_price(&self) -> bool {
        self.ticker.is_some()
            && matches!(
                self.price_status,
                PriceStatus::Live | PriceStatus::FxUnavailable
            )
            && self.last_spot > Decimal::ZERO
    }

    /// Returns the change since the previous close in percent, in the currency
    /// of the quote.
    ///
    /// Unlike [`PortfolioPosition::daily_variation_percent`], this also works
    /// without an exchange rate.
    pub fn native_daily_variation_percent(&self) -> Option<f64> {
        if !self.has_native_price() {
            return None;
        }
        percent_change(self.last_spot, self.previous_close?).map(to_f64)
    }

    /// Returns `true` if the value of the position is known.
    ///
    /// Cash and manual positions always have a value. A market position needs a
    /// positive price and, if the quote is in a foreign currency, an exchange
    /// rate.
    pub fn has_market_price(&self) -> bool {
        if self.ticker.is_none() {
            return true;
        }
        self.price_status == PriceStatus::Live && self.last_spot > Decimal::ZERO
    }

    /// Returns the current value in the base currency.
    ///
    /// This is the same as [`PortfolioPosition::balance`].
    pub fn market_value(&self) -> f64 {
        self.balance()
    }

    /// Returns the average purchase price per unit, including fees, in the
    /// currency of the quote.
    ///
    /// Sales do not change it. Returns `None` if the price of any purchase is
    /// not known.
    pub fn average_cost(&self) -> Option<f64> {
        self.average_cost_dec().map(to_f64)
    }

    /// Returns `true` if there is at least one purchase and each one has a
    /// price.
    ///
    /// An estimated price counts as well. Sales are ignored.
    pub fn has_complete_cost_basis(&self) -> bool {
        let mut buys = self
            .purchases
            .iter()
            .filter(|p| p.quantity > Decimal::ZERO)
            .peekable();
        buys.peek().is_some()
            && buys.all(|p| {
                p.effective_price()
                    .is_some_and(|price| price > Decimal::ZERO)
            })
    }

    /// Returns [`PortfolioPosition::average_cost`] as a [`Decimal`].
    pub fn average_cost_dec(&self) -> Option<Decimal> {
        if !self.has_complete_cost_basis() {
            return None;
        }
        let (quantity, cost) = self
            .purchases
            .iter()
            .filter(|p| p.quantity > Decimal::ZERO)
            .fold((Decimal::ZERO, Decimal::ZERO), |(q, c), p| {
                let price = p.effective_price().unwrap_or(Decimal::ZERO);
                (
                    q.saturating_add(p.quantity),
                    c.saturating_add(p.quantity.saturating_mul(price))
                        .saturating_add(p.fees.unwrap_or(Decimal::ZERO)),
                )
            });
        div(cost, quantity)
    }

    /// Returns the purchase cost of the units that are still held, in the base
    /// currency.
    ///
    /// Sold units are removed at the average cost. Foreign currencies are
    /// converted with the current exchange rate, so the result does not show
    /// gains or losses from past currency changes.
    ///
    /// Returns `None` if the price of any purchase or the exchange rate is not
    /// known.
    pub fn total_invested(&self) -> Option<f64> {
        self.total_invested_dec().map(to_f64)
    }

    /// Returns [`PortfolioPosition::total_invested`] as a [`Decimal`].
    pub fn total_invested_dec(&self) -> Option<Decimal> {
        if !self.invested_fx_known() {
            return None;
        }
        let invested = self.value_at(self.average_cost_dec()?);
        (invested > Decimal::ZERO).then_some(invested)
    }

    /// Returns the unrealized profit or loss in the base currency.
    ///
    /// This is the current value minus [`PortfolioPosition::total_invested`].
    /// Returns `None` if one of them is not known.
    pub fn pnl(&self) -> Option<f64> {
        self.pnl_dec().map(to_f64)
    }

    /// Returns [`PortfolioPosition::pnl`] as a [`Decimal`].
    pub fn pnl_dec(&self) -> Option<Decimal> {
        if !self.has_market_price() {
            return None;
        }
        let invested = self.total_invested_dec()?;
        Some(self.balance_dec().saturating_sub(invested))
    }

    /// Returns the unrealized profit or loss in percent of the invested amount.
    ///
    /// Returns `None` if [`PortfolioPosition::pnl`] does.
    pub fn historic_variation_percent(&self) -> Option<f64> {
        if !self.has_market_price() {
            return None;
        }
        percent_change(self.balance_dec(), self.total_invested_dec()?).map(to_f64)
    }

    /// Returns the value at the previous close in the base currency.
    ///
    /// This uses the current quantity and exchange rate. Returns the current
    /// value if the previous close is not known.
    pub fn previous_day_value_dec(&self) -> Decimal {
        let value = self.balance_dec();
        match (self.daily_variation_percent(), self.previous_close) {
            (Some(_), Some(prev)) => {
                div(value.saturating_mul(prev), self.last_spot).unwrap_or(value)
            }
            _ => value,
        }
    }

    /// Returns the change in value since the previous close, in the base
    /// currency.
    ///
    /// Returns `None` if the previous close or the current price is not known.
    pub fn day_pnl_dec(&self) -> Option<Decimal> {
        self.daily_variation_percent()?;
        let previous = self.previous_day_value_dec();
        Some(self.balance_dec().saturating_sub(previous))
    }

    /// Returns the change since the previous close in percent.
    ///
    /// Returns `None` if the previous close or the current price is not known.
    pub fn daily_variation_percent(&self) -> Option<f64> {
        if !self.has_market_price() {
            return None;
        }
        percent_change(self.last_spot, self.previous_close?).map(to_f64)
    }

    /// Returns the purchases and sales, in the order of the file.
    pub fn purchases(&self) -> &[Purchase] {
        &self.purchases
    }

    /// Returns the closing price of the previous trading day, in the currency of
    /// the quote.
    pub fn previous_close(&self) -> Option<f64> {
        self.previous_close.map(to_f64)
    }

    #[cfg(test)]
    pub(crate) fn for_test(
        ticker: Option<&str>,
        asset_class: &str,
        amount: f64,
        last_spot: f64,
        price_status: PriceStatus,
    ) -> Self {
        Self {
            id: None,
            name: None,
            ticker: ticker.map(str::to_string),
            asset_class: asset_class.to_string(),
            amount: dec(amount),
            last_spot: dec(last_spot),
            purchases: Vec::new(),
            previous_close: None,
            price_status,
            price_currency: None,
            price_as_of: None,
            price_source: None,
            fx_from_cache: false,
            excluded_estimate: None,
            currency: None,
            runtime: Default::default(),
            fx_rate: None,
        }
    }
}

/// Reads positions from the JSON text of a portfolio file.
///
/// This does not load any prices.
///
/// # Errors
///
/// Returns an error if `data` is not a valid list of positions.
pub fn positions_from_str(data: &str) -> Result<Vec<PortfolioPosition>> {
    serde_json::from_str::<Vec<PortfolioPosition>>(data)
        .wrap_err("failed to parse portfolio JSON - data is not well-formatted")
}

/// Returns the date of a timestamp in the time zone of the exchange.
fn exchange_date(response: &yahoo::YResponse, timestamp: i64) -> Option<NaiveDate> {
    let offset = response.metadata().map_or(0, |m| i64::from(m.gmtoffset));
    Some(DateTime::from_timestamp(timestamp + offset, 0)?.date_naive())
}

/// Returns the trading day of a daily bar that starts at `timestamp`.
///
/// The response only has the current offset from UTC. Bars that start at local
/// midnight, such as those of futures and exchange rates, are at 23:00 on the
/// day before if it is winter now and was summer then.
fn bar_date(response: &yahoo::YResponse, timestamp: i64) -> Option<NaiveDate> {
    let offset = response.metadata().map_or(0, |m| i64::from(m.gmtoffset));
    let hour = 60 * 60;
    let at_23 = (timestamp + offset).rem_euclid(24 * hour) == 23 * hour;
    exchange_date(response, timestamp + if at_23 { hour } else { 0 })
}

/// Returns the previous close as seen at `now`.
///
/// This is the newest positive close from before today, in the time zone of the
/// exchange. Going by the date also works while the exchange has not published
/// a price for today yet.
///
/// Returns `None` if there is no earlier close. The `chartPreviousClose` field
/// of the response is not used, because it belongs to the start of the chart.
fn previous_close_at(response: &yahoo::YResponse, now: DateTime<Utc>) -> Option<f64> {
    let today = exchange_date(response, now.timestamp())?;
    let quotes = response.quotes().ok()?;
    quotes
        .iter()
        .rev()
        .find(|q| positive_finite(q.close) && bar_date(response, q.timestamp) < Some(today))
        .map(|q| q.close)
}

/// The years that [`parse_purchase_date`] accepts.
const VALID_PURCHASE_YEARS: std::ops::RangeInclusive<i32> = 1800..=2999;

/// Parses the date of a purchase and returns midnight UTC on that day.
///
/// The accepted formats are `YYYY-MM-DD`, `YYYY/MM/DD` and `DD-MM-YYYY`.
/// Spaces before and after the date are ignored.
///
/// Returns `None` for any other text, and for a year before 1800 or after
/// 2999. Such a year is almost certainly a typo, and charts would otherwise
/// start there.
///
/// # Examples
///
/// ```
/// use portfolio_rs::position::parse_purchase_date;
///
/// let date = parse_purchase_date("2025-03-01").unwrap();
/// assert_eq!(date.to_rfc3339(), "2025-03-01T00:00:00+00:00");
/// assert_eq!(parse_purchase_date("01-03-2025"), Some(date));
///
/// assert_eq!(parse_purchase_date("0205-03-01"), None);
/// ```
pub fn parse_purchase_date(date_str: &str) -> Option<DateTime<Utc>> {
    let s = date_str.trim();
    let parsed = NaiveDate::parse_from_str(s, "%Y-%m-%d")
        .or_else(|_| NaiveDate::parse_from_str(s, "%Y/%m/%d"))
        .or_else(|_| NaiveDate::parse_from_str(s, "%d-%m-%Y"))
        .ok()
        .filter(|date| VALID_PURCHASE_YEARS.contains(&date.year()))?;
    Utc.with_ymd_and_hms(parsed.year(), parsed.month(), parsed.day(), 0, 0, 0)
        .single()
}

/// Converts a time range to the types that the Yahoo client needs.
fn offset_range(from: DateTime<Utc>, to: DateTime<Utc>) -> (OffsetDateTime, OffsetDateTime) {
    // Valid chrono timestamps are always valid OffsetDateTime timestamps.
    let convert = |t: DateTime<Utc>| {
        OffsetDateTime::from_unix_timestamp(t.timestamp())
            .expect("valid chrono timestamp should convert to OffsetDateTime")
    };
    (convert(from), convert(to))
}

fn positive_finite(price: f64) -> bool {
    price.is_finite() && price > 0.0
}

/// Returns the latest price in a Yahoo response and its Unix timestamp.
///
/// This is normally the newest positive close. Exchanges with little trading
/// often report the latest trade only as `regularMarketPrice`. That price is
/// used if it is newer or if there is no close.
///
/// This does not check whether the price is too old. See [`mark_stale`].
fn latest_price(response: &yahoo::YResponse) -> Option<(f64, i64)> {
    let bar = response.quotes().ok().and_then(|quotes| {
        quotes
            .iter()
            .rev()
            .find(|q| positive_finite(q.close))
            .map(|q| (q.close, q.timestamp))
    });
    let meta = response.metadata().ok().and_then(|meta| {
        let price = meta.regular_market_price.filter(|p| positive_finite(*p))?;
        Some((price, i64::from(meta.regular_market_time?)))
    });
    match (bar, meta) {
        (Some((_, bar_ts)), Some(meta)) if meta.1 > bar_ts => Some(meta),
        (Some(bar), _) => Some(bar),
        (None, meta) => meta,
    }
}

/// Creates a [`Quote`] from a Yahoo response.
fn quote_from_response(symbol: &str, response: &yahoo::YResponse) -> Result<Quote, QuoteError> {
    let (price, ts) =
        latest_price(response).ok_or_else(|| QuoteError::Unavailable(symbol.to_string()))?;
    let currency = response.metadata().ok().and_then(|m| m.currency);
    let as_of = DateTime::from_timestamp(ts, 0)
        .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
    Ok(Quote {
        price,
        currency,
        as_of,
        source: crate::services::quotes::PriceSource::Live,
    })
}

/// Stores a successful result, or returns the last stored one after a failure.
fn remember_or_recall<K, V, E>(
    cache: &Mutex<HashMap<K, V>>,
    key: K,
    fetched: Result<V, E>,
) -> Result<V, E>
where
    K: Eq + Hash,
    V: Clone,
{
    match fetched {
        Ok(value) => {
            remember(cache, key, value.clone());
            Ok(value)
        }
        Err(e) => recall(cache, &key, e),
    }
}

/// Creates a quote from a Yahoo response, or from the last good one after a
/// failure.
fn latest_from(
    symbol: &str,
    fetched: Result<yahoo::YResponse, yahoo::YahooError>,
) -> Result<Quote, QuoteError> {
    let response = remember_or_recall(&QUOTE_CACHE, symbol.to_string(), fetched.map(Arc::new))
        .map_err(|e| QuoteError::Provider(e.to_string()))?;
    quote_from_response(symbol, &response)
}

/// Returns the previous close as seen at `now`.
///
/// If the request failed, this is the last known one. A response without a
/// previous close is an error.
fn previous_close_from(
    symbol: &str,
    fetched: Result<yahoo::YResponse, yahoo::YahooError>,
    now: DateTime<Utc>,
) -> Result<f64, QuoteError> {
    let prev_close = match fetched {
        Ok(resp) => previous_close_at(&resp, now)
            .ok_or(yahoo::YahooError::NoResult)
            .inspect(|close| remember(&PREV_CLOSE_CACHE, symbol.to_string(), *close)),
        Err(e) => recall(&PREV_CLOSE_CACHE, symbol, e),
    };
    prev_close.map_err(|e| QuoteError::Provider(e.to_string()))
}

/// Returns the cached price history of a range if its prices are final.
///
/// Prices are final when they were fetched more than a day after the range
/// ended. An earlier response may contain a price from the middle of a trading
/// day. Entries expire after a day, because a stock split changes past prices.
///
/// Returns `None` if there is no such entry or it contains no prices.
fn settled_history(
    ticker: &str,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Option<Arc<yahoo::YResponse>> {
    let day = chrono::Duration::days(1);
    let key = (ticker.to_string(), from.timestamp(), to.timestamp());
    let (fetched_at, history) = recall(&HISTORIC_CACHE, &key, ()).ok()?;
    let is_final = fetched_at - to > day && now - fetched_at < day;
    let has_prices = history.quotes().is_ok_and(|bars| !bars.is_empty());
    (is_final && has_prices).then_some(history)
}

/// Stores a price history that was fetched at `now`. If the request failed,
/// return the last one for the same range.
fn history_from(
    ticker: &str,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    now: DateTime<Utc>,
    fetched: Result<yahoo::YResponse, yahoo::YahooError>,
) -> Result<Arc<yahoo::YResponse>, yahoo::YahooError> {
    let key = (ticker.to_string(), from.timestamp(), to.timestamp());
    let fetched = fetched.map(|response| (now, Arc::new(response)));
    remember_or_recall(&HISTORIC_CACHE, key, fetched).map(|(_, history)| history)
}

/// Converts a price history to daily bars, with dates in the time zone of the
/// exchange.
fn daily_bars_from(
    symbol: &str,
    history: Result<Arc<yahoo::YResponse>, yahoo::YahooError>,
) -> Result<Vec<DailyBar>, QuoteError> {
    let resp = history.map_err(|e| QuoteError::Provider(e.to_string()))?;
    let quotes = resp
        .quotes()
        .map_err(|_| QuoteError::Unavailable(symbol.to_string()))?;
    Ok(quotes
        .iter()
        .filter_map(|q| {
            let date = bar_date(&resp, q.timestamp)?;
            Some(DailyBar {
                date,
                close: q.close,
            })
        })
        .collect())
}

/// Returns the name of the first search result.
///
/// If the request failed, this is the last known name. A search without results
/// returns `None`.
fn name_from(
    symbol: &str,
    fetched: Result<yahoo::YSearchResult, yahoo::YahooError>,
) -> Option<String> {
    let name = match fetched {
        Ok(resp) => resp
            .quotes
            .first()
            .map(|item| item.short_name.clone())
            .ok_or(yahoo::YahooError::NoResult)
            .inspect(|name| remember(&NAME_CACHE, symbol.to_string(), name.clone())),
        Err(e) => recall(&NAME_CACHE, symbol, e),
    };
    name.ok()
}

/// Updates the price and the status of a position after a quote request.
///
/// `close` is `None` if the request failed. The position is then
/// [`PriceStatus::Unavailable`], like after a price that is not positive.
pub(crate) fn apply_quote_result(position: &mut PortfolioPosition, close: Option<f64>) {
    match close {
        Some(close) if close > 0.0 => {
            position.update_price(close);
            position.price_status = PriceStatus::Live;
        }
        _ => {
            position.update_price(0.0);
            position.price_status = PriceStatus::Unavailable;
        }
    }
}

/// Loads the latest price, the purchase estimates and the name of a position.
///
/// This changes `position` and returns a copy of it. The quote provider is the
/// one from [`AnyProvider::configured`](crate::AnyProvider::configured).
///
/// A failed request is not an error. See [`PortfolioPosition::price_status`]
/// for the result.
///
/// # Errors
///
/// This function currently always returns `Ok`.
pub async fn handle_position(
    position: &mut PortfolioPosition,
) -> Result<PortfolioPosition, yahoo::YahooError> {
    Ok(handle_position_with(crate::services::quotes::AnyProvider::configured(), position).await)
}

/// How many purchase prices to look up at the same time for one position.
///
/// Positions are loaded in parallel as well, so the total number of requests
/// can be this many times the number of positions.
const MAX_CONCURRENT_PURCHASE_LOOKUPS: usize = 4;

/// Estimates the price of a purchase that has a date but no recorded price.
///
/// The estimate is the closing price of that day. Without a usable date or
/// quote, the purchase stays unchanged.
async fn fill_estimated_price<P: QuoteProvider>(
    provider: &P,
    ticker: &str,
    purchase: &mut Purchase,
) {
    let has_price = purchase.price.is_some_and(|price| price > Decimal::ZERO);
    let needs_price = !has_price && purchase.quantity != Decimal::ZERO;
    let date = purchase.date.as_deref().and_then(parse_purchase_date);
    if let Some(date) = date.filter(|_| needs_price) {
        if let Ok(close) = provider.close_on(ticker, date).await {
            purchase.estimated_price = Some(dec(close.max(0.0)));
        }
    }
}

/// Loads the latest price, the purchase estimates and the name of a position
/// from `provider`.
///
/// This works like [`handle_position`]. A position without a ticker stays
/// unchanged.
pub async fn handle_position_with<P: QuoteProvider>(
    provider: &P,
    position: &mut PortfolioPosition,
) -> PortfolioPosition {
    if let Some(ticker_owned) = position.ticker.clone() {
        let ticker = ticker_owned.as_str();
        let (close, currency, as_of, source) = match provider.latest(ticker).await {
            Ok(quote) => (
                Some(quote.price),
                quote.currency,
                quote.as_of,
                Some(quote.source),
            ),
            Err(_) => (None, None, None, None),
        };
        position.price_currency = currency;
        position.price_as_of = as_of;
        position.price_source = source;
        position.fx_from_cache = false;
        apply_quote_result(position, close);

        // Purchase prices are needed even without a current price: the cost
        // basis sizes an excluded position. Sells get one too,
        // so their proceeds are known to performance.
        for chunk in position
            .purchases
            .chunks_mut(MAX_CONCURRENT_PURCHASE_LOOKUPS)
        {
            let lookups = chunk
                .iter_mut()
                .map(|p| fill_estimated_price(provider, ticker, p));
            futures::future::join_all(lookups).await;
        }

        // Quote-dependent enrichment is useless without a live price, and a
        // failed name lookup must not discard an otherwise valid position.
        if position.price_status == PriceStatus::Live {
            if let Ok(prev_close) = provider.previous_close(ticker).await {
                position.previous_close = Some(dec(prev_close));
            }

            if position.name.is_none() {
                if let Some(name) = provider.name(ticker).await {
                    position.name = Some(name);
                }
            }
        }
    }

    position.clone()
}

/// The default number of days after which a price is stale. It covers a weekend
/// and a holiday.
pub const DEFAULT_STALE_AFTER_DAYS: i64 = 3;

fn older_than(ts: Option<&str>, now: chrono::DateTime<chrono::Utc>, days: i64) -> bool {
    ts.and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
        .is_some_and(|t| now - t.with_timezone(&chrono::Utc) > chrono::Duration::days(days))
}

/// Marks each position whose price or cached exchange rate is more than `days`
/// old.
///
/// A price without a date is not stale. Use [`PortfolioPosition::is_stale`] to
/// read the result.
pub fn mark_stale(portfolio: &mut crate::portfolio::Portfolio, days: i64) {
    mark_stale_at(portfolio, days, Utc::now());
}

/// Marks stale positions as seen at `now`. See [`mark_stale`].
pub fn mark_stale_at(portfolio: &mut crate::portfolio::Portfolio, days: i64, now: DateTime<Utc>) {
    for p in &mut portfolio.positions {
        p.runtime.stale = p.has_native_price()
            && (older_than(p.price_as_of.as_deref(), now, days)
                || (p.fx_from_cache && older_than(p.runtime.fx_as_of.as_deref(), now, days)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A cache whose lock was poisoned by a panic is skipped: remembering
    /// does not panic, and recalling falls back to the caller's error.
    #[test]
    fn a_poisoned_fallback_cache_is_skipped() {
        let cache: Mutex<HashMap<String, u32>> = Mutex::default();
        remember(&cache, "a".to_string(), 1);
        assert_eq!(recall(&cache, "a", "miss"), Ok(1));
        std::thread::scope(|s| {
            let _ = s
                .spawn(|| {
                    let _guard = cache.lock().unwrap();
                    panic!("poison the cache");
                })
                .join();
        });
        assert!(cache.is_poisoned());
        remember(&cache, "b".to_string(), 2);
        assert_eq!(recall(&cache, "a", "miss"), Err("miss"));
        assert_eq!(recall(&cache, "b", "miss"), Err("miss"));
    }

    #[test]
    fn test_position_id_is_optional_and_not_invented_on_read() {
        let legacy = r#"[{"Name": "Cash", "AssetClass": "Cash", "Amount": 1}]"#;
        let positions = positions_from_str(legacy).unwrap();
        assert_eq!(positions[0].id(), None);
        let out = serde_json::to_string(&positions).unwrap();
        assert!(!out.contains("\"Id\""), "{out}");

        let with_id = r#"[{"Id": "pos_fixed", "Name": "Cash", "AssetClass": "Cash", "Amount": 1}]"#;
        let mut positions = positions_from_str(with_id).unwrap();
        assert!(!ensure_position_ids(&mut positions));
        assert_eq!(positions[0].id(), Some("pos_fixed"));
        assert!(serde_json::to_string(&positions)
            .unwrap()
            .contains("\"Id\":\"pos_fixed\""));
    }

    #[test]
    fn test_ensure_json_position_ids_keeps_other_fields() {
        let mut values: Vec<serde_json::Value> = serde_json::from_str(
            r#"[{"Name": "A", "Custom": 1}, {"Id": "pos_keep", "Name": "B"}]"#,
        )
        .unwrap();
        assert!(ensure_json_position_ids(&mut values));
        assert!(values[0]["Id"].as_str().unwrap().starts_with("pos_"));
        assert_eq!(values[0]["Custom"], 1);
        assert_eq!(values[1]["Id"], "pos_keep");
        assert_ne!(new_position_id(), new_position_id());
    }

    #[test]
    fn test_derived_id_ignores_name_for_ticker_positions() {
        let a = derived_position_id(Some("S&P 500"), Some("spy"), "Stocks", None, 0);
        let b = derived_position_id(
            Some("Renamed"),
            Some(" SPY "),
            "stocks",
            Some((Some("2025/01/02"), Decimal::ONE)),
            0,
        );
        assert_eq!(a, b, "name and purchases do not change a ticker id");
        assert_ne!(
            a,
            derived_position_id(Some("S&P 500"), Some("SPY"), "Bonds", None, 0)
        );
        assert_ne!(
            a,
            derived_position_id(Some("S&P 500"), Some("SPY"), "Stocks", None, 1)
        );
        // Stored ids still win.
        let json = r#"[{"Id": "pos_keep", "Name": "X", "Ticker": "SPY", "AssetClass": "Stocks", "Amount": 1}]"#;
        let mut v: Vec<serde_json::Value> = serde_json::from_str(json).unwrap();
        assert!(!ensure_json_position_ids(&mut v));
        assert_eq!(v[0]["Id"], "pos_keep");
    }

    #[test]
    fn test_missing_ids_are_derived_deterministically() {
        let json = r#"[{"Name": "A", "Ticker": "spy", "AssetClass": "Stocks", "Amount": 2.5,
                        "Purchases": [{"Date": "2025/01/02", "Quantity": 2.5}]},
                       {"Name": "A", "Ticker": "spy", "AssetClass": "Stocks", "Amount": 2.5,
                        "Purchases": [{"Date": "2025/01/02", "Quantity": 2.5}]},
                       {"Name": "Cash", "AssetClass": "Cash", "Amount": 1}]"#;
        let mut a: Vec<serde_json::Value> = serde_json::from_str(json).unwrap();
        let mut b = a.clone();
        ensure_json_position_ids(&mut a);
        ensure_json_position_ids(&mut b);
        assert_eq!(a, b);
        let ids: Vec<_> = a
            .iter()
            .map(|v| v["Id"].as_str().unwrap().to_string())
            .collect();
        assert!(ids.iter().all(|i| i.starts_with("pos_") && i.len() == 36));
        assert_ne!(ids[0], ids[1], "identical positions still get distinct ids");
        assert_ne!(ids[0], ids[2]);
        // The struct path derives the same ids as the JSON path.
        let mut positions: Vec<PortfolioPosition> = serde_json::from_str(json).unwrap();
        ensure_position_ids(&mut positions);
        let struct_ids: Vec<_> = positions
            .iter()
            .map(|p| p.id().unwrap().to_string())
            .collect();
        assert_eq!(struct_ids, ids);
    }

    #[test]
    fn test_new_position_id_is_time_ordered() {
        let a = new_position_id();
        let b = new_position_id();
        assert!(a.starts_with("pos_"), "{a}");
        assert!(b.starts_with("pos_"), "{b}");
        assert_eq!(a.len(), 36, "{a}");
        assert_eq!(b.len(), 36, "{b}");
        assert!(a <= b, "{a} should sort before {b}");
    }

    use std::fs;

    #[tokio::test]
    async fn test_from_file() {
        let positions_str = fs::read_to_string("example_data.json").unwrap();
        let positions = positions_from_str(&positions_str).unwrap();
        assert_eq!(positions.len(), 6);
        assert!(positions
            .iter()
            .all(|p| p.price_status() == PriceStatus::Live));
    }

    #[test]
    fn test_apply_quote_result_failed_quote_keeps_position() {
        let mut position = PortfolioPosition {
            id: None,
            name: Some("S&P 500".to_string()),
            ticker: Some("SPY".to_string()),
            asset_class: "Stocks".to_string(),
            amount: dec(4.0),
            last_spot: dec(500.0),
            price_status: PriceStatus::Live,
            price_currency: None,
            price_as_of: None,
            price_source: None,
            fx_from_cache: false,
            excluded_estimate: None,
            currency: None,
            runtime: Default::default(),
            fx_rate: None,
            purchases: vec![Purchase {
                date: Some("2024-01-15".to_string()),
                quantity: dec(4.0),
                price: Some(dec(400.0)),
                fees: None,
                estimated_price: None,
            }],
            previous_close: Some(dec(490.0)),
        };

        apply_quote_result(&mut position, None);

        assert_eq!(position.price_status(), PriceStatus::Unavailable);
        assert_eq!(position.market_price(), 0.0);
        assert!(!position.has_market_price());
        assert_eq!(position.balance(), 0.0);
        assert!(position.pnl().is_none());
        assert_eq!(position.ticker(), Some("SPY"));
        assert_eq!(position.display_name(), "S&P 500");
        assert_eq!(position.asset_class(), "Stocks");
        assert_eq!(position.amount(), 4.0);
        assert_eq!(position.purchases().len(), 1);
        assert_eq!(position.previous_close(), Some(490.0));
    }

    #[test]
    fn test_apply_quote_result_no_usable_close_is_unavailable() {
        let mut position =
            PortfolioPosition::for_test(Some("BTC-USD"), "Crypto", 1.0, 20.0, PriceStatus::Live);
        apply_quote_result(&mut position, Some(0.0));
        assert_eq!(position.price_status(), PriceStatus::Unavailable);
        assert_eq!(position.market_price(), 0.0);
        assert_eq!(position.ticker(), Some("BTC-USD"));
        assert_eq!(position.balance(), 0.0);

        apply_quote_result(&mut position, Some(-1.0));
        assert_eq!(position.price_status(), PriceStatus::Unavailable);
    }

    #[test]
    fn test_apply_quote_result_positive_close_is_live() {
        let mut position =
            PortfolioPosition::for_test(Some("SPY"), "Stocks", 2.0, 0.0, PriceStatus::Unavailable);
        apply_quote_result(&mut position, Some(450.25));
        assert_eq!(position.price_status(), PriceStatus::Live);
        assert_eq!(position.market_price(), 450.25);
        assert!(position.has_market_price());
        assert_eq!(position.balance(), 900.5);
    }

    #[test]
    fn test_unavailable_balance_ignores_stale_spot() {
        let position = PortfolioPosition::for_test(
            Some("SPY"),
            "Stocks",
            10.0,
            999.0,
            PriceStatus::Unavailable,
        );
        assert_eq!(position.balance(), 0.0);
        assert!(!position.has_market_price());
    }

    #[test]
    fn test_tickerless_always_has_market_price() {
        let cash = PortfolioPosition::for_test(None, "Cash", 25.0, 0.0, PriceStatus::Unavailable);
        assert!(cash.has_market_price());
        assert_eq!(cash.balance(), 25.0);
    }

    #[test]
    fn test_is_cash() {
        assert!(PortfolioPosition::for_test(None, "Cash", 1.0, 0.0, PriceStatus::Live).is_cash());
        assert!(PortfolioPosition::for_test(None, "CASH", 1.0, 0.0, PriceStatus::Live).is_cash());
        assert!(
            !PortfolioPosition::for_test(None, "Stocks", 1.0, 0.0, PriceStatus::Live).is_cash()
        );
        assert!(
            !PortfolioPosition::for_test(Some("CASH"), "Cash", 1.0, 1.0, PriceStatus::Live)
                .is_cash()
        );
    }

    #[test]
    fn test_price_status_is_not_persisted() {
        let position =
            PortfolioPosition::for_test(Some("SPY"), "Stocks", 1.0, 10.0, PriceStatus::Unavailable);
        let json = serde_json::to_string(&position).unwrap();
        assert!(!json.contains("PriceStatus"));
        assert!(!json.contains("Unavailable"));
        let parsed: PortfolioPosition = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.price_status(), PriceStatus::Live);
        assert_eq!(parsed.ticker(), Some("SPY"));
        assert_eq!(parsed.market_price(), 0.0);
    }

    #[test]
    fn test_fx_symbol_cases() {
        assert_eq!(fx_symbol("EUR", "EUR"), None);
        assert_eq!(fx_symbol("eur", "EUR"), None);
        assert_eq!(fx_symbol("EUR", ""), None);
        assert_eq!(fx_symbol("EUR", "USD"), Some(("EURUSD=X".to_string(), 1.0)));
        assert_eq!(
            fx_symbol("EUR", "GBp"),
            Some(("EURGBP=X".to_string(), 0.01))
        );
        assert_eq!(
            fx_symbol("EUR", "GBX"),
            Some(("EURGBP=X".to_string(), 0.01))
        );
        assert_eq!(
            fx_symbol("USD", "ZAc"),
            Some(("USDZAR=X".to_string(), 0.01))
        );
        assert_eq!(
            fx_symbol("USD", "ILA"),
            Some(("USDILS=X".to_string(), 0.01))
        );
        // Same currency in minor units: no FX request, only the scale.
        assert_eq!(fx_symbol("GBP", "GBp"), Some((String::new(), 0.01)));
    }

    #[test]
    fn test_fx_rate_converts_balance_and_invested_not_price() {
        let mut position =
            PortfolioPosition::for_test(Some("FAKEUS"), "Stocks", 3.0, 100.0, PriceStatus::Live);
        position.price_currency = Some("USD".to_string());
        position.fx_rate = Some(dec(0.5));
        position.purchases = vec![Purchase {
            date: None,
            quantity: dec(3.0),
            price: Some(dec(80.0)),
            fees: None,
            estimated_price: None,
        }];
        assert_eq!(position.market_price(), 100.0);
        assert_eq!(position.balance(), 150.0);
        assert_eq!(position.average_cost(), Some(80.0));
        assert_eq!(position.total_invested(), Some(120.0));
        assert_eq!(position.pnl(), Some(30.0));
    }

    #[test]
    fn test_fx_unavailable_has_no_market_value() {
        let mut position = PortfolioPosition::for_test(
            Some("FAKEUS"),
            "Stocks",
            3.0,
            100.0,
            PriceStatus::FxUnavailable,
        );
        position.price_currency = Some("USD".to_string());
        assert!(!position.has_market_price());
        assert_eq!(position.balance(), 0.0);
        assert_eq!(position.pnl(), None);
    }

    #[test]
    fn test_decimal_money_math_is_exact() {
        let mut position =
            PortfolioPosition::for_test(Some("FAKEUS"), "Stocks", 0.0, 10.1, PriceStatus::Live);
        position.fx_rate = Some(dec(0.5));
        position.previous_close = Some(dec(10.0));
        position.purchases = (0..3)
            .map(|_| Purchase {
                date: None,
                quantity: dec(0.1),
                price: Some(dec(10.0)),
                fees: Some(dec(0.1)),
                estimated_price: None,
            })
            .collect();
        // In f64, 0.1 + 0.1 + 0.1 == 0.30000000000000004.
        assert_eq!(position.amount(), 0.3);
        assert_eq!(position.balance(), 1.515);
        assert_eq!(position.total_invested(), Some(1.65));
        assert_eq!(position.previous_day_value_dec(), dec(1.5));
        assert_eq!(position.day_pnl_dec(), Some(dec(0.015)));
    }

    #[test]
    fn test_decimal_fields_keep_json_numbers() {
        let raw = r#"[{"Amount": 0.45, "AssetClass": "Crypto", "Name": "B",
            "Purchases": [{"Date": "2025/05/28", "Quantity": 0.45, "Price": 100.1, "Fees": 0.3},
                          {"Quantity": 2}]}]"#;
        let positions: Vec<PortfolioPosition> = serde_json::from_str(raw).unwrap();
        assert_eq!(positions[0].amount, dec(0.45));
        assert_eq!(positions[0].purchases[1].price, None);
        let out = serde_json::to_value(&positions).unwrap();
        let p = &out[0];
        assert_eq!(p["Amount"], serde_json::json!(0.45));
        assert_eq!(p["Purchases"][0]["Quantity"], serde_json::json!(0.45));
        assert_eq!(p["Purchases"][0]["Price"], serde_json::json!(100.1));
        assert_eq!(p["Purchases"][0]["Fees"], serde_json::json!(0.3));
        assert_eq!(p["Purchases"][1]["Quantity"], serde_json::json!(2.0));
        assert!(p["Purchases"][1]["Price"].is_null());
    }

    fn buy(quantity: f64, price: Option<f64>) -> Purchase {
        Purchase {
            quantity: dec(quantity),
            price: price.map(dec),
            ..Default::default()
        }
    }

    #[test]
    fn test_unpriced_buy_makes_cost_basis_unknown() {
        let mut position =
            PortfolioPosition::for_test(Some("FAKE"), "Stocks", 3.0, 50.0, PriceStatus::Live);
        position.purchases = vec![buy(2.0, Some(10.0)), buy(1.0, None)];
        // Value counts all 3 units. A partial cost basis would overstate PnL.
        assert_eq!(position.balance(), 150.0);
        assert!(!position.has_complete_cost_basis());
        assert_eq!(position.total_invested(), None);
        assert_eq!(position.pnl(), None);
        assert_eq!(position.average_cost(), None);
    }

    #[test]
    fn test_sells_reduce_cost_basis_at_average_cost() {
        let mut position =
            PortfolioPosition::for_test(Some("FAKE"), "Stocks", 3.0, 50.0, PriceStatus::Live);
        // Buy 2 @ 10, buy 2 @ 20 (avg 15), sell 1 @ 99 (price irrelevant).
        position.purchases = vec![
            buy(2.0, Some(10.0)),
            buy(2.0, Some(20.0)),
            buy(-1.0, Some(99.0)),
        ];
        assert_eq!(position.average_cost(), Some(15.0));
        assert_eq!(position.total_invested(), Some(45.0));
        assert_eq!(position.pnl(), Some(105.0));
        // A sell without a price does not make the basis unknown.
        position.purchases[2].price = None;
        assert_eq!(position.total_invested(), Some(45.0));
    }

    #[test]
    fn test_manual_holding_without_purchases_is_one_item() {
        let manual = PortfolioPosition::for_test(None, "Other", 250.0, 0.0, PriceStatus::Live);
        assert_eq!(manual.quantity_dec(), Decimal::ONE);
        assert_eq!(manual.amount(), 250.0);
        assert_eq!(manual.balance(), 250.0);

        // Units for a ticker, the balance for cash.
        let etf = PortfolioPosition::for_test(Some("FAKE"), "Stocks", 4.0, 10.0, PriceStatus::Live);
        assert_eq!(etf.quantity_dec(), dec(4.0));
        let cash = PortfolioPosition::for_test(None, "Cash", 500.0, 0.0, PriceStatus::Live);
        assert_eq!(cash.quantity_dec(), dec(500.0));

        // With purchases a manual holding has the purchased quantity.
        let mut bought = manual.clone();
        bought.purchases = vec![buy(2.0, Some(100.0))];
        assert_eq!(bought.quantity_dec(), dec(2.0));
        assert_eq!(bought.balance(), 250.0);
    }

    fn utc_unix(year: i32, month: u32, day: u32, hour: u32) -> i64 {
        Utc.with_ymd_and_hms(year, month, day, hour, 0, 0)
            .unwrap()
            .timestamp()
    }

    /// A Yahoo `chart` response for a daily range of FAKE.SG (UTC+1).
    /// `omit` drops that array from `indicators.quote[0]`.
    fn chart(
        timestamps: &[i64],
        closes: &[Option<f64>],
        meta_price: Option<(f64, i64)>,
        omit: Option<&str>,
    ) -> yahoo::YResponse {
        assert_eq!(timestamps.len(), closes.len());
        let like = |v: f64| -> Vec<Option<f64>> { closes.iter().map(|c| c.map(|_| v)).collect() };
        let volume: Vec<Option<u64>> = closes.iter().map(|c| c.map(|_| 1_000)).collect();
        let mut quote = serde_json::json!({
            "open": like(1.0), "high": like(1.0), "low": like(1.0),
            "close": closes, "volume": volume,
        });
        if let Some(key) = omit {
            quote.as_object_mut().unwrap().remove(key);
        }
        let mut meta = serde_json::json!({
            "currency": "EUR",
            "symbol": "FAKE.SG",
            "exchangeName": "FRA",
            "fullExchangeName": "Frankfurt",
            "instrumentType": "EQUITY",
            "gmtoffset": 3600,
            "timezone": "CET",
            "exchangeTimezoneName": "Europe/Berlin",
            "hasPrePostMarketData": false,
            "priceHint": 2,
            "dataGranularity": "1d",
            "range": "1mo",
            "validRanges": ["1d", "5d", "1mo"],
        });
        if let Some((price, time)) = meta_price {
            meta["regularMarketPrice"] = serde_json::json!(price);
            meta["regularMarketTime"] = serde_json::json!(time);
        }
        yahoo::YResponse::from_json(serde_json::json!({
            "chart": {
                "result": [{
                    "meta": meta,
                    "timestamp": timestamps,
                    "indicators": { "quote": [quote], "adjclose": [{ "adjclose": closes }] }
                }],
                "error": null
            }
        }))
        .expect("null bar elements deserialize")
    }

    /// Thu, Fri and Mon bars at 07:00 UTC. The meta trade is Mon 17:55 UTC.
    fn thin_venue_days() -> [i64; 3] {
        [
            utc_unix(2026, 10, 22, 7),
            utc_unix(2026, 10, 23, 7),
            utc_unix(2026, 10, 26, 7),
        ]
    }

    fn meta_time() -> i64 {
        utc_unix(2026, 10, 26, 17) + 55 * 60
    }

    #[test]
    fn test_latest_price_uses_newer_meta_when_newest_bar_is_null() {
        let days = thin_venue_days();
        let response = chart(
            &days,
            &[Some(118.10), Some(117.68), None],
            Some((117.71, meta_time())),
            None,
        );
        // The all-null bar is dropped, not a deserialization error.
        let quotes = response.quotes().unwrap();
        assert_eq!(quotes.last().map(|q| q.timestamp), Some(days[1]));
        assert_eq!(latest_price(&response), Some((117.71, meta_time())));

        let quote = quote_from_response("FAKE.SG", &response).unwrap();
        assert_eq!(quote.currency.as_deref(), Some("EUR"));
        assert_eq!(quote.as_of.as_deref(), Some("2026-10-26T17:55:00Z"));
    }

    #[test]
    fn test_latest_price_without_meta_uses_last_bar() {
        let days = thin_venue_days();
        let response = chart(&days, &[Some(118.10), Some(117.68), None], None, None);
        assert_eq!(latest_price(&response), Some((117.68, days[1])));
    }

    #[test]
    fn test_latest_price_older_meta_loses_to_newest_bar() {
        let days = thin_venue_days();
        let response = chart(
            &days,
            &[Some(118.10), Some(117.68), Some(117.50)],
            Some((117.71, days[1])),
            None,
        );
        assert_eq!(latest_price(&response), Some((117.50, days[2])));
    }

    #[test]
    fn test_latest_price_missing_ohlcv_array_falls_back_to_meta() {
        let days = thin_venue_days();
        for key in ["volume", "open"] {
            let response = chart(
                &days,
                &[Some(118.10), Some(117.68), None],
                Some((117.71, meta_time())),
                Some(key),
            );
            assert!(response.quotes().is_err(), "{key}");
            assert_eq!(
                latest_price(&response),
                Some((117.71, meta_time())),
                "{key}"
            );
        }
    }

    #[test]
    fn test_latest_price_all_null_without_meta_is_none() {
        let response = chart(&thin_venue_days(), &[None, None, None], None, None);
        assert_eq!(latest_price(&response), None);
        assert!(quote_from_response("FAKE.SG", &response).is_err());
    }

    /// Mon 2026-10-20 .. Mon 2026-10-26 at 07:00 UTC. Today's close is `today`.
    fn five_days(today: Option<f64>) -> yahoo::YResponse {
        let days = [20, 21, 22, 23, 26].map(|d| utc_unix(2026, 10, d, 7));
        let closes = [Some(100.0), Some(102.0), Some(102.0), Some(100.0), today];
        chart(&days, &closes, Some((97.0, meta_time())), None)
    }

    #[test]
    fn test_previous_close_skips_null_newest_bar() {
        // 17:55 UTC is 18:55 at the UTC+1 exchange: still the 26th.
        let now = DateTime::from_timestamp(meta_time(), 0).unwrap();
        let prev = previous_close_at(&five_days(None), now).unwrap();
        // Friday's close, not Thursday's (the old second-to-last bar).
        assert_eq!(prev, 100.0);

        let mut position =
            PortfolioPosition::for_test(Some("FAKE.SG"), "Stocks", 10.0, 97.0, PriceStatus::Live);
        position.previous_close = Some(dec(prev));
        assert!((position.daily_variation_percent().unwrap() + 3.0).abs() < 1e-9);
        assert_eq!(position.day_pnl_dec(), Some(dec(-30.0)));
    }

    #[test]
    fn test_previous_close_ignores_todays_bar() {
        let now = DateTime::from_timestamp(meta_time(), 0).unwrap();
        assert_eq!(previous_close_at(&five_days(Some(98.0)), now), Some(100.0));

        // Before today's bar exists the newest bar is already the previous close.
        let tuesday = DateTime::from_timestamp(utc_unix(2026, 10, 27, 6), 0).unwrap();
        assert_eq!(
            previous_close_at(&five_days(Some(98.0)), tuesday),
            Some(98.0)
        );

        // Nothing before today: no previous close.
        let day = utc_unix(2026, 10, 22, 7);
        let only_today = chart(&[day], &[Some(1.0)], None, None);
        let now = DateTime::from_timestamp(day, 0).unwrap();
        assert_eq!(previous_close_at(&only_today, now), None);
    }

    /// A meta quote is an ordinary live quote: fresh today, stale once it is
    /// older than the threshold.
    #[test]
    fn test_meta_quote_goes_stale_by_age() {
        let response = chart(
            &thin_venue_days(),
            &[Some(118.10), Some(117.68), None],
            Some((117.71, meta_time())),
            None,
        );
        let quote = quote_from_response("FAKE.SG", &response).unwrap();
        let mut position = PortfolioPosition::for_test(
            Some("FAKE.SG"),
            "Stocks",
            1.0,
            0.0,
            PriceStatus::Unavailable,
        );
        position.price_as_of = quote.as_of;
        position.price_source = Some(quote.source);
        apply_quote_result(&mut position, Some(quote.price));
        let mut portfolio = crate::portfolio::Portfolio::new();
        portfolio.add_position(position);

        let evening = Utc.with_ymd_and_hms(2026, 10, 26, 18, 0, 0).unwrap();
        mark_stale_at(&mut portfolio, DEFAULT_STALE_AFTER_DAYS, evening);
        assert_eq!(portfolio.positions[0].price_status(), PriceStatus::Live);
        assert!(!portfolio.positions[0].is_stale());

        let later = evening + chrono::Duration::days(DEFAULT_STALE_AFTER_DAYS + 1);
        mark_stale_at(&mut portfolio, DEFAULT_STALE_AFTER_DAYS, later);
        assert!(portfolio.positions[0].is_stale());
    }

    fn down(msg: &str) -> yahoo::YahooError {
        yahoo::YahooError::ServerError(msg.to_string())
    }

    #[test]
    fn test_remember_or_recall_falls_back_to_last_good_value() {
        let cache: Mutex<HashMap<String, f64>> = Mutex::default();
        let key = || "FAKE".to_string();
        assert_eq!(
            remember_or_recall(&cache, key(), Ok::<_, &str>(1.5)),
            Ok(1.5)
        );
        assert_eq!(remember_or_recall(&cache, key(), Err("down")), Ok(1.5));
        assert_eq!(
            remember_or_recall(&cache, key(), Ok::<_, &str>(2.0)),
            Ok(2.0)
        );
        assert_eq!(
            remember_or_recall(&cache, "OTHER".to_string(), Err::<f64, _>("down")),
            Err("down")
        );
    }

    #[test]
    fn test_latest_from_caches_and_reports_provider_errors() {
        let days = thin_venue_days();
        let response = chart(&days, &[Some(10.0), Some(11.0), Some(12.0)], None, None);
        let quote = latest_from("FAKE.LATEST", Ok(response)).unwrap();
        assert_eq!(quote.price, 12.0);
        assert_eq!(quote.currency.as_deref(), Some("EUR"));
        assert_eq!(quote.as_of.as_deref(), Some("2026-10-26T07:00:00Z"));

        let recalled = latest_from("FAKE.LATEST", Err(down("x"))).unwrap();
        assert_eq!(recalled.price, 12.0, "last good response is reused");

        let err = latest_from("FAKE.LATEST.NONE", Err(down("boom"))).unwrap_err();
        assert!(
            matches!(err, QuoteError::Provider(ref m) if m.contains("boom")),
            "{err}"
        );

        // A fetched chart without any price is unavailable, not a provider error.
        let empty = chart(&days, &[None, None, None], None, None);
        let err = latest_from("FAKE.LATEST.EMPTY", Ok(empty)).unwrap_err();
        assert!(matches!(err, QuoteError::Unavailable(ref s) if s == "FAKE.LATEST.EMPTY"));
    }

    #[test]
    fn test_previous_close_from_caches_only_found_closes() {
        let now = DateTime::from_timestamp(meta_time(), 0).unwrap();
        let symbol = "FAKE.PREV";
        assert_eq!(
            previous_close_from(symbol, Ok(five_days(None)), now).unwrap(),
            100.0
        );
        assert_eq!(
            previous_close_from(symbol, Err(down("x")), now).unwrap(),
            100.0
        );

        // A chart without a bar before today is an error, even with a cached value.
        let day = utc_unix(2026, 10, 22, 7);
        let only_today = chart(&[day], &[Some(1.0)], None, None);
        let at_day = DateTime::from_timestamp(day, 0).unwrap();
        let err = previous_close_from(symbol, Ok(only_today), at_day).unwrap_err();
        assert!(matches!(err, QuoteError::Provider(_)), "{err}");

        let err = previous_close_from("FAKE.PREV.NONE", Err(down("boom")), now).unwrap_err();
        assert!(
            matches!(err, QuoteError::Provider(ref m) if m.contains("boom")),
            "{err}"
        );
    }

    /// Answers historic closes only once four are waiting.
    struct FourAtOnce(tokio::sync::Barrier);

    impl QuoteProvider for FourAtOnce {
        async fn latest(&self, symbol: &str) -> Result<Quote, QuoteError> {
            Err(QuoteError::Unavailable(symbol.to_string()))
        }
        async fn previous_close(&self, symbol: &str) -> Result<f64, QuoteError> {
            Err(QuoteError::Unavailable(symbol.to_string()))
        }
        async fn close_on(&self, _: &str, date: DateTime<Utc>) -> Result<f64, QuoteError> {
            self.0.wait().await;
            Ok(f64::from(date.day()))
        }
        async fn name(&self, _: &str) -> Option<String> {
            None
        }
    }

    #[tokio::test]
    async fn test_purchase_prices_are_looked_up_four_at_a_time_in_order() {
        let mut position =
            PortfolioPosition::for_test(Some("FAKE"), "Stocks", 8.0, 0.0, PriceStatus::Live);
        position.purchases = (1..=8)
            .map(|day| Purchase {
                date: Some(format!("2025-01-0{day}")),
                quantity: Decimal::ONE,
                price: None,
                fees: None,
                estimated_price: None,
            })
            .collect();
        let provider = FourAtOnce(tokio::sync::Barrier::new(4));
        let filled = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            handle_position_with(&provider, &mut position),
        )
        .await
        .expect("fewer than four lookups at once");
        let prices: Vec<f64> = filled
            .purchases
            .iter()
            .map(|p| to_f64(p.estimated_price.unwrap()))
            .collect();
        assert_eq!(prices, [1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0]);
        assert_eq!(filled.price_status, PriceStatus::Unavailable);
        assert!(provider.previous_close("FAKE").await.is_err());
        assert_eq!(provider.name("FAKE").await, None);
    }

    #[test]
    fn test_history_and_daily_bars() {
        let from = Utc.with_ymd_and_hms(2026, 10, 22, 0, 0, 0).unwrap();
        let to = from + chrono::Duration::days(7);
        let days = thin_venue_days();
        let response = chart(&days, &[Some(10.0), Some(11.0), Some(12.0)], None, None);

        let history = history_from("FAKE.HIST", from, to, to, Ok(response));
        let bars = daily_bars_from("FAKE.HIST", history).unwrap();
        let dates: Vec<String> = bars.iter().map(|b| b.date.to_string()).collect();
        assert_eq!(dates, ["2026-10-22", "2026-10-23", "2026-10-26"]);
        assert_eq!(bars[2].close, 12.0);

        // Same range: the cached history. Another range: no fallback.
        let cached = history_from("FAKE.HIST", from, to, to, Err(down("x")));
        assert_eq!(daily_bars_from("FAKE.HIST", cached).unwrap(), bars);
        let other = history_from(
            "FAKE.HIST",
            from,
            to + chrono::Duration::days(1),
            to,
            Err(down("x")),
        );
        let err = daily_bars_from("FAKE.HIST", other).unwrap_err();
        assert!(matches!(err, QuoteError::Provider(_)), "{err}");

        // The history above was fetched when the range ended, so its last
        // price may not be final. A later fetch is reused for a day.
        let hours = chrono::Duration::hours;
        let late = to + hours(48);
        assert!(settled_history("FAKE.HIST", from, to, late).is_none());
        let price = |p: Option<f64>| Ok(chart(&days, &[p, p, p], None, None));
        history_from("FAKE.HIST", from, to, late, price(Some(9.0))).unwrap();
        assert!(settled_history("FAKE.HIST", from, to, late + hours(23)).is_some());
        assert!(settled_history("FAKE.HIST", from, to, late + hours(25)).is_none());
        history_from("FAKE.HIST", from, to, late, price(None)).unwrap();
        assert!(settled_history("FAKE.HIST", from, to, late).is_none());

        // A chart without the close array has no bars.
        let no_close = chart(
            &days,
            &[Some(1.0), Some(1.0), Some(1.0)],
            None,
            Some("close"),
        );
        let err = daily_bars_from("FAKE.HIST", Ok(Arc::new(no_close))).unwrap_err();
        assert!(matches!(err, QuoteError::Unavailable(ref s) if s == "FAKE.HIST"));
    }

    fn search(names: &[&str]) -> yahoo::YSearchResult {
        let quotes = names
            .iter()
            .map(|name| {
                serde_json::from_value(serde_json::json!({
                    "exchange": "FRA", "shortname": name, "quoteType": "EQUITY",
                    "symbol": "FAKE", "index": "quotes", "score": 1.0, "typeDisp": "Equity",
                    "longname": name, "isYahooFinance": true,
                }))
                .unwrap()
            })
            .collect();
        yahoo::YSearchResult {
            count: names.len() as u32,
            quotes,
            news: vec![],
        }
    }

    #[test]
    fn test_name_from_first_hit_with_cache_fallback() {
        let symbol = "FAKE.NAME";
        assert_eq!(
            name_from(symbol, Ok(search(&["Fake One", "Fake Two"]))).as_deref(),
            Some("Fake One")
        );
        assert_eq!(
            name_from(symbol, Err(down("x"))).as_deref(),
            Some("Fake One")
        );
        // No hits is no name, even with a cached one.
        assert_eq!(name_from(symbol, Ok(search(&[]))), None);
        assert_eq!(name_from("FAKE.NAME.NONE", Err(down("x"))), None);
    }

    #[test]
    fn test_offset_range_keeps_timestamps() {
        let from = Utc.with_ymd_and_hms(2020, 1, 1, 0, 0, 0).unwrap();
        let to = from + chrono::Duration::days(3);
        let (start, end) = offset_range(from, to);
        assert_eq!(start.unix_timestamp(), from.timestamp());
        assert_eq!(end.unix_timestamp(), to.timestamp());
    }

    #[tokio::test]
    async fn test_handle_position_with_fixture_fills_what_it_can() {
        let provider = crate::services::quotes::FixtureProvider::from_json(
            r#"{"latest": {"FAKE": {"price": 10.0, "currency": "EUR"},
                           "FAKEBARE": {"price": 5.0}},
                "previous_close": {"FAKE": 9.0},
                "names": {"FAKE": "Fake Fund"},
                "history": {"FAKE": [{"date": "2025-01-02", "close": 8.0}]}}"#,
        )
        .unwrap();
        let purchase = |date: &str, quantity: f64, price: Option<f64>| Purchase {
            date: Some(date.to_string()),
            quantity: dec(quantity),
            price: price.map(dec),
            ..Default::default()
        };
        let mut fake =
            PortfolioPosition::for_test(Some("FAKE"), "Stocks", 1.0, 0.0, PriceStatus::Live);
        fake.purchases = vec![
            purchase("2025-01-02", 1.0, None),
            purchase("2030-01-02", 1.0, None),
            purchase("not a date", 1.0, None),
            purchase("2025-01-02", 0.0, None),
            purchase("2025-01-02", 1.0, Some(7.0)),
        ];
        let updated = handle_position_with(&provider, &mut fake).await;
        assert_eq!(updated.price_status(), PriceStatus::Live);
        assert_eq!(updated.market_price(), 10.0);
        assert_eq!(updated.price_currency(), Some("EUR"));
        assert_eq!(updated.previous_close, Some(dec(9.0)));
        assert_eq!(updated.display_name(), "Fake Fund");
        let estimates: Vec<Option<Decimal>> = updated
            .purchases
            .iter()
            .map(|p| p.estimated_price)
            .collect();
        // Only the unpriced buy with a close on or after its date gets one.
        assert_eq!(estimates, vec![Some(dec(8.0)), None, None, None, None]);

        // A recorded name is kept. No previous close or name in the fixture.
        let mut bare =
            PortfolioPosition::for_test(Some("FAKEBARE"), "Stocks", 1.0, 0.0, PriceStatus::Live);
        bare.name = Some("Mine".to_string());
        let updated = handle_position_with(&provider, &mut bare).await;
        assert_eq!(updated.display_name(), "Mine");
        assert_eq!(updated.previous_close, None);
        let mut unnamed =
            PortfolioPosition::for_test(Some("FAKEBARE"), "Stocks", 1.0, 0.0, PriceStatus::Live);
        assert_eq!(
            handle_position_with(&provider, &mut unnamed).await.name,
            None
        );

        // No quote: unavailable, nothing else looked up.
        let mut gone =
            PortfolioPosition::for_test(Some("FAKEGONE"), "Stocks", 1.0, 3.0, PriceStatus::Live);
        let updated = handle_position_with(&provider, &mut gone).await;
        assert_eq!(updated.price_status(), PriceStatus::Unavailable);
        assert_eq!(updated.price_currency(), None);

        // No ticker: unchanged.
        let mut cash = PortfolioPosition::for_test(None, "Cash", 5.0, 0.0, PriceStatus::Live);
        let updated = handle_position_with(&provider, &mut cash).await;
        assert_eq!(updated.balance(), 5.0);
    }

    /// Futures and exchange rates have bars that start at midnight in the time
    /// zone of the exchange. The response only has today's offset, here the one
    /// of winter. A bar of Tuesday 2025-07-01 starts at 22:00 UTC, which is
    /// 23:00 on Monday with that offset.
    #[test]
    fn test_midnight_bars_keep_their_date_when_the_clocks_change() {
        let times = [
            utc_unix(2025, 6, 30, 22), // Tuesday in summer
            utc_unix(2025, 12, 1, 23), // Tuesday in winter
            utc_unix(2025, 12, 3, 8),  // Wednesday, a share at 09:00
        ];
        let response = chart(&times, &[Some(1.0), Some(2.0), Some(3.0)], None, None);
        let bars = daily_bars_from("FAKE.MIDNIGHT", Ok(Arc::new(response))).unwrap();
        let dates: Vec<String> = bars.iter().map(|bar| bar.date.to_string()).collect();
        assert_eq!(dates, ["2025-07-01", "2025-12-02", "2025-12-03"]);
    }
}
