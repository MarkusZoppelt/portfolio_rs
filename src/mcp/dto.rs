//! The inputs and outputs of the MCP tools.
//!
//! The JSON fields are in camelCase. Amounts have at most two decimal places
//! and quantities at most eight. `null` means that a value is not known, which
//! is not the same as zero.
//!
//! The comments on these types are part of the tool descriptions that a client
//! receives. They use the JSON names and text values for that reason.

use crate::money::{to_f64, Decimal};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The version of the output format.
pub const SCHEMA_VERSION: u32 = 1;

/// Converts an amount to an `f64` with two decimal places.
pub fn money(d: Decimal) -> f64 {
    to_f64(d.round_dp(2))
}

/// Converts a percentage to an `f64` with two decimal places.
pub fn pct(d: Decimal) -> f64 {
    to_f64(d.round_dp(2))
}

/// Converts a quantity to an `f64` with eight decimal places.
pub fn qty(d: Decimal) -> f64 {
    to_f64(d.round_dp(8))
}

/// Rounds an amount to two decimal places.
pub fn money_f(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

/// Adds up amounts that are already rounded, and rounds the result.
///
/// Use this for every total that is shown next to its parts, so that they add
/// up exactly. Rounding only the total can give a different result. For
/// example, 1.375 + 1.375 is 2.75, but the rounded parts 1.38 + 1.38 are 2.76.
///
/// # Examples
///
/// ```
/// use portfolio_rs::mcp::dto::sum_money;
///
/// assert_eq!(sum_money([1.38, 1.38]), 2.76);
/// ```
pub fn sum_money(values: impl IntoIterator<Item = f64>) -> f64 {
    money_f(values.into_iter().sum())
}

/// Fields that every tool response has.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Meta {
    /// Version of the output format.
    pub schema_version: u32,
    /// Id of the portfolio.
    pub portfolio_id: String,
    /// Time of the response (RFC 3339).
    pub as_of: String,
    /// Currency of all totals.
    pub base_currency: String,
    /// False if a price or an exchange rate is missing. Totals then cover only
    /// the other positions. See `dataQuality`.
    pub complete: bool,
    /// What is missing if `complete` is false.
    pub data_quality: DataQuality,
    /// True if a price or an exchange rate is too old. The limit is
    /// `--stale-after`, by default 3 days. Stale prices still count towards
    /// `complete`.
    pub has_stale: bool,
    /// `connected`, `partial`, `offline` or `fixture`. Shows how many prices
    /// are current.
    pub network_status: String,
    /// Time of the oldest price. Null if no price has a time.
    pub price_as_of: Option<String>,
    /// Ids of the positions whose price or exchange rate is too old.
    pub stale_positions: Vec<String>,
    /// `complete`, `partial` (`complete` is false) or `stale` (`hasStale` is
    /// true). `get_performance` can also return `insufficient_history` if there
    /// is no snapshot to compare with.
    pub data_status: String,
    /// Problems with the data or the policy. Each one is listed once.
    pub warnings: Vec<Finding>,
}

/// What is missing if `complete` is false.
#[derive(Debug, Clone, Default, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DataQuality {
    /// Tickers without a price.
    pub missing_prices: Vec<String>,
    /// Currency pairs without an exchange rate, such as `USD/EUR`.
    pub missing_fx: Vec<String>,
    /// Ids of the positions whose value is not known.
    pub affected_positions: Vec<String>,
    /// Asset classes whose value is not known.
    pub affected_classes: Vec<String>,
}

/// Writes the schema of an enum as a plain list of its values.
///
/// By default, an enum with documented variants becomes a `oneOf` with one
/// schema for each variant. Some clients do not support that.
fn plain_enum(schema: &mut schemars::Schema) {
    let values: Vec<Value> = schema
        .remove("oneOf")
        .iter()
        .flat_map(|variants| variants.as_array().into_iter().flatten())
        .map(|variant| variant["const"].clone())
        .collect();
    schema.insert("type".to_string(), "string".into());
    schema.insert("enum".to_string(), values.into());
}

/// How serious a finding is.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "lowercase")]
#[schemars(transform = plain_enum)]
pub enum Severity {
    /// Good to know.
    Info,
    /// Should be looked at.
    Warning,
    /// Violates the policy.
    Critical,
}

/// What a finding is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(transform = plain_enum)]
pub enum Category {
    /// The share of an asset class.
    Allocation,
    /// A limit of the policy.
    Constraint,
    /// Missing or old data.
    DataQuality,
    /// The policy itself.
    Policy,
}

