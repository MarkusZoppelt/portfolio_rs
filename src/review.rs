//! Compares a portfolio with an investment policy.

use crate::money::{dec, percent_of, to_f64, Decimal};
use crate::policy::Policy;
use crate::portfolio::{asset_class_percent, drift, Portfolio};
use crate::position::PriceStatus;
use serde::Serialize;

/// The result of comparing a portfolio with a policy.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Review {
    /// The total value of the portfolio.
    pub portfolio_value: f64,
    /// The currency of all amounts.
    pub currency: String,
    /// The name of the policy.
    pub policy_name: String,
    /// Everything worth knowing, most serious first. Never empty, because a
    /// portfolio without problems has one finding that says so.
    pub findings: Vec<Finding>,
    /// How each asset class compares with its target.
    pub allocations: Vec<AllocationReview>,
    /// The results of the limit checks.
    pub constraint_checks: Vec<ConstraintCheck>,
    /// Positions with missing data.
    pub data_quality: Vec<DataQualityIssue>,
    /// Suggestions for what to do next, as text.
    pub suggested_actions: Vec<String>,
}

/// One result of a [`Review`].
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Finding {
    /// How serious the finding is.
    pub severity: Severity,
    /// The kind of finding, for example `Allocation Drift`.
    pub category: String,
    /// A description of the finding.
    pub message: String,
    /// More information, if there is any.
    pub detail: Option<String>,
}

/// How serious a finding is, from [`Severity::Info`] to [`Severity::Critical`].
///
/// # Examples
///
/// ```
/// use portfolio_rs::review::Severity;
///
/// assert!(Severity::Critical > Severity::Warning);
/// ```
#[derive(Debug, Clone, Serialize, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    /// Good to know. Nothing needs to be done.
    Info,
    /// Something should be looked at.
    Warning,
    /// The portfolio is far away from the policy.
    Critical,
}

/// How one asset class compares with its target.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AllocationReview {
    /// The name of the asset class.
    pub asset_class: String,
    /// The target share in percent.
    pub target_percent: f64,
    /// The allowed distance from the target, if the policy sets one. The
    /// default is 5.
    pub tolerance_percent: Option<f64>,
    /// The current share in percent.
    pub actual_percent: f64,
    /// The current share minus the target, in percentage points.
    pub drift_percent: f64,
    /// Whether the current share is close enough to the target.
    pub within_tolerance: bool,
    /// The current value of the asset class.
    pub value: f64,
}

/// The result of checking one limit of the policy.
///
/// The cash reserve is always listed. The limits for positions and asset
/// classes are only listed if they are exceeded.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConstraintCheck {
    /// The name of the limit.
    pub name: String,
    /// Whether the portfolio respects the limit.
    pub passed: bool,
    /// A description with the current and the allowed value.
    pub message: String,
}

/// A position with missing data.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DataQualityIssue {
    /// How serious the problem is.
    pub severity: Severity,
    /// The name of the position.
    pub position: String,
    /// A description of the problem.
    pub issue: String,
}

