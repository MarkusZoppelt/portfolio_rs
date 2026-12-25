//! Checks for portfolio files.

use eyre::{Result, WrapErr};
use serde::{Deserialize, Serialize};

use crate::money::to_f64;
use crate::position::{parse_purchase_date, positions_from_str};
use crate::services::portfolio_loader::load_portfolio_file;

/// How serious a [`ValidationIssue`] is.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "PascalCase")]
pub enum ValidationSeverity {
    /// The position cannot be used as intended. The file is not valid.
    Error,
    /// The position works, but something about it is unusual.
    Warning,
}

/// One problem found in a portfolio file.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ValidationIssue {
    /// How serious the problem is.
    pub severity: ValidationSeverity,
    /// The name of the affected position, or its ticker if it has no name.
    pub position: Option<String>,
    /// A description of the problem.
    pub message: String,
}

/// The result of [`validate_portfolio_file`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ValidationReport {
    /// The path of the checked file.
    pub file_path: String,
    /// `true` if there are no errors. Warnings do not matter.
    pub valid: bool,
    /// The number of positions in the file.
    pub position_count: usize,
    /// All problems, in the order of the positions.
    pub issues: Vec<ValidationIssue>,
    /// The number of issues with [`ValidationSeverity::Error`].
    pub error_count: usize,
    /// The number of issues with [`ValidationSeverity::Warning`].
    pub warning_count: usize,
}

