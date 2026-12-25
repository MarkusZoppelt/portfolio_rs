//! Error types that callers may want to tell apart.
//!
//! Most functions in this crate return an [`eyre::Result`]. The types in this
//! module mark the errors that a user can fix by changing their input.

use thiserror::Error;

/// The error for a new or changed position that contains an unusable value.
///
/// [`AppState::add_position`] and [`AppState::update_position`] return it
/// inside an [`eyre::Report`]. Use [`eyre::Report::downcast_ref`] to tell it
/// apart from other errors. The HTTP API responds with status 400.
///
/// The message contains the reason, for example
/// `invalid position: assetClass must not be empty`.
///
/// [`AppState::add_position`]: crate::state::AppState::add_position
/// [`AppState::update_position`]: crate::state::AppState::update_position
#[derive(Debug, Error)]
#[error("invalid position: {0}")]
pub struct InvalidPositionError(pub(crate) String);

/// A problem with the purchase form of the terminal UI.
///
/// The message is shown to the user as it is.
#[derive(Debug, Error)]
pub enum ValidationError {
    /// The date field is empty.
    #[error("Date is required")]
    DateRequired,

    /// The date is not a real date in the form `YYYY-MM-DD`.
    #[error("Invalid date: {0} (expected YYYY-MM-DD)")]
    InvalidDate(String),

    /// The quantity field is empty.
    #[error("Quantity is required")]
    QuantityRequired,

    /// The quantity is not a number, or it is too large to be saved.
    #[error("Invalid quantity format: {0}")]
    InvalidQuantity(String),

    /// The quantity is zero or negative.
    #[error("Quantity must be positive, got {0}")]
    NonPositiveQuantity(f64),

    /// The price is not a number, or it is too large to be saved.
    #[error("Invalid price format: {0}")]
    InvalidPrice(String),

    /// The price is negative.
    #[error("Price cannot be negative, got {0}")]
    NegativePrice(f64),
}
