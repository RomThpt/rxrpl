//! STNumber has a wider exponent range than an IOU. Keep the two decimal
//! conversions separate, including while serializing transaction metadata.
use crate::error::CodecError;
use rxrpl_amount::number::{
    MantissaScale, MantissaScaleGuard, Number, RoundModeGuard, RoundingMode,
};
use serde_json::Value;
use std::cell::Cell;

thread_local! {
    static WIRE_SCALE: Cell<MantissaScale> = const { Cell::new(MantissaScale::Large) };
}

/// Use the 16-digit STNumber codec for a synchronous xrpld 2.6 replay.
/// This version used the same scale even with SingleAssetVault enabled.
/// Only STNumber conversion uses this setting. Ledger arithmetic keeps its
/// own amendment-dependent guards.
pub fn with_xrpld_2_6_numbers<T>(run: impl FnOnce() -> T) -> T {
    struct Restore(MantissaScale);
    impl Drop for Restore {
        fn drop(&mut self) {
            WIRE_SCALE.set(self.0);
        }
    }
    let _restore = Restore(WIRE_SCALE.replace(MantissaScale::Small));
    run()
}

fn invalid() -> CodecError {
    CodecError::UnsupportedType("invalid STNumber".into())
}

fn normalize(negative: bool, magnitude: u64, exponent: i32) -> Result<Number, CodecError> {
    if magnitude == 0 {
        return Ok(Number::ZERO);
    }
    // A u64 has at most 20 digits. Bound normalization before shifting the
    // decimal point. The canonical Number exponent range is -32768..=32768.
    if exponent > 32768 + 19 {
        return Err(invalid());
    }
    if exponent < -32768 - 19 {
        return Ok(Number::ZERO);
    }
    let _scale = MantissaScaleGuard::new(WIRE_SCALE.get());
    let _round = RoundModeGuard::new(RoundingMode::ToNearest);
    let n = Number::new(negative, magnitude, exponent);
    if n.exponent() > 32768 {
        return Err(invalid());
    }
    Ok(n)
}

// Number::mantissa() and Number::exponent() expose a signed 64-bit mantissa.
// A larger internal magnitude has a trailing zero after rounding.
fn wire(n: Number) -> Result<(i64, i32), CodecError> {
    let (mut magnitude, mut exponent) = (n.mantissa(), n.exponent());
    if magnitude > i64::MAX as u64 {
        if magnitude % 10 != 0 {
            return Err(invalid());
        }
        magnitude /= 10;
        exponent += 1;
    }
    let m = magnitude as i64;
    Ok((if n.negative() { -m } else { m }, exponent))
}

pub(super) fn parts(value: &Value) -> Result<(i64, i32), CodecError> {
    let s = value.as_str().ok_or_else(invalid)?;
    let negative = s.starts_with('-');
    let unsigned = s.strip_prefix(['+', '-']).unwrap_or(s);
    let (decimal, exponent) = match unsigned.split_once(['e', 'E']) {
        Some((d, e)) => (d, e.parse::<i32>().map_err(|_| invalid())?),
        None => (unsigned, 0),
    };
    let (whole, fraction) = match decimal.split_once('.') {
        Some((_, "")) => return Err(invalid()),
        Some(p) => p,
        None => (decimal, ""),
    };
    if whole.is_empty() || (whole.len() > 1 && whole.starts_with('0')) {
        return Err(invalid());
    }
    let mut magnitude = 0u64;
    for byte in whole.bytes().chain(fraction.bytes()) {
        if !byte.is_ascii_digit() {
            return Err(invalid());
        }
        magnitude = magnitude
            .checked_mul(10)
            .and_then(|v| v.checked_add(u64::from(byte - b'0')))
            .ok_or_else(invalid)?;
    }
    if WIRE_SCALE.get() == MantissaScale::Small && magnitude > i64::MAX as u64 {
        return Err(invalid());
    }
    let exponent = exponent
        .checked_sub(i32::try_from(fraction.len()).map_err(|_| invalid())?)
        .ok_or_else(invalid)?;
    wire(normalize(negative, magnitude, exponent)?)
}

pub(super) fn as_json(m: i64, e: i32) -> Result<Value, CodecError> {
    let n = normalize(m < 0, m.unsigned_abs(), e)?;
    if n.is_zero() {
        return Ok(Value::String("0".into()));
    }
    let (mut mantissa, mut exponent) = (n.mantissa(), n.exponent());
    let large = WIRE_SCALE.get() == MantissaScale::Large;
    let digits = if large { 18 } else { 15 };
    if exponent != 0 && !(-digits - 10..=-digits + 10).contains(&exponent) {
        if large {
            while mantissa % 10 == 0 && exponent < 32768 {
                mantissa /= 10;
                exponent += 1;
            }
        }
        let sign = if n.negative() { "-" } else { "" };
        return Ok(Value::String(format!("{sign}{mantissa}e{exponent}")));
    }
    Ok(Value::String(n.to_decimal_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn wire_precision_is_scoped_and_restored_after_unwind() {
        let v = json!("100000000");
        let modern = (1_000_000_000_000_000_000, -10);
        let old = (1_000_000_000_000_000, -7);
        assert_eq!(parts(&v).unwrap(), modern);
        with_xrpld_2_6_numbers(|| {
            assert_eq!(parts(&v).unwrap(), old);
            with_xrpld_2_6_numbers(|| assert_eq!(parts(&v).unwrap(), old));
            assert_eq!(parts(&v).unwrap(), old);
            assert_eq!(parts(&json!("0")).unwrap(), (0, i32::MIN));
        });
        assert!(std::panic::catch_unwind(|| with_xrpld_2_6_numbers(|| panic!())).is_err());
        assert_eq!(parts(&v).unwrap(), modern);
    }

    #[test]
    fn wire_round_trip_preserves_sign_precision_and_exponent_range() {
        for (mantissa, exponent) in [
            (-1_234_567_890_123_456_789, -18),
            (999_999_999_999_999_999, -17),
            (1_234_567_890_123_456_789, 300),
            (1_234_567_890_123_456_789, -300),
            (1_000_000_000_000_000_000, -32768),
            (1_000_000_000_000_000_000, 32768),
        ] {
            let value = as_json(mantissa, exponent).unwrap();
            assert_eq!(parts(&value).unwrap(), (mantissa, exponent), "{value}");
        }
        with_xrpld_2_6_numbers(|| {
            assert_eq!(
                parts(&json!("12345678901234565")).unwrap(),
                (1_234_567_890_123_456, 1)
            );
            assert_eq!(
                parts(&json!("12345678901234575")).unwrap(),
                (1_234_567_890_123_458, 1)
            );
            assert_eq!(
                as_json(-1_234_567_890_123_456, 71).unwrap(),
                "-1234567890123456e71"
            );
        });
        for bad in [
            "",
            "+",
            "01",
            ".5",
            "1.",
            "12e",
            "1e2147483647",
            "1e32788",
            "18446744073709551616",
        ] {
            assert!(parts(&json!(bad)).is_err(), "{bad}");
        }
    }
}
