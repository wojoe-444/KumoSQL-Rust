//! Scoring: which cases are in, what inference is given, and how a prediction is judged.
//!
//! Inference sees only a case's SQL and a catalog built from the file's `[prepare_database]`
//! blocks: table schemas read from their printed rows and the `CREATE FUNCTION` statements. The
//! expected output is read afterwards, from the case's typed result header, and never reaches the
//! predictor.

use std::collections::BTreeSet;
use std::panic::{catch_unwind, AssertUnwindSafe};

use kumosql_googlesql_fixtures::case::PrepareStatement;
use kumosql_googlesql_fixtures::classify::{classify_file, Reason};
use kumosql_googlesql_fixtures::types::Scalar;
use kumosql_googlesql_fixtures::value::RowSet;
use kumosql_googlesql_fixtures::{Case, FixtureFile, FixtureType, Scheme, Split};
use kumosql_types::{infer_query, GType, StructField, TypeCatalog};
use serde::Serialize;

use super::tags;

/// Bump when a scoring rule changes; a baseline from another version is refused.
pub const SCORER_VERSION: u32 = 1;

/// The split scheme of the historical type benchmark.
pub const SCHEME: Scheme = Scheme::Types;

// ============================================================================ inputs

/// One table of a file's catalog, as given to every system.
#[derive(Clone, Debug, Serialize)]
pub struct InputTable {
    pub name: String,
    /// `(column, type)`; `None` for a type that is not known from the printed rows.
    pub columns: Vec<(String, Option<GType>)>,
}

