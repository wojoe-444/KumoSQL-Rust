//! Counts by file, split and reason, cross-split leakage checks and the comparison with the
//! historical fixtures.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

use crate::case::{CaseId, FixtureFile, StatementKind};
use crate::checkout::Revision;
use crate::classify::{classify_file, Classification, Flag, Reason};
use crate::manifest::HistoricalSplits;
use crate::pin;
use crate::split::{HeldOutStatus, Scheme, Split};

#[derive(Clone, Debug, Default, Serialize)]
pub struct Totals {
    pub files: usize,
    pub blocks: usize,
    pub cases: usize,
    pub prepare_blocks: usize,
    pub option_blocks: usize,
    pub empty_blocks: usize,
    pub tables: usize,
    pub unreadable_tables: usize,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct SplitCounts {
    pub files: usize,
    pub cases: usize,
    pub by_reason: BTreeMap<&'static str, usize>,
}

#[derive(Clone, Debug, Serialize)]
pub struct SchemeSummary {
    pub rule: &'static str,
    pub held_out_status: HeldOutStatus,
    pub splits: BTreeMap<&'static str, SplitCounts>,
    pub leakage: Leakage,
}

/// Held-out cases a development file could leak, under one scheme.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Leakage {
    /// Held-out cases whose SQL (whitespace collapsed) also appears in a development file.
    pub shared_sql_cases: usize,
    /// Of those, cases whose primary reason is eligible.
    pub shared_sql_eligible: usize,
    /// Up to 20 `(held-out case, development case)` pairs.
    pub examples: Vec<(String, String)>,
    /// Files split apart that differ only by a numeric suffix (`x.test` and `x_2.test`).
    pub related_files_split_apart: Vec<(String, String)>,
}

#[derive(Clone, Debug, Serialize)]
pub struct FileRow {
    pub name: String,
    pub sha256: String,
    pub cases: usize,
    pub prepare_blocks: usize,
    pub splits: BTreeMap<&'static str, &'static str>,
    pub by_reason: BTreeMap<&'static str, usize>,
}

/// One case, for replay and for comparing runs.
#[derive(Clone, Debug, Serialize)]
pub struct CaseRow {
    pub id: String,
    pub file: String,
    pub line: usize,
    pub reason: Reason,
    pub flags: Vec<Flag>,
}

/// The inventory of a parsed corpus.
#[derive(Clone, Debug, Serialize)]
pub struct Inventory {
    pub repository: &'static str,
    pub commit: &'static str,
    pub license: &'static str,
    pub revision: Option<Revision>,
    pub totals: Totals,
    pub by_reason: BTreeMap<&'static str, usize>,
    /// Cases carrying each flag (a case may carry several).
    pub flags: BTreeMap<String, usize>,
    pub statements: BTreeMap<String, usize>,
    pub schemes: BTreeMap<&'static str, SchemeSummary>,
    /// Type names in resolved result headers, with the number of cases using each.
    pub result_type_names: BTreeMap<String, usize>,
    pub files: Vec<FileRow>,
    /// Per-file differences from the archived conformance fixture's counts (empty when they agree).
    pub historical_differences: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cases: Option<Vec<CaseRow>>,
}

fn flag_name(flag: &Flag) -> String {
    let json = serde_json::to_value(flag).expect("flags serialise");
    json.get("flag")
        .and_then(|v| v.as_str())
        .unwrap_or("?")
        .to_string()
}

fn normalize_sql(sql: &str) -> String {
    sql.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Held-out cases (under `scheme`) whose SQL, with whitespace collapsed, also appears in a
/// development file, mapped to the first such development case. A scorer reports its held-out
/// score both with and without these to show how much a development look could have leaked.
pub fn shared_sql_held_out(files: &[FixtureFile], scheme: Scheme) -> BTreeMap<CaseId, CaseId> {
    let mut dev_sql: BTreeMap<String, &CaseId> = BTreeMap::new();
    for file in files
        .iter()
        .filter(|f| scheme.assign(&f.stem) == Split::Dev)
    {
        for case in &file.cases {
            dev_sql.entry(normalize_sql(&case.sql)).or_insert(&case.id);
        }
    }
    let mut out = BTreeMap::new();
    for file in files
        .iter()
        .filter(|f| scheme.assign(&f.stem) == Split::HeldOut)
    {
        for case in file.cases.iter().filter(|c| !c.sql.trim().is_empty()) {
            if let Some(dev_id) = dev_sql.get(&normalize_sql(&case.sql)) {
                out.insert(case.id.clone(), (*dev_id).clone());
            }
        }
    }
    out
}

/// Pairs of files on different sides of `scheme` whose stems differ only by a numeric suffix
/// (`x.test` and `x_2.test`).
pub fn related_files_split_apart(files: &[FixtureFile], scheme: Scheme) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (i, a) in files.iter().enumerate() {
        for b in &files[i + 1..] {
            let (fa, fb) = (numeric_family(&a.stem), numeric_family(&b.stem));
            let related = fa == fb || fa == b.stem || fb == a.stem;
            if related && scheme.assign(&a.stem) != scheme.assign(&b.stem) {
                out.push((a.name.clone(), b.name.clone()));
            }
        }
    }
    out
}

