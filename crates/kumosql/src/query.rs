//! A short, typed path through KumoSQL's analysis engines for one query at a time.
//!
//! [`Kumo`] holds caller-supplied schema context. [`Kumo::query`] parses and traces one SQL or
//! Dataform SQLX query once; each [`Query`] method computes its analysis on first use and keeps
//! it, so repeated calls on the same query reuse the work. A new query (or a new [`Kumo`]) starts
//! with empty caches, so it can never see another query's results.
//!
//! ```
//! use kumosql::Kumo;
//!
//! let kumo = Kumo::new();
//! let query = kumo.query("SELECT id, amount * 2 AS doubled FROM shop.orders WHERE amount > 0")?;
//! assert_eq!(query.tables(), ["shop.orders"]);
//! assert_eq!(query.column_names(), ["id", "doubled"]);
//! assert!(query.checks().findings.is_empty());
//!
//! // Rewrites are verified. Only an admitted result replaces the input.
//! let optimized = query.optimize();
//! assert!(!optimized.changed() || optimized.admission.permitted);
//! # Ok::<(), kumosql::QueryError>(())
//! ```
//!
//! Everything runs in the calling process: no warehouse, network, files or JavaScript. Errors
//! never quote the query or the schema text.

use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::sync::{Arc, OnceLock};

use kumosql_pipeline::{ColumnRef, DraftTrace, Pipeline, SchemaField, SchemaFile, Transform};
use kumosql_prover::admission::Admission;
use kumosql_prover::{check_query_ties, TieReport};
use kumosql_rewrite::{apply_rules, canonical_rule_order, Verification, VerificationStatus};
use kumosql_sql::{mask_sqlx, parse_query, restore_sqlx, split_sqlx_sections, sqlx, tokenize};
use kumosql_types::{
    infer_ast, run_static_checks_ast, CatalogColumn, GType, StaticCheckContext, StaticCheckResult,
    TypeCatalog, TypeInferenceResult,
};

// ------------------------------------------------------------------------------------ errors

/// Why a query or schema could not be used. The messages never include the input text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum QueryError {
    /// The text is not one parseable SQL or SQLX query.
    InvalidQuery,
    /// The schema text is not a nested JSON schema, `CREATE TABLE` DDL or a column snapshot.
    InvalidSchema,
    /// Tracing the query exceeded the lineage time limit.
    TimedOut,
    /// The operation does not support this SQLX (for example formatting a computed
    /// interpolation). The other analyses of the query remain available.
    UnsupportedSqlx,
}

impl fmt::Display for QueryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            QueryError::InvalidQuery => "expected one parseable SQL or SQLX query",
            QueryError::InvalidSchema => "the schema text could not be read",
            QueryError::TimedOut => "tracing the query took longer than the time limit",
            QueryError::UnsupportedSqlx => {
                "this operation supports only literal SQLX ref and resolve calls"
            }
        })
    }
}

impl std::error::Error for QueryError {}

// ------------------------------------------------------------------------------------ context

/// Schema context shared by every query of one [`Kumo`]. Immutable once built.
#[derive(Debug, Default)]
struct Context {
    schema: SchemaFile,
    pipeline: Pipeline,
    catalog: TypeCatalog,
    tables: std::collections::BTreeMap<String, Vec<String>>,
}

impl Context {
    fn new(schema: SchemaFile) -> Self {
        let pipeline = if schema.is_empty() {
            Pipeline::default()
        } else {
            Pipeline::from_queries(
                Vec::<(String, String)>::new(),
                Some(schema.to_source_schema()),
            )
        };
        let mut catalog = TypeCatalog::new();
        let mut tables = std::collections::BTreeMap::new();
        for (name, fields) in &schema.tables {
            catalog.add_table_columns(
                name,
                fields
                    .iter()
                    .map(|f| CatalogColumn {
                        name: f.name.clone(),
                        ty: field_type(f),
                        nullable: field_nullable(f),
                    })
                    .collect(),
            );
            tables.insert(
                name.clone(),
                fields.iter().map(|f| f.name.clone()).collect(),
            );
        }
        Context {
            schema,
            pipeline,
            catalog,
            tables,
        }
    }
}