/// What a file gives every predictor: its tables and its `CREATE FUNCTION` statements.
#[derive(Clone, Debug)]
pub struct FileInputs {
    pub tables: Vec<InputTable>,
    /// Value tables, unreadable tables and tables with an unknown column name, left out.
    pub skipped_tables: Vec<(String, &'static str)>,
    pub functions: Vec<String>,
    pub catalog: TypeCatalog,
}

/// Builds the catalog of a file from its preparation blocks only.
pub fn file_inputs(file: &FixtureFile) -> FileInputs {
    let mut tables = Vec::new();
    let mut skipped_tables = Vec::new();
    for table in file.tables() {
        let rows = match &table.contents {
            Ok(rows) => rows,
            Err(_) => {
                skipped_tables.push((table.name, "unreadable"));
                continue;
            }
        };
        if rows.value_table {
            skipped_tables.push((table.name, "value_table"));
            continue;
        }
        let mut columns = Vec::with_capacity(rows.columns.len());
        let mut anonymous = false;
        for column in &rows.columns {
            match &column.name {
                Some(name) => columns.push((name.clone(), to_gtype(&column.resolved_type))),
                None => anonymous = true,
            }
        }
        if anonymous {
            skipped_tables.push((table.name, "anonymous_column"));
            continue;
        }
        tables.push(InputTable {
            name: table.name,
            columns,
        });
    }
    let functions: Vec<String> = file
        .prepare
        .iter()
        .filter(|p| matches!(p.statement, PrepareStatement::Function { .. }))
        .map(|p| p.sql.clone())
        .collect();
    let mut catalog = TypeCatalog::new();
    for table in &tables {
        catalog.add_table(&table.name, table.columns.clone());
    }
    for sql in &functions {
        catalog.add_function_sql(sql);
    }
    FileInputs {
        tables,
        skipped_tables,
        functions,
        catalog,
    }
}

/// A printed fixture type as a (possibly partial) `GType`: an unknown part is `None`.
pub fn to_gtype(ty: &FixtureType) -> Option<GType> {
    match ty {
        FixtureType::Scalar(s) => scalar(s),
        FixtureType::Array(elem) => Some(GType::array_of(elem.as_deref().and_then(to_gtype))),
        FixtureType::Struct(fields) => Some(GType::Struct(
            fields
                .iter()
                .map(|f| StructField::maybe(f.name.clone(), to_gtype(&f.ty)))
                .collect(),
        )),
        FixtureType::Parameterized { name, args } if name == "RANGE" => {
            let elem = FixtureType::parse(args).ok()?;
            Some(GType::range_of(to_gtype(&elem)))
        }
        FixtureType::Parameterized { .. } => None,
    }
}

fn scalar(s: &Scalar) -> Option<GType> {
    Some(match s {
        Scalar::Int32 => GType::Int32,
        Scalar::Int64 => GType::Int64,
        Scalar::Uint32 => GType::Uint32,
        Scalar::Uint64 => GType::Uint64,
        Scalar::Bool => GType::Bool,
        Scalar::Float => GType::Float32,
        Scalar::Double => GType::Float64,
        Scalar::Numeric => GType::Numeric,
        Scalar::BigNumeric => GType::BigNumeric,
        Scalar::String => GType::String,
        Scalar::Bytes => GType::Bytes,
        Scalar::Date => GType::Date,
        Scalar::Time => GType::Time,
        Scalar::Datetime => GType::Datetime,
        Scalar::Timestamp => GType::Timestamp,
        Scalar::Interval => GType::Interval,
        Scalar::Json => GType::Json,
        Scalar::Geography => GType::Geography,
        Scalar::Uuid => GType::Uuid,
        Scalar::Other(_) => return None,
    })
}

// ============================================================================ labels

/// An expected type read from the result header. `Array(None)` is a bare `ARRAY<>` the values did
/// not resolve (an empty or all-NULL column): only its kind is known.
#[derive(Clone, Debug, PartialEq)]
pub enum Label {
    Scalar(GType),
    Array(Option<Box<Label>>),
    Struct(Vec<(Option<String>, Label)>),
    Range(Box<Label>),
}

impl Label {
    /// `None` when a part is a type the comparison does not model (PROTO, ENUM, MAP, ...).
    pub fn read(ty: &FixtureType) -> Option<Label> {
        Some(match ty {
            FixtureType::Scalar(s) => Label::Scalar(scalar(s)?),
            FixtureType::Array(None) => Label::Array(None),
            FixtureType::Array(Some(e)) => Label::Array(Some(Box::new(Label::read(e)?))),
            FixtureType::Struct(fields) => Label::Struct(
                fields
                    .iter()
                    .map(|f| Some((f.name.clone(), Label::read(&f.ty)?)))
                    .collect::<Option<_>>()?,
            ),
            FixtureType::Parameterized { name, args } if name == "RANGE" => {
                Label::Range(Box::new(Label::read(&FixtureType::parse(args).ok()?)?))
            }
            FixtureType::Parameterized { .. } => return None,
        })
    }

    /// Whether a part is an unresolved `ARRAY<>`.
    pub fn partial(&self) -> bool {
        match self {
            Label::Scalar(_) => false,
            Label::Array(None) => true,
            Label::Array(Some(e)) | Label::Range(e) => e.partial(),
            Label::Struct(fields) => fields.iter().any(|(_, l)| l.partial()),
        }
    }

    pub fn nested(&self) -> bool {
        matches!(self, Label::Array(_) | Label::Struct(_))
    }
}

// ============================================================================ verdicts

/// The type verdict for one column. Order matters: the worst part decides.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum TypeVerdict {
    Exact,
    /// Consistent with a partial label, but the label cannot confirm it.
    Unverifiable,
    Unknown,
    Wrong(String),
}

fn worst(a: TypeVerdict, b: TypeVerdict) -> TypeVerdict {
    a.max(b)
}

