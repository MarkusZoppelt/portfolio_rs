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
#[allow(deprecated)]
pub use io::get_historic_price;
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

/// Remembers a fetched value so a later failed fetch can fall back to it.
fn remember<K: Eq + Hash, V>(cache: &Mutex<HashMap<K, V>>, key: K, value: V) {
    if let Ok(mut cache) = cache.lock() {
        cache.insert(key, value);
    }
}

/// The remembered value for `key`, or `err` when there is none.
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

/// How an unpriced position's value was estimated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExcludedBasis {
    LastPrice,
    CostBasis,
    /// Cost basis with no currency anywhere (no quote, no cache entry, no
    /// recorded `Currency`): assumed to be in the base currency.
    CostBasisAssumedBase,
}

impl ExcludedBasis {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LastPrice => "last_price",
            Self::CostBasis => "cost_basis",
            Self::CostBasisAssumedBase => "cost_basis_assumed_base",
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone, Default, PartialEq)]
#[serde(rename_all = "PascalCase")]
pub struct Purchase {
    // Optional ISO date string (e.g., 2024-01-15)
    pub date: Option<String>,
    /// Money and quantities are [`Decimal`], read and written as JSON numbers.
    #[serde(with = "rust_decimal::serde::float")]
    pub quantity: Decimal,
    #[serde(default, with = "rust_decimal::serde::float_option")]
    pub price: Option<Decimal>,
    #[serde(default, with = "rust_decimal::serde::float_option")]
    pub fees: Option<Decimal>,
    /// Historic close filled in for a missing price. Used for calculations,
    /// never serialized, so guesses are not saved back to the file.
    #[serde(skip)]
    pub estimated_price: Option<Decimal>,
}

impl Purchase {
    /// The recorded price, or the estimated close when none was recorded.
    pub fn effective_price(&self) -> Option<Decimal> {
        match self.price {
            Some(p) if p > Decimal::ZERO => Some(p),
            _ => self.estimated_price.or(self.price),
        }
    }

    /// The price to show to API clients: the recorded price, or `None` when
    /// [`Purchase::effective_price`] would fall back to an estimate.
    pub fn recorded_price(&self) -> Option<Decimal> {
        match self.price {
            Some(p) if p > Decimal::ZERO => Some(p),
            _ if self.estimated_price.is_some() => None,
            other => other,
        }
    }
}

/// Whether a ticker position has a usable market quote.
///
/// Defaults to [`PriceStatus::Live`] so deserialization does not mark every
/// holding unavailable before quotes are loaded. A ticker position still has
/// no market price until `last_spot` is positive; see
/// [`PortfolioPosition::has_market_price`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PriceStatus {
    #[default]
    Live,
    Unavailable,
    /// A quote exists, but it is in a foreign currency and no FX rate to the
    /// base currency could be loaded. Excluded from totals, never mixed in.
    FxUnavailable,
}

/// Yahoo FX symbol and scale needed to convert `quote_ccy` into `base`.
///
/// An empty symbol with a scale (e.g. base GBP, quote `GBp`) means "no FX
/// request, multiply by the scale".
///
/// Returns `None` when no conversion is needed (same currency, compared
/// case-insensitively after normalising minor units, or empty input). Otherwise
/// returns `("{BASE}{QUOTE}=X", scale)`; that symbol's price is QUOTE per 1 BASE,
/// so the position's rate is `scale / fx_price` base units per quote unit.
/// Yahoo minor units are normalised: `GBp`/`GBX` -> GBP, `ZAc` -> ZAR,
/// `ILA` -> ILS, each with scale 0.01.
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

