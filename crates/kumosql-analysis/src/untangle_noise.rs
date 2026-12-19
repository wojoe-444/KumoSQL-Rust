//! Noise control for [`crate::untangle`] findings: filters, suppressions and a ranked top-N.
//!
//! [`apply_noise_control`] takes a full report and keeps the findings worth reading:
//!
//! 1. `--kinds` and `--min-nodes` filters;
//! 2. suppressions from a local file ([`SuppressionFile`]), matched by finding fingerprint, model
//!    pair or glob, each with a reason and an optional expiry date. A suppression whose expiry is
//!    before the given date is reported as expired and is not applied;
//! 3. the top N findings by impact (the full list ranking, `size x copies x readers`).
//!
//! Scores, axes and groups are never changed: they describe the project, and the filters only
//! decide which findings are listed. Every finding that is not listed is counted in the report's
//! [`FindingsSummary`], in exactly one of `hidden_by_filters`, `suppressed` or `hidden_by_top`.
//!
//! "Today" is a parameter ([`NoiseOptions::today`]); only [`today_utc`] reads the system clock,
//! and callers at the edge of the program use it.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::Path;

pub use chrono::NaiveDate;
use serde::{Deserialize, Serialize};

use crate::untangle::{UntangleFinding, UntangleReport, FINDING_KINDS};

/// The number of findings listed when the caller does not say.
pub const DEFAULT_TOP: usize = 50;
/// The largest suppression file read.
pub const MAX_SUPPRESSION_BYTES: usize = 1024 * 1024;
/// The most entries a suppression file may hold.
pub const MAX_SUPPRESSIONS: usize = 10_000;

/// Why a suppression file was not accepted. Messages never quote the file's contents.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SuppressionError {
    #[error("the suppression file could not be opened")]
    Unreadable,
    #[error("the suppression file is not valid UTF-8 text")]
    NotUtf8,
    #[error("the suppression file exceeds the {0}-byte limit")]
    TooLarge(usize),
    #[error("the suppression file is not valid YAML or JSON of the expected shape{}", at(.0))]
    Syntax(Option<usize>),
    #[error("the suppression file has more than {0} entries")]
    TooMany(usize),
    #[error("suppression {index}: {problem}")]
    Entry { index: usize, problem: EntryProblem },
}

fn at(line: &Option<usize>) -> String {
    match line {
        Some(l) => format!(" (line {l})"),
        None => String::new(),
    }
}

/// What is wrong with one suppression entry.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EntryProblem {
    #[error("give exactly one of fingerprint, models or glob")]
    Matcher,
    #[error("a reason is required")]
    MissingReason,
    #[error("the expiry must be an ISO date (YYYY-MM-DD)")]
    BadDate,
    #[error("unknown finding kind")]
    UnknownKind,
    #[error("the fingerprint must be 16 hexadecimal characters")]
    BadFingerprint,
    #[error("models must list at least one model name")]
    NoModels,
}

/// How a suppression picks findings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Matcher {
    /// The finding's fingerprint (lower-case hex).
    Fingerprint(String),
    /// Findings that name every listed model.
    Models(Vec<String>),
    /// Findings whose every model matches the glob (`*` any text, `?` one character).
    Glob(String),
}

impl Matcher {
    fn describe(&self) -> String {
        match self {
            Matcher::Fingerprint(f) => format!("fingerprint {f}"),
            Matcher::Models(m) => format!("models {}", m.join(", ")),
            Matcher::Glob(g) => format!("glob {g}"),
        }
    }
}

/// One accepted suppression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Suppression {
    pub matcher: Matcher,
    /// Only findings of this kind (optional with `models` and `glob`).
    pub kind: Option<String>,
    pub reason: String,
    pub expires: Option<NaiveDate>,
}