/// A result of a check. The message never contains an amount of money.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Finding {
    /// Stable code. `portfolio://schema/findings` lists all codes.
    pub code: String,
    /// How serious the finding is.
    pub severity: Severity,
    /// What the finding is about.
    pub category: Category,
    /// Description of the finding.
    pub message: String,
    /// Id of the affected position.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position_id: Option<String>,
    /// The affected asset class.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asset_class: Option<String>,
    /// More data. The fields depend on `code`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<Value>,
}

impl Finding {
    /// Creates a finding that is not about a specific position or asset class.
    pub fn new(code: &str, severity: Severity, category: Category, message: String) -> Self {
        Self {
            code: code.to_string(),
            severity,
            category,
            message,
            position_id: None,
            asset_class: None,
            detail: None,
        }
    }

    /// Sets the affected position.
    pub fn position(mut self, id: Option<&str>) -> Self {
        self.position_id = id.map(String::from);
        self
    }

    /// Sets the affected asset class.
    pub fn class(mut self, class: &str) -> Self {
        self.asset_class = Some(class.to_string());
        self
    }

    /// Adds more data.
    pub fn detail(mut self, detail: Value) -> Self {
        self.detail = Some(detail);
        self
    }
}

/// All finding codes, each with its category, default severity and description.
///
/// Clients can read this list as the resource `portfolio://schema/findings`.
pub const FINDING_CODES: &[(&str, &str, &str, &str)] = &[
    (
        "allocation_out_of_band",
        "allocation",
        "warning",
        "Asset class outside its target band (critical beyond twice the tolerance).",
    ),
    (
        "unknown_asset_class",
        "allocation",
        "warning",
        "Holdings in an asset class the policy has no target for.",
    ),
    (
        "missing_target_class",
        "allocation",
        "warning",
        "Policy targets an asset class with no holdings.",
    ),
    (
        "single_position_limit",
        "constraint",
        "critical",
        "A position exceeds single_position_limit_percent.",
    ),
    (
        "asset_class_limit",
        "constraint",
        "critical",
        "An asset class exceeds asset_class_limit_percent.",
    ),
    (
        "cash_below_minimum_amount",
        "constraint",
        "critical",
        "Cash is below minimum_cash_amount.",
    ),
    (
        "cash_months_unavailable",
        "constraint",
        "info",
        "minimum_cash_months is set but monthly expenses are unknown.",
    ),
    (
        "checks_incomplete",
        "data_quality",
        "warning",
        "Prices or FX rates are missing; allocation and limits are judged on the priced part and only certain breaches are reported.",
    ),
    (
        "stale_prices",
        "data_quality",
        "warning",
        "Some prices or FX rates are older than the stale threshold (live or from the quote cache); dataStatus is stale.",
    ),
    (
        "possible_breach",
        "allocation|constraint",
        "warning",
        "With missing prices a band or limit might be violated; checked on a partial basis, not a confirmed breach.",
    ),
    (
        "no_live_price",
        "data_quality",
        "warning",
        "No live quote; the position is excluded from totals.",
    ),
    (
        "fx_unavailable",
        "data_quality",
        "warning",
        "No FX rate to the base currency; the position is excluded from totals.",
    ),
    (
        "missing_cost_basis",
        "data_quality",
        "info",
        "Purchases are missing or have no price; the position is left out of invested and PnL (market and manual holdings).",
    ),
    (
        "missing_ticker",
        "data_quality",
        "info",
        "Non-cash position without a ticker (manual valuation).",
    ),
    (
        "duplicate_ticker",
        "data_quality",
        "warning",
        "The same ticker appears in more than one position.",
    ),
    (
        "cost_basis_current_fx",
        "data_quality",
        "info",
        "Invested and PnL of foreign-currency positions, and the cost-basis estimate of excluded ones (detail.estimatePositionIds), use the current FX rate, not the rate on the purchase date.",
    ),
    (
        "fx_historic_unavailable",
        "data_quality",
        "warning",
        "Transaction amounts in a foreign currency have no historic FX rate; amountBase is null and fxHistoricMissing counts them. `complete` still describes current values only.",
    ),
    (
        "no_policy",
        "policy",
        "warning",
        "No investment policy is loaded.",
    ),
    (
        "invalid_policy",
        "policy",
        "critical",
        "The policy file could not be loaded or failed validation.",
    ),
    (
        "insufficient_history",
        "data_quality",
        "warning",
        "No usable snapshot for the period (none recent enough before the start, or none inside the window); dataStatus is insufficient_history and complete is false. Run `portfolio_rs snapshot` daily (cron or a systemd timer).",
    ),
    (
        "start_point_stale",
        "data_quality",
        "warning",
        "The start snapshot used stale prices; detail.positions names them (empty for a snapshot that did not record which). They are added to stalePositions.",
    ),
    (
        "end_point_stale",
        "data_quality",
        "warning",
        "A past end snapshot used stale prices; detail.positions names them (empty for a snapshot that did not record which). They are added to stalePositions.",
    ),
    (
        "start_point_gap",
        "data_quality",
        "info",
        "The start snapshot is older than the day before the period start; the measured span is longer than the period.",
    ),
    (
        "vanished_position",
        "data_quality",
        "warning",
        "A position held at the start is gone without a sell entry; its value is treated as an unknown external flow and figures are partial.",
    ),
    (
        "performance_partial",
        "data_quality",
        "warning",
        "A valuation at the period start or end is missing prices or FX rates; performance figures are null.",
    ),
    (
        "untracked_position",
        "data_quality",
        "warning",
        "A position held at the end is missing from the start snapshot with no purchase dated in the period; its value is an unknown external flow and figures are partial.",
    ),
    (
        "ledger_changed",
        "data_quality",
        "warning",
        "The purchase list no longer matches the flows a snapshot recorded (edited afterwards); figures are partial.",
    ),
    (
        "base_currency_changed",
        "data_quality",
        "warning",
        "The base currency differs between the snapshots of the period; figures are partial (null).",
    ),
    (
        "snapshot_lines_skipped",
        "data_quality",
        "warning",
        "Snapshot lines were skipped (bad JSON, a non-strict date, a missing field such as a null totalBase, a negative position value, or a totalBase that is not the sum of the positions; detail.lines names each reason); the start point may be older than intended.",
    ),
    (
        "performance_approximate",
        "data_quality",
        "info",
        "The figures are approximate: a Modified Dietz return (no daily snapshot chain covers the period), transactions valued at the historic close for want of a recorded price, manual-position transactions with no price valued at the last snapshot's unit value (or Amount/Quantity) when quantities agree, otherwise booked as externalUnknown, or non-zero flows of unknown origin (detail.reason: modified_dietz | estimated_transaction_price | estimated_manual_value | external_unknown_flows).",
    ),
    (
        "performance_twr_unavailable",
        "data_quality",
        "info",
        "The time-weighted return could not be computed (an intermediate snapshot is partial or a value is zero).",
    ),
    (
        "unknown_gain_factor_class",
        "data_quality",
        "info",
        "A --gain-factor class matches no asset class in the portfolio.",
    ),
];