/// The GoogleSQL type of a schema field: records become structs and repeated fields arrays.
/// `None` (unknown) when any part of it is not written.
fn field_type(field: &SchemaField) -> Option<GType> {
    GType::parse(&field_type_text(field)?)
}

fn field_type_text(field: &SchemaField) -> Option<String> {
    let written = field.field_type.as_deref()?.trim();
    let upper = written.to_ascii_uppercase();
    let base = if !field.fields.is_empty() && (upper == "RECORD" || upper == "STRUCT") {
        let members = field
            .fields
            .iter()
            .map(|f| Some(format!("`{}` {}", f.name, field_type_text(f)?)))
            .collect::<Option<Vec<_>>>()?;
        format!("STRUCT<{}>", members.join(", "))
    } else {
        written.to_owned()
    };
    let repeated = field
        .mode
        .as_deref()
        .is_some_and(|m| m.eq_ignore_ascii_case("repeated"));
    Some(if repeated && !upper.starts_with("ARRAY") {
        format!("ARRAY<{base}>")
    } else {
        base
    })
}

fn field_nullable(field: &SchemaField) -> Option<bool> {
    match field
        .mode
        .as_deref()
        .map(str::to_ascii_uppercase)
        .as_deref()
    {
        Some("REQUIRED") => Some(false),
        Some("NULLABLE") => Some(true),
        _ => None,
    }
}

// ------------------------------------------------------------------------------------ Kumo

/// The entry point: optional schema context plus constructors for [`Query`].
///
/// Cloning is cheap and shares the context. Queries keep the context they were created with, so
/// replacing the schema ([`Kumo::with_schema`]) never changes an existing query's results.
#[derive(Debug, Clone, Default)]
pub struct Kumo {
    context: Arc<Context>,
}

impl Kumo {
    /// Start an empty in-memory SQL or Dataform project with its own analysis cache.
    /// Supply project schemas on the returned session before taking a snapshot.
    pub fn project() -> kumosql_pipeline::ProjectSession {
        kumosql_pipeline::ProjectSession::new()
    }

    /// No schema context: `SELECT *` over an unknown table stays a reported gap and column
    /// types stay unknown unless the query fixes them.
    pub fn new() -> Self {
        Kumo::default()
    }

    /// The same analyses with the tables and columns of `schema`, which expand `SELECT *`, type
    /// columns and feed the static checks. The schema is only read; nothing is fetched.
    pub fn with_schema(self, schema: SchemaFile) -> Self {
        Kumo {
            context: Arc::new(Context::new(schema)),
        }
    }

    /// [`Kumo::with_schema`] from schema text: a nested JSON object of tables
    /// (`{"d.t": [{"name": "id", "type": "INT64"}]}`), `CREATE TABLE` DDL, or an
    /// `INFORMATION_SCHEMA.COLUMNS` snapshot.
    pub fn with_schema_text(self, text: &str) -> Result<Self, QueryError> {
        let schema = SchemaFile::parse(text, "schema").map_err(|_| QueryError::InvalidSchema)?;
        Ok(self.with_schema(schema))
    }

    /// The schema context in use.
    pub fn schema(&self) -> &SchemaFile {
        &self.context.schema
    }

    /// Parse and trace one SQL or SQLX query. Fails for anything but exactly one query.
    pub fn query(&self, text: impl Into<String>) -> Result<Query, QueryError> {
        Query::new(Arc::clone(&self.context), text.into())
    }

    /// Every analysis of one query at once.
    pub fn analyze(&self, text: impl Into<String>) -> Result<Report, QueryError> {
        Ok(self.query(text)?.report())
    }
}

// ------------------------------------------------------------------------------------ Query

/// One output column and the source columns it is computed from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputColumn {
    pub name: String,
    pub sources: BTreeSet<ColumnRef>,
    pub transform: Transform,
    /// Why the lineage of this column is not known, when it is not.
    pub unknown: Option<String>,
}

