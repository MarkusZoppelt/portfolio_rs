//! Shows which trades would bring a portfolio back to its policy.
//!
//! Nothing is ever bought or sold.

use serde::{Deserialize, Serialize};

use crate::money::{dec, to_f64, Decimal};
use crate::policy::Policy;
use crate::portfolio::{asset_class_percent, drift, Portfolio};

/// The result of [`simulate_rebalance`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RebalanceSimulation {
    /// The total value of the portfolio.
    pub portfolio_value: f64,
    /// The currency of all amounts.
    pub currency: String,
    /// The name of the policy.
    pub policy_name: String,
    /// The possible ways to rebalance, starting with the one that changes the
    /// most.
    pub scenarios: Vec<RebalanceScenario>,
}

/// One way to rebalance the portfolio.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RebalanceScenario {
    /// The name of the scenario.
    pub name: String,
    /// An explanation of the scenario.
    pub description: String,
    /// The trades it needs. Empty if none are necessary.
    pub trades: Vec<Trade>,
    /// The shares after the trades. Empty for the partial scenario.
    pub new_allocation: Vec<AllocationItem>,
    /// The change of the cash balance. Always 0 for now.
    pub cash_impact: f64,
}

/// A suggested change to one asset class.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Trade {
    /// The asset class to change.
    pub asset_class: String,
    /// Either `Increase` or `Reduce`.
    pub action: String,
    /// The amount to buy or sell. Always positive.
    pub amount: f64,
    /// The amount in percent of the total value.
    pub percent_of_portfolio: f64,
}

/// The share of one asset class after a scenario.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AllocationItem {
    /// The name of the asset class.
    pub asset_class: String,
    /// The share in percent.
    pub percent: f64,
}

/// Calculates the trades that would bring `portfolio` back to `policy`.
///
/// There are two scenarios. The first one moves every asset class to its
/// target. The second one only changes classes outside their tolerance, and
/// only by half the distance.
///
/// `currency` is the base currency of the portfolio.
///
/// Positions without a price are not part of any share. The description of each
/// scenario lists them.
pub fn simulate_rebalance(
    portfolio: &Portfolio,
    policy: &Policy,
    currency: &str,
) -> RebalanceSimulation {
    let portfolio_value = portfolio.total_value();
    // Debts beyond the assets leave nothing to move.
    let movable = dec(portfolio_value).max(Decimal::ZERO);
    let actual_allocation = portfolio.allocation();
    let unpriced = portfolio.positions_without_price();
    let describe = |text: &str| {
        if unpriced.is_empty() {
            return text.to_string();
        }
        let names: Vec<&str> = unpriced.iter().map(|p| p.display_name()).collect();
        let names = names.join(", ");
        format!("{text} Not included, because the price is missing: {names}.")
    };
    let mut scenarios = Vec::new();

    // Scenario 1: Full rebalance to targets
    let mut trades = Vec::new();
    let mut new_alloc = Vec::new();
    let cash_impact = 0.0;

    for target in &policy.allocations {
        let actual_percent = asset_class_percent(&actual_allocation, &target.asset_class);
        let drift = drift(actual_percent, target.target_percent);

        if drift.abs() > 0.5 {
            let action = if drift > 0.0 { "Reduce" } else { "Increase" };
            let amount = to_f64(dec(drift.abs()).saturating_mul(movable) / Decimal::ONE_HUNDRED);
            trades.push(Trade {
                asset_class: target.asset_class.clone(),
                action: action.to_string(),
                amount,
                percent_of_portfolio: drift.abs(),
            });
        }

        new_alloc.push(AllocationItem {
            asset_class: target.asset_class.clone(),
            percent: target.target_percent,
        });
    }

    scenarios.push(RebalanceScenario {
        name: "Full Rebalance to Targets".to_string(),
        description: describe("Rebalance all asset classes to policy targets."),
        trades,
        new_allocation: new_alloc,
        cash_impact,
    });

    // Scenario 2: Conservative partial rebalance
    let mut trades = Vec::new();
    for target in &policy.allocations {
        let actual_percent = asset_class_percent(&actual_allocation, &target.asset_class);
        let drift = drift(actual_percent, target.target_percent);
        let tolerance = target.tolerance_percent.unwrap_or(5.0);

        // Only trade if outside tolerance
        if drift.abs() > tolerance {
            let action = if drift > 0.0 { "Reduce" } else { "Increase" };
            // Only rebalance half the drift
            let amount = to_f64(dec(drift.abs()).saturating_mul(movable) / dec(200.0));
            trades.push(Trade {
                asset_class: target.asset_class.clone(),
                action: action.to_string(),
                amount,
                percent_of_portfolio: drift.abs() / 2.0,
            });
        }
    }

    scenarios.push(RebalanceScenario {
        name: "Conservative Partial Rebalance".to_string(),
        description: describe(
            "Only rebalance positions that exceed tolerance bands, by half the drift.",
        ),
        trades,
        new_allocation: Vec::new(), // Simplified
        cash_impact,
    });

    RebalanceSimulation {
        portfolio_value,
        currency: currency.to_string(),
        policy_name: policy.name.clone(),
        scenarios,
    }
}