fn numeric_family(stem: &str) -> &str {
    match stem.rsplit_once('_') {
        Some((base, suffix))
            if !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()) =>
        {
            base
        }
        _ => stem,
    }
}

impl Inventory {
    /// Builds the inventory. `with_cases` adds one row per case.
    pub fn build(files: &[FixtureFile], revision: Option<Revision>, with_cases: bool) -> Inventory {
        let classified: Vec<(&FixtureFile, Vec<Classification>)> =
            files.iter().map(|f| (f, classify_file(f))).collect();
        let mut totals = Totals {
            files: files.len(),
            ..Totals::default()
        };
        let mut by_reason: BTreeMap<&'static str, usize> = BTreeMap::new();
        let mut flags: BTreeMap<String, usize> = BTreeMap::new();
        let mut statements: BTreeMap<String, usize> = BTreeMap::new();
        let mut result_type_names: BTreeMap<String, usize> = BTreeMap::new();
        let mut rows = Vec::new();
        let mut case_rows = Vec::new();
        for (file, classes) in &classified {
            totals.blocks += file.blocks;
            totals.cases += file.cases.len();
            totals.prepare_blocks += file.prepare.len();
            totals.option_blocks += file.option_blocks.len();
            totals.empty_blocks += file.empty_blocks.len();
            for table in file.tables() {
                totals.tables += 1;
                if table.contents.is_err() {
                    totals.unreadable_tables += 1;
                }
            }
            let mut file_reasons: BTreeMap<&'static str, usize> = BTreeMap::new();
            for (case, class) in file.cases.iter().zip(classes) {
                *by_reason.entry(class.reason.as_str()).or_insert(0) += 1;
                *file_reasons.entry(class.reason.as_str()).or_insert(0) += 1;
                let names: BTreeSet<String> = class.flags.iter().map(flag_name).collect();
                for name in names {
                    *flags.entry(name).or_insert(0) += 1;
                }
                let statement = match &case.statement {
                    StatementKind::Other(word) => format!("other:{word}"),
                    other => serde_json::to_value(other)
                        .ok()
                        .and_then(|v| v.as_str().map(str::to_string))
                        .unwrap_or_default(),
                };
                *statements.entry(statement).or_insert(0) += 1;
                if let Some(rowset) = case.expected_rows() {
                    let mut names = BTreeSet::new();
                    for column in &rowset.columns {
                        column.resolved_type.names(&mut names);
                    }
                    for name in names {
                        *result_type_names.entry(name).or_insert(0) += 1;
                    }
                }
                if with_cases {
                    case_rows.push(CaseRow {
                        id: case.id.0.clone(),
                        file: file.name.clone(),
                        line: case.line,
                        reason: class.reason,
                        flags: class.flags.clone(),
                    });
                }
            }
            rows.push(FileRow {
                name: file.name.clone(),
                sha256: file.sha256.clone(),
                cases: file.cases.len(),
                prepare_blocks: file.prepare.len(),
                splits: Scheme::ALL
                    .iter()
                    .map(|s| (s.as_str(), s.assign(&file.stem).as_str()))
                    .collect(),
                by_reason: file_reasons,
            });
        }

        let mut schemes = BTreeMap::new();
        for scheme in Scheme::ALL {
            let mut splits: BTreeMap<&'static str, SplitCounts> = BTreeMap::new();
            for split in [Split::Dev, Split::HeldOut] {
                splits.insert(split.as_str(), SplitCounts::default());
            }
            let shared = shared_sql_held_out(files, scheme);
            let mut leakage = Leakage {
                related_files_split_apart: related_files_split_apart(files, scheme),
                ..Leakage::default()
            };
            for (file, classes) in &classified {
                let split = scheme.assign(&file.stem);
                let counts = splits.get_mut(split.as_str()).expect("both splits present");
                counts.files += 1;
                counts.cases += file.cases.len();
                for (case, class) in file.cases.iter().zip(classes) {
                    *counts.by_reason.entry(class.reason.as_str()).or_insert(0) += 1;
                    if let Some(dev_id) = shared.get(&case.id) {
                        leakage.shared_sql_cases += 1;
                        if class.reason.is_eligible() {
                            leakage.shared_sql_eligible += 1;
                        }
                        if leakage.examples.len() < 20 {
                            leakage.examples.push((case.id.0.clone(), dev_id.0.clone()));
                        }
                    }
                }
            }
            schemes.insert(
                scheme.as_str(),
                SchemeSummary {
                    rule: scheme.rule(),
                    held_out_status: scheme.held_out_status(),
                    splits,
                    leakage,
                },
            );
        }

        Inventory {
            repository: pin::UPSTREAM_REPOSITORY,
            commit: pin::PIN_COMMIT,
            license: pin::LICENSE_SPDX,
            revision,
            totals,
            by_reason,
            flags,
            statements,
            schemes,
            result_type_names,
            files: rows,
            historical_differences: Vec::new(),
            cases: with_cases.then_some(case_rows),
        }
    }

