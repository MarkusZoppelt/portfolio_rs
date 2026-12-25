//! The points of the chart on the first tab.

use chrono::{DateTime, Utc};
use futures::future::join_all;

use super::live::LiveData;
use crate::money::{to_f64, Decimal};
use crate::portfolio::Portfolio;
use crate::position::{parse_purchase_date, PriceStatus};
use crate::services::quotes::AnyProvider;

/// Returns the total purchase cost for each week, and the current value at the
/// end.
///
/// This is shown while past prices are not available.
pub(super) fn cumulative_invested_series(
    portfolio: &Portfolio,
    now: DateTime<Utc>,
) -> Vec<(f64, f64)> {
    // `(date, invested)` of every dated, priced purchase, oldest first.
    let mut purchase_events: Vec<(DateTime<Utc>, f64)> = portfolio
        .positions
        .iter()
        // Without an exchange rate, the cost in the base currency is unknown.
        .filter(|position| position.price_status() != PriceStatus::FxUnavailable)
        .flat_map(|position| {
            let fx = position.fx_factor_dec();
            position.purchases().iter().map(move |p| (p, fx))
        })
        .filter_map(|(purchase, fx)| {
            let date = parse_purchase_date(purchase.date.as_deref()?)?;
            let price = purchase.effective_price()?;
            let invested = (price > Decimal::ZERO && purchase.quantity > Decimal::ZERO)
                .then(|| to_f64(purchase.quantity.saturating_mul(price).saturating_mul(fx)))?;
            // A product that underflows to zero adds nothing to the curve.
            (invested > 0.0).then_some((date, invested))
        })
        .collect();
    purchase_events.sort_by_key(|event| event.0);
    let Some(&(earliest_date, _)) = purchase_events.first() else {
        return vec![];
    };

    // Weekly points of the cumulative invested amount, from the earliest purchase to now
    let mut weekly_data = Vec::new();
    let mut cumulative_invested = 0.0;
    let mut events = purchase_events.iter().peekable();
    let mut current_date = earliest_date;
    let mut week_index: usize = 0;

    while current_date <= now {
        // Add all purchases that happened before or on this date
        while let Some((_, invested)) = events.next_if(|(date, _)| *date <= current_date) {
            cumulative_invested += invested;
        }

        // Every event is positive and the first week holds the earliest one.
        weekly_data.push((week_index as f64, cumulative_invested));

        current_date += chrono::Duration::days(7);
        week_index += 1;
    }

    // Add current portfolio value as the final point
    let current_value = portfolio.total_value();
    if current_value > 0.0 {
        weekly_data.push((week_index as f64, current_value));
    }

    weekly_data
}

/// The largest number of weeks in the chart. This is about one and a half
/// years.
const MAX_CHART_WEEKS: usize = 78;

/// A ticker position in the weekly chart.
///
/// `amount` is the quantity times the current exchange rate. Multiplied by a
/// price in the quote currency, it gives a value in the base currency. `spot`
/// is the current price in the quote currency.
#[derive(Debug, Clone, Copy)]
pub(super) struct Holding {
    pub(super) amount: f64,
    pub(super) spot: f64,
}

/// Picks `weeks` prices from `closes` at even distances.
///
/// Returns `None` if there are no prices.
pub(super) fn sample_weekly(closes: &[f64], weeks: usize) -> Option<Vec<f64>> {
    let last = closes.len().checked_sub(1)?;
    let steps = weeks.saturating_sub(1).max(1) as f64;
    Some(
        (0..weeks)
            .map(|w| closes[(((w as f64 / steps) * last as f64).round() as usize).min(last)])
            .collect(),
    )
}

