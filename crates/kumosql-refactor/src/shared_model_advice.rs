//! What `shared-models` adds around a patch: project conventions, reuse of an existing model and
//! the view-or-table advice.
//!
//! * [`infer_config`] reads the consumers of a repeated CTE and the project to fill the new
//!   model's config: the schema of the consumers' layer, the tags they all carry, the style of
//!   their descriptions, `uniqueKey` and `nonNull` from facts read off the query, and whether the
//!   project writes two-part `ref("schema", "name")`. The convention file
//!   ([`kumosql_pipeline::conventions`]) adds its prefix, required tags and schema rules on top.
//! * [`propose_name`] names the model after the source table and the role of the CTE.
//! * [`find_reuse`] looks for an existing model that already holds the same query, by fingerprint
//!   first and then by the prover, and proves every consumer rewritten to read it against its
//!   original. One unproven consumer means no reuse proposal; the reason is reported.
//! * [`advise_materialization`] says view or table with the evidence it rests on.
//!
//! Everything here is local and read-only: it reads the loaded project, writes nothing and
//! contacts nothing.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use kumosql_pipeline::conventions::{Conventions, Violation};
use kumosql_pipeline::table_profile::{profile_query, DeclaredGrains, GrainStatus};
use kumosql_pipeline::{load_from_files, ModelKind, Pipeline};
use kumosql_prover::{prove_equivalent, ProveOptions};
use kumosql_sql::ast::*;
use regex::Regex;
use serde_json::{json, Value};

use crate::pipeline_equivalence::Authority;
use crate::shared_models::{
    admission_of, check, rewrite_cte_bodies, verdict_of, verify_extraction, ExtractOptions,
    ModelCheck, RepeatedCte, Site, PROVEN,
};
use crate::sqltools::{query_or_error, select_names};

/// CTE names that say nothing about the rows (the name proposal looks at the query instead).
const GENERIC_NAMES: &[&str] = &[
    "base", "data", "src", "source", "tmp", "temp", "t", "cte", "x", "final", "main", "cte1",
    "step", "misses", "result", "results", "all", "raw", "q",
];

/// The most existing models the reuse search tries to prove against.
pub const MAX_REUSE_CANDIDATES: usize = 8;

pub(crate) fn two_part_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"\$\{\s*ref\(\s*(?:"[^"\\\n]*"|'[^'\\\n]*')\s*,"#).expect("regex")
    })
}

pub(crate) fn js_string(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "\"\"".into())
}

fn consumers<'a>(pipeline: &'a Pipeline, group: &RepeatedCte) -> Vec<&'a kumosql_pipeline::Model> {
    let keys: BTreeSet<&str> = group.sites.iter().map(|s| s.model.as_str()).collect();
    keys.into_iter()
        .filter_map(|k| pipeline.models.get(k))
        .collect()
}

// ---------------------------------------------------------------------------------- the query

struct Shape {
    source: Option<String>,
    group_by: bool,
    join: bool,
    window: bool,
    distinct: bool,
    set_operation: bool,
    filtered: bool,
}

fn shape_of(sql: &str) -> Shape {
    let mut shape = Shape {
        source: None,
        group_by: false,
        join: false,
        window: false,
        distinct: false,
        set_operation: false,
        filtered: false,
    };
    static OVER: OnceLock<Regex> = OnceLock::new();
    let over = OVER.get_or_init(|| Regex::new(r"(?i)\bover\s*\(").expect("regex"));
    shape.window = over.is_match(sql);
    let Ok(query) = query_or_error(sql) else {
        return shape;
    };
    match &query.body {
        SetExpr::Select(select) => {
            shape.group_by = select.group_by.is_some();
            shape.distinct = select.distinct;
            shape.filtered = select.where_clause.is_some();
            shape.join = select.from.len() > 1 || select.from.iter().any(|f| !f.joins.is_empty());
            if let Some(TableWithJoins {
                relation: TableFactor::Table { name, .. },
                ..
            }) = select.from.first()
            {
                shape.source = name
                    .0
                    .last()
                    .and_then(|i| i.value.rsplit('.').next())
                    .map(str::to_string);
            }
        }
        SetExpr::SetOperation { .. } => shape.set_operation = true,
        _ => {}
    }
    shape
}

