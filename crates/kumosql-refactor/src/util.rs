//! Small helpers shared by every module: text folding, glob and close-match matching, Python-style
//! number formatting, ISO times, unified diffs and JSON conveniences.

use std::collections::BTreeSet;

use chrono::{DateTime, NaiveDate, NaiveDateTime, TimeZone, Utc};
use serde_json::{Map, Value};

/// Case-insensitive comparison key (Python's `str.casefold`, approximated by full lower-casing).
pub fn fold(text: &str) -> String {
    text.to_lowercase()
}

/// `'text'`: how the Python reference quotes a name in a message (`repr` of a string).
pub fn quoted(text: &str) -> String {
    if text.contains('\'') && !text.contains('"') {
        format!("\"{text}\"")
    } else {
        format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'"))
    }
}

/// Keep the first occurrence of every item, in order.
pub fn dedup_keep_order<T: Clone + Ord>(items: impl IntoIterator<Item = T>) -> Vec<T> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for item in items {
        if seen.insert(item.clone()) {
            out.push(item);
        }
    }
    out
}

/// Push `item` unless it is already present.
pub fn push_unique<T: PartialEq>(list: &mut Vec<T>, item: T) {
    if !list.contains(&item) {
        list.push(item);
    }
}

// ------------------------------------------------------------------ glob

/// `fnmatch.fnmatchcase`: `*`, `?` and `[...]` (with `!` negation) over characters.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    glob_at(&p, 0, &t, 0)
}

fn glob_at(p: &[char], mut pi: usize, t: &[char], mut ti: usize) -> bool {
    // iterative with backtracking on the last star
    let mut star: Option<(usize, usize)> = None;
    loop {
        if pi < p.len() {
            match p[pi] {
                '*' => {
                    star = Some((pi, ti));
                    pi += 1;
                    continue;
                }
                '?' if ti < t.len() => {
                    pi += 1;
                    ti += 1;
                    continue;
                }
                '[' => {
                    if let Some((matched, next)) = class_match(p, pi, t.get(ti).copied()) {
                        if matched {
                            pi = next;
                            ti += 1;
                            continue;
                        }
                    } else if ti < t.len() && t[ti] == '[' {
                        // an unclosed bracket is a literal
                        pi += 1;
                        ti += 1;
                        continue;
                    }
                }
                c if ti < t.len() && t[ti] == c => {
                    pi += 1;
                    ti += 1;
                    continue;
                }
                _ => {}
            }
        } else if ti == t.len() {
            return true;
        }
        match star {
            Some((spi, sti)) if sti < t.len() => {
                star = Some((spi, sti + 1));
                pi = spi + 1;
                ti = sti + 1;
            }
            _ => return false,
        }
    }
}

/// Whether `c` matches the class starting at `p[start] == '['`; `None` when the class is unclosed.
fn class_match(p: &[char], start: usize, c: Option<char>) -> Option<(bool, usize)> {
    let mut i = start + 1;
    let negate = i < p.len() && (p[i] == '!' || p[i] == '^');
    if negate {
        i += 1;
    }
    let first = i;
    let mut matched = false;
    while i < p.len() && (p[i] != ']' || i == first) {
        if i + 2 < p.len() && p[i + 1] == '-' && p[i + 2] != ']' {
            if let Some(c) = c {
                if p[i] <= c && c <= p[i + 2] {
                    matched = true;
                }
            }
            i += 3;
        } else {
            if c == Some(p[i]) {
                matched = true;
            }
            i += 1;
        }
    }
    if i >= p.len() {
        return None;
    }
    let c = c?;
    let _ = c;
    Some((matched != negate, i + 1))
}

// ------------------------------------------------------------------ close matches

/// `difflib.SequenceMatcher(None, a, b).ratio()` (no junk heuristics: names are short).
pub fn similarity(a: &str, b: &str) -> f64 {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let total = a.len() + b.len();
    if total == 0 {
        return 1.0;
    }
    2.0 * matching_chars(&a, &b) as f64 / total as f64
}