/// Returns the value of the portfolio for each week.
///
/// `cash` is added to every week. It also includes manual positions, because
/// their past values are not known. `histories` has the same order as
/// `holdings`. A holding without past prices counts with its current price.
pub(super) fn weekly_values(
    cash: f64,
    holdings: &[Holding],
    histories: &[Option<Vec<f64>>],
    weeks: usize,
) -> Vec<f64> {
    let mut totals = vec![cash; weeks];
    for (holding, history) in holdings.iter().zip(histories) {
        let prices = history
            .as_deref()
            .and_then(|closes| sample_weekly(closes, weeks))
            .unwrap_or_else(|| vec![holding.spot; weeks]);
        for (total, price) in totals.iter_mut().zip(prices) {
            *total += price * holding.amount;
        }
    }
    totals
}

/// Weekly portfolio value from the first dated purchase to `now`.
///
/// Prices come from one history request per ticker. The last point is the
/// current total. Past weeks use the quantities and exchange rates of today.
/// Positions without a price or exchange rate are left out, as in the total.
pub(super) async fn compute_weekly_series_batch<L: LiveData>(
    portfolio: &Portfolio,
    live: &L,
    now: DateTime<Utc>,
) -> Vec<(f64, f64)> {
    let earliest = portfolio
        .positions
        .iter()
        .flat_map(|position| position.purchases())
        .filter_map(|purchase| parse_purchase_date(purchase.date.as_deref()?))
        .min();
    let Some(earliest) = earliest else {
        return vec![];
    };
    // A purchase dated in the future counts as this week.
    let elapsed_days = (now - earliest).num_days().max(0);
    let total_weeks = ((elapsed_days / 7) as usize + 1).min(MAX_CHART_WEEKS);

    let mut cash_sum = 0.0_f64;
    let mut tickers: Vec<&str> = Vec::new();
    let mut holdings: Vec<Holding> = Vec::new();
    for position in portfolio.positions.iter().filter(|p| p.has_market_price()) {
        if let Some(ticker) = position.ticker() {
            tickers.push(ticker);
            holdings.push(Holding {
                amount: to_f64(position.value_at(Decimal::ONE)),
                spot: position.market_price(),
            });
        } else {
            cash_sum += position.balance();
        }
    }

    // Offline and fixture quote modes never reach Yahoo, not even for charts.
    let histories: Vec<Option<Vec<f64>>> = if live.fetches_history() {
        join_all(
            tickers
                .iter()
                .map(|ticker| live.history(ticker, earliest, now)),
        )
        .await
    } else {
        vec![None; tickers.len()]
    };

    // `total_weeks` is at least 1, so the series is never empty.
    let mut series: Vec<(f64, f64)> = weekly_values(cash_sum, &holdings, &histories, total_weeks)
        .into_iter()
        .enumerate()
        .map(|(w, total)| (w as f64, total)) // weeks since start
        .collect();

    // Ensure the final point equals the current live total
    let current_value = portfolio.total_value();
    if let Some(last) = series.last_mut().filter(|_| current_value > 0.0) {
        last.1 = current_value;
    }

    series
}