fn sanitize(text: &str) -> String {
    let mut out: String = text
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    while out.contains("__") {
        out = out.replace("__", "_");
    }
    out.trim_matches('_').to_string()
}

/// A descriptive name and how it was made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameProposal {
    pub name: String,
    /// `cte_name` (the CTE's own name says what it is) or `descriptive` (source table and role).
    pub basis: String,
    pub source_table: Option<String>,
    pub role: String,
}

impl NameProposal {
    pub fn to_json(&self, final_name: &str) -> Value {
        let mut out = json!({
            "proposed": self.name, "basis": self.basis, "role": self.role,
            "final": final_name, "collision_suffix": self.name != final_name,
        });
        if let Some(source) = &self.source_table {
            out["source_table"] = json!(source);
        }
        out
    }
}

/// The name for the extracted model: the CTE's own name when it says something (unless
/// `descriptive` asks for the source table and the role), else the source table and the role of
/// the CTE (`orders_filtered`). The convention's prefix is added.
pub fn propose_name(
    group: &RepeatedCte,
    conventions: &Conventions,
    descriptive: bool,
) -> NameProposal {
    let cte = group.suggested_name();
    let generic = GENERIC_NAMES.contains(&cte.to_lowercase().as_str());
    let shape = shape_of(&group.sql);
    let source = shape
        .source
        .as_deref()
        .map(sanitize)
        .filter(|s| !s.is_empty());
    let role = if generic {
        if shape.set_operation {
            "combined"
        } else if shape.group_by || shape.distinct {
            "aggregated"
        } else if shape.join {
            "joined"
        } else if shape.filtered {
            "filtered"
        } else {
            "base"
        }
        .to_string()
    } else {
        sanitize(&cte)
    };
    let (base, basis) = if generic || descriptive {
        let base = match &source {
            Some(s) if *s == role => s.clone(),
            Some(s) if role.starts_with(s.as_str()) => role.clone(),
            Some(s) => format!("{s}_{role}"),
            None => role.clone(),
        };
        (base, "descriptive")
    } else {
        (cte.clone(), "cte_name")
    };
    let mut name = format!("{}{base}", conventions.name_prefix.as_deref().unwrap_or(""));
    if name.is_empty() || !name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
        name = format!("m_{name}");
    }
    NameProposal {
        name,
        basis: basis.into(),
        source_table: source,
        role,
    }
}

// ---------------------------------------------------------------------------------- config

/// What the new model's config says and where each part came from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InferredConfig {
    pub schema: Option<String>,
    pub tags: Vec<String>,
    pub description: Option<String>,
    pub unique_key: Vec<String>,
    pub non_null: Vec<String>,
    /// The consumers write `ref("schema", "name")`, so the patch does too.
    pub two_part_ref: bool,
    pub evidence: Vec<String>,
}

impl InferredConfig {
    /// The `config { ... }` block for a model of `kind`. Nothing inferred gives the bare block.
    pub fn block(&self, kind: &str) -> String {
        let mut lines = vec![format!("  type: \"{kind}\"")];
        if let Some(schema) = &self.schema {
            lines.push(format!("  schema: {}", js_string(schema)));
        }
        if !self.tags.is_empty() {
            let tags: Vec<String> = self.tags.iter().map(|t| js_string(t)).collect();
            lines.push(format!("  tags: [{}]", tags.join(", ")));
        }
        if let Some(description) = &self.description {
            lines.push(format!("  description: {}", js_string(description)));
        }
        let mut assertions = Vec::new();
        if !self.unique_key.is_empty() {
            let keys: Vec<String> = self.unique_key.iter().map(|k| js_string(k)).collect();
            assertions.push(format!("    uniqueKey: [{}]", keys.join(", ")));
        }
        if !self.non_null.is_empty() {
            let cols: Vec<String> = self.non_null.iter().map(|k| js_string(k)).collect();
            assertions.push(format!("    nonNull: [{}]", cols.join(", ")));
        }
        if !assertions.is_empty() {
            lines.push(format!(
                "  assertions: {{\n{}\n  }}",
                assertions.join(",\n")
            ));
        }
        format!("config {{\n{}\n}}", lines.join(",\n"))
    }