/// An error that a tool returns to the client. It never contains an amount of
/// money.
#[derive(Debug, Clone, Serialize)]
pub struct ToolError {
    /// The stable code of the error.
    pub code: &'static str,
    /// A description of the error.
    pub message: String,
}

impl ToolError {
    /// Creates an error.
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// Creates an error with the code `invalid_argument`.
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new("invalid_argument", message)
    }

    /// Converts the error to a tool response with `isError: true`.
    pub fn into_response(self) -> rmcp::model::CallToolResponse {
        let body = serde_json::json!({ "error": { "code": self.code, "message": self.message } });
        rmcp::model::CallToolResult::error(vec![rmcp::model::ContentBlock::text(body.to_string())])
            .into()
    }
}

impl rmcp::handler::server::tool::IntoCallToolResult for ToolError {
    fn into_call_tool_result(self) -> Result<rmcp::model::CallToolResponse, rmcp::ErrorData> {
        Ok(self.into_response())
    }
}

// ---------------------------------------------------------------- inputs

/// Order of the positions.
#[derive(Debug, Clone, Copy, Default, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[schemars(transform = plain_enum)]
pub enum SortBy {
    /// Largest value first.
    #[default]
    Value,
    /// By name.
    Name,
    /// Largest profit first.
    Pnl,
    /// Largest gain of the day first.
    DayChange,
}

/// Input of `get_positions`.
#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GetPositionsInput {
    /// Portfolio id from `list_portfolios`. Optional, because the server has
    /// one portfolio.
    pub portfolio_id: Option<String>,
    /// Only return this asset class. Upper and lower case do not matter.
    pub asset_class: Option<String>,
    /// Include positions without a ticker that are not cash. Default true.
    pub include_manual: Option<bool>,
    /// Load new prices instead of reusing those from the last minute. Default
    /// false.
    pub refresh: Option<bool>,
    /// Order of the positions. Default `value`.
    pub sort_by: Option<SortBy>,
}