fn matching_chars(a: &[char], b: &[char]) -> usize {
    if a.is_empty() || b.is_empty() {
        return 0;
    }
    // longest common substring, earliest in a, then earliest in b
    let mut best = (0usize, 0usize, 0usize);
    let mut previous = vec![0usize; b.len() + 1];
    for (i, ai) in a.iter().enumerate() {
        let mut current = vec![0usize; b.len() + 1];
        for (j, bj) in b.iter().enumerate() {
            if ai == bj {
                current[j + 1] = previous[j] + 1;
                let k = current[j + 1];
                let (si, sj) = (i + 1 - k, j + 1 - k);
                if k > best.2 || (k == best.2 && (si, sj) < (best.0, best.1)) {
                    best = (si, sj, k);
                }
            }
        }
        previous = current;
    }
    let (i, j, k) = best;
    if k == 0 {
        return 0;
    }
    k + matching_chars(&a[..i], &b[..j]) + matching_chars(&a[i + k..], &b[j + k..])
}

/// `difflib.get_close_matches(word, candidates, n=1, cutoff=0.6)`.
pub fn close_match<'a>(word: &str, candidates: &'a [String]) -> Option<&'a String> {
    let mut best: Option<(f64, &String)> = None;
    for candidate in candidates {
        let score = similarity(word, candidate);
        if score >= 0.6 && best.map_or(true, |(s, c)| score > s || (score == s && candidate > c)) {
            best = Some((score, candidate));
        }
    }
    best.map(|(_, c)| c)
}

// ------------------------------------------------------------------ numbers

/// Python's `format(value, "g")`: six significant digits, trailing zeros removed.
pub fn fmt_g(value: f64) -> String {
    if value.is_nan() {
        return "nan".into();
    }
    if value.is_infinite() {
        return if value > 0.0 {
            "inf".into()
        } else {
            "-inf".into()
        };
    }
    if value == 0.0 {
        return if value.is_sign_negative() {
            "-0".into()
        } else {
            "0".into()
        };
    }
    let exponent = value.abs().log10().floor() as i32;
    // the exponent after rounding to 6 significant digits
    let rounded = format!("{:.5e}", value);
    let exp: i32 = rounded
        .split('e')
        .nth(1)
        .and_then(|e| e.parse().ok())
        .unwrap_or(exponent);
    if !(-4..6).contains(&exp) {
        let (mantissa, _) = rounded.split_once('e').unwrap_or((&rounded, "0"));
        let mantissa = strip_zeros(mantissa);
        let sign = if exp < 0 { '-' } else { '+' };
        format!("{mantissa}e{sign}{:02}", exp.abs())
    } else {
        let decimals = (5 - exp).max(0) as usize;
        strip_zeros(&format!("{:.*}", decimals, value))
    }
}

fn strip_zeros(text: &str) -> String {
    if text.contains('.') {
        text.trim_end_matches('0').trim_end_matches('.').to_string()
    } else {
        text.to_string()
    }
}

/// Python's `str(float)`: the shortest text that reads back, with `.0` on whole numbers.
pub fn py_float(value: f64) -> String {
    if value.is_finite() && value == value.trunc() && value.abs() < 1e16 {
        format!("{value:.1}")
    } else {
        format!("{value}")
    }
}

