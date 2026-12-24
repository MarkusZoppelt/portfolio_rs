//! Decimal money math.
//!
//! Stored data and DTO/HTTP shapes stay `f64`; values are converted to
//! [`Decimal`] at the start of a calculation and back to `f64` only at that
//! boundary, so sums and products of prices, quantities and FX rates do not
//! accumulate binary floating-point error.
//!
//! The `Decimal` operators and `Iterator::sum` panic on overflow, which one
//! absurd number in a file would be enough to cause. Use the `saturating_*`
//! methods and [`sum`] instead; [`div`] returns `None`.

use rust_decimal::prelude::{FromPrimitive, ToPrimitive};
pub use rust_decimal::Decimal;

/// `f64` -> [`Decimal`]. Non-finite or out-of-range input becomes zero.
pub fn dec(value: f64) -> Decimal {
    Decimal::from_f64(value).unwrap_or(Decimal::ZERO)
}

/// Largest accepted quantity, price or amount: far above any real holding,
/// and small enough for a [`Decimal`] with room for its fraction.
pub const MAX_VALUE: f64 = 1e18;

/// Whether `value` can be stored and read back: finite, at most
/// [`MAX_VALUE`] in size, and not so small that it would become zero.
pub fn is_storable(value: f64) -> bool {
    value.abs() <= MAX_VALUE && (value == 0.0 || !dec(value).is_zero())
}

/// [`Decimal`] -> `f64`, for DTOs, display and other f64 boundaries.
pub fn to_f64(value: Decimal) -> f64 {
    value.to_f64().unwrap_or(0.0)
}

/// Sum that stops at the largest [`Decimal`] instead of panicking.
pub fn sum(values: impl IntoIterator<Item = Decimal>) -> Decimal {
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
        let total = sum([0.1, 0.2].map(dec));
        assert_eq!(total, dec(0.3));
        assert_eq!(to_f64(total), 0.3);
        // The f64 sum is not.
        assert_ne!(0.1_f64 + 0.2, 0.3);
    }

    #[test]
    fn overflow_saturates() {
        assert_eq!(sum([Decimal::MAX, Decimal::MAX]), Decimal::MAX);
        assert_eq!(percent_change(Decimal::MAX, dec(0.5)), None);
        assert_eq!(
            percent_change(Decimal::MAX, Decimal::ONE),
            Some(Decimal::MAX)
        );
        assert_eq!(percent_of(Decimal::MAX, dec(0.5)), None);
    }

    #[test]
    fn storable_values_survive_the_decimal_conversion() {
        for ok in [0.0, -5.0, 1e-8, MAX_VALUE, -MAX_VALUE] {
            assert!(is_storable(ok), "{ok}");
        }
        for bad in [f64::NAN, f64::INFINITY, 1.1e18, -1e30, 1e-30] {
            assert!(!is_storable(bad), "{bad}");
        }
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
