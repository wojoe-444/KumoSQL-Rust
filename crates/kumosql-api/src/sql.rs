//! Inline query inputs and report projections shared by the binary and language bindings.

use std::borrow::Cow;
use std::collections::BTreeSet;

use kumosql_pipeline::{templates, ColumnRef, Pipeline, SchemaFile, Target, Transform};
use kumosql_prover::{
    containment::check_containment_with_ties, smt::SAME_TIE_BREAKING_ASSUMPTION,
    ContainmentSemantics, ContainmentStatus, EquivalenceStatus, TieReport,
};
use kumosql_rewrite::{apply_rules_incremental, canonical_rule_order, VerificationStatus};
use kumosql_sql::{mask_sqlx, parse_query, split_sqlx_sections, sqlx, tokenize, SqlError};
use kumosql_types::StaticCheckResult;
use serde::Serialize;

use crate::{CliError, Command, Envelope, ErrorKind};

// Parser errors can include excerpts. Never forward one to the error document or stderr.
pub(crate) const NOT_A_QUERY: &str = "expected one parseable SQL or SQLX query";

fn invalid_query() -> CliError {
    CliError::new(ErrorKind::BadInput, NOT_A_QUERY)
}

/// The error for `source`, the text the caller gave, which is not one query: with the line and
/// column where the parser stopped, when it did.
pub(crate) fn unparsed(source: &str) -> CliError {
    match syntax_error(source) {
        Some(place) => CliError::new(ErrorKind::BadInput, format!("{NOT_A_QUERY}: {place}")),
        None => invalid_query(),
    }
}

/// What the parser expected in `source` and where, or `None` when `source` is one query.
pub(crate) fn syntax_error(source: &str) -> Option<String> {
    let source = source.strip_prefix('\u{feff}').unwrap_or(source);
    parse_query(source).err().as_ref().and_then(error_place)
}

/// The line of `source` that keeps it from being one query, in a file that may hold SQLX blocks.
pub(crate) fn syntax_error_line(source: &str) -> Option<usize> {
    let masked = mask_sqlx(source).ok()?.masked;
    match parse_query(&masked).err()? {
        SqlError::Lex { line, .. } | SqlError::Parse { line, .. } => Some(line),
        _ => None,
    }
}

/// What the parser expected and where. The word it found instead is part of the SQL, so it is
/// left out.
pub(crate) fn error_place(error: &SqlError) -> Option<String> {
    match error {
        SqlError::Lex {
            message,
            line,
            column,
            ..
        }
        | SqlError::Parse {
            message,
            line,
            column,
            ..
        } => {
            let expected = message
                .split_once(", found ")
                .map_or(message.as_str(), |(e, _)| e);
            Some(format!("{expected} at line {line}, column {column}"))
        }
        _ => None,
    }
}

/// The query body only. A standalone draft has no project prefixes or self target.
/// Do not silently pick a branch of an incremental model or evaluate JavaScript.
pub(crate) fn query_body(sql: &str) -> Result<Cow<'_, str>, CliError> {
    if !kumosql_sql::looks_like_sqlx(sql) {
        return Ok(Cow::Borrowed(sql));
    }
    let body = split_sqlx_sections(sql)
        .map_err(|_| unparsed(sql))?
        .into_iter()
        .filter(|part| !part.is_block())
        .map(|part| part.text)
        .collect::<Vec<_>>()
        .join("\n");
    let masked = mask_sqlx(&body).map_err(|_| unparsed(sql))?;
    // A reference inside a string or a larger identifier is not a standalone relation.
    let words: BTreeSet<_> = tokenize(&masked.masked)
        .map_err(|_| unparsed(sql))?
        .into_iter()
        .filter(|t| t.is_word())
        .map(|t| t.text)
        .collect();
    if masked
        .restorations
        .iter()
        .any(|r| !sqlx::is_relation_reference(&r.original) || !words.contains(&r.token))
        || masked.refs.iter().any(|r| r.nested || r.target().is_none())
        || masked.refs.len() != masked.restorations.len()
    {
        return Err(CliError::new(
            ErrorKind::BadInput,
            "standalone queries require literal SQLX ref or resolve calls",
        ));
    }
    let rendered = templates::render(
        &body,
        &templates::RefResolver::default(),
        &Target::new("", "", ""),
        false,
    );
    if !rendered.problems.is_empty()
        || rendered.has_incremental
        || !mask_sqlx(&rendered.sql)
            .map_err(|_| unparsed(sql))?
            .restorations
            .is_empty()
    {
        return Err(unparsed(sql));
    }
    Ok(Cow::Owned(rendered.sql))
}

