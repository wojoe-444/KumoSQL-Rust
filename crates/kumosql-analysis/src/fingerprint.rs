//! Cheap output comparison for a pipeline before and after a refactor.
//!
//! A refactor should leave every model's output unchanged. Comparing tables row by row is
//! expensive, so this module generates BigQuery SQL in three tiers:
//!
//! * fingerprints: one aggregate scan per table giving the row count, a whole-row checksum and
//!   one checksum per column. Checksums are `SUM(FARM_FINGERPRINT(TO_JSON_STRING(value)))` in
//!   `BIGNUMERIC`, so they ignore row order, count duplicate rows, never overflow, and treat
//!   `NULL` as a value. Whole-row checksums build the row with columns sorted by name, so a
//!   refactor that only reorders columns still matches.
//! * comparison: the fingerprints of both sides joined into one row per `(model, column)` with a
//!   `matches` flag. A column or model on one side only is fingerprinted on that side, so the
//!   summary reports it rather than a match.
//! * drill-down: for one table, the rows whose multiplicity differs between the sides, or with
//!   key columns, each key that is missing, duplicated or changed with the columns that changed
//!   (`"*"` when only the pairing of values into rows changed within the key).
//!
//! Nothing here runs a query; results are handed back to [`summarize_comparison`] or
//! [`compare_snapshots`]. Every generated query is one read-only SELECT. A match is strong
//! evidence that the compared columns hold the same rows, not a proof (64-bit hashes). Use
//! `normalize` for expected noise such as float rounding, and `ignore_columns` for load
//! timestamps: [`audit_column_suggestions`] proposes them from saved results
//! ([`crate::audit_columns`]); it never applies them.

use crate::audit_columns::truthy;
use std::collections::{BTreeMap, BTreeSet};

use kumosql_pipeline::{ModelKind, Pipeline, Target};
use kumosql_sql::{quote_backtick_ident_escaped, quote_string_literal};
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;

/// The `column_name` of whole-row checksums.
pub const ROW: &str = "*";

fn compared_kind(kind: ModelKind) -> bool {
    matches!(
        kind,
        ModelKind::Table | ModelKind::View | ModelKind::Incremental | ModelKind::Sql
    )
}

/// Where one side of the comparison lives, relative to each model's target
/// (`dataset_suffix: "_dev"` maps `proj.analytics.orders` to `proj.analytics_dev.orders`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Location {
    pub project: Option<String>,
    pub dataset: Option<String>,
    pub dataset_suffix: String,
    pub table_prefix: String,
    pub table_suffix: String,
}

impl Location {
    pub fn table(&self, target: &Target) -> String {
        let project = self
            .project
            .clone()
            .unwrap_or_else(|| target.database.clone());
        let mut dataset = self
            .dataset
            .clone()
            .unwrap_or_else(|| target.schema.clone());
        if !dataset.is_empty() {
            dataset.push_str(&self.dataset_suffix);
        }
        let name = format!("{}{}{}", self.table_prefix, target.name, self.table_suffix);
        [project, dataset, name]
            .into_iter()
            .filter(|p| !p.is_empty())
            .collect::<Vec<_>>()
            .join(".")
    }
}

/// One model's pair of tables and the columns compared between them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableComparison {
    pub model: String,
    pub before_table: String,
    pub after_table: String,
    /// `None`: the columns are unknown and only whole rows are compared.
    pub columns: Option<Vec<String>>,
    pub only_before: Vec<String>,
    pub only_after: Vec<String>,
    pub ignored: Vec<String>,
}