/// Derived, never persisted.
#[derive(Debug, Clone, Default)]
pub struct PositionRuntime {
    /// Price (or FX rate) as-of older than the stale threshold.
    pub stale: bool,
    /// As-of of the FX rate used, when it came from the cache.
    pub fx_as_of: Option<String>,
    /// The excluded estimate uses a cache entry past max-age (or with the
    /// cache fallback disabled); its as-of date (or "unknown").
    pub estimate_assumed_as_of: Option<String>,
    /// The excluded cost-basis estimate converts a foreign purchase cost at
    /// the current FX rate (Finance N4).
    pub estimate_current_fx: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct PortfolioPosition {
    /// Stable id (`pos_<uuid>`). Optional in the file; derived deterministically
    /// from the position content when absent (see `derived_position_id`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) id: Option<String>,
    pub(crate) name: Option<String>,
    pub(crate) ticker: Option<String>,
    pub(crate) asset_class: String,
    #[serde(with = "rust_decimal::serde::float")]
    pub(crate) amount: Decimal,

    /// Optional recorded quote currency (e.g. `USD`). Only used to convert
    /// the cost basis of a position that has no price at all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) currency: Option<String>,

    // Not persisted. Derived flags (staleness, estimate assumptions).
    #[serde(skip_serializing, skip_deserializing)]
    pub(crate) runtime: PositionRuntime,

    #[serde(skip_serializing, skip_deserializing)]
    pub(crate) last_spot: Decimal,

    // Not persisted. Defaults to Live; ticker positions are unpriced until a quote lands.
    #[serde(skip_serializing, skip_deserializing)]
    pub(crate) price_status: PriceStatus,

    // Not persisted. Currency of `last_spot` as reported by Yahoo (None = unknown,
    // treated as the base currency).
    #[serde(skip_serializing, skip_deserializing)]
    pub(crate) price_currency: Option<String>,

    // Not persisted. Provider timestamp of `last_spot` (RFC 3339), if reported.
    #[serde(skip_serializing, skip_deserializing)]
    pub(crate) price_as_of: Option<String>,

    // Not persisted. Where `last_spot` came from; None when unpriced.
    #[serde(skip_serializing, skip_deserializing)]
    pub(crate) price_source: Option<crate::services::quotes::PriceSource>,

    // Not persisted. Whether the FX rate came from the last-known-price cache.
    #[serde(skip_serializing, skip_deserializing)]
    pub(crate) fx_from_cache: bool,

    // Not persisted. Estimated base value of an unpriced position (last
    // cached price at any age, else cost basis) and which basis was used.
    // Only used to size what is excluded from totals, never as a value.
    #[serde(skip_serializing, skip_deserializing)]
    pub(crate) excluded_estimate: Option<(Decimal, ExcludedBasis)>,

    // Not persisted. Base-currency units per 1 unit of `price_currency`.
    // None means no conversion (same currency or unknown).
    #[serde(skip_serializing, skip_deserializing)]
    pub(crate) fx_rate: Option<Decimal>,

    // Optional list of historical purchases to compute cost basis and PnL
    #[serde(default)]
    pub(crate) purchases: Vec<Purchase>,

    // Previous close used to compute daily variation
    #[serde(skip_serializing, skip_deserializing)]
    pub(crate) previous_close: Option<Decimal>,
}

/// A new stable position id: `pos_` + a time-ordered UUID v7 (encodes only creation time).
pub fn new_position_id() -> String {
    format!("pos_{}", uuid::Uuid::now_v7().simple())
}

/// Namespace for ids derived from position content (fixed, never change it).
const POSITION_ID_NAMESPACE: uuid::Uuid =
    uuid::Uuid::from_u128(0x7c1e_4a5b_9d2f_4e60_8b3a_1f0c_d5e2_9a47);

/// A deterministic id for a position that has no stored `Id`: `pos_` + a
/// UUID v5. Market positions are keyed by ticker and asset class only, so
/// renaming a position or adding a purchase keeps its id. Positions without a
/// ticker (cash, manual) have nothing better than name, asset class and the
/// first purchase (date and quantity). `occurrence` separates otherwise
/// identical positions. The same file always yields the same ids, so read-only
/// readers (MCP, API before the first save) stay stable across restarts.
/// Stored ids always win (see [`ensure_position_ids`]).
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

/// Give every position without an id a deterministic one (see
/// [`derived_position_id`]). Stored ids always win. Returns whether any changed.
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

/// [`ensure_position_ids`] on raw JSON objects, keeping every other field as is.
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
    /// Stable id, if the position has been written since ids were introduced.
    pub fn id(&self) -> Option<&str> {
        self.id.as_deref()
    }

    fn update_price(&mut self, last_spot: f64) {
        self.last_spot = dec(last_spot);
    }

    pub fn display_name(&self) -> &str {
        if let Some(name) = &self.name {
            name
        } else if let Some(ticker) = &self.ticker {
            ticker
        } else {
            "Unknown"
        }
    }

    pub fn asset_class(&self) -> &str {
        &self.asset_class
    }

    pub fn balance(&self) -> f64 {
        to_f64(self.balance_dec())
    }

    /// Market value in the base currency (see [`Self::balance`]).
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

    /// Value of the held quantity at `price`, in the base currency.
    ///
    /// `price` is in the quote currency and is converted with the current
    /// exchange rate.
    pub(crate) fn value_at(&self, price: Decimal) -> Decimal {
        price
            .saturating_mul(self.quantity_dec())
            .saturating_mul(self.fx_factor_dec())
    }