#[derive(Debug, Serialize)]
pub struct FormatOutput {
    pub sql: String,
    pub changed: bool,
    /// Statements that the formatter could not parse and left as written.
    #[serde(skip_serializing_if = "is_zero")]
    pub unparsed_statements: usize,
    /// What was read from the `.sqlfluff` file given, and what of it could not be honored.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sqlfluff: Option<crate::SqlfluffReport>,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

/// The ordered column lists of a schema file as a type catalog.
pub(crate) fn catalog_from_schema(
    schema: Option<&kumosql_pipeline::SchemaFile>,
) -> kumosql_types::TypeCatalog {
    let mut catalog = kumosql_types::TypeCatalog::new();
    if let Some(schema) = schema {
        for (table, fields) in &schema.tables {
            catalog.add_table(
                table,
                fields.iter().map(|f| (f.name.clone(), None)).collect(),
            );
        }
    }
    catalog
}

/// The complete tables and column types of a schema file as prover table schemas.
/// Preserves unknown types; repeated fields become `ARRAY<T>`.
pub(crate) fn tables_from_schema(
    schema: Option<&kumosql_pipeline::SchemaFile>,
) -> std::collections::BTreeMap<String, kumosql_prover::TableSchema> {
    let mut tables = std::collections::BTreeMap::new();
    if let Some(catalog) = schema {
        for (name, fields) in &catalog.complete().tables {
            let types = fields.iter().filter_map(|f| {
                let t = f.field_type.as_ref()?;
                let t = if f.is_repeated() {
                    format!("ARRAY<{t}>")
                } else {
                    t.clone()
                };
                Some((&f.name, t))
            });
            tables.insert(
                name.clone(),
                kumosql_prover::TableSchema::new(fields.iter().map(|f| &f.name)).with_types(types),
            );
        }
    }
    tables
}

/// The complete tables and column types of a schema file as a prover schema.
pub(crate) fn prover_schema_from_schema(
    schema: Option<&kumosql_pipeline::SchemaFile>,
) -> kumosql_prover::ProverSchema {
    let mut out = kumosql_prover::ProverSchema::new();
    for (name, table) in tables_from_schema(schema) {
        out.add_table(&name, table);
    }
    out
}

/// Fix SQLFluff diagnostics using the ordered fields from a local schema.
pub fn fix_sql(
    sql: &str,
    rules: &[String],
    schema: Option<&kumosql_pipeline::SchemaFile>,
    unique_keys: &kumosql_rewrite::UniqueKeys,
) -> Result<Envelope<kumosql_rewrite::FixOutput>, CliError> {
    let catalog = catalog_from_schema(schema);
    let rules = rules.iter().map(String::as_str).collect::<Vec<_>>();
    let result =
        kumosql_rewrite::fix_sql(sql, &rules, &catalog, unique_keys).map_err(|err| match err {
            kumosql_rewrite::FixError::UnknownRule => {
                CliError::new(ErrorKind::BadArguments, "unknown SQLFluff rule")
            }
            kumosql_rewrite::FixError::InvalidQuery => unparsed(sql),
        })?;
    Ok(Envelope::new(Command::Fix, result))
}

/// Format SQL or SQLX text, retaining SQLX blocks and every interpolation verbatim.
pub fn format_sql(sql: &str) -> Result<Envelope<FormatOutput>, CliError> {
    format_sql_with(sql, None)
}

/// [`format_sql`] in the style of a `.sqlfluff` file.
pub fn format_sql_with(
    sql: &str,
    sqlfluff: Option<&std::path::Path>,
) -> Result<Envelope<FormatOutput>, CliError> {
    if sql.trim().is_empty() {
        return Err(invalid_query());
    }
    let (bom, body) = match sql.strip_prefix('\u{feff}') {
        Some(rest) => (true, rest),
        None => (false, sql),
    };
    let crlf = if body.contains('\r') {
        let rest = body.replace("\r\n", "");
        !rest.contains('\r') && !rest.contains('\n')
    } else {
        false
    };
    let lf = body.replace("\r\n", "\n").replace('\r', "\n");
    let (style, sqlfluff) = match sqlfluff {
        Some(path) => {
            let (style, report) = crate::format_files::style_of(path)?;
            (style, Some(report))
        }
        None => Default::default(),
    };
    if sqlfluff.is_some() && style.rules.is_empty() {
        // the file turns every rule off
        let report = FormatOutput {
            sql: sql.to_string(),
            changed: false,
            unparsed_statements: 0,
            sqlfluff,
        };
        return Ok(Envelope::new(Command::Format, report));
    }
    let outcome = kumosql_sql::formatting::format_with_diagnostics(&lf, &style);
    if outcome
        .diagnostics
        .iter()
        .any(|d| d.code != "statements_not_formatted")
    {
        return Err(unparsed(sql));
    }
    if !crate::format_files::template_spans_match(&lf, &outcome.sql, false) {
        return Err(invalid_query());
    }
    let mut out = if crlf {
        outcome.sql.replace('\n', "\r\n")
    } else {
        outcome.sql
    };
    if bom {
        out.insert(0, '\u{feff}');
    }
    Ok(Envelope::new(
        Command::Format,
        FormatOutput {
            changed: out != sql,
            sql: out,
            unparsed_statements: outcome.kept_statements,
            sqlfluff,
        },
    ))
}

#[derive(Debug, Serialize)]
pub struct RewriteOutput {
    pub sql: String,
    pub changed: bool,
    pub status: VerificationStatus,
    pub admission: kumosql_prover::admission::AdmissionSummary,
    pub rules: Vec<String>,
    /// The rules whose step was kept and changed the text, in the order they were applied. Each
    /// kept step was proven equivalent to the one before it.
    pub applied_rules: Vec<String>,
    /// The rules whose step was not kept, each with why. The rest of the rules continued from the
    /// last proven text, so a skipped rule never costs the proven ones.
    pub skipped_rules: Vec<kumosql_rewrite::SkippedRule>,
    /// What the kept steps rest on beyond the schema (declared keys, contract facts). Empty for
    /// an unconditional proof.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub assumptions: Vec<String>,
    /// For an `unproven` result: why, where, and what would settle it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unknown_reason: Option<kumosql_prover::VerdictReason>,
    /// A rewrite that was found but is **not** proven and admitted. `sql` above never holds it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unadmitted: Option<UnadmittedOutput>,
}

/// [`kumosql_rewrite::UnadmittedRewrite`] with the queries to check it with. Nothing is run.
#[derive(Debug, Serialize)]
pub struct UnadmittedOutput {
    #[serde(flatten)]
    pub rewrite: kumosql_rewrite::UnadmittedRewrite,
    /// Returns no rows when `sql` returns the same rows as the input, on the data it is run on.
    /// Absent when SQLX cannot be rendered to a standalone query.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check_sql: Option<String>,
    /// Each counts the groups of rows that tie on one window ordering of the input
    /// (`tied_groups`, 0 when that window has no choice to make).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tie_check_sql: Vec<String>,
}

/// Apply a sequence of registered rules. Only return a changed query when verification passed.
pub fn rewrite(sql: &str, rules: &[String]) -> Result<Envelope<RewriteOutput>, CliError> {
    rewrite_with_inputs(sql, rules, None, None, None, Default::default())
}

/// [`rewrite`] with the inputs an `unknown_reason` asks for: a table schema file, table facts
/// (`{table: {unique_keys, not_null, functional_dependencies}}`, as `ties --facts`) and a contract
/// manifest or saved facts report (as `prove --contracts`). Declared facts and contracts are the
/// caller's statement that the data satisfies them, so supplying either authorizes the proofs that
/// rest on them; the premises are listed in `assumptions`. [`crate::Request::Rewrite`] also takes
/// the assumption categories of `--admit`.
pub fn rewrite_with(
    sql: &str,
    rules: &[String],
    schema: Option<&std::path::Path>,
    facts: Option<&crate::JsonInput>,
    contracts: Option<&std::path::Path>,
) -> Result<Envelope<RewriteOutput>, CliError> {
    rewrite_with_inputs(
        sql,
        rules,
        crate::load_schema(schema)?.as_ref(),
        facts,
        contracts,
        Default::default(),
    )
}

/// What the caller of `rewrite` authorizes beyond the facts it declares.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct RewriteAuthority {
    /// `--admit`.
    pub(crate) admit: crate::CategorySet,
    /// `--same-tie-breaking`.
    pub(crate) same_tie_breaking: bool,
    /// `--congruence`.
    pub(crate) congruence: bool,
}

