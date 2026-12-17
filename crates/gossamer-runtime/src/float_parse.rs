//! Parsing a decimal number to the nearest `f32`.
//!
//! The text is parsed to the nearest `f64` and narrowed. Every point halfway
//! between two adjacent `f32` values is exact in `f64`, and rounding keeps
//! order, so the `f64` never lands past such a point from the side the text is
//! on; narrowing it gives the nearest `f32` unless it sits exactly on one. In
//! that case the text is compared with the point exactly.
//!
//! This keeps the `f32` instance of the standard library's decimal parser out
//! of the runtime: a second instance stops its shared digit parser from being
//! inlined into the `f64` parse every `to_f64()` uses.

use std::cmp::Ordering;

use num_bigint::BigUint;

/// The `f32` nearest the number `text` spells, ties to even, in the grammar
/// `str::parse::<f32>` reads; `None` when `text` spells no number.
#[must_use]
pub fn parse_f32(text: &str) -> Option<f32> {
    let wide: f64 = text.parse().ok()?;
    let narrow = wide as f32;
    if !wide.is_finite() || f64::from(narrow) == wide {
        return Some(narrow);
    }
    let magnitude = wide.abs();
    let below = largest_f32_not_above(magnitude);
    let midpoint = f64::from(below) + ulp_of(below) / 2.0;
    if magnitude != midpoint {
        return Some(narrow);
    }
    let above = if below == f32::MAX {
        f32::INFINITY
    } else {
        f32::from_bits(below.to_bits() + 1)
    };
    let nearest = match compare_with(text, midpoint)? {
        Ordering::Less => below,
        Ordering::Greater => above,
        Ordering::Equal => narrow.abs(),
    };
    Some(if wide < 0.0 { -nearest } else { nearest })
}

/// The largest finite non-negative `f32` at or below the finite non-negative
/// `value`.
fn largest_f32_not_above(value: f64) -> f32 {
    let rounded = value as f32;
    if rounded.is_infinite() || f64::from(rounded) > value {
        f32::from_bits(rounded.to_bits() - 1)
    } else {
        rounded
    }
}

/// The gap from the non-negative finite `value` to the next `f32` up, as the
/// format spaces it (the gap above `f32::MAX` included).
fn ulp_of(value: f32) -> f64 {
    let exponent = (value.to_bits() >> 23) & 0xff;
    // Subnormals and the smallest normal binade share one spacing.
    let power = i32::try_from(exponent.max(1)).unwrap_or(1) - 127 - 23;
    2f64.powi(power)
}

/// How the magnitude of the number `text` spells compares with the finite
/// non-negative `point`, exactly; `None` when `text` is not a decimal number.
fn compare_with(text: &str, point: f64) -> Option<Ordering> {
    let text = text.trim_start_matches(['+', '-']);
    let (mantissa, exponent) = match text.find(['e', 'E']) {
        Some(at) => (&text[..at], text[at + 1..].parse::<i64>().ok()?),
        None => (text, 0),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits: String = whole.chars().chain(fraction.chars()).collect();
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let ten_power = exponent.checked_sub(i64::try_from(fraction.len()).ok()?)?;
    let mut left = BigUint::parse_bytes(digits.as_bytes(), 10)?;
    let bits = point.to_bits();
    let stored_exponent = i64::try_from((bits >> 52) & 0x7ff).ok()?;
    let stored_fraction = bits & ((1 << 52) - 1);
    let (significand, two_power) = if stored_exponent == 0 {
        (stored_fraction, -1074)
    } else {
        (stored_fraction | (1 << 52), stored_exponent - 1075)
    };
    let mut right = BigUint::from(significand);
    let ten = BigUint::from(10u8);
    let scale = |value: &mut BigUint, power: i64, by: &BigUint| {
        *value *= by.pow(u32::try_from(power).unwrap_or(u32::MAX));
    };
    if ten_power >= 0 {
        scale(&mut left, ten_power, &ten);
    } else {
        scale(&mut right, -ten_power, &ten);
    }
    let shift = usize::try_from(two_power.unsigned_abs()).ok()?;
    if two_power >= 0 {
        right <<= shift;
    } else {
        left <<= shift;
    }
    Some(left.cmp(&right))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_f32_matches_the_standard_parser() {
        let samples = [
            "0",
            "-0",
            "1",
            "0.1",
            "-2.5",
            "3.4028235e38",
            "3.4028236e38",
            "1e39",
            "1e-46",
            "1.4e-45",
            "7e-46",
            "inf",
            "-infinity",
            "NaN",
            "+1.25",
            ".5",
            "5.",
            // Exactly halfway between two f32 values, and just to either side.
            "16777217",
            "16777217.000000000000000000000001",
            "16777216.999999999999999999999999",
            "1.00000005960464477539062500000000000001",
            "1.00000005960464477539062499999999999999",
            "1.000000059604644775390625",
            "340282356779733661637539395458142568448",
            "340282356779733661637539395458142568447.9",
        ];
        for text in samples {
            let expected = text.parse::<f32>().ok();
            let found = parse_f32(text);
            // A NaN's bits are not specified, so two parses agree when both are NaN.
            if expected.is_some_and(f32::is_nan) {
                assert!(found.is_some_and(f32::is_nan), "{text}: {found:?}");
                continue;
            }
            assert_eq!(
                found.map(f32::to_bits),
                expected.map(f32::to_bits),
                "{text}: {found:?} != {expected:?}"
            );
        }
        assert_eq!(parse_f32("x"), None);
        assert_eq!(parse_f32(""), None);
    }

    #[test]
    fn parse_f32_matches_the_standard_parser_near_every_kind_of_midpoint() {
        let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        // Miri checks each path for undefined behaviour; the numeric sweep runs natively.
        let rounds = if cfg!(miri) { 40 } else { 200_000 };
        for _ in 0..rounds {
            let bits = u32::try_from(next() >> 33).unwrap_or(0);
            let low = f32::from_bits(bits);
            if !low.is_finite() || low == f32::MAX {
                continue;
            }
            let high = f32::from_bits(bits + 1);
            let midpoint = f64::midpoint(f64::from(low), f64::from(high));
            let shortest = format!("{midpoint:e}");
            let (mantissa, exponent) = shortest.split_once('e').unwrap_or((&shortest, "0"));
            let texts = [
                shortest.clone(),
                format!("{mantissa}1e{exponent}"),
                format!("{mantissa}000000000000000000001e{exponent}"),
                format!("{}", f64::from(low)),
                format!("{midpoint:.40e}"),
            ];
            for text in texts {
                let text = if mantissa.contains('.') || !text.starts_with(mantissa) {
                    text
                } else {
                    text.replacen(mantissa, &format!("{mantissa}."), 1)
                };
                for text in [text.clone(), format!("-{text}")] {
                    assert_eq!(
                        parse_f32(&text).map(f32::to_bits),
                        text.parse::<f32>().ok().map(f32::to_bits),
                        "{text}"
                    );
                }
            }
        }
    }
}
