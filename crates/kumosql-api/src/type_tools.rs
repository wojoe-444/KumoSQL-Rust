//! Queries read against a schema file: `types`, `check --schema` and `snapshot-check`.
//!
//! Nothing here reads a warehouse or writes a file.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use kumosql_analysis::baseline::GateResult;
use kumosql_pipeline::schema_types::schema_partitioning;
use kumosql_prover::tie_determinism::check_query_ties_with;
use kumosql_prover::TieReport;
use kumosql_sql::ast::{Query, TableName};
use kumosql_sql::parse_query;
use kumosql_types::partition_pruning::{declared_variables, Partitioning};
use kumosql_types::schema_snapshot::{AgeSource, SnapshotAge};
use kumosql_types::{
    check_operands, infer_ast, load_schema_snapshot, qualify_source, run_static_checks,
    run_static_checks_ast, FindingCode, StaticCheckContext, StaticCheckResult, TypeCatalog,
};
use serde::Serialize;

use crate::gates::gated;
use crate::parity_core::{tie_facts, JsonInput};
use crate::sql::{invalid_query, query_body};
use crate::{display_name, CheckOutput, CliError, Command, Envelope, ErrorKind, Output};

/// What the caller says about the tables and functions a query reads.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TypeSources {
    /// Columns, types, NULL modes and partitioning. Same formats as `prove --schema`.
    pub schema: Option<PathBuf>,
    /// `.sql` files or folders with `CREATE FUNCTION` statements, or
    /// `INFORMATION_SCHEMA.ROUTINES` exports.
    pub functions: Vec<PathBuf>,
    /// The schema lists every table there is, so a name it lacks is an error and not a gap.
    pub complete: bool,
}

struct Known {
    catalog: TypeCatalog,
    partitioning: BTreeMap<String, Partitioning>,
}

impl TypeSources {
    fn is_empty(&self) -> bool {
        self.schema.is_none() && self.functions.is_empty()
    }

    fn load(&self) -> Result<Known, CliError> {
        if self.complete && self.schema.is_none() {
            return Err(CliError::new(
                ErrorKind::BadArguments,
                "--complete-schema needs --schema",
            ));
        }
        let mut catalog = TypeCatalog::new();
        let mut partitioning = BTreeMap::new();
        if let Some(path) = &self.schema {
            let loaded = crate::load_schema(Some(path))?;
            let text = read(path, "schema file")?;
            // Column lists that were guessed from queries are not complete, so they stay out.
            if let Some(schema) = loaded {
                catalog = schema.complete().with_nullability_of(&text).type_catalog();
            }
            partitioning = schema_partitioning(&text);
        }
        for path in &self.functions {
            add_functions(path, &mut catalog)?;
        }
        catalog.complete = self.complete;
        Ok(Known {
            catalog,
            partitioning,
        })
    }
}

fn read(path: &Path, role: &str) -> Result<String, CliError> {
    let limit = kumosql_pipeline::schema_file::MAX_BYTES;
    crate::input::read_text_file(path, role, limit, ErrorKind::BadInput)
}

fn add_functions(path: &Path, catalog: &mut TypeCatalog) -> Result<(), CliError> {
    let mut found = false;
    for text in crate::script_lineage::routine_texts(path, "function file")? {
        for statement in kumosql_sql::scripts::split_script(&text) {
            found |= catalog.add_function_sql(&statement.text);
        }
    }
    if found {
        return Ok(());
    }
    Err(CliError::new(
        ErrorKind::BadInput,
        format!(
            "the function file {} has no CREATE FUNCTION statement",
            display_name(path)
        ),
    ))
}

// --------------------------------------------------------------------------------- types

/// One output column of a query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ColumnType {
    /// `None` for a column without a name.
    pub name: Option<String>,
    /// The GoogleSQL type, or `None` when it is not known.
    #[serde(rename = "type")]
    pub ty: Option<String>,
    /// True when the column can never be NULL. `None` when that is not known.
    pub required: Option<bool>,
}

/// An error BigQuery would raise.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TypeProblem {
    pub code: FindingCode,
    pub what: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
}

/// A column of unknown type that a comparison or call uses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UntypedOperand {
    pub column: String,
    /// `None` when its table could not be told.
    pub table: Option<String>,
    pub place: String,
}