impl Review {
    /// Compares `portfolio` with `policy`.
    ///
    /// `currency` is the base currency of the portfolio. Positions without a
    /// price are not part of any share. They are listed in
    /// [`Review::data_quality`].
    pub fn from_portfolio_and_policy(
        portfolio: &Portfolio,
        policy: &Policy,
        currency: &str,
    ) -> Self {
        let portfolio_value = portfolio.total_value();
        let actual_allocation = portfolio.allocation();

        let mut allocations = Vec::new();
        let mut findings = Vec::new();
        let mut suggested_actions = Vec::new();

        // Review each policy allocation target
        for target in &policy.allocations {
            let actual_percent = asset_class_percent(&actual_allocation, &target.asset_class);

            let drift = drift(actual_percent, target.target_percent);
            let tolerance = target.tolerance_percent.unwrap_or(5.0);
            let within_tolerance = drift.abs() <= tolerance;

            let value = to_f64(
                dec(portfolio_value).saturating_mul(dec(actual_percent)) / Decimal::ONE_HUNDRED,
            );

            allocations.push(AllocationReview {
                asset_class: target.asset_class.clone(),
                target_percent: target.target_percent,
                tolerance_percent: target.tolerance_percent,
                actual_percent,
                drift_percent: drift,
                within_tolerance,
                value,
            });

            if !within_tolerance {
                let severity = if drift.abs() > tolerance * 2.0 {
                    Severity::Critical
                } else {
                    Severity::Warning
                };

                let direction = if drift > 0.0 { "above" } else { "below" };

                findings.push(Finding {
                    severity,
                    category: "Allocation Drift".to_string(),
                    message: format!(
                        "{} allocation is {} target: {:.1}% vs {:.1}%",
                        target.asset_class, direction, actual_percent, target.target_percent
                    ),
                    detail: Some(format!("Drift: {drift:.1}% (tolerance: ±{tolerance:.1}%)")),
                });

                suggested_actions.push(format!(
                    "Rebalance {}: currently {:.1}%, target {:.1}% (±{:.1}%)",
                    target.asset_class, actual_percent, target.target_percent, tolerance
                ));
            }
        }

        // Check for asset classes in portfolio but not in policy
        for (asset_class, actual_percent) in portfolio.sorted_allocation() {
            if policy.allocation_target(&asset_class).is_none() {
                findings.push(Finding {
                    severity: Severity::Warning,
                    category: "Unknown Asset Class".to_string(),
                    message: format!(
                        "Asset class '{asset_class}' ({actual_percent:.1}%) is not defined in policy"
                    ),
                    detail: Some(
                        "Consider adding this asset class to your policy or reclassifying positions"
                            .to_string(),
                    ),
                });
            }
        }

        let constraint_checks = check_constraints(portfolio, policy, portfolio_value);
        for check in &constraint_checks {
            if !check.passed {
                findings.push(Finding {
                    severity: Severity::Warning,
                    category: "Constraint Violation".to_string(),
                    message: check.message.clone(),
                    detail: None,
                });
            }
        }

        let data_quality = check_data_quality(portfolio, currency);
        for issue in &data_quality {
            findings.push(Finding {
                severity: issue.severity.clone(),
                category: "Data Quality".to_string(),
                message: format!("{}: {}", issue.position, issue.issue),
                detail: None,
            });
        }

        // Most severe first (stable: same-severity findings keep their order).
        findings.sort_by(|a, b| b.severity.cmp(&a.severity));

        if findings.is_empty() {
            findings.push(Finding {
                severity: Severity::Info,
                category: "Policy Alignment".to_string(),
                message: "Portfolio is aligned with policy. No issues found.".to_string(),
                detail: None,
            });
        }

        suggested_actions.push(
            "Run 'portfolio_rs context --format json' for detailed position data".to_string(),
        );

        Self {
            portfolio_value,
            currency: currency.to_string(),
            policy_name: policy.name.clone(),
            findings,
            allocations,
            constraint_checks,
            data_quality,
            suggested_actions,
        }
    }

    /// Returns the review as a Markdown document.
    pub fn to_markdown(&self) -> String {
        let mut out = String::new();

        out.push_str("# Portfolio Review\n\n");
        out.push_str(&format!(
            "Portfolio Value: {:.2} {}\n",
            self.portfolio_value, self.currency
        ));
        out.push_str(&format!("Policy: {}\n\n", self.policy_name));

        out.push_str("## Findings\n\n");
        if self.findings.is_empty() {
            out.push_str("No findings.\n");
        } else {
            for finding in &self.findings {
                let icon = match finding.severity {
                    Severity::Critical => "❌",
                    Severity::Warning => "⚠️",
                    Severity::Info => "✅",
                };
                out.push_str(&format!(
                    "{} **{}** — {}\n",
                    icon, finding.category, finding.message
                ));
                if let Some(detail) = &finding.detail {
                    out.push_str(&format!("  > {detail}\n"));
                }
            }
        }

        out.push_str("\n## Allocation Review\n\n");
        out.push_str("| Asset Class | Target | Actual | Drift | Status |\n");
        out.push_str("|-------------|--------|--------|-------|--------|\n");
        for alloc in &self.allocations {
            let status = if alloc.within_tolerance { "✅" } else { "❌" };
            out.push_str(&format!(
                "| {} | {:.1}% | {:.1}% | {:+.1}% | {} |\n",
                alloc.asset_class,
                alloc.target_percent,
                alloc.actual_percent,
                alloc.drift_percent,
                status
            ));
        }

        out.push_str("\n## Constraint Checks\n\n");
        for check in &self.constraint_checks {
            let icon = if check.passed { "✅" } else { "❌" };
            out.push_str(&format!("{} {}\n", icon, check.message));
        }

        if !self.data_quality.is_empty() {
            out.push_str("\n## Data Quality\n\n");
            for issue in &self.data_quality {
                let icon = match issue.severity {
                    Severity::Critical => "❌",
                    Severity::Warning => "⚠️",
                    Severity::Info => "ℹ️",
                };
                out.push_str(&format!(
                    "{} **{}**: {}\n",
                    icon, issue.position, issue.issue
                ));
            }
        }

        out.push_str("\n## Suggested Actions\n\n");
        for action in &self.suggested_actions {
            out.push_str(&format!("- {action}\n"));
        }

        out
    }

