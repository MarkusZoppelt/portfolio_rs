//! A list of positions and the figures for all of them together.
//!
//! Values are in the base currency. Positions without a usable price are left
//! out of every total. [`Portfolio::positions_without_price`] returns them, so
//! that a program can tell the user what is missing.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::fmt::Write as _;

use chrono::prelude::*;
use chrono::Duration;
use comfy_table::presets::UTF8_FULL;
use comfy_table::{Attribute, Cell, CellAlignment, Color as TColor, ContentArrangement, Table};
use eyre::{bail, Result};
use futures::future::join_all;
use piechart::{Chart, Color};

use crate::money::{dec, div, percent_change, percent_of, saturating_sum, to_f64, Decimal};
use crate::policy::is_same_asset_class;
use crate::position::{PortfolioPosition, PriceStatus};
use crate::services::quotes::{AnyProvider, QuoteError, QuoteProvider};

/// A list of positions, normally with live prices.
///
/// Use [`create_live_portfolio`](crate::create_live_portfolio) to create one
/// from a portfolio file.
#[derive(Debug, Clone)]
pub struct Portfolio {
    /// The positions, in the order of the file unless they were sorted.
    pub positions: Vec<PortfolioPosition>,
    /// Whether the prices come from a fixture instead of a real quote source.
    pub quotes_fixture: bool,
}

impl Default for Portfolio {
    fn default() -> Self {
        Self::new()
    }
}

impl Portfolio {
    /// Creates an empty portfolio.
    pub fn new() -> Portfolio {
        Portfolio {
            positions: Vec::new(),
            quotes_fixture: false,
        }
    }

    /// Adds a position at the end.
    pub fn add_position(&mut self, position: PortfolioPosition) {
        self.positions.push(position);
    }

    /// Sorts the positions by value, largest first.
    pub fn sort_positions_by_value_desc(&mut self) {
        self.positions.sort_by(|a, b| {
            b.balance()
                .partial_cmp(&a.balance())
                .unwrap_or(Ordering::Equal)
        });
    }

    /// Returns the total value in the base currency.
    pub fn total_value(&self) -> f64 {
        to_f64(self.total_value_dec())
    }

    /// Returns [`Portfolio::total_value`] as a [`Decimal`].
    pub fn total_value_dec(&self) -> Decimal {
        saturating_sum(self.positions.iter().map(PortfolioPosition::balance_dec))
    }

    /// Returns the positions that have a ticker and a current price.
    fn market_priced_securities(&self) -> impl Iterator<Item = &PortfolioPosition> {
        self.positions
            .iter()
            .filter(|position| position.ticker().is_some() && position.has_market_price())
    }

    /// Returns the total value of all positions that have a ticker and a current
    /// price.
    pub fn current_securities_value(&self) -> f64 {
        to_f64(saturating_sum(
            self.market_priced_securities()
                .map(PortfolioPosition::balance_dec),
        ))
    }

    /// Returns the invested amount and the unrealized profit or loss.
    ///
    /// Both cover the same positions. Cash and positions without a price or
    /// without a complete cost basis are left out. See
    /// [`Portfolio::positions_without_cost_basis`].
    pub fn cost_basis_totals(&self) -> (f64, f64) {
        let (invested, pnl) = self.cost_basis_totals_dec();
        (to_f64(invested), to_f64(pnl))
    }

    /// Returns [`Portfolio::cost_basis_totals`] as [`Decimal`] values.
    pub fn cost_basis_totals_dec(&self) -> (Decimal, Decimal) {
        let mut invested = Decimal::ZERO;
        let mut pnl = Decimal::ZERO;
        for position in &self.positions {
            if position.is_cash() || !position.has_market_price() {
                continue;
            }
            if let (Some(inv), Some(p)) = (position.total_invested_dec(), position.pnl_dec()) {
                invested = invested.saturating_add(inv);
                pnl = pnl.saturating_add(p);
            }
        }
        (invested, pnl)
    }

    /// Returns the positions that have a value but no known purchase cost.
    ///
    /// They have no purchases, or a purchase without a price. Cash is not
    /// included.
    pub fn positions_without_cost_basis(&self) -> Vec<&PortfolioPosition> {
        self.positions
            .iter()
            .filter(|p| !p.is_cash() && p.has_market_price() && p.total_invested_dec().is_none())
            .filter(|p| p.amount() > 0.0)
            .collect()
    }

    /// Returns the total value, the parts for cash and securities, and the total
    /// at the previous close.
    pub fn value_breakdown(&self) -> ValueBreakdown {
        let mut breakdown = ValueBreakdown::default();
        for position in &self.positions {
            let value = position.balance_dec();
            let previous_day = position.previous_day_value_dec();
            breakdown.total = breakdown.total.saturating_add(value);
            if position.is_cash() {
                breakdown.cash = breakdown.cash.saturating_add(value);
            } else {
                breakdown.securities = breakdown.securities.saturating_add(value);
            }
            breakdown.previous_day = breakdown.previous_day.saturating_add(previous_day);
        }
        breakdown
    }

    /// Returns the unrealized profit or loss in percent of the invested amount.
    ///
    /// Returns 0 if no purchase cost is known.
    pub fn hist_percent(&self) -> f64 {
        let (invested, pnl) = self.cost_basis_totals_dec();
        percent_of(pnl, invested).map_or(0.0, to_f64)
    }

    /// Returns the change since the previous close for each position where it is
    /// known.
    pub fn day_movers(&self) -> Vec<Mover<String>> {
        self.positions
            .iter()
            .filter_map(|position| {
                let pct = position.daily_variation_percent()?;
                let pnl = position.day_pnl_dec()?;
                Some((position.display_name().to_string(), pct, to_f64(pnl)))
            })
            .collect()
    }

    /// Returns what the current market positions were worth on `date`.
    ///
    /// This uses the current quantities and exchange rates. Positions without a
    /// price on that date are left out.
    ///
    /// # Errors
    ///
    /// Returns an error if requests failed and no price could be loaded at all.
    pub async fn historic_securities_value(&self, date: DateTime<Utc>) -> Result<f64> {
        Ok(self.historic_and_current_securities_value(date).await?.0)
    }

    /// Returns [`Portfolio::historic_securities_value`] with prices from
    /// `provider`.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Portfolio::historic_securities_value`].
    pub async fn historic_securities_value_with<P: QuoteProvider>(
        &self,
        provider: &P,
        date: DateTime<Utc>,
    ) -> Result<f64> {
        Ok(self
            .historic_and_current_securities_value_with(provider, date)
            .await?
            .0)
    }