/// Input of `get_allocation`.
#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GetAllocationInput {
    /// Portfolio id from `list_portfolios`.
    pub portfolio_id: Option<String>,
    /// Include cash. Default true.
    pub include_cash: Option<bool>,
    /// Include positions without a ticker that are not cash. Default true.
    pub include_manual: Option<bool>,
}

/// Input of `check_policy`.
#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CheckPolicyInput {
    /// Portfolio id from `list_portfolios`.
    pub portfolio_id: Option<String>,
    /// Leave out findings that are less serious. Default `info`.
    pub min_severity: Option<Severity>,
}

/// Kind of a transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
#[schemars(transform = plain_enum)]
pub enum TxType {
    /// Purchase.
    Buy,
    /// Sale.
    Sell,
    /// Cash paid in. A cash position without recorded entries has one deposit
    /// with its whole balance (`synthesized: true`).
    Deposit,
    /// Cash paid out.
    Withdrawal,
}

/// Input of `get_transactions`.
#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GetTransactionsInput {
    /// Portfolio id from `list_portfolios`.
    pub portfolio_id: Option<String>,
    /// First day, YYYY-MM-DD.
    pub from: Option<String>,
    /// Last day, YYYY-MM-DD.
    pub to: Option<String>,
    /// Only return transactions of this position.
    pub position_id: Option<String>,
    /// Only return this ticker. Upper and lower case do not matter.
    pub ticker: Option<String>,
    /// Only return this ISIN. Positions have no ISIN yet, so nothing matches.
    pub isin: Option<String>,
    /// Only return this asset class. Upper and lower case do not matter.
    pub asset_class: Option<String>,
    /// Only return these kinds of transactions.
    pub types: Option<Vec<TxType>>,
    /// Largest number of transactions to return, from 1 to 500. Default 100.
    #[schemars(range(min = 1, max = 500))]
    pub limit: Option<u32>,
    /// Value of `nextCursor` from the previous response.
    pub cursor: Option<String>,
}

/// Input of `list_portfolios`.
#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ListPortfoliosInput {
    /// Include the paths of local files. Default false.
    pub include_paths: Option<bool>,
}

/// Format of the portfolio summary.
#[derive(Debug, Clone, Copy, Default, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
#[schemars(transform = plain_enum)]
pub enum ContextFormat {
    /// Text.
    #[default]
    Markdown,
    /// Structured data.
    Json,
}

/// Input of `get_context`.
#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GetContextInput {
    /// Portfolio id from `list_portfolios`.
    pub portfolio_id: Option<String>,
    /// `markdown` (default) or `json`.
    pub format: Option<ContextFormat>,
}

// --------------------------------------------------------------- outputs

/// A position with its current value.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PositionRow {
    /// Stable id, which starts with `pos_`.
    pub id: String,
    /// Name, or the ticker if there is no name.
    pub name: String,
    /// Ticker symbol. Null for cash and manual positions.
    pub ticker: Option<String>,
    /// Always null for now.
    pub isin: Option<String>,
    /// Asset class, such as `Stocks`.
    pub asset_class: String,
    /// `cash`, `market` (has a ticker) or `manual`.
    pub kind: String,
    /// Number of units.
    pub quantity: f64,
    /// Latest price in `priceCurrency`. Null if not known.
    pub price: Option<f64>,
    /// Currency of `price`.
    pub price_currency: Option<String>,
    /// Time of the price (RFC 3339). Null if not known.
    pub price_as_of: Option<String>,
    /// Currency of the position. For cash and manual positions, this is the
    /// base currency.
    pub currency: Option<String>,
    /// True if the price or the exchange rate is too old.
    pub is_stale: bool,
    /// `live`, `cache`, `fixture` or `none`.
    pub price_source: String,
    /// Value of one unit of `priceCurrency` in the base currency. Null if no
    /// conversion is needed.
    pub fx_rate: Option<f64>,
    /// `live`, `cache`, `stale`, `fx_unavailable` (there is a price but no
    /// exchange rate), `unavailable`, `manual` or `cash`.
    pub price_status: String,
    /// Value in the base currency. Null if the price or the exchange rate is
    /// not known.
    pub value_base: Option<f64>,
    /// Share of the total value. Null if the value of any position is not
    /// known.
    pub weight_percent: Option<f64>,
    /// Average purchase price per unit in `priceCurrency`.
    pub average_cost: Option<f64>,
    /// Purchase cost in the base currency. Null for cash and if not known.
    pub invested: Option<f64>,
    /// Unrealized profit or loss in the base currency.
    pub unrealized_pnl: Option<f64>,
    /// Unrealized profit or loss in percent of `invested`.
    pub unrealized_pnl_percent: Option<f64>,
    /// Change since the previous close, in `priceCurrency`.
    pub day_change_percent: Option<f64>,
    /// Number of recorded purchases and sales.
    pub purchases_count: usize,
}

