# Library usage

The crate is also a library: `state::AppState` is an embedding-friendly
facade used by the HTTP API and external GUIs (e.g. a Tauri desktop app).
It loads portfolios/workspaces/policies, does position CRUD, and runs every
analysis (context, review, simulate, doctor, validate, reports) with
camelCase-serializable DTOs.

```rust
use portfolio_rs::AppState;

async fn total_value() -> eyre::Result<f64> {
    let state = AppState::new("EUR".to_string());
    state.load_file("positions.json").await?;
    let summary = state.get_portfolio_summary().await;
    Ok(summary.total_value)
}
```

## Changing positions

`add_position`, `update_position` and `delete_position` change the positions in
memory. Call `save` to write them to the portfolio file. Fields in the file that
the app does not know are kept.

If a value cannot be used, such as an empty asset class, you get an
`InvalidPositionError`. This lets you show the message next to your form and
treat all other errors differently:

```rust
use portfolio_rs::error::InvalidPositionError;
use portfolio_rs::state::{CreatePositionRequest, PositionDto};
use portfolio_rs::AppState;

async fn add(state: &AppState, request: CreatePositionRequest) -> eyre::Result<Option<PositionDto>> {
    match state.add_position(request).await {
        Ok(position) => {
            state.save().await?;
            Ok(Some(position))
        }
        Err(error) if error.is::<InvalidPositionError>() => {
            eprintln!("Please check your input: {error}");
            Ok(None)
        }
        Err(error) => Err(error),
    }
}
```

