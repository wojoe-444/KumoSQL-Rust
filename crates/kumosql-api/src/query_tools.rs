//! Tools over one or two standalone queries: `optimize`, `canonicalize`, `difference`,
//! `certificate`, `sample-check`, `sample-data`, `prove-backend` and `rewrite-rules`.
//!
//! Nothing here reads a warehouse, and only `difference --save-rule` and `certificate --save`
//! write a file. `prove-backend` with `z3` or `sqlsolver` starts a prover the user installed, as a local process, and hands it the two queries.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use kumosql_analysis::reconcile_rules::{rule_from_difference_surface, save_rules};
use kumosql_prover::certificate::{self, group_distinct, ReplayError};
use kumosql_prover::congruence::{ChangedSubtree, SharedNondeterminism};
use kumosql_prover::smt::{
    prove_equivalent_smt, prove_equivalent_smt_extended, SmtEquivalenceResult, SmtOptions,
};
use kumosql_prover::sqlsolver::{
    prove_equivalent_with_backend, Backend, JavaRunner, SqlSolverSchema,
};
use kumosql_prover::synthetic::{
    check_result_equivalence_with_runner, generate_synthetic_dataset_with, synthetic_schema_for,
    QueryOutput, ResultEquivalenceStatus, SyntheticError, SyntheticOptions, SyntheticSchema,
};
use kumosql_prover::{
    build_bag_verifier_sql, canonicalize_sql, find_difference_surface, prove_by_congruence,
    prove_equivalent, prove_equivalent_shared, CanonOptions, Condition, CongruenceOptions,
    Counterexample, DifferenceSurface, EquivalenceResult, EquivalenceStatus, ProveOptions,
    ProverSchema, SearchConfig, Value, VerdictReason,
};
use kumosql_rewrite::query_optimizer::{
    deletion_candidates, optimize, prove_with_reason, rewrite_candidates,
};
use kumosql_rewrite::sql_simplify::{simpler_forms_with_limit, Columns};
use kumosql_rewrite::{Catalog, EvalRunner, OptimizeOptions, DEFAULT_SEEDS};
use serde::Serialize;

use crate::sql::{comparison_input, comparison_pair};
use crate::{
    display_name, CategorySet, CliError, Command, Envelope, ErrorKind, FloatArg, JsonInput, Output,
};

/// The most rows `sample-data` makes per table.
pub const MAX_SAMPLE_ROWS: usize = 10_000;
/// The most seeds `sample-check` runs.
pub const MAX_SAMPLE_SEEDS: usize = 1_000;
/// The longest `prove-backend --timeout`, in seconds.
pub const MAX_BACKEND_SECONDS: u64 = 3_600;

fn bad_args(message: impl Into<String>) -> CliError {
    CliError::new(ErrorKind::BadArguments, message)
}

/// What the caller declares about the tables a query reads.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TableDeclarations {
    /// Columns and types.
    pub schema: Option<PathBuf>,
    /// Keys, NOT NULL columns and functional dependencies per table, as `ties --facts` reads.
    pub facts: Option<JsonInput>,
    /// A contract manifest or a saved facts report.
    pub contracts: Option<PathBuf>,
}

impl TableDeclarations {
    /// The declarations, with table names spelled as in `sqls`.
    fn load(&self, sqls: &[&str]) -> Result<ProverSchema, CliError> {
        let schema = crate::load_schema(self.schema.as_deref())?;
        let facts = crate::parity_core::parse_table_facts(self.facts.as_ref())?;
        let mut out = crate::parity_core::build_prover_schema(schema.as_ref(), &facts);
        crate::proof_project::add_tables(&mut out, schema.as_ref())?;
        if let Some(path) = &self.contracts {
            crate::proofs::apply_contracts(&crate::proofs::load_contracts(path)?, &mut out);
        }
        crate::parity_core::align_prover_schema_to_sqls(&mut out, sqls);
        Ok(out)
    }

    /// Whether the caller vouched for facts about the data, not only for columns and types.
    fn vouches(&self) -> bool {
        self.facts.is_some() || self.contracts.is_some()
    }
}

/// The most databases a counterexample search may try.
pub const MAX_SEARCH_TRIALS: usize = 100_000;

/// The most rows a counterexample search may put in one table.
pub const MAX_SEARCH_ROWS: usize = 50;

/// How hard a command looks for a database on which two queries differ. `None` keeps the prover's
/// own bound. A larger bound can only turn `unknown` into a counterexample: a search that finds
/// nothing is never read as a proof.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SearchBounds {
    /// How many generated databases are tried.
    pub trials: Option<usize>,
    /// The most rows of one generated table.
    pub rows: Option<usize>,
    /// The seed of the generator: the same seed tries the same databases.
    pub seed: Option<u64>,
}

impl SearchBounds {
    /// Whether every bound is the prover's own.
    pub(crate) fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub(crate) fn config(&self) -> Result<SearchConfig, CliError> {
        let SearchConfig {
            trials,
            max_rows,
            seed,
            null_rate,
        } = SearchConfig::default();
        let within = |given: Option<usize>, default, most, flag: &str| match given {
            None => Ok(default),
            Some(n) if (1..=most).contains(&n) => Ok(n),
            Some(_) => Err(bad_args(format!("{flag} takes 1 to {most}"))),
        };
        Ok(SearchConfig {
            trials: within(self.trials, trials, MAX_SEARCH_TRIALS, "--search-trials")?,
            max_rows: within(self.rows, max_rows, MAX_SEARCH_ROWS, "--search-rows")?,
            seed: self.seed.unwrap_or(seed),
            null_rate,
        })
    }
}

fn declared(schema: ProverSchema) -> Option<ProverSchema> {
    (!schema.is_empty()).then_some(schema)
}

/// What the caller may set of a whole-query proof.
#[derive(Debug, Clone, Copy, Default)]
struct ProofChoices {
    ordered: bool,
    ignore_names: bool,
    extended_syntax: bool,
    same_tie_breaking: bool,
    timeout: Option<Duration>,
    search: SearchConfig,
}

