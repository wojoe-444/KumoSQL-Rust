//! BigQuery's exact decimal types, in full range.
//!
//! * [`Numeric`]: `NUMERIC` / `DECIMAL`, 38 digits of which 9 are fractional: an `i128` scaled by 10^9 whose absolute
//!   value stays below 10^38.
//! * [`BigNumeric`]: `BIGNUMERIC` / `BIGDECIMAL`, 76.76 digits of which 38 are fractional: an integer scaled by 10^38
//!   in the range of a signed 256-bit integer, from -5.789...E+38 to 5.789...E+38 as BigQuery documents.
//!
//! Arithmetic is exact; a result is rounded half away from zero to the type's fractional digits, and a value outside
//! the range is BigQuery's overflow error. Text forms have no exponent and no trailing zeros after the point.

use std::fmt;
use std::str::FromStr;
use std::sync::OnceLock;

use num_bigint::BigInt;
use num_integer::Integer;
use num_traits::{Signed, ToPrimitive, Zero};
use rust_decimal::Decimal;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::error::{rt, EvalFailure};

type R<T> = Result<T, EvalFailure>;

// --- NUMERIC ----------------------------------------------------------------------------------------------------

/// A BigQuery `NUMERIC`: an exact decimal, stored scaled by 10^9.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct Numeric(i128);

impl Numeric {
    /// Fractional digits.
    pub const SCALE: u32 = 9;
    /// 10^9: one, scaled.
    pub const ONE: i128 = 1_000_000_000;
    /// Exclusive bound of the scaled value: 10^38.
    pub const LIMIT: i128 = 100_000_000_000_000_000_000_000_000_000_000_000_000;

    /// The value whose scaled form is `scaled` (`None` outside NUMERIC's range).
    pub fn from_scaled(scaled: i128) -> Option<Numeric> {
        (scaled > -Self::LIMIT && scaled < Self::LIMIT).then_some(Numeric(scaled))
    }

    /// The value times 10^9.
    pub fn scaled(self) -> i128 {
        self.0
    }

    pub fn from_i64(v: i64) -> Numeric {
        Numeric(v as i128 * Self::ONE)
    }

    /// A decimal rounded half away from zero to 9 fractional digits (`None` outside the range).
    pub fn from_decimal(d: &Decimal) -> Option<Numeric> {
        let m = d.mantissa();
        let s = d.scale();
        let scaled = if s <= Self::SCALE {
            m.checked_mul(10i128.pow(Self::SCALE - s))?
        } else {
            div_round_half_away_i128(m, 10i128.pow(s - Self::SCALE))
        };
        Self::from_scaled(scaled)
    }

    /// The value as a `rust_decimal::Decimal` (`None` when it needs more than the 28 digits a `Decimal` holds).
    pub fn to_decimal(self) -> Option<Decimal> {
        let mut m = self.0;
        let mut s = Self::SCALE;
        while s > 0 && m % 10 == 0 {
            m /= 10;
            s -= 1;
        }
        Decimal::try_from_i128_with_scale(m, s).ok()
    }

    /// The nearest double.
    pub fn to_f64(self) -> f64 {
        self.to_string().parse().unwrap_or(f64::NAN)
    }
}

pub(crate) fn div_round_half_away_i128(n: i128, d: i128) -> i128 {
    let q = n / d;
    let r = n % d;
    if r.unsigned_abs() * 2 >= d.unsigned_abs() {
        if n < 0 {
            q - 1
        } else {
            q + 1
        }
    } else {
        q
    }
}

impl fmt::Display for Numeric {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&format_scaled_digits(
            self.0 < 0,
            &self.0.unsigned_abs().to_string(),
            Self::SCALE,
        ))
    }
}

impl FromStr for Numeric {
    type Err = String;

