//! The calculations behind the MCP tools.
//!
//! All functions work on a [`Portfolio`] whose prices are already loaded. They
//! do not read files or use the network.

use super::dto::*;
use crate::money::{dec, div, percent_of, saturating_sum, to_f64, Decimal};
use crate::policy::{is_same_asset_class, Policy};
use crate::portfolio::Portfolio;
use crate::position::{
    fx_symbol, parse_purchase_date, ExcludedBasis, PortfolioPosition, PriceStatus,
};
use serde_json::json;
use std::collections::HashMap;

const DEFAULT_TOLERANCE: f64 = 5.0;

fn pid(p: &PortfolioPosition) -> String {
    p.id().unwrap_or_default().to_string()
}

/// Returns the kind of a position: `cash`, `market` or `manual`.
pub fn kind(p: &PortfolioPosition) -> &'static str {
    if p.is_cash() {
        "cash"
    } else if p.ticker().is_some() {
        "market"
    } else {
        "manual"
    }
}

fn price_status(p: &PortfolioPosition) -> &'static str {
    match kind(p) {
        "cash" => "cash",
        "manual" => "manual",
        _ => match p.price_status() {
            PriceStatus::Live if p.has_market_price() && p.is_stale() => "stale",
            PriceStatus::Live
                if p.has_market_price()
                    && p.price_source() == Some(crate::services::quotes::PriceSource::Cache) =>
            {
                "cache"
            }
            PriceStatus::Live if p.has_market_price() => "live",
            PriceStatus::FxUnavailable if p.has_native_price() => "fx_unavailable",
            _ => "unavailable",
        },
    }
}

/// Returns where the price of a position came from.
///
/// This is `live`, `cache` or `fixture`, or `none` if there is no price.
pub fn price_source(p: &PortfolioPosition) -> &'static str {
    match p.price_source() {
        // Wherever a native price is shown, also without an FX rate.
        Some(src) if kind(p) == "market" && p.has_native_price() => src.as_str(),
        _ => "none",
    }
}

/// Returns the time of the oldest price and the ids of all positions whose price
/// or exchange rate is too old.
pub fn price_freshness(portfolio: &Portfolio) -> (Option<String>, Vec<String>) {
    let priced: Vec<_> = portfolio
        .positions
        .iter()
        .filter(|p| kind(p) == "market" && value_base(p).is_some())
        .collect();
    let oldest = priced
        .iter()
        .filter_map(|p| {
            let t = p.price_as_of()?;
            chrono::DateTime::parse_from_rfc3339(t)
                .ok()
                .map(|d| (d.with_timezone(&chrono::Utc), t.to_string()))
        })
        .min_by_key(|(d, _)| *d)
        .map(|(_, t)| t);
    let stale = priced
        .iter()
        .filter(|p| p.is_stale())
        .map(|p| pid(p))
        .collect();
    (oldest, stale)
}

/// Returns `partial` if `complete` is `false`, `stale` if `has_stale` is `true`,
/// and `complete` otherwise.
pub fn data_status(complete: bool, has_stale: bool) -> &'static str {
    if !complete {
        "partial"
    } else if has_stale {
        "stale"
    } else {
        "complete"
    }
}

/// Returns the value of a position in the base currency.
///
/// Returns `None` if the price or the exchange rate is not known.
pub fn value_base(p: &PortfolioPosition) -> Option<Decimal> {
    if p.ticker().is_some() && !p.has_market_price() {
        None
    } else {
        Some(p.balance_dec())
    }
}

fn total_known(positions: &[&PortfolioPosition]) -> Decimal {
    saturating_sum(positions.iter().filter_map(|p| value_base(p)))
}

/// The profit or loss of a whole portfolio, in the base currency.
///
/// Cash is not included. A total covers only positions where the amount is
/// known, and is `None` if there are none.
pub struct PortfolioPnl {
    /// Whether a position is missing from one of the totals.
    pub partial: bool,
    /// The purchase cost.
    pub invested: Option<Decimal>,
    /// The unrealized profit or loss.
    pub unrealized_pnl: Option<Decimal>,
    /// The unrealized profit or loss in percent of `invested`.
    pub unrealized_pnl_percent: Option<Decimal>,
    /// The change of all market positions since the previous close.
    pub day_pnl: Option<Decimal>,
}

/// Adds up the known amounts, and sets `partial` if any amount is not known.
///
/// Returns `None` if no amount is known, unless `scope` is empty.
fn sum_known(
    scope: &[&PortfolioPosition],
    partial: &mut bool,
    part: impl Fn(&PortfolioPosition) -> Option<Decimal>,
) -> Option<Decimal> {
    let parts: Vec<Option<Decimal>> = scope.iter().map(|p| part(p)).collect();
    *partial |= parts.iter().any(Option::is_none);
    let known: Vec<Decimal> = parts.into_iter().flatten().collect();
    (!known.is_empty() || scope.is_empty()).then(|| saturating_sum(known))
}

/// Calculates the profit or loss of a whole portfolio.
pub fn portfolio_pnl(portfolio: &Portfolio) -> PortfolioPnl {
    let costed: Vec<&PortfolioPosition> = portfolio
        .positions
        .iter()
        .filter(|p| !p.is_cash())
        .collect();
    let market: Vec<&PortfolioPosition> = costed
        .iter()
        .copied()
        .filter(|p| kind(p) == "market")
        .collect();
    let mut partial = false;
    // Value and cost basis are both needed, so invested and PnL always cover
    // the same positions.
    let valued = |p: &PortfolioPosition| value_base(p).is_some();
    let invested = sum_known(&costed, &mut partial, |p| {
        p.total_invested_dec().filter(|_| valued(p))
    });
    let unrealized_pnl = sum_known(&costed, &mut partial, |p| p.pnl_dec().filter(|_| valued(p)));
    let day_pnl = sum_known(&market, &mut partial, |p| {
        let d = dec(p.daily_variation_percent()?);
        let value = value_base(p)?;
        let previous = Decimal::ONE_HUNDRED.saturating_add(d);
        div(value.saturating_mul(d), previous)
    });
    let unrealized_pnl_percent = match (unrealized_pnl, invested) {
        (Some(pnl), Some(inv)) => percent_of(pnl, inv),
        _ => None,
    };
    PortfolioPnl {
        partial,
        invested,
        unrealized_pnl,
        unrealized_pnl_percent,
        day_pnl,
    }
}

/// Returns the positions for the `get_positions` tool, the total value and the
/// value of all cash.
///
/// `base` is the base currency. `include_manual` and `asset_class` filter the
/// rows, but not the totals.
pub fn position_rows(
    portfolio: &Portfolio,
    base: &str,
    include_manual: bool,
    asset_class: Option<&str>,
    sort: SortBy,
) -> (Vec<PositionRow>, f64, f64) {
    let all: Vec<&PortfolioPosition> = portfolio.positions.iter().collect();
    // Weights use the unrounded sum. Reported totals are the sum of the
    // rounded per-position values, so they match `valueBase` to the cent.
    let total = total_known(&all);
    // Weights against a partial total mislead (every share is overstated),
    // so they are null whenever any position lacks a base value.
    let complete = all.iter().all(|p| value_base(p).is_some());
    let reported_total = sum_money(all.iter().filter_map(|p| value_base(p).map(money)));
    let reported_cash = sum_money(
        all.iter()
            .filter(|p| p.is_cash())
            .filter_map(|p| value_base(p).map(money)),
    );
    let mut rows: Vec<PositionRow> = all
        .iter()
        .filter(|p| include_manual || kind(p) != "manual")
        .filter(|p| asset_class.is_none_or(|c| is_same_asset_class(p.asset_class(), c)))
        .map(|p| {
            let value = value_base(p);
            let market = kind(p) == "market";
            // Cost basis for market and manual rows, so the rows add up to
            // the portfolio totals. Cash has none.
            let costed = !p.is_cash();
            let invested = p.total_invested_dec().filter(|_| costed);
            let pnl = p.pnl_dec().filter(|_| costed);
            PositionRow {
                id: pid(p),
                name: p.display_name().to_string(),
                ticker: p.ticker().map(String::from),
                isin: None,
                asset_class: p.asset_class().to_string(),
                kind: kind(p).to_string(),
                quantity: qty(p.quantity_dec()),
                // The native quote stays even without FX. Only base values
                // are null then.
                price: (market && p.has_native_price())
                    .then(|| to_f64(dec(p.market_price()).round_dp(6))),
                price_currency: if market {
                    p.price_currency().map(String::from)
                } else {
                    None
                },
                price_as_of: (market && p.has_native_price())
                    .then(|| p.price_as_of().map(String::from))
                    .flatten(),
                currency: if market {
                    p.price_currency().map(String::from)
                } else {
                    Some(base.to_string())
                },
                is_stale: market && p.has_native_price() && p.is_stale(),
                price_source: price_source(p).to_string(),
                fx_rate: if market { p.fx_rate() } else { None },
                price_status: price_status(p).to_string(),
                value_base: value.map(money),
                weight_percent: value
                    .filter(|_| complete)
                    .and_then(|v| percent_of(v, total))
                    .map(pct),
                average_cost: if costed {
                    p.average_cost_dec().map(|d| to_f64(d.round_dp(6)))
                } else {
                    None
                },
                invested: invested.map(money),
                unrealized_pnl: pnl.map(money),
                unrealized_pnl_percent: if pnl.is_some() {
                    p.historic_variation_percent().map(|v| pct(dec(v)))
                } else {
                    None
                },
                day_change_percent: if market && p.has_native_price() {
                    p.native_daily_variation_percent().map(|v| pct(dec(v)))
                } else {
                    None
                },
                purchases_count: p.purchases().len(),
            }
        })
        .collect();
    let key = |r: &PositionRow| r.value_base.unwrap_or(f64::NEG_INFINITY);
    match sort {
        // Ties (and all unpriced rows) by name: the same order as get_context.
        SortBy::Value => {
            rows.sort_by(|a, b| key(b).total_cmp(&key(a)).then_with(|| a.name.cmp(&b.name)));
        }
        SortBy::Name => rows.sort_by_key(|r| r.name.to_lowercase()),
        SortBy::Pnl => rows.sort_by(|a, b| {
            b.unrealized_pnl
                .unwrap_or(f64::NEG_INFINITY)
                .total_cmp(&a.unrealized_pnl.unwrap_or(f64::NEG_INFINITY))
        }),
        SortBy::DayChange => rows.sort_by(|a, b| {
            b.day_change_percent
                .unwrap_or(f64::NEG_INFINITY)
                .total_cmp(&a.day_change_percent.unwrap_or(f64::NEG_INFINITY))
        }),
    }
    (rows, reported_total, reported_cash)
}