/// Every field is named, so a new prover option is a decision here.
fn prove_options(schema: Option<ProverSchema>, choices: ProofChoices) -> ProveOptions {
    ProveOptions {
        ignore_row_order: !choices.ordered,
        compare_names: !choices.ignore_names,
        schema,
        counterexamples: true,
        conditional: true,
        search: choices.search,
        // `sample-check` runs the queries on generated rows.
        oracle: None,
        oracle_seeds: Vec::new(),
        extended_syntax: choices.extended_syntax,
        timeout: choices.timeout,
        same_tie_breaking: choices.same_tie_breaking,
    }
}

// ------------------------------------------------------------------------------- optimize

/// The arguments of [`optimize_sql`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OptimizeArgs {
    pub sql: String,
    pub tables: TableDeclarations,
    /// Assumption categories a rewrite may rest on, as `rewrite --admit`.
    pub admit: CategorySet,
    /// Skip the search for clauses that can be deleted.
    pub no_deletions: bool,
    /// List every form that was tried, with whether it was proven.
    pub candidates: bool,
}

/// One form of the query that was tried.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OptimizeCandidate {
    pub sql: String,
    /// `rules` (the relational rules), `deletions` (one clause deleted) or `simplify` (folding and
    /// tidying).
    pub source: &'static str,
    /// The rules applied, in order. Empty for `simplify`.
    pub steps: Vec<String>,
    /// Whether the form is proven to return the same rows and admitted. Never use one that is not.
    pub proven: bool,
    /// Why it is proven, or not.
    pub reason: String,
}

/// The report of [`optimize_sql`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OptimizeReport {
    /// Whether a proven simpler form was found.
    pub changed: bool,
    /// The proven form, or the query as given.
    pub sql: String,
    /// The rules and deletions that led to it.
    pub steps: Vec<String>,
    pub reason: String,
    /// What the proofs of `steps` rest on: the declared facts and modeling assumptions that were
    /// admitted. Empty when nothing is assumed.
    pub assumptions: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidates: Option<Vec<OptimizeCandidate>>,
}

/// The rewriter's catalog of the declared tables.
fn rewrite_catalog(schema: &ProverSchema) -> Catalog {
    let mut out = Catalog::default();
    for (name, table) in &schema.tables {
        let name = name.to_lowercase();
        out.columns.insert(
            name.clone(),
            table.columns.iter().map(|c| c.to_lowercase()).collect(),
        );
        out.types.insert(
            name.clone(),
            table
                .types
                .iter()
                .map(|(c, t)| (c.to_lowercase(), t.clone()))
                .collect(),
        );
        out.not_null
            .insert(name.clone(), table.not_null.iter().cloned().collect());
        out.keys.insert(name, table.unique_keys.clone());
    }
    out
}

/// Rewrite one query into a simpler form that is proven to return the same rows.
///
/// The relational rules and single deletions (`DISTINCT`, `GROUP BY` keys, joins, predicates)
/// only propose; the prover decides, and a form it cannot prove is never returned as `sql`.
/// Declared facts and contracts are the caller's word, so giving them admits proofs that rest on
/// them, as in `rewrite`.
pub fn optimize_sql(args: &OptimizeArgs) -> Result<Envelope<OptimizeReport>, CliError> {
    let body = comparison_input(&args.sql)?;
    let schema = args.tables.load(&[&body])?;
    let catalog = rewrite_catalog(&schema);
    let (mut admission, _) = crate::edit_policy(args.admit);
    admission.authorized_facts |= args.tables.vouches() || crate::proof_project::given();
    let defaults = OptimizeOptions::default();
    let outcome = optimize(
        &args.sql,
        &catalog,
        &OptimizeOptions {
            deletions: !args.no_deletions,
            max_steps: defaults.max_steps,
            max_deletion_proofs: defaults.max_deletion_proofs,
            // An estimate needs a warehouse, and this command reads none.
            cost: None,
            admission,
        },
    );
    let candidates = args.candidates.then(|| {
        let mut out: Vec<OptimizeCandidate> = Vec::new();
        let mut add = |sql: String, source, steps| {
            if sql != args.sql && !out.iter().any(|c| c.sql == sql) {
                let (proven, reason) = prove_with_reason(&args.sql, &sql, &catalog, &admission);
                out.push(OptimizeCandidate {
                    proven,
                    reason,
                    sql,
                    source,
                    steps,
                });
            }
        };
        for candidate in rewrite_candidates(&args.sql, &catalog) {
            add(candidate.sql, "rules", candidate.steps);
        }
        if !args.no_deletions {
            let forms = deletion_candidates(&args.sql);
            for candidate in forms.into_iter().take(defaults.max_deletion_proofs) {
                add(candidate.sql, "deletions", candidate.steps);
            }
        }
        let columns: Columns = catalog
            .columns
            .iter()
            .filter(|(_, columns)| !columns.is_empty())
            .map(|(name, columns)| (name.clone(), columns.clone()))
            .collect();
        let known = (!columns.is_empty()).then_some(&columns);
        let limit = kumosql_rewrite::sql_simplify::DEFAULT_LIMIT;
        for form in simpler_forms_with_limit(&args.sql, known, limit) {
            add(form, "simplify", Vec::new());
        }
        out
    });
    Ok(Envelope::new(
        Command::Optimize,
        OptimizeReport {
            changed: outcome.sql.is_some(),
            sql: outcome.sql.unwrap_or_else(|| args.sql.clone()),
            steps: outcome.steps,
            reason: outcome.reason,
            assumptions: outcome.assumptions,
            candidates,
        },
    ))
}

// ---------------------------------------------------------------------------- canonicalize