    /// Returns the review as formatted JSON.
    ///
    /// # Errors
    ///
    /// Returns an error if the review cannot be converted.
    pub fn to_json(&self) -> eyre::Result<String> {
        serde_json::to_string_pretty(self).map_err(Into::into)
    }
}

fn check_constraints(
    portfolio: &Portfolio,
    policy: &Policy,
    total_value: f64,
) -> Vec<ConstraintCheck> {
    let mut checks = Vec::new();

    // Cash buffer check
    if let Some(min_cash_amount) = policy.constraints.minimum_cash_amount {
        let cash_value: f64 = portfolio
            .positions
            .iter()
            .filter(|p| p.is_cash())
            .map(|p| p.market_value())
            .sum::<f64>()
            // An empty f64 sum is -0.0, which would print as "-0.00".
            + 0.0;

        let passed = cash_value >= min_cash_amount;
        checks.push(ConstraintCheck {
            name: "Minimum Cash Amount".to_string(),
            passed,
            message: format!(
                "Cash buffer: {:.2} {} (minimum: {:.2} {})",
                cash_value, policy.base_currency, min_cash_amount, policy.base_currency
            ),
        });
    }

    // Single position concentration. Cash is excluded, as in `check_policy`
    // and the context risk flags: a cash buffer is not a concentration risk.
    if let Some(limit) = policy.constraints.single_position_limit_percent {
        for position in portfolio.positions.iter().filter(|p| !p.is_cash()) {
            let weight = percent_of(position.balance_dec(), dec(total_value)).map_or(0.0, to_f64);

            if weight > limit {
                checks.push(ConstraintCheck {
                    name: "Single Position Limit".to_string(),
                    passed: false,
                    message: format!(
                        "{} is {:.1}% of portfolio (limit: {:.1}%)",
                        position.display_name(),
                        weight,
                        limit
                    ),
                });
            }
        }
    }

    // Asset class concentration
    if let Some(limit) = policy.constraints.asset_class_limit_percent {
        for (asset_class, percent) in portfolio.sorted_allocation() {
            if percent > limit {
                checks.push(ConstraintCheck {
                    name: "Asset Class Limit".to_string(),
                    passed: false,
                    message: format!(
                        "{asset_class} is {percent:.1}% of portfolio (limit: {limit:.1}%)"
                    ),
                });
            }
        }
    }

    checks
}

