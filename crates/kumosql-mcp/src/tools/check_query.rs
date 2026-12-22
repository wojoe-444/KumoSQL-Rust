//! `check_query`: is this draft sound before I run it?
//!
//! One call on a draft `SELECT` written against the project's tables:
//!
//! * **static**: BigQuery-specific text checks (a reserved word as an alias, `NOT IN` with NULL, a
//!   CASE branch no row reaches, ...), the nine rules of `kumosql-types`, `partition_pruning`
//!   among them: a filter on a partitioned table BigQuery cannot prune with (an error when the
//!   table requires a partition filter), the partitioning read from the schema snapshot, the
//!   model's Dataform config and the saved table metadata, and never guessed;
//! * **types**: the output columns and their types, the errors the query certainly has, and
//!   operands with no common type; a column whose type is unknown is listed, never passed;
//! * **ties**: places where the result can change from run to run because rows tie, judged with
//!   the grain of the project's tables as unique keys;
//! * **fan_out**: joins that can multiply rows, judged from the grain of the joined tables (or a
//!   stated grain, or a saved key measurement), with the exact `join_profile` call otherwise;
//! * **parse**: whether KumoSQL reads the draft as BigQuery does (a misread is the first finding);
//! * **column_meaning**: declared time zones and scales (`kumosql-pipeline`'s lint);
//! * **ratio**: an `AVG` or `SUM` of a ratio (a division, `SAFE_DIVIDE`, `IEEE_DIVIDE` or an
//!   `AVG`), followed through CTEs, subqueries and models (`kumosql-types`'s `ratio_check`), with
//!   the ratio of sums to use;
//! * **facts**: never-NULL output columns, unique sets and the row count, each with its source;
//! * **deployed tables**: a table missing from the schema snapshot, a column the deployed table lacks;
//! * **BigQuery dry run**: only with `dry_run=true` and an explicit `project` (free; nothing is billed).
//!
//! Every finding names its fix; "no problems found" means the checks that ran found none.

use std::collections::{BTreeSet, HashMap};

use kumosql_analysis::data_profile::lookup;
use kumosql_analysis::table_profile::profile_query;
use kumosql_sql::ast::{
    BinaryOperator, Expr, Join, JoinConstraint, JoinKind, ObjectName, Query, Select, SelectItem,
    SetExpr, Statement, TableFactor, TableWithJoins, WildcardOptions,
};
use kumosql_types::{
    check_operands, infer_ast, run_static_checks, FindingCode, StaticCheckContext,
    StaticCheckResult, StaticFinding, TypeCatalog,
};

use crate::answer::{clip, Answer, Listing, ToolError};
use crate::facts::column_parts;
use crate::json::J;
use crate::project::Project;
use crate::reasons::{bare, explain};
use crate::registry::{boolean, string, Args, Tool};
use crate::warehouse::{human, thousands};

const MAX_SQL: usize = 50_000;
const PAGE: usize = 50;

pub fn tool() -> Tool {
    Tool {
        name: "check_query",
        title: "Check a draft query",
        description: "Is this draft sound before I run it? One call: BigQuery-specific static mistakes (a reserved word as an alias, NOT IN \
with NULL, an unreachable CASE branch, ...), the output column types and any certain errors, places where ties make the result change \
from run to run, joins that can multiply rows (judged from the grain of the joined tables), whether KumoSQL reads the SQL as BigQuery \
does, an AVG or SUM of a ratio (with the ratio of sums to use), a filter on a partitioned table BigQuery cannot prune with, the deployed \
tables (schema snapshot), and, only when dry_run=true and a project is given, BigQuery's \
free dry run (estimated bytes against the byte cap). Every finding names its fix; what could not be checked is listed with the reason. \
Without dry_run it never touches the network.",
        properties: vec![
            ("sql", string("One SELECT as SQL or Dataform SQLX. No project required. Without one, literal ref/resolve names are used as written.")),
            ("dry_run", boolean("Also ask BigQuery to plan the query (free, reads no data). Needs project. Default false.")),
            ("project", string("With dry_run: the BigQuery project billed for the dry run. Never guessed.")),
            ("refresh", boolean("With dry_run: ask BigQuery again rather than answer from memory. Default false.")),
            ("self_table", string("The project table ${self()} stands for in the draft (optional; without it ${self()} is not read).")),
        ],
        required: &["sql"],
        open_world: true,
        run,
        assets: None,
    }
}

fn type_fix(code: FindingCode) -> &'static str {
    match code {
        FindingCode::UnknownColumn => "Use a column the table has: describe_table table=... lists them.",
        FindingCode::UnknownTable => "Use a table of the project (find_tables looks for one).",
        FindingCode::AmbiguousColumn => "Qualify the column with its table alias (alias.column).",
        FindingCode::SetOperationWidth => "Make every branch of the UNION/INTERSECT/EXCEPT select the same number of columns.",
        FindingCode::SetOperationType => "CAST the columns of the branches to one common type, e.g. CAST(branch_column AS STRING) in the branch that differs.",
        FindingCode::InvalidFieldAccess => "Check that the column is a STRUCT with that field; describe_table shows the columns.",
        FindingCode::StarExceptMissing => "Remove that name from EXCEPT/REPLACE, or correct its spelling.",
        _ => "Correct the expression it names.",
    }
}

fn finding(check: &str, what: impl AsRef<str>, fix: impl AsRef<str>) -> J {
    crate::obj! {"check" => check, "what" => clip(what.as_ref(), 260), "fix" => clip(fix.as_ref(), 220)}
}

/// The draft parsed once, with the project tables it reads.
pub struct Draft {
    pub sql: String,
    pub query: Query,
    /// Spelling in the draft (lower case) -> project key, or `None` when the project does not define it.
    pub tables: Vec<(String, Option<String>)>,
    pub assumptions: Vec<String>,
    pub pointers: Vec<String>,
    /// Unique keys the caller states, by table name. The fan-out check trusts them.
    pub stated_keys: Vec<(String, Vec<Vec<String>>)>,
}