    pub fn to_json(&self) -> Value {
        let mut out = json!({
            "tags": self.tags, "unique_key": self.unique_key, "non_null": self.non_null,
            "two_part_ref": self.two_part_ref, "evidence": self.evidence,
        });
        if let Some(schema) = &self.schema {
            out["schema"] = json!(schema);
        }
        if let Some(description) = &self.description {
            out["description"] = json!(description);
        }
        out
    }
}

pub(crate) fn last_ident(e: &Expr) -> Option<String> {
    match e {
        Expr::Identifier(i) => Some(i.value.to_lowercase()),
        Expr::CompoundIdentifier(parts) if parts.len() == 2 => {
            parts.last().map(|i| i.value.to_lowercase())
        }
        _ => None,
    }
}

fn conjuncts<'a>(e: &'a Expr, out: &mut Vec<&'a Expr>) {
    match e {
        Expr::BinaryOp {
            left,
            op: BinaryOperator::And,
            right,
        } => {
            conjuncts(left, out);
            conjuncts(right, out);
        }
        Expr::Nested(inner) => conjuncts(inner, out),
        other => out.push(other),
    }
}

/// Output columns that are plain columns of the one table the query reads and that its WHERE
/// clause rejects NULL for (`IS NOT NULL`, or a comparison with a constant, which is never true
/// of NULL). Nothing else is claimed.
pub(crate) fn filtered_not_null(sql: &str) -> Vec<String> {
    let Ok(query) = query_or_error(sql) else {
        return Vec::new();
    };
    let SetExpr::Select(select) = &query.body else {
        return Vec::new();
    };
    if select.from.len() != 1 || !select.from[0].joins.is_empty() {
        return Vec::new();
    }
    let Some(filter) = &select.where_clause else {
        return Vec::new();
    };
    let mut parts = Vec::new();
    conjuncts(filter, &mut parts);
    let mut rejected: BTreeSet<String> = BTreeSet::new();
    for part in parts {
        match part {
            Expr::IsNull {
                expr,
                negated: true,
            } => rejected.extend(last_ident(expr)),
            Expr::BinaryOp {
                left,
                op:
                    BinaryOperator::Eq
                    | BinaryOperator::NotEq
                    | BinaryOperator::Lt
                    | BinaryOperator::LtEq
                    | BinaryOperator::Gt
                    | BinaryOperator::GtEq,
                right,
            } => match (&**left, &**right) {
                (column, Expr::Literal(_)) | (Expr::Literal(_), column) => {
                    rejected.extend(last_ident(column));
                }
                _ => {}
            },
            _ => {}
        }
    }
    let mut out = Vec::new();
    for item in &select.projection {
        if let SelectItem::Expr { expr, alias } = item {
            if let Some(column) = last_ident(expr) {
                if rejected.contains(&column) {
                    out.push(
                        alias
                            .as_ref()
                            .map_or(column.clone(), |a| a.value.to_lowercase()),
                    );
                }
            }
        }
    }
    out
}

fn dominant<'a>(values: impl Iterator<Item = &'a str>) -> Option<String> {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for v in values {
        *counts.entry(v).or_default() += 1;
    }
    counts
        .into_iter()
        .max_by(|a, b| a.1.cmp(&b.1).then(b.0.cmp(a.0)))
        .map(|(v, _)| v.to_string())
}