/// The arguments of [`canonicalize`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CanonicalizeArgs {
    pub sql: String,
    pub tables: TableDeclarations,
    /// Keep a root `ORDER BY` without `LIMIT`.
    pub keep_row_order: bool,
    /// Do not keep the root query's output names.
    pub ignore_names: bool,
    /// Read columns that a `WHERE` equality fixes as constants.
    pub propagate_constants: bool,
    /// Reorder sums and products as if arithmetic were exact.
    pub exact_arithmetic: bool,
}

/// What one canonical alias reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CanonicalAlias {
    pub alias: String,
    /// The table, or null for a derived table.
    pub table: Option<String>,
    pub derived: bool,
}

/// The report of [`canonicalize`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CanonicalizeReport {
    /// The canonical query, or null when the query uses something the canonicalizer does not
    /// model (`unsupported` says what).
    pub sql: Option<String>,
    /// SHA-256 of `sql`: two queries with the same one have the same canonical form.
    pub fingerprint: Option<String>,
    pub steps: Vec<String>,
    /// What the steps rest on.
    pub assumptions: Vec<String>,
    pub aliases: Vec<CanonicalAlias>,
    /// Columns that could not be attributed to a source, kept as written.
    pub unresolved: Vec<String>,
    pub unsupported: Option<String>,
}

/// The prover's canonical form of one query: CTEs inlined, joins and predicates in a fixed
/// order, aliases renamed. Two queries with the same form return the same rows.
pub fn canonicalize(args: &CanonicalizeArgs) -> Result<Envelope<CanonicalizeReport>, CliError> {
    let body = comparison_input(&args.sql)?;
    let schema = declared(args.tables.load(&[&body])?);
    let result = canonicalize_sql(
        &body,
        &CanonOptions {
            schema: schema.as_ref(),
            ignore_row_order: !args.keep_row_order,
            compare_names: !args.ignore_names,
            propagate_constants: args.propagate_constants,
            exact_arithmetic: args.exact_arithmetic,
        },
    );
    let report = match result {
        Ok(canonical) => CanonicalizeReport {
            fingerprint: Some(kumosql_prover::util::fingerprint(&canonical.text)),
            sql: Some(canonical.text),
            steps: canonical.steps,
            assumptions: canonical.assumptions,
            aliases: canonical
                .aliases
                .into_iter()
                .map(|(alias, info)| CanonicalAlias {
                    alias,
                    table: info.table,
                    derived: info.derived,
                })
                .collect(),
            unresolved: canonical.unresolved,
            unsupported: None,
        },
        Err(error) => CanonicalizeReport {
            sql: None,
            fingerprint: None,
            steps: Vec::new(),
            assumptions: Vec::new(),
            aliases: Vec::new(),
            unresolved: Vec::new(),
            unsupported: Some(error.to_string()),
        },
    };
    Ok(Envelope::new(Command::Canonicalize, report))
}

// ------------------------------------------------------------------------------ difference

/// The arguments of [`difference`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DifferenceArgs {
    pub left: String,
    pub right: String,
    pub tables: TableDeclarations,
    /// Assume that ties are broken the same way on both sides.
    pub same_tie_breaking: bool,
    /// The name of the known-difference rule.
    pub rule_name: Option<String>,
    /// Write the rule to this new `.yaml`, `.yml` or `.json` file.
    pub save_rule: Option<PathBuf>,
}

/// The report of [`difference`].
#[derive(Debug, Clone, Serialize)]
pub struct DifferenceReport {
    /// `equivalent` (no rows differ), `except_when` (`surface` covers every difference) or
    /// `not_found` (they may differ and no predicate was found).
    pub status: &'static str,
    /// The proof attempt: `proven`, `not_equivalent` or `unknown`.
    pub proof: EquivalenceStatus,
    pub reason: String,
    pub assumptions: Vec<String>,
    /// A verified predicate: the queries return the same rows on every database where no row
    /// satisfies it.
    pub surface: Option<DifferenceSurface>,
    /// The predicate as a known-difference rule for `reconcile --rules`, when it reads the
    /// columns of one table.
    pub rule: Option<serde_json::Value>,
    /// The file the rule was written to.
    pub rule_file: Option<String>,
    /// SQL that compares the two results as bags on the data it runs on. It is not run.
    pub verifier_sql: Option<String>,
}

/// A rules file is only ever created, never replaced.
fn check_rule_target(path: &Path) -> Result<(), CliError> {
    let known = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| ["yaml", "yml", "json"].contains(&e.to_ascii_lowercase().as_str()));
    if !known {
        return Err(bad_args(
            "the --save-rule file must end in .yaml, .yml or .json",
        ));
    }
    // A link counts as existing, also one that leads nowhere.
    if kumosql_pipeline::fs_paths::symlink_metadata(path).is_ok() {
        return Err(bad_args(
            "the --save-rule file already exists; name a new file",
        ));
    }
    Ok(())
}

/// Where two queries differ: "the same except on rows where P holds", with P verified.
///
/// With `save_rule` a new rules file is written, and nothing else is.
pub fn difference(args: &DifferenceArgs) -> Result<Envelope<DifferenceReport>, CliError> {
    if let Some(path) = &args.save_rule {
        check_rule_target(path)?;
    }
    let (left, right) = comparison_pair(["LEFT", "RIGHT"], &args.left, &args.right)?;
    let options = prove_options(
        declared(args.tables.load(&[&left, &right])?),
        ProofChoices {
            same_tie_breaking: args.same_tie_breaking,
            ..ProofChoices::default()
        },
    );
    let result = prove_equivalent(&left, &right, &options);
    let surface = if result.proven() {
        None
    } else {
        find_difference_surface(&left, &right, &options)
    };
    let status = match (&surface, result.proven()) {
        (_, true) => "equivalent",
        (Some(_), _) => "except_when",
        (None, _) => "not_found",
    };
    // A predicate over several tables names no row of one result, so it makes no rule.
    let rule = surface
        .as_ref()
        .filter(|s| s.tables.len() == 1)
        .and_then(|s| rule_from_difference_surface(s, args.rule_name.as_deref(), None).ok());
    let rule_file = match (&args.save_rule, &rule) {
        (Some(path), Some(rule)) => {
            save_rules(std::slice::from_ref(rule), path).map_err(|_| {
                CliError::new(ErrorKind::NotReadable, "cannot write the --save-rule file")
            })?;
            Some(display_name(path))
        }
        _ => None,
    };
    Ok(Envelope::new(
        Command::Difference,
        DifferenceReport {
            status,
            proof: result.status,
            reason: result.reason,
            assumptions: result.assumptions,
            surface,
            rule: rule.map(|r| r.to_json()),
            rule_file,
            verifier_sql: build_bag_verifier_sql(&left, &right),
        },
    ))
}