    /// The data-format amount: the sum of purchase quantities, or `Amount`
    /// without purchases (units for a ticker, the balance for cash, the value
    /// for a manual holding). See [`Self::quantity_dec`] for the quantity.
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

    /// Held quantity: the sum of purchase quantities, or `Amount` without
    /// purchases. A manual holding (no ticker, not cash) without purchases
    /// is one item valued at `Amount`, so its quantity is 1. Valuation never
    /// uses this for manual holdings: their value is always `Amount`.
    pub fn quantity_dec(&self) -> Decimal {
        if self.purchases.is_empty() && self.ticker.is_none() && !self.is_cash() {
            Decimal::ONE
        } else {
            self.amount_dec()
        }
    }

    pub fn ticker(&self) -> Option<&str> {
        self.ticker.as_deref()
    }

    /// Cash: no ticker and asset class "cash", compared case-insensitively.
    pub fn is_cash(&self) -> bool {
        self.ticker.is_none() && self.asset_class.eq_ignore_ascii_case("cash")
    }

    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    pub fn set_amount(&mut self, amount: f64) {
        self.amount = dec(amount);
    }

    /// Latest price in the quote currency ([`Self::price_currency`]), not converted.
    pub fn market_price(&self) -> f64 {
        to_f64(self.last_spot)
    }

    /// Currency of [`Self::market_price`] as reported by the quote, if known.
    pub fn price_currency(&self) -> Option<&str> {
        self.price_currency.as_deref()
    }

    /// When the provider says the current price was set (RFC 3339), if known.
    pub fn price_as_of(&self) -> Option<&str> {
        self.price_as_of.as_deref()
    }

    /// live | cache | fixture for a priced market position, None otherwise.
    /// Estimated base value while unpriced; see `excluded_estimate`.
    pub fn excluded_estimate(&self) -> Option<(Decimal, ExcludedBasis)> {
        self.excluded_estimate
    }

    pub fn price_source(&self) -> Option<crate::services::quotes::PriceSource> {
        self.price_source
    }

    /// The price or FX rate is older than the stale threshold (see
    /// [`mark_stale`]). Coming from the cache alone is not stale.
    pub fn is_stale(&self) -> bool {
        self.runtime.stale
    }

    /// As-of date of an assumed (expired-cache) excluded estimate.
    pub fn estimate_assumed_as_of(&self) -> Option<&str> {
        self.runtime.estimate_assumed_as_of.as_deref()
    }

    /// Base-currency units per 1 unit of the quote currency, if a conversion applies.
    pub fn fx_rate(&self) -> Option<f64> {
        self.fx_rate.map(to_f64)
    }

    /// True when purchase costs can be expressed in the base currency: no
    /// ticker (entered in base), or a known quote currency with a usable FX
    /// rate (a live quote without a currency counts as base). Without it
    /// [`Self::total_invested`] is `None` rather than a
    /// foreign amount labelled as base currency.
    pub fn invested_fx_known(&self) -> bool {
        self.ticker.is_none()
            || (self.price_status != PriceStatus::FxUnavailable
                && (self.price_currency.is_some() || self.has_market_price()))
    }

    /// True when the cost basis is converted with today's FX rate (a foreign
    /// quote currency), not the rate on the purchase date.
    pub fn cost_basis_at_current_fx(&self) -> bool {
        (self.fx_rate.is_some() && self.total_invested_dec().is_some())
            || self.runtime.estimate_current_fx
    }

    /// [`Self::fx_rate`], or 1 when no conversion applies.
    pub fn fx_factor_dec(&self) -> Decimal {
        self.fx_rate.unwrap_or(Decimal::ONE)
    }

    pub fn price_status(&self) -> PriceStatus {
        self.price_status
    }

    /// True for ticker-less holdings, and for ticker holdings only when a live
    /// quote produced a positive price.
    /// True when a quote arrived for this ticker, even if its FX rate did
    /// not: the native price (in [`Self::price_currency`]) is known, only
    /// base-currency values are not.
    pub fn has_native_price(&self) -> bool {
        self.ticker.is_some()
            && matches!(
                self.price_status,
                PriceStatus::Live | PriceStatus::FxUnavailable
            )
            && self.last_spot > Decimal::ZERO
    }

    /// Day change in the quote currency; unlike
    /// [`Self::daily_variation_percent`] also known without an FX rate.
    pub fn native_daily_variation_percent(&self) -> Option<f64> {
        if !self.has_native_price() {
            return None;
        }
        percent_change(self.last_spot, self.previous_close?).map(to_f64)
    }