pub(crate) fn rewrite_with_inputs(
    sql: &str,
    rules: &[String],
    schema: Option<&kumosql_pipeline::SchemaFile>,
    facts: Option<&crate::JsonInput>,
    contracts: Option<&std::path::Path>,
    authority: RewriteAuthority,
) -> Result<Envelope<RewriteOutput>, CliError> {
    parse_query(&query_body(sql)?).map_err(|_| unparsed(sql))?;
    let table_facts = crate::parity_core::parse_table_facts(facts)?;
    let contract_set = contracts.map(crate::proofs::load_contracts).transpose()?;
    let mut prover_schema = crate::parity_core::build_prover_schema(schema, &table_facts);
    crate::proof_project::add_tables(&mut prover_schema, schema)?;
    if let Some(set) = &contract_set {
        crate::proofs::apply_contracts(set, &mut prover_schema);
    }
    let (mut policy, admit_execution) = crate::edit_policy(authority.admit);
    policy.authorized_facts |=
        facts.is_some() || contracts.is_some() || crate::proof_project::given();
    let options = kumosql_rewrite::IncrementalOptions {
        prove: kumosql_prover::ProveOptions::for_caller(
            (!prover_schema.is_empty()).then_some(prover_schema),
            authority.same_tie_breaking,
            kumosql_prover::SearchConfig::default(),
        ),
        policy,
        admit_execution,
        congruence: authority.congruence,
    };
    let rules = if rules.is_empty() {
        canonical_rule_order()
    } else {
        rules.to_vec()
    };
    let result = apply_rules_incremental(&rules, sql, &options)
        .map_err(|_| CliError::new(ErrorKind::BadArguments, "unknown rewrite rule"))?;
    let applied_rules = result.applied_rules();
    let verification = result.verification();
    let (status, admission, unknown_reason) = (
        verification.status,
        verification.admission.summary(),
        verification.unknown_reason.clone(),
    );
    let used: Vec<String> = result
        .pipeline
        .steps
        .iter()
        .flat_map(|s| &s.verification.checks)
        .filter(|c| c.kind == "equivalence_proof")
        .filter_map(|c| c.evidence.get("assumptions")?.as_array())
        .flatten()
        .filter_map(|a| a.as_str().map(str::to_owned))
        .collect();
    let mut assumptions = Vec::new();
    for text in used {
        if !assumptions.contains(&text) {
            assumptions.push(text);
        }
    }
    let skipped_rules = result.skipped.clone();
    let output = if result.success() {
        result.pipeline.sql
    } else {
        sql.to_owned()
    };
    let unadmitted = kumosql_rewrite::unadmitted_rewrite(&rules, sql, &output, &options)
        .map_err(|_| CliError::new(ErrorKind::BadArguments, "unknown rewrite rule"))?
        .map(|rewrite| UnadmittedOutput {
            check_sql: comparison_check(sql, &rewrite.sql),
            tie_check_sql: tie_checks(sql),
            rewrite,
        });
    Ok(Envelope::new(
        Command::Rewrite,
        RewriteOutput {
            changed: output != sql,
            sql: output,
            status,
            admission,
            unknown_reason,
            rules,
            applied_rules,
            skipped_rules,
            assumptions,
            unadmitted,
        },
    ))
}