/// The config of the new model `name`. `inline` projects (no default dataset) get no schema and no
/// two-part ref.
pub fn infer_config(
    pipeline: &Pipeline,
    group: &RepeatedCte,
    name: &str,
    proposal: &NameProposal,
    conventions: &Conventions,
    inline: bool,
) -> InferredConfig {
    let readers = consumers(pipeline, group);
    let mut out = InferredConfig::default();
    let names: Vec<&str> = readers.iter().map(|m| m.name.as_str()).collect();

    // schema and ref style
    if !inline {
        let from_convention = conventions.schema_for(name).map(str::to_string);
        let chosen = from_convention
            .clone()
            .or_else(|| dominant(readers.iter().map(|m| m.target.schema.as_str())));
        out.two_part_ref = readers.iter().any(|m| two_part_re().is_match(&m.raw_text));
        let written = readers
            .iter()
            .any(|m| m.target_origin.as_ref().is_some_and(|o| o.schema_written));
        if let Some(schema) = chosen {
            if from_convention.is_some() || written || out.two_part_ref {
                out.evidence.push(if from_convention.is_some() {
                    format!("schema {schema}: required by the convention file")
                } else {
                    format!(
                        "schema {schema}: the schema most consumers write ({})",
                        names.join(", ")
                    )
                });
                out.schema = Some(schema);
            }
        }
        if out.two_part_ref {
            out.evidence
                .push("two-part ref(): the consumers write ref(\"schema\", \"name\")".into());
        }
    }

    // tags
    let mut tags: Vec<String> = readers
        .first()
        .map(|m| m.tags.clone())
        .unwrap_or_default()
        .into_iter()
        .filter(|t| {
            readers
                .iter()
                .all(|m| m.tags.iter().any(|x| x.eq_ignore_ascii_case(t)))
        })
        .collect();
    if !tags.is_empty() {
        out.evidence.push(format!(
            "tags {}: every consumer carries them",
            tags.join(", ")
        ));
    }
    for required in &conventions.required_tags {
        if !tags.iter().any(|t| t.eq_ignore_ascii_case(required)) {
            tags.push(required.clone());
            out.evidence
                .push(format!("tag {required}: required by the convention file"));
        }
    }
    tags.sort();
    out.tags = tags;

    // description
    let described: Vec<&str> = readers
        .iter()
        .filter_map(|m| m.description.as_deref())
        .filter(|d| !d.trim().is_empty())
        .collect();
    if conventions.require_description || !described.is_empty() {
        let mut text = format!(
            "Shared query{} ({}), read by {} models",
            proposal
                .source_table
                .as_ref()
                .map_or(String::new(), |s| format!(" over {s}")),
            proposal.role.replace('_', " "),
            readers.len()
        );
        let sentences = described
            .iter()
            .filter(|d| d.trim_end().ends_with('.'))
            .count();
        if sentences * 2 >= described.len() {
            text.push('.');
        }
        out.evidence.push(if described.is_empty() {
            "description: required by the convention file".into()
        } else {
            "description: written in the style of the consumers' descriptions".into()
        });
        out.description = Some(text);
    }

    // facts
    let columns: BTreeSet<String> = group
        .sites
        .first()
        .map(|s| s.columns.iter().map(|c| c.to_lowercase()).collect())
        .unwrap_or_default();
    let profile = profile_query(pipeline, &group.sql, &DeclaredGrains::new());
    if profile.grain.status == GrainStatus::Derived
        && !profile.grain.keys.is_empty()
        && profile
            .grain
            .keys
            .iter()
            .all(|k| columns.contains(&k.to_lowercase()))
    {
        out.unique_key = profile
            .grain
            .keys
            .iter()
            .map(|k| k.to_lowercase())
            .collect();
        out.evidence.push(format!(
            "uniqueKey {}: the grain is derived from the query",
            out.unique_key.join(", ")
        ));
    }
    let mut non_null = filtered_not_null(&group.sql);
    non_null.retain(|c| columns.contains(c));
    non_null.sort();
    non_null.dedup();
    if !non_null.is_empty() {
        out.evidence.push(format!(
            "nonNull {}: the WHERE clause rejects NULL",
            non_null.join(", ")
        ));
    }
    out.non_null = non_null;
    out
}

