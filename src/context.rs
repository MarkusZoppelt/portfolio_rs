//! A summary of a portfolio for AI agents, as Markdown or JSON.

use std::{cmp::Ordering, collections::HashMap};

use chrono::Local;
use eyre::{eyre, Result};
use serde::Serialize;

use crate::mcp::dto::{money as cents, sum_money};
use crate::money::{percent_of, saturating_sum, to_f64, Decimal};
use crate::policy::Policy;
use crate::portfolio::Portfolio;
use crate::position::PriceStatus;

const SINGLE_POSITION_CONCENTRATION_THRESHOLD: f64 = 25.0;
const ASSET_CLASS_CONCENTRATION_THRESHOLD: f64 = 60.0;
const LOW_CASH_THRESHOLD: f64 = 2.0;

/// The format of a portfolio summary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextOutputFormat {
    /// Text for people and language models.
    Markdown,
    /// Structured data for programs.
    Json,
}

impl ContextOutputFormat {
    /// Parses `markdown`, `md` or `json`, in upper or lower case.
    ///
    /// # Errors
    ///
    /// Returns an error for any other text.
    pub fn parse(value: &str) -> Result<Self> {
        match value.trim().to_lowercase().as_str() {
            "markdown" | "md" => Ok(Self::Markdown),
            "json" => Ok(Self::Json),
            _ => Err(eyre!(
                "unsupported context format: {value}. Use 'markdown' or 'json'"
            )),
        }
    }
}

/// A summary of a portfolio with its allocation, positions and possible
/// problems.
///
/// Use [`PortfolioContext::to_markdown`] or [`PortfolioContext::to_json`] to
/// read it.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PortfolioContext {
    generated_at: String,
    currency: String,
    network_status: String,
    summary: ContextSummary,
    allocation: Vec<AllocationContext>,
    positions: Vec<PositionContext>,
    risk_flags: Vec<String>,
    data_quality_flags: Vec<String>,
    follow_up_commands: Vec<String>,
    /// `false` if the value of a position is not known. Totals then cover only
    /// the other positions, and all shares are null.
    complete: bool,
    cash_buffer: CashBuffer,
}

/// The cash in the portfolio compared with the minimum in the policy, in the
/// base currency.
#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CashBuffer {
    /// The minimum in the policy. Null without one.
    pub minimum: Option<f64>,
    /// The current cash.
    pub actual: f64,
    /// The current cash minus the minimum. Negative if there is too little
    /// cash, and null without a minimum.
    pub surplus: Option<f64>,
}

impl CashBuffer {
    /// Compares the cash in `portfolio` with the minimum in `policy`.
    pub fn new(portfolio: &Portfolio, policy: Option<&Policy>) -> Self {
        let cash = portfolio.positions.iter().filter(|p| p.is_cash());
        let actual = saturating_sum(cash.map(|p| p.balance_dec()));
        let minimum = policy
            .and_then(|p| p.constraints.minimum_cash_amount)
            .and_then(Decimal::from_f64_retain);
        Self {
            minimum: minimum.map(|m| to_f64(m.round_dp(2))),
            actual: to_f64(actual.round_dp(2)),
            surplus: minimum.map(|m| to_f64(actual.saturating_sub(m).round_dp(2))),
        }
    }
}

/// Writes a number with at most two decimal places.
///
/// The unrounded value is still used to check limits.
fn round2<S: serde::Serializer>(v: &f64, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_f64(((v * 100.0).round() / 100.0) + 0.0)
}