    /// Returns what the current market positions were worth on `date` and what
    /// they are worth now.
    ///
    /// Both values contain the same positions, so they can be compared. A
    /// position without a price on `date` is missing from both.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Portfolio::historic_securities_value`].
    pub async fn historic_and_current_securities_value(
        &self,
        date: DateTime<Utc>,
    ) -> Result<(f64, f64)> {
        self.historic_and_current_securities_value_with(AnyProvider::configured(), date)
            .await
    }

    /// Returns [`Portfolio::historic_and_current_securities_value`] with prices
    /// from `provider`.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Portfolio::historic_securities_value`].
    pub async fn historic_and_current_securities_value_with<P: QuoteProvider>(
        &self,
        provider: &P,
        date: DateTime<Utc>,
    ) -> Result<(f64, f64)> {
        let positions: Vec<&PortfolioPosition> = self.market_priced_securities().collect();
        let tasks = positions
            .iter()
            .filter_map(|position| position.ticker())
            .map(|ticker| provider.close_before(ticker, date));
        let results = join_all(tasks).await;
        historic_and_current_from(positions, results)
    }

    /// Returns the positions whose value is not known.
    pub fn positions_without_price(&self) -> Vec<&PortfolioPosition> {
        self.positions
            .iter()
            .filter(|position| !position.has_market_price())
            .collect()
    }

    /// Returns `true` if the total covers everything that is held.
    ///
    /// A position without any units is worth nothing, even without a price.
    pub(crate) fn is_total_known(&self) -> bool {
        let mut unpriced = self.positions_without_price().into_iter();
        unpriced.all(|position| position.amount() == 0.0)
    }

    /// Returns the share of each asset class in the total value, in percent.
    ///
    /// Upper and lower case do not matter. If a portfolio contains both
    /// `Stocks` and `stocks`, the result has one entry, named like the first
    /// of them in the portfolio. Positions without a market price are left
    /// out. The map is empty if the total value is not positive.
    pub fn allocation(&self) -> HashMap<String, f64> {
        let total_value = self.total_value_dec();
        if total_value <= Decimal::ZERO {
            return HashMap::new();
        }

        // Sum the balances first, then compute one percentage per class. The
        // key is the lowercase name, the value holds the name to report.
        let mut balances: HashMap<String, (String, Decimal)> = HashMap::new();
        for position in &self.positions {
            if !position.has_market_price() {
                continue;
            }
            let class = position.asset_class();
            let (_, balance) = balances
                .entry(class.to_lowercase())
                .or_insert_with(|| (class.to_string(), Decimal::ZERO));
            *balance = balance.saturating_add(position.balance_dec());
        }
        balances
            .into_values()
            .map(|(class, balance)| {
                let percentage = div(balance.saturating_mul(Decimal::ONE_HUNDRED), total_value)
                    .unwrap_or(Decimal::ZERO);
                (class, to_f64(percentage))
            })
            .collect()
    }

    /// Prints the table of positions. `include_sum` adds a summary and a total
    /// row.
    pub fn print(&self, include_sum: bool) {
        print!("{}", self.render(include_sum));
    }

    /// Returns the text that [`Portfolio::print`] prints.
    pub fn render(&self, include_sum: bool) -> String {
        let mut out = String::new();
        let mut table = styled_table(
            TABLE_WIDTH,
            &[
                "Name", "Class", "Quantity", "Avg Cost", "Invested", "Price", "Value", "PnL",
                "%Hist", "%Day",
            ],
        );

        for position in &self.positions {
            let is_cash = position.is_cash();
            // Cash has no cost basis, PnL or returns.
            let unless_cash = |v: Option<f64>| v.filter(|_| !is_cash);
            let money_or_dash =
                |v: Option<f64>| v.map_or_else(|| "-".to_string(), |v| format!("{v:.2}"));

            let price = position.market_price();
            // Show the quote currency whenever it is converted (or cannot be).
            let price_ccy = match position.price_status() {
                PriceStatus::FxUnavailable => position.price_currency(),
                _ if position.fx_rate().is_some() => position.price_currency(),
                _ => None,
            };
            let price_str = if is_cash {
                "-".to_string()
            } else if position.price_status() == PriceStatus::FxUnavailable && price > 0.0 {
                format!("{price:.2} {}", price_ccy.unwrap_or_default())
            } else if position.ticker().is_none() {
                // A manual holding is valued by hand. It has no price.
                "-".to_string()
            } else if !position.has_market_price() {
                "n/a".to_string()
            } else if let Some(ccy) = price_ccy {
                format!("{price:.2} {ccy}")
            } else {
                format!("{price:.2}")
            };
            let value_str = if position.has_market_price() {
                format!("{:.2}", position.market_value())
            } else {
                "n/a".to_string()
            };

            let asset_class = position.asset_class();
            table.add_row(vec![
                Cell::new(position.display_name()),
                Cell::new(asset_class).fg(asset_class_color(asset_class)),
                right(format!("{:.4}", to_f64(position.quantity_dec()))),
                right(money_or_dash(unless_cash(position.average_cost()))),
                right(money_or_dash(unless_cash(position.total_invested()))),
                right(price_str),
                right(value_str),
                signed_money_or_dash(unless_cash(position.pnl())),
                signed_pct_or_dash(unless_cash(position.historic_variation_percent())),
                signed_pct_or_dash(unless_cash(position.daily_variation_percent())),
            ]);
        }

        if include_sum {
            let breakdown = self.value_breakdown();
            // Broker-style overview summary above balances
            let _ = writeln!(out, "{}", self.overview_table(&breakdown));

            // Cash is excluded: a cash balance is neither a gain nor a loss.
            let (total_invested, total_pnl) = self.cost_basis_totals();
            let bold = |cell: Cell| cell.add_attribute(Attribute::Bold);
            table.add_row(vec![
                bold(Cell::new("TOTAL")),
                Cell::new(""),
                Cell::new(""),
                Cell::new(""),
                bold(right(format!("{total_invested:.2}"))),
                right(""),
                bold(right(format!("{:.2}", to_f64(breakdown.total)))),
                bold(signed_money(total_pnl)),
                bold(signed_pct(self.hist_percent())),
                bold(signed_pct(breakdown.day_percent())),
            ]);
        }

        let _ = writeln!(out, "{table}");

        let (no_fx, no_price): (Vec<_>, Vec<_>) = self
            .positions_without_price()
            .into_iter()
            .partition(|position| position.price_status() == PriceStatus::FxUnavailable);
        let mut warn = |positions: &[&PortfolioPosition], what: &str| {
            if positions.is_empty() {
                return;
            }
            let labels = positions
                .iter()
                .map(|position| position.ticker().unwrap_or_else(|| position.display_name()))
                .collect::<Vec<_>>()
                .join(", ");
            let _ = writeln!(
                out,
                "Warning: {} position(s) {what}: {labels}",
                positions.len()
            );
        };
        warn(&no_price, "without market price excluded from totals");
        warn(
            &self.positions_without_cost_basis(),
            "without complete cost basis excluded from invested/PnL",
        );
        warn(
            &no_fx,
            "without FX rate to the base currency excluded from totals",
        );
        out
    }