/// Returns a finding for each problem with the data, such as a missing price.
pub fn data_quality(portfolio: &Portfolio) -> Vec<Finding> {
    let mut out = Vec::new();
    let (oldest, stale) = price_freshness(portfolio);
    if !stale.is_empty() {
        out.push(
            Finding::new(
                "stale_prices",
                Severity::Warning,
                Category::DataQuality,
                format!(
                    "{} position(s) have prices or FX rates older than the stale threshold (oldest as of {}); values are not current.",
                    stale.len(),
                    oldest.as_deref().unwrap_or("unknown")
                ),
            )
            .detail(json!({ "stalePositions": stale, "priceAsOf": oldest })),
        );
    }
    let mut tickers: HashMap<String, Vec<String>> = HashMap::new();
    for p in &portfolio.positions {
        let id = p.id();
        match kind(p) {
            "market" => {
                let ticker = p.ticker().unwrap_or_default();
                tickers
                    .entry(ticker.to_uppercase())
                    .or_default()
                    .push(pid(p));
                match p.price_status() {
                    PriceStatus::FxUnavailable => out.push(
                        Finding::new(
                            "fx_unavailable",
                            Severity::Warning,
                            Category::DataQuality,
                            format!(
                                "No FX rate for {ticker} ({}); value and invested are null and excluded from totals.",
                                p.price_currency().unwrap_or("?").to_uppercase()
                            ),
                        )
                        .position(id)
                        .class(p.asset_class())
                        .detail(json!({ "priceCurrency": p.price_currency() })),
                    ),
                    _ if !p.has_market_price() => out.push(
                        Finding::new(
                            "no_live_price",
                            Severity::Warning,
                            Category::DataQuality,
                            if p.has_complete_cost_basis() {
                                format!("No live price for {ticker}; excluded from totals.")
                            } else {
                                format!("No live price for {ticker}; excluded from totals. Purchase prices estimated from quote history are unknown too.")
                            },
                        )
                        .position(id)
                        .class(p.asset_class()),
                    ),
                    _ => {}
                }
                // Without any quote the gap comes from the missing quote
                // (reported above), not from the user's purchase records.
                if !p.has_complete_cost_basis() && p.price_currency().is_some() {
                    out.push(
                        Finding::new(
                            "missing_cost_basis",
                            Severity::Info,
                            Category::DataQuality,
                            format!("{ticker} has no complete cost basis; PnL is unknown."),
                        )
                        .position(id)
                        .class(p.asset_class()),
                    );
                }
            }
            "manual" => {
                out.push(
                    Finding::new(
                        "missing_ticker",
                        Severity::Info,
                        Category::DataQuality,
                        format!("{} has no ticker and is valued manually.", p.display_name()),
                    )
                    .position(id)
                    .class(p.asset_class()),
                );
                // Same rule as the CLI balances warning: a manual holding
                // counts towards invested/PnL only with priced purchases.
                if !p.has_complete_cost_basis() && p.amount() > 0.0 {
                    out.push(
                        Finding::new(
                            "missing_cost_basis",
                            Severity::Info,
                            Category::DataQuality,
                            format!(
                                "{} has no complete cost basis; it is left out of invested and PnL.",
                                p.display_name()
                            ),
                        )
                        .position(id)
                        .class(p.asset_class()),
                    );
                }
            }
            _ => {}
        }
    }
    if portfolio
        .positions
        .iter()
        .any(PortfolioPosition::cost_basis_at_current_fx)
    {
        let estimates: Vec<&str> = portfolio
            .positions
            .iter()
            .filter(|p| p.runtime.estimate_current_fx)
            .filter_map(|p| p.id())
            .collect();
        out.push(
            Finding::new(
                "cost_basis_current_fx",
                Severity::Info,
                Category::DataQuality,
                "Invested and PnL of foreign-currency positions (and the cost-basis estimate of excluded ones) convert purchase costs at the current FX rate, not the rate on the purchase date.".to_string(),
            )
            .detail(json!({ "estimatePositionIds": estimates })),
        );
    }
    let mut dups: Vec<_> = tickers
        .into_iter()
        .filter(|(_, ids)| ids.len() > 1)
        .collect();
    dups.sort();
    for (ticker, ids) in dups {
        out.push(
            Finding::new(
                "duplicate_ticker",
                Severity::Warning,
                Category::DataQuality,
                format!("Ticker {ticker} appears in {} positions.", ids.len()),
            )
            .detail(json!({ "ticker": ticker, "positionIds": ids })),
        );
    }
    out
}

/// Returns the prices and exchange rates that are missing.
///
/// The portfolio is complete if
/// [`affected_positions`](DataQuality::affected_positions) is empty.
pub fn data_quality_summary(portfolio: &Portfolio, base: &str) -> DataQuality {
    let mut dq = DataQuality::default();
    for p in portfolio
        .positions
        .iter()
        .filter(|p| value_base(p).is_none())
    {
        let ticker = p.ticker().unwrap_or_default().to_string();
        if matches!(p.price_status(), PriceStatus::FxUnavailable) {
            let from = p.price_currency().unwrap_or("?").to_uppercase();
            let pair = format!("{from}/{}", base.to_uppercase());
            if !dq.missing_fx.contains(&pair) {
                dq.missing_fx.push(pair);
            }
        } else if !dq.missing_prices.contains(&ticker) {
            dq.missing_prices.push(ticker);
        }
        dq.affected_positions.push(pid(p));
        let class = p.asset_class().to_string();
        if !dq
            .affected_classes
            .iter()
            .any(|c| is_same_asset_class(c, &class))
        {
            dq.affected_classes.push(class);
        }
    }
    dq
}

/// Returns how many market positions have a current price.
///
/// - `connected`: All of them, or there are no market positions.
/// - `partial`: Some of them, or an exchange rate is missing.
/// - `offline`: None of them. Prices from the cache do not count.
/// - `fixture`: The prices come from a fixture.
pub fn network_status(portfolio: &Portfolio) -> &'static str {
    if portfolio.quotes_fixture {
        return "fixture";
    }
    let market: Vec<_> = portfolio
        .positions
        .iter()
        .filter(|p| kind(p) == "market")
        .collect();
    let fresh_quote = |p: &&&PortfolioPosition| {
        matches!(
            p.price_status(),
            PriceStatus::Live | PriceStatus::FxUnavailable
        ) && p.price_source() != Some(crate::services::quotes::PriceSource::Cache)
    };
    let quoted = market.iter().filter(fresh_quote).count();
    let complete = market
        .iter()
        .filter(fresh_quote)
        .filter(|p| value_base(p).is_some() && !p.is_stale())
        .count();
    if complete == market.len() {
        "connected"
    } else if quoted == 0 {
        "offline"
    } else {
        "partial"
    }
}

/// Returns the finding for a portfolio without a policy.
pub fn no_policy_finding() -> Finding {
    Finding::new(
        "no_policy",
        Severity::Warning,
        Category::Policy,
        "No investment policy is loaded; targets and constraints are unknown.".to_string(),
    )
}

/// How many times its last price a position may be worth at most.
///
/// A policy check uses this for a position that has a recent price but no
/// exchange rate. An old price or the purchase cost says nothing about the
/// largest possible value.
pub const PLAUSIBLE_PRICE_FACTOR: f64 = 2.0;

/// Returns the largest plausible value of a position without a value, or `None`
/// if there is no limit.
fn excluded_max(p: &PortfolioPosition) -> Option<Decimal> {
    match p.excluded_estimate() {
        Some((v, ExcludedBasis::LastPrice)) if p.estimate_assumed_as_of().is_none() => {
            Some(v.saturating_mul(dec(PLAUSIBLE_PRICE_FACTOR)))
        }
        _ => None,
    }
}

/// Adds up the largest plausible values. Returns `None` if one of them has no
/// limit.
fn sum_max<'a>(it: impl Iterator<Item = &'a &'a PortfolioPosition>) -> Option<Decimal> {
    it.map(|p| excluded_max(p))
        .collect::<Option<Vec<_>>>()
        .map(saturating_sum)
}