/// How many `ref()` calls of the project name one part (`ref("name")`) and how many name two or
/// more (`ref("schema", "name")`).
pub(crate) fn ref_style_counts(pipeline: &Pipeline) -> (usize, usize) {
    static ONE: OnceLock<Regex> = OnceLock::new();
    let one = ONE.get_or_init(|| {
        Regex::new(r#"\$\{\s*ref\(\s*(?:"[^"\\\n]*"|'[^'\\\n]*')\s*\)"#).expect("regex")
    });
    let mut counts = (0, 0);
    for model in pipeline.models.values() {
        counts.0 += one.find_iter(&model.raw_text).count();
        counts.1 += two_part_re().find_iter(&model.raw_text).count();
    }
    counts
}

/// The ref the patch writes to read model `name` (of `schema`).
pub fn ref_expression(name: &str, schema: Option<&str>, two_part: bool) -> String {
    match (two_part, schema) {
        (true, Some(schema)) => format!("${{ref({}, {})}}", js_string(schema), js_string(name)),
        _ => format!("${{ref({})}}", js_string(name)),
    }
}

// ---------------------------------------------------------------------------------- lint

/// The result of linting the new model against the project's rules.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LintReport {
    /// Whether a convention file was applied.
    pub conventions_applied: bool,
    pub violations: Vec<Violation>,
    /// Project-check findings the patch introduces (`check: line`).
    pub new_findings: Vec<String>,
}

impl LintReport {
    pub fn passed(&self) -> bool {
        self.violations.is_empty() && self.new_findings.is_empty()
    }

    pub fn to_json(&self) -> Value {
        json!({
            "passed": self.passed(), "conventions_applied": self.conventions_applied,
            "violations": self.violations.iter().map(|v| json!({"rule": v.rule, "message": v.message})).collect::<Vec<_>>(),
            "new_findings": self.new_findings,
        })
    }
}

/// Lint the loaded patch: the convention rules on the new model, and the project checks that are
/// new compared with the project before the patch.
pub fn lint_patch(
    before: &Pipeline,
    after: &Pipeline,
    shared_key: &str,
    conventions: &Conventions,
) -> LintReport {
    let mut report = LintReport {
        conventions_applied: !conventions.is_empty(),
        ..LintReport::default()
    };
    if let Some(model) = after.models.get(shared_key) {
        report.violations = kumosql_pipeline::conventions::lint(
            conventions,
            &kumosql_pipeline::conventions::ModelShape {
                name: &model.name,
                schema: &model.target.schema,
                tags: &model.tags,
                description: model.description.as_deref(),
            },
        );
    }
    let known: BTreeSet<(String, String, String)> =
        kumosql_pipeline::project_checks::findings(before)
            .into_iter()
            .map(|f| (f.check, f.table, f.line))
            .collect();
    let mut fresh: Vec<String> = kumosql_pipeline::project_checks::findings(after)
        .into_iter()
        .filter(|f| !known.contains(&(f.check.clone(), f.table.clone(), f.line.clone())))
        .map(|f| format!("{}: {}", f.check, f.line))
        .collect();
    fresh.sort();
    fresh.dedup();
    report.new_findings = fresh;
    report
}

// ---------------------------------------------------------------------------------- reuse

