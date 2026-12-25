//! Investment policies: target allocations and limits for a portfolio.
//!
//! A policy is a TOML file. Use [`Policy::from_file`] to read one, or
//! [`policy_from_strategy`] to start from a template.
//!
//! # Examples
//!
//! ```
//! use portfolio_rs::Policy;
//!
//! let policy: Policy = r#"
//!     version = "1.0"
//!     name = "Simple"
//!     base_currency = "EUR"
//!     time_horizon_years = 10
//!     risk_profile = "moderate"
//!
//!     [[allocations]]
//!     asset_class = "Stocks"
//!     target_percent = 80.0
//!
//!     [[allocations]]
//!     asset_class = "Cash"
//!     target_percent = 20.0
//! "#
//! .parse()?;
//!
//! let stocks = policy.allocation_target("stocks").unwrap();
//! assert_eq!(stocks.target_percent, 80.0);
//! # Ok::<(), eyre::Report>(())
//! ```

use crate::money::is_storable;
use eyre::{bail, Result, WrapErr};
use serde::{Deserialize, Serialize};
use std::{
    fmt::{Display, Formatter},
    fs,
};

/// Returns the template for moderate risk over about 15 years.
pub fn default_balanced_growth_policy() -> Policy {
    Policy {
        version: CURRENT_POLICY_VERSION.to_string(),
        name: "Balanced Growth".to_string(),
        base_currency: "EUR".to_string(),
        time_horizon_years: 15,
        risk_profile: RiskProfile::Moderate,
        constraints: Constraints {
            minimum_cash_months: Some(6),
            minimum_cash_amount: Some(30000.0),
            single_position_limit_percent: Some(25.0),
            asset_class_limit_percent: Some(60.0),
        },
        allocations: vec![
            AllocationTarget {
                asset_class: "Stocks".to_string(),
                target_percent: 55.0,
                tolerance_percent: Some(10.0),
            },
            AllocationTarget {
                asset_class: "Bonds".to_string(),
                target_percent: 25.0,
                tolerance_percent: Some(5.0),
            },
            AllocationTarget {
                asset_class: "Cash".to_string(),
                target_percent: 10.0,
                tolerance_percent: Some(5.0),
            },
            AllocationTarget {
                asset_class: "Crypto".to_string(),
                target_percent: 5.0,
                tolerance_percent: Some(3.0),
            },
            AllocationTarget {
                asset_class: "Gold".to_string(),
                target_percent: 5.0,
                tolerance_percent: Some(3.0),
            },
        ],
    }
}

/// Returns the template for low risk over about 5 years.
pub fn default_capital_preservation_policy() -> Policy {
    Policy {
        version: CURRENT_POLICY_VERSION.to_string(),
        name: "Capital Preservation".to_string(),
        base_currency: "EUR".to_string(),
        time_horizon_years: 5,
        risk_profile: RiskProfile::Conservative,
        constraints: Constraints {
            minimum_cash_months: Some(12),
            minimum_cash_amount: Some(50000.0),
            single_position_limit_percent: Some(15.0),
            asset_class_limit_percent: Some(40.0),
        },
        allocations: vec![
            AllocationTarget {
                asset_class: "Bonds".to_string(),
                target_percent: 50.0,
                tolerance_percent: Some(5.0),
            },
            AllocationTarget {
                asset_class: "Cash".to_string(),
                target_percent: 30.0,
                tolerance_percent: Some(5.0),
            },
            AllocationTarget {
                asset_class: "Stocks".to_string(),
                target_percent: 15.0,
                tolerance_percent: Some(5.0),
            },
            AllocationTarget {
                asset_class: "Gold".to_string(),
                target_percent: 5.0,
                tolerance_percent: Some(2.0),
            },
        ],
    }
}

/// Returns the template for high risk over about 20 years.
pub fn default_aggressive_growth_policy() -> Policy {
    Policy {
        version: CURRENT_POLICY_VERSION.to_string(),
        name: "Aggressive Growth".to_string(),
        base_currency: "EUR".to_string(),
        time_horizon_years: 20,
        risk_profile: RiskProfile::Aggressive,
        constraints: Constraints {
            minimum_cash_months: Some(3),
            minimum_cash_amount: Some(15000.0),
            single_position_limit_percent: Some(30.0),
            asset_class_limit_percent: Some(70.0),
        },
        allocations: vec![
            AllocationTarget {
                asset_class: "Stocks".to_string(),
                target_percent: 70.0,
                tolerance_percent: Some(10.0),
            },
            AllocationTarget {
                asset_class: "Crypto".to_string(),
                target_percent: 10.0,
                tolerance_percent: Some(5.0),
            },
            AllocationTarget {
                asset_class: "Bonds".to_string(),
                target_percent: 10.0,
                tolerance_percent: Some(5.0),
            },
            AllocationTarget {
                asset_class: "Cash".to_string(),
                target_percent: 5.0,
                tolerance_percent: Some(3.0),
            },
            AllocationTarget {
                asset_class: "Gold".to_string(),
                target_percent: 5.0,
                tolerance_percent: Some(3.0),
            },
        ],
    }
}