/// Returns the smallest and the largest possible share of an asset class or
/// position in percent, if some values are not known.
///
/// `priced` is its known value and `total` the known value of the portfolio.
/// `own` and `other` describe the positions without a value, inside and outside
/// of it. The first part tells whether there are any. The second part is the
/// most they can be worth, or `None` if there is no limit.
pub fn share_range(
    priced: Decimal,
    total: Decimal,
    own: (bool, Option<Decimal>),
    other: (bool, Option<Decimal>),
) -> (f64, f64) {
    let min = match other {
        (false, _) => percent_of(priced, total),
        (true, Some(m)) => percent_of(priced, total.saturating_add(m)),
        (true, None) => Some(Decimal::ZERO),
    }
    .map_or(0.0, pct);
    let max = match own {
        (false, _) => percent_of(priced, total),
        (true, Some(m)) => percent_of(priced.saturating_add(m), total.saturating_add(m)),
        (true, None) => Some(dec(100.0)),
    }
    .map_or(100.0, pct);
    (min, max)
}

/// The share of each asset class.
pub struct Allocation {
    /// The exact value of all positions where it is known.
    pub total: Decimal,
    /// The sum of the rounded values, as shown to the user.
    pub reported_total: f64,
    /// Whether the value of every included position is known.
    pub complete: bool,
    /// Whether the positions without a value are too small to matter.
    ///
    /// The checks then treat the allocation as if it were complete.
    pub immaterial: bool,
    /// The estimated share that is compared with
    /// [`PolicyOptions::possible_breach_min_share`].
    ///
    /// Estimates from purchase costs are multiplied by
    /// [`PolicyOptions::gain_factor`]. `None` if there is no estimate or
    /// factor.
    pub materiality_share: Option<f64>,
    /// The factors that were used, by asset class.
    pub gain_factors: std::collections::BTreeMap<String, f64>,
    /// The asset classes, largest value first.
    pub classes: Vec<ClassAllocation>,
    /// Asset classes that have no target.
    pub untargeted: Vec<String>,
    /// Asset classes with a target that are not in the portfolio.
    pub missing: Vec<String>,
    /// The ids of all positions whose value is not known.
    pub excluded_positions: Vec<String>,
    /// The estimated share of those positions in percent.
    pub excluded_value_share: Option<f64>,
    /// What the estimate uses. See [`ExcludedBasis::as_str`].
    pub excluded_value_basis: Option<&'static str>,
    /// The most that those positions can be worth, or `None` if there is no
    /// limit.
    pub excluded_max: Option<Decimal>,
}

/// Calculates the share of each asset class with the default [`PolicyOptions`].
///
/// The targets come from `policy`. `include_cash` and `include_manual` select
/// which positions count.
pub fn allocation(
    portfolio: &Portfolio,
    policy: Option<&Policy>,
    include_cash: bool,
    include_manual: bool,
) -> Allocation {
    allocation_with(
        portfolio,
        policy,
        include_cash,
        include_manual,
        &PolicyOptions::default(),
    )
}

/// Calculates the share of each asset class.
///
/// This works like [`allocation`]. `opts` decides when positions without a
/// value are too small to matter.
pub fn allocation_with(
    portfolio: &Portfolio,
    policy: Option<&Policy>,
    include_cash: bool,
    include_manual: bool,
    opts: &PolicyOptions,
) -> Allocation {
    let min_share = opts.possible_breach_min_share;
    let included: Vec<&PortfolioPosition> = portfolio
        .positions
        .iter()
        .filter(|p| include_cash || !p.is_cash())
        .filter(|p| include_manual || kind(p) != "manual")
        .collect();
    let total = total_known(&included);
    let complete = included.iter().all(|p| value_base(p).is_some());
    let excluded: Vec<&PortfolioPosition> = included
        .iter()
        .copied()
        .filter(|p| value_base(p).is_none())
        .collect();
    let excluded_max_all = sum_max(excluded.iter());
    let estimates: Option<Vec<(Decimal, ExcludedBasis)>> =
        excluded.iter().map(|p| p.excluded_estimate()).collect();
    let (excluded_value_share, excluded_value_basis) = match estimates {
        _ if excluded.is_empty() => (Some(0.0), None),
        None => (None, None),
        Some(est) => {
            let e = saturating_sum(est.iter().map(|(v, _)| *v));
            let basis = if est
                .iter()
                .any(|(_, b)| *b == ExcludedBasis::CostBasisAssumedBase)
            {
                ExcludedBasis::CostBasisAssumedBase
            } else if est.iter().any(|(_, b)| *b == ExcludedBasis::CostBasis) {
                ExcludedBasis::CostBasis
            } else {
                ExcludedBasis::LastPrice
            };
            (
                Some(pct(
                    percent_of(e, total.saturating_add(e)).unwrap_or(Decimal::ZERO)
                )),
                Some(basis.as_str()),
            )
        }
    };
    // Plausible-gain factors: 1 for a last price, the class factor
    // for a cost basis. `None` when one has no estimate or no factor.
    let mut gain_factors: std::collections::BTreeMap<String, f64> = Default::default();
    let weighted: Option<Decimal> = excluded
        .iter()
        .map(|p| {
            let (v, basis) = p.excluded_estimate()?;
            let f = if basis == ExcludedBasis::LastPrice {
                1.0
            } else {
                let f = opts.gain_factor(p.asset_class())?;
                gain_factors.insert(p.asset_class().to_string(), f);
                f
            };
            Some(v.saturating_mul(dec(f)))
        })
        .collect::<Option<Vec<_>>>()
        .map(saturating_sum);
    let estimates = excluded.iter().filter_map(|p| p.excluded_estimate());
    let with_excluded = total.saturating_add(saturating_sum(estimates.map(|(v, _)| v)));
    let materiality_share =
        weighted.map(|w| pct(percent_of(w, with_excluded).unwrap_or(Decimal::ZERO)));
    let immaterial = !complete && materiality_share.is_some_and(|v| v < min_share);
    // Group case-insensitively, keeping the first spelling seen. A class with
    // any unpriced position has an unknown value (never a partial sum or 0).
    let mut order: Vec<String> = Vec::new();
    let mut values: HashMap<String, (String, Option<Decimal>)> = HashMap::new();
    let mut priced: HashMap<String, Decimal> = HashMap::new();
    // Running sum of money(value) per class. Reported class value is round2 of this.
    let mut rounded_sums: HashMap<String, f64> = HashMap::new();
    for p in &included {
        let key = p.asset_class().to_lowercase();
        if !values.contains_key(&key) {
            order.push(key.clone());
        }
        let entry = values
            .entry(key.clone())
            .or_insert_with(|| (p.asset_class().to_string(), Some(Decimal::ZERO)));
        entry.1 = match (entry.1, value_base(p)) {
            (Some(sum), Some(v)) => Some(sum.saturating_add(v)),
            // Immaterial exclusions: the class is its priced part.
            (Some(sum), None) if immaterial => Some(sum),
            _ => None,
        };
        if let Some(v) = value_base(p) {
            *rounded_sums.entry(key.clone()).or_default() += money(v);
        }
        let class_priced = priced.entry(key).or_default();
        *class_priced = class_priced.saturating_add(value_base(p).unwrap_or(Decimal::ZERO));
    }
    let range = |key: &str| -> Option<(f64, f64)> {
        if complete || immaterial {
            return None;
        }
        let own: Vec<&PortfolioPosition> = excluded
            .iter()
            .copied()
            .filter(|p| p.asset_class().to_lowercase() == key)
            .collect();
        let other: Vec<&PortfolioPosition> = excluded
            .iter()
            .copied()
            .filter(|p| p.asset_class().to_lowercase() != key)
            .collect();
        Some(share_range(
            priced.get(key).copied().unwrap_or(Decimal::ZERO),
            total,
            (!own.is_empty(), sum_max(own.iter())),
            (!other.is_empty(), sum_max(other.iter())),
        ))
    };
    let band = |t: &crate::policy::AllocationTarget| {
        (
            t.target_percent,
            t.tolerance_percent.unwrap_or(DEFAULT_TOLERANCE),
        )
    };
    let mut classes = Vec::new();
    let mut untargeted = Vec::new();
    for key in &order {
        let (label, value) = &values[key];
        let target = policy.and_then(|pol| pol.allocation_target(label));
        // Without a policy every held class (Cash included) is untargeted.
        if target.is_none() {
            untargeted.push(label.clone());
        }
        let reported = (*value).map(|_| money_f(rounded_sums.get(key).copied().unwrap_or(0.0)));
        classes.push(class_row(
            label,
            reported,
            total,
            target.map(band),
            class_basis(*value, range(key)),
        ));
    }
    let mut missing = Vec::new();
    if let Some(pol) = policy {
        for t in &pol.allocations {
            let key = t.asset_class.to_lowercase();
            if !values.contains_key(&key) {
                missing.push(t.asset_class.clone());
                classes.push(class_row(
                    &t.asset_class,
                    Some(0.0),
                    total,
                    Some(band(t)),
                    class_basis(Some(Decimal::ZERO), range(&key)),
                ));
            }
        }
    }
    let key = |c: &ClassAllocation| c.value.unwrap_or(f64::NEG_INFINITY);
    classes.sort_by(|a, b| {
        key(b)
            .total_cmp(&key(a))
            .then_with(|| a.asset_class.cmp(&b.asset_class))
    });
    // Same order as `classes` (value descending, then name).
    let untargeted: Vec<String> = classes
        .iter()
        .map(|c| c.asset_class.clone())
        .filter(|c| untargeted.contains(c))
        .collect();
    let reported_total = sum_money(included.iter().filter_map(|p| value_base(p).map(money)));
    Allocation {
        total,
        reported_total,
        complete,
        immaterial,
        materiality_share,
        gain_factors,
        classes,
        untargeted,
        missing,
        excluded_positions: excluded.iter().map(|p| pid(p)).collect(),
        excluded_value_share,
        excluded_value_basis,
        excluded_max: if excluded.is_empty() {
            Some(Decimal::ZERO)
        } else {
            excluded_max_all
        },
    }
}