/// Output of `get_positions`. The totals cover the whole portfolio, even if the
/// input filters the positions.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PositionsOutput {
    /// Fields that every tool response has.
    #[serde(flatten)]
    pub meta: Meta,
    /// Total value, including cash. The sum of all rounded `valueBase` figures.
    pub total_value: f64,
    /// Value of all cash positions.
    pub cash_value: f64,
    /// Purchase cost of all positions where it is known. Cash is not included.
    pub invested: Option<f64>,
    /// Unrealized profit or loss of the same positions.
    pub unrealized_pnl: Option<f64>,
    /// Unrealized profit or loss in percent of `invested`.
    pub unrealized_pnl_percent: Option<f64>,
    /// Change since the previous close of all positions with a ticker.
    pub day_pnl: Option<f64>,
    /// True if a position is missing from `invested`, `unrealizedPnl` or
    /// `dayPnl`, because a price, an exchange rate or a purchase price is not
    /// known.
    pub pnl_partial: bool,
    /// The positions that match the input.
    pub positions: Vec<PositionRow>,
}

/// The policy that was used.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PolicyRef {
    /// Name of the policy.
    pub name: String,
    /// Address of the policy resource.
    pub source: String,
}

/// One asset class compared with its target.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ClassAllocation {
    /// Name of the asset class.
    pub asset_class: String,
    /// Value in the base currency. Null if the value of any position in the
    /// class is not known.
    pub value: Option<f64>,
    /// Share of the total. Null if the value of any position is not known.
    pub actual_percent: Option<f64>,
    /// Smallest possible share if some values are not known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actual_percent_min: Option<f64>,
    /// Largest possible share if some values are not known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actual_percent_max: Option<f64>,
    /// Target share. Null without a target.
    pub target_percent: Option<f64>,
    /// Allowed distance from the target, in percentage points.
    pub tolerance_percent: Option<f64>,
    /// Smallest allowed share.
    pub band_low: Option<f64>,
    /// Largest allowed share.
    pub band_high: Option<f64>,
    /// `actualPercent` minus `targetPercent`, in percentage points.
    pub drift_points: Option<f64>,
    /// `within_band`, `below_band`, `above_band`, `untargeted` or `unknown`. If
    /// some values are not known, the status is only set if it is certain.
    pub status: String,
    /// Amount to buy (positive) or sell (negative) to reach the target, in the
    /// base currency. Null if a value is not known.
    pub amount_to_target: Option<f64>,
}

/// Output of `get_allocation`.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AllocationOutput {
    /// Fields that every tool response has.
    #[serde(flatten)]
    pub meta: Meta,
    /// The policy that sets the targets. Null without one.
    pub policy: Option<PolicyRef>,
    /// Value of all included positions.
    pub total_value: f64,
    /// The asset classes, largest value first.
    pub classes: Vec<ClassAllocation>,
    /// Asset classes in the portfolio that have no target.
    pub untargeted_classes: Vec<String>,
    /// Asset classes with a target that are not in the portfolio.
    pub missing_classes: Vec<String>,
    /// Ids of the positions whose value is not known. They are not part of any
    /// share.
    pub excluded_positions: Vec<String>,
    /// Estimated share of those positions in percent. Null if there is no
    /// estimate.
    pub excluded_value_share: Option<f64>,
    /// What the estimate uses: `last_price`, `cost_basis` or
    /// `cost_basis_assumed_base` (purchase cost with an unknown currency). Null
    /// without an estimate.
    pub excluded_value_basis: Option<String>,
}

/// Result of checking one limit of the policy.
#[derive(Debug, Default, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ConstraintCheckRow {
    /// Code of the limit, as in `findings`.
    pub code: String,
    /// Largest allowed share.
    pub limit_percent: Option<f64>,
    /// Current share. Null if some values are not known.
    pub actual_percent: Option<f64>,
    /// Smallest possible share if some values are not known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actual_percent_min: Option<f64>,
    /// Largest possible share if some values are not known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actual_percent_max: Option<f64>,
    /// Smallest allowed amount.
    pub limit_amount: Option<f64>,
    /// Current amount.
    pub actual_amount: Option<f64>,
    /// Id of the checked position.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position_id: Option<String>,
    /// The checked asset class.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asset_class: Option<String>,
    /// True if the portfolio respects the limit.
    pub passed: bool,
}