/// A table the query reads.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TableRef {
    /// The known table key, or the name as spelled for a table outside the schema context.
    pub name: String,
    /// The schema context (or a literal SQLX reference) identified the table.
    pub resolved: bool,
}

/// Column-level lineage of the query, with what could not be traced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lineage {
    pub tables: Vec<TableRef>,
    pub columns: Vec<OutputColumn>,
    /// Source columns that decide which rows are returned (filters, joins, grouping).
    pub conditions: BTreeSet<ColumnRef>,
    /// The output has columns nobody knows, for example `SELECT *` over a table missing from
    /// the schema context.
    pub opaque: Option<String>,
    /// Tables a `*` could not be expanded over.
    pub star_tables: BTreeSet<String>,
    /// Column references that matched no known column.
    pub unresolved: BTreeSet<String>,
}

/// The query as formatted, with SQLX blocks and interpolations kept as written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Formatted {
    pub sql: String,
    pub changed: bool,
}

/// Static checks and tie (non-determinism) analysis.
#[derive(Debug, Clone)]
pub struct Checks {
    pub findings: Vec<kumosql_types::StaticFinding>,
    /// What the checks could not decide.
    pub gaps: Vec<(String, String)>,
    pub ties: TieReport,
}

/// One verified rewrite step.
#[derive(Debug, Clone)]
pub struct OptimizationStep {
    pub rule: String,
    pub changes: usize,
    pub verification: Verification,
}

/// The outcome of verified optimization. [`Optimization::sql`] is the input unless the whole
/// change is admitted: an unproven, conditional or scoped rewrite is reported, never applied.
#[derive(Debug, Clone)]
pub struct Optimization {
    /// The admitted output, or the input unchanged.
    pub sql: String,
    pub status: VerificationStatus,
    /// The single decision whether the change may replace the input, with its reasons.
    pub admission: Admission,
    /// The end-to-end verification: reason, details and per-check records.
    pub verification: Verification,
    pub steps: Vec<OptimizationStep>,
    changed: bool,
}

impl Optimization {
    /// An admitted rewrite differs from the input.
    pub fn changed(&self) -> bool {
        self.changed
    }

    /// Some rule proposed a change that was not admitted (and therefore not applied).
    pub fn refused(&self) -> bool {
        !self.admission.permitted
    }
}

/// One `${...}` interpolation of a SQLX query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Interpolation {
    /// As written, for example `${ref("orders")}`.
    pub text: String,
    /// A literal `ref`/`resolve` call that names a table. Anything else is opaque: KumoSQL does
    /// not run JavaScript, so its value stays unknown.
    pub relation: bool,
}

/// Every analysis of one query (see [`Kumo::analyze`]).
#[derive(Debug, Clone)]
pub struct Report {
    pub sqlx: bool,
    pub interpolations: Vec<Interpolation>,
    pub lineage: Lineage,
    pub checks: Checks,
    pub types: TypeInferenceResult,
    pub format: Result<Formatted, QueryError>,
    pub optimization: Optimization,
}

/// One parsed and traced query. Analyses are computed on first use and cached in the value.
///
/// A `Query` owns its text and the schema context it was created with. It is `Send + Sync`;
/// the caches are filled at most once.
#[derive(Debug)]
pub struct Query {
    context: Arc<Context>,
    text: String,
    trace: DraftTrace,
    lineage: Lineage,
    interpolations: Vec<Interpolation>,
    checks: OnceLock<Checks>,
    types: OnceLock<TypeInferenceResult>,
    format: OnceLock<Result<Formatted, QueryError>>,
    optimization: OnceLock<Optimization>,
}