/// What [`Draft::checks`] found, as rows for a caller's own report.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DraftChecks {
    /// Problems: `parse`, `fan_out`, `zones`, `scale` and `deployed`.
    pub findings: Vec<StaticFinding>,
    /// What is right only when it is meant: `ratio` and `time_zone_default`.
    pub cautions: Vec<StaticFinding>,
    /// Ratios that are averaged or summed at the grain they were computed at.
    pub notes: Vec<String>,
    /// The keys the fan-out check relied on, with who states each.
    pub assumptions: Vec<String>,
    /// What could not be checked, with the reason.
    pub gaps: Vec<(String, String)>,
}

/// The query body of a draft, each reference to a table read as that table of the project (see
/// [`crate::sqltext`]). Any other template expression is refused.
pub fn draft_body(p: &Project, text: &str, self_table: Option<&str>) -> Result<String, ToolError> {
    let (sql, _) = crate::sqltext::draft_sql(p, text, self_table, &mut Answer::new(""))?;
    if sql.contains("${") {
        return Err(ToolError::new(TEMPLATE_LEFT));
    }
    Ok(sql)
}

/// The refusal of [`draft_body`] for a template expression that names no table.
pub const TEMPLATE_LEFT: &str = "the draft contains template expressions, which are not SQL";

impl Draft {
    /// Parse one `SELECT` and look its tables up in the project.
    pub fn parse(p: &Project, sql: &str) -> Result<Self, String> {
        parse_draft(p, sql)
    }

    /// The static checks, with the columns, NULL modes and partitioning of the project.
    pub fn static_report(&self, p: &Project) -> StaticCheckResult {
        static_report(p, self)
    }

    /// The columns and types of the project tables the draft reads, by the names it gives them.
    pub fn type_catalog(&self, p: &Project) -> TypeCatalog {
        let pairs = self
            .tables
            .iter()
            .filter_map(|(s, k)| k.as_deref().map(|k| (s.as_str(), k)));
        p.column_types().catalog_of(pairs)
    }

    /// One unique key of each project table whose grain is known, by the names the draft and the
    /// project give the table.
    pub fn grain_keys(&self, p: &Project) -> HashMap<String, Vec<Vec<String>>> {
        let mut keys = HashMap::new();
        for (spelled, key) in &self.tables {
            let Some(key) = key else { continue };
            if let Some(grain) = p.grain_keys(key).filter(|g| !g.is_empty()) {
                keys.insert(spelled.clone(), vec![grain.clone()]);
                keys.insert(key.clone(), vec![grain]);
            }
        }
        keys
    }

    /// Every check of `check_query` but the static ones, types and ties: whether the draft reads
    /// one way, joins that repeat rows, re-aggregated ratios, declared time zones and scales, and
    /// with a schema snapshot the deployed tables.
    pub fn checks(&mut self, p: &Project) -> DraftChecks {
        let mut out = DraftChecks::default();
        let (rows, gap) = parse_rows(self);
        out.findings.extend(rows.iter().map(row));
        out.gaps.extend(gap);
        let (rows, gaps) = fan_out(p, self);
        out.findings.extend(rows.iter().map(row));
        out.gaps.extend(gaps);
        let (rows, gaps) = column_meaning(p, self);
        for found in rows.iter().map(row) {
            if found.check == "time_zone_default" {
                out.cautions.push(found);
            } else {
                out.findings.push(found);
            }
        }
        let (rows, notes, ratio_gaps) = ratio_findings(p, self);
        out.cautions.extend(rows.iter().map(row));
        out.notes = notes;
        if !p.draft_only {
            // without a project every column lacks a declared zone, scale and meaning
            out.gaps.extend(gaps);
            out.gaps.extend(ratio_gaps);
            out.gaps.extend(table_gaps(p, self));
        }
        if p.settings.schema_snapshot.is_some() {
            let deployed = crate::tools::deployed::check_draft(p, self);
            out.findings.extend(deployed.findings.iter().map(row));
            out.gaps.extend(deployed.gaps);
        }
        for assumed in &self.assumptions {
            if !out.assumptions.contains(assumed) {
                out.assumptions.push(assumed.clone());
            }
        }
        out
    }
}

/// A finding of the answer as a typed row.
fn row(finding: &J) -> StaticFinding {
    let text = |name: &str| {
        finding
            .get(name)
            .and_then(J::as_str)
            .unwrap_or_default()
            .to_string()
    };
    StaticFinding {
        check: text("check"),
        what: text("what"),
        fix: text("fix"),
    }
}

impl Draft {
    pub fn keys(&self) -> BTreeSet<String> {
        self.tables.iter().filter_map(|(_, k)| k.clone()).collect()
    }

    pub fn key_of(&self, spelled: &str) -> Option<&str> {
        let spelled = spelled.to_lowercase();
        self.tables
            .iter()
            .find(|(s, _)| *s == spelled)
            .and_then(|(_, k)| k.as_deref())
    }
}

fn parse_draft(p: &Project, sql: &str) -> Result<Draft, String> {
    let statements = kumosql_sql::parse_statements(sql).map_err(|e| clip(&e.to_string(), 230))?;
    if statements.len() != 1 {
        return Err("the draft must be one statement".into());
    }
    let query = match statements.into_iter().next() {
        Some(Statement::Query(q)) => *q,
        Some(other) => {
            let name = format!("{other:?}");
            let kind = name
                .split(['(', ' ', '{'])
                .next()
                .unwrap_or("statement")
                .to_uppercase();
            return Err(format!("the draft must be a SELECT query, not {kind}"));
        }
        None => return Err("the draft is empty".into()),
    };
    let mut tables: Vec<(String, Option<String>)> = Vec::new();
    for name in query.referenced_tables() {
        let spelled: Vec<String> = [
            name.project.clone(),
            name.dataset.clone(),
            Some(name.name.clone()),
        ]
        .into_iter()
        .flatten()
        .collect();
        let spelled = spelled.join(".").to_lowercase();
        if tables.iter().any(|(s, _)| *s == spelled) {
            continue;
        }
        let key = p.resolve(&spelled).0.filter(|k| p.tables().contains(k));
        tables.push((spelled, key));
    }
    Ok(Draft {
        sql: sql.to_string(),
        query,
        tables,
        assumptions: Vec::new(),
        pointers: Vec::new(),
        stated_keys: Vec::new(),
    })
}