// ---------------------------------------------------------------------------- certificate

/// The largest certificate file `certificate --check` reads.
const MAX_CERTIFICATE_BYTES: u64 = 1024 * 1024;

/// The arguments of [`certificate`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CertificateArgs {
    /// The query to simplify.
    pub before: String,
    /// The simpler query.
    pub after: String,
    /// Columns and types. A certificate is bound to them.
    pub schema: Option<PathBuf>,
    /// Do not bind the output column names.
    pub ignore_names: bool,
    /// Write the certificate to this new file.
    pub save: Option<PathBuf>,
    /// Check this saved certificate and make none.
    pub check: Option<PathBuf>,
}

/// The report of [`certificate`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CertificateReport {
    /// `certified` (a certificate was made and checked), `still_holds` (the given one holds for
    /// these queries and this schema), `invalid` (it does not) or `unsupported` (no rule covers
    /// the queries). Only the first two are evidence, and neither of the others is a refutation.
    pub status: &'static str,
    /// The rewrite the certificate is about.
    pub rule: Option<String>,
    pub reason: Option<&'static str>,
    /// The new certificate. It holds fingerprints and column positions, never SQL.
    pub certificate: Option<serde_json::Value>,
    pub certificate_file: Option<String>,
}

/// The name of the rewrite that a certificate claims.
fn certified_rule(certificate: &serde_json::Value) -> Option<String> {
    let last = certificate["steps"]
        .as_array()
        .and_then(|steps| steps.last());
    let name = match last {
        Some(step) => step["rule"].as_str(),
        None => certificate["direction"].as_str(),
    }?;
    let mut out = String::new();
    for c in name.chars() {
        if c.is_ascii_uppercase() && !out.is_empty() {
            out.push('_');
        }
        out.push(c.to_ascii_lowercase());
    }
    Some(out)
}

/// A checked certificate of `before` to `after`, from either family of rules.
fn certify(before: &str, after: &str, options: &ProveOptions) -> Option<serde_json::Value> {
    if let Ok(made) = certificate::record(before, after, options) {
        certificate::replay(&made, before, after, options).ok()?;
        return serde_json::to_value(made).ok();
    }
    let made = group_distinct::record(before, after, options).ok()?;
    group_distinct::replay(&made, before, after, options).ok()?;
    serde_json::to_value(made).ok()
}

/// Make a proof certificate for one rewrite, or check a saved one against queries and a schema
/// given anew. The check replays the claimed rule: it runs no search, no solver and no query.
///
/// With `save` a new file is written, and nothing else is.
pub fn certificate(args: &CertificateArgs) -> Result<Envelope<CertificateReport>, CliError> {
    if args.schema.is_none() {
        return Err(bad_args("certificate needs --schema with column types"));
    }
    if args.check.is_some() && args.save.is_some() {
        return Err(bad_args("give either --check or --save, not both"));
    }
    let (before, after) = comparison_pair(["BEFORE", "AFTER"], &args.before, &args.after)?;
    // Keys and other facts take no part, so there is no option for them.
    let tables = TableDeclarations {
        schema: args.schema.clone(),
        ..TableDeclarations::default()
    };
    let options = prove_options(
        declared(tables.load(&[&before, &after])?),
        ProofChoices {
            ignore_names: args.ignore_names,
            ..ProofChoices::default()
        },
    );
    const OUTSIDE: &str = "no certificate rule covers these queries with this schema";
    let mut report = CertificateReport {
        status: "unsupported",
        rule: None,
        reason: Some(OUTSIDE),
        certificate: None,
        certificate_file: None,
    };
    if let Some(path) = &args.check {
        let role = "certificate file";
        let text = crate::input::read_text_file(
            path,
            role,
            MAX_CERTIFICATE_BYTES,
            ErrorKind::NotReadable,
        )?;
        let unreadable =
            || CliError::new(ErrorKind::BadInput, "the --check file is not a certificate");
        let saved: serde_json::Value = serde_json::from_str(&text).map_err(|_| unreadable())?;
        let answer = if saved.get("steps").is_some() {
            let claim = serde_json::from_str(&text).map_err(|_| unreadable())?;
            certificate::replay(&claim, &before, &after, &options)
        } else {
            let claim = serde_json::from_str(&text).map_err(|_| unreadable())?;
            group_distinct::replay(&claim, &before, &after, &options)
        };
        report.rule = certified_rule(&saved);
        (report.status, report.reason) = match answer {
            Ok(()) => ("still_holds", None),
            Err(ReplayError::Unsupported) => ("unsupported", Some(OUTSIDE)),
            Err(ReplayError::Invalid) => (
                "invalid",
                Some("the certificate was made for other queries, another schema or another setting, or it was changed"),
            ),
        };
    } else if let Some(made) = certify(&before, &after, &options) {
        report.status = "certified";
        report.rule = certified_rule(&made);
        report.reason = None;
        if let Some(path) = &args.save {
            report.certificate_file =
                Some(crate::saved_assets::save_new(&made, path, "certificate")?);
        }
        report.certificate = Some(made);
    } else if certify(&after, &before, &options).is_some() {
        report.reason =
            Some("a certificate exists for the other direction only: give the queries in the other order");
    }
    Ok(Envelope::new(Command::Certificate, report))
}