/// Returns `true` if the chart may load past prices from Yahoo Finance.
///
/// This is only the case if Yahoo Finance is also the source of the quotes.
pub(super) fn fetches_yahoo_history(quotes: &AnyProvider) -> bool {
    matches!(quotes, AnyProvider::Yahoo)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::test_support::{now, portfolio, FixtureLive, POSITIONS};
    use chrono::TimeZone;

    /// `positions` parsed without quotes: tickers stay unvalued.
    fn unvalued(positions: &str) -> Portfolio {
        let mut portfolio = Portfolio::new();
        for position in crate::position::positions_from_str(positions).unwrap() {
            portfolio.add_position(position);
        }
        portfolio
    }

    #[tokio::test]
    async fn invested_series_accumulates_purchases_weekly() {
        let data = cumulative_invested_series(&portfolio(POSITIONS).await, now());
        // 2025-01-06 to 2025-06-02 is 21 weeks: 22 weekly points plus the current value.
        assert_eq!(data.len(), 23);
        assert_eq!(data[0], (0.0, 400.0)); // first SPY at its estimated close
        assert_eq!(data[3], (3.0, 400.0));
        assert_eq!(data[4], (4.0, 1400.0)); // + 10 TLT at 100
        assert_eq!(data[8], (8.0, 1850.0)); // + 1 SPY at 450
        assert_eq!(data[21], (21.0, 1850.0));
        assert_eq!(data[22], (22.0, 3100.0)); // current total
    }

    #[test]
    fn invested_series_needs_dated_priced_purchases() {
        let undated = unvalued(
            r#"[{"Ticker": "SPY", "AssetClass": "Stocks", "Amount": 1,
                 "Purchases": [{"Quantity": 1, "Price": 10}, {"Date": "2025-01-01", "Quantity": 1}]}]"#,
        );
        assert!(cumulative_invested_series(&undated, now()).is_empty());

        // An unreadable date, a sale, and a product that underflows Decimal
        // to zero (1e-15 × 1e-15) invest nothing.
        let nothing = unvalued(
            r#"[{"Ticker": "SPY", "AssetClass": "Stocks", "Amount": 1,
                 "Purchases": [{"Date": "someday", "Quantity": 1, "Price": 10},
                               {"Date": "2025-01-01", "Quantity": -1, "Price": 10},
                               {"Date": "2025-01-01", "Quantity": 0.000000000000001,
                                "Price": 0.000000000000001}]}]"#,
        );
        assert!(cumulative_invested_series(&nothing, now()).is_empty());
    }

    #[test]
    fn invested_series_skips_the_current_value_when_unvalued() {
        let unpriced = unvalued(
            r#"[{"Ticker": "SPY", "AssetClass": "Stocks", "Amount": 1,
                 "Purchases": [{"Date": "2025-05-26", "Quantity": 1, "Price": 10}]}]"#,
        );
        assert_eq!(
            cumulative_invested_series(&unpriced, now()),
            vec![(0.0, 10.0), (1.0, 10.0)]
        );
    }

    #[tokio::test]
    async fn weekly_series_without_history_uses_spot_prices() {
        let series =
            compute_weekly_series_batch(&portfolio(POSITIONS).await, &FixtureLive::new(), now())
                .await;
        assert_eq!(series.len(), 22);
        assert!(series.iter().all(|&(_, total)| total == 3100.0));
        assert_eq!(series[21].0, 21.0);
    }

    #[tokio::test]
    async fn weekly_series_samples_fetched_history() {
        let mut live = FixtureLive::new();
        live.fetch_history = true;
        live.histories.insert("SPY".to_string(), vec![400.0, 500.0]);
        let series = compute_weekly_series_batch(&portfolio(POSITIONS).await, &live, now()).await;
        // Week 0: SPY at 400 (2 units), the others at spot, plus 1000 cash.
        assert_eq!(series[0], (0.0, 2900.0));
        // The last point is the live total.
        assert_eq!(series[21], (21.0, 3100.0));
    }

    /// Prices that never moved must give a flat chart at the current total,
    /// also for foreign tickers, manual holdings (valued at `Amount`, not at
    /// their purchase quantity) and cash with old deposits.
    #[tokio::test]
    async fn charts_use_the_base_currency_and_current_values() {
        let quotes = crate::FixtureProvider::from_json(
            r#"{"latest": {"SPY": {"price": 500.0, "currency": "USD"},
                           "NOFX": {"price": 7.0, "currency": "JPY"},
                           "EURUSD=X": {"price": 2.0}}}"#,
        )
        .unwrap();
        let positions = r#"[
          {"Ticker": "SPY", "AssetClass": "Stocks", "Amount": 2,
           "Purchases": [{"Date": "2025-05-19", "Quantity": 2, "Price": 400}]},
          {"Ticker": "NOFX", "AssetClass": "Stocks", "Amount": 1,
           "Purchases": [{"Date": "2025-05-19", "Quantity": 1, "Price": 7}]},
          {"Name": "House", "AssetClass": "RealEstate", "Amount": 6000,
           "Purchases": [{"Date": "2025-05-19", "Quantity": 1, "Price": 5000}]},
          {"Name": "Cash", "AssetClass": "Cash", "Amount": 300,
           "Purchases": [{"Date": "2025-05-19", "Quantity": 100}]}]"#;
        let (portfolio, _) = crate::create_live_portfolio_with(
            std::sync::Arc::new(quotes),
            positions.to_string(),
            "EUR",
            false,
        )
        .await;
        let mut live = FixtureLive::new();
        live.fetch_history = true;
        live.histories.insert("SPY".to_string(), vec![500.0; 10]);
        live.histories.insert("NOFX".to_string(), vec![7.0; 10]);
        // 2 × 500 USD at 2 USD per EUR, 6000 and 300.
        let total = 6800.0;
        assert_eq!(portfolio.total_value(), total);
        assert_eq!(
            compute_weekly_series_batch(&portfolio, &live, now()).await,
            vec![(0.0, total), (1.0, total), (2.0, total)]
        );
        // Invested: 2 × 400 USD and 5000, then the current total.
        let invested = cumulative_invested_series(&portfolio, now());
        assert_eq!(invested[0], (0.0, 5400.0));
        assert_eq!(invested.last(), Some(&(3.0, total)));
    }

    #[tokio::test]
    async fn weekly_series_is_capped_and_handles_future_dates() {
        let live = FixtureLive::new();
        let portfolio = portfolio(POSITIONS).await;
        let later = Utc.with_ymd_and_hms(2030, 1, 1, 0, 0, 0).unwrap();
        assert_eq!(
            compute_weekly_series_batch(&portfolio, &live, later)
                .await
                .len(),
            MAX_CHART_WEEKS
        );
        let before = Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap();
        assert_eq!(
            compute_weekly_series_batch(&portfolio, &live, before).await,
            vec![(0.0, 3100.0)]
        );
    }

    #[tokio::test]
    async fn weekly_series_needs_a_dated_purchase_and_keeps_zero_totals() {
        let live = FixtureLive::new();
        let undated = unvalued(r#"[{"Name": "Cash", "AssetClass": "Cash", "Amount": 5}]"#);
        assert!(compute_weekly_series_batch(&undated, &live, now())
            .await
            .is_empty());

        let unpriced = unvalued(
            r#"[{"Ticker": "SPY", "AssetClass": "Stocks", "Amount": 1,
                 "Purchases": [{"Date": "2025-05-26", "Quantity": 1}]}]"#,
        );
        assert_eq!(
            compute_weekly_series_batch(&unpriced, &live, now()).await,
            vec![(0.0, 0.0), (1.0, 0.0)]
        );
    }

    #[test]
    fn test_sample_weekly_spreads_over_history() {
        assert_eq!(sample_weekly(&[], 3), None);
        assert_eq!(sample_weekly(&[5.0], 3), Some(vec![5.0, 5.0, 5.0]));
        assert_eq!(
            sample_weekly(&[1.0, 2.0, 3.0, 4.0, 5.0], 3),
            Some(vec![1.0, 3.0, 5.0])
        );
    }

    #[test]
    fn test_weekly_values_keeps_holdings_aligned_with_histories() {
        let holdings = [
            Holding {
                amount: 2.0,
                spot: 10.0,
            },
            Holding {
                amount: 3.0,
                spot: 99.0,
            },
        ];
        // The first ticker has no history (or no quotes): it must fall back to
        // its own spot price without shifting the second ticker's prices.
        for missing in [None, Some(vec![])] {
            let histories = [missing, Some(vec![1.0, 2.0])];
            assert_eq!(
                weekly_values(100.0, &holdings, &histories, 2),
                vec![100.0 + 2.0 * 10.0 + 3.0, 100.0 + 2.0 * 10.0 + 6.0]
            );
        }
    }

    #[test]
    fn test_chart_history_respects_quote_mode() {
        assert!(fetches_yahoo_history(&AnyProvider::Yahoo));
        assert!(!fetches_yahoo_history(&AnyProvider::Offline));
        assert!(!fetches_yahoo_history(
            &AnyProvider::Fixture(Box::default())
        ));
    }
}