/// Misreads of the draft, and why the check could not run.
fn parse_rows(draft: &Draft) -> (Vec<J>, Option<(String, String)>) {
    let parse = crate::parsecheck::check(&draft.query);
    let findings = parse
        .misreads
        .iter()
        .map(|m| {
            finding(
                "parse",
                format!("{m}; the other checks read KumoSQL's version"),
                "Add parentheses so there is only one way to read it.",
            )
        })
        .collect();
    let gap = parse
        .unchecked
        .map(|why| ("parse check (KumoSQL against BigQuery)".to_string(), why));
    (findings, gap)
}

/// Findings, and what could not be checked with the reason.
type Checked = (Vec<J>, Vec<(String, String)>);

/// The lint of declared time zones and scales.
fn column_meaning(p: &Project, draft: &Draft) -> Checked {
    let lint = kumosql_pipeline::lint_query(&p.pipeline, &draft.sql);
    let findings = lint
        .findings
        .iter()
        .map(|f| {
            let fix = match f.rule.as_str() {
                "zones" => "Convert one side to the other's zone, or correct the declaration.",
                "time_zone_default" => "Pass the zone explicitly.",
                "scale" => "Remove the factor, or fix the declaration.",
                _ => "Check the declared column facts.",
            };
            finding(&f.rule, format!("{} ({})", f.message, clip(&f.at, 60)), fix)
        })
        .collect();
    (findings, lint.not_checked)
}

/// What the project cannot say about the tables the draft reads.
fn table_gaps(p: &Project, draft: &Draft) -> Vec<(String, String)> {
    let mut gaps = Vec::new();
    let outside: Vec<&String> = draft
        .tables
        .iter()
        .filter(|(_, k)| k.is_none())
        .map(|(s, _)| s)
        .collect();
    if !outside.is_empty() {
        let mut names: Vec<String> = outside.iter().take(3).map(|s| s.to_string()).collect();
        if outside.len() > 3 {
            names.push("...".into());
        }
        gaps.push((
            format!(
                "{} table{} not in the project: {}",
                outside.len(),
                crate::answer::plural(outside.len()),
                names.join(", ")
            ),
            "their columns, types and grain are unknown, so checks that need them were skipped"
                .into(),
        ));
    }
    for key in draft.keys() {
        for note in kumosql_pipeline::project_checks::table_notes(&p.pipeline, &key) {
            gaps.push((
                format!("{}: {}", bare(&key), clip(&note, 120)),
                "the repository cannot vouch for this table's rows".into(),
            ));
        }
        if !p.is_model(&key) {
            gaps.push((
                format!(
                    "{}: a declared source the project does not build",
                    bare(&key)
                ),
                "whether it exists in the warehouse is not checked".into(),
            ));
        }
    }
    gaps
}