/// A read-only query that returns no rows when `candidate` returns the same rows as `original`.
/// `None` when SQLX cannot be rendered to a standalone query.
fn comparison_check(original: &str, candidate: &str) -> Option<String> {
    let (left, right) = (query_body(original).ok()?, query_body(candidate).ok()?);
    let verifier = kumosql_prover::build_bag_verifier_sql(&left, &right)?;
    Some(format!(
        "SELECT *\nFROM (\n{verifier}\n) AS comparison\nWHERE NOT equivalent"
    ))
}

/// For each window of the input whose result depends on tied rows: a query counting the tied
/// groups.
fn tie_checks(sql: &str) -> Vec<String> {
    query_body(sql)
        .ok()
        .and_then(|sql| parse_query(&sql).ok())
        .map(|query| kumosql_prover::tie_check_sql(&query))
        .unwrap_or_default()
}

#[derive(Debug, Serialize)]
pub struct CheckOutput {
    #[serde(flatten)]
    pub checks: StaticCheckResult,
    /// What is right only when it is meant: a ratio averaged or summed again, and a date taken in
    /// the default time zone.
    pub cautions: Vec<kumosql_types::StaticFinding>,
    /// Ratios averaged or summed at the grain they were computed at.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    /// The unique keys that the check of joins relied on, with who states each.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub assumptions: Vec<String>,
    pub ties: TieReport,
    /// Present when the caller declared tables or functions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub types: Option<crate::QueryTypes>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub gates: Vec<kumosql_analysis::baseline::GateResult>,
}