    /// Creates the summary table for [`Portfolio::render`] and
    /// [`Portfolio::render_performance_with`].
    fn overview_table(&self, breakdown: &ValueBreakdown) -> Table {
        // Inception invested and PnL. Cash is neither a gain nor a loss:
        // do not subtract invested from total value (which includes cash).
        let (total_invested, unrealized_pnl) = self.cost_basis_totals();
        let mut overview = styled_table(
            TABLE_WIDTH,
            &[
                "Total",
                "Securities",
                "Cash",
                "Invested",
                "Unreal. PnL",
                "%PnL",
                "Day PnL",
                "%Day",
            ],
        );
        overview.add_row(vec![
            right(format!("{:.2}", to_f64(breakdown.total))),
            right(format!("{:.2}", to_f64(breakdown.securities))),
            right(format!("{:.2}", to_f64(breakdown.cash))),
            right(if total_invested > 0.0 {
                format!("{total_invested:.2}")
            } else {
                "-".to_string()
            }),
            signed_money(unrealized_pnl),
            signed_pct(self.hist_percent()),
            signed_money(breakdown.day_pnl()),
            // 1D: whole priced portfolio (incl. cash) vs. its previous-close value.
            // Both sides contain the same positions, cash at an unchanged value.
            signed_pct(breakdown.day_percent()),
        ]);
        overview
    }

    /// Returns [`Portfolio::allocation`] as a list, largest share first.
    ///
    /// Classes with equal shares are sorted by name.
    pub fn sorted_allocation(&self) -> Vec<(String, f64)> {
        let mut allocation: Vec<_> = self.allocation().into_iter().collect();
        allocation.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        allocation
    }

    /// Prints the share of each asset class.
    pub fn print_allocation(&self) {
        print!("{}", self.render_allocation());
    }

    /// Returns the text that [`Portfolio::print_allocation`] prints.
    pub fn render_allocation(&self) -> String {
        let mut out = String::new();

        let _ = writeln!(out, "====================================");
        for (asset_class, percentage) in self.sorted_allocation() {
            let _ = writeln!(out, "{asset_class: >12} | {percentage: >10.2}");
        }
        out
    }

    /// Prints a pie chart of all positions. Prints nothing if the total is not
    /// positive.
    pub fn draw_pie_chart(&self) {
        let colors = [
            Color::Red,
            Color::Green,
            Color::Blue,
            Color::Yellow,
            Color::Cyan,
            Color::White,
            Color::Purple,
            Color::Black,
        ];
        let data: Vec<_> = self
            .positions
            .iter()
            .zip(colors.into_iter().cycle())
            .map(|(position, color)| piechart::Data {
                label: position.display_name().to_string(),
                value: position.balance() as f32,
                color: Some(color.into()),
                fill: '•',
            })
            .collect();
        // The chart needs a positive total.
        if data.iter().map(|slice| slice.value).sum::<f32>() <= 0.0 {
            return;
        }

        Chart::new()
            .legend(true)
            .radius(9)
            .aspect_ratio(3)
            .draw(&data);
    }

    /// Prints the returns for several periods and the largest price changes of
    /// the day.
    ///
    /// This reads the last stored total from the `database` directory in the
    /// current directory. Problems are printed as a warning.
    pub async fn print_performance(&self) {
        let db = match crate::services::persistence::open_db() {
            Ok(db) => db,
            Err(e) => {
                eprintln!("Warning: failed to open performance database: {e}");
                return;
            }
        };
        // Last stored total balance, 0.0 when none.
        let last_db: f64 = match &db.iter().last() {
            Some(Ok(last)) => String::from_utf8_lossy(&last.1).parse().unwrap_or(0.0),
            _ => 0.0,
        };
        print!(
            "{}",
            self.render_performance_with(AnyProvider::configured(), last_db, Utc::now())
                .await
        );
    }

    /// Returns the text that [`Portfolio::print_performance`] prints.
    ///
    /// `last_db` is the last stored total, or 0 if there is none. `now` is the
    /// end of all periods.
    pub async fn render_performance_with<P: QuoteProvider>(
        &self,
        provider: &P,
        last_db: f64,
        now: DateTime<Utc>,
    ) -> String {
        let mut out = String::new();
        let breakdown = self.value_breakdown();

        // Period returns (1W, 1M, 3M, 6M, YTD, 1Y): market return of the
        // currently held, priced ticker positions at current quantities and
        // FX. Cash and ticker-less holdings are excluded on both sides, and
        // deposits, withdrawals and trades during the period are not
        // accounted for. Jan 1 is never ambiguous.
        let start_year = Utc.with_ymd_and_hms(now.year(), 1, 1, 0, 0, 0).unwrap();
        let starts = [
            now - Duration::days(7),
            now - Duration::days(30),
            now - Duration::days(90),
            now - Duration::days(182),
            start_year,
            now - Duration::days(365),
        ];
        let mut market_returns = Vec::with_capacity(starts.len());
        for start in starts {
            let values = self
                .historic_and_current_securities_value_with(provider, start)
                .await;
            market_returns.push(
                values
                    .ok()
                    .and_then(|(historic, current)| period_return_percent(current, historic)),
            );
        }

        // "Since": total (incl. cash) vs. the last stored total balance. Both
        // are totals, but deposits and withdrawals in between are not accounted for.
        // A total without some of the positions cannot be compared.
        let since_last_check_percent = if !self.is_total_known() {
            None
        } else if last_db.is_finite() {
            Some(percent_change(breakdown.total, dec(last_db)).map_or(0.0, to_f64))
        } else {
            Some(0.0)
        };

        let mut periods = styled_table(
            TABLE_WIDTH,
            &["1D", "1W", "1M", "3M", "6M", "YTD", "1Y", "Since"],
        );
        let mut row = vec![signed_pct(breakdown.day_percent())];
        row.extend(market_returns.into_iter().map(signed_pct_or_dash));
        row.push(signed_pct_or_dash(since_last_check_percent));
        periods.add_row(row);

        // Top movers today
        let (gainers, losers) = top_movers(self.day_movers(), 3);

        let _ = writeln!(out, "{}", self.overview_table(&breakdown));
        let _ = writeln!(out, "{periods}");
        if !gainers.is_empty() {
            let _ = writeln!(out, "{}", movers_table("Top Gainers", &gainers));
        }
        if !losers.is_empty() {
            let _ = writeln!(out, "{}", movers_table("Top Losers", &losers));
        }
        out
    }
}

