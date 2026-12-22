//! Queries read against a schema file or a project: `types`, `check` and `snapshot-check`.
//!
//! Nothing here reads a warehouse or writes a file.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use kumosql_analysis::baseline::GateResult;
use kumosql_mcp::tools::check_query::{draft_body, Draft, DraftChecks, TEMPLATE_LEFT};
use kumosql_mcp::tools::deployed::Deployed;
use kumosql_mcp::Project;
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

use crate::gates::{count_gate, gated};
use crate::parity_core::{tie_facts, JsonInput};
use crate::sql::{query_body, unparsed};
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
    /// The project whose tables the query reads.
    pub project: Option<QueryProject>,
}

/// The project that a query reads tables of: its models with the columns, types, keys and
/// partitioning they have, and its declared sources.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QueryProject {
    pub dir: PathBuf,
    /// The table `${self()}` stands for.
    pub self_table: Option<String>,
    /// What is read beside the project. A query uses the compiled graph, the schema snapshot,
    /// assumed grains, column attributes, docs, Malloy folders, job SQL and saved profiles.
    pub inputs: crate::McpCallInputs,
}

pub(crate) struct Known {
    catalog: TypeCatalog,
    pub(crate) partitioning: BTreeMap<String, Partitioning>,
}

/// A query, and what is known of the tables it reads.
pub(crate) struct Reading {
    /// The query body, each reference read as its table.
    pub(crate) body: String,
    pub(crate) known: Known,
    pub(crate) project: Option<Project>,
}

impl Reading {
    /// The query with the project tables it reads. `None` without a project, and when the query
    /// does not parse.
    fn draft(&self) -> Option<Draft> {
        Draft::parse(self.project.as_ref()?, &self.body).ok()
    }
}

/// Why a query could not be read against the project. The messages of the engine can name a table.
fn unread_draft(sql: &str, error: &kumosql_mcp::ToolError) -> CliError {
    if error.message == TEMPLATE_LEFT {
        return CliError::new(
            ErrorKind::BadInput,
            "the query has a template expression other than ref() and resolve() of a literal \
             table name, or self() with --self-table",
        );
    }
    if error.message.starts_with("no single table") || error.message.starts_with("no table named") {
        return CliError::new(
            ErrorKind::BadInput,
            "the query refers to a table that the project does not define, or that several of \
             its tables match: use ref(\"dataset\", \"table\")",
        );
    }
    unparsed(sql)
}

impl TypeSources {
    fn is_empty(&self) -> bool {
        self.schema.is_none() && self.functions.is_empty() && self.project.is_none()
    }

