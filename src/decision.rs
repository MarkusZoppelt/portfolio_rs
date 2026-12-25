//! Drafts of decision records.

use crate::document::today;
use crate::policy::Policy;
use crate::review::Review;
use crate::services::portfolio_loader::{create_live_portfolio_with_logging, load_portfolio_file};

/// Generates the Markdown text of a decision record.
///
/// The draft has empty sections for the decision, the rationale, the risks and
/// the review date. If both the portfolio file `filename` and `policy_file` can
/// be read, it starts with the findings of a [`Review`]. Otherwise that section
/// is left out.
///
/// This fetches quotes to value the portfolio. It does not write any file.
pub async fn generate_decision_draft(
    filename: &str,
    policy_file: &str,
    title: &str,
    currency: &str,
) -> String {
    let date = today();
    let mut content = format!("# Decision: {title}\n\nDate: {date}\nStatus: Proposed\n\n");

    if !filename.is_empty() {
        if let Ok(positions_str) = load_portfolio_file(filename) {
            let (portfolio, _network_status) =
                create_live_portfolio_with_logging(positions_str, true).await;

            if let Ok(policy) = Policy::from_file(policy_file) {
                let review = Review::from_portfolio_and_policy(&portfolio, &policy, currency);

                content.push_str("## Context\n\n");
                content.push_str(&format!(
                    "Portfolio value: {:.2} {}\n\n",
                    review.portfolio_value, review.currency
                ));

                // A review always has at least one finding.
                content.push_str("Key findings from review:\n\n");
                for finding in &review.findings {
                    content.push_str(&format!("- {}: {}\n", finding.category, finding.message));
                }
                content.push('\n');
            }
        }
    }

    content.push_str("## Decision\n\n");
    content.push_str("## Rationale\n\n");
    content.push_str("## Risks\n\n");
    content.push_str("## Review Date\n\n");
    content
}