/// Returns the share of `asset_class` in an allocation, ignoring case.
///
/// `allocation` is the result of [`Portfolio::allocation`]. A class that is not
/// in it has a share of 0.
pub(crate) fn asset_class_percent(allocation: &HashMap<String, f64>, asset_class: &str) -> f64 {
    allocation
        .iter()
        .find(|(class, _)| is_same_asset_class(class, asset_class))
        .map_or(0.0, |(_, percent)| *percent)
}

/// Returns how far a share is above (positive) or below (negative) its target.
///
/// The difference of two `f64` values is often a little off. A share that is
/// exactly at the edge of its tolerance would then count as outside.
pub(crate) fn drift(actual_percent: f64, target_percent: f64) -> f64 {
    to_f64(dec(actual_percent).saturating_sub(dec(target_percent)))
}

/// Calculates the past and the current value from the results of the price
/// requests.
///
/// `results` has the same order as `positions`. A position without a past price
/// is left out of both values. This includes "Bad Request" errors, which Yahoo
/// returns for dates before a company was listed. Other errors only matter if
/// no position has a past price.
fn historic_and_current_from(
    positions: Vec<&PortfolioPosition>,
    results: Vec<Result<f64, QuoteError>>,
) -> Result<(f64, f64)> {
    let mut errors = Vec::new();
    let mut closes = Vec::with_capacity(positions.len());
    for (position, close) in positions.iter().zip(results) {
        let label = position.ticker().unwrap_or(position.display_name());
        let close = match close {
            Ok(close) => Some(close),
            Err(QuoteError::Unavailable(_)) => None,
            Err(e) => {
                let err_str = format!("{e}");
                // Typically: not listed yet at `date`.
                if !err_str.contains("Bad Request") {
                    errors.push(format!(
                        "Error getting historic price data for {label}: {err_str}"
                    ));
                }
                None
            }
        };
        closes.push(close);
    }

    let (historic, current) = like_for_like_values(positions.into_iter().zip(closes));
    if historic <= 0.0 && !errors.is_empty() {
        bail!(
            "failed to get historic securities value: {}",
            errors.join("; ")
        );
    }
    Ok((historic, current))
}

const TABLE_WIDTH: u16 = 120;
const MOVERS_TABLE_WIDTH: u16 = 64;

/// Creates a table with a bold header.
fn styled_table(width: u16, header: &[&str]) -> Table {
    let mut table = Table::new();
    table
        .load_style(UTF8_FULL)
        .set_content_arrangement(ContentArrangement::Dynamic)
        .set_width(width)
        .set_header(
            header
                .iter()
                .map(|title| Cell::new(title).add_attribute(Attribute::Bold))
                .collect::<Vec<_>>(),
        );
    table
}

/// Creates a cell with text aligned to the right.
fn right(text: impl ToString) -> Cell {
    Cell::new(text).set_alignment(CellAlignment::Right)
}

/// Creates a cell that is green if `value` is at least 0 and red otherwise.
fn signed(value: f64, text: String) -> Cell {
    let color = if value >= 0.0 {
        TColor::Green
    } else {
        TColor::Red
    };
    right(text).fg(color)
}

fn signed_money(value: f64) -> Cell {
    signed(value, format!("{value:.2}"))
}

fn signed_pct(value: f64) -> Cell {
    signed(value, format!("{value:.2}%"))
}

fn signed_money_or_dash(value: Option<f64>) -> Cell {
    value.map_or_else(|| right("-"), signed_money)
}

fn signed_pct_or_dash(value: Option<f64>) -> Cell {
    value.map_or_else(|| right("-"), signed_pct)
}

fn asset_class_color(asset_class: &str) -> TColor {
    match asset_class.to_lowercase().as_str() {
        "crypto" => TColor::DarkYellow,
        "stocks" | "stock" => TColor::DarkBlue,
        "bonds" | "bond" => TColor::DarkRed,
        "commodities" | "commodity" => TColor::DarkMagenta,
        "gold" => TColor::Yellow,
        "cash" => TColor::DarkGreen,
        _ => TColor::White,
    }
}

/// Creates a table of the largest price changes.
fn movers_table(title: &str, movers: &[Mover<String>]) -> Table {
    let mut table = styled_table(MOVERS_TABLE_WIDTH, &[title, "%Day", "Day PnL"]);
    for (name, pct, pnl) in movers {
        table.add_row(vec![Cell::new(name), signed_pct(*pct), signed_money(*pnl)]);
    }
    table
}

/// Adds up the past and the current values of positions.
///
/// Each position is paired with its past price in the currency of the quote. A
/// position without a positive past price is left out of both sums.
fn like_for_like_values<'a>(
    pairs: impl IntoIterator<Item = (&'a PortfolioPosition, Option<f64>)>,
) -> (f64, f64) {
    let mut historic = Decimal::ZERO;
    let mut current = Decimal::ZERO;
    for (position, close) in pairs {
        let Some(close) = close.filter(|c| *c > 0.0) else {
            continue;
        };
        historic = historic.saturating_add(position.value_at(dec(close)));
        current = current.saturating_add(position.balance_dec());
    }
    (to_f64(historic), to_f64(current))
}

/// The parts of the total value. All amounts are in the base currency.
///
/// Created by [`Portfolio::value_breakdown`].
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ValueBreakdown {
    /// The total value.
    pub total: Decimal,
    /// The value of all cash positions.
    pub cash: Decimal,
    /// The value of all other positions.
    pub securities: Decimal,
    /// The total at the previous close. Positions without a previous close
    /// count with their current value.
    pub previous_day: Decimal,
}

