//! Exact rational numbers for the constants pulled out of an expression. Checked integer
//! arithmetic: anything that would overflow is "not representable" (`None`), never rounded.

use kumosql_sql::ast::{Expr, Literal, UnaryOperator};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Rat {
    n: i128,
    d: i128,
}

fn gcd(a: i128, b: i128) -> i128 {
    let (mut a, mut b) = (a.unsigned_abs(), b.unsigned_abs());
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a as i128
}

impl Rat {
    pub const ZERO: Rat = Rat { n: 0, d: 1 };
    pub const ONE: Rat = Rat { n: 1, d: 1 };

    pub fn new(n: i128, d: i128) -> Option<Rat> {
        if d == 0 {
            return None;
        }
        let g = gcd(n, d);
        let (mut n, mut d) = if g == 0 { (0, 1) } else { (n / g, d / g) };
        if d < 0 {
            n = n.checked_neg()?;
            d = d.checked_neg()?;
        }
        Some(Rat { n, d })
    }

    pub fn is_zero(self) -> bool {
        self.n == 0
    }

    pub fn is_one(self) -> bool {
        self.n == 1 && self.d == 1
    }

    pub fn mul(self, other: Rat) -> Option<Rat> {
        Rat::new(self.n.checked_mul(other.n)?, self.d.checked_mul(other.d)?)
    }

    pub fn add(self, other: Rat) -> Option<Rat> {
        let n = self
            .n
            .checked_mul(other.d)?
            .checked_add(other.n.checked_mul(self.d)?)?;
        Rat::new(n, self.d.checked_mul(other.d)?)
    }

    pub fn neg(self) -> Option<Rat> {
        Some(Rat {
            n: self.n.checked_neg()?,
            d: self.d,
        })
    }

    pub fn recip(self) -> Option<Rat> {
        Rat::new(self.d, self.n)
    }

    /// `"3"`, `"-1/1000"`.
    pub fn text(self) -> String {
        if self.d == 1 {
            self.n.to_string()
        } else {
            format!("{}/{}", self.n, self.d)
        }
    }

    /// Reads back what [`Rat::text`] wrote.
    pub fn parse_text(text: &str) -> Option<Rat> {
        match text.split_once('/') {
            Some((n, d)) => Rat::new(n.parse().ok()?, d.parse().ok()?),
            None => Rat::new(text.parse().ok()?, 1),
        }
    }
}

fn pow10(exp: u32) -> Option<i128> {
    10i128.checked_pow(exp)
}

/// A decimal as written: `100`, `0.001`, `1.5e3`, `.5`.
fn parse_decimal(text: &str) -> Option<Rat> {
    let text = text.trim().trim_matches(['\'', '"']).to_ascii_lowercase();
    let (mantissa, exponent) = match text.split_once('e') {
        Some((m, e)) => (m, e.parse::<i32>().ok()?),
        None => (text.as_str(), 0),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    if whole.is_empty() && fraction.is_empty() {
        return None;
    }
    if !whole
        .chars()
        .chain(fraction.chars())
        .all(|c| c.is_ascii_digit())
    {
        return None;
    }
    if exponent.unsigned_abs() > 30 || fraction.len() > 30 {
        return None;
    }
    let digits = format!("{whole}{fraction}");
    let mut n: i128 = digits.parse().ok()?;
    let mut d = pow10(fraction.len() as u32)?;
    if exponent >= 0 {
        n = n.checked_mul(pow10(exponent as u32)?)?;
    } else {
        d = d.checked_mul(pow10(exponent.unsigned_abs())?)?;
    }
    Rat::new(n, d)
}

fn parse_int(text: &str) -> Option<Rat> {
    let lower = text.trim().to_ascii_lowercase();
    if let Some(hex) = lower.strip_prefix("0x") {
        return Rat::new(i128::from_str_radix(hex, 16).ok()?, 1);
    }
    parse_decimal(&lower)
}

/// The value of a numeric literal (a sign allowed), or `None` when `expr` is not one.
pub(crate) fn literal_value(expr: &Expr) -> Option<Rat> {
    match expr.unnested() {
        Expr::Literal(Literal::Int(t)) => parse_int(t),
        Expr::Literal(Literal::Float(t) | Literal::Numeric(t) | Literal::BigNumeric(t)) => {
            parse_decimal(t)
        }
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => literal_value(expr)?.neg(),
        Expr::UnaryOp {
            op: UnaryOperator::Plus,
            expr,
        } => literal_value(expr),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decimals_are_exact() {
        assert_eq!(parse_decimal("100.0").unwrap().text(), "100");
        assert_eq!(parse_decimal("0.001").unwrap().text(), "1/1000");
        assert_eq!(parse_decimal("1.5e3").unwrap().text(), "1500");
        assert_eq!(parse_decimal("2.5E-1").unwrap().text(), "1/4");
        assert_eq!(parse_decimal(".5").unwrap().text(), "1/2");
        assert!(parse_decimal("abc").is_none());
        assert!(parse_decimal("1e99").is_none());
    }

    #[test]
    fn arithmetic_is_checked() {
        let a = Rat::new(1, 3).unwrap();
        let b = Rat::new(1, 6).unwrap();
        assert_eq!(a.add(b).unwrap().text(), "1/2");
        assert_eq!(a.mul(b).unwrap().text(), "1/18");
        assert!(Rat::new(i128::MAX, 1)
            .unwrap()
            .mul(Rat::new(2, 1).unwrap())
            .is_none());
        assert!(Rat::ZERO.recip().is_none());
        assert_eq!(Rat::new(-2, -4).unwrap().text(), "1/2");
    }
}