/// A parsed suppression file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SuppressionFile {
    pub entries: Vec<Suppression>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFile {
    #[serde(default)]
    suppressions: Vec<RawEntry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawEntry {
    fingerprint: Option<String>,
    models: Option<Vec<String>>,
    glob: Option<String>,
    kind: Option<String>,
    reason: Option<String>,
    expires: Option<String>,
}

/// Parse an ISO date, `YYYY-MM-DD` exactly.
pub fn parse_date(text: &str) -> Option<NaiveDate> {
    let t = text.trim();
    let b = t.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let digits = |s: &str| s.bytes().all(|c| c.is_ascii_digit());
    let (y, m, d) = (&t[0..4], &t[5..7], &t[8..10]);
    if !(digits(y) && digits(m) && digits(d)) {
        return None;
    }
    NaiveDate::from_ymd_opt(y.parse().ok()?, m.parse().ok()?, d.parse().ok()?)
}

/// The system date in UTC. The only place this module reads the clock: pass the result in as
/// [`NoiseOptions::today`].
pub fn today_utc() -> NaiveDate {
    chrono::Utc::now().date_naive()
}

fn norm(name: &str) -> String {
    name.trim().replace('`', "").to_lowercase()
}

impl SuppressionFile {
    /// Read a YAML or JSON suppression file, at most [`MAX_SUPPRESSION_BYTES`] long.
    pub fn load(path: &Path) -> Result<Self, SuppressionError> {
        let file =
            kumosql_core::fs_paths::open_file(path).map_err(|_| SuppressionError::Unreadable)?;
        let mut bytes = Vec::new();
        file.take(MAX_SUPPRESSION_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| SuppressionError::Unreadable)?;
        if bytes.len() > MAX_SUPPRESSION_BYTES {
            return Err(SuppressionError::TooLarge(MAX_SUPPRESSION_BYTES));
        }
        let text = String::from_utf8(bytes).map_err(|_| SuppressionError::NotUtf8)?;
        Self::parse(&text)
    }

    /// Parse suppression text (YAML, of which JSON is a subset).
    pub fn parse(text: &str) -> Result<Self, SuppressionError> {
        if text.len() > MAX_SUPPRESSION_BYTES {
            return Err(SuppressionError::TooLarge(MAX_SUPPRESSION_BYTES));
        }
        let clean = text.trim_start_matches('\u{feff}').replace("\r\n", "\n");
        let raw: RawFile = if clean.trim().is_empty() {
            RawFile {
                suppressions: Vec::new(),
            }
        } else {
            serde_yaml::from_str(&clean)
                .map_err(|e| SuppressionError::Syntax(e.location().map(|l| l.line())))?
        };
        if raw.suppressions.len() > MAX_SUPPRESSIONS {
            return Err(SuppressionError::TooMany(MAX_SUPPRESSIONS));
        }
        let mut entries = Vec::with_capacity(raw.suppressions.len());
        for (i, r) in raw.suppressions.into_iter().enumerate() {
            let index = i + 1;
            let bad = |problem| SuppressionError::Entry { index, problem };
            let given = [
                r.fingerprint.is_some(),
                r.models.is_some(),
                r.glob.is_some(),
            ]
            .iter()
            .filter(|b| **b)
            .count();
            if given != 1 {
                return Err(bad(EntryProblem::Matcher));
            }
            let matcher = if let Some(f) = r.fingerprint {
                let f = f.trim().to_lowercase();
                if f.len() != 16 || !f.bytes().all(|c| c.is_ascii_hexdigit()) {
                    return Err(bad(EntryProblem::BadFingerprint));
                }
                Matcher::Fingerprint(f)
            } else if let Some(models) = r.models {
                let models: Vec<String> = models
                    .iter()
                    .map(|m| norm(m))
                    .filter(|m| !m.is_empty())
                    .collect();
                if models.is_empty() {
                    return Err(bad(EntryProblem::NoModels));
                }
                Matcher::Models(models)
            } else {
                let g = norm(r.glob.as_deref().unwrap_or(""));
                if g.is_empty() {
                    return Err(bad(EntryProblem::Matcher));
                }
                Matcher::Glob(g)
            };
            let kind = match r.kind {
                Some(k) => {
                    let k = k.trim().to_string();
                    if !FINDING_KINDS.contains(&k.as_str()) {
                        return Err(bad(EntryProblem::UnknownKind));
                    }
                    Some(k)
                }
                None => None,
            };
            let reason = r.reason.map(|s| s.trim().to_string()).unwrap_or_default();
            if reason.is_empty() {
                return Err(bad(EntryProblem::MissingReason));
            }
            let expires = match r.expires {
                Some(e) => Some(parse_date(&e).ok_or_else(|| bad(EntryProblem::BadDate))?),
                None => None,
            };
            entries.push(Suppression {
                matcher,
                kind,
                reason,
                expires,
            });
        }
        Ok(SuppressionFile { entries })
    }
}

/// `*` matches any run of characters (also none), `?` exactly one. Both sides are compared as
/// given: lower-case them first.
pub fn glob_matches(glob: &str, text: &str) -> bool {
    let g: Vec<char> = glob.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut gi, mut ti) = (0usize, 0usize);
    let (mut star, mut mark) = (None::<usize>, 0usize);
    while ti < t.len() {
        if gi < g.len() && (g[gi] == '?' || g[gi] == t[ti]) && g[gi] != '*' {
            gi += 1;
            ti += 1;
        } else if gi < g.len() && g[gi] == '*' {
            star = Some(gi);
            mark = ti;
            gi += 1;
        } else if let Some(s) = star {
            gi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while gi < g.len() && g[gi] == '*' {
        gi += 1;
    }
    gi == g.len()
}

impl Suppression {
    fn matches(&self, f: &UntangleFinding) -> bool {
        if let Some(k) = &self.kind {
            if *k != f.kind {
                return false;
            }
        }
        match &self.matcher {
            Matcher::Fingerprint(fp) => f.fingerprint.eq_ignore_ascii_case(fp),
            Matcher::Models(wanted) => {
                let have: BTreeSet<String> = f.models.iter().map(|m| norm(m)).collect();
                wanted.iter().all(|w| have.contains(w))
            }
            Matcher::Glob(g) => {
                !f.models.is_empty() && f.models.iter().all(|m| glob_matches(g, &norm(m)))
            }
        }
    }
}

/// What the filters do.
#[derive(Debug, Clone)]
pub struct NoiseOptions<'a> {
    /// List at most this many findings; `None` lists all.
    pub top: Option<usize>,
    /// Hide findings that have a size in AST nodes below this. Findings without a size (chains,
    /// depth, wrappers, drift, orphans, join shapes) are kept.
    pub min_nodes: usize,
    /// List only these kinds; empty lists all.
    pub kinds: BTreeSet<String>,
    pub suppressions: Option<&'a SuppressionFile>,
    /// The date expiries are compared with.
    pub today: NaiveDate,
}

/// Per-kind finding counts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KindSummary {
    pub kind: String,
    /// Findings of this kind before any filter.
    pub total: usize,
    pub shown: usize,
    pub hidden_by_filters: usize,
    pub suppressed: usize,
    pub hidden_by_top: usize,
    /// The penalty of all findings of this kind.
    pub penalty: f64,
}