impl ValueBreakdown {
    /// Returns the change of the total since the previous close.
    pub fn day_pnl(&self) -> f64 {
        to_f64(self.total.saturating_sub(self.previous_day))
    }

    /// Returns the change of the total since the previous close in percent.
    ///
    /// Returns 0 if the previous total was not positive.
    pub fn day_percent(&self) -> f64 {
        percent_change(self.total, self.previous_day).map_or(0.0, to_f64)
    }
}

/// The name of a position, its change since the previous close in percent, and
/// the same change in the base currency.
pub type Mover<T> = (T, f64, f64);

/// Returns the `n` largest gains and the `n` largest losses, in this order.
///
/// Each list starts with the largest change in percent. A position that did not
/// change is in neither.
///
/// # Examples
///
/// ```
/// use portfolio_rs::portfolio::top_movers;
///
/// let movers = vec![("A", 1.0, 10.0), ("B", -2.0, -5.0), ("C", 3.0, 1.0)];
/// let (gainers, losers) = top_movers(movers, 1);
/// assert_eq!(gainers, vec![("C", 3.0, 1.0)]);
/// assert_eq!(losers, vec![("B", -2.0, -5.0)]);
/// ```
pub fn top_movers<T: Clone>(movers: Vec<Mover<T>>, n: usize) -> (Vec<Mover<T>>, Vec<Mover<T>>) {
    let mut gainers: Vec<_> = movers.iter().filter(|m| m.1 > 0.0).cloned().collect();
    gainers.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(Ordering::Equal));
    gainers.truncate(n);
    let mut losers: Vec<_> = movers.into_iter().filter(|m| m.1 < 0.0).collect();
    losers.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(Ordering::Equal));
    losers.truncate(n);
    (gainers, losers)
}