    /// Decimal text (`1.5`, `-.25e3`), rounded half away from zero to 9 fractional digits.
    fn from_str(text: &str) -> Result<Numeric, String> {
        match parse_decimal(text, Self::SCALE) {
            Parsed::Value(v) => v
                .to_i128()
                .and_then(Numeric::from_scaled)
                .ok_or_else(|| format!("NUMERIC out of range: {text}")),
            Parsed::Overflow => Err(format!("NUMERIC out of range: {text}")),
            Parsed::Invalid => Err(format!("Invalid NUMERIC value: {text}")),
        }
    }
}

impl From<i64> for Numeric {
    fn from(v: i64) -> Numeric {
        Numeric::from_i64(v)
    }
}

impl Serialize for Numeric {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for Numeric {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Numeric, D::Error> {
        let text = number_text(d)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

/// A number as text, from a JSON string or number.
fn number_text<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Text {
        S(String),
        I(i64),
        U(u64),
        F(f64),
    }
    Ok(match Text::deserialize(d)? {
        Text::S(s) => s,
        Text::I(i) => i.to_string(),
        Text::U(u) => u.to_string(),
        Text::F(f) => f.to_string(),
    })
}

// --- BIGNUMERIC -------------------------------------------------------------------------------------------------

/// A BigQuery `BIGNUMERIC`: an exact decimal, stored scaled by 10^38.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BigNumeric(BigInt);

fn big_ten_pow(n: u32) -> BigInt {
    num_traits::pow(BigInt::from(10u8), n as usize)
}

/// 10^38: one BIGNUMERIC, scaled.
pub(crate) fn big_one() -> &'static BigInt {
    static ONE: OnceLock<BigInt> = OnceLock::new();
    ONE.get_or_init(|| big_ten_pow(BigNumeric::SCALE))
}

/// The smallest scaled BIGNUMERIC, -2^255.
fn big_min() -> &'static BigInt {
    static MIN: OnceLock<BigInt> = OnceLock::new();
    MIN.get_or_init(|| -(BigInt::from(1u8) << 255usize))
}

/// The largest scaled BIGNUMERIC, 2^255 - 1.
fn big_max() -> &'static BigInt {
    static MAX: OnceLock<BigInt> = OnceLock::new();
    MAX.get_or_init(|| (BigInt::from(1u8) << 255usize) - 1)
}

impl BigNumeric {
    /// Fractional digits.
    pub const SCALE: u32 = 38;

    /// The value whose scaled form is `scaled` (`None` outside BIGNUMERIC's range).
    pub fn from_scaled(scaled: BigInt) -> Option<BigNumeric> {
        (scaled >= *big_min() && scaled <= *big_max()).then_some(BigNumeric(scaled))
    }

    /// The value times 10^38.
    pub fn scaled(&self) -> &BigInt {
        &self.0
    }

    pub fn from_i64(v: i64) -> BigNumeric {
        BigNumeric(BigInt::from(v) * big_one())
    }

    /// The exact BIGNUMERIC of a NUMERIC (every NUMERIC is one).
    pub fn from_numeric(n: Numeric) -> BigNumeric {
        BigNumeric(BigInt::from(n.scaled()) * big_ten_pow(Self::SCALE - Numeric::SCALE))
    }

    pub fn is_zero(&self) -> bool {
        self.0.is_zero()
    }

    pub fn is_negative(&self) -> bool {
        self.0.is_negative()
    }

    /// The nearest double (correctly rounded from the exact decimal text).
    pub fn to_f64(&self) -> f64 {
        self.to_string().parse().unwrap_or(f64::NAN)
    }
}

impl fmt::Display for BigNumeric {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&format_scaled_digits(
            self.0.is_negative(),
            &self.0.abs().to_string(),
            Self::SCALE,
        ))
    }
}

impl FromStr for BigNumeric {
    type Err = String;

    /// Decimal text, rounded half away from zero to 38 fractional digits.
    fn from_str(text: &str) -> Result<BigNumeric, String> {
        match parse_decimal(text, Self::SCALE) {
            Parsed::Value(v) => {
                BigNumeric::from_scaled(v).ok_or_else(|| format!("BIGNUMERIC out of range: {text}"))
            }
            Parsed::Overflow => Err(format!("BIGNUMERIC out of range: {text}")),
            Parsed::Invalid => Err(format!("Invalid BIGNUMERIC value: {text}")),
        }
    }
}