    /// Read `sql` against what is declared here.
    pub(crate) fn read(&self, sql: &str) -> Result<Reading, CliError> {
        let mut known = self.load()?;
        let Some(from) = &self.project else {
            return Ok(Reading {
                body: query_body(sql)?.into_owned(),
                known,
                project: None,
            });
        };
        let schema = crate::load_schema(self.schema.as_deref())?;
        let project = crate::local::call_project(
            &from.dir,
            schema.as_ref(),
            &crate::SemanticPaths::default(),
            &from.inputs,
        )?;
        let body = draft_body(&project, sql, from.self_table.as_deref())
            .map_err(|e| unread_draft(sql, &e))?;
        if let Ok(draft) = Draft::parse(&project, &body) {
            for (name, columns) in draft.type_catalog(&project).tables() {
                known.catalog.add_table_columns(name, columns.clone());
            }
        }
        Ok(Reading {
            body,
            known,
            project: Some(project),
        })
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
    let reading = args.sources.read(&args.sql)?;
    let query = parse_query(&reading.body).map_err(|_| unparsed(&args.sql))?;
    let known = &reading.known;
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
            // with a project the references are read as its tables, so the body is qualified
            let source = match reading.project {
                Some(_) => reading.body.as_str(),
                None => args.sql.as_str(),
            };
            let outcome =
                qualify_source(source, &known.catalog).map_err(|_| unparsed(&args.sql))?;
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
    /// A contract manifest or a saved facts report: its facts count beside `facts`.
    pub contracts: Option<PathBuf>,
    pub fail_on_findings: bool,
    pub fail_on_ties: bool,
    /// Fail when there is a caution.
    pub fail_on_cautions: bool,
}

/// `kumosql check`: static checks, joins that repeat rows, re-aggregated ratios and tie analysis
/// of one query. With a schema or a project the checks know the columns, what may be NULL, the
/// partitioning and the keys, and the query is typed as well.
pub fn check_query(args: &CheckArgs) -> Result<Envelope<CheckOutput>, CliError> {
    let reading = args.sources.read(&args.sql)?;
    let known = &reading.known;
    let schema = crate::load_schema(args.sources.schema.as_deref())?;
    let mut facts = tie_facts(
        args.facts.as_ref(),
        args.contracts.as_deref(),
        schema.as_ref(),
    )?;
    let stated: Vec<(String, Vec<Vec<String>>)> = facts
        .unique_keys
        .iter()
        .map(|(table, keys)| (table.clone(), keys.clone()))
        .collect();
    let project_draft = reading.draft();
    if let (Some(project), Some(draft)) = (&reading.project, &project_draft) {
        add_project_facts(&mut facts, project, draft, &known.catalog);
    }
    let mut context =
        StaticCheckContext::from_catalog(&known.catalog).with_partitioning(|table: &TableName| {
            known
                .partitioning
                .get(known.catalog.resolve(&table.dotted())?)
                .cloned()
        });
    context.variables = declared_variables([reading.body.as_str()]);
    let parsed = parse_query(&reading.body);
    let (mut checks, ties, types) = match &parsed {
        Ok(query) => (
            match (&reading.project, &project_draft) {
                (Some(project), Some(draft)) => draft.static_report(project),
                _ => run_static_checks_ast(query, &context),
            },
            check_query_ties_with(query, &facts),
            (!args.sources.is_empty()).then(|| QueryTypes::of(query, &known.catalog).0),
        ),
        // A reserved word used as an alias stops the parser. The rule for it reads the text.
        Err(_) => (
            reserved_words(&reading.body, &context).ok_or_else(|| unparsed(&args.sql))?,
            unread(),
            None,
        ),
    };
    let more = match (reading.project, project_draft) {
        _ if parsed.is_err() => DraftChecks::default(),
        (Some(project), Some(mut draft)) => {
            draft.stated_keys = stated;
            draft.checks(&project)
        }
        _ => checks_without_project(&reading.body, schema.as_ref(), stated),
    };
    // a misread puts every other finding in doubt, so those come first
    let (first, rest): (Vec<_>, Vec<_>) =
        more.findings.into_iter().partition(|f| f.check == "parse");
    checks.findings.splice(0..0, first);
    checks.findings.extend(rest);
    checks.gaps.extend(more.gaps);
    let count = checks.findings.len() + types.as_ref().map_or(0, |t| t.findings.len());
    let mut gates: Vec<GateResult> = findings_gate(args.fail_on_findings, count)
        .into_iter()
        .collect();
    if args.fail_on_cautions {
        gates.push(count_gate(
            "cautions",
            more.cautions.len(),
            "caution(s) in the query",
        ));
    }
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
            cautions: more.cautions,
            notes: more.notes,
            assumptions: more.assumptions,
            ties,
            types,
            gates,
        },
    ))
}

/// Add the keys, `NOT NULL` columns and types the project gives the tables of a draft. What the
/// caller states about a table wins.
fn add_project_facts(
    facts: &mut kumosql_prover::tie_determinism::TieFacts,
    project: &Project,
    draft: &Draft,
    catalog: &TypeCatalog,
) {
    for (table, keys) in draft.grain_keys(project) {
        facts.unique_keys.entry(table).or_insert(keys);
    }
    for (spelled, key) in &draft.tables {
        if key.is_none() {
            continue;
        }
        let columns = catalog.lookup(spelled).unwrap_or_default();
        let required = columns.iter().filter(|c| c.nullable == Some(false));
        facts
            .not_null
            .entry(spelled.clone())
            .or_insert_with(|| required.map(|c| c.name.clone()).collect());
        let typed = columns
            .iter()
            .filter_map(|c| Some((c.name.clone(), c.ty.as_ref()?.to_string())));
        facts
            .types
            .entry(spelled.clone())
            .or_insert_with(|| typed.collect::<HashMap<_, _>>());
    }
}