fn run(p: &Project, args: &Args) -> Result<Answer, ToolError> {
    let sql = args.str("sql").unwrap_or_default();
    if sql.len() > MAX_SQL {
        return Err(ToolError::new(
            "the query is too long (50,000 characters at most)",
        ));
    }
    let want_dry = args.flag("dry_run");
    let project = args.str("project").map(str::trim).unwrap_or("");
    if want_dry && project.is_empty() {
        return Err(ToolError::new("dry_run needs an explicit project")
            .with_next("Pass project=<the BigQuery project to bill>; it is not guessed. Leave dry_run out to check offline."));
    }
    if !project.is_empty() && !want_dry {
        return Err(ToolError::new("project is only used with dry_run=true")
            .with_next("Pass dry_run=true to ask BigQuery for a dry run, or leave project out."));
    }
    if args.flag("refresh") && !want_dry {
        return Err(
            ToolError::new("refresh is only used with dry_run=true").with_next(
                "Pass dry_run=true and project=... to ask BigQuery again, or leave refresh out.",
            ),
        );
    }
    let offset = args.offset();
    let mut answer = Answer::new("");
    let (sql, refs) = crate::sqltext::draft_sql(p, sql, args.str("self_table"), &mut answer)?;
    if sql.contains("${") {
        let left = crate::sqltext::leftover(&sql);
        answer.summary = format!(
            "Cannot check the draft: it contains Dataform ${{...}} expressions other than ref() ({}).",
            left.join(", ")
        );
        answer.field("verdict", "cannot_check");
        answer.list(
            "findings",
            Listing::new(vec![finding(
                "syntax",
                "the draft contains template expressions, which are not SQL",
                "Write the SQL they stand for; only ${ref(\"table\")} and ${ref(\"dataset\", \"table\")} are read (and ${self()} with self_table).",
            )])
            .primary(),
        );
        answer.unknown("every check", "they need SQL with real table names");
        answer.next("Replace the expression with the SQL it compiles to and ask again.");
        return Ok(answer);
    }
    if !refs.is_empty() {
        answer.field("refs_read_as", refs);
    }
    let mut draft = match parse_draft(p, &sql) {
        Ok(d) => d,
        Err(error) => {
            // a reserved word used as an alias stops the parse; the static checks still read the text
            let early = run_static_checks(&sql, &StaticCheckContext::new());
            if !early.findings.is_empty() {
                let findings: Vec<J> = early
                    .findings
                    .iter()
                    .map(|f| finding(&f.check, &f.what, &f.fix))
                    .collect();
                answer.summary = format!(
                    "{} problem{} found (static); fix {} first: the other checks need a query that parses.",
                    findings.len(),
                    crate::answer::plural(findings.len()),
                    if findings.len() == 1 { "it" } else { "them" }
                );
                answer.field("verdict", "problems_found");
                answer.field("checked", vec!["static"]);
                answer.count("findings", findings.len());
                answer.list("findings", Listing::new(findings).primary().keep(1));
                answer.unknown(
                    "types, ties, fan-out and the other checks",
                    format!("not checked: {}", clip(&error, 160)),
                );
                answer.next("Apply the fix of the first finding (quote the word with backticks or rename it), then run check_query again.");
                return Ok(answer);
            }
            answer.summary = "Cannot check the draft: it does not parse as one SELECT.".into();
            answer.field("verdict", "cannot_check");
            answer.list(
                "findings",
                Listing::new(vec![finding(
                    "syntax",
                    error,
                    "Fix the syntax it points at; BigQuery GoogleSQL, one SELECT statement.",
                )])
                .primary(),
            );
            answer.unknown("every check", "they need a query that parses");
            answer.next("Correct the SQL and ask again.");
            return Ok(answer);
        }
    };

    let mut findings: Vec<J> = Vec::new();
    let mut gaps: Vec<(String, String)> = Vec::new();
    let mut checked: Vec<&str> = Vec::new();

    // parse check first: a misread puts every other finding in doubt
    let (misreads, unread) = parse_rows(&draft);
    findings.extend(misreads);
    match unread {
        Some(gap) => gaps.push(gap),
        None => checked.push("parse"),
    }

    // static checks
    let (static_findings, static_gaps) = static_checks(p, &draft);
    findings.extend(static_findings);
    gaps.extend(static_gaps);
    checked.push("static");

    // types
    let (type_findings, mut columns, type_gaps, types_checked) = type_findings(p, &draft);
    findings.extend(type_findings);
    gaps.extend(type_gaps);
    if types_checked {
        checked.push("types");
    }

    // ties
    let (tie_findings, tie_gaps, tie_facts) = tie_findings(p, &draft);
    findings.extend(tie_findings);
    gaps.extend(tie_gaps);
    checked.push("ties");

    // fan-out
    let (fan_findings, fan_gaps) = fan_out(p, &mut draft);
    findings.extend(fan_findings);
    gaps.extend(fan_gaps);
    checked.push("fan_out");

    // declared column meaning
    let (lint_findings, lint_gaps) = column_meaning(p, &draft);
    findings.extend(lint_findings);
    gaps.extend(lint_gaps);
    checked.push("column_meaning");

    // re-aggregated ratios: a caution naming SUM(numerator) / SUM(denominator); same grain is a note
    let (ratio_findings, notes, ratio_gaps) = ratio_findings(p, &draft);
    findings.extend(ratio_findings);
    gaps.extend(ratio_gaps);
    checked.push("ratio");
    if !notes.is_empty() {
        answer.list("notes", Listing::new(notes));
    }

    // BigQuery: only on request
    let mut dry_fields: Option<J> = None;
    if want_dry {
        match &p.settings.warehouse {
            None => gaps.push((
                "BigQuery dry run".into(),
                "not checked: this server has no BigQuery connection (built without the bigquery feature or started with --offline)".into(),
            )),
            Some(warehouse) => match warehouse.dry_run(&draft.sql, project) {
                Err(e) => gaps.push(("BigQuery dry run".into(), format!("not checked: {}", clip(&e, 200)))),
                Ok(result) => {
                    checked.push("dry_run");
                    if result.ok {
                        let estimate = result.total_bytes_processed.unwrap_or(0);
                        let cap = warehouse.byte_cap;
                        if estimate > cap {
                            findings.insert(
                                0,
                                finding(
                                    "dry_run",
                                    format!("BigQuery estimates {} ({} bytes), over the byte cap of {}", human(estimate), thousands(estimate), human(cap)),
                                    "Name the columns instead of * (or drop columns not used), then filter on the partition column; LIMIT does not cut bytes. The cap is the budget owner's decision in Settings → Scopes.",
                                ),
                            );
                        }
                        dry_fields = Some(crate::obj! {"estimated_bytes" => estimate, "byte_cap" => cap});
                        if !result.schema.is_empty() {
                            columns = result.schema.iter().map(|f| clip(&format!("{} {}", f.name, f.describe()), 90)).collect();
                            gaps.retain(|(what, _)| !what.ends_with("output column types"));
                            answer.field("column_types_from", "BigQuery dry run");
                        }
                    } else {
                        let reason = result.error_reason.clone().unwrap_or_default();
                        let message = result.error_message.clone().unwrap_or_else(|| "BigQuery rejected the query".into());
                        let check = if reason.eq_ignore_ascii_case("accessDenied") { "access" } else { "dry_run" };
                        let fix = if check == "access" {
                            "Ask for read access to the table it names (or use a table you can read); the message also covers a table that does not exist in that location."
                        } else {
                            "Fix what BigQuery names, then ask again."
                        };
                        findings.insert(0, finding(check, format!("BigQuery rejects the query: {message}"), fix));
                    }
                }
            },
        }
    } else {
        gaps.push((
            "estimated bytes and source access".into(),
            "not checked: no connection (dry_run=true project=... asks BigQuery for a free dry run that reads no data)".into(),
        ));
    }

    gaps.extend(table_gaps(p, &draft));
    let deployed = crate::tools::deployed::check_draft(p, &draft);
    findings.extend(deployed.findings);
    let mut ordered_gaps: Vec<(String, String)> = deployed.gaps.iter().take(1).cloned().collect();
    ordered_gaps.extend(gaps);
    ordered_gaps.extend(deployed.gaps.iter().skip(1).cloned());

    if !tie_facts.is_empty() {
        answer.field("ties_judged_assuming", tie_facts.join("; "));
    }
    if !draft.assumptions.is_empty() {
        let mut unique: Vec<String> = Vec::new();
        for a in &draft.assumptions {
            if !unique.contains(a) {
                unique.push(a.clone());
            }
        }
        unique.truncate(3);
        answer.field("fan_out_judged_assuming", unique);
    }
    let mut facts = crate::facts::query_facts(&draft.query).lines(None);
    for key in draft.keys() {
        let disagree = crate::facts::snapshot_disagreements(p, &key);
        if !disagree.is_empty() {
            facts.push(format!(
                "{}: {} NULLABLE in the schema snapshot, but its model's query never writes NULL ({}); the checks used the snapshot",
                bare(&key),
                disagree.join(", "),
                crate::facts::INFERRED
            ));
        }
    }

    let mut counts: Vec<(String, usize)> = Vec::new();
    for f in &findings {
        let check = f
            .get("check")
            .and_then(J::as_str)
            .unwrap_or("other")
            .to_string();
        match counts.iter_mut().find(|(c, _)| *c == check) {
            Some((_, n)) => *n += 1,
            None => counts.push((check, 1)),
        }
    }
    answer.field(
        "verdict",
        if findings.is_empty() {
            "no_problems_found"
        } else {
            "problems_found"
        },
    );
    answer.field(
        "checked",
        checked.iter().map(|c| c.to_string()).collect::<Vec<_>>(),
    );
    if let Some(dry) = dry_fields {
        answer.field("dry_run", dry);
    }
    answer.count("findings", findings.len());
    for (check, n) in &counts {
        answer.count(check, *n);
    }
    answer.count("output_columns", columns.len());
    answer.count("not_checked", ordered_gaps.len());
    let first_check = findings
        .first()
        .and_then(|f| f.get("check"))
        .and_then(J::as_str)
        .map(str::to_string);
    answer.list(
        "findings",
        Listing::page(&findings, offset, PAGE).primary().keep(1),
    );
    answer.list("columns", Listing::new(columns.clone()));
    answer.list(
        "facts",
        Listing::new(facts.into_iter().map(|f| clip(&f, 200)).collect::<Vec<_>>()).optional(),
    );
    for (what, reason) in &ordered_gaps {
        answer.unknown(clip(what, 160), clip(reason, 200));
    }
    for step in &deployed.next {
        answer.next(step.clone());
    }
    if let Some(check) = first_check {
        let parts: Vec<String> = counts.iter().map(|(c, n)| format!("{n} {c}")).collect();
        answer.summary = format!(
            "{} problem{} found ({}); each names its fix.",
            findings.len(),
            crate::answer::plural(findings.len()),
            parts.join(", ")
        );
        answer.next(format!(
            "Apply the fix of the first finding ({check}), then run check_query again."
        ));
    } else {
        let mut ran = checked.join(", ");
        if !checked.contains(&"types") {
            ran.push_str("; types could NOT be checked, their columns have no known type");
        }
        answer.summary = format!(
            "No problems found by the checks that ran ({ran}); {} thing{} not checked. This is not a guarantee the query is correct.",
            ordered_gaps.len(),
            crate::answer::plural(ordered_gaps.len())
        );
        if checked.contains(&"dry_run") {
            answer.next("Run the query once the estimate is acceptable; compare_queries tells whether a rewrite of it is the same query.");
        } else if want_dry {
            answer.next(
                "BigQuery was not reached (see unknown); fix that and ask again with dry_run=true.",
            );
        } else {
            answer.next("Add dry_run=true and project=... to have BigQuery plan it (free) and return the real column types.");
        }
    }
    if let Some(pointer) = draft.pointers.first() {
        answer.next(format!(
            "{pointer} (no connection: it returns the plan; with project=... a dry-run byte count; run=true to run) measures whether the join multiplies rows."
        ));
    }
    Ok(answer)
}