/// Returns the template with the given name.
///
/// The names are `balanced-growth`, `capital-preservation`, `aggressive-growth`
/// and `custom`. Returns `None` for any other name.
pub fn policy_from_strategy(strategy: &str) -> Option<Policy> {
    match strategy {
        "balanced-growth" => Some(default_balanced_growth_policy()),
        "capital-preservation" => Some(default_capital_preservation_policy()),
        "aggressive-growth" => Some(default_aggressive_growth_policy()),
        "custom" => Some(Policy {
            version: CURRENT_POLICY_VERSION.to_string(),
            name: "Custom".to_string(),
            base_currency: "EUR".to_string(),
            time_horizon_years: 10,
            risk_profile: RiskProfile::Moderate,
            constraints: Constraints::default(),
            allocations: vec![AllocationTarget {
                asset_class: "Cash".to_string(),
                target_percent: 100.0,
                tolerance_percent: None,
            }],
        }),
        _ => None,
    }
}

/// The version of the policy format that this release writes.
pub const CURRENT_POLICY_VERSION: &str = "1.0";

/// An investment policy.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Policy {
    /// The version of the policy format.
    pub version: String,
    /// The name of the policy.
    pub name: String,
    /// The currency of all amounts in the policy.
    pub base_currency: String,
    /// How long the money is meant to stay invested, in years.
    pub time_horizon_years: u32,
    /// How much risk is acceptable.
    pub risk_profile: RiskProfile,
    /// Limits that apply in addition to the targets.
    #[serde(default)]
    pub constraints: Constraints,
    /// The target share of each asset class.
    #[serde(default)]
    pub allocations: Vec<AllocationTarget>,
}

/// How much risk is acceptable. For information only, it does not change any
/// check.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum RiskProfile {
    /// Low risk.
    Conservative,
    /// Medium risk.
    Moderate,
    /// High risk.
    Aggressive,
}

impl Display for RiskProfile {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            RiskProfile::Conservative => write!(f, "conservative"),
            RiskProfile::Moderate => write!(f, "moderate"),
            RiskProfile::Aggressive => write!(f, "aggressive"),
        }
    }
}

/// Limits for a portfolio. A limit that is `None` is not checked.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Constraints {
    /// The cash reserve in months of expenses. Cannot be checked yet, because
    /// expenses are not known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub minimum_cash_months: Option<u32>,
    /// The smallest cash reserve in the base currency.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub minimum_cash_amount: Option<f64>,
    /// The largest share of a single position in percent. Cash does not count.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub single_position_limit_percent: Option<f64>,
    /// The largest share of a single asset class in percent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asset_class_limit_percent: Option<f64>,
}

/// The target share of one asset class.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AllocationTarget {
    /// The name of the asset class. Upper and lower case do not matter.
    pub asset_class: String,
    /// The target share in percent.
    pub target_percent: f64,
    /// How far the share may be from the target, in percentage points. The
    /// default is 5.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tolerance_percent: Option<f64>,
}

impl Policy {
    /// Reads and checks a policy file.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be read, is not valid TOML or fails
    /// [`Policy::validate`].
    pub fn from_file(path: &str) -> Result<Self> {
        let content = fs::read_to_string(path)
            .wrap_err_with(|| format!("failed to read policy file: {path}"))?;
        content.parse::<Policy>()
    }

    /// Converts the policy to TOML, as stored in a policy file.
    ///
    /// # Errors
    ///
    /// Returns an error if the policy cannot be converted.
    pub fn to_toml(&self) -> Result<String> {
        toml::to_string_pretty(self).wrap_err("failed to serialize policy to TOML")
    }