// ------------------------------------------------------------------------------- sampling

/// A generated table's columns, in the shape `eval --tables` reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SampleColumn {
    pub name: String,
    #[serde(rename = "type")]
    pub data_type: String,
}

fn sample_columns<'a>(
    columns: impl IntoIterator<Item = (&'a String, &'a String)>,
) -> Vec<SampleColumn> {
    columns
        .into_iter()
        .map(|(name, data_type)| SampleColumn {
            name: name.clone(),
            data_type: data_type.clone(),
        })
        .collect()
}

/// The tables `sqls` read, with declared types where known and types read from use elsewhere.
fn sample_schema(sqls: &[&str], declared: &ProverSchema) -> Result<SyntheticSchema, String> {
    let mut queries = Vec::new();
    for sql in sqls {
        queries.push(kumosql_sql::parse_query(sql).map_err(|_| "a query does not parse")?);
    }
    synthetic_schema_for(
        &queries.iter().collect::<Vec<_>>(),
        (!declared.is_empty()).then_some(declared),
    )
}

/// The error for a column type that is not generated.
fn not_generated(name: &str) -> CliError {
    // the text after `<` can name fields
    let name = name
        .split(['<', '(', ')'])
        .next()
        .unwrap_or_default()
        .trim();
    let known = kumosql_sql::ast::DataType::is_type_name(name);
    CliError::new(
        ErrorKind::BadInput,
        format!(
            "a column has {} that is not generated (INT64, FLOAT64, NUMERIC, STRING, BOOL, DATE and arrays of them are)",
            if known {
                format!("the type {}, one", name.to_ascii_uppercase())
            } else {
                "a type".to_string()
            }
        ),
    )
}

/// The error for [`sample_schema`]'s reason, which can name tables and columns.
fn not_sampled(reason: &str) -> CliError {
    if let Some((_, ty)) = reason.split_once(" has a type the generator does not fill (") {
        return not_generated(ty);
    }
    let star = reason.starts_with("a query reads * from a table");
    CliError::new(
        ErrorKind::BadInput,
        if star {
            "the query reads * from a table whose columns are not known: give them with --schema"
        } else {
            "the tables of the query cannot be sampled: give their columns and types with --schema"
        },
    )
}

/// The arguments of [`sample_check`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SampleCheckArgs {
    pub left: String,
    pub right: String,
    pub tables: TableDeclarations,
    /// One generated database per seed. Empty uses eight fixed seeds.
    pub seeds: Vec<u64>,
}

/// The report of [`sample_check`].
#[derive(Debug, Clone, Serialize)]
pub struct SampleCheckReport {
    /// `equivalent` (agreed on every sample), `different` (a sample is a counterexample),
    /// `error` or `inconclusive`.
    pub status: ResultEquivalenceStatus,
    pub reason: String,
    /// Agreement on samples is evidence, never a proof: always false.
    pub proof: bool,
    pub seeds_checked: Vec<u64>,
    pub failing_seed: Option<u64>,
    /// The tables that were generated, with their columns.
    pub tables: BTreeMap<String, Vec<SampleColumn>>,
    /// Rows only one query returned, for the failing seed.
    pub only_left: Vec<Vec<Value>>,
    pub only_right: Vec<Vec<Value>>,
    pub left_output: Option<QueryOutput>,
    pub right_output: Option<QueryOutput>,
    /// A small database on which the queries differ.
    pub counterexample: Option<Counterexample>,
}

/// Run two queries on generated tables with the built-in evaluator and compare their rows.
///
/// A difference is a real counterexample. Agreement is evidence only. The generated data honors
/// the declared keys, NOT NULL columns and foreign keys.
pub fn sample_check(args: &SampleCheckArgs) -> Result<Envelope<SampleCheckReport>, CliError> {
    if args.seeds.len() > MAX_SAMPLE_SEEDS {
        return Err(bad_args(format!(
            "--seed takes at most {MAX_SAMPLE_SEEDS} seeds"
        )));
    }
    let (left, right) = comparison_pair(["LEFT", "RIGHT"], &args.left, &args.right)?;
    let facts = args.tables.load(&[&left, &right])?;
    let seeds = if args.seeds.is_empty() {
        DEFAULT_SEEDS.to_vec()
    } else {
        args.seeds.clone()
    };
    let schema = match sample_schema(&[&left, &right], &facts) {
        Ok(schema) => schema,
        Err(reason) => {
            return Ok(Envelope::new(
                Command::SampleCheck,
                SampleCheckReport {
                    status: ResultEquivalenceStatus::Inconclusive,
                    reason: format!("no sample tables could be made: {reason}"),
                    proof: false,
                    seeds_checked: Vec::new(),
                    failing_seed: None,
                    tables: BTreeMap::new(),
                    only_left: Vec::new(),
                    only_right: Vec::new(),
                    left_output: None,
                    right_output: None,
                    counterexample: None,
                },
            ))
        }
    };
    let result = check_result_equivalence_with_runner(
        &left,
        &right,
        &schema,
        (!facts.is_empty()).then_some(&facts),
        &seeds,
        &EvalRunner,
    );
    Ok(Envelope::new(
        Command::SampleCheck,
        SampleCheckReport {
            status: result.status,
            reason: result.reason,
            proof: false,
            seeds_checked: result.seeds_checked,
            failing_seed: result.failing_seed,
            tables: schema
                .iter()
                .map(|(name, columns)| (name.clone(), sample_columns(columns)))
                .collect(),
            only_left: result.only_left,
            only_right: result.only_right,
            left_output: result.left_output,
            right_output: result.right_output,
            counterexample: result.counterexample,
        },
    ))
}