/// Returns the change from `historic` to `current` in percent.
///
/// Returns `None` if `historic` is not positive or one of them is not a finite
/// number.
pub fn period_return_percent(current: f64, historic: f64) -> Option<f64> {
    if historic.is_finite() && current.is_finite() {
        percent_change(dec(current), dec(historic)).map(to_f64)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::position::{PortfolioPosition, PriceStatus, Purchase};

    fn with_purchase(
        mut position: PortfolioPosition,
        quantity: f64,
        price: f64,
    ) -> PortfolioPosition {
        position.purchases.push(Purchase {
            date: None,
            quantity: dec(quantity),
            price: Some(dec(price)),
            fees: None,
            estimated_price: None,
        });
        position
    }

    #[test]
    fn unavailable_position_excluded_from_totals_and_allocation() {
        let unavailable = PortfolioPosition::for_test(
            Some("SPY"),
            "Stocks",
            10.0,
            999.0,
            PriceStatus::Unavailable,
        );
        let bond = PortfolioPosition::for_test(Some("TLT"), "Bonds", 2.0, 50.0, PriceStatus::Live);
        let cash = PortfolioPosition::for_test(None, "Cash", 25.0, 0.0, PriceStatus::Live);

        assert_eq!(unavailable.balance(), 0.0);

        let mut portfolio = Portfolio::new();
        portfolio.add_position(unavailable);
        portfolio.add_position(bond);
        portfolio.add_position(cash);

        assert_eq!(portfolio.total_value(), 125.0);

        let missing = portfolio.positions_without_price();
        assert_eq!(missing.len(), 1);
        assert_eq!(missing[0].ticker(), Some("SPY"));

        let allocation = portfolio.allocation();
        assert!(!allocation.contains_key("Stocks"));
        assert!((allocation["Bonds"] - 80.0).abs() < 1e-9);
        assert!((allocation["Cash"] - 20.0).abs() < 1e-9);

        let mut only_missing = Portfolio::new();
        only_missing.add_position(PortfolioPosition::for_test(
            Some("BTC-USD"),
            "Crypto",
            1.0,
            50_000.0,
            PriceStatus::Unavailable,
        ));
        assert_eq!(only_missing.total_value(), 0.0);
        assert!(only_missing.allocation().is_empty());
    }

    #[test]
    fn test_sorted_allocation_breaks_ties_by_name() {
        let mut portfolio = Portfolio::new();
        for (class, amount) in [("C", 25.0), ("A", 25.0), ("D", 40.0), ("B", 10.0)] {
            portfolio.add_position(PortfolioPosition::for_test(
                None,
                class,
                amount,
                amount,
                PriceStatus::Live,
            ));
        }
        let classes = portfolio.sorted_allocation();
        let classes: Vec<&str> = classes.iter().map(|(class, _)| class.as_str()).collect();
        assert_eq!(classes, ["D", "A", "C", "B"]);
    }

    /// Values near the end of the Decimal range must not panic anywhere.
    #[tokio::test]
    async fn huge_values_saturate_in_every_report() {
        let positions = r#"[
          {"Ticker": "BIG", "AssetClass": "Stocks", "Amount": 1,
           "Purchases": [{"Date": "2024-01-05", "Quantity": 7e27, "Price": 7e27, "Fees": 7e28},
                         {"Date": "2024-01-06", "Quantity": 7e28, "Price": 1},
                         {"Date": "2024-01-07", "Quantity": -7e27, "Price": 7e27, "Fees": 7e28}]},
          {"Ticker": "GONE", "AssetClass": "Stocks", "Amount": 7e28, "Currency": "EUR",
           "Purchases": [{"Date": "2024-01-05", "Quantity": 7e28, "Price": 7e28}]},
          {"Name": "Cash", "AssetClass": "Cash", "Amount": 7e28},
          {"Name": "More", "AssetClass": "cash", "Amount": 7e28}]"#;
        let quotes = crate::FixtureProvider::from_json(
            r#"{"latest": {"BIG": {"price": 5e27, "previous_close": 1e27}}}"#,
        )
        .unwrap();
        let (portfolio, _) = crate::create_live_portfolio_with(
            std::sync::Arc::new(quotes),
            positions.to_string(),
            "EUR",
            false,
        )
        .await;
        let max = to_f64(Decimal::MAX);
        assert_eq!(portfolio.total_value(), max);
        assert_eq!(portfolio.value_breakdown().cash, Decimal::MAX);
        let policy = crate::policy::default_balanced_growth_policy();
        let context = crate::context::PortfolioContext::from_portfolio(&portfolio, "EUR", "");
        assert!(context.to_json().is_ok());
        let buffer = crate::context::CashBuffer::new(&portfolio, Some(&policy));
        assert_eq!(buffer.actual, max);
        let review = crate::review::Review::from_portfolio_and_policy(&portfolio, &policy, "EUR");
        assert_eq!(review.allocations.len(), 5);
        let simulation = crate::simulate::simulate_rebalance(&portfolio, &policy, "EUR");
        assert!(!simulation.scenarios.is_empty());
    }

    #[test]
    fn allocation_merges_spellings_of_a_class() {
        let mut portfolio = Portfolio::new();
        for (class, amount) in [("Öl", 60.0), ("öl", 20.0), ("Cash", 20.0)] {
            portfolio.add_position(PortfolioPosition::for_test(
                None,
                class,
                amount,
                0.0,
                PriceStatus::Live,
            ));
        }
        let allocation = portfolio.allocation();
        assert_eq!(allocation.len(), 2);
        assert_eq!(allocation["Öl"], 80.0);
        assert_eq!(asset_class_percent(&allocation, "ÖL"), 80.0);
        assert_eq!(asset_class_percent(&allocation, "Gold"), 0.0);
    }

    #[test]
    fn period_return_compares_like_with_like() {
        // Fake data: 1000 cash + 10 units of a ticker now at 110 (was 100).
        let security =
            PortfolioPosition::for_test(Some("FAKE"), "Stocks", 10.0, 110.0, PriceStatus::Live);
        let cash = PortfolioPosition::for_test(None, "Cash", 1000.0, 0.0, PriceStatus::Live);
        let unpriced =
            PortfolioPosition::for_test(Some("GONE"), "Stocks", 5.0, 0.0, PriceStatus::Unavailable);
        let unlisted =
            PortfolioPosition::for_test(Some("NEW"), "Stocks", 1.0, 500.0, PriceStatus::Live);
        let mut portfolio = Portfolio::new();
        for p in [security, cash, unpriced, unlisted] {
            portfolio.add_position(p);
        }

        // Cash and unpriced positions are not market-return candidates.
        let candidates: Vec<_> = portfolio
            .market_priced_securities()
            .map(|p| p.ticker().unwrap())
            .collect();
        assert_eq!(candidates, vec!["FAKE", "NEW"]);
        assert_eq!(portfolio.current_securities_value(), 1600.0);

        // NEW has no historic close at the start date: excluded on both sides.
        let positions: Vec<_> = portfolio.market_priced_securities().collect();
        let (historic, current) =
            like_for_like_values(positions.into_iter().zip([Some(100.0), None]));
        assert_eq!((historic, current), (1000.0, 1100.0));
        assert_eq!(period_return_percent(current, historic), Some(10.0));

        // The old basis (total incl. cash vs. securities-only historic) was wrong.
        assert_ne!(
            period_return_percent(portfolio.total_value(), historic),
            Some(10.0)
        );
    }

    #[test]
    fn period_return_handles_fx_and_empty_history() {
        let mut security =
            PortfolioPosition::for_test(Some("FAKEUS"), "Stocks", 2.0, 120.0, PriceStatus::Live);
        security.fx_rate = Some(dec(0.5));
        let (historic, current) = like_for_like_values([(&security, Some(100.0))]);
        assert_eq!((historic, current), (100.0, 120.0));
        assert_eq!(period_return_percent(current, historic), Some(20.0));

        assert_eq!(period_return_percent(100.0, 0.0), None);
        assert_eq!(like_for_like_values([(&security, Some(0.0))]), (0.0, 0.0));
    }

    #[test]
    fn cash_is_neither_gain_nor_loss() {
        // Winner: 10 @ 100, now 110. Invested 1000, PnL +100.
        let winner = with_purchase(
            PortfolioPosition::for_test(Some("UP"), "Stocks", 10.0, 110.0, PriceStatus::Live),
            10.0,
            100.0,
        );
        // Loser: 4 @ 80, now 50. Invested 320, PnL -120.
        let loser = with_purchase(
            PortfolioPosition::for_test(Some("DOWN"), "Stocks", 4.0, 50.0, PriceStatus::Live),
            4.0,
            80.0,
        );
        // Large cash balance. The old total-value-minus-invested basis counted this as profit.
        let cash = PortfolioPosition::for_test(None, "Cash", 5_000.0, 0.0, PriceStatus::Live);
        // Cash with a cost basis above its balance would be a loss if purchases were included.
        let cash_with_basis = with_purchase(
            PortfolioPosition::for_test(None, "CASH", 1_000.0, 0.0, PriceStatus::Live),
            1.0,
            1_500.0,
        );
        // Unpriced cost basis must not be booked as a total loss.
        let unpriced = with_purchase(
            PortfolioPosition::for_test(Some("GONE"), "Stocks", 5.0, 0.0, PriceStatus::Unavailable),
            5.0,
            50.0,
        );

        assert!(cash.is_cash());
        assert!(cash_with_basis.is_cash());
        assert!(!winner.is_cash());

        let mut portfolio = Portfolio::new();
        for position in [winner, loser, cash, cash_with_basis, unpriced] {
            portfolio.add_position(position);
        }

        let (invested, pnl) = portfolio.cost_basis_totals();
        assert_eq!(invested, 1_320.0);
        assert_eq!(pnl, -20.0);
        assert!((portfolio.hist_percent() - (-20.0 / 1_320.0 * 100.0)).abs() < 1e-9);

        // Old basis: total value (incl. cash) minus invested treated cash as profit
        // and would have hidden the securities loss.
        let old_pnl = portfolio.total_value() - invested;
        assert!(old_pnl > 0.0);
        assert!(pnl < 0.0);

        let mut cash_only = Portfolio::new();
        cash_only.add_position(PortfolioPosition::for_test(
            None,
            "cash",
            250.0,
            0.0,
            PriceStatus::Live,
        ));
        assert_eq!(cash_only.cost_basis_totals(), (0.0, 0.0));
    }

    #[test]
    fn top_movers_lists_each_position_once_and_skips_unchanged() {
        let movers = vec![
            ("up", 2.0, 20.0),
            ("flat", 0.0, 0.0),
            ("down", -1.0, -5.0),
            ("up2", 5.0, 1.0),
        ];
        let (gainers, losers) = top_movers(movers, 3);
        fn names(v: &[(&'static str, f64, f64)]) -> Vec<&'static str> {
            v.iter().map(|m| m.0).collect()
        }
        assert_eq!(names(&gainers), ["up2", "up"]);
        assert_eq!(names(&losers), ["down"]);
        let (gainers, losers) = top_movers(vec![("flat", 0.0, 0.0)], 3);
        assert!(gainers.is_empty() && losers.is_empty());
    }

    /// Fake holdings: a winner, a loser, cash and one position without a quote.
    fn snapshot_portfolio() -> Portfolio {
        let mut up = with_purchase(
            PortfolioPosition::for_test(Some("FAKEUP"), "Stocks", 10.0, 110.0, PriceStatus::Live),
            10.0,
            100.0,
        );
        up.previous_close = Some(dec(105.0));
        let mut down = with_purchase(
            PortfolioPosition::for_test(Some("FAKEDN"), "Bonds", 5.0, 180.0, PriceStatus::Live),
            5.0,
            200.0,
        );
        down.previous_close = Some(dec(190.0));
        let mut portfolio = Portfolio::new();
        portfolio.add_position(up);
        portfolio.add_position(down);
        portfolio.add_position(PortfolioPosition::for_test(
            None,
            "Cash",
            500.0,
            0.0,
            PriceStatus::Live,
        ));
        portfolio.add_position(PortfolioPosition::for_test(
            Some("FAKEGONE"),
            "Stocks",
            3.0,
            0.0,
            PriceStatus::Unavailable,
        ));
        portfolio.sort_positions_by_value_desc();
        portfolio
    }

    fn strip_ansi(s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        let mut chars = s.chars();
        while let Some(c) = chars.next() {
            if c == '\u{1b}' {
                for c in chars.by_ref() {
                    if c.is_ascii_alphabetic() {
                        break;
                    }
                }
            } else {
                out.push(c);
            }
        }
        out
    }

    /// Compare with `tests/snapshots/<name>.snap`. `UPDATE_SNAPSHOTS=1` rewrites it.
    fn assert_snapshot(name: &str, actual: &str) {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/snapshots")
            .join(format!("{name}.snap"));
        check_snapshot(
            &path,
            actual,
            std::env::var_os("UPDATE_SNAPSHOTS").is_some(),
        );
    }

    /// Compare `actual` (ANSI codes stripped) with `path`, or rewrite it when `update`.
    fn check_snapshot(path: &std::path::Path, actual: &str, update: bool) {
        let actual = strip_ansi(actual);
        let name = path.display();
        if update {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, &actual).unwrap();
            return;
        }
        let expected = std::fs::read_to_string(path)
            .expect("snapshot is readable (UPDATE_SNAPSHOTS=1 creates it)");
        assert_eq!(
            actual, expected,
            "snapshot {name} differs; UPDATE_SNAPSHOTS=1 to accept"
        );
    }

    #[test]
    fn check_snapshot_updates_then_compares_without_ansi_codes() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("nested/demo.snap");
        check_snapshot(&path, "\u{1b}[1mbold\u{1b}[0m text\n", true);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "bold text\n");
        // Same content (plain or styled) matches the stored snapshot.
        check_snapshot(&path, "bold text\n", false);
        check_snapshot(&path, "\u{1b}[31mbold\u{1b}[0m text\n", false);
    }

    #[test]
    fn snapshot_holdings_table() {
        assert_snapshot("holdings", &snapshot_portfolio().render(true));
    }

    #[test]
    fn snapshot_allocation() {
        assert_snapshot("allocation", &snapshot_portfolio().render_allocation());
    }

    #[tokio::test]
    async fn snapshot_performance() {
        let provider = crate::services::quotes::FixtureProvider {
            close_on: [("FAKEUP".to_string(), 100.0), ("FAKEDN".to_string(), 190.0)]
                .into_iter()
                .collect(),
            ..Default::default()
        };
        let now = Utc.with_ymd_and_hms(2026, 6, 15, 12, 0, 0).unwrap();
        let rendered = snapshot_portfolio()
            .render_performance_with(&provider, 2000.0, now)
            .await;
        assert_snapshot("performance", &rendered);
    }

    #[tokio::test]
    async fn test_ytd_start_uses_last_close_of_previous_year() {
        use crate::position::PriceStatus;
        let mut portfolio = Portfolio::new();
        portfolio.add_position(PortfolioPosition::for_test(
            Some("FAKE"),
            "Stocks",
            2.0,
            30.0,
            PriceStatus::Live,
        ));
        let provider = crate::services::quotes::FixtureProvider::from_json(
            r#"{"history": {"FAKE": [{"date": "2025-12-30", "close": 18.0},
                                     {"date": "2025-12-31", "close": 20.0},
                                     {"date": "2026-01-02", "close": 25.0}]}}"#,
        )
        .unwrap();
        let start = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let (historic, current) = portfolio
            .historic_and_current_securities_value_with(&provider, start)
            .await
            .unwrap();
        assert_eq!(historic, 40.0, "YTD base is Dec 31's close");
        assert_eq!(current, 60.0);
    }
}