/// An existing model that holds the same query, with the proof for each consumer.
#[derive(Debug, Clone, PartialEq)]
pub struct ReuseProposal {
    /// The existing model's key.
    pub model: String,
    pub path: String,
    /// `fingerprint` (the duplicate detector found the same query) or `prover`.
    pub matched_by: String,
    /// Whether every consumer is proved (and admitted) against it. Only then is reuse proposed.
    pub proposed: bool,
    pub reason: String,
    pub verdict: String,
    pub checks: Vec<ModelCheck>,
    pub files: BTreeMap<String, String>,
    pub diff: String,
    pub permitted: bool,
}

impl ReuseProposal {
    pub fn to_json(&self) -> Value {
        json!({
            "model": self.model, "path": self.path, "matched_by": self.matched_by,
            "proposed": self.proposed, "reason": self.reason, "verdict": self.verdict,
            "admission_permitted": self.permitted,
            "changed_files": self.files.keys().collect::<Vec<_>>(), "diff": self.diff,
            "checks": self.checks.iter().map(ModelCheck::to_json).collect::<Vec<_>>(),
        })
    }
}

fn transitive_readers(pipeline: &Pipeline, roots: &BTreeSet<String>) -> BTreeSet<String> {
    let down = pipeline.downstream();
    let mut seen: BTreeSet<String> = roots.clone();
    let mut todo: Vec<String> = roots.iter().cloned().collect();
    while let Some(node) = todo.pop() {
        for child in down.get(&node).into_iter().flatten() {
            if seen.insert(child.clone()) {
                todo.push(child.clone());
            }
        }
    }
    seen
}