/// Static checks and tie analysis without a catalog or warehouse. [`crate::check_query`] also
/// takes a schema.
pub fn check(sql: &str) -> Result<Envelope<CheckOutput>, CliError> {
    crate::check_query(&crate::CheckArgs {
        sql: sql.into(),
        sources: Default::default(),
        facts: None,
        contracts: None,
        fail_on_findings: false,
        fail_on_ties: false,
        fail_on_cautions: false,
    })
}

#[derive(Debug, Serialize)]
pub struct LineageColumn {
    pub name: String,
    pub sources: BTreeSet<ColumnRef>,
    pub transform: Transform,
    pub unknown: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct LineageOutput {
    pub tables: BTreeSet<String>,
    pub columns: Vec<LineageColumn>,
    pub conditions: BTreeSet<ColumnRef>,
    pub opaque: Option<String>,
    pub unresolved: BTreeSet<String>,
}

/// Trace the query without registering a model. Keep gaps such as unexpandable stars.
pub fn lineage(sql: &str) -> Result<Envelope<LineageOutput>, CliError> {
    lineage_with_schema(sql, None)
}

/// [`lineage`] with the columns of the tables the query reads, so its stars are expanded and a
/// column without a table name finds its table.
pub fn lineage_with_schema(
    sql: &str,
    schema: Option<&SchemaFile>,
) -> Result<Envelope<LineageOutput>, CliError> {
    let no_models: [(String, String); 0] = [];
    let trace = Pipeline::from_queries(no_models, schema.map(SchemaFile::to_source_schema))
        .trace_sql(&query_body(sql)?)
        .map_err(|_| unparsed(sql))?
        .traced;
    Ok(Envelope::new(
        Command::Lineage,
        LineageOutput {
            tables: trace.tables.into_iter().map(|t| t.key).collect(),
            columns: trace
                .columns
                .into_iter()
                .map(|c| LineageColumn {
                    name: c.name,
                    sources: c.sources,
                    transform: c.transform,
                    unknown: c.unknown,
                })
                .collect(),
            conditions: trace.conditions,
            opaque: trace.opaque,
            unresolved: trace.unresolved,
        },
    ))
}

#[derive(Debug, Serialize)]
pub struct ProofOutput<S> {
    pub status: S,
    pub proof_outcome: kumosql_prover::ProofOutcome,
    pub admission: kumosql_prover::admission::AdmissionSummary,
    /// The rules that admitted or refused: `proof.unconditional`, `admit.universal`,
    /// `data.require_check_sql`, ... Absent when the comparison has no policy.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub admission_rules: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub semantics: Option<ContainmentSemantics>,
    pub reason: String,
    pub method: Option<String>,
    pub assumptions: Vec<String>,
    /// Why an unknown result stayed open: a typed code, where, and what would settle it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unknown_reason: Option<kumosql_prover::VerdictReason>,
    /// Each assumption of `assumptions` (and of `contract_assumptions`) typed: category, code,
    /// subject and text, with how it stands for the proof.
    pub assumption_details: Vec<kumosql_prover::Assumption>,
    /// A read-only check per data assumption (a query that returns no rows, or a zero count, when
    /// it holds) and a short explanation per execution assumption. Nothing is run. Absent when the
    /// result rests on neither.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub assumption_sql: Vec<kumosql_prover::AssumptionCheck>,
    /// Whether both queries fail on the same inputs, and why not when they may not. Absent for
    /// a comparison that does not read queries this way.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_preservation: Option<kumosql_prover::ErrorPreservation>,
    /// A small database on which the two queries return different rows, when one was found and
    /// the caller asked for it: the rows can hold literals of both queries.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub counterexample: Option<kumosql_prover::Counterexample>,
    #[serde(flatten)]
    pub details: Option<crate::ProofDetails>,
    /// What produced this result: version, rules fired, facts used and their sources,
    /// assumptions and the normalized fingerprints. It holds no query text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub record: Option<kumosql_prover::ProofRecord>,
}

/// The note added when SQLX bodies are compared.
pub(crate) const SQLX_NOTE: &str =
    "only SQLX query bodies are compared, with literal refs resolved as written";

/// Type each listed assumption: the proof's own classification when it has one, else the
/// prover's classification of the text, else a note of this layer.
pub(crate) fn assumption_details(
    classified: &[kumosql_prover::Assumption],
    listed: &[String],
) -> Vec<kumosql_prover::Assumption> {
    use kumosql_prover::{Assumption, AssumptionCategory};
    let mut out: Vec<Assumption> = Vec::new();
    for text in listed {
        let item = if let Some(found) = classified.iter().find(|a| a.text == *text) {
            found.clone()
        } else if text == SQLX_NOTE {
            Assumption::declared(
                AssumptionCategory::Execution,
                "sqlx_literal_refs",
                None,
                text,
            )
        } else {
            kumosql_prover::classify_text(text)
        };
        if !out.contains(&item) {
            out.push(item);
        }
    }
    out
}

// Preserve site-specific assumptions and make an explicit opt-in visible even for an
// inconclusive comparison or a pair without tie-dependent sites.
pub(crate) fn assumptions(
    mut notes: Vec<String>,
    left: &str,
    right: &str,
    same_tie_breaking: bool,
) -> Vec<String> {
    if same_tie_breaking
        && !notes
            .iter()
            .any(|s| s.contains(SAME_TIE_BREAKING_ASSUMPTION))
    {
        notes.push(SAME_TIE_BREAKING_ASSUMPTION.into());
    }
    if kumosql_sql::looks_like_sqlx(left) || kumosql_sql::looks_like_sqlx(right) {
        notes.push(SQLX_NOTE.into());
    }
    notes
}

pub(crate) fn comparison_input(sql: &str) -> Result<Cow<'_, str>, CliError> {
    let body = query_body(sql)?;
    parse_query(&body).map_err(|_| unparsed(sql))?;
    Ok(body)
}