    /// Checks that the policy can be used to review a portfolio.
    ///
    /// [`Policy::from_file`] and the [`FromStr`](std::str::FromStr)
    /// implementation call this for you. Call it yourself after you build or
    /// change a policy in code.
    ///
    /// # Errors
    ///
    /// Returns an error that describes the first problem found:
    ///
    /// - A target, tolerance or constraint is negative, `NaN` or larger than
    ///   [`MAX_STORABLE_VALUE`](crate::money::MAX_STORABLE_VALUE).
    /// - An asset class has more than one target. Upper and lower case do not
    ///   matter, so `Stocks` and `stocks` are the same class.
    /// - The targets do not add up to 100%. A difference of 0.01 is allowed
    ///   for rounding.
    pub fn validate(&self) -> Result<()> {
        // A limit that is NaN or too large would never report a violation.
        let is_usable = |v: f64| v >= 0.0 && is_storable(v);
        let mut classes = std::collections::HashSet::new();
        for allocation in &self.allocations {
            let class = &allocation.asset_class;
            if !is_usable(allocation.target_percent) {
                bail!("allocation target for '{class}' must be a number of at least 0");
            }
            if !allocation.tolerance_percent.is_none_or(is_usable) {
                bail!("tolerance for '{class}' must be a number of at least 0");
            }
            if !classes.insert(class.to_lowercase()) {
                bail!("asset class '{class}' has more than one allocation target");
            }
        }
        let constraints = &self.constraints;
        for (name, value) in [
            ("minimum_cash_amount", constraints.minimum_cash_amount),
            (
                "single_position_limit_percent",
                constraints.single_position_limit_percent,
            ),
            (
                "asset_class_limit_percent",
                constraints.asset_class_limit_percent,
            ),
        ] {
            if !value.is_none_or(is_usable) {
                bail!("constraint {name} must be a number of at least 0");
            }
        }

        // Allow small rounding slack (e.g. 33.4 + 33.3 + 33.3).
        const ALLOCATION_SUM_TOLERANCE: f64 = 0.01;
        let total: f64 = self.allocations.iter().map(|a| a.target_percent).sum();
        if (total - 100.0).abs() > ALLOCATION_SUM_TOLERANCE {
            return Err(eyre::eyre!(
                "policy allocation targets must sum to 100%, got {:.2}%",
                total
            ));
        }

        Ok(())
    }

    /// Returns the target for an asset class, ignoring case.
    ///
    /// Returns `None` if the policy has no target for it.
    pub fn allocation_target(&self, asset_class: &str) -> Option<&AllocationTarget> {
        self.allocations
            .iter()
            .find(|a| is_same_asset_class(&a.asset_class, asset_class))
    }
}

