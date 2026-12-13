//! Running the families: which inputs, which cases, and where the records go.
//!
//! The offline sample ([`Inputs::offline_sample`]) reads only this crate's fixtures. Extended runs add
//! explicit local inputs (a sqllogictest checkout's files, the archived edge-case file, a Dataform
//! project folder); nothing is fetched. A run can be filtered to case IDs (replay), limited, and
//! resumed from the records a previous run wrote (see [`crate::log`]).

use std::collections::BTreeSet;
use std::path::PathBuf;

use crate::adjudication::Ledger;
use crate::checks::Verdict;
use crate::report::{CheckRecord, Family, Report, Split};

/// Every input of a run.
#[derive(Debug, Clone)]
pub struct Inputs {
    /// SQLLogicTest files: (source name used in case IDs, path).
    pub slt_files: Vec<(String, PathBuf)>,
    /// Run every `stride`-th query of each SQLLogicTest file, starting at `offset`.
    pub slt_stride: usize,
    pub slt_offset: usize,
    /// At most this many queries per SQLLogicTest file (after the stride).
    pub slt_max_queries: Option<usize>,
    /// Edge-case files in the archived format (`{"setup": ..., "cases": [{id, tags, sql}]}`).
    pub edge_case_files: Vec<PathBuf>,
    /// Dataform projects: (name used in case IDs, folder).
    pub dataform_projects: Vec<(String, PathBuf)>,
    /// BigQuery SQL folders: (name used in case IDs, folder of `.sql` files).
    pub sql_folders: Vec<(String, PathBuf)>,
    /// The BigQuery Utils UDF fixture folder (`udfs/*.sqlx` and `test_cases.js`).
    pub udf_dirs: Vec<(String, PathBuf)>,
}

impl Inputs {
    /// The checked-in sample: every source in `fixtures/`, every 10th SQLite query.
    pub fn offline_sample() -> Inputs {
        let f = crate::manifest::fixtures_dir();
        Inputs {
            slt_files: vec![(
                "sqlite-slt/select1.test".into(),
                f.join("engine/sqlite-slt/select1.test"),
            )],
            slt_stride: 10,
            slt_offset: 0,
            slt_max_queries: None,
            edge_case_files: vec![f.join("behavior/bq-edge/cases.sample.json")],
            dataform_projects: [
                "dataform-stackoverflow",
                "terashim-ga4",
                "wintermi-movielens",
            ]
            .iter()
            .map(|p| (p.to_string(), f.join("dataform").join(p)))
            .collect(),
            sql_folders: vec![("basedosdados".into(), f.join("bigquery-sql/basedosdados"))],
            udf_dirs: vec![(
                "bigquery-utils".into(),
                f.join("behavior/bigquery-utils-udfs"),
            )],
        }
    }

    /// No inputs: build an extended run from explicit local paths.
    pub fn empty() -> Inputs {
        Inputs {
            slt_files: Vec::new(),
            slt_stride: 1,
            slt_offset: 0,
            slt_max_queries: None,
            edge_case_files: Vec::new(),
            dataform_projects: Vec::new(),
            sql_folders: Vec::new(),
            udf_dirs: Vec::new(),
        }
    }
}

/// Which cases to run.
#[derive(Debug, Clone, Default)]
pub struct Selection {
    /// Only these families (all when empty).
    pub families: BTreeSet<Family>,
    /// Only these case IDs (all when `None`): replay.
    pub ids: Option<BTreeSet<String>>,
    /// Skip these case IDs: resume.
    pub skip: BTreeSet<String>,
    /// Leave held-out cases out.
    pub dev_only: bool,
    /// Leave development cases out.
    pub held_out_only: bool,
    /// Stop after this many cases (a bound for extended runs).
    pub max_cases: Option<usize>,
}

/// Where a family sends its cases.
pub struct Sink<'a> {
    selection: &'a Selection,
    ledger: &'a Ledger,
    taken: usize,
    out: &'a mut dyn FnMut(Vec<CheckRecord>),
}

impl<'a> Sink<'a> {
    pub fn new(
        selection: &'a Selection,
        ledger: &'a Ledger,
        out: &'a mut dyn FnMut(Vec<CheckRecord>),
    ) -> Sink<'a> {
        Sink {
            selection,
            ledger,
            taken: 0,
            out,
        }
    }

    /// Should the case run? Call once per case, before running it.
    pub fn wants(&mut self, family: Family, id: &str, split: Split) -> bool {
        let s = self.selection;
        if !s.families.is_empty() && !s.families.contains(&family) {
            return false;
        }
        if s.ids.as_ref().is_some_and(|ids| !ids.contains(id)) || s.skip.contains(id) {
            return false;
        }
        if (s.dev_only && split == Split::HeldOut) || (s.held_out_only && split == Split::Dev) {
            return false;
        }
        if s.max_cases.is_some_and(|m| self.taken >= m) {
            return false;
        }
        self.taken += 1;
        true
    }

    /// The case's verdicts, adjudicated by the ledger.
    pub fn emit(&mut self, family: Family, id: &str, split: Split, verdicts: Vec<Verdict>) {
        let records = verdicts
            .into_iter()
            .map(|v| {
                let mut record = CheckRecord {
                    case: id.to_string(),
                    family,
                    split,
                    check: v.check,
                    evidence: v.evidence,
                    outcome: v.outcome,
                    detail: v.detail,
                    change: v.change.map(str::to_string),
                    adjudication: None,
                };
                self.ledger.apply(&mut record);
                record
            })
            .collect();
        (self.out)(records);
    }
}

/// Run `inputs`, streaming each case's records to `out` as it finishes. Input errors (an unreadable
/// file, a malformed fixture) are returned; KumoSQL failures are records.
pub fn run_streaming(
    inputs: &Inputs,
    selection: &Selection,
    ledger: &Ledger,
    out: &mut dyn FnMut(Vec<CheckRecord>),
) -> Result<(), String> {
    let mut sink = Sink::new(selection, ledger, out);
    for (name, dir) in &inputs.dataform_projects {
        crate::dataform::run(name, dir, &mut sink)?;
    }
    for (name, dir) in &inputs.sql_folders {
        crate::sqlfiles::run(name, dir, &mut sink)?;
    }
    for (name, path) in &inputs.slt_files {
        crate::engine::run(name, path, inputs, &mut sink)?;
    }
    for path in &inputs.edge_case_files {
        crate::edge::run(path, &mut sink)?;
    }
    for (name, dir) in &inputs.udf_dirs {
        crate::udf::run(name, dir, &mut sink)?;
    }
    Ok(())
}

/// Run `inputs` and collect the report.
pub fn run(inputs: &Inputs, selection: &Selection, ledger: &Ledger) -> Result<Report, String> {
    let mut report = Report::default();
    run_streaming(inputs, selection, ledger, &mut |records| {
        report.records.extend(records)
    })?;
    Ok(report)
}