/// Returns the status of a share that is only known to be between `min` and
/// `max`.
fn range_status(min: f64, max: f64, low: f64, high: f64) -> &'static str {
    if min > high {
        "above_band"
    } else if max < low {
        "below_band"
    } else if min >= low && max <= high {
        "within_band"
    } else {
        "unknown"
    }
}

/// What an asset class is checked with. This is its value, or the smallest and
/// largest possible share if some values are not known.
type ClassBasis = Result<Decimal, (f64, f64)>;

/// Returns the value if it is known, and the possible range otherwise.
fn class_basis(value: Option<Decimal>, range: Option<(f64, f64)>) -> ClassBasis {
    range.map_or(Ok(value.unwrap_or_default()), Err)
}

fn class_row(
    label: &str,
    reported: Option<f64>,
    total: Decimal,
    target: Option<(f64, f64)>,
    basis: ClassBasis,
) -> ClassAllocation {
    // Percentages and amountToTarget stay on the unrounded sum. `reported`
    // is the sum of the rounded per-position values.
    let actual = basis
        .ok()
        .map(|v| percent_of(v, total).unwrap_or(Decimal::ZERO));
    let range = basis.err();
    let mut row = ClassAllocation {
        asset_class: label.to_string(),
        value: reported,
        actual_percent: actual.map(pct),
        actual_percent_min: range.map(|r| r.0),
        actual_percent_max: range.map(|r| r.1),
        target_percent: None,
        tolerance_percent: None,
        band_low: None,
        band_high: None,
        drift_points: None,
        status: "untargeted".to_string(),
        amount_to_target: None,
    };
    let Some((t, tol)) = target else {
        return row;
    };
    let low = money_f((t - tol).max(0.0));
    let high = money_f((t + tol).min(100.0));
    row.target_percent = Some(t);
    row.tolerance_percent = Some(tol);
    row.band_low = Some(low);
    row.band_high = Some(high);
    match basis {
        // Partial data: no drift or amount, a band status only when certain.
        Err((min, max)) => row.status = range_status(min, max, low, high).to_string(),
        Ok(v) => {
            let actual = percent_of(v, total).unwrap_or(Decimal::ZERO);
            let drift = actual.saturating_sub(dec(t));
            row.status = if drift.abs() <= dec(tol) {
                "within_band"
            } else if drift < Decimal::ZERO {
                "below_band"
            } else {
                "above_band"
            }
            .to_string();
            row.drift_points = Some(pct(drift));
            let target = total.saturating_mul(dec(t)) / Decimal::ONE_HUNDRED;
            row.amount_to_target = Some(money(target.saturating_sub(v)));
        }
    }
    row
}

/// The result of [`check_policy`].
pub struct PolicyCheck {
    /// Everything that was found.
    pub findings: Vec<Finding>,
    /// The result for each limit of the policy.
    pub checks: Vec<ConstraintCheckRow>,
}

/// Decides how a policy check treats positions without a value.
#[derive(Debug, Clone)]
pub struct PolicyOptions {
    /// The share in percent below which these positions are ignored.
    ///
    /// If their estimated share is smaller, the check only uses positions with
    /// a value. Otherwise it reports a violation only if it is certain, and
    /// warns about possible ones.
    pub possible_breach_min_share: f64,
    /// How much an asset class may have gained since the purchase.
    ///
    /// Each entry has the name of an asset class in lowercase and a factor. It
    /// replaces the default from [`PolicyOptions::gain_factor`]. With `None`,
    /// positions in this class are never ignored if only their purchase cost is
    /// known.
    pub gain_factors: Vec<(String, Option<f64>)>,
}

/// The default for [`PolicyOptions::possible_breach_min_share`].
pub const DEFAULT_POSSIBLE_BREACH_MIN_SHARE: f64 = 0.5;

/// The default factor for asset classes that rarely multiply in value. See
/// [`PolicyOptions::gain_factor`].
pub const DEFAULT_GAIN_FACTOR: f64 = 3.0;

impl PolicyOptions {
    /// Returns how many times its purchase cost a position in `class` may be
    /// worth.
    ///
    /// The default is [`DEFAULT_GAIN_FACTOR`] for funds, bonds, gold and
    /// commodities. All other classes, such as stocks and crypto, have no limit
    /// and return `None`.
    pub fn gain_factor(&self, class: &str) -> Option<f64> {
        let key = class.to_lowercase();
        // Repeated `--gain-factor` flags: the last one for this class wins.
        if let Some((_, f)) = self.gain_factors.iter().rev().find(|(c, _)| *c == key) {
            return *f;
        }
        match key.as_str() {
            "fund" | "funds" | "etf" | "etfs" | "bond" | "bonds" | "gold" | "commodity"
            | "commodities" => Some(DEFAULT_GAIN_FACTOR),
            _ => None,
        }
    }
}

impl Default for PolicyOptions {
    fn default() -> Self {
        Self {
            possible_breach_min_share: DEFAULT_POSSIBLE_BREACH_MIN_SHARE,
            gain_factors: Vec::new(),
        }
    }
}

/// Checks a portfolio against a policy with the default [`PolicyOptions`].
pub fn check_policy(portfolio: &Portfolio, policy: &Policy) -> PolicyCheck {
    check_policy_with(portfolio, policy, PolicyOptions::default())
}

/// Returns a finding if [`PolicyOptions::gain_factors`] names an asset class
/// that is not in the portfolio.
pub fn unknown_gain_factor_findings(portfolio: &Portfolio, opts: &PolicyOptions) -> Vec<Finding> {
    let known: std::collections::BTreeSet<String> = portfolio
        .positions
        .iter()
        .map(|p| p.asset_class().to_lowercase())
        .collect();
    let mut unknown = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for (class, _) in &opts.gain_factors {
        if !known.contains(class) && seen.insert(class.clone()) {
            unknown.push(class.clone());
        }
    }
    if unknown.is_empty() {
        return Vec::new();
    }
    vec![Finding::new(
        "unknown_gain_factor_class",
        Severity::Info,
        Category::DataQuality,
        format!(
            "--gain-factor names {} class(es) with no holding: {}.",
            unknown.len(),
            unknown.join(", ")
        ),
    )
    .detail(json!({ "classes": unknown }))]
}