    /// Compares per-file counts with the archived conformance fixture and records differences.
    /// Also fails loudly (as a difference) when a file of the record is absent or vice versa.
    pub fn compare_historical(&mut self, historical: &HistoricalSplits) {
        let mut out = Vec::new();
        for record in &historical.files {
            match self.files.iter().find(|f| f.name == record.name) {
                None => out.push(format!(
                    "{}: in the historical record, not in this corpus",
                    record.name
                )),
                Some(row) => {
                    if row.sha256 != record.sha256 {
                        out.push(format!(
                            "{}: hash differs from the historical record",
                            record.name
                        ));
                    }
                    if row.cases != record.conformance_cases as usize {
                        out.push(format!(
                            "{}: {} cases here, {} in the archived conformance fixture",
                            record.name, row.cases, record.conformance_cases
                        ));
                    }
                    if row.prepare_blocks != record.conformance_prepare as usize {
                        out.push(format!(
                            "{}: {} preparation blocks here, {} in the archived conformance fixture",
                            record.name, row.prepare_blocks, record.conformance_prepare
                        ));
                    }
                    for scheme in Scheme::ALL {
                        if row.splits[scheme.as_str()] != record.split(scheme).as_str() {
                            out.push(format!(
                                "{}: {} split differs from the record",
                                record.name,
                                scheme.as_str()
                            ));
                        }
                    }
                }
            }
        }
        for row in &self.files {
            if historical.get(&row.name).is_none() {
                out.push(format!(
                    "{}: in this corpus, not in the historical record",
                    row.name
                ));
            }
        }
        self.historical_differences = out;
    }

    /// A short plain-text report.
    pub fn report(&self) -> String {
        let mut out = String::new();
        let t = &self.totals;
        out.push_str(&format!(
            "GoogleSQL compliance fixtures at {} ({})\n",
            &self.commit[..7],
            self.license
        ));
        if let Some(revision) = &self.revision {
            out.push_str(&format!("revision: {revision:?}\n"));
        }
        out.push_str(&format!(
            "{} files, {} blocks: {} cases, {} preparation blocks ({} tables, {} unreadable), {} option-only, {} empty\n",
            t.files, t.blocks, t.cases, t.prepare_blocks, t.tables, t.unreadable_tables, t.option_blocks, t.empty_blocks
        ));
        out.push_str("\nprimary reason            cases\n");
        for reason in Reason::ALL {
            out.push_str(&format!(
                "  {:<24}{:>6}\n",
                reason.as_str(),
                self.by_reason.get(reason.as_str()).unwrap_or(&0)
            ));
        }
        out.push_str("\nflags (non-exclusive)\n");
        for (flag, n) in &self.flags {
            out.push_str(&format!("  {flag:<28}{n:>6}\n"));
        }
        for (name, summary) in &self.schemes {
            out.push_str(&format!(
                "\nscheme {name}: {} ({:?})\n",
                summary.rule, summary.held_out_status
            ));
            for (split, counts) in &summary.splits {
                let eligible = counts.by_reason.get("eligible_rows").unwrap_or(&0)
                    + counts.by_reason.get("eligible_error").unwrap_or(&0);
                out.push_str(&format!(
                    "  {split:<8} {:>4} files {:>6} cases {:>6} eligible\n",
                    counts.files, counts.cases, eligible
                ));
            }
            let l = &summary.leakage;
            out.push_str(&format!(
                "  leakage: {} held-out cases share SQL with a dev file ({} eligible); {} related file pairs split apart\n",
                l.shared_sql_cases,
                l.shared_sql_eligible,
                l.related_files_split_apart.len()
            ));
        }
        if !self.historical_differences.is_empty() {
            out.push_str(&format!(
                "\n{} differences from the historical record:\n",
                self.historical_differences.len()
            ));
            for d in &self.historical_differences {
                out.push_str(&format!("  {d}\n"));
            }
        }
        out
    }
}