// ------------------------------------------------------------------ static checks

fn static_checks(p: &Project, draft: &Draft) -> Checked {
    let result = static_report(p, draft);
    let findings = result
        .findings
        .iter()
        .map(|f| finding(&f.check, &f.what, &f.fix))
        .collect();
    (findings, result.gaps)
}

fn static_report(p: &Project, draft: &Draft) -> StaticCheckResult {
    let mut ctx = StaticCheckContext::new();
    let mut owners: HashMap<String, String> = HashMap::new();
    for (spelled, key) in &draft.tables {
        if let Some(key) = key {
            let columns = p.columns_of(key);
            let names: Vec<&str> = columns.iter().map(String::as_str).collect();
            ctx = ctx
                .with_table(spelled, &names)
                .with_table(&key.to_lowercase(), &names);
            owners.insert(spelled.clone(), key.clone());
            owners.insert(key.to_lowercase(), key.clone());
        }
    }
    // the partitioning of each project table the draft reads (snapshot, Dataform config, saved
    // table metadata); a table whose partitioning is not known is not judged
    let spelled: HashMap<String, String> = owners.clone();
    let mut ctx = ctx
        .with_nullability(move |table: &str, column: &str| {
            let key = owners.get(&table.replace('`', "").to_lowercase())?;
            p.column_is_nullable(key, column)
        })
        .with_partitioning(move |table: &kumosql_sql::ast::TableName| {
            let written = table.dotted().replace('`', "").to_lowercase();
            match spelled
                .get(&written)
                .cloned()
                .or_else(|| p.resolve(&written).0)
            {
                Some(key) => crate::context::partitioning(p, &key),
                // a table outside the project: only its saved BigQuery metadata can say
                None if p.draft_only => None,
                None => crate::context::saved_partitioning(p, &written),
            }
        });
    ctx.variables = kumosql_types::partition_pruning::declared_variables([draft.sql.as_str()]);
    run_static_checks(&draft.sql, &ctx)
}

// ------------------------------------------------------------------ types

/// Findings, output columns, what could not be typed, and whether types were checked at all.
type TypeOutcome = (Vec<J>, Vec<String>, Vec<(String, String)>, bool);

fn type_findings(p: &Project, draft: &Draft) -> TypeOutcome {
    let types = p.column_types();
    let catalog = draft.type_catalog(p);
    let typed = infer_ast(&draft.query, &catalog);
    let mut findings: Vec<J> = typed
        .findings
        .iter()
        .filter(|f| f.code != FindingCode::UnknownTable)
        .map(|f| finding("types", clip(&f.message, 160), type_fix(f.code)))
        .collect();
    let mut gaps: Vec<(String, String)> = Vec::new();
    let Some(output) = &typed.columns else {
        gaps.push((
            "output column types".into(),
            clip(
                typed
                    .error
                    .as_deref()
                    .unwrap_or("the query could not be typed"),
                160,
            ),
        ));
        return (findings, Vec::new(), gaps, false);
    };
    let operands = check_operands(&draft.query, &typed);
    findings.extend(
        operands
            .findings
            .iter()
            .map(|f| finding("types", &f.what, &f.fix)),
    );
    let mut labelled: Vec<(String, String)> = Vec::new();
    for unknown in &operands.unknown {
        let (label, reason) = match &unknown.table {
            None => (
                unknown.column.clone(),
                "which table it belongs to could not be told, so its type was not looked up"
                    .to_string(),
            ),
            Some(table) => match draft
                .key_of(table)
                .map(str::to_string)
                .or_else(|| p.resolve(table).0)
            {
                Some(key) => (
                    format!("{}.{}", bare(&key), unknown.column),
                    types.reason(&key, &unknown.column, p.is_model(&key)),
                ),
                None => continue,
            },
        };
        if !labelled.iter().any(|(l, _)| *l == label) {
            labelled.push((label, reason));
        }
    }
    if !labelled.is_empty() && labelled.len() <= 3 {
        for (label, reason) in &labelled {
            gaps.push((format!("types of {label} unknown"), reason.clone()));
        }
    } else if !labelled.is_empty() {
        let names: Vec<&str> = labelled.iter().take(3).map(|(l, _)| l.as_str()).collect();
        gaps.push((
            format!(
                "types of {} columns unknown ({}, ...)",
                labelled.len(),
                names.join(", ")
            ),
            clip(&labelled[0].1, 160),
        ));
    }
    if operands.unnamed > 0 {
        gaps.push((
            format!(
                "{} comparison{} or calls on values of unknown type",
                operands.unnamed,
                crate::answer::plural(operands.unnamed)
            ),
            "an operand is computed from something whose type is not known, so it was not compared"
                .into(),
        ));
    }
    let mut columns = Vec::new();
    let mut unknown_types = 0;
    for c in output {
        let name = c.name.clone().unwrap_or_else(|| "(unnamed)".into());
        match &c.ty {
            Some(t) if t.is_complete() => columns.push(clip(&format!("{name} {t}"), 90)),
            Some(t) => {
                unknown_types += 1;
                columns.push(clip(&format!("{name} {t}"), 90));
            }
            None => {
                unknown_types += 1;
                columns.push(clip(&format!("{name} ?"), 90));
            }
        }
    }
    if unknown_types > 0 {
        gaps.push((
            format!("{unknown_types} of {} output column types", columns.len()),
            "they read columns without a known type (a schema snapshot or a dry run gives them)"
                .into(),
        ));
    }
    let checked = !(operands.undecided > 0 && operands.decided == 0 && typed.findings.is_empty());
    (findings, columns, gaps, checked)
}