impl TableComparison {
    /// The fingerprints of the `before` table, or of the `after` table: every compared column and
    /// the columns that only this side has.
    pub fn fingerprint_sql(
        &self,
        after: bool,
        r#where: Option<&str>,
        normalize: &BTreeMap<String, String>,
    ) -> String {
        format!(
            "{}\nORDER BY column_name",
            self.select(after, r#where, &lower_keys(normalize))
        )
    }

    /// The fingerprints of both tables side by side. A column that one side lacks has no
    /// checksum there, so it does not match.
    pub fn compare_sql(
        &self,
        r#where: Option<&str>,
        normalize: &BTreeMap<String, String>,
    ) -> String {
        let n = lower_keys(normalize);
        compare_query(
            &self.select(false, r#where, &n),
            &self.select(true, r#where, &n),
        )
    }

    fn select(&self, after: bool, r#where: Option<&str>, n: &BTreeMap<String, String>) -> String {
        let (table, extra) = if after {
            (&self.after_table, &self.only_after)
        } else {
            (&self.before_table, &self.only_before)
        };
        fingerprint_select(
            &self.model,
            table,
            self.columns.as_deref(),
            r#where,
            n,
            extra,
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComparisonDiagnostic {
    pub model: String,
    pub code: String,
    pub message: String,
}

/// The tables to compare for a pipeline, and the SQL to compare them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComparisonPlan {
    pub tables: Vec<TableComparison>,
    pub normalize: BTreeMap<String, String>,
    pub r#where: BTreeMap<String, String>,
    pub diagnostics: Vec<ComparisonDiagnostic>,
    /// Models in one pipeline only (the missing side's table is `""`).
    pub unmatched: Vec<TableComparison>,
}

impl ComparisonPlan {
    pub fn table(&self, model: &str) -> Option<&TableComparison> {
        self.tables.iter().find(|t| t.model == model)
    }

    /// One query fingerprinting every `before` or `after` table.
    pub fn fingerprint_sql(&self, side: &str) -> Result<String, String> {
        Ok(format!(
            "{}\nORDER BY model, column_name",
            self.fingerprint_union(side)?
        ))
    }

    /// One query comparing every model's fingerprints on both sides.
    pub fn compare_sql(&self) -> Result<String, String> {
        Ok(compare_query(
            &self.fingerprint_union("before")?,
            &self.fingerprint_union("after")?,
        ))
    }

    fn fingerprint_union(&self, side: &str) -> Result<String, String> {
        if side != "before" && side != "after" {
            return Err("side must be 'before' or 'after'".into());
        }
        let parts: Vec<String> = self
            .tables
            .iter()
            .chain(self.unmatched.iter())
            .filter_map(|t| {
                let table = if side == "before" {
                    &t.before_table
                } else {
                    &t.after_table
                };
                if table.is_empty() {
                    return None;
                }
                let extra = if side == "before" {
                    &t.only_before
                } else {
                    &t.only_after
                };
                Some(fingerprint_select(
                    &t.model,
                    table,
                    t.columns.as_deref(),
                    self.r#where.get(&t.model).map(String::as_str),
                    &self.normalize,
                    extra,
                ))
            })
            .collect();
        union(parts)
    }

    /// Rows that differ for one model (see [`diff_rows_sql`]).
    pub fn drilldown_sql(
        &self,
        model: &str,
        keys: &[String],
        columns: Option<&[String]>,
        limit: usize,
    ) -> Result<String, String> {
        let t = self
            .table(model)
            .ok_or_else(|| format!("no comparison for {model}"))?;
        let chosen = drilldown_columns(t.columns.as_deref(), keys, columns);
        diff_rows_sql(
            &t.before_table,
            &t.after_table,
            chosen.as_deref(),
            keys,
            self.r#where.get(model).map(String::as_str),
            &self.normalize,
            limit,
        )
    }
}

/// The outcome of comparing one model's fingerprints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelDiff {
    pub model: String,
    /// `match`, `mismatch`, `missing_before`, `missing_after` or `incomplete`.
    pub status: String,
    pub before_rows: Option<i64>,
    pub after_rows: Option<i64>,
    pub mismatched_columns: Vec<String>,
    pub note: String,
}

impl ModelDiff {
    pub fn matches(&self) -> bool {
        self.status == "match"
    }
}

/// How each side is placed: a [`Location`] or a function of the target.
pub enum Locator<'f> {
    At(Location),
    With(Box<dyn Fn(&Target) -> String + 'f>),
}

impl Locator<'_> {
    fn locate(&self, target: &Target) -> String {
        match self {
            Locator::At(l) => l.table(target),
            Locator::With(f) => f(target),
        }
    }
}

/// Options of [`plan_output_comparison`].
#[derive(Default)]
pub struct PlanOptions<'f> {
    pub before_location: Option<Locator<'f>>,
    pub after_location: Option<Locator<'f>>,
    pub models: Option<BTreeSet<String>>,
    /// column -> SQL template with `{col}` (`ROUND({col}, 6)`), applied on both sides.
    pub normalize: BTreeMap<String, String>,
    pub ignore_columns: Vec<String>,
    /// model -> predicate limiting both scans (a partition filter).
    pub r#where: BTreeMap<String, String>,
}

fn known(columns: &[String]) -> bool {
    !columns.is_empty() && columns.iter().all(|c| !c.is_empty() && c != "*")
}

/// Plan an output comparison from `(name, sql)` pairs and optional source schema.
pub fn plan_output_comparison_sql(
    models: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>,
    source_schema: Option<kumosql_pipeline::SourceSchema>,
    after: Option<Vec<(String, String)>>,
    options: PlanOptions<'_>,
) -> Result<ComparisonPlan, String> {
    let before_pipeline = Pipeline::from_queries(models, source_schema.clone());
    let after_pipeline = after.map(|a| Pipeline::from_queries(a, source_schema));
    plan_output_comparison(&before_pipeline, after_pipeline.as_ref(), options)
}

/// Plan a comparison of every model's output before and after a refactor (`after` defaults to
/// `before`: the same code built into two places).
pub fn plan_output_comparison(
    before: &Pipeline,
    after: Option<&Pipeline>,
    options: PlanOptions<'_>,
) -> Result<ComparisonPlan, String> {
    let before_location = options
        .before_location
        .unwrap_or(Locator::At(Location::default()));
    let after_location = options
        .after_location
        .unwrap_or(Locator::At(Location::default()));
    let after = after.unwrap_or(before);
    let ignored: BTreeSet<String> = options
        .ignore_columns
        .iter()
        .map(|c| c.to_lowercase())
        .collect();
    let compared = |p: &Pipeline, k: &str| p.models.get(k).is_some_and(|m| compared_kind(m.kind));
    let before_keys: Vec<String> = before
        .topological_order()
        .iter()
        .filter(|k| compared(before, k))
        .cloned()
        .collect();
    let after_keys: BTreeSet<String> = after
        .models
        .keys()
        .filter(|k| compared(after, k))
        .cloned()
        .collect();
    let mut diagnostics = Vec::new();
    if let Some(selected) = &options.models {
        for key in selected {
            if !before.models.contains_key(key) && !after.models.contains_key(key) {
                diagnostics.push(ComparisonDiagnostic {
                    model: key.clone(),
                    code: "unknown_model".into(),
                    message: "no such model".into(),
                });
            }
        }
    }
    let selected = |k: &str| options.models.as_ref().is_none_or(|s| s.contains(k));
    let one_sided = |key: &str, b: String, a: String, p: &Pipeline| -> TableComparison {
        let columns = p.output_columns(key);
        TableComparison {
            model: key.into(),
            before_table: b,
            after_table: a,
            columns: known(&columns).then(|| {
                columns
                    .into_iter()
                    .filter(|c| !ignored.contains(&c.to_lowercase()))
                    .collect()
            }),
            only_before: Vec::new(),
            only_after: Vec::new(),
            ignored: Vec::new(),
        }
    };
    let mut tables = Vec::new();
    let mut unmatched = Vec::new();
    for key in &before_keys {
        if !selected(key) {
            continue;
        }
        if !after_keys.contains(key) {
            diagnostics.push(ComparisonDiagnostic {
                model: key.clone(),
                code: "missing_after".into(),
                message: "model is not in the refactored pipeline".into(),
            });
            unmatched.push(one_sided(
                key,
                before_location.locate(&before.models[key].target),
                String::new(),
                before,
            ));
            continue;
        }
        let before_table = before_location.locate(&before.models[key].target);
        let after_table = after_location.locate(&after.models[key].target);
        if before_table == after_table {
            return Err(format!(
                "{key}: before and after resolve to the same table {before_table}"
            ));
        }
        let bc = before.output_columns(key);
        let ac = after.output_columns(key);
        if !known(&bc) || !known(&ac) {
            diagnostics.push(ComparisonDiagnostic {
                model: key.clone(),
                code: "unknown_columns".into(),
                message: "output columns are unknown; comparing whole rows only, which is sensitive to column order and cannot apply normalize or ignore_columns".into(),
            });
            tables.push(TableComparison {
                model: key.clone(),
                before_table,
                after_table,
                columns: None,
                only_before: Vec::new(),
                only_after: Vec::new(),
                ignored: Vec::new(),
            });
            continue;
        }
        let al: BTreeSet<String> = ac.iter().map(|c| c.to_lowercase()).collect();
        let bl: BTreeSet<String> = bc.iter().map(|c| c.to_lowercase()).collect();
        let shared: Vec<String> = bc
            .iter()
            .filter(|c| al.contains(&c.to_lowercase()) && !ignored.contains(&c.to_lowercase()))
            .cloned()
            .collect();
        let only_before: Vec<String> = bc
            .iter()
            .filter(|c| !al.contains(&c.to_lowercase()) && !ignored.contains(&c.to_lowercase()))
            .cloned()
            .collect();
        let only_after: Vec<String> = ac
            .iter()
            .filter(|c| !bl.contains(&c.to_lowercase()) && !ignored.contains(&c.to_lowercase()))
            .cloned()
            .collect();
        if !only_before.is_empty() || !only_after.is_empty() {
            diagnostics.push(ComparisonDiagnostic {
                model: key.clone(),
                code: "columns_differ".into(),
                message: format!("only before: {only_before:?}; only after: {only_after:?}"),
            });
        }
        tables.push(TableComparison {
            model: key.clone(),
            before_table,
            after_table,
            columns: Some(shared),
            only_before,
            only_after,
            ignored: bc
                .iter()
                .filter(|c| ignored.contains(&c.to_lowercase()))
                .cloned()
                .collect(),
        });
    }
    for key in after_keys.iter().filter(|k| !before_keys.contains(k)) {
        if selected(key) {
            diagnostics.push(ComparisonDiagnostic {
                model: key.clone(),
                code: "missing_before".into(),
                message: "model is new in the refactored pipeline".into(),
            });
            unmatched.push(one_sided(
                key,
                String::new(),
                after_location.locate(&after.models[key].target),
                after,
            ));
        }
    }
    Ok(ComparisonPlan {
        tables,
        normalize: options
            .normalize
            .into_iter()
            .map(|(k, v)| (k.to_lowercase(), v))
            .collect(),
        r#where: options.r#where,
        diagnostics,
        unmatched,
    })
}

fn drilldown_columns(
    known: Option<&[String]>,
    keys: &[String],
    columns: Option<&[String]>,
) -> Option<Vec<String>> {
    let Some(columns) = columns else {
        return known.map(<[String]>::to_vec);
    };
    let lowered: BTreeSet<String> = keys.iter().map(|k| k.to_lowercase()).collect();
    let mut chosen: Vec<String> = keys.to_vec();
    chosen.extend(
        columns
            .iter()
            .filter(|c| !lowered.contains(&c.to_lowercase()) && *c != ROW)
            .cloned(),
    );
    Some(chosen)
}

fn lower_keys(normalize: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    normalize
        .iter()
        .map(|(k, v)| (k.to_lowercase(), v.clone()))
        .collect()
}

/// Fingerprint one table: rows of `(model, column_name, row_count, checksum)`.
pub fn table_fingerprint_sql(
    table: &str,
    columns: Option<&[String]>,
    label: Option<&str>,
    r#where: Option<&str>,
    normalize: &BTreeMap<String, String>,
) -> String {
    format!(
        "{}\nORDER BY column_name",
        fingerprint_select(
            label.unwrap_or(table),
            table,
            columns,
            r#where,
            &lower_keys(normalize),
            &[]
        )
    )
}

/// Compare two tables' fingerprints: one row per column with a `matches` flag.
pub fn compare_tables_sql(
    before_table: &str,
    after_table: &str,
    columns: Option<&[String]>,
    label: Option<&str>,
    r#where: Option<&str>,
    normalize: &BTreeMap<String, String>,
) -> String {
    let label = label.unwrap_or(after_table);
    let n = lower_keys(normalize);
    compare_query(
        &fingerprint_select(label, before_table, columns, r#where, &n, &[]),
        &fingerprint_select(label, after_table, columns, r#where, &n, &[]),
    )
}

/// Rows that differ between two tables, projected onto `columns` (a bag difference, or keyed).
pub fn diff_rows_sql(
    before_table: &str,
    after_table: &str,
    columns: Option<&[String]>,
    keys: &[String],
    r#where: Option<&str>,
    normalize: &BTreeMap<String, String>,
    limit: usize,
) -> Result<String, String> {
    if limit < 1 {
        return Err("limit must be positive".into());
    }
    let n = lower_keys(normalize);
    if keys.is_empty() {
        return Ok(bag_diff(
            before_table,
            after_table,
            columns,
            r#where,
            &n,
            limit,
        ));
    }
    let Some(columns) = columns else {
        return Err("keyed drill-down needs the column list".into());
    };
    Ok(keyed_diff(
        before_table,
        after_table,
        columns,
        keys,
        r#where,
        &n,
        limit,
    ))
}

fn bag_diff(
    before: &str,
    after: &str,
    columns: Option<&[String]>,
    r#where: Option<&str>,
    n: &BTreeMap<String, String>,
    limit: usize,
) -> String {
    let side = |table: &str| {
        format!(
            "  SELECT {} AS row_json, COUNT(*) AS n\n  FROM {} AS t{}\n  GROUP BY row_json",
            row_json(columns, n),
            table_sql(table),
            where_sql(r#where)
        )
    };
    format!(
        "WITH before_rows AS (\n{}\n),\nafter_rows AS (\n{}\n)\nSELECT\n  CASE WHEN a.row_json IS NULL THEN 'only_before'\n       WHEN b.row_json IS NULL THEN 'only_after'\n       ELSE 'count_differs' END AS status,\n  COALESCE(b.n, 0) AS before_count,\n  COALESCE(a.n, 0) AS after_count,\n  COALESCE(b.row_json, a.row_json) AS row_json\nFROM before_rows AS b\nFULL OUTER JOIN after_rows AS a ON b.row_json = a.row_json\nWHERE COALESCE(b.n, 0) != COALESCE(a.n, 0)\nORDER BY row_json\nLIMIT {limit}",
        side(before),
        side(after)
    )
}

fn keyed_diff(
    before: &str,
    after: &str,
    columns: &[String],
    keys: &[String],
    r#where: Option<&str>,
    n: &BTreeMap<String, String>,
    limit: usize,
) -> String {
    let key_lower: BTreeSet<String> = keys.iter().map(|k| k.to_lowercase()).collect();
    let values: Vec<&String> = columns
        .iter()
        .filter(|c| !key_lower.contains(&c.to_lowercase()))
        .collect();
    let key_json = format!(
        "TO_JSON_STRING(STRUCT({}))",
        keys.iter()
            .map(|k| struct_field(k, n))
            .collect::<Vec<_>>()
            .join(", ")
    );
    let rj = row_json(Some(columns), n);
    let side = |table: &str| {
        let checksums: String = values
            .iter()
            .enumerate()
            .map(|(i, c)| format!(",\n    {} AS c{i}", checksum(&value_json(c, n))))
            .collect();
        format!(
            "  SELECT\n    {key_json} AS key_json,\n    COUNT(*) AS n{checksums},\n    {} AS row_checksum,\n    ANY_VALUE({rj}) AS row_json\n  FROM {} AS t{}\n  GROUP BY key_json",
            checksum(&rj),
            table_sql(table),
            where_sql(r#where)
        )
    };
    let same: Vec<String> = (0..values.len())
        .map(|i| format!("b.c{i} = a.c{i}"))
        .collect();
    let same_rows = "b.row_checksum = a.row_checksum".to_string();
    let mut flags: Vec<String> = values
        .iter()
        .enumerate()
        .map(|(i, c)| {
            format!(
                "STRUCT({} AS name, {} AS same)",
                quote_string_literal(c),
                same[i]
            )
        })
        .collect();
    let all_same = if same.is_empty() {
        "TRUE".to_string()
    } else {
        same.join(" AND ")
    };
    flags.push(format!(
        "STRUCT({} AS name, {same_rows} OR NOT ({all_same}) AS same)",
        quote_string_literal(ROW)
    ));
    let changed = format!(
        "ARRAY(SELECT f.name FROM UNNEST([{}]) AS f WHERE NOT f.same)",
        flags.join(", ")
    );
    let differs: String = same
        .iter()
        .chain(std::iter::once(&same_rows))
        .map(|c| format!("\n   OR NOT ({c})"))
        .collect();
    format!(
        "WITH before_keys AS (\n{}\n),\nafter_keys AS (\n{}\n)\nSELECT\n  CASE WHEN a.key_json IS NULL THEN 'only_before'\n       WHEN b.key_json IS NULL THEN 'only_after'\n       WHEN b.n != a.n THEN 'row_count_differs'\n       ELSE 'changed' END AS status,\n  COALESCE(b.key_json, a.key_json) AS key_json,\n  COALESCE(b.n, 0) AS before_count,\n  COALESCE(a.n, 0) AS after_count,\n  {changed} AS changed_columns,\n  b.row_json AS before_row,\n  a.row_json AS after_row\nFROM before_keys AS b\nFULL OUTER JOIN after_keys AS a ON b.key_json = a.key_json\nWHERE a.key_json IS NULL OR b.key_json IS NULL OR b.n != a.n{differs}\nORDER BY key_json\nLIMIT {limit}",
        side(before),
        side(after)
    )
}

fn fingerprint_select(
    label: &str,
    table: &str,
    columns: Option<&[String]>,
    r#where: Option<&str>,
    n: &BTreeMap<String, String>,
    extra: &[String],
) -> String {
    let mut entries: Vec<(String, String)> = vec![(ROW.to_string(), row_json(columns, n))];
    for c in columns.unwrap_or(&[]).iter().chain(extra.iter()) {
        entries.push((c.clone(), value_json(c, n)));
    }
    let aggregates: String = entries
        .iter()
        .enumerate()
        .map(|(i, (_, e))| format!(",\n    {} AS c{i}", checksum(e)))
        .collect();
    let structs = entries
        .iter()
        .enumerate()
        .map(|(i, (name, _))| {
            format!(
                "STRUCT({} AS column_name, CAST(s.c{i} AS STRING) AS checksum)",
                quote_string_literal(name)
            )
        })
        .collect::<Vec<_>>()
        .join(",\n    ");
    format!(
        "SELECT {} AS model, x.column_name, s.row_count, x.checksum\nFROM (\n  SELECT\n    COUNT(*) AS row_count{aggregates}\n  FROM {} AS t{}\n) AS s\nCROSS JOIN UNNEST([\n    {structs}\n]) AS x",
        quote_string_literal(label),
        table_sql(table),
        where_sql(r#where)
    )
}

fn compare_query(before: &str, after: &str) -> String {
    format!(
        "WITH before_fp AS (\n{}\n),\nafter_fp AS (\n{}\n)\nSELECT\n  model,\n  column_name,\n  b.row_count AS before_rows,\n  a.row_count AS after_rows,\n  b.checksum AS before_checksum,\n  a.checksum AS after_checksum,\n  COALESCE(b.row_count = a.row_count AND b.checksum = a.checksum, FALSE) AS matches\nFROM before_fp AS b\nFULL OUTER JOIN after_fp AS a USING (model, column_name)\nORDER BY model, column_name",
        indent(before),
        indent(after)
    )
}

fn checksum(json_expression: &str) -> String {
    format!("COALESCE(SUM(CAST(FARM_FINGERPRINT({json_expression}) AS BIGNUMERIC)), 0)")
}

fn row_json(columns: Option<&[String]>, n: &BTreeMap<String, String>) -> String {
    let Some(columns) = columns else {
        return "TO_JSON_STRING(t)".into();
    };
    let mut ordered: Vec<&String> = columns.iter().collect();
    ordered.sort_by(|a, b| a.to_lowercase().cmp(&b.to_lowercase()).then(a.cmp(b)));
    format!(
        "TO_JSON_STRING(STRUCT({}))",
        ordered
            .iter()
            .map(|c| struct_field(c, n))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

fn value_json(column: &str, n: &BTreeMap<String, String>) -> String {
    format!("TO_JSON_STRING({})", value(column, n))
}

fn struct_field(column: &str, n: &BTreeMap<String, String>) -> String {
    format!(
        "{} AS {}",
        value(column, n),
        quote_backtick_ident_escaped(column)
    )
}

fn value(column: &str, n: &BTreeMap<String, String>) -> String {
    let reference = format!("t.{}", quote_backtick_ident_escaped(column));
    match n.get(&column.to_lowercase()) {
        Some(template) => template.replace("{col}", &reference),
        None => reference,
    }
}

fn table_sql(name: &str) -> String {
    quote_backtick_ident_escaped(name.trim_matches('`'))
}

fn where_sql(p: Option<&str>) -> String {
    p.filter(|p| !p.is_empty())
        .map(|p| format!("\n  WHERE {p}"))
        .unwrap_or_default()
}

fn union(parts: Vec<String>) -> Result<String, String> {
    if parts.is_empty() {
        return Err("nothing to compare".into());
    }
    Ok(parts
        .iter()
        .map(|p| format!("(\n{}\n)", indent(p)))
        .collect::<Vec<_>>()
        .join("\nUNION ALL\n"))
}

fn indent(sql: &str) -> String {
    sql.lines()
        .map(|l| {
            if l.is_empty() {
                String::new()
            } else {
                format!("  {l}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn int(v: Option<&Json>) -> Option<i64> {
    match v? {
        Json::Number(n) => n.as_i64(),
        Json::String(s) => s.parse().ok(),
        _ => None,
    }
}

fn text(v: Option<&Json>) -> Option<String> {
    match v? {
        Json::Null => None,
        Json::String(s) => Some(s.clone()),
        other => Some(other.to_string()),
    }
}

/// Summarise the rows of a comparison query into one result per model.
pub fn summarize_comparison(rows: &[BTreeMap<String, Json>]) -> Vec<ModelDiff> {
    let mut by_model: BTreeMap<String, Vec<&BTreeMap<String, Json>>> = BTreeMap::new();
    for row in rows {
        let model = text(row.get("model")).unwrap_or_default();
        by_model.entry(model).or_default().push(row);
    }
    let mut out = Vec::new();
    for (model, model_rows) in by_model {
        let Some(whole) = model_rows
            .iter()
            .find(|r| text(r.get("column_name")).as_deref() == Some(ROW))
        else {
            out.push(ModelDiff {
                model,
                status: "incomplete".into(),
                before_rows: None,
                after_rows: None,
                mismatched_columns: Vec::new(),
                note: "the results hold no whole-row checksum".into(),
            });
            continue;
        };
        let before_rows = int(whole.get("before_rows"));
        let after_rows = int(whole.get("after_rows"));
        let base = |status: &str, b: Option<i64>, a: Option<i64>| ModelDiff {
            model: model.clone(),
            status: status.into(),
            before_rows: b,
            after_rows: a,
            mismatched_columns: Vec::new(),
            note: String::new(),
        };
        if text(whole.get("before_checksum")).is_none() {
            out.push(base("missing_before", None, after_rows));
            continue;
        }
        if text(whole.get("after_checksum")).is_none() {
            out.push(base("missing_after", before_rows, None));
            continue;
        }
        let columns: Vec<&&BTreeMap<String, Json>> = model_rows
            .iter()
            .filter(|r| text(r.get("column_name")).as_deref() != Some(ROW))
            .collect();
        let name = |r: &BTreeMap<String, Json>| text(r.get("column_name")).unwrap_or_default();
        let mismatched: Vec<String> = columns
            .iter()
            .filter(|r| !truthy(r.get("matches")))
            .map(|r| name(r))
            .collect();
        let only_before: Vec<String> = columns
            .iter()
            .filter(|r| text(r.get("after_checksum")).is_none())
            .map(|r| name(r))
            .collect();
        let only_after: Vec<String> = columns
            .iter()
            .filter(|r| text(r.get("before_checksum")).is_none())
            .map(|r| name(r))
            .collect();
        if truthy(whole.get("matches")) && mismatched.is_empty() {
            out.push(base("match", before_rows, after_rows));
            continue;
        }
        let mut notes = Vec::new();
        if !only_before.is_empty() {
            notes.push(format!("columns only before: {}", only_before.join(", ")));
        }
        if !only_after.is_empty() {
            notes.push(format!("columns only after: {}", only_after.join(", ")));
        }
        let changed: Vec<String> = mismatched
            .iter()
            .filter(|c| !only_before.contains(c) && !only_after.contains(c))
            .cloned()
            .collect();
        if before_rows != after_rows {
            notes.push(format!(
                "row count {} before, {} after",
                before_rows.map_or("None".into(), |v| v.to_string()),
                after_rows.map_or("None".into(), |v| v.to_string())
            ));
        } else if !changed.is_empty() {
            notes.push(format!("values differ in {}", changed.join(", ")));
        } else if !truthy(whole.get("matches")) {
            notes.push("whole-row checksums differ but every column checksum matches: values may have moved between rows".into());
        }
        out.push(ModelDiff {
            mismatched_columns: mismatched,
            note: notes.join("; "),
            ..base("mismatch", before_rows, after_rows)
        });
    }
    out
}

/// Compare the saved results of two [`ComparisonPlan::fingerprint_sql`] runs.
pub fn compare_snapshots(
    before_rows: &[BTreeMap<String, Json>],
    after_rows: &[BTreeMap<String, Json>],
) -> Vec<ModelDiff> {
    summarize_comparison(&join_snapshots(before_rows, after_rows))
}

/// Two saved fingerprint runs joined into the rows a [`ComparisonPlan::compare_sql`] run returns.
pub fn join_snapshots(
    before_rows: &[BTreeMap<String, Json>],
    after_rows: &[BTreeMap<String, Json>],
) -> Vec<BTreeMap<String, Json>> {
    let index =
        |rows: &[BTreeMap<String, Json>]| -> BTreeMap<(String, String), BTreeMap<String, Json>> {
            rows.iter()
                .map(|r| {
                    (
                        (
                            text(r.get("model")).unwrap_or_default(),
                            text(r.get("column_name")).unwrap_or_default(),
                        ),
                        r.clone(),
                    )
                })
                .collect()
        };
    let (before, after) = (index(before_rows), index(after_rows));
    let keys: BTreeSet<(String, String)> = before.keys().chain(after.keys()).cloned().collect();
    keys.into_iter()
        .map(|key| {
            let (b, a) = (before.get(&key), after.get(&key));
            let bc = b.and_then(|r| int(r.get("row_count")));
            let ac = a.and_then(|r| int(r.get("row_count")));
            let bs = b.and_then(|r| text(r.get("checksum")));
            let as_ = a.and_then(|r| text(r.get("checksum")));
            let matches = b.is_some() && a.is_some() && bc == ac && bs == as_;
            BTreeMap::from([
                ("model".to_string(), Json::String(key.0.clone())),
                ("column_name".to_string(), Json::String(key.1.clone())),
                (
                    "before_rows".to_string(),
                    bc.map(Json::from).unwrap_or(Json::Null),
                ),
                (
                    "after_rows".to_string(),
                    ac.map(Json::from).unwrap_or(Json::Null),
                ),
                (
                    "before_checksum".to_string(),
                    bs.map(Json::String).unwrap_or(Json::Null),
                ),
                (
                    "after_checksum".to_string(),
                    as_.map(Json::String).unwrap_or(Json::Null),
                ),
                ("matches".to_string(), Json::Bool(matches)),
            ])
        })
        .collect()
}

// ------------------------------------------------------------------ audit columns

/// Audit columns the results of `compare-outputs` point to, as suggestions only: the comparison
/// itself is unchanged and nothing is applied.
///
/// `results` are the rows of a [`ComparisonPlan::compare_sql`] run, or the *before* fingerprints
/// when `after` (the after fingerprints) is given. `previous` confirms the suggestions with an
/// earlier run: the earlier compare results, or, with two fingerprint files, the snapshot taken
/// before `results` (the two pairs then share a snapshot, so they are consecutive).
pub fn audit_column_suggestions(
    results: &[BTreeMap<String, Json>],
    after: Option<&[BTreeMap<String, Json>]>,
    previous: Option<&[BTreeMap<String, Json>]>,
) -> crate::audit_columns::ByModel {
    use crate::audit_columns::{confirm_by_model, propose_from_comparison, MIN_ROWS};
    let joined = match after {
        Some(after) => join_snapshots(results, after),
        None => results.to_vec(),
    };
    let found = propose_from_comparison(&joined, MIN_ROWS);
    let Some(previous) = previous else {
        return found;
    };
    let earlier = match after {
        Some(_) => join_snapshots(previous, results),
        None => previous.to_vec(),
    };
    confirm_by_model(&propose_from_comparison(&earlier, MIN_ROWS), &found)
}

/// One line per suggestion, as `compare-outputs summarize` prints them after its verdicts.
pub fn audit_suggestion_lines(found: &crate::audit_columns::ByModel) -> Vec<String> {
    let mut lines = Vec::new();
    for (model, candidates) in found {
        for c in candidates {
            let pairs = if c.confidence == "high" {
                "two runs agree"
            } else {
                "one run; --previous can confirm it"
            };
            lines.push(format!(
                "suggestion: {model}: {} looks like an audit column ({} confidence, {pairs}): {}. To skip it, rerun with --ignore-column {}. Nothing was applied.",
                c.column, c.confidence, c.reason, c.column
            ));
        }
    }
    lines
}