fn round2_opt<S: serde::Serializer>(v: &Option<f64>, s: S) -> Result<S::Ok, S::Error> {
    match v {
        Some(v) => round2(v, s),
        None => s.serialize_none(),
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ContextSummary {
    /// A warning that data is missing. Null if every position has a value.
    incomplete: Option<String>,
    /// `complete`, `partial` or `stale`.
    data_status: &'static str,
    #[serde(serialize_with = "round2")]
    total_value: f64,
    #[serde(serialize_with = "round2")]
    cash_value: f64,
    #[serde(serialize_with = "round2")]
    securities_value: f64,
    /// Null if a position has no value, because the share would be too high.
    #[serde(serialize_with = "round2_opt")]
    cash_percent: Option<f64>,
    position_count: usize,
    largest_position: Option<String>,
    #[serde(serialize_with = "round2_opt")]
    largest_position_percent: Option<f64>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct AllocationContext {
    asset_class: String,
    /// Null if a position in the class has no value.
    #[serde(serialize_with = "round2_opt")]
    value: Option<f64>,
    #[serde(serialize_with = "round2_opt")]
    percent: Option<f64>,
    position_count: usize,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct PositionContext {
    name: String,
    ticker: Option<String>,
    asset_class: String,
    quantity: f64,
    /// The latest price in `priceCurrency`.
    #[serde(serialize_with = "round2_opt")]
    price: Option<f64>,
    price_currency: Option<String>,
    /// The time of the price as an RFC 3339 string. Null if it is not known.
    price_as_of: Option<String>,
    /// Whether the price or the exchange rate is too old.
    is_stale: bool,
    /// The value in the base currency. Null if the price or the exchange rate
    /// is not known.
    #[serde(serialize_with = "round2_opt")]
    value: Option<f64>,
    #[serde(serialize_with = "round2_opt")]
    weight_percent: Option<f64>,
    /// The average purchase price in `priceCurrency`.
    #[serde(serialize_with = "round2_opt")]
    average_cost: Option<f64>,
    #[serde(serialize_with = "round2_opt")]
    invested: Option<f64>,
    #[serde(serialize_with = "round2_opt")]
    pnl: Option<f64>,
    #[serde(serialize_with = "round2_opt")]
    historic_return_percent: Option<f64>,
    #[serde(serialize_with = "round2_opt")]
    daily_return_percent: Option<f64>,
    #[serde(skip)]
    is_cash: bool,
}

impl PortfolioContext {
    /// Creates a summary without a policy.
    ///
    /// `currency` is the base currency. `network_status` is ignored, because
    /// the status is determined from the quotes in `portfolio`.
    pub fn from_portfolio(portfolio: &Portfolio, currency: &str, network_status: &str) -> Self {
        Self::from_portfolio_with_policy(portfolio, currency, network_status, None)
    }

    /// Creates a summary that also uses the limits of `policy`.
    ///
    /// The policy sets the limit for a single position and the cash reserve.
    /// Without one, the limit is 25%. See [`PortfolioContext::from_portfolio`]
    /// for the other arguments.
    pub fn from_portfolio_with_policy(
        portfolio: &Portfolio,
        currency: &str,
        network_status: &str,
        policy: Option<&Policy>,
    ) -> Self {
        let single_limit = policy
            .and_then(|p| p.constraints.single_position_limit_percent)
            .unwrap_or(SINGLE_POSITION_CONCENTRATION_THRESHOLD);
        let breakdown = portfolio.value_breakdown();
        let total = breakdown.total;
        // The key is the lowercase class. The value holds the name to report,
        // the total and the number of positions.
        let mut allocation: HashMap<String, (String, Option<Decimal>, usize)> = HashMap::new();
        let mut positions = Vec::new();
        let mut data_quality_flags = Vec::new();

        for position in &portfolio.positions {
            let priced = position.ticker().is_none() || position.has_market_price();
            let value_dec = priced.then(|| position.balance_dec());
            let asset_class = position.asset_class().to_string();
            let is_cash = position.is_cash();

            let allocation_entry = allocation
                .entry(asset_class.to_lowercase())
                .or_insert_with(|| (asset_class.clone(), Some(Decimal::ZERO), 0));
            allocation_entry.1 = match (allocation_entry.1, value_dec) {
                (Some(sum), Some(v)) => Some(sum.saturating_add(v)),
                _ => None,
            };
            allocation_entry.2 += 1;

            if position.ticker().is_some()
                && position.price_currency().is_some()
                && !position.has_complete_cost_basis()
            {
                data_quality_flags.push(format!(
                    "Missing cost basis for {}; historic closes or FX rates for its purchases are unavailable (a recorded `Price` on each purchase avoids the lookup).",
                    position.display_name()
                ));
            }

            if position.ticker().is_none() && !is_cash {
                data_quality_flags.push(format!(
                    "No ticker for {}; live pricing and market movement are unavailable.",
                    position.display_name()
                ));
            }

            if position.ticker().is_some() && position.has_native_price() && position.is_stale() {
                data_quality_flags.push(format!(
                    "Price for {} is stale (older than the stale threshold; as of {}).",
                    position.display_name(),
                    position.price_as_of().unwrap_or("unknown")
                ));
            }

            if position.price_status() == PriceStatus::FxUnavailable {
                data_quality_flags.push(format!(
                    "No FX rate from {} to the base currency for {}; position excluded from totals and invested unknown.",
                    position.price_currency().unwrap_or("?"),
                    position.display_name()
                ));
            } else if position.ticker().is_some() && !position.has_market_price() {
                data_quality_flags.push(format!(
                    "No current market price for {}; position excluded from totals.",
                    position.display_name()
                ));
            }

            positions.push(PositionContext {
                name: position.display_name().to_string(),
                ticker: position.ticker().map(ToString::to_string),
                asset_class,
                quantity: to_f64(position.quantity_dec()),
                // Native quote even without FX. Only `value` needs the rate.
                price: (position.ticker().is_some() && position.has_native_price())
                    .then(|| position.market_price()),
                // Unknown stays null: never label a foreign quote as base.
                price_currency: if position.ticker().is_some() {
                    position
                        .price_currency()
                        .map(String::from)
                        .or_else(|| position.has_market_price().then(|| currency.to_uppercase()))
                } else {
                    None
                },
                price_as_of: (position.ticker().is_some() && position.has_native_price())
                    .then(|| position.price_as_of().map(String::from))
                    .flatten(),
                is_stale: position.ticker().is_some()
                    && position.has_native_price()
                    && position.is_stale(),
                // Same cents as MCP `valueBase` (`money`), so summary totals can
                // be the sum of the values this report actually shows.
                value: value_dec.map(cents),
                weight_percent: value_dec.map(|v| percent(v, total)),
                average_cost: position.average_cost(),
                invested: position.total_invested(),
                pnl: position.pnl(),
                historic_return_percent: position.historic_variation_percent(),
                daily_return_percent: position.native_daily_variation_percent(),
                is_cash,
            });
        }

        let mut allocation = allocation
            .into_iter()
            .map(|(key, (asset_class, value, position_count))| {
                // Same rounded figures the position rows report. A class with an
                // unpriced position keeps a null value (not a partial sum).
                let parts: Vec<f64> = positions
                    .iter()
                    .filter(|p| p.asset_class.to_lowercase() == key)
                    .filter_map(|p| p.value)
                    .collect();
                AllocationContext {
                    asset_class,
                    value: value.map(|_| sum_money(parts)),
                    percent: value.map(|v| percent(v, total)),
                    position_count,
                }
            })
            .collect::<Vec<_>>();
        let key = |v: Option<f64>| v.unwrap_or(f64::NEG_INFINITY);
        // Value descending, unknown values last. Ties by name so the order is
        // deterministic (the class map is a HashMap).
        allocation.sort_by(|a, b| {
            key(b.value)
                .partial_cmp(&key(a.value))
                .unwrap_or(Ordering::Equal)
                .then_with(|| a.asset_class.cmp(&b.asset_class))
        });

        positions.sort_by(|a, b| {
            key(b.value)
                .partial_cmp(&key(a.value))
                .unwrap_or(Ordering::Equal)
                .then_with(|| a.name.cmp(&b.name))
        });
        let complete = positions.iter().all(|p| p.value.is_some());
        let unpriced = positions.iter().filter(|p| p.value.is_none()).count();
        if !complete {
            // Every weight against a partial total is overstated. Null them
            // all (positions, allocation, summary) and show the range-free
            // values only.
            for p in &mut positions {
                p.weight_percent = None;
            }
            for a in &mut allocation {
                a.percent = None;
            }
        }

        let largest = positions.iter().find(|p| p.value.is_some());
        let largest_position = largest.map(|p| p.name.clone());
        let largest_position_percent = largest.filter(|_| complete).and_then(|p| p.weight_percent);

        let summary = ContextSummary {
            incomplete: (!complete).then(|| incomplete_banner(unpriced)),
            data_status: if !complete {
                "partial"
            } else if positions.iter().any(|p| p.is_stale) {
                "stale"
            } else {
                "complete"
            },
            total_value: sum_money(positions.iter().filter_map(|p| p.value)),
            cash_value: sum_money(
                positions
                    .iter()
                    .filter(|p| p.is_cash)
                    .filter_map(|p| p.value),
            ),
            securities_value: sum_money(
                positions
                    .iter()
                    .filter(|p| !p.is_cash)
                    .filter_map(|p| p.value),
            ),
            cash_percent: complete.then(|| percent(breakdown.cash, total)),
            position_count: positions.len(),
            largest_position,
            largest_position_percent,
        };

        let risk_flags = risk_flags(&summary, &allocation, &positions, complete, single_limit);
        // One status for every surface, derived from the quotes actually
        // present (the loader's status is only a hint).
        let _ = network_status;
        let network_status = crate::mcp::analytics::network_status(portfolio);
        if portfolio
            .positions
            .iter()
            .any(|p| p.cost_basis_at_current_fx())
        {
            data_quality_flags.push(
                "Invested and PnL of foreign-currency positions convert purchase costs at the current FX rate, not the rate on the purchase date.".to_string(),
            );
        }
        if network_status != "connected" {
            data_quality_flags.push(format!(
                "Network status is {network_status}; quote-dependent values may be incomplete."
            ));
        }
        data_quality_flags.sort();
        data_quality_flags.dedup();

        Self {
            generated_at: Local::now().to_rfc3339(),
            currency: currency.to_string(),
            network_status: network_status.to_string(),
            summary,
            allocation,
            positions,
            risk_flags,
            data_quality_flags,
            complete,
            cash_buffer: CashBuffer::new(portfolio, policy),
            follow_up_commands: vec![
                "portfolio_rs balances [JSON_FILE]".to_string(),
                "portfolio_rs allocation [JSON_FILE]".to_string(),
                "portfolio_rs performance [JSON_FILE]".to_string(),
                "portfolio_rs context [JSON_FILE] --format json".to_string(),
            ],
        }
    }

    /// Replaces the commands that the summary suggests at the end.
    ///
    /// The MCP server uses this to name its tools instead of shell commands.
    pub fn set_follow_up_commands(&mut self, commands: Vec<String>) {
        self.follow_up_commands = commands;
    }

    /// Returns the summary as formatted JSON.
    ///
    /// # Errors
    ///
    /// Returns an error if the summary cannot be converted.
    pub fn to_json(&self) -> Result<String> {
        serde_json::to_string_pretty(self).map_err(Into::into)
    }

    /// Returns the summary as a Markdown document.
    pub fn to_markdown(&self) -> String {
        let mut out = String::new();

        out.push_str("# Portfolio Context\n\n");
        if let Some(banner) = &self.summary.incomplete {
            out.push_str(&format!("> **{banner}**\n\n"));
        }
        out.push_str(&format!("Generated: {}\n", self.generated_at));
        out.push_str(&format!("Currency: {}\n", self.currency));
        out.push_str(&format!("Network Status: {}\n", self.network_status));
        out.push_str(&format!("Data Status: {}\n", self.summary.data_status));
        out.push('\n');

        out.push_str("## Summary\n\n");
        out.push_str(&format!(
            "- Total Value: {}\n",
            money(self.summary.total_value, &self.currency)
        ));
        out.push_str(&format!(
            "- Cash: {} ({})\n",
            money(self.summary.cash_value, &self.currency),
            self.summary
                .cash_percent
                .map_or_else(|| "n/a".to_string(), pct)
        ));
        if let (Some(min), Some(surplus)) = (self.cash_buffer.minimum, self.cash_buffer.surplus) {
            out.push_str(&format!(
                "- Cash Buffer: minimum {}, {} {}\n",
                money(min, &self.currency),
                if surplus < 0.0 {
                    "shortfall"
                } else {
                    "surplus"
                },
                money(surplus.abs(), &self.currency)
            ));
        }
        out.push_str(&format!(
            "- Securities: {}\n",
            money(self.summary.securities_value, &self.currency)
        ));
        out.push_str(&format!("- Positions: {}\n", self.summary.position_count));
        if let Some(largest_position) = &self.summary.largest_position {
            out.push_str(&format!(
                "- Largest Position: {} ({})\n",
                escape_markdown(largest_position),
                self.summary
                    .largest_position_percent
                    .map_or_else(|| "n/a".to_string(), pct)
            ));
        }

        out.push_str("\n## Allocation\n\n");
        out.push_str("| Asset Class | Value | Weight | Positions |\n");
        out.push_str("| --- | ---: | ---: | ---: |\n");
        for item in &self.allocation {
            out.push_str(&format!(
                "| {} | {} | {} | {} |\n",
                escape_markdown(&item.asset_class),
                opt(item.value.map(|v| money(v, &self.currency))),
                opt(item.percent.map(pct)),
                item.position_count
            ));
        }

        out.push_str("\n## Positions\n\n");
        out.push_str("| Name | Ticker | Class | Quantity | Price | Value | Weight | PnL | Hist % | Day % |\n");
        out.push_str("| --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |\n");
        for position in &self.positions {
            out.push_str(&format!(
                "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |\n",
                escape_markdown(&position.name),
                position
                    .ticker
                    .as_deref()
                    .map_or_else(|| "-".to_string(), escape_markdown),
                escape_markdown(&position.asset_class),
                quantity(position.quantity),
                opt(position.price.map(|value| {
                    let shown = money(
                        value,
                        position.price_currency.as_deref().unwrap_or(&self.currency),
                    );
                    if position.is_stale {
                        format!("{shown} (stale)")
                    } else {
                        shown
                    }
                })),
                opt(position.value.map(|v| money(v, &self.currency))),
                opt(position.weight_percent.map(pct)),
                position
                    .pnl
                    .map_or_else(|| "-".to_string(), |value| money(value, &self.currency)),
                position
                    .historic_return_percent
                    .map_or_else(|| "-".to_string(), pct),
                position
                    .daily_return_percent
                    .map_or_else(|| "-".to_string(), pct)
            ));
        }

        out.push_str("\n## Risk Flags\n\n");
        push_list(&mut out, &self.risk_flags);

        out.push_str("\n## Data Quality Flags\n\n");
        push_list(&mut out, &self.data_quality_flags);

        out.push_str("\n## Useful Follow-Up Commands\n\n");
        for command in &self.follow_up_commands {
            out.push_str(&format!("- `{command}`\n"));
        }

        out
    }
}

fn risk_flags(
    summary: &ContextSummary,
    allocation: &[AllocationContext],
    positions: &[PositionContext],
    complete: bool,
    single_limit: f64,
) -> Vec<String> {
    let mut flags = Vec::new();

    if summary.position_count == 0 || (summary.total_value <= 0.0 && complete) {
        flags.push("Portfolio is empty or has no positive value.".to_string());
        return flags;
    }
    if !complete {
        // Weights against a partial total overstate every priced position
        // (e.g. cash shows as 100 % offline): no concentration or liquidity
        // flags until all positions are priced.
        flags.push(
            "Data is incomplete; concentration and liquidity flags are not evaluated.".to_string(),
        );
        return flags;
    }

    // Complete data: every position and class has a weight.
    let weighted = positions
        .iter()
        .filter(|p| !p.is_cash)
        .filter_map(|p| Some((p, p.weight_percent?)));
    for (position, weight) in weighted {
        if weight > single_limit {
            flags.push(format!(
                "Single-position concentration: {} is {} of the portfolio (limit {}, cash excluded).",
                position.name,
                pct(weight),
                pct(single_limit)
            ));
        }
    }

    let weighted = allocation
        .iter()
        .filter_map(|item| Some((item, item.percent?)));
    for (item, percent) in weighted {
        if percent >= ASSET_CLASS_CONCENTRATION_THRESHOLD {
            flags.push(format!(
                "Asset-class concentration: {} is {} of the portfolio.",
                item.asset_class,
                pct(percent)
            ));
        }
    }

    if let Some(cash) = summary.cash_percent.filter(|c| *c < LOW_CASH_THRESHOLD) {
        flags.push(format!(
            "Cash allocation is low at {}; consider checking liquidity needs against policy.",
            pct(cash)
        ));
    }

    if flags.is_empty() {
        flags.push("No simple concentration or liquidity flags triggered.".to_string());
    }

    flags
}

fn percent(value: Decimal, total: Decimal) -> f64 {
    percent_of(value, total).map_or(0.0, to_f64)
}

fn money(value: f64, currency: &str) -> String {
    format!("{value:.2} {currency}")
}

fn opt(value: Option<String>) -> String {
    value.unwrap_or_else(|| "-".to_string())
}

fn pct(value: f64) -> String {
    format!("{value:.2}%")
}

fn quantity(value: f64) -> String {
    if value.fract() == 0.0 {
        format!("{value:.0}")
    } else if value.abs() >= 1.0 {
        format!("{value:.4}")
    } else {
        format!("{value:.8}")
    }
}

fn escape_markdown(value: &str) -> String {
    value.replace('|', "\\|")
}

fn push_list(out: &mut String, items: &[String]) {
    if items.is_empty() {
        out.push_str("- None\n");
        return;
    }

    for item in items {
        out.push_str(&format!("- {}\n", escape_markdown(item)));
    }
}

/// Returns the warning that is shown first if positions have no value.
fn incomplete_banner(unpriced: usize) -> String {
    format!(
        "INCOMPLETE: {unpriced} unpriced position(s). Totals cover priced positions only; weights and shares are not shown."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_context_output_format_parse() {
        assert_eq!(
            ContextOutputFormat::parse("markdown").unwrap(),
            ContextOutputFormat::Markdown
        );
        assert_eq!(
            ContextOutputFormat::parse("md").unwrap(),
            ContextOutputFormat::Markdown
        );
        assert_eq!(
            ContextOutputFormat::parse("json").unwrap(),
            ContextOutputFormat::Json
        );
        assert!(ContextOutputFormat::parse("table").is_err());
    }

    #[test]
    fn test_quantity_formatting() {
        assert_eq!(quantity(10.0), "10");
        assert_eq!(quantity(10.123456), "10.1235");
        assert_eq!(quantity(0.123456789), "0.12345679");
    }

    use crate::position::PortfolioPosition;

    fn policy_with_min_cash(minimum: f64) -> Policy {
        let mut policy = crate::policy::default_balanced_growth_policy();
        policy.constraints.minimum_cash_amount = Some(minimum);
        policy
    }

    #[test]
    fn test_empty_portfolio_flags_and_lists_no_data_quality_issues() {
        let context = PortfolioContext::from_portfolio(&Portfolio::new(), "EUR", "Connected");
        assert_eq!(
            context.risk_flags,
            vec!["Portfolio is empty or has no positive value."]
        );
        assert!(context.data_quality_flags.is_empty());
        assert!(context.complete);
        let md = context.to_markdown();
        assert!(
            md.contains("## Data Quality Flags\n\n- None\n"),
            "empty list renders as None: {md}"
        );
        assert!(md.contains("- Positions: 0\n"), "{md}");
        assert!(!md.contains("Largest Position"), "{md}");
    }

    #[test]
    fn test_allocation_merges_spellings_of_a_class() {
        let mut portfolio = Portfolio::new();
        for amount in [("stocks", 60.0), ("Stocks", 40.0)] {
            portfolio.add_position(PortfolioPosition::for_test(
                None,
                amount.0,
                amount.1,
                0.0,
                PriceStatus::Live,
            ));
        }
        let context = PortfolioContext::from_portfolio(&portfolio, "EUR", "Connected");
        assert_eq!(context.allocation.len(), 1);
        let row = &context.allocation[0];
        assert_eq!(row.asset_class, "stocks");
        assert_eq!((row.value, row.percent), (Some(100.0), Some(100.0)));
        assert_eq!(row.position_count, 2);
    }

    #[test]
    fn test_cash_buffer_shortfall_is_rendered_as_shortfall() {
        let mut portfolio = Portfolio::new();
        portfolio.add_position(PortfolioPosition::for_test(
            None,
            "Cash",
            1_000.0,
            0.0,
            PriceStatus::Live,
        ));
        let policy = policy_with_min_cash(1_500.0);
        let context =
            PortfolioContext::from_portfolio_with_policy(&portfolio, "EUR", "x", Some(&policy));
        assert_eq!(context.cash_buffer.surplus, Some(-500.0));
        let md = context.to_markdown();
        assert!(
            md.contains("- Cash Buffer: minimum 1500.00 EUR, shortfall 500.00 EUR\n"),
            "{md}"
        );

        let policy = policy_with_min_cash(400.0);
        let md =
            PortfolioContext::from_portfolio_with_policy(&portfolio, "EUR", "x", Some(&policy))
                .to_markdown();
        assert!(
            md.contains("- Cash Buffer: minimum 400.00 EUR, surplus 600.00 EUR\n"),
            "{md}"
        );
    }

    #[test]
    fn test_all_unpriced_portfolio_has_no_largest_position() {
        let mut portfolio = Portfolio::new();
        portfolio.add_position(PortfolioPosition::for_test(
            Some("FAKEGONE"),
            "Stocks",
            2.0,
            0.0,
            PriceStatus::Unavailable,
        ));
        let context = PortfolioContext::from_portfolio(&portfolio, "EUR", "Disconnected");
        assert!(!context.complete);
        assert_eq!(context.summary.largest_position, None);
        assert_eq!(
            context.risk_flags,
            vec!["Data is incomplete; concentration and liquidity flags are not evaluated."]
        );
        let md = context.to_markdown();
        assert!(md.contains("- Positions: 1\n"), "{md}");
        assert!(!md.contains("Largest Position"), "{md}");
        assert!(
            md.contains("No current market price for FAKEGONE"),
            "data quality flag is listed: {md}"
        );
    }

    fn stock_and_cash(stock_value: f64, cash: f64) -> Portfolio {
        let mut portfolio = Portfolio::new();
        for (ticker, class) in [("FAKEA", "Stocks"), ("FAKEB", "Bonds")] {
            portfolio.add_position(PortfolioPosition::for_test(
                Some(ticker),
                class,
                1.0,
                stock_value / 2.0,
                PriceStatus::Live,
            ));
        }
        portfolio.add_position(PortfolioPosition::for_test(
            None,
            "Cash",
            cash,
            0.0,
            PriceStatus::Live,
        ));
        portfolio
    }

    #[test]
    fn test_low_cash_and_no_flag_cases() {
        // Policy limit 60 %: two 49.5 % positions, 1 % cash.
        let mut policy = crate::policy::default_balanced_growth_policy();
        policy.constraints.single_position_limit_percent = Some(60.0);
        let context = PortfolioContext::from_portfolio_with_policy(
            &stock_and_cash(990.0, 10.0),
            "EUR",
            "x",
            Some(&policy),
        );
        assert_eq!(
            context.risk_flags,
            vec![
                "Cash allocation is low at 1.00%; consider checking liquidity needs against policy."
            ]
        );

        let context = PortfolioContext::from_portfolio_with_policy(
            &stock_and_cash(900.0, 100.0),
            "EUR",
            "x",
            Some(&policy),
        );
        assert_eq!(
            context.risk_flags,
            vec!["No simple concentration or liquidity flags triggered."]
        );
    }

    #[test]
    fn test_concentration_flags_use_weights_of_complete_data() {
        let mut portfolio = Portfolio::new();
        portfolio.add_position(PortfolioPosition::for_test(
            Some("FAKEBIG"),
            "Stocks",
            9.0,
            100.0,
            PriceStatus::Live,
        ));
        portfolio.add_position(PortfolioPosition::for_test(
            None,
            "Cash",
            100.0,
            0.0,
            PriceStatus::Live,
        ));
        let context = PortfolioContext::from_portfolio(&portfolio, "EUR", "Connected");
        assert_eq!(
            context.risk_flags,
            vec![
                "Single-position concentration: FAKEBIG is 90.00% of the portfolio (limit 25.00%, cash excluded).",
                "Asset-class concentration: Stocks is 90.00% of the portfolio.",
            ]
        );
    }

    /// 150 pence are 1.50 pounds. A `GBP` label would make the price 100 times
    /// too high.
    #[test]
    fn test_minor_unit_prices_keep_their_unit() {
        let mut position =
            PortfolioPosition::for_test(Some("FAKE.L"), "Stocks", 10.0, 150.0, PriceStatus::Live);
        position.price_currency = Some("GBp".to_string());
        position.fx_rate = Some(crate::money::dec(0.01));
        let mut portfolio = Portfolio::new();
        portfolio.add_position(position);
        let context = PortfolioContext::from_portfolio(&portfolio, "GBP", "Connected");
        let row = &context.positions[0];
        assert_eq!((row.price, row.value), (Some(150.0), Some(15.0)));
        assert_eq!(row.price_currency.as_deref(), Some("GBp"));
        let md = context.to_markdown();
        assert!(md.contains("| 150.00 GBp | 15.00 GBP |"), "{md}");
    }
}