// ------------------------------------------------------------------ ties

fn tie_findings(p: &Project, draft: &Draft) -> (Vec<J>, Vec<(String, String)>, Vec<String>) {
    let keys = draft.grain_keys(p);
    let mut facts = Vec::new();
    for (_, key) in &draft.tables {
        let Some(key) = key else { continue };
        if let Some(grain) = keys.get(key).and_then(|k| k.first()) {
            facts.push(format!(
                "{} has one row per ({})",
                bare(key),
                grain.join(", ")
            ));
        }
    }
    let report = kumosql_prover::check_query_ties(&draft.query, &keys);
    if let Some(why) = report.unsupported {
        return (
            Vec::new(),
            vec![("whether ties change the result".into(), clip(&why, 160))],
            Vec::new(),
        );
    }
    if report.sites_checked == 0 {
        facts.clear();
    }
    let findings = report
        .findings
        .iter()
        .map(|t| {
            let place = if t.location.is_empty() || t.location == "query" {
                String::new()
            } else {
                format!(" in {}", t.location)
            };
            finding(
                "ties",
                format!(
                    "{}{place} can return different rows on different runs: {}",
                    t.function, t.detail
                ),
                if t.fix.is_empty() {
                    "Add a unique key to the ORDER BY so no two rows tie."
                } else {
                    t.fix.as_str()
                },
            )
        })
        .collect();
    facts.truncate(3);
    (findings, Vec::new(), facts)
}

// ------------------------------------------------------------------ fan-out

/// The columns of the joined table (`alias`) the join condition pins: equal to a column or a constant.
fn joined_columns(join: &Join, alias: &str) -> BTreeSet<String> {
    let alias = alias.to_lowercase();
    let mut found = BTreeSet::new();
    match &join.constraint {
        JoinConstraint::Using(columns) => {
            found.extend(columns.iter().map(|c| c.value.to_lowercase()));
        }
        JoinConstraint::On(on) => {
            for c in on.split_conjuncts() {
                let Expr::BinaryOp {
                    left,
                    op: BinaryOperator::Eq,
                    right,
                } = c.unnested()
                else {
                    continue;
                };
                for (side, other) in [(left, right), (right, left)] {
                    let Some(parts) = column_parts(side) else {
                        continue;
                    };
                    let qualifier = if parts.len() >= 2 {
                        parts[parts.len() - 2].clone()
                    } else {
                        String::new()
                    };
                    let other_qualifier = column_parts(other).map(|o| {
                        if o.len() >= 2 {
                            o[o.len() - 2].clone()
                        } else {
                            String::new()
                        }
                    });
                    let literal = matches!(other.unnested(), Expr::Literal(_));
                    let pinned = qualifier == alias
                        || (qualifier.is_empty()
                            && other_qualifier
                                .as_ref()
                                .is_some_and(|q| !q.is_empty() && *q != alias))
                        || (qualifier.is_empty() && literal);
                    if pinned {
                        if let Some(last) = parts.last() {
                            found.insert(last.clone());
                        }
                    }
                }
            }
        }
        JoinConstraint::None => {}
    }
    found
}

fn factor_label(factor: &TableFactor) -> (String, String) {
    match factor {
        TableFactor::Table { name, alias, .. } => {
            let spelled = name.dotted();
            let label = alias
                .as_ref()
                .map(|a| a.value.clone())
                .unwrap_or_else(|| crate::reasons::tail(&spelled, 2));
            let alias = alias
                .as_ref()
                .map(|a| a.value.clone())
                .unwrap_or_else(|| name.base_name());
            (label, alias)
        }
        TableFactor::Derived { alias, .. } => {
            let a = alias.as_ref().map(|a| a.value.clone()).unwrap_or_default();
            (
                if a.is_empty() {
                    "a subquery".into()
                } else {
                    a.clone()
                },
                a,
            )
        }
        _ => ("a table function".into(), String::new()),
    }
}

fn aggregate_name(select: &Select) -> Option<String> {
    let mut found = None;
    for item in &select.projection {
        if let SelectItem::Expr { expr, .. } = item {
            crate::facts::walk(expr, &mut |e| {
                if let Expr::Function(f) = e {
                    let name = f.name.base_name().to_uppercase();
                    if found.is_none()
                        && f.over.is_none()
                        && !f.distinct
                        && matches!(name.as_str(), "SUM" | "COUNT" | "AVG")
                    {
                        found = Some(name);
                    }
                }
            });
        }
    }
    found
}

enum Grain {
    Known(Vec<String>),
    Unknown(String),
}