/// [`comparison_input`] of the two sides of a comparison, as the command names them. An error
/// says which side it is about.
pub(crate) fn comparison_pair<'a>(
    names: [&str; 2],
    left: &'a str,
    right: &'a str,
) -> Result<(Cow<'a, str>, Cow<'a, str>), CliError> {
    Ok((
        comparison_input(left).map_err(|e| on_side(names[0], e))?,
        comparison_input(right).map_err(|e| on_side(names[1], e))?,
    ))
}

/// The error of one side of a comparison, naming the side.
pub(crate) fn on_side(name: &str, error: CliError) -> CliError {
    CliError::new(error.kind, format!("{name}: {}", error.message))
}

/// Compare the results of two standalone queries as bags.
pub fn prove(
    left: &str,
    right: &str,
    same_tie_breaking: bool,
) -> Result<Envelope<ProofOutput<EquivalenceStatus>>, CliError> {
    crate::prove_with_contracts(left, right, same_tie_breaking, None, None)
}

/// Check containment of the first query's rows in the second query.
pub fn query_containment(
    narrow: &str,
    broad: &str,
    set: bool,
    same_tie_breaking: bool,
) -> Result<Envelope<ProofOutput<ContainmentStatus>>, CliError> {
    let terms = ContainmentTerms::default();
    query_containment_with_schema(narrow, broad, set, same_tie_breaking, None, &terms)
}