/// The arguments of [`sample_data`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SampleDataArgs {
    /// Make the tables this query reads. Without one, every table of the schema.
    pub sql: Option<String>,
    pub tables: TableDeclarations,
    pub seed: u64,
    pub rows: usize,
    /// The share of values that are NULL, in columns that allow it.
    pub null_rate: FloatArg,
    /// The share of rows that repeat an earlier row, in tables without a key.
    pub duplicate_rate: FloatArg,
}

/// One generated table, in the shape `eval --tables` reads.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SampleTable {
    pub columns: Vec<SampleColumn>,
    pub rows: Vec<Vec<Value>>,
}

/// The report of [`sample_data`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SampleDataReport {
    pub seed: u64,
    /// The input document of `eval --tables`.
    pub data: SampleData,
}

/// Generated tables by name.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SampleData {
    pub tables: BTreeMap<String, SampleTable>,
}

/// Generate rows for a schema or for the tables a query reads. The same seed gives the same rows.
///
/// Values come from small fixed lists, so joins and groups match often. They hold NULLs,
/// repeated rows, empty strings and extreme integers. No real data is read.
pub fn sample_data(args: &SampleDataArgs) -> Result<Envelope<SampleDataReport>, CliError> {
    if args.rows > MAX_SAMPLE_ROWS {
        return Err(bad_args(format!("--rows takes at most {MAX_SAMPLE_ROWS}")));
    }
    let rate = |value: FloatArg, name: &str| {
        let value = value.get();
        if (0.0..=1.0).contains(&value) {
            Ok(value)
        } else {
            Err(bad_args(format!("{name} takes a number from 0 to 1")))
        }
    };
    let options = SyntheticOptions {
        rows_per_table: args.rows,
        null_rate: rate(args.null_rate, "--null-rate")?,
        duplicate_rate: rate(args.duplicate_rate, "--duplicate-rate")?,
    };
    let body = args.sql.as_deref().map(comparison_input).transpose()?;
    let sqls: Vec<&str> = body.iter().map(|b| &**b).collect();
    let facts = args.tables.load(&sqls)?;
    let schema = if body.is_some() {
        sample_schema(&sqls, &facts).map_err(|reason| not_sampled(&reason))?
    } else if args.tables.schema.is_some() || crate::proof_project::given() {
        // a project also declares tables without the types of all their columns
        let typed = |table: &kumosql_prover::TableSchema| {
            !table.columns.is_empty() && table.columns.iter().all(|c| table.types.contains_key(c))
        };
        let project = crate::proof_project::given();
        facts
            .tables
            .iter()
            .filter(|(_, table)| !project || typed(table))
            .map(|(name, table)| {
                let columns = table
                    .columns
                    .iter()
                    .map(|c| (c.clone(), table.types.get(c).cloned().unwrap_or_default()))
                    .collect();
                (name.clone(), columns)
            })
            .collect()
    } else {
        return Err(bad_args("give a query, or the tables with --schema"));
    };
    if body.is_none() && schema.is_empty() && crate::proof_project::given() {
        return Err(CliError::new(
            ErrorKind::BadInput,
            "the project states the types of all columns for none of its tables: give the types of its sources with --schema",
        ));
    }
    let dataset = generate_synthetic_dataset_with(
        &schema,
        args.seed,
        &options,
        (!facts.is_empty()).then_some(&facts),
    )
    .map_err(|error| match error {
        SyntheticError::UnsupportedType(name) => not_generated(&name),
        SyntheticError::Invalid(_) => {
            CliError::new(ErrorKind::BadInput, "a table has no columns to generate")
        }
    })?;
    Ok(Envelope::new(
        Command::SampleData,
        SampleDataReport {
            seed: dataset.seed,
            data: SampleData {
                tables: dataset
                    .tables
                    .into_iter()
                    .map(|(name, table)| {
                        let columns = table
                            .columns
                            .into_iter()
                            .map(|(name, data_type)| SampleColumn { name, data_type })
                            .collect();
                        (
                            name,
                            SampleTable {
                                columns,
                                rows: table.rows,
                            },
                        )
                    })
                    .collect(),
            },
        },
    ))
}

// --------------------------------------------------------------------------- prove-backend

/// Which prover [`prove_backend`] asks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProofBackend {
    /// The constraint prover alone.
    Algebraic,
    /// The unchanged parts of the two queries are matched and only the changed ones are proven.
    Congruence,
    /// SQLX expressions spelled the same on both sides are read as one unknown value.
    SharedTemplates,
    /// The constraint prover, then SQLSolver when that decides nothing.
    Auto,
    /// The SQLSolver JAR the user installed.
    Sqlsolver,
    /// The `z3` executable the user installed.
    Z3,
}

/// The arguments of [`prove_backend`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProveBackendArgs {
    pub left: String,
    pub right: String,
    pub tables: TableDeclarations,
    pub backend: ProofBackend,
    pub timeout_seconds: u64,
    /// `algebraic`: read sums and products as exact arithmetic.
    pub exact_arithmetic: bool,
    /// `congruence`: assume that an unchanged arbitrary choice picks the same rows on both sides.
    pub shared_choice: bool,
    /// Assume that ties are broken the same way on both sides.
    pub same_tie_breaking: bool,
    /// The row order is part of the result.
    pub ordered: bool,
    /// Output names are not part of the result.
    pub ignore_names: bool,
    /// `algebraic`: read the Spark and Calcite constructs that BigQuery lacks.
    pub extended_syntax: bool,
    /// How hard the built-in provers look for a counterexample.
    pub search: SearchBounds,
}