/// Compares a predicted type with a label. Field names are not part of this verdict.
pub fn compare(pred: Option<&GType>, label: &Label) -> TypeVerdict {
    let pred = match pred {
        None | Some(GType::Unknown) => return TypeVerdict::Unknown,
        Some(GType::Null) => {
            return TypeVerdict::Wrong("an untyped NULL is not a column type".into())
        }
        Some(p) => p,
    };
    match (pred, label) {
        (GType::Array(_), Label::Array(None)) => TypeVerdict::Unverifiable,
        (GType::Array(p), Label::Array(Some(l))) | (GType::Range(p), Label::Range(l)) => {
            compare(p.as_deref(), l)
        }
        (GType::Struct(p), Label::Struct(l)) => {
            if p.len() != l.len() {
                return TypeVerdict::Wrong(format!(
                    "STRUCT with {} fields, expected {}",
                    p.len(),
                    l.len()
                ));
            }
            p.iter()
                .zip(l)
                .map(|(pf, (_, lf))| compare(pf.ty.as_ref(), lf))
                .fold(TypeVerdict::Exact, worst)
        }
        (p, Label::Scalar(l)) if p.kind_name() == l.kind_name() => TypeVerdict::Exact,
        (p, l) => TypeVerdict::Wrong(format!("{} where {} was expected", p.kind_name(), kind(l))),
    }
}

fn kind(label: &Label) -> &'static str {
    match label {
        Label::Scalar(t) => t.kind_name(),
        Label::Array(_) => "ARRAY",
        Label::Struct(_) => "STRUCT",
        Label::Range(_) => "RANGE",
    }
}

/// How the predicted name (and the names of nested fields) compare with the header.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NameVerdict {
    Match,
    /// Differs only in letter case (GoogleSQL names are case-insensitive).
    CaseOnly,
    Mismatch,
    /// Not compared: no prediction, or a width or shape that does not line up.
    NotChecked,
}

impl NameVerdict {
    pub const ALL: [NameVerdict; 4] = [
        NameVerdict::Match,
        NameVerdict::CaseOnly,
        NameVerdict::Mismatch,
        NameVerdict::NotChecked,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            NameVerdict::Match => "match",
            NameVerdict::CaseOnly => "case_only",
            NameVerdict::Mismatch => "mismatch",
            NameVerdict::NotChecked => "not_checked",
        }
    }
}

fn one_name(pred: Option<&str>, expected: Option<&str>) -> NameVerdict {
    match (pred, expected) {
        (None, None) => NameVerdict::Match,
        (Some(p), Some(e)) if p == e => NameVerdict::Match,
        (Some(p), Some(e)) if p.eq_ignore_ascii_case(e) => NameVerdict::CaseOnly,
        _ => NameVerdict::Mismatch,
    }
}

/// The column name, then every nested field name where the shapes line up.
pub fn compare_names(
    pred_name: Option<&str>,
    pred: Option<&GType>,
    expected_name: Option<&str>,
    label: &Label,
) -> NameVerdict {
    let mut verdict = one_name(pred_name, expected_name);
    nested_names(pred, label, &mut verdict);
    verdict
}

fn nested_names(pred: Option<&GType>, label: &Label, verdict: &mut NameVerdict) {
    match (pred, label) {
        (Some(GType::Array(Some(p))), Label::Array(Some(l)))
        | (Some(GType::Range(Some(p))), Label::Range(l)) => nested_names(Some(p), l, verdict),
        (Some(GType::Struct(p)), Label::Struct(l)) if p.len() == l.len() => {
            for (pf, (ln, lf)) in p.iter().zip(l) {
                *verdict = (*verdict).max(one_name(pf.name.as_deref(), ln.as_deref()));
                nested_names(pf.ty.as_ref(), lf, verdict);
            }
        }
        _ => {}
    }
}

// ============================================================================ predictions

/// What a system said about one query.
#[derive(Clone, Debug)]
pub enum Prediction {
    /// Output columns: name and type (`None` when unknown). `None` when the width is unknown.
    Columns(Option<Vec<(Option<String>, Option<GType>)>>),
    /// The system declined: a parse error, not a query, too deep. Counted as unsupported.
    Declined(String),
    /// The system crashed (a panic or an unexpected exception). Counted as failed.
    Crashed(String),
    /// The system has no answer for this case (an external run that skipped it). Counted as failed.
    Missing,
}