/// Checks a portfolio against a policy.
///
/// This checks the target of each asset class and all limits.
pub fn check_policy_with(
    portfolio: &Portfolio,
    policy: &Policy,
    opts: PolicyOptions,
) -> PolicyCheck {
    let mut findings = Vec::new();
    let mut checks = Vec::new();
    if let Err(e) = policy.validate() {
        findings.push(Finding::new(
            "invalid_policy",
            Severity::Critical,
            Category::Policy,
            format!("Policy failed validation: {e}"),
        ));
    }
    let alloc = allocation_with(portfolio, Some(policy), true, true, &opts);
    // Share of the priced positions only (what the priced part alone says).
    let priced_only = |v: Decimal| percent_of(v, alloc.total).map_or(0.0, pct);
    let class_priced = |class: &str| -> Decimal {
        let positions = portfolio.positions.iter();
        let of_class = positions.filter(|p| is_same_asset_class(p.asset_class(), class));
        saturating_sum(of_class.filter_map(value_base))
    };
    let range_detail = |c: &ClassAllocation| {
        json!({ "actualPercentMin": c.actual_percent_min, "actualPercentMax": c.actual_percent_max,
                "excludedValueShare": alloc.excluded_value_share, "basis": "partial" })
    };
    for c in &alloc.classes {
        let (Some(t), Some(tol)) = (c.target_percent, c.tolerance_percent) else {
            continue;
        };
        let out = c.status == "below_band" || c.status == "above_band";
        if let (Some(min), Some(max)) = (c.actual_percent_min, c.actual_percent_max) {
            // Partial data: certain breaches use the nearest possible share.
            let (low, high) = (c.band_low.unwrap_or(0.0), c.band_high.unwrap_or(100.0));
            if out {
                let drift = if c.status == "above_band" {
                    min - t
                } else {
                    max - t
                };
                let severity = if drift.abs() > 2.0 * tol {
                    Severity::Critical
                } else {
                    Severity::Warning
                };
                findings.push(
                    Finding::new("allocation_out_of_band", severity, Category::Allocation,
                        format!("{} is {:.2}–{:.2}% vs target {:.2}% ±{:.2} whatever the unpriced positions are worth (drift at least {:+.2} pts).", c.asset_class, min, max, t, tol, drift))
                        .class(&c.asset_class)
                        .detail(json!({ "actualPercentMin": min, "actualPercentMax": max, "targetPercent": t, "tolerancePercent": tol, "driftPointsAtLeast": money_f(drift), "basis": "partial" })),
                );
            } else if c.status == "unknown" && (min < low || max > high) {
                findings.push(
                    Finding::new("possible_breach", Severity::Warning, Category::Allocation,
                        format!("{} may be outside its band ({:.2}–{:.2}% possible vs {:.2}–{:.2}%; {:.2}% of the priced part); checked on a partial basis because prices are missing.", c.asset_class, min, max, low, high, priced_only(class_priced(&c.asset_class))))
                        .class(&c.asset_class)
                        .detail(range_detail(c)),
                );
            }
            continue;
        }
        let own_excluded = alloc.immaterial
            && portfolio.positions.iter().any(|p| {
                value_base(p).is_none() && is_same_asset_class(p.asset_class(), &c.asset_class)
            });
        match c.drift_points {
            // Immaterial exclusions: an unpriced position of this class may
            // lift it into its band, so "below" is only possible.
            Some(drift)
                if out
                    && own_excluded
                    && c.status == "below_band"
                    && c.value.is_some_and(|v| v > 0.0) =>
            {
                findings.push(
                    Finding::new("possible_breach", Severity::Warning, Category::Allocation,
                        format!("{} may be below its band ({:.2}% of the priced part vs target {:.2}% ±{:.2}); it holds an unpriced position.", c.asset_class, c.actual_percent.unwrap_or_default(), t, tol))
                        .class(&c.asset_class)
                        .detail(json!({ "code": "allocation_out_of_band", "pricedOnlyPercent": c.actual_percent, "targetPercent": t, "tolerancePercent": tol, "driftPoints": drift, "basis": "priced_part" })),
                );
            }
            Some(drift) if out && c.value.is_some_and(|v| v > 0.0) => {
                let severity = if drift.abs() > 2.0 * tol {
                    Severity::Critical
                } else {
                    Severity::Warning
                };
                findings.push(
                    Finding::new("allocation_out_of_band", severity, Category::Allocation,
                        format!("{} is {:.2}% vs target {:.2}% ±{:.2} (drift {:+.2} pts).", c.asset_class, c.actual_percent.unwrap_or_default(), t, tol, drift))
                        .class(&c.asset_class)
                        .detail(json!({ "actualPercent": c.actual_percent, "targetPercent": t, "tolerancePercent": tol, "driftPoints": drift })),
                );
            }
            _ => {}
        }
    }
    for class in &alloc.untargeted {
        findings.push(
            Finding::new(
                "unknown_asset_class",
                Severity::Warning,
                Category::Allocation,
                format!("{class} has holdings but no policy target."),
            )
            .class(class),
        );
    }
    for class in &alloc.missing {
        let target = policy
            .allocation_target(class)
            .map_or(0.0, |t| t.target_percent);
        if target > 0.0 {
            findings.push(
                Finding::new(
                    "missing_target_class",
                    Severity::Warning,
                    Category::Allocation,
                    format!("Policy targets {target:.2}% {class} but there are no holdings."),
                )
                .class(class),
            );
        }
    }

    let total = alloc.total;
    let c = &policy.constraints;
    // With partial data a share is a range: [v / (total + max excluded),
    // v / total]. A breach is reported only when the whole range is over the
    // limit. A range straddling it is a possible_breach warning.
    let partial = !alloc.complete && !alloc.immaterial;
    let mut possible: Vec<serde_json::Value> = Vec::new();
    if let Some(min) = c.minimum_cash_amount {
        let cash = portfolio.positions.iter().filter(|p| p.is_cash());
        let cash = saturating_sum(cash.map(PortfolioPosition::balance_dec));
        let passed = cash >= dec(min);
        checks.push(ConstraintCheckRow {
            code: "cash_below_minimum_amount".into(),
            limit_amount: Some(money_f(min)),
            actual_amount: Some(money(cash)),
            passed,
            ..Default::default()
        });
        if !passed {
            findings.push(Finding::new(
                "cash_below_minimum_amount",
                Severity::Critical,
                Category::Constraint,
                "Cash is below the policy's minimum cash amount.".into(),
            ));
        }
    }
    if c.minimum_cash_months.is_some() {
        findings.push(Finding::new(
            "cash_months_unavailable",
            Severity::Info,
            Category::Constraint,
            "minimum_cash_months is set, but monthly expenses are unknown; not checked.".into(),
        ));
    }
    let excluded_any = partial;
    if let Some(limit) = c.single_position_limit_percent {
        for p in portfolio.positions.iter().filter(|p| !p.is_cash()) {
            let Some(v) = value_base(p) else { continue };
            let (min, max) =
                share_range(v, total, (false, None), (excluded_any, alloc.excluded_max));
            let mut row = ConstraintCheckRow {
                code: "single_position_limit".into(),
                limit_percent: Some(limit),
                position_id: p.id().map(String::from),
                ..Default::default()
            };
            if partial {
                row.actual_percent_min = Some(min);
                row.actual_percent_max = Some(max);
            } else {
                row.actual_percent = Some(max);
            }
            if partial && min <= limit && max > limit {
                possible.push(json!({ "code": "single_position_limit", "positionId": p.id() }));
                findings.push(
                    Finding::new("possible_breach", Severity::Warning, Category::Constraint,
                        format!("{} may exceed the {limit:.2}% position limit ({min:.2}–{max:.2}% possible; {:.2}% of the priced part); checked on a partial basis because prices are missing.", p.display_name(), priced_only(v)))
                        .position(p.id())
                        .class(p.asset_class())
                        .detail(json!({ "code": "single_position_limit", "limitPercent": limit, "actualPercentMin": min, "actualPercentMax": max, "pricedOnlyPercent": priced_only(v), "basis": "partial" })),
                );
                continue;
            }
            row.passed = min <= limit;
            checks.push(row);
            if min > limit {
                let shown = if partial {
                    format!("at least {min:.2}%")
                } else {
                    format!("{min:.2}%")
                };
                findings.push(
                    Finding::new(
                        "single_position_limit",
                        Severity::Critical,
                        Category::Constraint,
                        format!(
                            "{} is {shown} of the portfolio (limit {limit:.2}%).",
                            p.display_name()
                        ),
                    )
                    .position(p.id())
                    .class(p.asset_class()),
                );
            }
        }
    }
    if let Some(limit) = c.asset_class_limit_percent {
        for cl in &alloc.classes {
            let (min, max) = match (
                cl.actual_percent,
                cl.actual_percent_min,
                cl.actual_percent_max,
            ) {
                (Some(a), _, _) if cl.value.is_some_and(|v| v > 0.0) => (a, a),
                (None, Some(lo), Some(hi)) if hi > 0.0 => (lo, hi),
                _ => continue,
            };
            let mut row = ConstraintCheckRow {
                code: "asset_class_limit".into(),
                limit_percent: Some(limit),
                actual_percent: cl.actual_percent,
                actual_percent_min: cl.actual_percent_min,
                actual_percent_max: cl.actual_percent_max,
                asset_class: Some(cl.asset_class.clone()),
                ..Default::default()
            };
            if min <= limit && max > limit {
                possible.push(json!({ "code": "asset_class_limit", "assetClass": cl.asset_class }));
                findings.push(
                    Finding::new("possible_breach", Severity::Warning, Category::Constraint,
                        format!("{} may exceed the {limit:.2}% asset class limit ({min:.2}–{max:.2}% possible; {:.2}% of the priced part); checked on a partial basis because prices are missing.", cl.asset_class, priced_only(class_priced(&cl.asset_class))))
                        .class(&cl.asset_class)
                        .detail(json!({ "code": "asset_class_limit", "limitPercent": limit, "actualPercentMin": min, "actualPercentMax": max, "basis": "partial" })),
                );
                continue;
            }
            row.passed = min <= limit;
            checks.push(row);
            if min > limit {
                let shown = if partial {
                    format!("at least {min:.2}%")
                } else {
                    format!("{min:.2}%")
                };
                findings.push(
                    Finding::new(
                        "asset_class_limit",
                        Severity::Critical,
                        Category::Constraint,
                        format!(
                            "{} is {shown} of the portfolio (limit {limit:.2}%).",
                            cl.asset_class
                        ),
                    )
                    .class(&cl.asset_class),
                );
            }
        }
    }
    if partial {
        // At most one possible_breach per class and limit. The others'
        // positions are listed on the first.
        let key = |f: &Finding| {
            let code = f
                .detail
                .as_ref()
                .and_then(|d| d.get("code"))
                .and_then(|c| c.as_str())
                .unwrap_or("allocation_band")
                .to_string();
            (
                code,
                f.asset_class.clone().unwrap_or_default().to_lowercase(),
            )
        };
        // (finding, its position ids, whether another one with an id joined it)
        let mut merged: Vec<(Finding, Vec<String>, bool)> = Vec::new();
        for f in findings.drain(..) {
            let first = merged.iter_mut().find(|(m, _, _)| {
                f.code == "possible_breach" && m.code == "possible_breach" && key(m) == key(&f)
            });
            match first {
                Some((_, ids, joined)) => {
                    *joined |= f.position_id.is_some();
                    ids.extend(f.position_id);
                }
                None => {
                    let ids = f.position_id.iter().cloned().collect();
                    merged.push((f, ids, false));
                }
            }
        }
        findings = merged
            .into_iter()
            .map(|(mut f, ids, joined)| {
                for d in f.detail.iter_mut().filter(|_| joined) {
                    d["positionIds"] = json!(ids);
                }
                f
            })
            .collect();
        let unknown: Vec<&str> = alloc
            .classes
            .iter()
            .filter(|c| c.status == "unknown")
            .map(|c| c.asset_class.as_str())
            .collect();
        findings.push(
            Finding::new(
                "checks_incomplete",
                Severity::Warning,
                Category::DataQuality,
                format!(
                    "{} position(s) have no price or FX rate (excluded value share {}). Allocation and limits are \
                     judged on the priced part: only breaches that hold whatever the excluded positions are worth are \
                     reported; anything that might be out of bounds is a possible_breach warning.",
                    alloc.excluded_positions.len(),
                    alloc
                        .excluded_value_share
                        .map_or("unknown".to_string(), |s| format!("{s:.2}%"))
                ),
            )
            .detail(json!({ "unknownClasses": unknown, "possibleBreaches": possible,
                            "excludedPositions": alloc.excluded_positions,
                            "excludedValueShare": alloc.excluded_value_share,
                            "excludedValueBasis": alloc.excluded_value_basis })),
        );
    }
    if alloc.immaterial {
        findings.push(
            Finding::new(
                "checks_incomplete",
                Severity::Warning,
                Category::DataQuality,
                format!(
                    "{} position(s) have no price or FX rate, but their estimated share ({}, {}{}) is below the {:.2}% \
                     materiality threshold: allocation and limits are judged on the priced part with normal severity.",
                    alloc.excluded_positions.len(),
                    alloc
                        .excluded_value_share
                        .map_or("unknown".to_string(), |s| format!("{s:.2}%")),
                    alloc.excluded_value_basis.unwrap_or("estimate"),
                    if alloc.gain_factors.is_empty() {
                        String::new()
                    } else {
                        format!(
                            "; {:.2}% with plausible-gain factor {}",
                            alloc.materiality_share.unwrap_or(0.0),
                            alloc
                                .gain_factors
                                .iter()
                                .map(|(c, f)| format!("{f}x {c}"))
                                .collect::<Vec<_>>()
                                .join(", ")
                        )
                    },
                    opts.possible_breach_min_share
                ),
            )
            .detail(json!({ "basis": "priced_part",
                            "excludedPositions": alloc.excluded_positions,
                            "excludedValueShare": alloc.excluded_value_share,
                            "excludedValueBasis": alloc.excluded_value_basis,
                            "materialityShare": alloc.materiality_share,
                            "gainFactors": alloc.gain_factors,
                            "minShare": opts.possible_breach_min_share })),
        );
    }
    PolicyCheck { findings, checks }
}