/// How many comparisons, calls and operators were checked.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct OperandChecks {
    pub decided: usize,
    pub undecided: usize,
    /// Undecided ones whose operand is computed, so no column can be named.
    pub unnamed: usize,
    /// The columns whose type would decide more.
    pub unknown: Vec<UntypedOperand>,
}

/// What type inference found in one query.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct QueryTypes {
    /// The output columns in order, or `None` when they are not known.
    pub columns: Option<Vec<ColumnType>>,
    pub findings: Vec<TypeProblem>,
    /// What could not be typed, with the reason.
    pub unknown: Vec<(String, String)>,
    pub operands: OperandChecks,
}

impl QueryTypes {
    /// The report, and whether every output column has a complete type.
    fn of(query: &Query, catalog: &TypeCatalog) -> (Self, bool) {
        let typed = infer_ast(query, catalog);
        let complete = typed.is_complete();
        let operands = check_operands(query, &typed);
        let mut findings: Vec<TypeProblem> = typed
            .findings
            .iter()
            .map(|f| TypeProblem {
                code: f.code,
                what: f.message.clone(),
                fix: None,
            })
            .collect();
        findings.extend(operands.findings.into_iter().map(|f| TypeProblem {
            code: f.code,
            what: f.what,
            fix: Some(f.fix),
        }));
        let report = QueryTypes {
            columns: typed.columns.map(|columns| {
                columns
                    .into_iter()
                    .map(|c| ColumnType {
                        name: c.name,
                        ty: c.ty.map(|t| t.to_string()),
                        required: c.required,
                    })
                    .collect()
            }),
            findings,
            unknown: typed.unknowns,
            operands: OperandChecks {
                decided: operands.decided,
                undecided: operands.undecided,
                unnamed: operands.unnamed,
                unknown: operands
                    .unknown
                    .into_iter()
                    .map(|u| UntypedOperand {
                        column: u.column,
                        table: u.table,
                        place: u.place,
                    })
                    .collect(),
            },
        };
        (report, complete)
    }
}

/// The arguments of [`query_types`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TypesArgs {
    pub sql: String,
    pub sources: TypeSources,
    /// Also write the query with every column qualified by its table alias.
    pub qualify: bool,
    pub fail_on_findings: bool,
}

/// A table the query reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TypedTable {
    pub name: String,
    /// Whether the schema has its columns.
    pub known: bool,
}

/// A column name that more than one table in scope has.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AmbiguousName {
    pub column: String,
    pub owners: Vec<String>,
}

/// The query with its columns qualified.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QualifiedQuery {
    /// The source with the qualifiers added. Its layout and comments stay.
    pub sql: String,
    /// How many column names got a qualifier.
    pub qualified: usize,
    pub ambiguous: Vec<AmbiguousName>,
    /// SELECTs left as written because a table in them is not known.
    pub skipped_selects: usize,
}

/// The report of [`query_types`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TypesReport {
    #[serde(flatten)]
    pub types: QueryTypes,
    /// Whether every output column has a complete type.
    pub complete: bool,
    pub tables: Vec<TypedTable>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub qualified: Option<QualifiedQuery>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub gates: Vec<GateResult>,
}

fn findings_gate(wanted: bool, count: usize) -> Option<GateResult> {
    wanted.then(|| GateResult {
        gate: "findings".into(),
        passed: count == 0,
        measured: count as f64,
        threshold: 0.0,
        offenders: Vec::new(),
        message: format!("{count} finding(s) in the query"),
    })
}