/// The public KumoSQL analysis path: `kumosql::types::infer_query`, re-exported from this crate.
pub fn rust_predict(sql: &str, catalog: &TypeCatalog) -> Prediction {
    match catch_unwind(AssertUnwindSafe(|| infer_query(sql, catalog))) {
        Err(payload) => {
            let message = payload
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_else(|| "panic".into());
            Prediction::Crashed(message)
        }
        Ok(result) => match result.error {
            Some(error) => Prediction::Declined(error),
            None => Prediction::Columns(
                result
                    .columns
                    .map(|cols| cols.into_iter().map(|c| (c.name, c.ty)).collect()),
            ),
        },
    }
}

// ============================================================================ results

/// The outcome of one column.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ColumnOutcome {
    Correct,
    Incorrect,
    Unknown,
    /// A typed answer a partial (`ARRAY<>`) label can neither confirm nor refute.
    Unverifiable,
    Unsupported,
    Failed,
}

impl ColumnOutcome {
    pub const ALL: [ColumnOutcome; 6] = [
        ColumnOutcome::Correct,
        ColumnOutcome::Incorrect,
        ColumnOutcome::Unknown,
        ColumnOutcome::Unverifiable,
        ColumnOutcome::Unsupported,
        ColumnOutcome::Failed,
    ];

    pub fn letter(self) -> char {
        match self {
            ColumnOutcome::Correct => 'C',
            ColumnOutcome::Incorrect => 'I',
            ColumnOutcome::Unknown => 'U',
            ColumnOutcome::Unverifiable => 'V',
            ColumnOutcome::Unsupported => 'S',
            ColumnOutcome::Failed => 'F',
        }
    }

    pub fn from_letter(c: char) -> Option<ColumnOutcome> {
        ColumnOutcome::ALL.into_iter().find(|o| o.letter() == c)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            ColumnOutcome::Correct => "correct",
            ColumnOutcome::Incorrect => "incorrect",
            ColumnOutcome::Unknown => "unknown",
            ColumnOutcome::Unverifiable => "unverifiable",
            ColumnOutcome::Unsupported => "unsupported",
            ColumnOutcome::Failed => "failed",
        }
    }

    /// The system claimed a type (right or wrong).
    pub fn claimed(self) -> bool {
        matches!(
            self,
            ColumnOutcome::Correct | ColumnOutcome::Incorrect | ColumnOutcome::Unverifiable
        )
    }
}

/// The outcome of one query: failed, else unsupported, else incorrect if any column is, else
/// correct if every column is, else unknown.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum QueryOutcome {
    Correct,
    Incorrect,
    Unknown,
    Unsupported,
    Failed,
}