/// Creates a list of transactions from the recorded purchases, sorted by date.
///
/// A cash position without entries has a single deposit with its whole balance.
/// Its date is that of the earliest purchase in the portfolio. If there is
/// none, it is `file_date`, the day on which the file was last changed.
pub fn transactions(
    portfolio: &Portfolio,
    base: &str,
    file_date: Option<String>,
) -> Vec<Transaction> {
    let mut out = Vec::new();
    let opening_date = portfolio
        .positions
        .iter()
        .flat_map(PortfolioPosition::purchases)
        .filter_map(|pur| pur.date.as_deref().and_then(parse_purchase_date))
        .min()
        .map(|d| (d.format("%Y-%m-%d").to_string(), "earliest_purchase"))
        .or(file_date.map(|d| (d, "file_mtime")));
    for p in &portfolio.positions {
        let id = pid(p);
        let currency = if kind(p) == "market" {
            p.price_currency().map(String::from)
        } else {
            Some(base.to_string())
        };
        // Only a change of unit, such as pence to pounds, needs no exchange rate.
        let to_base = currency.as_deref().and_then(|c| match fx_symbol(base, c) {
            None => Some(Decimal::ONE),
            Some((symbol, scale)) => symbol.is_empty().then(|| dec(scale)),
        });
        if p.is_cash() && p.purchases().is_empty() {
            let balance = p.balance_dec();
            out.push(Transaction {
                id: format!("tx_{id}_opening"),
                date: opening_date.as_ref().map(|d| d.0.clone()),
                synthesized: true,
                date_source: opening_date.as_ref().map(|d| d.1.to_string()),
                tx_type: TxType::Deposit,
                position_id: id.clone(),
                ticker: None,
                asset_class: p.asset_class().to_string(),
                quantity: qty(balance),
                price: Some(1.0),
                price_source: "cash".to_string(),
                fees: Some(0.0),
                amount: Some(money(balance)),
                currency: currency.clone(),
                amount_base: Some(money(balance)),
            });
        }
        for (i, pur) in p.purchases().iter().enumerate() {
            let cash = p.is_cash();
            let (price, source) = match (pur.recorded_price(), pur.estimated_price) {
                // Cash moves at par in its own currency.
                _ if cash => (Some(Decimal::ONE), "cash"),
                (Some(pr), _) => (Some(pr), "recorded"),
                (None, Some(est)) => (Some(est), "historic_close"),
                _ => (None, "missing"),
            };
            let sell = pur.quantity < Decimal::ZERO;
            let q = pur.quantity.abs();
            let fees = pur.fees.unwrap_or(Decimal::ZERO);
            let amount = price.map(|pr| {
                let gross = q.saturating_mul(pr);
                if sell {
                    gross.saturating_sub(fees)
                } else {
                    gross.saturating_add(fees)
                }
            });
            out.push(Transaction {
                id: format!("tx_{id}_{i}"),
                synthesized: false,
                date_source: None,
                date: pur
                    .date
                    .as_deref()
                    .and_then(parse_purchase_date)
                    .map(|d| d.format("%Y-%m-%d").to_string()),
                tx_type: match (cash, sell) {
                    (true, false) => TxType::Deposit,
                    (true, true) => TxType::Withdrawal,
                    (false, true) => TxType::Sell,
                    (false, false) => TxType::Buy,
                },
                position_id: id.clone(),
                ticker: p.ticker().map(String::from),
                asset_class: p.asset_class().to_string(),
                quantity: qty(q),
                price: price.map(|d| to_f64(d.round_dp(6))),
                price_source: source.to_string(),
                fees: Some(money(fees)),
                amount: amount.map(money),
                currency: currency.clone(),
                amount_base: amount.zip(to_base).map(|(a, f)| money(a.saturating_mul(f))),
            });
        }
    }
    // Opening deposits first on their date.
    out.sort_by(|a, b| {
        a.date
            .cmp(&b.date)
            .then_with(|| b.synthesized.cmp(&a.synthesized))
            .then_with(|| a.id.cmp(&b.id))
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::portfolio::Portfolio;
    use crate::position::{PortfolioPosition, PriceStatus, Purchase};

    #[test]
    fn unknown_gain_factor_class_lists_overrides_with_no_holding() {
        let mut portfolio = Portfolio::new();
        portfolio.add_position(PortfolioPosition::for_test(
            Some("SPY"),
            "Stocks",
            1.0,
            1.0,
            PriceStatus::Live,
        ));
        let opts = PolicyOptions {
            gain_factors: vec![
                ("stocks".into(), Some(2.0)),
                ("widgets".into(), Some(2.0)),
                ("widgets".into(), Some(4.0)),
            ],
            ..PolicyOptions::default()
        };
        let findings = unknown_gain_factor_findings(&portfolio, &opts);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].code, "unknown_gain_factor_class");
        assert_eq!(findings[0].severity, Severity::Info);
        assert_eq!(findings[0].category, Category::DataQuality);
        let classes = findings[0].detail.as_ref().unwrap()["classes"]
            .as_array()
            .unwrap();
        assert_eq!(classes, &vec![json!("widgets")]);
    }

    fn priced(id: &str, class: &str, value: f64) -> PortfolioPosition {
        let mut p = PortfolioPosition::for_test(Some(id), class, 1.0, value, PriceStatus::Live);
        p.id = Some(id.into());
        p
    }

    fn unpriced(
        id: &str,
        class: &str,
        estimate: Option<(f64, ExcludedBasis)>,
    ) -> PortfolioPosition {
        let mut p =
            PortfolioPosition::for_test(Some(id), class, 1.0, 0.0, PriceStatus::Unavailable);
        p.id = Some(id.into());
        p.excluded_estimate = estimate.map(|(v, b)| (dec(v), b));
        p
    }

    fn portfolio(positions: Vec<PortfolioPosition>) -> Portfolio {
        let mut pf = Portfolio::new();
        for p in positions {
            pf.add_position(p);
        }
        pf
    }

    fn policy(body: &str) -> Policy {
        format!(
            "version = \"1.0\"\nname = \"t\"\nbase_currency = \"EUR\"\n\
             time_horizon_years = 10\nrisk_profile = \"moderate\"\n{body}"
        )
        .parse()
        .unwrap()
    }

    const HALF_HALF: &str = "[[allocations]]\nasset_class = \"Stocks\"\ntarget_percent = 50.0\n\
        [[allocations]]\nasset_class = \"Bonds\"\ntarget_percent = 50.0\n";

    fn codes(check: &PolicyCheck) -> Vec<&str> {
        check.findings.iter().map(|f| f.code.as_str()).collect()
    }

    #[test]
    fn network_status_is_partial_with_some_quotes() {
        let pf = portfolio(vec![
            priced("a", "Stocks", 10.0),
            unpriced("b", "Stocks", None),
        ]);
        assert_eq!(network_status(&pf), "partial");
        assert_eq!(
            network_status(&portfolio(vec![unpriced("b", "Stocks", None)])),
            "offline"
        );
        assert_eq!(
            network_status(&portfolio(vec![priced("a", "Stocks", 1.0)])),
            "connected"
        );
    }

    #[test]
    fn share_range_bounds_own_and_other_exclusions() {
        let d = dec;
        // priced 50 of 100. Own excluded up to 50, others up to 100.
        let (min, max) = share_range(
            d(50.0),
            d(100.0),
            (true, Some(d(50.0))),
            (true, Some(d(100.0))),
        );
        assert_eq!(min, 25.0);
        assert_eq!(max, 66.67);
        // Unbounded on both sides.
        assert_eq!(
            share_range(d(50.0), d(100.0), (true, None), (true, None)),
            (0.0, 100.0)
        );
        // No exclusions: the plain share.
        assert_eq!(
            share_range(d(50.0), d(100.0), (false, None), (false, None)),
            (50.0, 50.0)
        );
    }

    #[test]
    fn range_status_needs_the_whole_range() {
        assert_eq!(range_status(60.0, 70.0, 40.0, 50.0), "above_band");
        assert_eq!(range_status(10.0, 30.0, 40.0, 50.0), "below_band");
        assert_eq!(range_status(42.0, 48.0, 40.0, 50.0), "within_band");
        assert_eq!(range_status(30.0, 45.0, 40.0, 50.0), "unknown");
    }

    /// A fresh last price bounds an excluded position at twice its value.
    /// `allocation` is `allocation_with` under the default options.
    #[test]
    fn allocation_bounds_last_price_exclusions() {
        let pf = portfolio(vec![
            priced("a", "Stocks", 900.0),
            unpriced("x", "Crypto", Some((50.0, ExcludedBasis::LastPrice))),
        ]);
        let pol = policy(HALF_HALF);
        let a = allocation(&pf, Some(&pol), true, true);
        assert_eq!(a.excluded_max, Some(dec(100.0)));
        assert_eq!(a.excluded_positions, vec!["x".to_string()]);
        assert!(!a.complete && !a.immaterial);
        assert_eq!(a.excluded_value_basis, Some("last_price"));
        let b = allocation_with(&pf, Some(&pol), true, true, &PolicyOptions::default());
        assert_eq!(a.total, b.total);
        assert_eq!(a.missing, b.missing);
        assert_eq!(a.classes.len(), b.classes.len());
    }

    /// Partial data: Stocks is above its band whatever the excluded crypto
    /// is worth. The drift uses the nearest possible share.
    #[test]
    fn partial_data_reports_certain_breaches_from_the_nearest_share() {
        let pf = portfolio(vec![
            priced("a", "Stocks", 900.0),
            priced("b", "Bonds", 100.0),
            unpriced("x", "Crypto", Some((50.0, ExcludedBasis::LastPrice))),
        ]);
        let pol = policy(&format!(
            "[constraints]\nsingle_position_limit_percent = 50.0\n\
             asset_class_limit_percent = 60.0\n{HALF_HALF}"
        ));
        let check = check_policy(&pf, &pol);
        let band = check
            .findings
            .iter()
            .find(|f| {
                f.code == "allocation_out_of_band" && f.asset_class.as_deref() == Some("Stocks")
            })
            .expect("stocks above band");
        assert_eq!(band.severity, Severity::Critical);
        let detail = band.detail.as_ref().unwrap();
        // min = 900 / (1000 + 2 * 50) = 81.82 %.
        assert_eq!(detail["actualPercentMin"], json!(81.82));
        assert_eq!(detail["driftPointsAtLeast"], json!(31.82));
        // Both limits are certainly exceeded: "at least" the minimum share.
        for code in ["single_position_limit", "asset_class_limit"] {
            let f = check.findings.iter().find(|f| f.code == code).expect(code);
            assert!(f.message.contains("at least 81.82%"), "{}", f.message);
        }
        assert!(codes(&check).contains(&"checks_incomplete"));
    }

    /// Immaterial exclusions: a class below its band that holds an unpriced
    /// position may be lifted into it, so it is only a possible breach.
    #[test]
    fn immaterial_exclusion_in_a_class_below_band_is_possible() {
        let pf = portfolio(vec![
            priced("a", "Stocks", 100.0),
            priced("b", "Bonds", 9_900.0),
            unpriced("x", "Stocks", Some((1.0, ExcludedBasis::LastPrice))),
        ]);
        let check = check_policy(&pf, &policy(HALF_HALF));
        let f = check
            .findings
            .iter()
            .find(|f| f.code == "possible_breach")
            .expect("possible_breach");
        assert_eq!(f.asset_class.as_deref(), Some("Stocks"));
        let detail = f.detail.as_ref().unwrap();
        assert_eq!(detail["code"], "allocation_out_of_band");
        assert_eq!(detail["basis"], "priced_part");
        // Bonds holds no unpriced position: a plain breach.
        assert!(check.findings.iter().any(
            |f| f.code == "allocation_out_of_band" && f.asset_class.as_deref() == Some("Bonds")
        ));
    }

    /// An invalid policy and too little cash are both reported. Without
    /// position or class limits no limit rows are produced.
    #[test]
    fn invalid_policy_and_low_cash_are_findings() {
        let pf = portfolio(vec![
            PortfolioPosition::for_test(None, "Cash", 10.0, 1.0, PriceStatus::Live),
            priced("a", "Stocks", 100.0),
        ]);
        let mut pol = policy(
            "[constraints]\nminimum_cash_amount = 1000.0\n\
             [[allocations]]\nasset_class = \"Stocks\"\ntarget_percent = 100.0\n",
        );
        // Parsing validates. A policy edited in memory may no longer be valid.
        pol.allocations[0].target_percent = 60.0;
        let check = check_policy(&pf, &pol);
        let c = codes(&check);
        assert!(c.contains(&"invalid_policy"), "{c:?}");
        let invalid = check
            .findings
            .iter()
            .find(|f| f.code == "invalid_policy")
            .unwrap();
        assert_eq!(invalid.severity, Severity::Critical);
        assert!(
            invalid.message.contains("sum to 100%"),
            "{}",
            invalid.message
        );
        assert!(c.contains(&"cash_below_minimum_amount"), "{c:?}");
        assert_eq!(check.checks.len(), 1);
        assert_eq!(check.checks[0].code, "cash_below_minimum_amount");
        assert!(!check.checks[0].passed);
    }

    /// Several possible position-limit breaches in one class merge into one
    /// finding that lists every position.
    #[test]
    fn possible_breaches_per_class_are_merged() {
        let pf = portfolio(vec![
            priced("a", "Stocks", 400.0),
            priced("b", "Stocks", 400.0),
            priced("c", "Bonds", 200.0),
            unpriced("x", "Crypto", None),
        ]);
        let pol = policy(&format!(
            "[constraints]\nsingle_position_limit_percent = 30.0\n{HALF_HALF}"
        ));
        let check = check_policy(&pf, &pol);
        let limit: Vec<_> = check
            .findings
            .iter()
            .filter(|f| {
                f.code == "possible_breach"
                    && f.detail.as_ref().unwrap()["code"] == "single_position_limit"
            })
            .collect();
        assert_eq!(limit.len(), 1, "{:?}", check.findings);
        assert_eq!(limit[0].position_id.as_deref(), Some("a"));
        assert_eq!(
            limit[0].detail.as_ref().unwrap()["positionIds"],
            json!(["a", "b"])
        );
    }

    /// Complete data: a moderate drift is a warning, classes in band and an
    /// empty targeted class are no band findings, a targeted class with no
    /// holding is `missing_target_class`, and limits show exact shares.
    #[test]
    fn complete_data_judges_bands_and_limits_exactly() {
        let pf = portfolio(vec![
            priced("s1", "Stocks", 400.0),
            priced("s2", "Stocks", 200.0),
            priced("b", "Bonds", 300.0),
            priced("g", "Gold", 100.0),
        ]);
        let pol = policy(
            "[constraints]\nminimum_cash_months = 6\nsingle_position_limit_percent = 35.0\n\
             asset_class_limit_percent = 55.0\n\
             [[allocations]]\nasset_class = \"Stocks\"\ntarget_percent = 50.0\n\
             [[allocations]]\nasset_class = \"Bonds\"\ntarget_percent = 30.0\n\
             [[allocations]]\nasset_class = \"Gold\"\ntarget_percent = 10.0\n\
             [[allocations]]\nasset_class = \"RealEstate\"\ntarget_percent = 10.0\n",
        );
        let check = check_policy(&pf, &pol);
        let find = |code: &'static str| check.findings.iter().filter(move |f| f.code == code);
        let band: Vec<_> = find("allocation_out_of_band").collect();
        assert_eq!(band.len(), 1, "{:?}", check.findings);
        assert_eq!(band[0].asset_class.as_deref(), Some("Stocks"));
        // Drift +10 is not more than twice the tolerance of 5.
        assert_eq!(band[0].severity, Severity::Warning);
        let missing: Vec<_> = find("missing_target_class").collect();
        assert_eq!(missing.len(), 1);
        assert_eq!(missing[0].asset_class.as_deref(), Some("RealEstate"));
        assert_eq!(find("cash_months_unavailable").count(), 1);
        let pos: Vec<_> = find("single_position_limit").collect();
        assert_eq!(pos.len(), 1);
        assert_eq!(
            pos[0].message,
            "s1 is 40.00% of the portfolio (limit 35.00%)."
        );
        let class: Vec<_> = find("asset_class_limit").collect();
        assert_eq!(class.len(), 1);
        assert_eq!(
            class[0].message,
            "Stocks is 60.00% of the portfolio (limit 55.00%)."
        );
        assert!(find("checks_incomplete").next().is_none());
        // Exact shares on the rows. The empty RealEstate class has no class row.
        let s1 = check
            .checks
            .iter()
            .find(|c| c.position_id.as_deref() == Some("s1"))
            .unwrap();
        assert_eq!(
            (s1.actual_percent, s1.actual_percent_min),
            (Some(40.0), None)
        );
        assert!(!s1.passed);
        let class_rows: Vec<_> = check
            .checks
            .iter()
            .filter(|c| c.code == "asset_class_limit")
            .filter_map(|c| c.asset_class.as_deref())
            .collect();
        assert_eq!(class_rows, vec!["Stocks", "Bonds", "Gold"]);
    }

    /// Partial data: a certain breach close to its band is a warning, and a
    /// class share range straddling the class limit is a possible breach.
    #[test]
    fn partial_data_warns_on_near_breaches_and_straddled_limits() {
        let pf = portfolio(vec![
            priced("s", "Stocks", 600.0),
            priced("b", "Bonds", 400.0),
            unpriced("x", "Crypto", Some((50.0, ExcludedBasis::LastPrice))),
        ]);
        let pol = policy(
            "[constraints]\nasset_class_limit_percent = 57.0\n\
             [[allocations]]\nasset_class = \"Stocks\"\ntarget_percent = 50.0\ntolerance_percent = 3.0\n\
             [[allocations]]\nasset_class = \"Bonds\"\ntarget_percent = 50.0\ntolerance_percent = 3.0\n",
        );
        let check = check_policy(&pf, &pol);
        let band = |class: &str| {
            check
                .findings
                .iter()
                .find(|f| {
                    f.code == "allocation_out_of_band" && f.asset_class.as_deref() == Some(class)
                })
                .unwrap()
        };
        // Stocks: 54.55–60 % vs 47–53 %: at least 4.55 points above.
        assert_eq!(band("Stocks").severity, Severity::Warning);
        // Bonds: at most 40 % vs target 50 ±3: more than twice the tolerance.
        assert_eq!(band("Bonds").severity, Severity::Critical);
        let possible: Vec<_> = check
            .findings
            .iter()
            .filter(|f| f.code == "possible_breach")
            .collect();
        assert_eq!(possible.len(), 1, "{:?}", check.findings);
        assert_eq!(possible[0].asset_class.as_deref(), Some("Stocks"));
        let d = possible[0].detail.as_ref().unwrap();
        assert_eq!(d["code"], "asset_class_limit");
        assert_eq!(
            (d["actualPercentMin"].clone(), d["actualPercentMax"].clone()),
            (json!(54.55), json!(60.0))
        );
        assert!(d.get("positionIds").is_none());
        // The straddled limit gets no check row.
        assert!(check
            .checks
            .iter()
            .all(|c| c.asset_class.as_deref() != Some("Stocks")));
    }

    /// Immaterial cost-basis exclusions name the plausible-gain factor used.
    #[test]
    fn immaterial_note_names_the_gain_factor() {
        let pf = portfolio(vec![
            priced("s", "Stocks", 5_000.0),
            priced("b", "Bonds", 5_000.0),
            unpriced("x", "Bonds", Some((1.0, ExcludedBasis::CostBasis))),
        ]);
        let check = check_policy(&pf, &policy(HALF_HALF));
        let note = check
            .findings
            .iter()
            .find(|f| f.code == "checks_incomplete")
            .unwrap();
        assert!(
            note.message
                .contains("; 0.03% with plausible-gain factor 3x Bonds"),
            "{}",
            note.message
        );
        assert_eq!(
            note.detail.as_ref().unwrap()["gainFactors"],
            json!({"Bonds": 3.0})
        );
    }

    #[test]
    fn fixture_quotes_and_no_unknown_gain_classes() {
        let mut pf = portfolio(vec![unpriced("b", "Stocks", None)]);
        pf.quotes_fixture = true;
        assert_eq!(network_status(&pf), "fixture");
        let opts = PolicyOptions {
            gain_factors: vec![("STOCKS".to_lowercase(), Some(2.0))],
            ..PolicyOptions::default()
        };
        assert!(unknown_gain_factor_findings(&pf, &opts).is_empty());
    }

    /// A cash withdrawal (negative entry) is a `withdrawal`, a deposit a `deposit`.
    #[test]
    fn cash_entries_become_deposits_and_withdrawals() {
        use crate::position::Purchase;
        let mut cash = PortfolioPosition::for_test(None, "Cash", 70.0, 1.0, PriceStatus::Live);
        cash.id = Some("cash".into());
        cash.purchases = vec![
            Purchase {
                date: Some("2026-01-01".into()),
                quantity: dec(100.0),
                ..Default::default()
            },
            Purchase {
                date: Some("2026-01-02".into()),
                quantity: dec(-30.0),
                ..Default::default()
            },
        ];
        let txs = transactions(&portfolio(vec![cash]), "EUR", None);
        let kinds: Vec<_> = txs.iter().map(|t| (t.tx_type, t.amount_base)).collect();
        assert_eq!(
            kinds,
            vec![
                (TxType::Deposit, Some(100.0)),
                (TxType::Withdrawal, Some(30.0))
            ]
        );
    }

    /// Two unpriced lots of one ticker are one missing price, two positions
    /// missing one FX rate are one pair, and classes that differ only in
    /// case are one affected class.
    #[test]
    fn data_quality_lists_each_ticker_pair_and_class_once() {
        let mut second = unpriced("x", "crypto", None);
        second.id = Some("x2".into());
        let no_fx = |id: &str| {
            let mut p = PortfolioPosition::for_test(
                Some(id),
                "Stocks",
                1.0,
                0.0,
                PriceStatus::FxUnavailable,
            );
            p.id = Some(id.into());
            p.price_currency = Some("usd".into());
            p
        };
        let pf = portfolio(vec![
            unpriced("x", "Crypto", None),
            second,
            no_fx("f1"),
            no_fx("f2"),
        ]);
        let dq = data_quality_summary(&pf, "eur");
        assert_eq!(dq.missing_prices, vec!["x"]);
        assert_eq!(dq.missing_fx, vec!["USD/EUR"]);
        assert_eq!(dq.affected_positions, vec!["x", "x2", "f1", "f2"]);
        assert_eq!(dq.affected_classes, vec!["Crypto", "Stocks"]);
    }

    /// Without a policy every held class is untargeted and none is missing.
    /// An estimate in an assumed currency names that basis.
    #[test]
    fn allocation_without_policy_and_an_assumed_currency_estimate() {
        let pf = portfolio(vec![
            priced("a", "Stocks", 100.0),
            unpriced("x", "Crypto", Some((10.0, ExcludedBasis::CostBasis))),
            unpriced(
                "y",
                "Crypto",
                Some((5.0, ExcludedBasis::CostBasisAssumedBase)),
            ),
        ]);
        let a = allocation(&pf, None, true, true);
        assert_eq!(a.untargeted, vec!["Stocks", "Crypto"]);
        assert!(a.missing.is_empty());
        assert_eq!(a.excluded_value_basis, Some("cost_basis_assumed_base"));
        assert_eq!(a.excluded_positions, vec!["x", "y"]);
    }

    /// Partial data with every targeted class certainly inside its band, a
    /// 0% target with no holding, and enough cash: no band, missing-class or
    /// cash finding, and the cash check passes.
    #[test]
    fn partial_data_within_bands_and_enough_cash_pass() {
        let pf = portfolio(vec![
            priced("s", "Stocks", 450.0),
            priced("b", "Bonds", 450.0),
            PortfolioPosition::for_test(None, "Cash", 100.0, 1.0, PriceStatus::Live),
            unpriced("x", "Crypto", Some((50.0, ExcludedBasis::LastPrice))),
        ]);
        let pol = policy(
            "[constraints]\nminimum_cash_amount = 50.0\n\
             [[allocations]]\nasset_class = \"Stocks\"\ntarget_percent = 45.0\n\
             [[allocations]]\nasset_class = \"Bonds\"\ntarget_percent = 45.0\n\
             [[allocations]]\nasset_class = \"Cash\"\ntarget_percent = 10.0\n\
             [[allocations]]\nasset_class = \"Gold\"\ntarget_percent = 0.0\n",
        );
        let check = check_policy(&pf, &pol);
        let c = codes(&check);
        // Stocks is 40.91–45 % against 40–50 %: inside whatever crypto is worth.
        for code in [
            "allocation_out_of_band",
            "possible_breach",
            "missing_target_class",
            "cash_below_minimum_amount",
        ] {
            assert!(!c.contains(&code), "{code} in {c:?}");
        }
        assert!(c.contains(&"checks_incomplete"), "{c:?}");
        let cash = check
            .checks
            .iter()
            .find(|r| r.code == "cash_below_minimum_amount")
            .unwrap();
        assert!(cash.passed);
    }

    /// 10 shares at 150 pence and a fee of 500 pence cost 20 pounds.
    #[test]
    fn transactions_in_pence_are_converted_to_pounds() {
        let transaction = |quote_currency: &str, base: &str| {
            let mut position = priced("a", "Stocks", 150.0);
            position.price_currency = Some(quote_currency.to_string());
            position.purchases = vec![Purchase {
                date: Some("2026-01-02".to_string()),
                quantity: dec(10.0),
                price: Some(dec(150.0)),
                fees: Some(dec(500.0)),
                estimated_price: None,
            }];
            transactions(&portfolio(vec![position]), base, None).remove(0)
        };
        for currency in ["GBp", "GBX"] {
            let pence = transaction(currency, "GBP");
            assert_eq!(pence.amount, Some(2000.0));
            assert_eq!(pence.currency.as_deref(), Some(currency));
            assert_eq!(pence.amount_base, Some(20.0));
        }
        assert_eq!(transaction("gbp", "GBP").amount_base, Some(2000.0));
        // There is no rate for the day of the purchase.
        assert_eq!(transaction("GBp", "EUR").amount_base, None);
    }
}
