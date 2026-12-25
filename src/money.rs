//! Decimal money math.
//!
//! Stored data and DTO/HTTP shapes stay `f64`; values are converted to
//! [`Decimal`] at the start of a calculation and back to `f64` only at that
//! boundary, so sums and products of prices, quantities and FX rates do not
//! accumulate binary floating-point error.
//!
//! # Overflow
//!
//! The arithmetic operators of [`Decimal`] and [`Iterator::sum`] panic when a
//! result is too large. A single wrong number in a portfolio file could crash
//! the program that way. Use the `saturating_*` methods of [`Decimal`] and
//! [`saturating_sum`] instead. They return the largest or smallest possible
//! value. For division, use [`div`], which returns `None`.

use rust_decimal::prelude::{FromPrimitive, ToPrimitive};
pub use rust_decimal::Decimal;

/// `f64` -> [`Decimal`]. Non-finite or out-of-range input becomes zero.
pub fn dec(value: f64) -> Decimal {
    Decimal::from_f64(value).unwrap_or(Decimal::ZERO)
}

/// The largest quantity, price or amount that a portfolio may contain.
///
/// This is far more than any real holding, and it leaves a [`Decimal`] enough
/// room for decimal places. Negative values may go down to
/// `-MAX_STORABLE_VALUE`.
pub const MAX_STORABLE_VALUE: f64 = 1e18;

/// Returns `true` if a portfolio file may contain `value`.
///
/// The value must be between `-MAX_STORABLE_VALUE` and [`MAX_STORABLE_VALUE`].
/// `NaN` is not storable. Decimal places beyond the precision of [`Decimal`]
/// are rounded when the file is read.
///
/// # Examples
///
/// ```
/// use portfolio_rs::money::{is_storable, MAX_STORABLE_VALUE};
///
/// assert!(is_storable(-12.5));
/// assert!(is_storable(MAX_STORABLE_VALUE));
/// assert!(!is_storable(1e30));
/// assert!(!is_storable(f64::NAN));
/// ```
pub fn is_storable(value: f64) -> bool {
    value.abs() <= MAX_STORABLE_VALUE
}

/// [`Decimal`] -> `f64`, for DTOs, display and other f64 boundaries.
pub fn to_f64(value: Decimal) -> f64 {
    value.to_f64().unwrap_or(0.0)
}

/// Adds up `values` without panicking on overflow.
///
/// If a partial sum is out of range, it becomes [`Decimal::MAX`] or
/// [`Decimal::MIN`].
///
/// # Examples
///
/// ```
/// use portfolio_rs::money::{dec, saturating_sum, Decimal};
///
/// assert_eq!(saturating_sum([dec(0.1), dec(0.2)]), dec(0.3));
/// assert_eq!(saturating_sum([Decimal::MAX, dec(1.0)]), Decimal::MAX);
/// ```
pub fn saturating_sum(values: impl IntoIterator<Item = Decimal>) -> Decimal {
    values
        .into_iter()
        .fold(Decimal::ZERO, Decimal::saturating_add)
}

/// `a / b`, or `None` when `b` is zero or the result overflows.
pub fn div(a: Decimal, b: Decimal) -> Option<Decimal> {
    a.checked_div(b)
}

/// Percentage change `(current - base) / base * 100`; `None` unless `base > 0`.
pub fn percent_change(current: Decimal, base: Decimal) -> Option<Decimal> {
    if base <= Decimal::ZERO {
        return None;
    }
    div(current.saturating_sub(base), base).map(|r| r.saturating_mul(Decimal::ONE_HUNDRED))
}

/// `part / whole * 100`; `None` unless `whole > 0`.
pub fn percent_of(part: Decimal, whole: Decimal) -> Option<Decimal> {
    if whole <= Decimal::ZERO {
        return None;
    }
    div(part.saturating_mul(Decimal::ONE_HUNDRED), whole)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decimal_sums_are_exact() {
        let total = saturating_sum([0.1, 0.2].map(dec));
        assert_eq!(total, dec(0.3));
        assert_eq!(to_f64(total), 0.3);
        // The f64 sum is not.
        assert_ne!(0.1_f64 + 0.2, 0.3);
    }

    #[test]
    fn overflow_saturates() {
        assert_eq!(percent_change(Decimal::MAX, dec(0.5)), None);
        assert_eq!(
            percent_change(Decimal::MAX, Decimal::ONE),
            Some(Decimal::MAX)
        );
        assert_eq!(percent_of(Decimal::MAX, dec(0.5)), None);
    }

    #[test]
    fn non_finite_and_division_by_zero_are_safe() {
        assert_eq!(dec(f64::NAN), Decimal::ZERO);
        assert_eq!(dec(f64::INFINITY), Decimal::ZERO);
        assert_eq!(div(Decimal::ONE, Decimal::ZERO), None);
        assert_eq!(percent_change(dec(110.0), Decimal::ZERO), None);
        assert_eq!(percent_change(dec(110.0), dec(100.0)), Some(dec(10.0)));
    }
}