fn cte_sql(query: &Query, name: &str) -> String {
    let mut select = Select::new(vec![SelectItem::Wildcard(WildcardOptions::default())]);
    select.from = vec![TableWithJoins::table(ObjectName::new([name]))];
    let wrapped = Query {
        with: query.with.clone(),
        body: SetExpr::Select(Box::new(select)),
        order_by: Vec::new(),
        limit: None,
        pipes: Vec::new(),
    };
    kumosql_sql::printer::query_to_sql_compact(&wrapped)
}

fn target_grain(
    p: &Project,
    draft: &mut Draft,
    factor: &TableFactor,
    ctes: &BTreeSet<String>,
) -> Grain {
    let declared = p.declared_grain();
    let profile_of = |sql: &str| {
        let profile = profile_query(&p.pipeline, sql, declared);
        if profile.grain.known() {
            Grain::Known(profile.grain.keys.clone())
        } else {
            Grain::Unknown(explain(
                profile.grain.reason.as_deref().unwrap_or("grain_unknown"),
            ))
        }
    };
    match factor {
        TableFactor::Table { name, alias, .. } => {
            let spelled = name.dotted().to_lowercase();
            if name.0.len() == 1 && ctes.contains(&spelled) {
                return profile_of(&cte_sql(&draft.query, &name.base_name()));
            }
            let key = draft.key_of(&spelled).map(str::to_string);
            let label = alias
                .as_ref()
                .map(|a| a.value.clone())
                .unwrap_or_else(|| name.base_name());
            let claim = match &key {
                Some(k) if !p.is_model(k) => p.grain_claim(k).cloned(),
                None => p.grain_claims().get(&spelled).cloned().or_else(|| {
                    p.grain_claims()
                        .iter()
                        .find(|(t, c)| {
                            !c.in_project && kumosql_analysis::data_profile::same_table(t, &spelled)
                        })
                        .map(|(_, c)| c.clone())
                }),
                _ => None,
            };
            if let Some(claim) = claim {
                draft.assumptions.push(clip(
                    &format!(
                        "{label}: one row per ({}), stated by {}, not checked against data",
                        claim.keys.join(", "),
                        claim.origin
                    ),
                    200,
                ));
                return Grain::Known(claim.keys);
            }
            let Some(key) = key else {
                return Grain::Unknown(if p.draft_only {
                    "no unique key of the table is given, so whether the join repeats rows is unknown"
                        .into()
                } else {
                    "the table is not defined in the project, so its grain is unknown".into()
                });
            };
            if !p.is_model(&key) {
                return Grain::Unknown(explain("source_without_grain"));
            }
            match p.profiles().get(&key) {
                Some(profile) if profile.grain.known() => {
                    let keys = profile.grain.keys.clone();
                    let origin = p.grain_origin(&key, &profile.grain);
                    if origin.as_deref() == Some("--assume-grain") {
                        draft.assumptions.push(clip(
                            &format!(
                                "{label}: one row per ({}), stated by --assume-grain, not checked against data",
                                keys.join(", ")
                            ),
                            200,
                        ));
                    }
                    Grain::Known(keys)
                }
                other => {
                    if let Some(proven) = crate::facts::model_facts(p, &key).proven_key() {
                        return Grain::Known(proven);
                    }
                    Grain::Unknown(explain(
                        other
                            .and_then(|pr| pr.grain.reason.as_deref())
                            .unwrap_or("grain_unknown"),
                    ))
                }
            }
        }
        TableFactor::Derived { subquery, .. } => {
            profile_of(&kumosql_sql::printer::query_to_sql_compact(subquery))
        }
        _ => Grain::Unknown("this kind of join source is not analysed".into()),
    }
}

/// The unique key the caller states for the joined table: one the join pins when there is one.
fn stated_key(
    draft: &Draft,
    target: &TableFactor,
    ctes: &BTreeSet<String>,
    joined: &BTreeSet<String>,
) -> Option<Vec<String>> {
    let TableFactor::Table { name, .. } = target else {
        return None;
    };
    let spelled = name.dotted().to_lowercase();
    if name.0.len() == 1 && ctes.contains(&spelled) {
        return None;
    }
    let (_, keys) = draft
        .stated_keys
        .iter()
        .find(|(table, _)| kumosql_analysis::data_profile::same_table(table, &spelled))?;
    keys.iter()
        .find(|key| key.iter().all(|c| joined.contains(&c.to_lowercase())))
        .or(keys.first())
        .cloned()
}