/// The checks that follow a query through its CTEs, for a query of no project. The schema's tables
/// are its sources, and the caller's unique keys their grains.
fn checks_without_project(
    body: &str,
    schema: Option<&crate::SchemaFile>,
    stated: Vec<(String, Vec<Vec<String>>)>,
) -> DraftChecks {
    let mut columns = schema
        .map(crate::SchemaFile::to_source_schema)
        .unwrap_or_default();
    for (table, _) in &stated {
        let known = columns.keys().any(|t| t.eq_ignore_ascii_case(table));
        if !known {
            columns.entry(table.clone()).or_default();
        }
    }
    let no_models: [(String, String); 0] = [];
    let pipeline = kumosql_pipeline::Pipeline::from_queries(no_models, Some(columns));
    let grains = stated
        .iter()
        .filter_map(|(table, keys)| Some((table.clone(), keys.first()?.clone())))
        .collect();
    let project = Project::for_query(pipeline, grains);
    match Draft::parse(&project, body) {
        Ok(mut draft) => {
            draft.stated_keys = stated;
            draft.checks(&project)
        }
        Err(_) => DraftChecks::default(),
    }
}

/// The report on a query that only a reserved word used as an alias keeps from parsing.
fn reserved_words(body: &str, context: &StaticCheckContext<'_>) -> Option<StaticCheckResult> {
    let checks = run_static_checks(body, context);
    (!checks.of("reserved_alias").is_empty()).then_some(checks)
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
    /// Compare the tables of this project with the export.
    pub project: Option<SnapshotProject>,
}

/// The project that [`snapshot_check`] compares with the export.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SnapshotProject {
    pub dir: PathBuf,
    /// Its compiled graph.
    pub compiled: Option<PathBuf>,
    /// Fail when a deployed table differs from its model.
    pub fail_on_drift: bool,
    /// Fail when a table that the project builds is not in the export.
    pub fail_on_missing: bool,
}

/// A column of one side only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DeployedColumn {
    pub column: String,
    /// `None` when the type is not known.
    #[serde(rename = "type")]
    pub ty: Option<String>,
}

/// A deployed column that may have another name in the project now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PossibleRename {
    pub deployed: String,
    pub project: String,
}

/// A column whose type differs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DeployedType {
    pub column: String,
    pub project: String,
    pub deployed: String,
}

/// How a table of the project relates to the export.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeployedState {
    Differs,
    /// Not built, built after the export, or in a dataset that the export leaves out.
    NotInSnapshot,
    /// In the export, and its columns could not be compared.
    NotCompared,
}

/// A table of the project that does not match the export, or was not compared.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DeployedTable {
    pub table: String,
    /// Its file in the project.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// False for a declared source, which the project does not build.
    pub built_by_project: bool,
    pub state: DeployedState,
    /// Why it was not compared.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub only_in_project: Vec<DeployedColumn>,
    pub only_deployed: Vec<DeployedColumn>,
    pub possible_renames: Vec<PossibleRename>,
    pub type_differences: Vec<DeployedType>,
    /// Partitioning and clustering of both sides, when they differ.
    pub layout: Vec<String>,
}

/// The tables of a project next to the export.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct DeployedReport {
    /// Tables whose columns were compared.
    pub compared: usize,
    pub differing: usize,
    /// Tables that the project builds and the export lacks.
    pub missing: usize,
    /// The tables that differ, are missing or were not compared.
    pub tables: Vec<DeployedTable>,
}

fn deployed_columns(columns: Vec<(String, Option<String>)>) -> Vec<DeployedColumn> {
    columns
        .into_iter()
        .map(|(column, ty)| DeployedColumn { column, ty })
        .collect()
}