#[cfg(test)]
mod coverage_tests {
    use super::*;
    use crate::position::{PortfolioPosition, PriceStatus};
    use crate::services::quotes::FixtureProvider;

    fn live(ticker: &str, amount: f64, price: f64) -> PortfolioPosition {
        PortfolioPosition::for_test(Some(ticker), "Stocks", amount, price, PriceStatus::Live)
    }

    #[test]
    fn default_is_an_empty_portfolio() {
        let portfolio = Portfolio::default();
        assert!(portfolio.positions.is_empty());
        assert!(!portfolio.quotes_fixture);
        assert_eq!(portfolio.total_value(), 0.0);
    }

    #[test]
    fn historic_lookup_errors_fail_only_without_any_close() {
        let a = live("FAKEA", 10.0, 110.0);
        let b = live("FAKEB", 1.0, 50.0);
        let provider_err = |msg: &str| Err(QuoteError::Provider(msg.to_string()));

        let err = historic_and_current_from(
            vec![&a, &b],
            vec![provider_err("HTTP 500"), provider_err("Bad Request")],
        )
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "failed to get historic securities value: \
             Error getting historic price data for FAKEA: quote lookup failed: HTTP 500"
        );

        // With one close the other error is ignored and the position left out.
        let values =
            historic_and_current_from(vec![&a, &b], vec![Ok(100.0), provider_err("HTTP 500")]);
        assert_eq!(values.unwrap(), (1000.0, 1100.0));