/// Python's `str()` of a JSON scalar (`True`, `1.5`, `text`).
pub fn py_str(value: &Value) -> String {
    match value {
        Value::Null => "None".into(),
        Value::Bool(b) => if *b { "True" } else { "False" }.into(),
        Value::Number(n) => {
            if n.is_i64() || n.is_u64() {
                n.to_string()
            } else {
                py_float(n.as_f64().unwrap_or(0.0))
            }
        }
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Round half to even at `digits` decimals, like Python's `round`.
pub fn round_to(value: f64, digits: i32) -> f64 {
    if !value.is_finite() || digits < 0 {
        return value;
    }
    // formatting rounds the exact binary value half to even, as Python's round does
    format!("{:.*}", digits as usize, value)
        .parse()
        .unwrap_or(value)
}

/// The median of non-empty values (mean of the middle two for an even count).
pub fn median(values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let n = sorted.len();
    Some(if n % 2 == 1 {
        sorted[n / 2]
    } else {
        (sorted[n / 2 - 1] + sorted[n / 2]) / 2.0
    })
}

// ------------------------------------------------------------------ times

/// `datetime.fromisoformat(text.replace("Z", "+00:00"))`, with an offset applied (UTC) when given.
pub fn parse_iso(text: &str) -> Option<DateTime<Utc>> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if let Ok(parsed) = DateTime::parse_from_rfc3339(&text.replace(' ', "T")) {
        return Some(parsed.with_timezone(&Utc));
    }
    let with_offset = text.replace('Z', "+00:00");
    for format in [
        "%Y-%m-%dT%H:%M:%S%.f%:z",
        "%Y-%m-%d %H:%M:%S%.f%:z",
        "%Y-%m-%dT%H:%M%:z",
    ] {
        if let Ok(parsed) = DateTime::parse_from_str(&with_offset, format) {
            return Some(parsed.with_timezone(&Utc));
        }
    }
    parse_naive(text).map(|naive| Utc.from_utc_datetime(&naive))
}

/// The wall-clock time written, ignoring any offset (`.replace(tzinfo=None)`).
pub fn parse_naive(text: &str) -> Option<NaiveDateTime> {
    let text = text.trim();
    let stripped = strip_offset(text);
    for format in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M",
    ] {
        if let Ok(parsed) = NaiveDateTime::parse_from_str(stripped, format) {
            return Some(parsed);
        }
    }
    NaiveDate::parse_from_str(stripped, "%Y-%m-%d")
        .ok()
        .and_then(|d| d.and_hms_opt(0, 0, 0))
}

fn strip_offset(text: &str) -> &str {
    let text = text.strip_suffix('Z').unwrap_or(text);
    // an offset is +HH:MM / -HH:MM after the time part
    if let Some(t) = text.find('T').or_else(|| text.find(' ')) {
        let tail = &text[t..];
        if let Some(pos) = tail.rfind(['+', '-']) {
            let offset = &tail[pos + 1..];
            if offset.len() == 5 && offset.as_bytes()[2] == b':' {
                return &text[..t + pos];
            }
        }
    }
    text
}

/// UTC time as `2026-01-02T03:04:05Z` (seconds precision).
pub fn iso_z(time: &DateTime<Utc>) -> String {
    time.format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// UTC time as Python's `isoformat()` with `+00:00` turned into `Z` (microseconds when present).
pub fn iso_z_micros(time: &DateTime<Utc>) -> String {
    if time.timestamp_subsec_micros() == 0 {
        iso_z(time)
    } else {
        time.format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string()
    }
}

/// Now, as `2026-01-02T03:04:05+00:00`.
pub fn now_isoformat() -> String {
    Utc::now().format("%Y-%m-%dT%H:%M:%S+00:00").to_string()
}

// ------------------------------------------------------------------ diffs

/// A `git apply` compatible diff of one file (`before = None` for a new file, `after = None` for a
/// deleted one).
pub fn unified_diff(path: &str, before: Option<&str>, after: Option<&str>) -> String {
    let mut header = format!("diff --git a/{path} b/{path}\n");
    if before.is_none() {
        header.push_str("new file mode 100644\n");
    }
    if after.is_none() {
        header.push_str("deleted file mode 100644\n");
    }
    let old = before.unwrap_or("");
    let new = after.unwrap_or("");
    let from = if before.is_none() {
        "/dev/null".to_string()
    } else {
        format!("a/{path}")
    };
    let to = if after.is_none() {
        "/dev/null".to_string()
    } else {
        format!("b/{path}")
    };
    let diff = similar::TextDiff::from_lines(old, new);
    let body = diff
        .unified_diff()
        .context_radius(3)
        .missing_newline_hint(true)
        .header(&from, &to)
        .to_string();
    header + &body
}

// ------------------------------------------------------------------ JSON

/// A JSON object from `(key, value)` pairs.
pub fn object<I: IntoIterator<Item = (S, Value)>, S: Into<String>>(pairs: I) -> Value {
    Value::Object(pairs.into_iter().map(|(k, v)| (k.into(), v)).collect())
}

/// The string at `key`, when it is one.
pub fn str_at<'a>(map: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    map.get(key).and_then(Value::as_str)
}