/// Compare every table of the project with the export: the columns and types that the model's
/// query gives, its partitioning and its clustering.
fn compare_deployed(snapshot: &Path, from: &SnapshotProject) -> Result<DeployedReport, CliError> {
    let inputs = crate::McpCallInputs {
        compiled: from.compiled.clone(),
        schema_snapshot: Some(snapshot.to_path_buf()),
        ..Default::default()
    };
    let semantic = crate::SemanticPaths::default();
    let project = crate::local::call_project(&from.dir, None, &semantic, &inputs)?;
    let mut report = DeployedReport::default();
    for key in project.tables() {
        let model = project.pipeline.models.get(key);
        if model.is_some_and(|m| m.disabled || !m.builds_a_table()) {
            continue;
        }
        let mut row = DeployedTable {
            table: key.clone(),
            file: model.and_then(|m| m.path.clone()),
            built_by_project: model.is_some(),
            state: DeployedState::NotCompared,
            reason: None,
            only_in_project: Vec::new(),
            only_deployed: Vec::new(),
            possible_renames: Vec::new(),
            type_differences: Vec::new(),
            layout: Vec::new(),
        };
        match kumosql_mcp::tools::deployed::compare(&project, key) {
            Deployed::Compared(found) => {
                report.compared += 1;
                if !found.differs() {
                    continue;
                }
                report.differing += 1;
                row.state = DeployedState::Differs;
                if !found.layout_differences.is_empty() {
                    row.layout = found.layout;
                }
                row.only_in_project = deployed_columns(found.only_in_repository);
                row.only_deployed = deployed_columns(found.only_in_warehouse);
                row.possible_renames = found
                    .possible_renames
                    .into_iter()
                    .map(|(project, deployed)| PossibleRename { deployed, project })
                    .collect();
                row.type_differences = found
                    .type_differences
                    .into_iter()
                    .map(|(column, project, deployed)| DeployedType {
                        column,
                        project,
                        deployed,
                    })
                    .collect();
            }
            // most projects declare a source by its name only, and then nothing can differ
            Deployed::NotCompared(_) if model.is_none() => continue,
            Deployed::NotCompared(why) => row.reason = Some(why),
            Deployed::NotInSnapshot => {
                report.missing += usize::from(model.is_some());
                row.state = DeployedState::NotInSnapshot;
            }
            Deployed::Ambiguous(tables) => {
                row.reason = Some(format!(
                    "{} tables of the export share its name",
                    tables.len()
                ));
            }
            Deployed::Unavailable(_) => {
                return Err(CliError::new(
                    ErrorKind::BadSchemaFile,
                    "the snapshot file could not be read",
                ))
            }
        }
        report.tables.push(row);
    }
    Ok(report)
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
    /// Present when a project is given.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deployed: Option<DeployedReport>,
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
    let deployed = match &args.project {
        Some(from) => Some(compare_deployed(&args.path, from)?),
        None => None,
    };
    let mut gates: Vec<GateResult> = args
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
    if let (Some(from), Some(found)) = (&args.project, &deployed) {
        if from.fail_on_drift {
            let what = "deployed table(s) differ from the project";
            gates.push(count_gate("drift", found.differing, what));
        }
        if from.fail_on_missing {
            let what = "table(s) of the project are not in the export";
            gates.push(count_gate("missing", found.missing, what));
        }
    }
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
            deployed,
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

/// `types`, `check` with declarations or gates, `query-cost` and `snapshot-check`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TypeTool {
    Types(TypesArgs),
    Check(CheckArgs),
    /// [`crate::query_cost`].
    QueryCost(crate::QueryCostArgs),
    SnapshotCheck(SnapshotCheckArgs),
}

impl TypeTool {
    pub(crate) fn run(&self, pretty: bool) -> Output {
        match self {
            TypeTool::Types(args) => gated(query_types(args), |r| &r.gates, pretty),
            TypeTool::Check(args) => gated(check_query(args), |r| &r.gates, pretty),
            TypeTool::QueryCost(args) => gated(crate::query_cost(args), |r| &r.gates, pretty),
            TypeTool::SnapshotCheck(args) => gated(snapshot_check(args), |r| &r.gates, pretty),
        }
    }
}