/// `kumosql types`: the output columns of one query with their types, and the errors it certainly
/// has. A type is reported only when the declarations settle it.
pub fn query_types(args: &TypesArgs) -> Result<Envelope<TypesReport>, CliError> {
    let query = parse_query(&query_body(&args.sql)?).map_err(|_| invalid_query())?;
    let known = args.sources.load()?;
    let (typed, complete) = QueryTypes::of(&query, &known.catalog);
    let mut tables: Vec<TypedTable> = Vec::new();
    for table in query.referenced_tables() {
        let name = table.dotted();
        if !tables.iter().any(|t| t.name.eq_ignore_ascii_case(&name)) {
            tables.push(TypedTable {
                known: known.catalog.lookup(&name).is_some(),
                name,
            });
        }
    }
    let qualified = args
        .qualify
        .then(|| {
            let outcome = qualify_source(&args.sql, &known.catalog).map_err(|_| invalid_query())?;
            Ok::<_, CliError>(QualifiedQuery {
                sql: outcome.sql,
                qualified: outcome.report.qualified.len(),
                ambiguous: outcome
                    .report
                    .ambiguous
                    .into_iter()
                    .map(|a| AmbiguousName {
                        column: a.column,
                        owners: a.owners,
                    })
                    .collect(),
                skipped_selects: outcome.report.skipped_selects,
            })
        })
        .transpose()?;
    let gates = findings_gate(args.fail_on_findings, typed.findings.len())
        .into_iter()
        .collect();
    Ok(Envelope::new(
        Command::Types,
        TypesReport {
            types: typed,
            complete,
            tables,
            qualified,
            gates,
        },
    ))
}

// --------------------------------------------------------------------------------- check

/// The arguments of [`check_query`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CheckArgs {
    pub sql: String,
    pub sources: TypeSources,
    /// Keys, `NOT NULL` columns and functional dependencies by table (the format of `ties
    /// --facts`). The tie analysis relies on them; nothing here checks that they hold.
    pub facts: Option<JsonInput>,
    pub fail_on_findings: bool,
    pub fail_on_ties: bool,
}

/// `kumosql check`: static checks and tie analysis of one query. With a schema the checks know
/// the columns, what may be NULL and the partitioning, and the query is typed as well.
pub fn check_query(args: &CheckArgs) -> Result<Envelope<CheckOutput>, CliError> {
    let body = query_body(&args.sql)?;
    let known = args.sources.load()?;
    let schema = crate::load_schema(args.sources.schema.as_deref())?;
    let facts = tie_facts(args.facts.as_ref(), schema.as_ref())?;
    let mut context =
        StaticCheckContext::from_catalog(&known.catalog).with_partitioning(|table: &TableName| {
            known
                .partitioning
                .get(known.catalog.resolve(&table.dotted())?)
                .cloned()
        });
    context.variables = declared_variables([body.as_ref()]);
    let (checks, ties, types) = match parse_query(&body) {
        Ok(query) => (
            run_static_checks_ast(&query, &context),
            check_query_ties_with(&query, &facts),
            (!args.sources.is_empty()).then(|| QueryTypes::of(&query, &known.catalog).0),
        ),
        // A reserved word used as an alias stops the parser. The rule for it reads the text.
        Err(_) => (reserved_words(&body, &context)?, unread(), None),
    };
    let count = checks.findings.len() + types.as_ref().map_or(0, |t| t.findings.len());
    let mut gates: Vec<GateResult> = findings_gate(args.fail_on_findings, count)
        .into_iter()
        .collect();
    if args.fail_on_ties {
        let decided = ties.unsupported.is_none();
        gates.push(GateResult {
            gate: "ties".into(),
            passed: ties.deterministic(),
            measured: ties.findings.len() as f64,
            threshold: 0.0,
            offenders: Vec::new(),
            message: if decided {
                format!("{} result(s) depend on ties", ties.findings.len())
            } else {
                "the tie analysis could not read the query".into()
            },
        });
    }
    Ok(Envelope::new(
        Command::Check,
        CheckOutput {
            checks,
            ties,
            types,
            gates,
        },
    ))
}

fn reserved_words(
    body: &str,
    context: &StaticCheckContext<'_>,
) -> Result<StaticCheckResult, CliError> {
    let checks = run_static_checks(body, context);
    if checks.of("reserved_alias").is_empty() {
        return Err(invalid_query());
    }
    Ok(checks)
}

fn unread() -> TieReport {
    TieReport {
        unsupported: Some("a reserved word is used as an alias: see findings".into()),
        ..TieReport::default()
    }
}

// ------------------------------------------------------------------------- snapshot-check

/// The arguments of [`snapshot_check`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SnapshotCheckArgs {
    /// An `INFORMATION_SCHEMA.COLUMNS` export: CSV, JSON lines or a JSON array.
    pub path: PathBuf,
    /// Fail the `stale` gate when the export is older, or its age is not known.
    pub max_age_days: Option<u32>,
}