    pub fn has_market_price(&self) -> bool {
        if self.ticker.is_none() {
            return true;
        }
        self.price_status == PriceStatus::Live && self.last_spot > Decimal::ZERO
    }

    /// Market value in the base currency.
    pub fn market_value(&self) -> f64 {
        self.balance()
    }

    /// Average purchase cost per unit in the quote currency (shown next to
    /// [`Self::market_price`]).
    pub fn average_cost(&self) -> Option<f64> {
        self.average_cost_dec().map(to_f64)
    }

    /// True when there are purchases and every buy (positive quantity) has a
    /// positive recorded or estimated price. Without that, cost basis and PnL
    /// are unknown rather than partial.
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

    /// [`Self::average_cost`] as a [`Decimal`]: buy cost (incl. fees) over
    /// bought quantity. Sells (negative quantities) leave it unchanged.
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

    /// Total invested amount in the base currency.
    ///
    /// Purchase prices are interpreted as quote-currency prices (as filled from
    /// Yahoo history) and converted at the CURRENT FX rate. This is an
    /// approximation: it ignores FX moves since purchase.
    pub fn total_invested(&self) -> Option<f64> {
        self.total_invested_dec().map(to_f64)
    }

    /// [`Self::total_invested`] as a [`Decimal`]: cost basis of the held
    /// quantity, with sells taken out at average cost. `None` when any buy
    /// lacks a price (see [`Self::has_complete_cost_basis`]).
    pub fn total_invested_dec(&self) -> Option<Decimal> {
        if !self.invested_fx_known() {
            return None;
        }
        let invested = self.value_at(self.average_cost_dec()?);
        (invested > Decimal::ZERO).then_some(invested)
    }

    pub fn pnl(&self) -> Option<f64> {
        self.pnl_dec().map(to_f64)
    }

    /// [`Self::pnl`] as a [`Decimal`].
    pub fn pnl_dec(&self) -> Option<Decimal> {
        if !self.has_market_price() {
            return None;
        }
        let invested = self.total_invested_dec()?;
        Some(self.balance_dec().saturating_sub(invested))
    }

    pub fn historic_variation_percent(&self) -> Option<f64> {
        if !self.has_market_price() {
            return None;
        }
        percent_change(self.balance_dec(), self.total_invested_dec()?).map(to_f64)
    }

    /// Base-currency value at the previous close (current quantity and FX
    /// rate), or the current value when no daily change is known.
    pub fn previous_day_value_dec(&self) -> Decimal {
        let value = self.balance_dec();
        match (self.daily_variation_percent(), self.previous_close) {
            (Some(_), Some(prev)) => {
                div(value.saturating_mul(prev), self.last_spot).unwrap_or(value)
            }
            _ => value,
        }
    }

    /// Base-currency change since the previous close, if a daily change is known.
    pub fn day_pnl_dec(&self) -> Option<Decimal> {
        self.daily_variation_percent()?;
        let previous = self.previous_day_value_dec();
        Some(self.balance_dec().saturating_sub(previous))
    }

    pub fn daily_variation_percent(&self) -> Option<f64> {
        if !self.has_market_price() {
            return None;
        }
        percent_change(self.last_spot, self.previous_close?).map(to_f64)
    }

