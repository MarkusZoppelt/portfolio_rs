//! The `portfolio_rs` program. See [`portfolio_rs::cli`] for the commands.

use portfolio_rs::cli;

#[tokio::main]
async fn main() -> eyre::Result<()> {
    cli::run().await
}