/// How old a snapshot is.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SnapshotAgeReport {
    pub seconds: f64,
    /// `exported` (the file's own timestamp column) or `file_modified`.
    pub source: &'static str,
    pub description: String,
}

/// A column whose type KumoSQL does not read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UnreadType {
    pub table: String,
    pub column: String,
    pub data_type: String,
}

/// The report of [`snapshot_check`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SnapshotCheckReport {
    pub file: String,
    pub tables: usize,
    pub columns: usize,
    /// Rows without a table, column or type, and repeated columns.
    pub skipped_rows: usize,
    /// Whether the export has the partitioning and clustering columns.
    pub has_partitioning: bool,
    pub has_clustering: bool,
    /// The tables with a known partitioning column.
    pub partitioned_tables: usize,
    /// Columns whose NULL mode the export gives.
    pub nullable_known: usize,
    pub unread_types: Vec<UnreadType>,
    /// `None` when neither the file nor its modification time says.
    pub age: Option<SnapshotAgeReport>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub gates: Vec<GateResult>,
}

const SECONDS_PER_DAY: f64 = 86_400.0;

/// `kumosql snapshot-check`: whether a column export can serve as `--schema`, what it holds, and
/// how old it is.
pub fn snapshot_check(args: &SnapshotCheckArgs) -> Result<Envelope<SnapshotCheckReport>, CliError> {
    crate::require_file(&args.path, "snapshot file")?;
    let file = display_name(&args.path);
    // The engine's message can quote the file's header.
    let snapshot = load_schema_snapshot(&args.path, None).map_err(|_| {
        CliError::new(
            ErrorKind::BadSchemaFile,
            format!(
                "the snapshot file {file} is not an INFORMATION_SCHEMA.COLUMNS export: expected \
                 CSV or JSON rows with table_name, column_name and data_type"
            ),
        )
    })?;
    let columns = || snapshot.tables().values().flatten();
    let unread_types = columns()
        .filter(|c| c.gtype().is_none())
        .map(|c| UnreadType {
            table: c.table_name(),
            column: c.column.clone(),
            data_type: c.data_type.clone(),
        })
        .collect();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64());
    let gates = args
        .max_age_days
        .map(|days| {
            let warning = snapshot.freshness_warning(now, f64::from(days) * SECONDS_PER_DAY);
            GateResult {
                gate: "stale".into(),
                passed: warning.is_none(),
                measured: snapshot
                    .age(now)
                    .map_or(0.0, |age| age.seconds / SECONDS_PER_DAY),
                threshold: f64::from(days),
                offenders: Vec::new(),
                message: warning
                    .unwrap_or_else(|| format!("the snapshot is at most {days} day(s) old")),
            }
        })
        .into_iter()
        .collect();
    Ok(Envelope::new(
        Command::SnapshotCheck,
        SnapshotCheckReport {
            tables: snapshot.len(),
            columns: columns().count(),
            skipped_rows: snapshot.skipped,
            has_partitioning: snapshot.has_partitioning,
            has_clustering: snapshot.has_clustering,
            partitioned_tables: snapshot
                .tables()
                .values()
                .filter(|cs| cs.iter().any(|c| c.is_partitioning == Some(true)))
                .count(),
            nullable_known: columns().filter(|c| c.is_nullable.is_some()).count(),
            unread_types,
            age: snapshot.age(now).map(age_report),
            file,
            gates,
        },
    ))
}

fn age_report(age: SnapshotAge) -> SnapshotAgeReport {
    SnapshotAgeReport {
        seconds: age.seconds,
        source: match age.source {
            AgeSource::Exported => "exported",
            AgeSource::FileModified => "file_modified",
        },
        description: age.description,
    }
}

/// `types`, `check` with declarations or gates, and `snapshot-check`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TypeTool {
    Types(TypesArgs),
    Check(CheckArgs),
    SnapshotCheck(SnapshotCheckArgs),
}

impl TypeTool {
    pub(crate) fn run(&self, pretty: bool) -> Output {
        match self {
            TypeTool::Types(args) => gated(query_types(args), |r| &r.gates, pretty),
            TypeTool::Check(args) => gated(check_query(args), |r| &r.gates, pretty),
            TypeTool::SnapshotCheck(args) => gated(snapshot_check(args), |r| &r.gates, pretty),
        }
    }
}