/// The report of [`prove_backend`].
#[derive(Debug, Clone, Serialize)]
pub struct ProveBackendReport {
    pub backend: ProofBackend,
    /// `proven`, `proven_conditionally`, `not_equivalent` or `unknown`.
    pub status: &'static str,
    pub reason: String,
    pub method: Option<String>,
    pub assumptions: Vec<String>,
    /// Facts that would make the pair equivalent, each with a check query.
    pub conditions: Vec<Condition>,
    pub counterexample: Option<Counterexample>,
    pub diagnostics: Vec<String>,
    pub normalized_left: Option<String>,
    pub normalized_right: Option<String>,
    /// SQL that compares the two results as bags on the data it runs on. It is not run.
    pub verifier_sql: Option<String>,
    pub timed_out: bool,
    /// The prover does not model the input, so a longer run does not help.
    pub unsupported: bool,
    /// A typed reason for `unknown`, from the provers that give one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unknown_reason: Option<VerdictReason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub congruence: Option<CongruenceReport>,
}

/// What `--backend congruence` matched.
#[derive(Debug, Clone, Serialize)]
pub struct CongruenceReport {
    /// Whether the verdict was reached part by part, not by the whole-query proof.
    pub applied: bool,
    pub fallback_reason: Option<String>,
    pub subtrees: Vec<ChangedSubtree>,
    pub shared_nondeterminism: Vec<SharedNondeterminism>,
}

fn status_name(status: EquivalenceStatus) -> &'static str {
    match status {
        EquivalenceStatus::Proven => "proven",
        EquivalenceStatus::NotEquivalent => "not_equivalent",
        EquivalenceStatus::Unknown => "unknown",
    }
}

fn from_equivalence(
    backend: ProofBackend,
    result: EquivalenceResult,
    congruence: Option<CongruenceReport>,
) -> ProveBackendReport {
    ProveBackendReport {
        backend,
        status: status_name(result.status),
        reason: result.reason,
        method: result.proof_method,
        assumptions: result.assumptions,
        conditions: result.conditions,
        counterexample: result.counterexample,
        diagnostics: result.diagnostics,
        normalized_left: result.normalized_left,
        normalized_right: result.normalized_right,
        verifier_sql: result.verifier_sql,
        timed_out: result.timed_out,
        unsupported: result.unsupported,
        unknown_reason: result.unknown_reason,
        congruence,
    }
}

fn from_constraints(backend: ProofBackend, result: SmtEquivalenceResult) -> ProveBackendReport {
    use kumosql_prover::smt::SmtStatus;
    ProveBackendReport {
        backend,
        status: match result.status {
            SmtStatus::Proven => "proven",
            SmtStatus::ProvenConditionally => "proven_conditionally",
            SmtStatus::NotEquivalent => "not_equivalent",
            SmtStatus::Unknown => "unknown",
        },
        reason: result.reason,
        method: result.method,
        assumptions: result.assumptions,
        conditions: result.conditions,
        counterexample: result.counterexample,
        diagnostics: result.diagnostics,
        normalized_left: result.normalized_left,
        normalized_right: result.normalized_right,
        verifier_sql: None,
        timed_out: result.timed_out,
        unsupported: result.unsupported,
        unknown_reason: None,
        congruence: None,
    }
}

/// Ask one prover whether two queries return the same rows.
///
/// `prove` combines the built-in provers and decides what may be admitted. This is the second
/// opinion: one named prover and its own answer. Only `z3`, `sqlsolver` and `auto` start another
/// program, and only one the user installed; a missing one is `unknown` with the reason.
pub fn prove_backend(args: &ProveBackendArgs) -> Result<Envelope<ProveBackendReport>, CliError> {
    let backend = args.backend;
    if args.timeout_seconds == 0 || args.timeout_seconds > MAX_BACKEND_SECONDS {
        return Err(bad_args(format!(
            "--timeout takes 1 to {MAX_BACKEND_SECONDS} seconds"
        )));
    }
    if args.exact_arithmetic && backend != ProofBackend::Algebraic {
        return Err(bad_args("--exact-arithmetic needs --backend algebraic"));
    }
    if args.extended_syntax && backend != ProofBackend::Algebraic {
        return Err(bad_args("--extended-syntax needs --backend algebraic"));
    }
    if args.shared_choice && backend != ProofBackend::Congruence {
        return Err(bad_args("--shared-choice needs --backend congruence"));
    }
    let external = match backend {
        ProofBackend::Auto => Some(Backend::Auto),
        ProofBackend::Sqlsolver => Some(Backend::Sqlsolver),
        ProofBackend::Z3 => Some(Backend::Z3),
        ProofBackend::Algebraic | ProofBackend::Congruence | ProofBackend::SharedTemplates => None,
    };
    if external.is_some() && args.tables.vouches() {
        return Err(bad_args(
            "--facts and --contracts need --backend algebraic, congruence or shared-templates: the other provers read columns and types only",
        ));
    }
    if external.is_some() && (args.same_tie_breaking || args.ordered || args.ignore_names) {
        return Err(bad_args(
            "--same-tie-breaking, --ordered and --ignore-names need --backend algebraic, congruence or shared-templates",
        ));
    }
    if external.is_some() && !args.search.is_default() {
        return Err(bad_args(
            "--search-trials, --search-rows and --search-seed need --backend algebraic, congruence or shared-templates",
        ));
    }
    let timeout = Duration::from_secs(args.timeout_seconds);
    let choices = ProofChoices {
        ordered: args.ordered,
        ignore_names: args.ignore_names,
        extended_syntax: args.extended_syntax,
        same_tie_breaking: args.same_tie_breaking,
        timeout: Some(timeout),
        search: args.search.config()?,
    };
    if backend == ProofBackend::SharedTemplates {
        // The expressions are what this prover is for, so the text is not reduced to a body.
        let options = prove_options(
            declared(args.tables.load(&[&args.left, &args.right])?),
            choices,
        );
        let result = prove_equivalent_shared(&args.left, &args.right, &options);
        return Ok(Envelope::new(
            Command::ProveBackend,
            from_equivalence(backend, result, None),
        ));
    }
    let (left, right) = if args.extended_syntax {
        // The strict parser refuses this syntax, so the prover reads the text itself.
        (Cow::from(&args.left), Cow::from(&args.right))
    } else {
        comparison_pair(["LEFT", "RIGHT"], &args.left, &args.right)?
    };
    let schema = declared(args.tables.load(&[&left, &right])?);
    let mut report = if let Some(external) = external {
        let mut tables = SqlSolverSchema::new();
        for (name, table) in schema.iter().flat_map(|s| &s.tables) {
            tables.add_table(
                name,
                table
                    .columns
                    .iter()
                    .map(|c| (c.clone(), table.types.get(c).cloned())),
            );
        }
        let result = prove_equivalent_with_backend(
            &left,
            &right,
            (!tables.is_empty()).then_some(&tables),
            external,
            timeout,
            &JavaRunner,
            None,
        );
        from_constraints(backend, result)
    } else if backend == ProofBackend::Congruence {
        let options = CongruenceOptions::new(prove_options(schema, choices))
            .with_shared_choice(args.shared_choice);
        let result = prove_by_congruence(&left, &right, &options);
        let congruence = CongruenceReport {
            applied: result.congruence,
            fallback_reason: result.fallback_reason,
            subtrees: result.subtrees,
            shared_nondeterminism: result.shared_nondeterminism,
        };
        from_equivalence(backend, result.result, Some(congruence))
    } else {
        let options = SmtOptions {
            schema: schema.as_ref(),
            ignore_row_order: !choices.ordered,
            compare_names: !choices.ignore_names,
            counterexamples: true,
            conditional: true,
            search: choices.search,
            exact_arithmetic: args.exact_arithmetic,
            timeout: choices.timeout,
            same_tie_breaking: choices.same_tie_breaking,
        };
        let prove = if choices.extended_syntax {
            prove_equivalent_smt_extended
        } else {
            prove_equivalent_smt
        };
        from_constraints(backend, prove(&left, &right, &options))
    };
    if report.verifier_sql.is_none() {
        report.verifier_sql = build_bag_verifier_sql(&left, &right);
    }
    Ok(Envelope::new(Command::ProveBackend, report))
}

