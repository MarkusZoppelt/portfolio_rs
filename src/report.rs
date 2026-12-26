//! Weekly portfolio reports.

use crate::policy::Policy;
use crate::review::Review;
use crate::services::portfolio_loader::{create_live_portfolio_with, load_portfolio_file};
use crate::services::quotes::AnyProvider;
use std::sync::Arc;

/// Generates the Markdown text of a weekly report.
///
/// The report contains a summary of the portfolio file `filename` and its
/// review against `policy_file`. A part is left out if its file cannot be read.
///
/// This fetches quotes to value the portfolio. It does not write any file.
pub async fn generate_markdown_report(
    filename: &str,
    policy_file: &str,
    date: &str,
    currency: &str,
) -> String {
    generate_markdown_report_with(
        AnyProvider::configured(),
        filename,
        policy_file,
        date,
        currency,
    )
    .await
}

/// Does the work of [`generate_markdown_report`] with prices from `quotes`.
pub(crate) async fn generate_markdown_report_with(
    quotes: &AnyProvider,
    filename: &str,
    policy_file: &str,
    date: &str,
    currency: &str,
) -> String {
    let mut content = format!("# Weekly Portfolio Report\n\nDate: {date}\n\n");

    if !filename.is_empty() {
        if let Ok(positions_str) = load_portfolio_file(filename) {
            let (portfolio, network_status) =
                create_live_portfolio_with(Arc::new(quotes.clone()), positions_str, currency, true)
                    .await;

            content.push_str("## Portfolio Summary\n\n");
            content.push_str(&format!(
                "- Total Value: {:.2} {}\n",
                portfolio.total_value(),
                currency
            ));
            content.push_str(&format!("- Network Status: {network_status:?}\n\n"));

            if let Ok(policy) = Policy::from_file(policy_file) {
                let review = Review::from_portfolio_and_policy(&portfolio, &policy, currency);

                content.push_str("## Allocation vs Target\n\n");
                content.push_str("| Asset Class | Target | Actual | Drift | Status |\n");
                content.push_str("|-------------|--------|--------|-------|--------|\n");
                for alloc in &review.allocations {
                    let status = if alloc.within_tolerance { "✅" } else { "❌" };
                    content.push_str(&format!(
                        "| {} | {:.1}% | {:.1}% | {:+.1}% | {} |\n",
                        alloc.asset_class,
                        alloc.target_percent,
                        alloc.actual_percent,
                        alloc.drift_percent,
                        status
                    ));
                }
                content.push('\n');

                // A review always has at least one finding and one action.
                content.push_str("## Findings\n\n");
                for finding in &review.findings {
                    content.push_str(&format!(
                        "- **{}**: {}\n",
                        finding.category, finding.message
                    ));
                }
                content.push('\n');

                content.push_str("## Suggested Actions\n\n");
                for action in &review.suggested_actions {
                    content.push_str(&format!("- {action}\n"));
                }
                content.push('\n');
            }
        }
    }

    content.push_str("## Notes\n\n");
    content
}