impl Query {
    fn new(context: Arc<Context>, text: String) -> Result<Self, QueryError> {
        let interpolations = interpolations(&text)?;
        // Parser and trace errors can quote the input: keep only their kind.
        let trace = context.pipeline.trace_sql(&text).map_err(|e| match e {
            kumosql_pipeline::PipelineError::Invalid(m) if m.contains("time limit") => {
                QueryError::TimedOut
            }
            _ => QueryError::InvalidQuery,
        })?;
        let traced = &trace.traced;
        let lineage = Lineage {
            tables: traced
                .tables
                .iter()
                .map(|t| TableRef {
                    name: t.key.clone(),
                    resolved: t.resolved,
                })
                .collect(),
            columns: traced
                .columns
                .iter()
                .map(|c| OutputColumn {
                    name: c.name.clone(),
                    sources: c.sources.clone(),
                    transform: c.transform,
                    unknown: c.unknown.clone(),
                })
                .collect(),
            conditions: traced.conditions.clone(),
            opaque: traced.opaque.clone(),
            star_tables: traced.star_tables.clone(),
            unresolved: traced.unresolved.clone(),
        };
        Ok(Query {
            context,
            text,
            trace,
            lineage,
            interpolations,
            checks: OnceLock::new(),
            types: OnceLock::new(),
            format: OnceLock::new(),
            optimization: OnceLock::new(),
        })
    }

    /// The query as given.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// The input is Dataform SQLX.
    pub fn is_sqlx(&self) -> bool {
        kumosql_sql::looks_like_sqlx(&self.text)
    }

    /// The parsed query (the SQLX body with literal references resolved and other
    /// interpolations kept as opaque names). Parsed once, shared by every analysis.
    pub fn ast(&self) -> &kumosql_sql::ast::Query {
        &self.trace.query
    }

    /// The SQLX interpolations, empty for plain SQL.
    pub fn interpolations(&self) -> &[Interpolation] {
        &self.interpolations
    }

    /// SQLX interpolations whose value is not known without running Dataform.
    pub fn unresolved_sqlx(&self) -> Vec<&str> {
        self.interpolations
            .iter()
            .filter(|i| !i.relation)
            .map(|i| i.text.as_str())
            .collect()
    }

    /// The tables read, deduplicated, in order of first use.
    pub fn tables(&self) -> Vec<&str> {
        let mut seen = BTreeSet::new();
        self.lineage
            .tables
            .iter()
            .filter(|t| seen.insert(t.name.as_str()))
            .map(|t| t.name.as_str())
            .collect()
    }

    /// The output column names, in order.
    pub fn column_names(&self) -> Vec<&str> {
        self.lineage
            .columns
            .iter()
            .map(|c| c.name.as_str())
            .collect()
    }

    /// The output columns with their sources.
    pub fn columns(&self) -> &[OutputColumn] {
        &self.lineage.columns
    }

    /// Column-level lineage, including gaps (`opaque`, `star_tables`, `unresolved`).
    pub fn lineage(&self) -> &Lineage {
        &self.lineage
    }

    /// Static checks against the schema context, and tie analysis.
    pub fn checks(&self) -> &Checks {
        self.checks.get_or_init(|| {
            let mut ctx = StaticCheckContext::new();
            ctx.tables = self.context.tables.clone();
            let result: StaticCheckResult = run_static_checks_ast(self.ast(), &ctx);
            Checks {
                findings: result.findings,
                gaps: result.gaps,
                ties: check_query_ties(self.ast(), &HashMap::new()),
            }
        })
    }

    /// Apply selected SQLFluff codes to this query using its schema. Empty selects all.
    pub fn fix(
        &self,
        rules: &[&str],
        unique_keys: &kumosql_rewrite::UniqueKeys,
    ) -> Result<kumosql_rewrite::FixOutput, kumosql_rewrite::FixError> {
        kumosql_rewrite::fix_sql(&self.text, rules, &self.context.catalog, unique_keys)
    }

    /// Conservative type inference against the schema context: output column types, certain
    /// findings, and named unknowns where the inputs do not fix a type.
    pub fn types(&self) -> &TypeInferenceResult {
        self.types
            .get_or_init(|| infer_ast(self.ast(), &self.context.catalog))
    }

    /// The query formatted. SQLX blocks are kept verbatim and each literal interpolation is
    /// restored exactly once; a computed interpolation is [`QueryError::UnsupportedSqlx`].
    pub fn format(&self) -> Result<&Formatted, QueryError> {
        self.format
            .get_or_init(|| format(&self.text))
            .as_ref()
            .map_err(|e| *e)
    }

