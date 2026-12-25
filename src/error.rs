//! Error types for portfolio_rs
//!
//! This module defines domain-specific error types that provide clear,
//! actionable error messages to users.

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

/// Validation errors for user input in the TUI.
///
/// These errors are shown directly to users and should be clear and actionable.
#[derive(Debug, Error)]
pub enum ValidationError {
    #[error("Date is required")]
    DateRequired,

    #[error("Invalid date: {0} (expected YYYY-MM-DD)")]
    InvalidDate(String),

    #[error("Quantity is required")]
    QuantityRequired,

    #[error("Invalid quantity format: {0}")]
    InvalidQuantity(String),

    #[error("Quantity must be positive, got {0}")]
    NonPositiveQuantity(f64),

    #[error("Invalid price format: {0}")]
    InvalidPrice(String),

    #[error("Price cannot be negative, got {0}")]
    NegativePrice(f64),
}