fn fan_out(p: &Project, draft: &mut Draft) -> Checked {
    let mut findings = Vec::new();
    let mut gaps = Vec::new();
    let ctes: BTreeSet<String> = {
        let mut names = BTreeSet::new();
        draft.query.walk_selects(|_| {});
        let mut stack = vec![draft.query.clone()];
        while let Some(q) = stack.pop() {
            if let Some(with) = &q.with {
                for cte in &with.ctes {
                    names.insert(cte.name.value.to_lowercase());
                    stack.push((*cte.query).clone());
                }
            }
        }
        names
    };
    let mut selects: Vec<Select> = Vec::new();
    draft.query.walk_selects(|s| selects.push(s.clone()));
    let observations = p.key_observations();
    for select in &selects {
        let multiplied = aggregate_name(select);
        for twj in &select.from {
            let left_label = factor_label(&twj.relation).0;
            for join in &twj.joins {
                let target = &join.relation;
                if matches!(
                    target,
                    TableFactor::Unnest { .. } | TableFactor::TableFunction { .. }
                ) {
                    continue;
                }
                let (label, alias) = factor_label(target);
                if matches!(join.kind, JoinKind::Right | JoinKind::Full) {
                    let side = if join.kind == JoinKind::Right {
                        "RIGHT"
                    } else {
                        "FULL"
                    };
                    gaps.push((
                        format!("fan-out of the {side} JOIN to {label}"),
                        "only INNER and LEFT joins are checked".into(),
                    ));
                    continue;
                }
                let has_condition = !matches!(join.constraint, JoinConstraint::None);
                let joined = if has_condition {
                    joined_columns(join, &alias)
                } else {
                    BTreeSet::new()
                };
                let grain = match stated_key(draft, target, &ctes, &joined) {
                    Some(key) => {
                        draft.assumptions.push(format!(
                            "{label}: one row per ({}), stated by the given facts, not checked against data",
                            key.join(", ")
                        ));
                        Grain::Known(key)
                    }
                    None => target_grain(p, draft, target, &ctes),
                };
                let grain = match grain {
                    Grain::Known(keys) => keys,
                    Grain::Unknown(reason) => {
                        judge_measured(
                            p,
                            draft,
                            target,
                            &label,
                            &left_label,
                            &joined,
                            multiplied.as_deref(),
                            &reason,
                            &observations,
                            &mut findings,
                            &mut gaps,
                        );
                        continue;
                    }
                };
                let keys: BTreeSet<String> = grain.iter().map(|k| k.to_lowercase()).collect();
                let (what, fix) = if !has_condition || join.kind == JoinKind::Cross {
                    if grain.is_empty() {
                        continue; // a single-row table: a cross join cannot multiply rows
                    }
                    (
                        format!("CROSS JOIN to {label} pairs every row with every row of it"),
                        format!("Add a join condition on its grain ({}), or use a scalar subquery if it has one row.", grain.join(", ")),
                    )
                } else if keys.is_subset(&joined) {
                    continue;
                } else {
                    let missing: Vec<&String> = grain
                        .iter()
                        .filter(|k| !joined.contains(&k.to_lowercase()))
                        .collect();
                    let matched = if joined.is_empty() {
                        "no equality".to_string()
                    } else {
                        joined.iter().cloned().collect::<Vec<_>>().join(", ")
                    };
                    (
                        format!(
                            "JOIN to {label} on ({matched}) can match several rows: it has one row per ({}) and {} {} not matched",
                            grain.join(", "),
                            missing.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", "),
                            if missing.len() > 1 { "are" } else { "is" }
                        ),
                        format!(
                            "Join on all of ({}), or first reduce {label} to one row per ({matched}) (GROUP BY, or QUALIFY ROW_NUMBER() OVER (PARTITION BY ... ORDER BY ...) = 1).",
                            grain.join(", ")
                        ),
                    )
                };
                let what = match &multiplied {
                    Some(agg) => format!(
                        "{what}; the {agg} in this query would then count rows more than once"
                    ),
                    None => what,
                };
                findings.push(finding("fan_out", what, fix));
            }
        }
    }
    (findings, gaps)
}

#[allow(clippy::too_many_arguments)]
fn judge_measured(
    p: &Project,
    draft: &mut Draft,
    target: &TableFactor,
    label: &str,
    left_label: &str,
    joined: &BTreeSet<String>,
    multiplied: Option<&str>,
    reason: &str,
    observations: &[kumosql_analysis::data_profile::KeyObservation],
    findings: &mut Vec<J>,
    gaps: &mut Vec<(String, String)>,
) {
    let TableFactor::Table { name, .. } = target else {
        gaps.push((
            format!("fan-out of the JOIN to {label}"),
            reason.to_string(),
        ));
        return;
    };
    let spelled = name.dotted();
    let mut names = vec![spelled.clone()];
    if let Some(key) = draft.key_of(&spelled).map(str::to_string) {
        names.push(p.physical_name(&key));
        names.push(key);
    }
    let name_refs: Vec<&str> = names.iter().map(String::as_str).collect();
    let columns: Vec<&str> = joined.iter().map(String::as_str).collect();
    let (verdict, observed) = if columns.is_empty() {
        ("none".to_string(), None)
    } else {
        lookup(observations, &name_refs, &columns)
    };
    match (verdict.as_str(), observed) {
        ("unique", Some(o)) => draft.assumptions.push(clip(
            &format!(
                "{label}: no repeats on ({}) in the saved {} of {} ({}), a measurement, not a constraint",
                o.columns.join(", "),
                o.source.replace('_', " "),
                o.generated_at.chars().take(10).collect::<String>(),
                o.counts()
            ),
            200,
        )),
        ("repeats", Some(o)) => {
            let word = if o.near_key() { "near-key" } else { "repeats" };
            let mut what = format!(
                "JOIN to {label} on ({}) can match several rows: the saved {} of {} found {} repeated rows in {} ({word})",
                o.columns.join(", "),
                o.source.replace('_', " "),
                o.generated_at.chars().take(10).collect::<String>(),
                thousands(o.duplicate_rows),
                thousands(o.rows)
            );
            if let Some(agg) = multiplied {
                what.push_str(&format!("; the {agg} in this query would then count rows more than once"));
            }
            findings.push(finding(
                "fan_out",
                what,
                format!("First reduce {label} to one row per ({}) (GROUP BY, or QUALIFY ROW_NUMBER() ... = 1).", o.columns.join(", ")),
            ));
        }
        _ => {
            gaps.push((format!("fan-out of the JOIN to {label}"), reason.to_string()));
            if !columns.is_empty() {
                draft
                    .pointers
                    .push(format!("join_profile left={left_label} right={spelled} keys={}", columns.join(",")));
            }
        }
    }
}

// ------------------------------------------------------------------ ratios

/// An `AVG` or `SUM` of a ratio ([`kumosql_types::ratio_check::check_draft`], followed through
/// CTEs, subqueries and models with the table profiles): one caution per ratio naming
/// `SUM(numerator) / SUM(denominator)`, same-grain cases as notes, and the arguments that could
/// not be followed as gaps. A failure of the check is a gap, never a missing answer.
fn ratio_findings(p: &Project, draft: &Draft) -> (Vec<J>, Vec<String>, Vec<(String, String)>) {
    let context = crate::context::ratio_context(p);
    let checked =
        crate::failure::guarded(|| kumosql_types::ratio_check::check_draft(&context, &draft.query));
    let check = match checked {
        Ok(check) => check,
        Err(place) => {
            return (
                Vec::new(),
                Vec::new(),
                vec![(
                    "re-aggregated ratios".into(),
                    format!("not checked: the check failed (panic at {place})"),
                )],
            )
        }
    };
    let findings = check
        .findings
        .iter()
        .map(|f| {
            crate::obj! {
                "check" => f.check.as_str(),
                "level" => f.level.as_str(),
                "what" => clip(&f.what, 300),
                "fix" => clip(&f.fix, 220),
                "numerator" => clip(&f.numerator, 60),
                "denominator" => clip(&f.denominator, 60),
            }
        })
        .collect();
    let notes = check.notes.iter().map(|n| clip(n, 220)).collect();
    (findings, notes, check.gaps)
}