/// How many findings there are and where the missing ones went.
///
/// `total = shown + hidden_by_filters + suppressed + hidden_by_top`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FindingsSummary {
    pub total: usize,
    pub shown: usize,
    pub hidden_by_filters: usize,
    pub suppressed: usize,
    pub hidden_by_top: usize,
    /// The limit used; null when all findings are listed.
    pub top: Option<usize>,
    /// One row per kind that has findings, largest total penalty first.
    pub by_kind: Vec<KindSummary>,
}

/// What became of one suppression entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SuppressionStatus {
    /// The entry's position in the file, from 1.
    pub index: usize,
    /// `fingerprint <hex>`, `models <a>, <b>` or `glob <pattern>`.
    pub matcher: String,
    pub kind: Option<String>,
    pub reason: String,
    pub expires: Option<String>,
    /// `applied`, `expired` (not applied) or `unmatched` (matches no finding).
    pub status: String,
    /// Findings the entry matches (for an expired entry: what it would match).
    pub matched_findings: usize,
}

/// The suppressions of a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SuppressionReport {
    /// The date expiries were compared with.
    pub today: String,
    pub applied: usize,
    pub expired: usize,
    pub unmatched: usize,
    pub entries: Vec<SuppressionStatus>,
}

/// Filter, suppress and cut `report.findings` and set its summary and suppression report.
///
/// `report.findings` must hold every finding, ranked (as [`crate::untangle::score_pipeline`]
/// returns them).
pub fn apply_noise_control(report: &mut UntangleReport, options: &NoiseOptions<'_>) {
    let all = std::mem::take(&mut report.findings);
    let total = all.len();

    // Which entries are live, and what each matches.
    let entries: &[Suppression] = options.suppressions.map_or(&[], |s| s.entries.as_slice());
    let live: Vec<bool> = entries
        .iter()
        .map(|e| e.expires.is_none_or(|d| d >= options.today))
        .collect();
    let mut matched = vec![0usize; entries.len()];

    let mut kinds: BTreeMap<String, KindSummary> = BTreeMap::new();
    let mut shown: Vec<UntangleFinding> = Vec::new();
    let mut hidden_by_filters = 0usize;
    let mut suppressed = 0usize;
    let mut hidden_by_top = 0usize;
    let limit = options.top;

    for f in all {
        let row = kinds.entry(f.kind.clone()).or_insert_with(|| KindSummary {
            kind: f.kind.clone(),
            total: 0,
            shown: 0,
            hidden_by_filters: 0,
            suppressed: 0,
            hidden_by_top: 0,
            penalty: 0.0,
        });
        row.total += 1;
        row.penalty += f.penalty;
        let mut is_suppressed = false;
        for (i, e) in entries.iter().enumerate() {
            if e.matches(&f) {
                matched[i] += 1;
                if live[i] {
                    is_suppressed = true;
                }
            }
        }
        let filtered_out = (!options.kinds.is_empty() && !options.kinds.contains(&f.kind))
            || f.nodes.is_some_and(|n| n < options.min_nodes);
        if filtered_out {
            hidden_by_filters += 1;
            row.hidden_by_filters += 1;
        } else if is_suppressed {
            suppressed += 1;
            row.suppressed += 1;
        } else if limit.is_some_and(|n| shown.len() >= n) {
            hidden_by_top += 1;
            row.hidden_by_top += 1;
        } else {
            row.shown += 1;
            shown.push(f);
        }
    }

    let mut by_kind: Vec<KindSummary> = kinds.into_values().collect();
    for k in &mut by_kind {
        k.penalty = (k.penalty * 10_000.0).round() / 10_000.0;
    }
    by_kind.sort_by(|a, b| {
        b.penalty
            .total_cmp(&a.penalty)
            .then_with(|| a.kind.cmp(&b.kind))
    });
    report.findings_summary = Some(FindingsSummary {
        total,
        shown: shown.len(),
        hidden_by_filters,
        suppressed,
        hidden_by_top,
        top: limit,
        by_kind,
    });
    report.findings = shown;

    report.suppressions = options.suppressions.map(|_| {
        let mut statuses = Vec::with_capacity(entries.len());
        let (mut applied, mut expired, mut unmatched) = (0, 0, 0);
        for (i, e) in entries.iter().enumerate() {
            let status = if !live[i] {
                expired += 1;
                "expired"
            } else if matched[i] == 0 {
                unmatched += 1;
                "unmatched"
            } else {
                applied += 1;
                "applied"
            };
            statuses.push(SuppressionStatus {
                index: i + 1,
                matcher: e.matcher.describe(),
                kind: e.kind.clone(),
                reason: e.reason.clone(),
                expires: e.expires.map(|d| d.format("%Y-%m-%d").to_string()),
                status: status.to_string(),
                matched_findings: matched[i],
            });
        }
        SuppressionReport {
            today: options.today.format("%Y-%m-%d").to_string(),
            applied,
            expired,
            unmatched,
            entries: statuses,
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: &str) -> NaiveDate {
        parse_date(s).expect("date")
    }

    #[test]
    fn dates_are_strict_iso() {
        assert!(parse_date("2027-03-01").is_some());
        assert!(parse_date("2027-3-1").is_none());
        assert!(parse_date("2027-02-30").is_none());
        assert!(parse_date("01/03/2027").is_none());
        assert!(parse_date("2027-03-01T00:00").is_none());
    }

    #[test]
    fn globs() {
        assert!(glob_matches("p.d.stg_*", "p.d.stg_orders"));
        assert!(glob_matches("*orders", "p.d.orders"));
        assert!(glob_matches("p.?.x", "p.d.x"));
        assert!(!glob_matches("p.d.stg_*", "p.d.fct_orders"));
        assert!(glob_matches("*", ""));
        assert!(!glob_matches("a?", "a"));
    }

    #[test]
    fn file_parses_yaml_and_json() {
        let yaml = "suppressions:\n  - fingerprint: 0123456789abcdef\n    reason: mirror\n    expires: 2027-01-31\n  - models: [p.d.a, p.d.b]\n    kind: exact_duplicate\n    reason: two audiences\n  - glob: \"p.d.stg_*\"\n    reason: staging\n";
        let f = SuppressionFile::parse(yaml).expect("yaml");
        assert_eq!(f.entries.len(), 3);
        assert_eq!(f.entries[0].expires, Some(d("2027-01-31")));
        let json = r#"{"suppressions":[{"glob":"p.*","reason":"all"}]}"#;
        assert_eq!(SuppressionFile::parse(json).unwrap().entries.len(), 1);
        assert!(SuppressionFile::parse("").unwrap().entries.is_empty());
    }

    #[test]
    fn file_errors_are_typed_and_do_not_quote_contents() {
        let cases: &[(&str, EntryProblem)] = &[
            ("suppressions:\n  - reason: x\n", EntryProblem::Matcher),
            (
                "suppressions:\n  - glob: a\n    fingerprint: 0123456789abcdef\n    reason: x\n",
                EntryProblem::Matcher,
            ),
            ("suppressions:\n  - glob: a\n", EntryProblem::MissingReason),
            (
                "suppressions:\n  - glob: a\n    reason: x\n    expires: soon\n",
                EntryProblem::BadDate,
            ),
            (
                "suppressions:\n  - glob: a\n    reason: x\n    kind: nope\n",
                EntryProblem::UnknownKind,
            ),
            (
                "suppressions:\n  - fingerprint: zz\n    reason: x\n",
                EntryProblem::BadFingerprint,
            ),
            (
                "suppressions:\n  - models: []\n    reason: x\n",
                EntryProblem::NoModels,
            ),
        ];
        for (text, problem) in cases {
            assert_eq!(
                SuppressionFile::parse(text),
                Err(SuppressionError::Entry {
                    index: 1,
                    problem: problem.clone()
                }),
                "{text}"
            );
        }
        let err = SuppressionFile::parse("suppressions: secret_value_here\n").unwrap_err();
        assert!(matches!(err, SuppressionError::Syntax(_)));
        assert!(!err.to_string().contains("secret_value_here"));
        let err = SuppressionFile::parse(
            "suppressions:\n  - glob: a\n    reason: x\n    secret_key: 1\n",
        )
        .unwrap_err();
        assert!(!err.to_string().contains("secret_key"));
    }

    #[test]
    fn file_size_and_count_are_bounded() {
        let big = "#".repeat(MAX_SUPPRESSION_BYTES + 1);
        assert_eq!(
            SuppressionFile::parse(&big),
            Err(SuppressionError::TooLarge(MAX_SUPPRESSION_BYTES))
        );
        let mut many = String::from("suppressions:\n");
        for _ in 0..=MAX_SUPPRESSIONS {
            many.push_str("- {glob: a, reason: r}\n");
        }
        assert_eq!(
            SuppressionFile::parse(&many),
            Err(SuppressionError::TooMany(MAX_SUPPRESSIONS))
        );
        assert_eq!(
            SuppressionFile::load(Path::new("definitely/not/here.yaml")),
            Err(SuppressionError::Unreadable)
        );
    }
}
