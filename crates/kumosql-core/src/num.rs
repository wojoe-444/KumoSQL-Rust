//! Small numeric helpers for reported figures.

/// `value` rounded to `places` decimal places, halves away from zero.
pub fn round_half_away(value: f64, places: i32) -> f64 {
    let scale = 10f64.powi(places);
    (value * scale).round() / scale
}

/// [`round_half_away`] for figures that are serialized: NaN, infinities and negative zero read 0.
pub fn round_finite(value: f64, places: i32) -> f64 {
    if !value.is_finite() {
        return 0.0;
    }
    let rounded = round_half_away(value, places);
    if rounded == 0.0 {
        0.0
    } else {
        rounded
    }
}

/// The middle value, or the mean of the two middle values; `None` when there are none.
pub fn median(values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let n = sorted.len();
    Some(if n % 2 == 1 {
        sorted[n / 2]
    } else {
        (sorted[n / 2 - 1] + sorted[n / 2]) / 2.0
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounding_and_median() {
        assert_eq!(round_half_away(2.5, 0), 3.0);
        assert_eq!(round_half_away(-0.00004, 4).to_bits(), (-0.0f64).to_bits());
        assert_eq!(round_finite(-0.00004, 4).to_bits(), 0.0f64.to_bits());
        assert_eq!(round_finite(f64::NAN, 4), 0.0);
        assert!(round_half_away(f64::NAN, 4).is_nan());
        assert_eq!(median(&[3.0, 1.0, 2.0, 4.0]), Some(2.5));
        assert_eq!(median(&[]), None);
    }
}
