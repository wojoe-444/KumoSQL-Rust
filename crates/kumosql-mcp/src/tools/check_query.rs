//! `check_query`: is this draft sound before I run it?
//!
//! One call on a draft `SELECT` written against the project's tables:
//!
//! * **static**: BigQuery-specific text checks (a reserved word as an alias, `NOT IN` with NULL, a
//!   CASE branch no row reaches, ...), the eight rules of `kumosql-types`;
//! * **types**: the output columns and their types, the errors the query certainly has, and
//!   operands with no common type; a column whose type is unknown is listed, never passed;
//! * **ties**: places where the result can change from run to run because rows tie, judged with
//!   the grain of the project's tables as unique keys;
//! * **fan_out**: joins that can multiply rows, judged from the grain of the joined tables (or a
//!   stated grain, or a saved key measurement), with the exact `join_profile` call otherwise;
//! * **parse**: whether KumoSQL reads the draft as BigQuery does (a misread is the first finding);
//! * **column_meaning**: declared time zones and scales (`kumosql-pipeline`'s lint);
//! * **ratio**: an `AVG` or `SUM` of a column that is itself a division;
//! * **facts**: never-NULL output columns, unique sets and the row count, each with its source;
//! * **deployed tables**: a table missing from the schema snapshot, a column the deployed table lacks;
//! * **BigQuery dry run**: only with `dry_run=true` and an explicit `project` (free; nothing is billed).
//!
//! Every finding names its fix; "no problems found" means the checks that ran found none.

use std::collections::{BTreeSet, HashMap};

use kumosql_analysis::data_profile::lookup;
use kumosql_analysis::table_profile::profile_query;
use kumosql_sql::ast::{
    BinaryOperator, Expr, FunctionArg, GroupBy, GroupByItem, Join, JoinConstraint, JoinKind,
    ObjectName, Query, Select, SelectItem, SetExpr, Statement, TableFactor, TableWithJoins,
    WildcardOptions,
};
use kumosql_types::{
    check_operands, infer_ast, run_static_checks, FindingCode, StaticCheckContext,
};