    /// Apply KumoSQL's registered rewrite rules (in canonical order, without layout formatting),
    /// verifying every step and the end-to-end change with the equivalence prover. The output
    /// replaces the input only when admitted.
    pub fn optimize(&self) -> &Optimization {
        self.optimization.get_or_init(|| optimize(&self.text))
    }

    /// Every analysis, from the caches where already computed.
    pub fn report(&self) -> Report {
        Report {
            sqlx: self.is_sqlx(),
            interpolations: self.interpolations.clone(),
            lineage: self.lineage.clone(),
            checks: self.checks().clone(),
            types: self.types().clone(),
            format: self.format().cloned(),
            optimization: self.optimize().clone(),
        }
    }
}

fn interpolations(text: &str) -> Result<Vec<Interpolation>, QueryError> {
    if !kumosql_sql::looks_like_sqlx(text) {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for part in split_sqlx_sections(text).map_err(|_| QueryError::InvalidQuery)? {
        if part.is_block() {
            continue;
        }
        let masked = mask_sqlx(&part.text).map_err(|_| QueryError::InvalidQuery)?;
        out.extend(masked.restorations.into_iter().map(|r| Interpolation {
            relation: sqlx::is_relation_reference(&r.original),
            text: r.original,
        }));
    }
    Ok(out)
}

fn format(text: &str) -> Result<Formatted, QueryError> {
    let invalid = |_| QueryError::InvalidQuery;
    let mut out = String::new();
    let mut found = false;
    for part in split_sqlx_sections(text).map_err(invalid)? {
        if part.is_block() {
            out.push_str(&part.text);
            continue;
        }
        let masked = mask_sqlx(&part.text).map_err(invalid)?;
        if tokenize(&masked.masked).map_err(invalid)?.is_empty() {
            out.push_str(&part.text);
            continue;
        }
        if found {
            return Err(QueryError::InvalidQuery);
        }
        if masked
            .restorations
            .iter()
            .any(|r| !sqlx::is_relation_reference(&r.original))
        {
            return Err(QueryError::UnsupportedSqlx);
        }
        parse_query(&masked.masked).map_err(invalid)?;
        let formatted =
            kumosql_sql::format_sql(&masked.masked, &Default::default()).map_err(invalid)?;
        let restored = restore_sqlx(&masked, &formatted).map_err(invalid)?;
        out.push_str(&sqlx::with_preserved_whitespace(&part.text, &restored));
        found = true;
    }
    if !found {
        return Err(QueryError::InvalidQuery);
    }
    Ok(Formatted {
        changed: out != text,
        sql: out,
    })
}

fn optimize(text: &str) -> Optimization {
    let unchanged = |verification: Verification| Optimization {
        sql: text.to_owned(),
        status: verification.status,
        admission: verification.admission.clone(),
        verification,
        steps: Vec::new(),
        changed: false,
    };
    // Layout belongs to `format`; optimization reports semantic rewrites only.
    let mut rules = canonical_rule_order();
    rules.retain(|r| r != "format_sql");
    let Ok(result) = apply_rules(&rules, text) else {
        // The registered rule order always resolves; refuse rather than guess if it does not.
        return unchanged(Verification::new(
            VerificationStatus::Failed,
            "a registered rewrite rule is missing",
        ));
    };
    let admitted = result.success();
    let steps = result
        .steps
        .into_iter()
        .map(|s| OptimizationStep {
            rule: s.rule,
            changes: s.changes,
            verification: s.verification,
        })
        .collect();
    let verification = result.verification;
    let sql = if admitted {
        result.sql
    } else {
        text.to_owned()
    };
    Optimization {
        changed: sql != text,
        sql,
        status: verification.status,
        admission: if admitted {
            verification.admission.clone()
        } else if verification.admission.permitted {
            // A rule failed although the end-to-end check passed: still not applied.
            Admission::refuse(kumosql_prover::admission::AdmissionReason::new(
                kumosql_prover::admission::AdmissionCode::Refused,
                "a rewrite rule did not complete",
            ))
        } else {
            verification.admission.clone()
        },
        verification,
        steps,
    }
}