/// What a containment may rest on, and how hard a counterexample is looked for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContainmentTerms {
    /// The caller relies on the containment by column position only, or has checked that both
    /// queries return the same columns: containment compares neither names nor types, so without
    /// this no containment is admitted.
    pub columns_by_position: bool,
    /// A contract manifest or a saved facts report. Its facts authorize the proofs that rest on
    /// them, as in `rewrite`.
    pub contracts: Option<std::path::PathBuf>,
    /// Assumption categories to admit, as [`crate::project_edit_admission`] reads them.
    pub admit: kumosql_prover::CategorySet,
    pub search: crate::SearchBounds,
    /// Return the rows of a counterexample, which can hold literals of both queries.
    pub counterexample: bool,
}

/// [`query_containment`] with a table schema.
pub(crate) fn query_containment_with_schema(
    narrow: &str,
    broad: &str,
    set: bool,
    same_tie_breaking: bool,
    schema: Option<&kumosql_pipeline::SchemaFile>,
    terms: &ContainmentTerms,
) -> Result<Envelope<ProofOutput<ContainmentStatus>>, CliError> {
    let semantics = if set {
        ContainmentSemantics::Set
    } else {
        ContainmentSemantics::Bag
    };
    let (n, b) = comparison_pair(["LEFT", "RIGHT"], narrow, broad)?;
    let search = terms.search.config()?;
    let mut tables = prover_schema_from_schema(schema);
    crate::proof_project::add_tables(&mut tables, schema)?;
    if let Some(path) = &terms.contracts {
        crate::proofs::apply_contracts(&crate::proofs::load_contracts(path)?, &mut tables);
    }
    // execution is no premise of a containment: a tie-dependent result is never admitted
    let (mut admission, _) = crate::edit_policy(terms.admit);
    admission.authorized_facts |= terms.contracts.is_some() || crate::proof_project::given();
    crate::parity_core::align_prover_schema_to_sqls(&mut tables, &[&n, &b]);
    let tables = (!tables.is_empty()).then_some(tables);
    let result = check_containment_with_ties(
        &n,
        &b,
        tables.as_ref(),
        semantics,
        &search,
        same_tie_breaking,
    );
    let decision = result.decision(
        &n,
        &b,
        tables.as_ref(),
        &kumosql_prover::ContainmentPolicy {
            semantics,
            columns_by_position: terms.columns_by_position,
            admission,
        },
    );
    let listed = assumptions(result.assumptions, narrow, broad, same_tie_breaking);
    Ok(Envelope::new(
        Command::QueryContainment,
        ProofOutput {
            status: result.status,
            proof_outcome: decision.assessment.outcome,
            admission: decision.admission.summary(),
            semantics: Some(result.semantics),
            details: None,
            unknown_reason: result.unknown_reason,
            reason: result.reason,
            method: result.method,
            assumption_details: assumption_details(
                &decision
                    .assessment
                    .premises
                    .iter()
                    .map(kumosql_prover::Assumption::of_premise)
                    .collect::<Vec<_>>(),
                &listed,
            ),
            admission_rules: Vec::new(),
            assumption_sql: Vec::new(),
            error_preservation: None,
            counterexample: result.counterexample.filter(|_| terms.counterexample),
            assumptions: listed,
            record: None,
        },
    ))
}