use crate::answer::{clip, Answer, Listing, ToolError};
use crate::json::J;
use crate::project::Project;
use crate::reasons::{bare, explain, short_meaning};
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
does, an AVG or SUM of a ratio, the deployed tables (schema snapshot), and, only when dry_run=true and a project is given, BigQuery's \
free dry run (estimated bytes against the byte cap). Every finding names its fix; what could not be checked is listed with the reason. \
Without dry_run it never touches the network.",
        properties: vec![
            ("sql", string("The draft SELECT query, written against the project's tables (a table name, dataset.table or a Dataform ${ref(\"table\")}).")),
            ("dry_run", boolean("Also ask BigQuery to plan the query (free, reads no data). Needs project. Default false.")),
            ("project", string("With dry_run: the BigQuery project billed for the dry run. Never guessed.")),
            ("refresh", boolean("With dry_run: ask BigQuery again rather than answer from memory. Default false.")),
            ("self_table", string("The project table ${self()} stands for in the draft (optional; without it ${self()} is not read).")),
        ],
        required: &["sql"],
        open_world: true,
        run,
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
    })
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
    let (sql, refs) = crate::sqltext::expand_refs(p, sql, args.str("self_table"))?;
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
    let parse = crate::parsecheck::check(&draft.query);
    for m in &parse.misreads {
        findings.push(finding(
            "parse",
            format!("{m}; the other checks read KumoSQL's version"),
            "Add parentheses so there is only one way to read it.",
        ));
    }
    match &parse.unchecked {
        Some(why) => gaps.push(("parse check (KumoSQL against BigQuery)".into(), why.clone())),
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
    let lint = kumosql_pipeline::lint_query(&p.pipeline, &draft.sql);
    for f in &lint.findings {
        let fix = match f.rule.as_str() {
            "zones" => "Convert one side to the other's zone, or correct the declaration.",
            "time_zone_default" => "Pass the zone explicitly.",
            "scale" => "Remove the factor, or fix the declaration.",
            _ => "Check the declared column facts.",
        };
        findings.push(finding(
            &f.rule,
            format!("{} ({})", f.message, clip(&f.at, 60)),
            fix,
        ));
    }
    gaps.extend(lint.not_checked.iter().cloned());
    checked.push("column_meaning");

    // re-aggregated ratios
    let (ratio_findings, notes) = ratio_findings(p, &draft);
    findings.extend(ratio_findings);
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

fn static_checks(p: &Project, draft: &Draft) -> (Vec<J>, Vec<(String, String)>) {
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
    let ctx = ctx.with_nullability(move |table: &str, column: &str| {
        let key = owners.get(&table.replace('`', "").to_lowercase())?;
        p.column_is_nullable(key, column)
    });
    let result = run_static_checks(&draft.sql, &ctx);
    let findings = result
        .findings
        .iter()
        .map(|f| finding(&f.check, &f.what, &f.fix))
        .collect();
    (findings, result.gaps)
}

// ------------------------------------------------------------------ types

/// Findings, output columns, what could not be typed, and whether types were checked at all.
type TypeOutcome = (Vec<J>, Vec<String>, Vec<(String, String)>, bool);

fn type_findings(p: &Project, draft: &Draft) -> TypeOutcome {
    let types = p.column_types();
    let pairs: Vec<(&str, &str)> = draft
        .tables
        .iter()
        .filter_map(|(s, k)| k.as_deref().map(|k| (s.as_str(), k)))
        .collect();
    let catalog = types.catalog_of(pairs);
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
    let mut keys: HashMap<String, Vec<Vec<String>>> = HashMap::new();
    let mut facts = Vec::new();
    for (spelled, key) in &draft.tables {
        let Some(key) = key else { continue };
        if let Some(grain) = p.grain_keys(key).filter(|g| !g.is_empty()) {
            keys.insert(spelled.clone(), vec![grain.clone()]);
            keys.insert(key.clone(), vec![grain.clone()]);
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

fn conjuncts(expr: &Expr) -> Vec<&Expr> {
    match expr.unnested() {
        Expr::BinaryOp {
            left,
            op: BinaryOperator::And,
            right,
        } => {
            let mut out = conjuncts(left);
            out.extend(conjuncts(right));
            out
        }
        other => vec![other],
    }
}

fn column_parts(expr: &Expr) -> Option<Vec<String>> {
    match expr.unnested() {
        Expr::Identifier(i) => Some(vec![i.value.to_lowercase()]),
        Expr::CompoundIdentifier(parts) => {
            Some(parts.iter().map(|p| p.value.to_lowercase()).collect())
        }
        _ => None,
    }
}

/// The columns of the joined table (`alias`) the join condition pins: equal to a column or a constant.
fn joined_columns(join: &Join, alias: &str) -> BTreeSet<String> {
    let alias = alias.to_lowercase();
    let mut found = BTreeSet::new();
    match &join.constraint {
        JoinConstraint::Using(columns) => {
            found.extend(columns.iter().map(|c| c.value.to_lowercase()));
        }
        JoinConstraint::On(on) => {
            for c in conjuncts(on) {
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
                return Grain::Unknown(
                    "the table is not defined in the project, so its grain is unknown".into(),
                );
            };
            if !p.is_model(&key) {
                return Grain::Unknown(explain("source_without_grain"));
            }
            match p.profiles().get(&key) {
                Some(profile) if profile.grain.known() => Grain::Known(profile.grain.keys.clone()),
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

fn fan_out(p: &Project, draft: &mut Draft) -> (Vec<J>, Vec<(String, String)>) {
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
                let grain = match target_grain(p, draft, target, &ctes) {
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

fn split_args(inner: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut depth = 0i32;
    let mut current = String::new();
    for c in inner.chars() {
        match c {
            '(' => {
                depth += 1;
                current.push(c);
            }
            ')' => {
                depth -= 1;
                current.push(c);
            }
            ',' if depth == 0 => {
                parts.push(current.trim().to_string());
                current.clear();
            }
            _ => current.push(c),
        }
    }
    if !current.trim().is_empty() {
        parts.push(current.trim().to_string());
    }
    parts
}

/// `(numerator, denominator)` when a column meaning is a division.
fn division(meaning: &str) -> Option<(String, String)> {
    for prefix in [
        "expr:SAFE_DIVIDE(",
        "expr:IEEE_DIVIDE(",
        "expr:safe_divide(",
        "expr:ieee_divide(",
    ] {
        if let Some(rest) = meaning.strip_prefix(prefix) {
            let inner = rest.strip_suffix(')')?;
            let parts = split_args(inner);
            if parts.len() == 2 {
                return Some((parts[0].clone(), parts[1].clone()));
            }
        }
    }
    None
}

fn ratio_findings(p: &Project, draft: &Draft) -> (Vec<J>, Vec<String>) {
    let mut findings = Vec::new();
    let mut notes = Vec::new();
    let mut seen = BTreeSet::new();
    let SetExpr::Select(select) = &draft.query.body else {
        return (findings, notes);
    };
    if select.from.len() != 1 || !select.from[0].joins.is_empty() {
        return (findings, notes);
    }
    let TableFactor::Table { name, .. } = &select.from[0].relation else {
        return (findings, notes);
    };
    let Some(key) = draft.key_of(&name.dotted()).map(str::to_string) else {
        return (findings, notes);
    };
    let Some(profile) = p.profiles().get(&key) else {
        return (findings, notes);
    };
    let grouped: BTreeSet<String> = match &select.group_by {
        Some(GroupBy::Items(items)) => items
            .iter()
            .filter_map(|i| match i {
                GroupByItem::Expr(e) => column_parts(e).and_then(|p| p.last().cloned()),
                _ => None,
            })
            .collect(),
        _ => BTreeSet::new(),
    };
    for item in &select.projection {
        let SelectItem::Expr { expr, .. } = item else {
            continue;
        };
        crate::facts::walk(expr, &mut |e| {
            let Expr::Function(f) = e else { return };
            let fname = f.name.base_name().to_uppercase();
            if f.over.is_some() || !matches!(fname.as_str(), "AVG" | "SUM") || f.args.len() != 1 {
                return;
            }
            let Some(FunctionArg::Expr(arg)) = f.args.first() else {
                return;
            };
            let Some(parts) = column_parts(arg) else {
                return;
            };
            let Some(column) = parts.last() else { return };
            let Some(attribute) = profile.attribute(column) else {
                return;
            };
            let Some(meaning) = attribute.meaning.as_deref() else {
                return;
            };
            let Some((num, den)) = division(meaning) else {
                return;
            };
            if !seen.insert(column.clone()) {
                return;
            }
            let name_of = |part: &str| {
                profile
                    .attributes
                    .iter()
                    .find(|a| a.meaning.as_deref() == Some(part))
                    .map(|a| a.column.clone())
            };
            let numerator = name_of(&num);
            let denominator = name_of(&den);
            let rewrite = match (&numerator, &denominator) {
                (Some(n), Some(d)) => format!("SAFE_DIVIDE(SUM({n}), SUM({d}))"),
                _ => format!(
                    "SAFE_DIVIDE(SUM(<numerator>), SUM(<denominator>)) where {} computes the ratio",
                    bare(&key)
                ),
            };
            let grain: BTreeSet<String> = profile
                .grain
                .keys
                .iter()
                .map(|k| k.to_lowercase())
                .collect();
            if profile.grain.known() && !grain.is_empty() && grain.is_subset(&grouped) {
                notes.push(clip(
                    &format!("{fname}({column}) groups by the whole grain of {}, so each group holds one row; a coarser grouping would need {rewrite}", bare(&key)),
                    220,
                ));
                return;
            }
            let verb = if fname == "AVG" { "averages" } else { "sums" };
            let mut item = finding(
                "ratio",
                format!(
                    "{fname}({column}) {verb} a ratio: {} computes it as {}; an average of per-row ratios is not the ratio of the totals.",
                    bare(&key),
                    short_meaning(meaning)
                ),
                format!("Divide the sums instead: {rewrite}."),
            );
            item.insert("level", "caution");
            item.insert("numerator", numerator.unwrap_or_else(|| "unknown".into()));
            item.insert(
                "denominator",
                denominator.unwrap_or_else(|| "unknown".into()),
            );
            findings.push(item);
        });
    }
    (findings, notes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn divisions_are_read_from_meanings() {
        assert_eq!(
            division("expr:SAFE_DIVIDE(agg:SUM(col:p.d.t.a), agg:SUM(col:p.d.t.b))"),
            Some(("agg:SUM(col:p.d.t.a)".into(), "agg:SUM(col:p.d.t.b)".into()))
        );
        assert_eq!(division("col:p.d.t.a"), None);
    }
}