        // "Bad Request" and unavailable closes are not errors.
        let values = historic_and_current_from(
            vec![&a, &b],
            vec![
                provider_err("Bad Request"),
                Err(QuoteError::Unavailable("FAKEB".to_string())),
            ],
        );
        assert_eq!(values.unwrap(), (0.0, 0.0));
    }

    #[tokio::test]
    async fn historic_securities_value_with_fixture_closes() {
        let mut portfolio = Portfolio::new();
        portfolio.add_position(live("FAKEA", 10.0, 110.0));
        portfolio.add_position(live("FAKEB", 2.0, 50.0));
        let provider = FixtureProvider {
            close_on: [("FAKEA".to_string(), 100.0)].into_iter().collect(),
            ..Default::default()
        };
        let date = Utc.with_ymd_and_hms(2026, 1, 5, 0, 0, 0).unwrap();
        let value = portfolio
            .historic_securities_value_with(&provider, date)
            .await
            .unwrap();
        assert_eq!(value, 1000.0, "FAKEB has no close and is left out");
    }

    #[test]
    fn render_shows_quote_currency_of_converted_and_unconvertible_prices() {
        let mut converted = live("FAKEUS", 2.0, 120.0);
        converted.fx_rate = Some(dec(0.5));
        converted.price_currency = Some("USD".to_string());
        let mut no_fx = PortfolioPosition::for_test(
            Some("FAKEGB"),
            "Stocks",
            1.0,
            80.0,
            PriceStatus::FxUnavailable,
        );
        no_fx.price_currency = Some("GBP".to_string());
        let mut portfolio = Portfolio::new();
        portfolio.add_position(converted);
        portfolio.add_position(no_fx);

        let out = portfolio.render(false);
        assert!(out.contains("120.00 USD"), "{out}");
        assert!(out.contains("80.00 GBP"), "{out}");
        assert!(
            out.contains(
                "Warning: 1 position(s) without FX rate to the base currency \
                 excluded from totals: FAKEGB"
            ),
            "{out}"
        );
        assert!(
            !out.contains("TOTAL"),
            "no sum row without include_sum: {out}"
        );
    }

    #[test]
    fn render_shows_no_price_for_manual_holdings() {
        let mut house =
            PortfolioPosition::for_test(None, "RealEstate", 250.0, 0.0, PriceStatus::Live);
        house.name = Some("House".to_string());
        let mut portfolio = Portfolio::new();
        portfolio.add_position(house);
        let out = portfolio.render(false);
        let row = out.lines().find(|l| l.contains("House")).unwrap();
        let cells: Vec<&str> = row.split('┆').map(str::trim).collect();
        // Name, Class, Quantity, Avg Cost, Invested, Price, Value, ...
        assert_eq!(cells[5], "-", "{row}");
        assert_eq!(cells[6], "250.00", "{row}");
    }

    #[tokio::test]
    async fn performance_since_a_non_finite_stored_balance_is_zero() {
        let mut portfolio = Portfolio::new();
        portfolio.add_position(PortfolioPosition::for_test(
            None,
            "Cash",
            100.0,
            0.0,
            PriceStatus::Live,
        ));
        let now = Utc.with_ymd_and_hms(2026, 6, 15, 12, 0, 0).unwrap();
        let provider = FixtureProvider::default();
        // The "Since" cell of the periods row. comfy-table colours cells only
        // on a TTY (the Nix build log is one), so check the cell's text, not
        // the raw line.
        let since = |out: &str| {
            let row = out.lines().nth(8).unwrap_or_default();
            row.rsplit('┆').next().unwrap_or_default().to_string()
        };
        let nan = portfolio
            .render_performance_with(&provider, f64::NAN, now)
            .await;
        let half = portfolio
            .render_performance_with(&provider, 50.0, now)
            .await;
        // Periods row: 1D, six period returns (no securities: "-") and Since.
        let (nan_cell, half_cell) = (since(&nan), since(&half));
        assert!(
            nan_cell.contains(" 0.00% ") && !nan_cell.contains("100"),
            "{nan}"
        );
        assert!(half_cell.contains(" 100.00% "), "{half}");
    }

    #[test]
    fn period_return_of_non_finite_values_is_none() {
        assert_eq!(period_return_percent(f64::NAN, 100.0), None);
        assert_eq!(period_return_percent(100.0, f64::INFINITY), None);
        assert_eq!(period_return_percent(110.0, 100.0), Some(10.0));
    }

    /// 100 in stocks and a loan of 300. Shares of a negative total have the
    /// wrong sign: the stocks would be -50 % and the loan 150 %.
    #[test]
    fn debts_beyond_the_assets_have_no_allocation() {
        let mut portfolio = Portfolio::new();
        for (class, amount) in [("Stocks", 100.0), ("Loan", -300.0)] {
            portfolio.add_position(PortfolioPosition::for_test(
                None,
                class,
                amount,
                0.0,
                PriceStatus::Live,
            ));
        }
        assert_eq!(portfolio.total_value(), -200.0);
        assert!(portfolio.allocation().is_empty());
        assert!(portfolio.sorted_allocation().is_empty());

        // There is nothing to rebalance with. Amounts are never negative.
        let policy = crate::policy::default_balanced_growth_policy();
        let simulation = crate::simulate::simulate_rebalance(&portfolio, &policy, "EUR");
        let trades = simulation.scenarios.iter().flat_map(|s| &s.trades);
        assert!(trades.clone().count() > 0);
        assert!(trades.clone().all(|trade| trade.amount == 0.0));
    }

    /// A sold ticker that is no longer listed is worth nothing, with or without
    /// a price. The total is still complete.
    #[tokio::test]
    async fn since_ignores_sold_positions_without_a_price() {
        let mut portfolio = Portfolio::new();
        for (ticker, class, amount, status) in [
            (None, "Cash", 1100.0, PriceStatus::Live),
            (Some("GONE"), "Stocks", 0.0, PriceStatus::Unavailable),
        ] {
            portfolio.add_position(PortfolioPosition::for_test(
                ticker, class, amount, 0.0, status,
            ));
        }
        assert!(portfolio.is_total_known());
        let now = Utc.with_ymd_and_hms(2026, 6, 15, 12, 0, 0).unwrap();
        let provider = FixtureProvider::default();
        let text = portfolio
            .render_performance_with(&provider, 1000.0, now)
            .await;
        assert!(text.contains(" 10.00% "), "{text}");
    }
}