    pub fn purchases(&self) -> &[Purchase] {
        &self.purchases
    }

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

pub fn positions_from_str(data: &str) -> Result<Vec<PortfolioPosition>> {
    serde_json::from_str::<Vec<PortfolioPosition>>(data)
        .wrap_err("failed to parse portfolio JSON - data is not well-formatted")
}

/// Calendar date of a bar timestamp in the exchange's time zone.
fn exchange_date(response: &yahoo::YResponse, timestamp: i64) -> Option<NaiveDate> {
    let offset = response.metadata().map_or(0, |m| i64::from(m.gmtoffset));
    Some(DateTime::from_timestamp(timestamp + offset, 0)?.date_naive())
}

/// Previous close from a multi-day daily chart, as seen at `now`: the newest
/// bar with a positive close dated before today (exchange time).
///
/// `quotes()` drops all-null bars, so taking the second-to-last bar skipped a
/// day whenever today's bar was still empty. Dating the bars avoids that and
/// also works before today's bar exists. Meta `chartPreviousClose` is not
/// used: it is the close before the chart range start, not before today.
/// `None` when no bar precedes today.
fn previous_close_at(response: &yahoo::YResponse, now: DateTime<Utc>) -> Option<f64> {
    let today = exchange_date(response, now.timestamp())?;
    let quotes = response.quotes().ok()?;
    quotes
        .iter()
        .rev()
        .find(|q| positive_finite(q.close) && exchange_date(response, q.timestamp) < Some(today))
        .map(|q| q.close)
}

/// The years that [`parse_purchase_date`] accepts.
const VALID_PURCHASE_YEARS: std::ops::RangeInclusive<i32> = 1800..=2999;

/// Parse the date of a purchase and return midnight UTC on that day.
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

/// `[from, to]` as `time` timestamps for the Yahoo client.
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

/// Latest price and its unix timestamp from a Yahoo chart response.
///
/// The bar candidate is the newest bar with a positive close. `quotes()`
/// already drops bars whose fields are all null; a wholly missing OHLCV array
/// makes it fail, which counts as "no bars", not as a failed fetch.
///
/// Thin venues often publish today's trade only in `meta.regularMarketPrice`
/// while the newest daily bar is still null. That meta price wins when there
/// is no bar, or when its `regularMarketTime` is newer than the bar.
///
/// Staleness is not decided here: [`mark_stale`] applies the age threshold.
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

/// The [`Quote`] for an already fetched chart response.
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

/// Remember a successful fetch under `key`, or fall back to the value
/// remembered for it when the fetch failed.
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

/// [`Quote`] from a latest-quotes fetch (or the last good response).
fn latest_from(
    symbol: &str,
    fetched: Result<yahoo::YResponse, yahoo::YahooError>,
) -> Result<Quote, QuoteError> {
    let response = remember_or_recall(&QUOTE_CACHE, symbol.to_string(), fetched.map(Arc::new))
        .map_err(|e| QuoteError::Provider(e.to_string()))?;
    quote_from_response(symbol, &response)
}

/// Previous close (as seen at `now`) from a 7-day history fetch, or the
/// last good one when the fetch failed. A fetched chart without a previous
/// close is an error, not a cache fallback.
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

/// Return the cached price history of a range if its prices are final.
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

/// A `[from, to]` history fetched at `now`, or the last good one for the same
/// range.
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

/// Daily bars of a history, dated in the exchange's local time zone.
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
            let date = exchange_date(&resp, q.timestamp)?;
            Some(DailyBar {
                date,
                close: q.close,
            })
        })
        .collect())
}

/// Short name of the first search hit, or the last good one when the search
/// failed. A search without hits is `None`, not a cache fallback.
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

/// Apply a quote lookup to `position` without dropping it.
///
/// `Some(close)` with `close > 0` marks the position [`PriceStatus::Live`].
/// `None` (lookup failed, or the quote had no usable close) sets `last_spot`
/// to 0 and [`PriceStatus::Unavailable`]. Every other field is left unchanged.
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

/// Refresh `position` with the latest quote and return the updated position.
///
/// A failed quote lookup, a quote with no usable close, or a failed name
/// lookup does not drop the position. Name lookup failure leaves `name` unset
/// ([`PortfolioPosition::display_name`] falls back to the ticker). The `Err`
/// variant is retained for unexpected failures; quote and name failures return `Ok`.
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

/// Estimate the price of a purchase that has a date but no recorded price.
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

/// [`handle_position`] with an explicit [`QuoteProvider`]. Never drops the position.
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
        // basis sizes an excluded position (Finance N1/N3). Sells get one too,
        // so their proceeds are known to performance (Finance retest N1).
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

/// Default stale threshold: covers a weekend plus a holiday.
pub const DEFAULT_STALE_AFTER_DAYS: i64 = 3;

fn older_than(ts: Option<&str>, now: chrono::DateTime<chrono::Utc>, days: i64) -> bool {
    ts.and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
        .is_some_and(|t| now - t.with_timezone(&chrono::Utc) > chrono::Duration::days(days))
}

/// Set each position's stale flag: a native price whose as-of (or a cached FX
/// rate whose as-of) is more than `days` old. Unknown as-of is not stale.
pub fn mark_stale(portfolio: &mut crate::portfolio::Portfolio, days: i64) {
    mark_stale_at(portfolio, days, Utc::now());
}

/// [`mark_stale`] against an explicit clock.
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
        // Value counts all 3 units; a partial cost basis would overstate PnL.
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

    /// Thu, Fri and Mon bars at 07:00 UTC; the meta trade is Mon 17:55 UTC.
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

    /// Mon 2026-10-20 .. Mon 2026-10-26 at 07:00 UTC; today's close is `today`.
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

        // Same range: the cached history; another range: no fallback.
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

        // A recorded name is kept; no previous close or name in the fixture.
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
}