fn ident_list(columns: &[String]) -> String {
    columns
        .iter()
        .map(|c| kumosql_sql::printer::ident_to_sql(&Ident::new(c.clone())))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Look for an existing model that already holds the repeated query and, if there is one, prove
/// every consumer against it. Returns the proposal (a rejected candidate is returned with
/// `proposed: false` and the reason) and the number of candidates tried.
pub fn find_reuse(
    before: &Pipeline,
    files: &BTreeMap<String, String>,
    group: &RepeatedCte,
    options: &ExtractOptions<'_>,
    two_part: bool,
    inline: bool,
) -> (Option<ReuseProposal>, usize) {
    let consumer_keys: BTreeSet<String> = group.sites.iter().map(|s| s.model.clone()).collect();
    let excluded = transitive_readers(before, &consumer_keys);
    let wanted: BTreeSet<String> = group.sites[0]
        .columns
        .iter()
        .map(|c| c.to_lowercase())
        .collect();
    let by_fingerprint: BTreeSet<String> = group
        .others
        .iter()
        .filter_map(|o| o.get("model").and_then(Value::as_str).map(str::to_string))
        .collect();
    let mut candidates: Vec<(bool, String)> = Vec::new();
    for (key, model) in &before.models {
        let reusable = matches!(
            model.kind,
            ModelKind::Table | ModelKind::View | ModelKind::MaterializedView | ModelKind::Sql
        );
        if !reusable
            || model.disabled
            || excluded.contains(key)
            || !model.masked_expressions.is_empty()
            || !model.pre_operations.is_empty()
            || !model.post_operations.is_empty()
            || model.path.is_none()
        {
            continue;
        }
        let matched = by_fingerprint.contains(key);
        if matched {
            candidates.push((false, key.clone()));
        } else {
            let output_names = match before.model_query(key) {
                Some(q) => q.output_names(),
                None => select_names(&model.sql),
            };
            if output_names.is_some_and(|names| {
                let cols: BTreeSet<String> = names.into_iter().map(|c| c.to_lowercase()).collect();
                wanted.is_subset(&cols)
            }) {
                candidates.push((true, key.clone()));
            }
        }
    }
    candidates.sort();
    candidates.truncate(MAX_REUSE_CANDIDATES);
    let tried = candidates.len();
    let schema = crate::pipeline_equivalence::prover_schema(before);
    let prove_options = ProveOptions::default().with_schema(schema);
    let prove = |a: &str, b: &str| prove_equivalent(a, b, &prove_options);
    let authority = Authority::from(options.admission);
    let mut best: Option<ReuseProposal> = None;
    for (weak, key) in candidates {
        let model = &before.models[&key];
        let matched_by = if weak { "prover" } else { "fingerprint" };
        let path = model.path.clone().unwrap_or_default();
        let mut reject = |reason: String, checks: Vec<ModelCheck>, verdict: &str| {
            if best.is_none() {
                best = Some(ReuseProposal {
                    model: key.clone(),
                    path: path.clone(),
                    matched_by: matched_by.into(),
                    proposed: false,
                    reason,
                    verdict: verdict.into(),
                    checks,
                    files: BTreeMap::new(),
                    diff: String::new(),
                    permitted: false,
                });
            }
        };
        // The query itself, by the prover.
        let right = format!(
            "SELECT {} FROM ({})",
            ident_list(&group.sites[0].columns),
            model.sql
        );
        let pair = check(
            &prove,
            &key,
            &group.sql,
            &right,
            Some(&prove_options),
            authority,
        );
        if pair.label != PROVEN {
            reject(
                format!(
                    "the prover did not show that {} returns the repeated query's rows: {}",
                    model.name, pair.reason
                ),
                vec![pair],
                "unknown",
            );
            continue;
        }
        // Every consumer, rewritten to read it, against its original.
        let ref_expr = ref_expression(
            &model.name,
            (!inline).then_some(model.target.schema.as_str()),
            two_part && !inline,
        );
        let mut by_path: BTreeMap<&String, Vec<&Site>> = BTreeMap::new();
        for site in &group.sites {
            by_path.entry(&site.path).or_default().push(site);
        }
        let mut changed: BTreeMap<String, String> = BTreeMap::new();
        for (p, sites) in by_path {
            changed.insert(p.clone(), rewrite_cte_bodies(&files[p], &sites, &ref_expr));
        }
        let mut patched = files.clone();
        patched.extend(changed.iter().map(|(k, v)| (k.clone(), v.clone())));
        let Ok(after) = load_from_files(&patched, None) else {
            reject(
                "the project with the consumers rewritten could not be loaded".into(),
                Vec::new(),
                "unknown",
            );
            continue;
        };
        if !after.models.contains_key(&key) {
            reject(
                "the model is missing after the rewrite".into(),
                Vec::new(),
                "unknown",
            );
            continue;
        }
        let checks = verify_extraction(before, &after, &key, group, options);
        let verdict = verdict_of(&[], &checks);
        let admission = admission_of(&[], &checks);
        let bad = checks
            .iter()
            .find(|c| c.role == "edited" && c.label != PROVEN);
        if verdict == PROVEN && admission.permitted && bad.is_none() {
            let diff: String = changed
                .iter()
                .map(|(p, text)| {
                    crate::util::unified_diff(p, files.get(p).map(String::as_str), Some(text))
                })
                .collect();
            return (
                Some(ReuseProposal {
                    model: key.clone(),
                    path,
                    matched_by: matched_by.into(),
                    proposed: true,
                    reason: format!(
                        "{} already returns the repeated query; every consumer is proved against it",
                        model.name
                    ),
                    verdict: verdict.into(),
                    checks,
                    files: changed,
                    diff,
                    permitted: true,
                }),
                tried,
            );
        }
        let reason = match bad {
            Some(c) => format!(
                "consumer {} is not proved against {}: {}",
                c.model, model.name, c.reason
            ),
            None => format!(
                "not every consumer is proved against {} ({verdict})",
                model.name
            ),
        };
        reject(reason, checks, verdict);
    }
    (best, tried)
}

// ---------------------------------------------------------------------------------- materialization

const CADENCES: &[(&str, &str)] = &[
    ("hourly", "hourly"),
    ("daily", "daily"),
    ("nightly", "daily"),
    ("weekly", "weekly"),
    ("monthly", "monthly"),
    ("realtime", "realtime"),
    ("streaming", "realtime"),
];

/// A view or a table, with the evidence.
#[derive(Debug, Clone, PartialEq)]
pub struct Materialization {
    /// `view` or `table`.
    pub recommended: String,
    pub reasons: Vec<String>,
    pub readers: usize,
    pub reader_models: Vec<String>,
    pub node_count: usize,
    pub operations: Vec<String>,
    pub cadences: Vec<String>,
    pub schedules: Vec<String>,
}

impl Materialization {
    pub fn to_json(&self, chosen: &str) -> Value {
        json!({
            "recommended": self.recommended, "chosen": chosen,
            "matches_choice": self.recommended == chosen, "reasons": self.reasons,
            "evidence": {
                "readers": self.readers, "reader_models": self.reader_models,
                "node_count": self.node_count, "operations": self.operations,
                "cadences": self.cadences, "schedules": self.schedules,
                "scan_cost": Value::Null,
                "scan_cost_note": "no table sizes or query costs are read here; the advisor gives a costed answer",
            },
        })
    }
}

/// View or table for the extracted query, from how many models read it, how costly it is to
/// recompute, and how often its readers refresh.
///
/// A table when the query does heavy work (aggregation, a join, a window, DISTINCT, a set
/// operation or at least 40 AST nodes), at least two models read it, and the readers do not
/// refresh at different cadences (a table refreshed at the slowest cadence would serve the faster
/// readers stale rows). Otherwise a view. `schedules` maps a model key to its cron expressions,
/// when known.
pub fn advise_materialization(
    pipeline: &Pipeline,
    group: &RepeatedCte,
    schedules: Option<&BTreeMap<String, Vec<String>>>,
) -> Materialization {
    let readers = consumers(pipeline, group);
    let shape = shape_of(&group.sql);
    let mut operations = Vec::new();
    for (on, label) in [
        (shape.group_by, "aggregation"),
        (shape.join, "join"),
        (shape.window, "window"),
        (shape.distinct, "distinct"),
        (shape.set_operation, "set_operation"),
    ] {
        if on {
            operations.push(label.to_string());
        }
    }
    let mut cadences: BTreeSet<String> = BTreeSet::new();
    for m in &readers {
        for tag in &m.tags {
            if let Some((_, c)) = CADENCES.iter().find(|(t, _)| tag.eq_ignore_ascii_case(t)) {
                cadences.insert((*c).to_string());
            }
        }
    }
    let mut cron: BTreeSet<String> = BTreeSet::new();
    if let Some(schedules) = schedules {
        for key in group
            .sites
            .iter()
            .map(|s| &s.model)
            .collect::<BTreeSet<_>>()
        {
            cron.extend(schedules.get(key).into_iter().flatten().cloned());
        }
    }
    let heavy = !operations.is_empty() || group.node_count >= 40;
    let mixed = cadences.len() > 1 || cron.len() > 1;
    let n = readers.len();
    let mut reasons = Vec::new();
    let table = heavy && n >= 2 && !mixed;
    if table {
        reasons.push(format!(
            "{n} models read it and each would recompute it ({})",
            if operations.is_empty() {
                format!("{} AST nodes", group.node_count)
            } else {
                operations.join(", ")
            }
        ));
    } else {
        if !heavy {
            reasons.push(format!(
                "it is cheap to recompute (a plain select of {} AST nodes)",
                group.node_count
            ));
        }
        if n < 2 {
            reasons.push("fewer than two models read it".into());
        }
        if mixed {
            reasons.push(
                "its readers refresh at different cadences; a table would serve the faster ones stale rows"
                    .into(),
            );
        }
    }
    Materialization {
        recommended: if table { "table" } else { "view" }.into(),
        reasons,
        readers: n,
        reader_models: readers.iter().map(|m| m.name.clone()).collect(),
        node_count: group.node_count,
        operations,
        cadences: cadences.into_iter().collect(),
        schedules: cron.into_iter().collect(),
    }
}