/// Validates a portfolio JSON file and returns a structured report.
///
/// Problems in the positions are part of the report. A negative amount is an
/// error, for example, and a purchase date that cannot be read is a warning.
/// The report is valid as long as it contains no errors.
///
/// # Errors
///
/// Returns an error if the file cannot be read or is not valid portfolio JSON.
pub fn validate_portfolio_file(file_path: &str) -> Result<ValidationReport> {
    let content = load_portfolio_file(file_path)
        .wrap_err_with(|| format!("failed to load portfolio file: {file_path}"))?;

    let positions =
        positions_from_str(&content).wrap_err_with(|| format!("invalid JSON in {file_path}"))?;

    let mut issues = Vec::new();
    let mut seen_tickers = std::collections::HashSet::new();

    for pos in &positions {
        let name = pos.display_name();
        let asset_class = pos.asset_class();
        let amount = pos.amount();

        if name == "Unknown" {
            issues.push(ValidationIssue {
                severity: ValidationSeverity::Warning,
                position: Some(name.to_string()),
                message: "Position has no Name or Ticker".to_string(),
            });
        }

        if asset_class.is_empty() {
            issues.push(ValidationIssue {
                severity: ValidationSeverity::Error,
                position: Some(name.to_string()),
                message: "Position has no AssetClass".to_string(),
            });
        }

        if amount < 0.0 {
            issues.push(ValidationIssue {
                severity: ValidationSeverity::Error,
                position: Some(name.to_string()),
                message: format!("Position has negative amount: {amount}"),
            });
        }

        if amount == 0.0 {
            issues.push(ValidationIssue {
                severity: ValidationSeverity::Warning,
                position: Some(name.to_string()),
                message: "Position has zero amount".to_string(),
            });
        }

        let is_cash = asset_class.eq_ignore_ascii_case("cash");
        if is_cash && pos.ticker().is_some() {
            issues.push(ValidationIssue {
                severity: ValidationSeverity::Warning,
                position: Some(name.to_string()),
                message: "Cash position should not have a ticker".to_string(),
            });
        }

        if !is_cash && pos.ticker().is_none() {
            issues.push(ValidationIssue {
                severity: ValidationSeverity::Warning,
                position: Some(name.to_string()),
                message: "Position has no ticker — live pricing unavailable".to_string(),
            });
        }

        // With purchases, `amount` is already their quantity sum, so the two
        // cannot disagree here.
        for purchase in pos.purchases() {
            let date = purchase.date.as_deref().filter(|d| !d.trim().is_empty());
            if let Some(date) = date.filter(|d| parse_purchase_date(d).is_none()) {
                issues.push(ValidationIssue {
                    severity: ValidationSeverity::Warning,
                    position: Some(name.to_string()),
                    message: format!("Invalid purchase date: '{date}'"),
                });
            }
            if let Some(price) = purchase.price.map(to_f64) {
                if price < 0.0 {
                    issues.push(ValidationIssue {
                        severity: ValidationSeverity::Error,
                        position: Some(name.to_string()),
                        message: format!("Negative purchase price: {price}"),
                    });
                }
            }
        }

        if let Some(ticker) = pos.ticker() {
            if !seen_tickers.insert(ticker) {
                issues.push(ValidationIssue {
                    severity: ValidationSeverity::Warning,
                    position: Some(name.to_string()),
                    message: format!("Duplicate ticker '{ticker}' in portfolio"),
                });
            }
        }
    }

    let error_count = issues
        .iter()
        .filter(|i| i.severity == ValidationSeverity::Error)
        .count();
    let warning_count = issues
        .iter()
        .filter(|i| i.severity == ValidationSeverity::Warning)
        .count();

    Ok(ValidationReport {
        file_path: file_path.to_string(),
        valid: error_count == 0,
        position_count: positions.len(),
        issues,
        error_count,
        warning_count,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn validate(json: &str) -> ValidationReport {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("positions.json");
        std::fs::write(&path, json).unwrap();
        validate_portfolio_file(path.to_str().unwrap()).unwrap()
    }

    fn messages(report: &ValidationReport) -> Vec<(ValidationSeverity, String, String)> {
        report
            .issues
            .iter()
            .map(|i| (i.severity, i.position.clone().unwrap(), i.message.clone()))
            .collect()
    }

    #[test]
    fn test_unreadable_purchase_date_is_a_warning() {
        let report = validate(
            r#"[{"Name": "Fund", "Ticker": "FAKE", "AssetClass": "Stocks", "Amount": 2,
                 "Purchases": [{"Date": "soon", "Quantity": 1}, {"Date": "", "Quantity": 1}]}]"#,
        );
        assert!(report.valid);
        assert_eq!(
            messages(&report),
            vec![(
                ValidationSeverity::Warning,
                "Fund".to_string(),
                "Invalid purchase date: 'soon'".to_string()
            )]
        );
    }

    #[test]
    fn test_clean_file_is_valid_without_issues() {
        let report = validate(
            r#"[{"Name": "Fake ETF", "Ticker": "FAKEETF", "AssetClass": "Stocks",
                 "Amount": 2, "Purchases": [{"Quantity": 2, "Price": 10}]},
                {"Name": "Cash", "AssetClass": "Cash", "Amount": 100}]"#,
        );
        assert!(report.valid);
        assert_eq!(report.position_count, 2);
        assert!(report.issues.is_empty(), "{:?}", report.issues);
        assert_eq!((report.error_count, report.warning_count), (0, 0));
    }

    #[test]
    fn test_every_issue_is_reported() {
        use ValidationSeverity::{Error, Warning};
        let report = validate(
            r#"[{"AssetClass": "Stocks", "Amount": 1},
                {"Name": "No Class", "Ticker": "FAKEA", "AssetClass": "", "Amount": -1},
                {"Name": "Zero", "Ticker": "FAKEB", "AssetClass": "Stocks", "Amount": 0},
                {"Name": "Ticker Cash", "Ticker": "FAKEC", "AssetClass": "cash", "Amount": 5},
                {"Name": "Bad Price", "Ticker": "FAKEA", "AssetClass": "Stocks", "Amount": 1,
                 "Purchases": [{"Quantity": 1, "Price": -3}, {"Quantity": 0}]}]"#,
        );
        let s = |x: &str| x.to_string();
        assert_eq!(
            messages(&report),
            [
                (Warning, s("Unknown"), s("Position has no Name or Ticker")),
                (
                    Warning,
                    s("Unknown"),
                    s("Position has no ticker — live pricing unavailable")
                ),
                (Error, s("No Class"), s("Position has no AssetClass")),
                (Error, s("No Class"), s("Position has negative amount: -1")),
                (Warning, s("Zero"), s("Position has zero amount")),
                (
                    Warning,
                    s("Ticker Cash"),
                    s("Cash position should not have a ticker")
                ),
                (Error, s("Bad Price"), s("Negative purchase price: -3")),
                (
                    Warning,
                    s("Bad Price"),
                    s("Duplicate ticker 'FAKEA' in portfolio")
                ),
            ]
        );
        assert!(!report.valid);
        assert_eq!((report.error_count, report.warning_count), (3, 5));
    }

    #[test]
    fn test_unreadable_or_invalid_files_are_errors() {
        let err = validate_portfolio_file("/nonexistent/positions.json").unwrap_err();
        assert_eq!(
            err.to_string(),
            "failed to load portfolio file: /nonexistent/positions.json"
        );

        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("positions.json");
        std::fs::write(&path, "not json").unwrap();
        let path = path.to_str().unwrap();
        let err = validate_portfolio_file(path).unwrap_err();
        assert_eq!(err.to_string(), format!("invalid JSON in {path}"));
    }
}