fn check_data_quality(portfolio: &Portfolio, base_currency: &str) -> Vec<DataQualityIssue> {
    let mut issues = Vec::new();

    for position in &portfolio.positions {
        // Missing cost basis for securities
        if position.ticker().is_some() && position.total_invested().is_none() {
            issues.push(DataQualityIssue {
                severity: Severity::Warning,
                position: position.display_name().to_string(),
                issue: "Missing cost basis — add Purchase entries for PnL tracking".to_string(),
            });
        }

        // No ticker for non-cash positions
        if position.ticker().is_none() && !position.is_cash() {
            issues.push(DataQualityIssue {
                severity: Severity::Warning,
                position: position.display_name().to_string(),
                issue: "No ticker — live pricing unavailable".to_string(),
            });
        }

        // Missing market price or FX rate (excluded from totals, never guessed)
        if position.price_status() == PriceStatus::FxUnavailable {
            issues.push(DataQualityIssue {
                severity: Severity::Warning,
                position: position.display_name().to_string(),
                issue: format!(
                    "No FX rate for {} -> {} — excluded from totals",
                    position.price_currency().unwrap_or("?"),
                    base_currency
                ),
            });
        } else if !position.has_market_price() {
            issues.push(DataQualityIssue {
                severity: Severity::Warning,
                position: position.display_name().to_string(),
                issue: "No market price — position excluded from totals".to_string(),
            });
        }
    }

    issues
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::{AllocationTarget, Constraints, Policy, RiskProfile};
    use crate::portfolio::Portfolio;
    use crate::position::{PortfolioPosition, PriceStatus};

    fn create_test_policy() -> Policy {
        Policy {
            version: "1.0".to_string(),
            name: "Test Policy".to_string(),
            base_currency: "EUR".to_string(),
            time_horizon_years: 10,
            risk_profile: RiskProfile::Moderate,
            constraints: Constraints {
                minimum_cash_months: Some(6),
                minimum_cash_amount: Some(10000.0),
                single_position_limit_percent: Some(50.0),
                asset_class_limit_percent: Some(80.0),
            },
            allocations: vec![
                AllocationTarget {
                    asset_class: "Stocks".to_string(),
                    target_percent: 60.0,
                    tolerance_percent: Some(10.0),
                },
                AllocationTarget {
                    asset_class: "Cash".to_string(),
                    target_percent: 40.0,
                    tolerance_percent: Some(10.0),
                },
            ],
        }
    }

    #[test]
    fn test_review_empty_portfolio() {
        let portfolio = Portfolio::new();
        let policy = create_test_policy();
        let review = Review::from_portfolio_and_policy(&portfolio, &policy, "EUR");

        assert_eq!(review.portfolio_value, 0.0);
        assert!(!review.findings.is_empty());
    }

    #[test]
    fn test_cash_buffer_without_cash_is_not_negative_zero() {
        let review =
            Review::from_portfolio_and_policy(&Portfolio::new(), &create_test_policy(), "EUR");
        let md = review.to_markdown();
        assert!(md.contains("Cash buffer: 0.00 EUR"), "{md}");
        assert!(!md.contains("-0.00"), "{md}");
    }

    #[test]
    fn test_review_to_markdown_contains_sections() {
        let portfolio = Portfolio::new();
        let policy = create_test_policy();
        let review = Review::from_portfolio_and_policy(&portfolio, &policy, "EUR");
        let md = review.to_markdown();

        assert!(md.contains("# Portfolio Review"));
        assert!(md.contains("## Findings"));
        assert!(md.contains("## Allocation Review"));
        assert!(md.contains("## Constraint Checks"));
        assert!(md.contains("## Suggested Actions"));
    }

    #[test]
    fn test_review_to_json_valid() {
        let portfolio = Portfolio::new();
        let policy = create_test_policy();
        let review = Review::from_portfolio_and_policy(&portfolio, &policy, "EUR");
        let json = review.to_json().unwrap();

        assert!(json.contains("portfolioValue"));
        assert!(json.contains("findings"));
        assert!(json.contains("allocations"));
    }

    #[test]
    fn test_data_quality_reports_missing_market_price() {
        let mut portfolio = Portfolio::new();
        portfolio.add_position(PortfolioPosition::for_test(
            Some("SPY"),
            "Stocks",
            10.0,
            999.0,
            PriceStatus::Unavailable,
        ));
        portfolio.add_position(PortfolioPosition::for_test(
            Some("AAPL"),
            "Stocks",
            1.0,
            100.0,
            PriceStatus::Live,
        ));
        portfolio.add_position(PortfolioPosition::for_test(
            None,
            "Cash",
            50.0,
            0.0,
            PriceStatus::Live,
        ));

        let review = Review::from_portfolio_and_policy(&portfolio, &create_test_policy(), "EUR");
        let price_issues: Vec<_> = review
            .data_quality
            .iter()
            .filter(|issue| issue.issue.contains("No market price"))
            .collect();
        assert_eq!(price_issues.len(), 1);
        assert_eq!(price_issues[0].position, "SPY");
        assert!(price_issues[0].issue.contains("excluded from totals"));
    }

    #[test]
    fn test_data_quality_reports_missing_fx_rate() {
        let mut position = PortfolioPosition::for_test(
            Some("FAKEUS"),
            "Stocks",
            1.0,
            100.0,
            PriceStatus::FxUnavailable,
        );
        position.price_currency = Some("USD".to_string());
        let mut portfolio = Portfolio::new();
        portfolio.add_position(position);

        let review = Review::from_portfolio_and_policy(&portfolio, &create_test_policy(), "EUR");
        let issues: Vec<_> = review
            .data_quality
            .iter()
            .map(|issue| issue.issue.as_str())
            .collect();
        assert!(issues.contains(&"No FX rate for USD -> EUR — excluded from totals"));
        assert!(!issues.iter().any(|issue| issue.contains("No market price")));
        assert_eq!(review.portfolio_value, 0.0);
    }

    fn cash(amount: f64) -> PortfolioPosition {
        PortfolioPosition::for_test(None, "Cash", amount, 0.0, PriceStatus::Live)
    }

    /// A policy with only allocation targets and no constraints.
    fn unconstrained_policy(targets: &[(&str, f64)]) -> Policy {
        Policy {
            constraints: Constraints::default(),
            allocations: targets
                .iter()
                .map(|(class, target)| AllocationTarget {
                    asset_class: class.to_string(),
                    target_percent: *target,
                    tolerance_percent: None,
                })
                .collect(),
            ..create_test_policy()
        }
    }

    #[test]
    fn test_severity_orders_info_warning_critical() {
        assert!(Severity::Info < Severity::Warning);
        assert!(Severity::Warning < Severity::Critical);
    }

    #[test]
    fn test_aligned_portfolio_reports_no_issues() {
        let mut portfolio = Portfolio::new();
        portfolio.add_position(cash(5_000.0));
        let policy = unconstrained_policy(&[("Cash", 100.0)]);
        let review = Review::from_portfolio_and_policy(&portfolio, &policy, "EUR");

        assert!(review.constraint_checks.is_empty(), "no constraints set");
        assert!(review.data_quality.is_empty());
        assert_eq!(review.findings.len(), 1);
        assert!(matches!(review.findings[0].severity, Severity::Info));
        assert_eq!(review.findings[0].category, "Policy Alignment");
        let md = review.to_markdown();
        assert!(
            md.contains("✅ **Policy Alignment** — Portfolio is aligned with policy."),
            "{md}"
        );
        assert!(!md.contains("## Data Quality"), "{md}");
        assert_eq!(review.allocations[0].tolerance_percent, None);
        assert!(review.allocations[0].within_tolerance);
    }

    #[test]
    fn test_critical_drift_sorts_before_warnings() {
        // 100 % stocks against a 60/40 policy (tolerance 10): stocks +40
        // (> 2x tolerance) is critical, cash -40 too. The cash buffer and the
        // concentration limits are violated (warnings).
        let mut portfolio = Portfolio::new();
        let mut stock =
            PortfolioPosition::for_test(Some("FAKE"), "Stocks", 10.0, 100.0, PriceStatus::Live);
        stock.purchases.push(crate::position::Purchase {
            quantity: dec(10.0),
            price: Some(dec(90.0)),
            ..Default::default()
        });
        portfolio.add_position(stock);
        let review = Review::from_portfolio_and_policy(&portfolio, &create_test_policy(), "EUR");

        let severities: Vec<String> = review
            .findings
            .iter()
            .map(|f| format!("{:?}", f.severity))
            .collect();
        assert_eq!(
            severities,
            ["Critical", "Critical", "Warning", "Warning", "Warning"]
        );
        assert_eq!(
            review.findings[0].message,
            "Stocks allocation is above target: 100.0% vs 60.0%"
        );
        assert_eq!(
            review.findings[1].message,
            "Cash allocation is below target: 0.0% vs 40.0%"
        );
        let failed: Vec<&str> = review
            .constraint_checks
            .iter()
            .filter(|c| !c.passed)
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(
            failed,
            [
                "Minimum Cash Amount",
                "Single Position Limit",
                "Asset Class Limit"
            ]
        );
        let md = review.to_markdown();
        assert!(md.contains("❌ **Allocation Drift** — Stocks"), "{md}");
        assert!(
            md.contains("  > Drift: 40.0% (tolerance: ±10.0%)\n"),
            "{md}"
        );
    }

    #[test]
    fn test_moderate_drift_and_unknown_asset_class_are_warnings() {
        // 70 % stocks, 30 % gold vs. 60/40 stocks/cash (tolerance 10):
        // stocks +10 is within tolerance, cash -40 is critical, Gold is unknown.
        // With tolerance 5 for stocks, +10 is a warning (not above 2x).
        let mut policy = unconstrained_policy(&[("Stocks", 60.0), ("Cash", 40.0)]);
        policy.allocations[0].tolerance_percent = Some(5.0);
        let mut portfolio = Portfolio::new();
        let mut stock =
            PortfolioPosition::for_test(Some("FAKE"), "Stocks", 7.0, 100.0, PriceStatus::Live);
        stock.purchases.push(crate::position::Purchase {
            quantity: dec(7.0),
            price: Some(dec(100.0)),
            ..Default::default()
        });
        portfolio.add_position(stock);
        portfolio.add_position(PortfolioPosition::for_test(
            None,
            "Gold",
            300.0,
            0.0,
            PriceStatus::Live,
        ));
        let review = Review::from_portfolio_and_policy(&portfolio, &policy, "EUR");

        let findings: Vec<(String, &str, &str)> = review
            .findings
            .iter()
            .map(|f| {
                (
                    format!("{:?}", f.severity),
                    f.category.as_str(),
                    f.message.as_str(),
                )
            })
            .collect();
        assert_eq!(
            findings[0],
            (
                "Critical".to_string(),
                "Allocation Drift",
                "Cash allocation is below target: 0.0% vs 40.0%"
            )
        );
        assert!(findings.contains(&(
            "Warning".to_string(),
            "Allocation Drift",
            "Stocks allocation is above target: 70.0% vs 60.0%"
        )));
        assert!(findings.contains(&(
            "Warning".to_string(),
            "Unknown Asset Class",
            "Asset class 'Gold' (30.0%) is not defined in policy"
        )));
        assert!(review
            .suggested_actions
            .contains(&"Rebalance Stocks: currently 70.0%, target 60.0% (±5.0%)".to_string()));
    }

    #[test]
    fn test_position_without_ticker_is_a_data_quality_warning() {
        let mut portfolio = Portfolio::new();
        let mut house =
            PortfolioPosition::for_test(None, "RealEstate", 1.0, 0.0, PriceStatus::Live);
        house.name = Some("House".to_string());
        portfolio.add_position(house);
        let policy = unconstrained_policy(&[("RealEstate", 100.0)]);
        let review = Review::from_portfolio_and_policy(&portfolio, &policy, "EUR");

        assert_eq!(review.data_quality.len(), 1);
        assert_eq!(review.data_quality[0].position, "House");
        assert_eq!(
            review.data_quality[0].issue,
            "No ticker — live pricing unavailable"
        );
        let md = review.to_markdown();
        assert!(
            md.contains("## Data Quality\n\n⚠️ **House**: No ticker — live pricing unavailable\n"),
            "{md}"
        );
    }

    #[test]
    fn test_markdown_of_a_hand_built_review_renders_every_severity() {
        let issue = |severity, position: &str| DataQualityIssue {
            severity,
            position: position.to_string(),
            issue: "check".to_string(),
        };
        let review = Review {
            portfolio_value: 0.0,
            currency: "EUR".to_string(),
            policy_name: "P".to_string(),
            findings: vec![],
            allocations: vec![],
            constraint_checks: vec![],
            data_quality: vec![
                issue(Severity::Critical, "A"),
                issue(Severity::Warning, "B"),
                issue(Severity::Info, "C"),
            ],
            suggested_actions: vec![],
        };
        let md = review.to_markdown();
        assert!(md.contains("## Findings\n\nNo findings.\n"), "{md}");
        assert!(
            md.contains("❌ **A**: check\n⚠️ **B**: check\nℹ️ **C**: check\n"),
            "{md}"
        );
    }

    /// 12.3 % is exactly 5 points above a target of 7.3 %, and so within the
    /// tolerance. `12.3 - 7.3` is a little more than 5 as an `f64`.
    #[test]
    fn test_drift_equal_to_the_tolerance_is_within_it() {
        let mut portfolio = Portfolio::new();
        portfolio.add_position(cash(123.0));
        portfolio.add_position(PortfolioPosition::for_test(
            Some("FAKE"),
            "Stocks",
            1.0,
            877.0,
            PriceStatus::Live,
        ));
        let policy = unconstrained_policy(&[("Cash", 7.3), ("Stocks", 92.7)]);

        let review = Review::from_portfolio_and_policy(&portfolio, &policy, "EUR");
        for (row, drift) in review.allocations.iter().zip([5.0, -5.0]) {
            assert_eq!(row.drift_percent, drift, "{}", row.asset_class);
            assert!(row.within_tolerance, "{}", row.asset_class);
        }
        // The MCP server and the simulation agree.
        let allocation = crate::mcp::analytics::allocation(&portfolio, Some(&policy), true, true);
        assert!(allocation.classes.iter().all(|c| c.status == "within_band"));
        let simulation = crate::simulate::simulate_rebalance(&portfolio, &policy, "EUR");
        assert!(simulation.scenarios[1].trades.is_empty());
    }
}