impl From<i64> for BigNumeric {
    fn from(v: i64) -> BigNumeric {
        BigNumeric::from_i64(v)
    }
}

impl From<Numeric> for BigNumeric {
    fn from(n: Numeric) -> BigNumeric {
        BigNumeric::from_numeric(n)
    }
}

impl Serialize for BigNumeric {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for BigNumeric {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<BigNumeric, D::Error> {
        let text = number_text(d)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

// --- BIGNUMERIC arithmetic --------------------------------------------------------------------------------------

pub(crate) fn big_overflow() -> EvalFailure {
    rt("BIGNUMERIC overflow")
}

fn big_check(v: BigInt) -> R<BigNumeric> {
    BigNumeric::from_scaled(v).ok_or_else(big_overflow)
}

/// `n / d` rounded half away from zero (`d > 0`).
pub(crate) fn big_div_round_half_away(n: &BigInt, d: &BigInt) -> BigInt {
    let (q, r) = n.div_rem(d);
    if r.abs() * 2u8 >= *d {
        if n.is_negative() {
            q - 1
        } else {
            q + 1
        }
    } else {
        q
    }
}

pub(crate) fn big_add(a: &BigNumeric, b: &BigNumeric) -> R<BigNumeric> {
    big_check(&a.0 + &b.0)
}

pub(crate) fn big_sub(a: &BigNumeric, b: &BigNumeric) -> R<BigNumeric> {
    big_check(&a.0 - &b.0)
}

pub(crate) fn big_neg(a: &BigNumeric) -> R<BigNumeric> {
    big_check(-&a.0)
}

pub(crate) fn big_mul(a: &BigNumeric, b: &BigNumeric) -> R<BigNumeric> {
    big_check(big_div_round_half_away(&(&a.0 * &b.0), big_one()))
}

pub(crate) fn big_div(a: &BigNumeric, b: &BigNumeric) -> R<BigNumeric> {
    if b.is_zero() {
        return Err(rt(format!("division by zero: {a} / {b}")));
    }
    let numerator = &a.0 * big_one();
    let (n, d) = if b.0.is_negative() {
        (-numerator, -&b.0)
    } else {
        (numerator, b.0.clone())
    };
    big_check(big_div_round_half_away(&n, &d))
}

/// The exact sum of BIGNUMERIC values, and whether some prefix sum left the range.
pub(crate) fn big_total<'a>(values: impl IntoIterator<Item = &'a BigNumeric>) -> (BigInt, bool) {
    let mut total = BigInt::zero();
    let mut over = false;
    for v in values {
        total += &v.0;
        if total < *big_min() || total > *big_max() {
            over = true;
        }
    }
    (total, over)
}

pub(crate) fn big_from_total(total: BigInt) -> R<BigNumeric> {
    big_check(total)
}

/// `total / n` rounded half away from zero (AVG).
pub(crate) fn big_average(total: &BigInt, n: usize) -> R<BigNumeric> {
    big_check(big_div_round_half_away(total, &BigInt::from(n)))
}

/// A BIGNUMERIC rounded to `digits` fractional digits (negative: to tens, hundreds...) with `mode`.
pub(crate) fn big_round_digits(
    v: &BigNumeric,
    digits: i64,
    mode: crate::value::RoundMode,
) -> R<BigNumeric> {
    use crate::value::RoundMode;
    if digits >= BigNumeric::SCALE as i64 {
        return Ok(v.clone());
    }
    let drop = BigNumeric::SCALE as i64 - digits;
    if drop > 120 {
        return Ok(BigNumeric(BigInt::zero()));
    }
    let unit = big_ten_pow(drop as u32);
    let (q, r) = v.0.div_mod_floor(&unit); // v = q*unit + r, 0 <= r < unit
    let rounded = match mode {
        RoundMode::Floor => q,
        RoundMode::Ceil => {
            if r.is_zero() {
                q
            } else {
                q + 1
            }
        }
        RoundMode::Trunc => {
            if v.0.is_negative() && !r.is_zero() {
                q + 1
            } else {
                q
            }
        }
        RoundMode::HalfAway | RoundMode::HalfEven => {
            let twice = &r * 2u8;
            if twice > unit {
                q + 1
            } else if twice < unit {
                q
            } else if mode == RoundMode::HalfAway {
                if v.0.is_negative() {
                    q
                } else {
                    q + 1
                }
            } else if q.is_even() {
                q
            } else {
                q + 1
            }
        }
    };
    big_check(rounded * unit)
}

/// A BIGNUMERIC as a NUMERIC, rounded half away from zero to 9 digits; BigQuery's error outside NUMERIC's range.
pub(crate) fn big_to_numeric(v: &BigNumeric) -> R<Numeric> {
    let scaled = big_div_round_half_away(&v.0, &big_ten_pow(BigNumeric::SCALE - Numeric::SCALE));
    scaled
        .to_i128()
        .and_then(Numeric::from_scaled)
        .ok_or_else(|| rt("numeric overflow"))
}

/// A BIGNUMERIC as an INT64, rounded half away from zero.
pub(crate) fn big_to_i64(v: &BigNumeric) -> R<i64> {
    big_div_round_half_away(&v.0, big_one())
        .to_i64()
        .ok_or_else(|| rt(format!("int64 out of range: {v}")))
}

/// The exact value of a finite double rounded half away from zero to 38 fractional digits.
pub(crate) fn big_from_f64(x: f64) -> R<BigNumeric> {
    use crate::value::format_double;
    if !x.is_finite() {
        return Err(rt(format!(
            "Illegal conversion of non-finite floating point number to BIGNUMERIC: {}",
            format_double(x)
        )));
    }
    if x == 0.0 {
        return Ok(BigNumeric(BigInt::zero()));
    }
    let bits = x.to_bits();
    let negative = bits >> 63 == 1;
    let exp_bits = ((bits >> 52) & 0x7ff) as i32;
    let frac = bits & ((1u64 << 52) - 1);
    let (mant, exp) = if exp_bits == 0 {
        (frac, -1074)
    } else {
        (frac | (1u64 << 52), exp_bits - 1075)
    };
    let out_of_range = || rt(format!("BIGNUMERIC out of range: {}", format_double(x)));
    let num = BigInt::from(mant) * big_one();
    let magnitude = if exp >= 0 {
        if exp > 200 {
            return Err(out_of_range());
        }
        num << (exp as usize)
    } else {
        let d = BigInt::from(1u8) << ((-exp) as usize);
        big_div_round_half_away(&num, &d)
    };
    BigNumeric::from_scaled(if negative { -magnitude } else { magnitude }).ok_or_else(out_of_range)
}

// --- text -------------------------------------------------------------------------------------------------------

/// A scaled magnitude's digits as decimal text: no exponent, no trailing zeros after the point.
fn format_scaled_digits(negative: bool, digits: &str, scale: u32) -> String {
    let scale = scale as usize;
    let padded = if digits.len() <= scale {
        format!("{}{digits}", "0".repeat(scale + 1 - digits.len()))
    } else {
        digits.to_string()
    };
    let (whole, frac) = padded.split_at(padded.len() - scale);
    let frac = frac.trim_end_matches('0');
    let mut text = whole.to_string();
    if !frac.is_empty() {
        text.push('.');
        text.push_str(frac);
    }
    if negative && text != "0" {
        text.insert(0, '-');
    }
    text
}

pub(crate) enum Parsed {
    Value(BigInt),
    Overflow,
    Invalid,
}

/// Decimal text scaled by 10^`scale`, rounded half away from zero; text BigQuery would not read is `Invalid`.
pub(crate) fn parse_decimal(text: &str, scale: u32) -> Parsed {
    let t = text.trim();
    let (negative, body) = match t.as_bytes().first() {
        Some(b'-') => (true, &t[1..]),
        Some(b'+') => (false, &t[1..]),
        _ => (false, t),
    };
    if body.is_empty() || body.starts_with(['+', '-']) || body.contains(char::is_whitespace) {
        return Parsed::Invalid;
    }
    let (mantissa, exponent) = match body.find(['e', 'E']) {
        Some(i) => match body[i + 1..].parse::<i64>() {
            Ok(e) => (&body[..i], e),
            Err(_) => return Parsed::Invalid,
        },
        None => (body, 0),
    };
    let (int_part, frac_part) = match mantissa.find('.') {
        Some(i) => (&mantissa[..i], &mantissa[i + 1..]),
        None => (mantissa, ""),
    };
    if (int_part.is_empty() && frac_part.is_empty())
        || !int_part.bytes().all(|b| b.is_ascii_digit())
        || !frac_part.bytes().all(|b| b.is_ascii_digit())
    {
        return Parsed::Invalid;
    }
    let all = format!("{int_part}{frac_part}");
    let digits = all.trim_start_matches('0');
    if digits.is_empty() {
        return Parsed::Value(BigInt::zero());
    }
    // value = digits * 10^(exponent - frac_len); scaled = digits * 10^(exponent - frac_len + scale)
    // An i64 exponent can already be at either endpoint. Widen before
    // combining it with the fractional length and scale, even for tiny inputs.
    let shift = i128::from(exponent) - frac_part.len() as i128 + i128::from(scale);
    let kept = digits.len() as i128 + shift;
    if kept > 200 {
        return Parsed::Overflow;
    }
    if kept < 0 {
        return Parsed::Value(BigInt::zero());
    }
    let magnitude = if shift >= 0 {
        let base: BigInt = digits.parse().expect("ascii digits");
        base * big_ten_pow(shift as u32)
    } else {
        // The first discarded digit decides a half-away tie. Neither
        // the discarded tail nor its power of ten needs a BigInt.
        let (whole, rest) = digits.split_at(kept as usize);
        let base: BigInt = if whole.is_empty() {
            BigInt::zero()
        } else {
            whole.parse().expect("ascii digits")
        };
        base + u8::from(rest.as_bytes()[0] >= b'5')
    };
    Parsed::Value(if negative { -magnitude } else { magnitude })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value::RoundMode;

    fn big(text: &str) -> BigNumeric {
        text.parse().unwrap()
    }

    #[test]
    fn decimal_long_fraction_rounds_once() {
        for scale in [Numeric::SCALE, BigNumeric::SCALE] {
            let zeros = "0".repeat(scale as usize);
            let tail = "9".repeat(4096);
            for (digit, expected) in [('4', 0), ('5', -1)] {
                let text = format!("-0.{zeros}{digit}{tail}");
                let Parsed::Value(n) = parse_decimal(&text, scale) else {
                    panic!("expected a rounded fraction")
                };
                assert_eq!(n, BigInt::from(expected));
            }
        }
    }

    #[test]
    fn decimal_boundary_text() {
        for s in ["1e9223372036854775807", "1e9223372036854775798"] {
            assert!(s.parse::<Numeric>().is_err());
            assert!(s.parse::<BigNumeric>().is_err());
        }
        for s in ["1.1e-9223372036854775808", "-1e-9223372036854775808"] {
            assert_eq!(s.parse::<Numeric>().unwrap(), Numeric::from(0));
            assert_eq!(s.parse::<BigNumeric>().unwrap(), BigNumeric::from(0));
        }
    }

    #[test]
    fn numeric_holds_all_38_digits() {
        let max: Numeric = "99999999999999999999999999999.999999999".parse().unwrap();
        assert_eq!(max.scaled(), Numeric::LIMIT - 1);
        assert_eq!(max.to_string(), "99999999999999999999999999999.999999999");
        assert!(max.to_decimal().is_none());
        assert!("100000000000000000000000000000".parse::<Numeric>().is_err());
        let n: Numeric = "-1.2345678905".parse().unwrap();
        assert_eq!(n.to_string(), "-1.234567891");
        assert_eq!(Numeric::from_decimal(&n.to_decimal().unwrap()), Some(n));
        assert_eq!(serde_json::to_string(&n).unwrap(), "\"-1.234567891\"");
        assert_eq!(
            serde_json::from_str::<Numeric>("2.5").unwrap().to_string(),
            "2.5"
        );
    }

    #[test]
    fn bignumeric_range_and_text() {
        let max =
            big("578960446186580977117854925043439539266.34992332820282019728792003956564819967");
        assert_eq!(*max.scaled(), *big_max());
        let min =
            big("-578960446186580977117854925043439539266.34992332820282019728792003956564819968");
        assert_eq!(*min.scaled(), *big_min());
        assert!(
            "578960446186580977117854925043439539266.34992332820282019728792003956564819968"
                .parse::<BigNumeric>()
                .is_err()
        );
        assert_eq!(big("0.1").to_string(), "0.1");
        assert_eq!(big("-0.000").to_string(), "0");
        assert_eq!(
            big("1e-38").to_string(),
            "0.00000000000000000000000000000000000001"
        );
        assert_eq!(
            big("5e-39").to_string(),
            "0.00000000000000000000000000000000000001"
        );
        assert_eq!(big("4.9e-39").to_string(), "0");
        assert_eq!(
            big("-5e-39").to_string(),
            "-0.00000000000000000000000000000000000001"
        );
        assert_eq!(big("12.5E3").to_string(), "12500");
        assert!(matches!(parse_decimal("1e", 38), Parsed::Invalid));
        assert!(matches!(parse_decimal("1e999", 38), Parsed::Overflow));
    }

    #[test]
    fn bignumeric_arithmetic_rounds_half_away_from_zero() {
        let third = big_div(&big("1"), &big("3")).unwrap();
        assert_eq!(
            third.to_string(),
            "0.33333333333333333333333333333333333333"
        );
        let two_thirds = big_div(&big("-2"), &big("3")).unwrap();
        assert_eq!(
            two_thirds.to_string(),
            "-0.66666666666666666666666666666666666667"
        );
        assert_eq!(
            big_mul(
                &big("0.0000000000000000001"),
                &big("0.00000000000000000015")
            )
            .unwrap()
            .to_string(),
            "0.00000000000000000000000000000000000002"
        );
        assert!(big_mul(&big("1e38"), &big("10")).is_err());
        assert!(big_div(&big("1"), &big("0")).is_err());
        assert_eq!(
            big_add(&big("0.1"), &big("0.2")).unwrap().to_string(),
            "0.3"
        );
        assert_eq!(
            big_round_digits(&big("2.5"), 0, RoundMode::HalfAway)
                .unwrap()
                .to_string(),
            "3"
        );
        assert_eq!(
            big_round_digits(&big("-2.5"), 0, RoundMode::HalfAway)
                .unwrap()
                .to_string(),
            "-3"
        );
        assert_eq!(
            big_round_digits(&big("2.5"), 0, RoundMode::HalfEven)
                .unwrap()
                .to_string(),
            "2"
        );
        assert_eq!(
            big_round_digits(&big("-1.11"), 1, RoundMode::Floor)
                .unwrap()
                .to_string(),
            "-1.2"
        );
        assert_eq!(
            big_round_digits(&big("-1.19"), 1, RoundMode::Trunc)
                .unwrap()
                .to_string(),
            "-1.1"
        );
        assert_eq!(
            big_round_digits(&big("1234.5"), -2, RoundMode::HalfAway)
                .unwrap()
                .to_string(),
            "1200"
        );
        assert_eq!(big_to_i64(&big("-2.5")).unwrap(), -3);
        assert_eq!(
            big_to_numeric(&big("1.0000000005")).unwrap().to_string(),
            "1.000000001"
        );
        assert!(big_to_numeric(&big("1e30")).is_err());
        assert_eq!(
            big_from_f64(0.1).unwrap().to_string(),
            "0.10000000000000000555111512312578270212"
        );
        assert_eq!(big_from_f64(-2.5).unwrap().to_string(), "-2.5");
        assert!(big_from_f64(1e80).is_err());
        assert_eq!(big("0.1").to_f64(), 0.1);
    }
}