impl RebalanceSimulation {
    /// Returns the simulation as a Markdown document.
    pub fn to_markdown(&self) -> String {
        let mut out = String::new();
        out.push_str("# Rebalance Simulation\n\n");
        out.push_str(&format!(
            "Portfolio Value: {:.2} {}\n",
            self.portfolio_value, self.currency
        ));
        out.push_str(&format!("Policy: {}\n\n", self.policy_name));

        for (i, scenario) in self.scenarios.iter().enumerate() {
            out.push_str(&format!("## Scenario {}: {}\n\n", i + 1, scenario.name));
            out.push_str(&format!("{}\n\n", scenario.description));

            if scenario.trades.is_empty() {
                out.push_str("No trades needed.\n\n");
            } else {
                out.push_str("| Asset Class | Action | Amount | % of Portfolio |\n");
                out.push_str("|-------------|--------|--------|----------------|\n");
                for trade in &scenario.trades {
                    out.push_str(&format!(
                        "| {} | {} | {:.2} {} | {:.1}% |\n",
                        trade.asset_class,
                        trade.action,
                        trade.amount,
                        self.currency,
                        trade.percent_of_portfolio
                    ));
                }
                out.push('\n');
            }
        }

        out.push_str("\n> Disclaimer: This is a simulation. No trades have been executed.\n");
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::default_balanced_growth_policy;

    #[test]
    fn test_simulation_serializes_camel_case() {
        let policy = default_balanced_growth_policy();
        let portfolio = Portfolio::new();
        let sim = simulate_rebalance(&portfolio, &policy, "EUR");
        let json = serde_json::to_string(&sim).unwrap();
        assert!(json.contains("\"portfolioValue\""));
        assert!(json.contains("\"policyName\""));
        assert!(json.contains("\"newAllocation\""));
    }

    #[test]
    fn test_empty_portfolio_suggests_increases() {
        let policy = default_balanced_growth_policy();
        let portfolio = Portfolio::new();
        let sim = simulate_rebalance(&portfolio, &policy, "EUR");
        assert_eq!(sim.scenarios.len(), 2);
        // With an empty portfolio, every target is under-allocated.
        assert!(sim.scenarios[0]
            .trades
            .iter()
            .all(|t| t.action == "Increase"));
    }

    use crate::policy::{AllocationTarget, Constraints, RiskProfile};
    use crate::position::{PortfolioPosition, PriceStatus};

    /// Stocks 50% (±10), Cash 50% (default ±5), Gold 0%.
    fn half_half_policy() -> Policy {
        let target = |class: &str, percent, tolerance| AllocationTarget {
            asset_class: class.to_string(),
            target_percent: percent,
            tolerance_percent: tolerance,
        };
        Policy {
            version: "1.0".to_string(),
            name: "Half Half".to_string(),
            base_currency: "EUR".to_string(),
            time_horizon_years: 10,
            risk_profile: RiskProfile::Moderate,
            constraints: Constraints::default(),
            allocations: vec![
                target("Stocks", 50.0, Some(10.0)),
                target("Cash", 50.0, None),
                target("Gold", 0.0, None),
            ],
        }
    }

    /// `stocks` in the file and `Stocks` in the policy used to be 0% held,
    /// with a suggestion to buy more.
    #[test]
    fn test_classes_on_target_in_another_case_need_no_trades() {
        let mut portfolio = Portfolio::new();
        for class in ["stocks", "cash"] {
            portfolio.add_position(PortfolioPosition::for_test(
                None,
                class,
                500.0,
                0.0,
                PriceStatus::Live,
            ));
        }
        let sim = simulate_rebalance(&portfolio, &half_half_policy(), "EUR");
        assert!(sim.scenarios.iter().all(|s| s.trades.is_empty()));
    }

    fn portfolio(stocks: f64, cash: f64) -> Portfolio {
        let mut portfolio = Portfolio::new();
        portfolio.add_position(PortfolioPosition::for_test(
            Some("FAKESTOCK"),
            "Stocks",
            1.0,
            stocks,
            PriceStatus::Live,
        ));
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
    fn test_drifted_portfolio_gets_full_and_half_trades() {
        let sim = simulate_rebalance(&portfolio(800.0, 200.0), &half_half_policy(), "EUR");
        assert_eq!(sim.portfolio_value, 1000.0);
        assert_eq!(sim.policy_name, "Half Half");

        let full = &sim.scenarios[0];
        let trades: Vec<_> = full
            .trades
            .iter()
            .map(|t| (t.asset_class.as_str(), t.action.as_str(), t.amount))
            .collect();
        // Gold is on target, so it needs no trade.
        assert_eq!(
            trades,
            [("Stocks", "Reduce", 300.0), ("Cash", "Increase", 300.0)]
        );
        assert_eq!(full.new_allocation.len(), 3);

        let partial = &sim.scenarios[1];
        let trades: Vec<_> = partial
            .trades
            .iter()
            .map(|t| {
                (
                    t.asset_class.as_str(),
                    t.action.as_str(),
                    t.amount,
                    t.percent_of_portfolio,
                )
            })
            .collect();
        assert_eq!(
            trades,
            [
                ("Stocks", "Reduce", 150.0, 15.0),
                ("Cash", "Increase", 150.0, 15.0)
            ]
        );

        let md = sim.to_markdown();
        assert!(md.contains("Portfolio Value: 1000.00 EUR\n"), "{md}");
        assert!(md.contains("Policy: Half Half\n"), "{md}");
        assert!(
            md.contains("## Scenario 1: Full Rebalance to Targets"),
            "{md}"
        );
        assert!(
            md.contains("| Stocks | Reduce | 300.00 EUR | 30.0% |"),
            "{md}"
        );
        assert!(
            md.contains("| Cash | Increase | 150.00 EUR | 15.0% |"),
            "{md}"
        );
        assert!(!md.contains("No trades needed."), "{md}");
        assert!(md.ends_with("No trades have been executed.\n"), "{md}");
    }

    #[test]
    fn test_small_drift_inside_tolerance_needs_no_trades() {
        // 54/46: drift beyond 0.5 trades in full, but stays inside tolerance.
        let sim = simulate_rebalance(&portfolio(540.0, 460.0), &half_half_policy(), "EUR");
        assert_eq!(sim.scenarios[0].trades.len(), 2);
        assert!(sim.scenarios[1].trades.is_empty());

        let sim = simulate_rebalance(&portfolio(500.0, 500.0), &half_half_policy(), "EUR");
        assert!(sim.scenarios.iter().all(|s| s.trades.is_empty()));
        let md = sim.to_markdown();
        assert_eq!(md.matches("No trades needed.").count(), 2, "{md}");
    }

    /// Half of this portfolio is in bonds without a price. They look like 0 %,
    /// so the suggestion to buy bonds needs a warning.
    #[test]
    fn test_positions_without_a_price_are_named() {
        let mut portfolio = Portfolio::new();
        for (name, class, price, status) in [
            ("SHARES", "Stocks", 100.0, PriceStatus::Live),
            ("BONDS", "Bonds", 0.0, PriceStatus::Unavailable),
        ] {
            portfolio.add_position(PortfolioPosition::for_test(
                Some(name),
                class,
                5.0,
                price,
                status,
            ));
        }
        let policy = default_balanced_growth_policy();
        let simulation = simulate_rebalance(&portfolio, &policy, "EUR");
        for scenario in &simulation.scenarios {
            let expected = "Not included, because the price is missing: BONDS.";
            let text = &scenario.description;
            assert!(text.ends_with(expected), "{text}");
        }
        assert!(simulation.to_markdown().contains("missing: BONDS."));

        let complete = simulate_rebalance(&Portfolio::new(), &policy, "EUR");
        let text = &complete.scenarios[0].description;
        assert_eq!(text, "Rebalance all asset classes to policy targets.");
    }
}