/// Number of findings by severity.
#[derive(Debug, Default, Serialize, JsonSchema)]
pub struct SeverityCounts {
    /// Number of findings with the severity `info`.
    pub info: usize,
    /// Number of findings with the severity `warning`.
    pub warning: usize,
    /// Number of findings with the severity `critical`.
    pub critical: usize,
}

/// Output of `check_policy`.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PolicyCheckOutput {
    /// Fields that every tool response has.
    #[serde(flatten)]
    pub meta: Meta,
    /// Name of the policy. Null without one.
    pub policy_name: Option<String>,
    /// `ok`, `warnings` or `breach`. Same as `policyStatus`, for older clients.
    pub status: String,
    /// `ok`, `warnings` or `breaches`. Only depends on policy findings. See
    /// `dataStatus` for problems with the data.
    pub policy_status: String,
    /// All findings with the severity `critical`.
    pub breaches: Vec<Finding>,
    /// All policy findings that match `minSeverity`.
    pub findings: Vec<Finding>,
    /// Result for each limit of the policy.
    pub constraint_checks: Vec<ConstraintCheckRow>,
    /// Number of policy findings by severity.
    pub counts: SeverityCounts,
    /// Cash compared with the minimum in the policy.
    pub cash_buffer: crate::context::CashBuffer,
}

/// A purchase, sale, deposit or withdrawal.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Transaction {
    /// Id of the transaction.
    pub id: String,
    /// Date, YYYY-MM-DD. Null if none was recorded.
    pub date: Option<String>,
    /// True for a deposit that stands for the balance of a cash position
    /// without entries. Its date is not recorded.
    pub synthesized: bool,
    /// Where the date of such a deposit comes from: `earliest_purchase` or
    /// `file_mtime` (last change of the file).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date_source: Option<String>,
    /// Kind of the transaction.
    #[serde(rename = "type")]
    pub tx_type: TxType,
    /// Id of the position.
    pub position_id: String,
    /// Ticker symbol of the position.
    pub ticker: Option<String>,
    /// Asset class of the position.
    pub asset_class: String,
    /// Number of units. Always positive.
    pub quantity: f64,
    /// Price per unit in `currency`. Null if not known.
    pub price: Option<f64>,
    /// `recorded`, `historic_close` (closing price of that day), `cash` or
    /// `missing`.
    pub price_source: String,
    /// Fees. 0 if none were recorded.
    pub fees: Option<f64>,
    /// Quantity times price in `currency`. Fees are added for a purchase and
    /// subtracted for a sale.
    pub amount: Option<f64>,
    /// Currency of `price` and `amount`.
    pub currency: Option<String>,
    /// `amount` in the base currency. Null for a foreign currency, because past
    /// exchange rates are not known.
    pub amount_base: Option<f64>,
}

/// Totals of all matching transactions, in the base currency. An amount is null
/// if any part of it is not known.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct TransactionTotals {
    /// Number of transactions.
    pub count: usize,
    /// Total of all purchases.
    pub buy_amount_base: Option<f64>,
    /// Total of all sales.
    pub sell_amount_base: Option<f64>,
    /// Total of all deposits.
    pub deposit_amount_base: Option<f64>,
    /// Total of all withdrawals.
    pub withdrawal_amount_base: Option<f64>,
}

/// Output of `get_transactions`.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct TransactionsOutput {
    /// Fields that every tool response has.
    #[serde(flatten)]
    pub meta: Meta,
    /// Always `synthesized_from_purchases` for now.
    pub source: String,
    /// One page of transactions, oldest first.
    pub transactions: Vec<Transaction>,
    /// Totals of all matching transactions, not only of this page.
    pub totals: TransactionTotals,
    /// Number of transactions whose amount in the base currency is not known.
    /// They do not affect `complete`.
    pub fx_historic_missing: usize,
    /// Pass this as `cursor` to get the next page. Null on the last page.
    pub next_cursor: Option<String>,
}