/// Compares the names of two asset classes, ignoring case in any language.
pub(crate) fn is_same_asset_class(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

impl std::str::FromStr for Policy {
    type Err = eyre::Report;

    fn from_str(content: &str) -> Result<Self, Self::Err> {
        let policy: Policy = toml::from_str(content).wrap_err("failed to parse policy TOML")?;
        policy.validate()?;
        Ok(policy)
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use super::*;

    #[test]
    fn test_policy_from_str_valid() {
        let toml = r#"
version = "1.0"
name = "Balanced Growth"
base_currency = "EUR"
time_horizon_years = 15
risk_profile = "moderate"

[constraints]
minimum_cash_months = 6
minimum_cash_amount = 30000.0
single_position_limit_percent = 25.0

[[allocations]]
asset_class = "Stocks"
target_percent = 55.0
tolerance_percent = 10.0

[[allocations]]
asset_class = "Bonds"
target_percent = 25.0
tolerance_percent = 5.0

[[allocations]]
asset_class = "Cash"
target_percent = 10.0
tolerance_percent = 5.0

[[allocations]]
asset_class = "Crypto"
target_percent = 5.0
tolerance_percent = 3.0

[[allocations]]
asset_class = "Gold"
target_percent = 5.0
tolerance_percent = 3.0
"#;

        let policy = Policy::from_str(toml).unwrap();
        assert_eq!(policy.version, "1.0");
        assert_eq!(policy.name, "Balanced Growth");
        assert_eq!(policy.base_currency, "EUR");
        assert_eq!(policy.time_horizon_years, 15);
        assert_eq!(policy.risk_profile, RiskProfile::Moderate);
        assert_eq!(policy.constraints.minimum_cash_months, Some(6));
        assert_eq!(policy.allocations.len(), 5);
    }

    #[test]
    fn test_policy_validation_rejects_unusable_values() {
        let error = |change: fn(&mut Policy)| {
            let mut policy = default_balanced_growth_policy();
            change(&mut policy);
            policy.validate().unwrap_err().to_string()
        };
        for (message, expected) in [
            (
                error(|p| p.allocations[0].target_percent = f64::NAN),
                "allocation target for 'Stocks' must be a number of at least 0",
            ),
            (
                error(|p| p.allocations[0].target_percent = -5.0),
                "allocation target for 'Stocks' must be a number of at least 0",
            ),
            (
                error(|p| p.allocations[1].tolerance_percent = Some(-1.0)),
                "tolerance for 'Bonds' must be a number of at least 0",
            ),
            (
                error(|p| p.allocations[1].asset_class = "stocks".to_string()),
                "asset class 'stocks' has more than one allocation target",
            ),
            (
                error(|p| p.constraints.minimum_cash_amount = Some(1e30)),
                "constraint minimum_cash_amount must be a number of at least 0",
            ),
        ] {
            assert_eq!(message, expected);
        }
    }

    #[test]
    fn test_policy_validation_allocation_sum() {
        let toml = r#"
version = "1.0"
name = "Invalid"
base_currency = "EUR"
time_horizon_years = 10
risk_profile = "moderate"

[[allocations]]
asset_class = "Stocks"
target_percent = 50.0

[[allocations]]
asset_class = "Bonds"
target_percent = 30.0
"#;

        let result = Policy::from_str(toml);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("must sum to 100%"));
    }

    #[test]
    fn test_policy_get_allocation() {
        let toml = r#"
version = "1.0"
name = "Test"
base_currency = "EUR"
time_horizon_years = 10
risk_profile = "moderate"

[[allocations]]
asset_class = "Stocks"
target_percent = 60.0

[[allocations]]
asset_class = "Bonds"
target_percent = 40.0
"#;

        let policy = Policy::from_str(toml).unwrap();
        let stocks = policy.allocation_target("Stocks");
        assert!(stocks.is_some());
        assert_eq!(stocks.unwrap().target_percent, 60.0);
        assert!(policy.allocation_target("Missing").is_none());
    }

    #[test]
    fn test_policy_roundtrip() {
        let toml = r#"
version = "1.0"
name = "Test"
base_currency = "USD"
time_horizon_years = 5
risk_profile = "conservative"

[constraints]
single_position_limit_percent = 20.0

[[allocations]]
asset_class = "Cash"
target_percent = 100.0
"#;

        let policy = Policy::from_str(toml).unwrap();
        let serialized = policy.to_toml().unwrap();
        let reparsed = Policy::from_str(&serialized).unwrap();
        assert_eq!(policy.name, reparsed.name);
        assert_eq!(policy.base_currency, reparsed.base_currency);
        assert_eq!(policy.allocations.len(), reparsed.allocations.len());
    }

    #[test]
    fn test_strategy_templates_are_valid_and_roundtrip() {
        for (strategy, name, risk, horizon) in [
            (
                "balanced-growth",
                "Balanced Growth",
                RiskProfile::Moderate,
                15,
            ),
            (
                "capital-preservation",
                "Capital Preservation",
                RiskProfile::Conservative,
                5,
            ),
            (
                "aggressive-growth",
                "Aggressive Growth",
                RiskProfile::Aggressive,
                20,
            ),
            ("custom", "Custom", RiskProfile::Moderate, 10),
        ] {
            let policy = policy_from_strategy(strategy).unwrap();
            assert_eq!(policy.name, name);
            assert_eq!(policy.risk_profile, risk);
            assert_eq!(policy.time_horizon_years, horizon);
            policy.validate().unwrap();
            let reparsed = Policy::from_str(&policy.to_toml().unwrap()).unwrap();
            assert_eq!(reparsed.allocations.len(), policy.allocations.len());
        }
        assert!(policy_from_strategy("yolo").is_none());
    }

    #[test]
    fn test_risk_profile_display() {
        assert_eq!(RiskProfile::Conservative.to_string(), "conservative");
        assert_eq!(RiskProfile::Moderate.to_string(), "moderate");
        assert_eq!(RiskProfile::Aggressive.to_string(), "aggressive");
    }

    #[test]
    fn test_policy_from_file_errors() {
        let err = Policy::from_file("/nonexistent/policy.toml").unwrap_err();
        assert_eq!(
            err.to_string(),
            "failed to read policy file: /nonexistent/policy.toml"
        );
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("policy.toml");
        std::fs::write(&path, "not = [toml").unwrap();
        let err = Policy::from_file(path.to_str().unwrap()).unwrap_err();
        assert_eq!(err.to_string(), "failed to parse policy TOML");
    }
}