impl QueryOutcome {
    pub const ALL: [QueryOutcome; 5] = [
        QueryOutcome::Correct,
        QueryOutcome::Incorrect,
        QueryOutcome::Unknown,
        QueryOutcome::Unsupported,
        QueryOutcome::Failed,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            QueryOutcome::Correct => "correct",
            QueryOutcome::Incorrect => "incorrect",
            QueryOutcome::Unknown => "unknown",
            QueryOutcome::Unsupported => "unsupported",
            QueryOutcome::Failed => "failed",
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct ColumnResult {
    pub position: usize,
    pub expected_name: Option<String>,
    /// The resolved header type as printed.
    pub expected: String,
    pub partial_label: bool,
    pub predicted_name: Option<String>,
    /// The predicted type in BigQuery spelling (`?` for unknown parts).
    pub predicted: Option<String>,
    pub outcome: ColumnOutcome,
    pub name: NameVerdict,
    pub tags: BTreeSet<&'static str>,
    pub detail: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct CaseResult {
    pub id: String,
    pub file: String,
    pub family: String,
    pub split: Split,
    /// The fixture classification that admitted the case.
    pub reason: &'static str,
    pub outcome: QueryOutcome,
    pub detail: Option<String>,
    pub columns: Vec<ColumnResult>,
}

impl CaseResult {
    /// One letter per column, in position order (the baseline's form).
    pub fn letters(&self) -> String {
        self.columns.iter().map(|c| c.outcome.letter()).collect()
    }
}

/// A case of a scored file that is not scored, with the reason.
#[derive(Clone, Debug, Serialize)]
pub struct Exclusion {
    pub id: String,
    pub file: String,
    pub split: Split,
    pub reason: String,
}

/// A scored file and its hash.
#[derive(Clone, Debug, Serialize)]
pub struct FileInfo {
    pub name: String,
    pub stem: String,
    pub family: String,
    pub split: Split,
    pub sha256: String,
}

/// The file family: the stem up to its first underscore (`analytic_rank` is `analytic`).
pub fn family(stem: &str) -> String {
    stem.split('_').next().unwrap_or(stem).to_string()
}

// ============================================================================ eligibility

/// A case the benchmark scores: its SQL, its expected columns and the file's inputs.
pub struct Scored<'a> {
    pub case: &'a Case,
    pub reason: Reason,
    pub rows: RowSet,
    pub labels: Vec<Label>,
}

/// The fixture reasons a type benchmark can score. Values never matter to a type, so cases left
/// out of value comparisons only for their values (nondeterministic results, raw-text values such
/// as JSON, GEOGRAPHY or RANGE, sub-microsecond digits) are in, each counted under its reason.
pub const SCORED_REASONS: [Reason; 3] = [
    Reason::EligibleRows,
    Reason::Nondeterministic,
    Reason::UnsupportedEncoding,
];

/// Splits a file's cases into scored and excluded. Every case lands in exactly one.
pub fn select<'a>(file: &'a FixtureFile) -> (Vec<Scored<'a>>, Vec<Exclusion>) {
    let split = SCHEME.assign(&file.stem);
    let mut scored = Vec::new();
    let mut excluded = Vec::new();
    for (case, class) in file.cases.iter().zip(classify_file(file)) {
        let exclude = |reason: &str| Exclusion {
            id: case.id.0.clone(),
            file: file.stem.clone(),
            split,
            reason: reason.to_string(),
        };
        if !SCORED_REASONS.contains(&class.reason) {
            excluded.push(exclude(class.reason.as_str()));
            continue;
        }
        let Some(rows) = case.expected_rows() else {
            excluded.push(exclude("not_rows"));
            continue;
        };
        if rows.value_table {
            excluded.push(exclude("value_table_result"));
            continue;
        }
        let Some(labels) = rows
            .columns
            .iter()
            .map(|c| Label::read(&c.resolved_type))
            .collect::<Option<Vec<_>>>()
        else {
            excluded.push(exclude("unmodelled_label_type"));
            continue;
        };
        scored.push(Scored {
            case,
            reason: class.reason,
            rows,
            labels,
        });
    }
    (scored, excluded)
}

// ============================================================================ scoring

/// Scores one prediction against a case's header.
pub fn score(file: &FixtureFile, item: &Scored<'_>, prediction: &Prediction) -> CaseResult {
    let case_tags = tags::case_tags(&item.case.sql);
    let mut columns: Vec<ColumnResult> = item
        .rows
        .columns
        .iter()
        .zip(&item.labels)
        .enumerate()
        .map(|(i, (col, label))| {
            let mut tags = case_tags.clone();
            tags.extend(tags::column_tags(&item.rows, i, label));
            ColumnResult {
                position: i,
                expected_name: col.name.clone(),
                expected: col.resolved_type.to_string(),
                partial_label: label.partial(),
                predicted_name: None,
                predicted: None,
                outcome: ColumnOutcome::Unknown,
                name: NameVerdict::NotChecked,
                tags,
                detail: None,
            }
        })
        .collect();
    let set_all = |columns: &mut Vec<ColumnResult>, outcome| {
        columns.iter_mut().for_each(|c| c.outcome = outcome);
    };
    let (outcome, detail) = match prediction {
        Prediction::Crashed(message) => {
            set_all(&mut columns, ColumnOutcome::Failed);
            (QueryOutcome::Failed, Some(format!("crashed: {message}")))
        }
        Prediction::Missing => {
            set_all(&mut columns, ColumnOutcome::Failed);
            (QueryOutcome::Failed, Some("no result for this case".into()))
        }
        Prediction::Declined(reason) => {
            set_all(&mut columns, ColumnOutcome::Unsupported);
            (QueryOutcome::Unsupported, Some(reason.clone()))
        }
        Prediction::Columns(None) => {
            set_all(&mut columns, ColumnOutcome::Unsupported);
            (
                QueryOutcome::Unsupported,
                Some("the width of the result is not known".into()),
            )
        }
        Prediction::Columns(Some(predicted)) if predicted.len() != columns.len() => {
            set_all(&mut columns, ColumnOutcome::Incorrect);
            (
                QueryOutcome::Incorrect,
                Some(format!(
                    "{} columns where {} were expected",
                    predicted.len(),
                    columns.len()
                )),
            )
        }
        Prediction::Columns(Some(predicted)) => {
            for ((column, label), (name, ty)) in columns.iter_mut().zip(&item.labels).zip(predicted)
            {
                column.predicted_name = name.clone();
                column.predicted = ty.as_ref().map(GType::to_sql_string);
                let verdict = compare(ty.as_ref(), label);
                column.outcome = match &verdict {
                    TypeVerdict::Exact => ColumnOutcome::Correct,
                    TypeVerdict::Unverifiable => ColumnOutcome::Unverifiable,
                    TypeVerdict::Unknown => ColumnOutcome::Unknown,
                    TypeVerdict::Wrong(why) => {
                        column.detail = Some(why.clone());
                        ColumnOutcome::Incorrect
                    }
                };
                column.name = if ty.is_some() || name.is_some() {
                    compare_names(
                        name.as_deref(),
                        ty.as_ref(),
                        column.expected_name.as_deref(),
                        label,
                    )
                } else {
                    NameVerdict::NotChecked
                };
            }
            let outcome = if columns
                .iter()
                .any(|c| c.outcome == ColumnOutcome::Incorrect)
            {
                QueryOutcome::Incorrect
            } else if columns.iter().all(|c| c.outcome == ColumnOutcome::Correct) {
                QueryOutcome::Correct
            } else {
                QueryOutcome::Unknown
            };
            (outcome, None)
        }
    };
    CaseResult {
        id: item.case.id.0.clone(),
        file: file.stem.clone(),
        family: family(&file.stem),
        split: SCHEME.assign(&file.stem),
        reason: item.reason.as_str(),
        outcome,
        detail,
        columns,
    }
}

/// A complete run of one system over some files.
#[derive(Clone, Debug, Serialize)]
pub struct Run {
    pub system: String,
    pub files: Vec<FileInfo>,
    pub cases: Vec<CaseResult>,
    pub excluded: Vec<Exclusion>,
}

/// Runs `predict` over every scored case of `files` (all of which must be in `splits`).
pub fn run(
    system: &str,
    files: &[&FixtureFile],
    mut predict: impl FnMut(&FixtureFile, &Case, &FileInputs) -> Prediction,
) -> Run {
    let mut out = Run {
        system: system.to_string(),
        files: Vec::new(),
        cases: Vec::new(),
        excluded: Vec::new(),
    };
    for file in files {
        out.files.push(FileInfo {
            name: file.name.clone(),
            stem: file.stem.clone(),
            family: family(&file.stem),
            split: SCHEME.assign(&file.stem),
            sha256: file.sha256.clone(),
        });
        let inputs = file_inputs(file);
        let (scored, excluded) = select(file);
        out.excluded.extend(excluded);
        for item in &scored {
            let prediction = predict(file, item.case, &inputs);
            out.cases.push(score(file, item, &prediction));
        }
    }
    out
}

/// The files of one split, in name order.
pub fn files_in(files: &[FixtureFile], split: Split) -> Vec<&FixtureFile> {
    files
        .iter()
        .filter(|f| SCHEME.assign(&f.stem) == split)
        .collect()
}