/// A portfolio that the server can read.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PortfolioEntry {
    /// Id for `portfolioId`.
    pub id: String,
    /// Name of the file or the workspace directory.
    pub label: String,
    /// `simple` (single file) or `workspace`.
    pub mode: String,
    /// True if the file is encrypted.
    pub encrypted: bool,
    /// True if there is a policy.
    pub has_policy: bool,
    /// True if this portfolio is used without a `portfolioId`.
    pub is_default: bool,
    /// `yahoo`, `offline` or `fixture`.
    pub quote_source: String,
    /// `complete`, `partial` or `stale`.
    pub data_status: String,
    /// Path of the file, only with `includePaths`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// Output of `list_portfolios`.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PortfoliosOutput {
    /// Version of the output format.
    pub schema_version: u32,
    /// Time of the response (RFC 3339).
    pub as_of: String,
    /// All portfolios of this server.
    pub portfolios: Vec<PortfolioEntry>,
}

/// Output of `get_context`.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ContextOutput {
    /// Fields that every tool response has.
    #[serde(flatten)]
    pub meta: Meta,
    /// The requested format.
    pub format: String,
    /// The summary as text, if `format` is `markdown`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub markdown: Option<String>,
    /// The summary as structured data, if `format` is `json`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<Value>,
}

/// Time range of a performance report.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[schemars(transform = plain_enum)]
pub enum Period {
    /// Today.
    #[default]
    Day,
    /// The last 7 days.
    Week,
    /// The last 30 days.
    Month,
    /// Since the start of the month.
    Mtd,
    /// Since the start of the year.
    Ytd,
    /// The last year.
    #[serde(rename = "1y")]
    OneYear,
    /// Since the first snapshot.
    SinceInception,
    /// The range from `from` to `to`.
    Custom,
}

impl Period {
    /// All values as text, for error messages.
    pub const ALLOWED: &'static str = "day, week, month, mtd, ytd, 1y, since_inception, custom";
}

/// Reads a [`Period`]. A missing value or null means [`Period::Day`].
///
/// For all other values, the error lists the allowed ones.
fn deserialize_period<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Period, D::Error> {
    match Option::<Value>::deserialize(deserializer)? {
        None => Ok(Period::Day),
        Some(value) => serde_json::from_value(value.clone()).map_err(|_| {
            serde::de::Error::custom(format!(
                "invalid period {value}; allowed: {}",
                Period::ALLOWED
            ))
        }),
    }
}

/// How to split a performance report.
#[derive(Debug, Clone, Copy, Default, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[schemars(transform = plain_enum)]
pub enum GroupBy {
    /// Do not split it.
    #[default]
    None,
    /// One row for each asset class.
    AssetClass,
    /// One row for each position.
    Position,
}

/// Input of `get_performance`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GetPerformanceInput {
    /// Portfolio id from `list_portfolios`.
    pub portfolio_id: Option<String>,
    /// Time range. Default `day`. `custom` needs `from` and `to`.
    #[serde(default, deserialize_with = "deserialize_period")]
    #[schemars(with = "Option<Period>")]
    pub period: Period,
    /// First day, YYYY-MM-DD. Only for `custom`.
    pub from: Option<String>,
    /// Last day, YYYY-MM-DD. Only for `custom`.
    pub to: Option<String>,
    /// Split the result by asset class or position. Default `none`.
    pub group_by: Option<GroupBy>,
    /// Largest allowed distance in days between the start of the period and the
    /// snapshot before it. Default 3 for `day` and `week`, 5 for `month` and
    /// `mtd`, 10 for `ytd` and `1y`. For `custom`, it depends on the length.
    pub max_start_age_days: Option<u32>,
}

/// Which snapshots a performance report is based on.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DataCoverage {
    /// Number of days from `from` to `to` with a known total value. Today
    /// counts if the period ends today.
    pub snapshot_days: usize,
    /// Number of days from `from` to `to` without one.
    pub missing_days: i64,
    /// Always false for now. Missing days are not filled in from past prices.
    pub reconstructed: bool,
    /// Date of the snapshot at the start. Null if there is none that is recent
    /// enough.
    pub start_point_date: Option<String>,
    /// Date of the snapshot at the end.
    pub end_point_date: Option<String>,
    /// True if the end is the current value and not a snapshot.
    pub end_is_live: bool,
    /// Number of lines in the snapshot file that could not be used.
    pub skipped_lines: usize,
}