/// Whether a JSON value is "empty" the way Python's `value in (None, [], "")` reads it.
pub fn is_blank(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => s.is_empty(),
        Some(Value::Array(a)) => a.is_empty(),
        _ => false,
    }
}

/// `value not in (None, "")`.
pub fn present(value: Option<&Value>) -> Option<&Value> {
    match value {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.is_empty() => None,
        Some(v) => Some(v),
    }
}

/// Python's truthiness of a JSON value.
pub fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// A finite JSON number (`f64`), never `NaN` in output.
pub fn num(value: f64) -> Value {
    serde_json::Number::from_f64(value)
        .map(Value::Number)
        .unwrap_or(Value::Null)
}

/// An optional finite number.
pub fn opt_num(value: Option<f64>) -> Value {
    value.map(num).unwrap_or(Value::Null)
}

/// SHA-256 of text, lowercase hex.
pub fn sha256_hex(text: &str) -> String {
    kumosql_core::redact::sha256_hex(text)
}

/// SHA-1 style short digests are not used: every fingerprint here is a SHA-256 prefix.
pub fn short_digest(text: &str, len: usize) -> String {
    sha256_hex(text)[..len].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globs_match_like_fnmatch() {
        assert!(glob_match("g?owth-*", "growth-eu"));
        assert!(glob_match("*", ""));
        assert!(glob_match("a[bc]d", "acd"));
        assert!(!glob_match("a[!bc]d", "acd"));
        assert!(!glob_match("growth-*", "core"));
        assert!(glob_match("*_v2", "t_v2"));
    }

    #[test]
    fn close_matches_like_difflib() {
        let candidates = vec!["project".to_string(), "submitter".to_string()];
        assert_eq!(close_match("submiter", &candidates).unwrap(), "submitter");
        assert!(close_match("zzz", &candidates).is_none());
        assert!((similarity("abcd", "bcde") - 0.75).abs() < 1e-9);
    }

    #[test]
    fn formats_numbers_like_python() {
        assert_eq!(fmt_g(1.0), "1");
        assert_eq!(fmt_g(2500.0), "2500");
        assert_eq!(fmt_g(0.5), "0.5");
        assert_eq!(fmt_g(1234567.0), "1.23457e+06");
        assert_eq!(fmt_g(7.0), "7");
        assert_eq!(py_float(3.0), "3.0");
        assert_eq!(round_to(2.675, 2), 2.67);
        assert_eq!(round_to(0.5, 0), 0.0);
        assert_eq!(round_to(1.5, 0), 2.0);
    }

    #[test]
    fn parses_iso_times() {
        let t = parse_iso("2026-03-05T10:00:00Z").unwrap();
        assert_eq!(iso_z(&t), "2026-03-05T10:00:00Z");
        assert!(parse_iso("2026-03-05").is_some());
        assert_eq!(
            parse_naive("2026-03-05T10:00:00+02:00")
                .unwrap()
                .to_string(),
            "2026-03-05 10:00:00"
        );
        assert!(parse_iso("not a time").is_none());
    }

    #[test]
    fn diffs_are_git_apply_shaped() {
        let diff = unified_diff("a.sql", Some("x\ny\n"), Some("x\nz\n"));
        assert!(diff.starts_with("diff --git a/a.sql b/a.sql\n--- a/a.sql\n+++ b/a.sql\n"));
        assert!(diff.contains("-y\n+z\n"));
        let added = unified_diff("n.sqlx", None, Some("SELECT 1\n"));
        assert!(added.contains("new file mode 100644\n--- /dev/null\n+++ b/n.sqlx\n"));
    }
}