// --------------------------------------------------------------------------- rewrite-rules

/// One rule of `rewrite`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RewriteRuleInfo {
    /// What `rewrite --rule` takes.
    pub name: String,
    /// Whether `rewrite` runs it without `--rule`.
    pub default: bool,
}

/// One cost rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CostRuleInfo {
    pub id: &'static str,
    pub name: &'static str,
    /// `shipped` or `not_implemented`.
    pub state: &'static str,
    pub safe_when: &'static str,
    /// `proven` or `review`.
    pub requires: &'static str,
}

/// The report of [`rewrite_rules`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RewriteRulesReport {
    /// The rules of `rewrite`, in the order they run; the opt-in ones last.
    pub rewrite: Vec<RewriteRuleInfo>,
    /// The rules of `optimize`, in the order they are tried.
    pub optimize: Vec<&'static str>,
    /// The SQLFluff rules of `fix`.
    pub fix: Vec<&'static str>,
    /// Rules that lower cost, the planned ones included.
    pub cost: Vec<CostRuleInfo>,
    /// The SQLFluff layout and capitalisation rules of `format`, which a `.sqlfluff` selects.
    pub format: Vec<kumosql_sql::formatting::FormatRule>,
}

/// List the rules that `rewrite`, `optimize`, `fix` and `format` know.
pub fn rewrite_rules() -> Envelope<RewriteRulesReport> {
    let order = kumosql_rewrite::canonical_rule_order();
    let opt_in: Vec<String> = kumosql_rewrite::available_rules()
        .into_iter()
        .filter(|name| !order.contains(name))
        .collect();
    let named = |names: Vec<String>, default| {
        names
            .into_iter()
            .map(move |name| RewriteRuleInfo { name, default })
    };
    Envelope::new(
        Command::RewriteRules,
        RewriteRulesReport {
            rewrite: named(order, true).chain(named(opt_in, false)).collect(),
            optimize: kumosql_rewrite::query_optimizer::rules()
                .into_iter()
                .map(|(name, _)| name)
                .collect(),
            fix: kumosql_rewrite::FIX_RULES.to_vec(),
            cost: kumosql_rewrite::cost_rule_catalog()
                .into_iter()
                .map(|rule| CostRuleInfo {
                    id: rule.id,
                    name: rule.name,
                    state: rule.state,
                    safe_when: rule.safe_when,
                    requires: rule.requires,
                })
                .collect(),
            format: kumosql_sql::formatting::format_rules(),
        },
    )
}

/// One query tool with its arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueryTool {
    /// [`optimize_sql`].
    Optimize(OptimizeArgs),
    /// [`canonicalize`].
    Canonicalize(CanonicalizeArgs),
    /// [`difference`].
    Difference(DifferenceArgs),
    /// [`certificate`].
    Certificate(CertificateArgs),
    /// [`sample_check`].
    SampleCheck(SampleCheckArgs),
    /// [`sample_data`].
    SampleData(SampleDataArgs),
    /// [`prove_backend`].
    ProveBackend(ProveBackendArgs),
    /// [`rewrite_rules`].
    RewriteRules,
    /// [`crate::mine_facts`], with the SQL of the check.
    MineFacts(String),
}

impl QueryTool {
    pub(crate) fn run(&self, pretty: bool) -> Output {
        match self {
            Self::Optimize(args) => Output::document(optimize_sql(args), pretty),
            Self::Canonicalize(args) => Output::document(canonicalize(args), pretty),
            Self::Difference(args) => Output::document(difference(args), pretty),
            Self::Certificate(args) => Output::document(certificate(args), pretty),
            Self::SampleCheck(args) => Output::document(sample_check(args), pretty),
            Self::SampleData(args) => Output::document(sample_data(args), pretty),
            Self::ProveBackend(args) => Output::document(prove_backend(args), pretty),
            Self::RewriteRules => Output::document(Ok(rewrite_rules()), pretty),
            Self::MineFacts(sql) => Output::document(crate::mine_facts(sql), pretty),
        }
    }
}