/// Performance of one asset class or position, in the base currency.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PerformanceBreakdown {
    /// Name of the asset class or id of the position.
    pub key: String,
    /// Name of the position.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Ticker symbol of the position.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ticker: Option<String>,
    /// Value at the start.
    pub start_value: f64,
    /// Value at the end.
    pub end_value: f64,
    /// `endValue` minus `startValue`.
    pub change: f64,
    /// Money that was added minus money that was taken out. The sum of
    /// `internalTransfers`, `externalFlows` and `externalUnknown`.
    pub net_contributions: f64,
    /// Change caused by prices and exchange rates.
    pub market_effect: f64,
    /// Change of values that the user sets by hand.
    pub manual_revaluation: f64,
    /// Money moved between positions, for example cash that was used for a
    /// purchase.
    pub internal_transfers: f64,
    /// Money that entered or left the portfolio.
    pub external_flows: f64,
    /// Changes without a matching transaction, for example a position that
    /// disappeared.
    pub external_unknown: f64,
}

/// Output of `get_performance`. Amounts are in the base currency and null if
/// they are not known. `change` is the sum of `netContributions`,
/// `marketEffect`, `incomeEffect` and `manualRevaluation`.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PerformanceOutput {
    /// Fields that every tool response has.
    #[serde(flatten)]
    pub meta: Meta,
    /// The requested period.
    pub period: String,
    /// First day of the report. This is the date of the snapshot at the start,
    /// or the requested first day if there is no such snapshot.
    pub from: String,
    /// Last day of the report.
    pub to: String,
    /// Value at the start.
    pub start_value: Option<f64>,
    /// Value at the end.
    pub end_value: Option<f64>,
    /// `endValue` minus `startValue`.
    pub change: Option<f64>,
    /// Purchases minus sales, plus the change of all cash balances.
    pub net_contributions: Option<f64>,
    /// Change caused by prices and exchange rates.
    pub market_effect: Option<f64>,
    /// Always 0 for now. Dividends and interest are part of `netContributions`.
    pub income_effect: Option<f64>,
    /// Change of values that the user sets by hand.
    pub manual_revaluation: Option<f64>,
    /// Always null for now. Exchange rates are part of `marketEffect`.
    pub fx_effect: Option<f64>,
    /// Time-weighted return. Money that was added or taken out does not affect
    /// it.
    pub twr_percent: Option<f64>,
    /// Always null for now.
    pub mwr_percent: Option<f64>,
    /// How `twrPercent` was calculated: `daily_twr` (a snapshot for every day),
    /// `modified_dietz` (an approximation) or `none`.
    pub method: String,
    /// Which snapshots the report is based on.
    pub data_coverage: DataCoverage,
    /// Rows for `groupBy`. Empty without it.
    pub breakdown: Vec<PerformanceBreakdown>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    /// Documented variants must not turn the schema into a `oneOf`.
    #[test]
    fn enum_schemas_are_plain_lists() {
        let schema = schemars::schema_for!(Severity);
        assert_eq!(
            schema.get("enum"),
            Some(&serde_json::json!(["info", "warning", "critical"]))
        );
        assert_eq!(schema.get("type"), Some(&serde_json::json!("string")));
        assert_eq!(schema.get("oneOf"), None);
    }

    #[test]
    fn period_allowed_lists_every_variant_and_defaults_to_day() {
        for name in Period::ALLOWED.split(", ") {
            let period: Period = serde_json::from_value(Value::from(name)).unwrap();
            assert_eq!(serde_json::to_value(period).unwrap(), name);
        }
        let parse = |v: Value| serde_json::from_value::<GetPerformanceInput>(v);
        assert_eq!(parse(serde_json::json!({})).unwrap().period, Period::Day);
        assert_eq!(
            parse(serde_json::json!({"period": null})).unwrap().period,
            Period::Day
        );
        for bad in [
            serde_json::json!(5),
            serde_json::json!({}),
            serde_json::json!("fortnight"),
        ] {
            let err = parse(serde_json::json!({ "period": bad }))
                .unwrap_err()
                .to_string();
            assert!(err.contains(Period::ALLOWED), "{err}");
        }
    }

    #[test]
    fn sum_money_matches_rounded_parts_not_the_rounded_sum() {
        // Banker's rounding: 1.375 → 1.38, but 1.375 + 1.375 = 2.75 → 2.75.
        // Rounding the unrounded sum is 0.01 lower than the sum of the cents.
        let parts = [
            Decimal::from_str("1.375").unwrap(),
            Decimal::from_str("1.375").unwrap(),
        ];
        let rounded: Vec<f64> = parts.iter().copied().map(money).collect();
        assert_eq!(rounded, vec![1.38, 1.38]);
        assert_eq!(money(parts.into_iter().sum::<Decimal>()), 2.75);
        assert_eq!(sum_money(rounded), 2.76);
        // The sum of already-rounded cents can carry binary noise. Round once more.
        assert_eq!(sum_money([0.1, 0.2]), 0.3);
    }
}
