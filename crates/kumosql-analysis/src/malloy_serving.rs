//! Can Malloy queries serve a table? Compile a file's `run:` statements offline, stack them and
//! compare the result with a target table: columns, types, grain, additivity, layout and,
//! on request, equivalence.
//!
//! ```text
//! source: orders is bigquery.table('proj.raw.orders') extend {
//!   join_one: regions is bigquery.table('proj.raw.regions') on region_id = regions.id
//!   dimension: status_group is pick 'open' when status = 'new' else 'closed'
//!   measure: revenue is amount.sum()
//!   measure: order_count is count()
//! }
//! run: orders -> { group_by: regions.name; aggregate: revenue, order_count }
//! run: orders -> { group_by: status_group; aggregate: revenue }
//! ```
//!
//! [`check_serving`] reads the sources with [`kumosql_pipeline::malloy::read_malloy`] (the run
//! file and its imports, read through a caller-supplied loader such as
//! [`kumosql_pipeline::malloy_check::import_loader`]), compiles every run to BigQuery SQL and
//! stacks the runs as `UNION ALL BY NAME`. There is no Malloy compiler in the workspace, so this
//! is a small, honest one for the common subset:
//!
//! * `run: src -> { group_by: ..., aggregate: ..., where: ..., having: ..., order_by: ...,
//!   limit: ..., timezone: ... }`, `run: src -> view_name` (a `view:` of the source),
//!   `run: named_query`;
//! * dimension and measure references, expanded recursively, and join paths `alias.field` with
//!   the `LEFT JOIN`s the source declares (`join_one: x with fk`, `join_one: x is ... on ...`,
//!   `join_many: x on ...`, `join_cross: x [on ...]`, a cross join without `on` as `ON TRUE`);
//! * aggregates `count()`, `count(x)` and `count(distinct x)` (both distinct counts),
//!   `x.count()`, `sum(x)`, `x.sum()`, `avg`, `min`, `max`, filtered aggregates
//!   `agg { where: ... }`, literals (including `@YYYY-MM-DD` dates and `@YYYY-MM-DD HH:MM:SS`
//!   timestamps), arithmetic, comparisons, `|` alternations (`x = 'a' | 'b'` as `IN`,
//!   `x != 'a' | 'b'` as `COALESCE(NOT IN, TRUE)`, and boolean `a | b` as `OR`), pattern matches
//!   `~` / `!~` (SQL `LIKE`, `r'...'` regex via `REGEXP_CONTAINS`, and `|` combinations),
//!   `and`/`or`/`not`, `is null`, a few scalar functions and casts to `string`, `date`,
//!   `timestamp` and `boolean`. `!=`, `!~` and `not` keep Malloy's null handling
//!   (`COALESCE(..., TRUE)`); a sum keeps Malloy's 0 for no values (`COALESCE(SUM(x), 0)`); `%`
//!   is `MOD`.
//! * `pick v when c ... [else e]`, chained; without `else` a value no arm picks is NULL.
//! * `?` (apply): `x ? 'a' | 'b'` (as `IN`), partial comparisons `x ? > 5 & < 10` (`&` and, `|`
//!   or, brackets), `x ? 1 to 10` (`>= 1` and `< 10`), `x ? ~ 'a%'`, `x ? r'...'`, `x ? null`,
//!   and the applied pick `x ? pick v when < 5 pick when 'a' [else e]` (`pick when` picks `x`
//!   itself; without `else` an unmatched `x` stays itself, refused when its type differs from the
//!   picked values').
//! * `now` (BigQuery `CURRENT_TIMESTAMP()`) and its casts (`now::date`, in the query timezone).
//! * Temporal filter literals `x ~ f'...'` / `x !~ f'...'` on DATE and TIMESTAMP values: the forms
//!   of Malloy's temporal filter language (`2024`, `2024-Q2`, `2024-03`, `today`, `last 7 days`,
//!   `this month`, `3 days ago`, `before today`, `2024 to 2025`, `not null`, `and`/`or`/`not`,
//!   ...; see `malloy_time_filter`), computed in the query timezone with weeks starting on Sunday.
//!   Other filter literals (strings, numbers) and values of unknown type are refused by name.
//! * Timeframes on DATE and TIMESTAMP values (see `malloy_timeframe`): truncation
//!   `x.year` / `.quarter` / `.month` / `.week` / `.day` (and `.hour` / `.minute` / `.second` on
//!   timestamps), keeping the value's type, with weeks starting on Sunday; extraction
//!   `year(x)`, `quarter(x)`, `month(x)`, `week(x)`, `day(x)`, `day_of_week(x)` (1 is Sunday),
//!   `day_of_year(x)` and, on timestamps, `hour(x)`, `minute(x)`, `second(x)`, as INT64; offsets
//!   `x + 7 days`, `x - 1 month` (a whole-number count; hours and shorter on timestamps only);
//!   interval measurement `days(a to b)` (`seconds` to `days` on both types, rounded down;
//!   `weeks` to `years` in whole calendar periods between dates); `x ? a for N units`; and
//!   `x ? y.month`, which Malloy reads as "within that month" (a bare truncated value on the
//!   right of `?`; `=`, `<` and the other comparisons compare with the truncated value itself).
//!   Timestamps are truncated, extracted and moved by days or longer in the civil time of the
//!   query timezone (UTC when none is set), as Malloy's BigQuery dialect does. An unnamed
//!   `group_by: x.month` is named `x`. Values of unknown type (pass a schema), DATETIME values,
//!   and units a DATE does not have are refused with the reason.
//! * Aggregate locality and fan-out, as Malloy defines them. `sum(x)`, `avg(x)`, `count()` and
//!   `source.sum(x)` are computed at the grain of the source they are written in, `j.sum(x)` and
//!   `j.count()` at join `j`'s grain, `j.f.sum()` at the grain of `f`'s source (a measure of a
//!   joined source at that source's grain). When the run's joins repeat the rows of that grain
//!   (a `join_many` or `join_cross` anywhere, or a `join_one` above the grain), the aggregate uses
//!   Malloy's keyed (symmetric) form on the grain's `primary_key`:
//!   `SUM(DISTINCT hash(key) + value) - SUM(DISTINCT hash(key))` with a 64-bit
//!   `FARM_FINGERPRINT` and values rounded to 9 decimal places, `COUNT(DISTINCT key)`, and their
//!   ratio for `avg`; otherwise (for example at the leaf of the only `join_many` path) the plain
//!   aggregate. A grain without a `primary_key`, a value its grain's row does not determine
//!   (`sum(join_many_alias.x)`: Malloy's own "cannot compute `sum` across `join_many`" error) and
//!   a BIGNUMERIC keyed sum are refused with the reason. `count(x)`, `min` and `max` are the
//!   same at any grain.
//!
//! Anything else (`nest:`, `calculate:`, `select:`, multi-stage pipelines, refinements,
//! granular time literals such as `@2024-03`, `accept:` and `except:` in the source
//! or a joined source, definitions that refer to each other in a cycle,
//! `limit` without `order_by` (Malloy's default ordering)) makes that run `unknown` with the
//! reason; the rest of the report is still produced. `join_one` joins are read as many-to-one on
//! the joined source's key, as Malloy assumes; that assumption is listed in the report, as are
//! the clock (`now`, relative filter times) and the keyed forms when a run uses them.
//!
//! The report ([`ServingReport`]) holds per run the SQL, output columns (type, dimension or
//! measure, additivity) and grain; the stacked SQL; the column comparison with the target
//! (missing either way, type mismatches where both types are known from the schema snapshot or
//! simple aggregate rules, never guessed); layout-only differences apart from semantic ones; and,
//! when [`ServingOptions::equivalence`] or [`ServingOptions::synthetic`] is set, a static proof
//! attempt by `kumosql-prover` and a comparison over seeded synthetic data. Neither claims more
//! than it found: only the prover can say `proved`, a disagreement on synthetic data is a
//! refutation, an agreement only evidence. Every `refuted` comparison carries the counterexample
//! database. When the two column lists differ, only the columns they share are compared (each side
//! wrapped in a subquery, so its rows are unchanged), the unmatched columns are listed per side,
//! and equality is reported as `proved_on_shared_columns`, never `proved`. `check_sql` is BigQuery
//! SQL that compares the same two results as bags; KumoSQL does not run it.
//!
//! Additivity tells whether a measure can be summed across stacked rows: `additive` (`sum`,
//! `count`, and sums, differences and constant multiples of those), `non_additive` (distinct
//! counts, averages, ratios), `reaggregable` (`min`/`max`: not summable, but the min of mins and
//! the max of maxes are right) or `unknown`. Dimensions have none.
//!
//! Everything runs locally; nothing is written. Reasons name fields and constructs, never quote
//! SQL, Malloy text or data.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

use kumosql_pipeline::malloy::{
    brace_depths as depths, find_closing as closing, lex_malloy as lex,
    parse_malloy_statements as statements, parse_named_entry as named, read_malloy,
    split_malloy_items as split_items, split_malloy_properties as split_properties,
    starts_malloy_field, strip_table_prefix, MalloySource, MalloyToken as Tok,
    MalloyTokenKind as K,
};
use kumosql_pipeline::malloy_check::{
    import_loader, read_files_with_root, ImportLoader, MalloyInputError,
};
use kumosql_pipeline::{Pipeline, SchemaField, SchemaFile};
use kumosql_prover::synthetic::{
    check_result_equivalence_with_runner, synthetic_schema_for, BuiltinRunner, QueryOutput,
    QueryRunner, ResultEquivalenceStatus, RunnerError, SyntheticDataset,
};
use kumosql_prover::util::quote_ident as quote;
use kumosql_prover::{
    build_bag_verifier_sql, prove_equivalent, EquivalenceStatus, ProveOptions, ProverSchema,
    TableSchema,
};
use kumosql_sql::{
    quote_backtick_ident_escaped, quote_string_literal as sql_string, Expr, GroupBy, GroupByItem,
    SelectItem, SetExpr,
};
use serde::{Deserialize, Serialize};

use crate::malloy_timeframe::{ExtractUnit, Offset, TimeUnit};
use crate::table_profile::{profile_query, DeclaredGrains};

mod for_cube;
pub(crate) use for_cube::{CubeFilter, CubeQuery, CubeTranslator};

/// Files read at most (the run file and its imports).
pub const MAX_FILES: usize = 200;
/// How deep field references may expand.
const MAX_DEPTH: usize = 32;
/// How deep one expression may nest (brackets, `not`, `-`, filters) before it is not read.
const MAX_PARSE_DEPTH: usize = 128;

// ================================================================================ public types

/// How far to go.
#[derive(Debug, Clone, PartialEq)]
pub struct ServingOptions {
    /// Try a static proof with `kumosql-prover` that the stacked runs equal the target's SQL.
    pub equivalence: bool,
    /// Compare the stacked runs and the target's SQL over seeded synthetic data.
    pub synthetic: bool,
    /// Seeds of the synthetic comparison.
    pub seeds: Vec<u64>,
    /// Time limit of each proof attempt (`None`: none).
    pub timeout: Option<Duration>,
}

impl Default for ServingOptions {
    fn default() -> Self {
        ServingOptions {
            equivalence: false,
            synthetic: false,
            seeds: (0..8).collect(),
            timeout: Some(Duration::from_secs(20)),
        }
    }
}

/// What to check.
pub struct ServingInput<'a> {
    /// The Malloy file holding the `run:` statements, `(name, text)`.
    pub run_file: (String, String),
    /// Other Malloy files `(name, text)` whose sources the runs may use, read before the run file
    /// (imports are followed through `load_import` either way).
    pub files: Vec<(String, String)>,
    /// Reads an imported file: `(importing file, import text)` -> `(name, text)`.
    pub load_import: Option<ImportLoader<'a>>,
    /// The table the runs should serve: a model of `pipeline`, or a table of `schema`.
    pub target: String,
    /// The loaded project: the target model's SQL, output columns and grain.
    pub pipeline: Option<&'a Pipeline>,
    /// Column types of base tables and of the target.
    pub schema: Option<&'a SchemaFile>,
    /// Optional target SQL when `pipeline` is `None` or lacks the target model.
    pub target_sql: Option<String>,
    /// Optional declared grain keys for the target, used when no grain is derived from SQL.
    pub target_grain: Option<Vec<String>>,
    pub options: ServingOptions,
}

impl<'a> ServingInput<'a> {
    /// A run file and a target, nothing else.
    pub fn new(
        run_file_name: impl Into<String>,
        run_file_text: impl Into<String>,
        target: impl Into<String>,
    ) -> Self {
        ServingInput {
            run_file: (run_file_name.into(), run_file_text.into()),
            files: Vec::new(),
            load_import: None,
            target: target.into(),
            pipeline: None,
            schema: None,
            target_sql: None,
            target_grain: None,
            options: ServingOptions::default(),
        }
    }

    /// Supply the target query SQL directly when no [`Pipeline`] holds it.
    pub fn with_target_sql(mut self, sql: impl Into<String>) -> Self {
        self.target_sql = Some(sql.into());
        self
    }

    /// Declare the target's grain keys explicitly when they cannot be derived from SQL.
    pub fn with_target_grain(mut self, keys: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.target_grain = Some(keys.into_iter().map(Into::into).collect());
        self
    }
}

/// Whether a run was compiled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Compiled,
    Unknown,
}

/// A `group_by:` output or an `aggregate:` output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColumnKind {
    Dimension,
    Measure,
}

/// Whether a measure can be summed across stacked rows (see the module docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Additivity {
    Additive,
    NonAdditive,
    /// `min`/`max`: not summable, but re-aggregable with `MIN`/`MAX`.
    Reaggregable,
    Unknown,
}

/// One output column of a run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OutputColumn {
    pub name: String,
    /// The BigQuery type, when known.
    #[serde(rename = "type")]
    pub column_type: Option<String>,
    pub kind: ColumnKind,
    /// `None` for dimensions.
    pub additivity: Option<Additivity>,
}

/// One `run:` statement.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunReport {
    /// Position among the file's runs, from 0.
    pub index: usize,
    /// The source the run reads, when read.
    pub source: Option<String>,
    pub line: usize,
    pub status: RunStatus,
    /// Why the run is `unknown`.
    pub reason: Option<String>,
    pub compiled_sql: Option<String>,
    pub output_columns: Vec<OutputColumn>,
    /// Whether `output_columns` lists every output (false when part of the run was not read).
    pub outputs_complete: bool,
    /// The `group_by:` output names: the run's grain.
    pub group_by: Vec<String>,
}

/// A column whose run type and target type differ.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TypeMismatch {
    pub column: String,
    pub run_type: String,
    pub target_type: String,
    /// The runs producing the column with `run_type`.
    pub runs: Vec<usize>,
}

/// One column of the stacked result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ColumnSummary {
    pub name: String,
    pub kind: ColumnKind,
    /// The type the runs produce, when every producing run's type is known and they agree.
    #[serde(rename = "type")]
    pub column_type: Option<String>,
    pub target_type: Option<String>,
    /// Across the producing runs: one value when they agree, else `unknown`; `None` for
    /// dimensions.
    pub additivity: Option<Additivity>,
    /// The runs producing it.
    pub runs: Vec<usize>,
    pub in_target: Option<bool>,
}

/// The runs' columns against the target's.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ColumnComparison {
    /// The target's columns, in order, when known.
    pub target_columns: Option<Vec<String>>,
    /// Columns the runs produce and the target lacks (`None`: not known).
    pub missing_in_target: Option<Vec<String>>,
    /// Columns the target has and no run produces (`None`: not known).
    pub missing_in_runs: Option<Vec<String>>,
    pub type_mismatches: Vec<TypeMismatch>,
    pub per_column: Vec<ColumnSummary>,
}

/// The keys of one run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunGrain {
    pub index: usize,
    pub keys: Vec<String>,
}

/// Which runs group by which columns, and the target's grain.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GrainReport {
    pub runs: Vec<RunGrain>,
    /// Every run key, first spelling kept.
    pub union_keys: Vec<String>,
    /// The target's grain keys, when known.
    pub target: Option<Vec<String>>,
    /// `derived`, `declared` or `unknown`.
    pub target_status: String,
    pub target_reason: Option<String>,
}

/// A difference in how rows or columns are laid out, apart from what they mean.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LayoutDifference {
    /// `stacked_vs_merged_rows`, `rows_per_run`, `null_filled_columns`, `column_order`,
    /// `name_case`.
    pub kind: String,
    pub detail: String,
    pub columns: Vec<String>,
}

/// `proved`, `proved_on_shared_columns`, `refuted` or `unknown`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EquivalenceLevel {
    Proved,
    /// The column lists differ and the columns both sides have are proved equal as bags of rows.
    /// Not full equality.
    ProvedOnSharedColumns,
    Refuted,
    Unknown,
}

/// What the static prover said.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProverOutcome {
    pub status: EquivalenceLevel,
    pub reason: String,
    pub method: Option<String>,
    pub assumptions: Vec<String>,
    pub timed_out: bool,
}

/// What the synthetic comparison found.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SyntheticOutcome {
    /// `equivalent`, `different`, `error` or `inconclusive`.
    pub status: String,
    pub reason: String,
    pub seeds_checked: Vec<u64>,
    pub failing_seed: Option<u64>,
    /// `kumosql-prover` or `kumosql-eval`.
    pub engine: String,
}

/// One comparison of two queries.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Comparison {
    pub status: EquivalenceLevel,
    pub reason: String,
    /// The query standing for the runs.
    pub left_sql: String,
    /// The target's query.
    pub right_sql: String,
    pub prover: Option<ProverOutcome>,
    pub synthetic: Option<SyntheticOutcome>,
    /// A database on which the two queries return different rows (`tables`, `columns`,
    /// `left_rows`, `right_rows`, `description`), when the prover or the synthetic data found one.
    pub counterexample: Option<serde_json::Value>,
}

/// How the column lists match when they differ: only `shared` is compared.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnScope {
    /// Columns both sides have, in the target's order (names ignore case).
    pub shared: Vec<String>,
    /// Columns only the runs produce.
    pub only_in_runs: Vec<String>,
    /// Columns only the target has.
    pub only_in_target: Vec<String>,
}

/// Equivalence of the stacked runs and the target.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EquivalenceReport {
    /// The result for the stacked rows as they are.
    pub status: EquivalenceLevel,
    pub reason: String,
    /// Set when the column lists differ: `status` and both comparisons are about the shared
    /// columns.
    pub columns: Option<ColumnScope>,
    /// BigQuery SQL settling `status`'s comparison: `equivalent` is TRUE when both results hold
    /// each row equally often (with no shared column: each side's row count). Nothing was run.
    /// When some run was not compiled: `run_rows_missing_from_target`, the rows of the compiled runs
    /// the target lacks. `None` when no run was compiled or the target's SQL cannot be embedded.
    pub check_sql: Option<String>,
    /// The stacked runs (as an aligned `UNION ALL`) against the target's SQL.
    pub stacked: Option<Comparison>,
    /// The stacked rows merged to one row per key (`MAX` of each measure), when the layout
    /// allows it: a `proved` here with a `refuted` above is a layout-only difference.
    pub merged: Option<Comparison>,
    pub notes: Vec<String>,
}

/// Something that could not be read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnknownItem {
    pub what: String,
    pub reason: String,
}

/// The whole answer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServingReport {
    pub target: String,
    /// The pipeline model the target names, when found.
    pub target_model: Option<String>,
    pub runs: Vec<RunReport>,
    /// Every run (NULL-filled to the same columns) joined with `UNION ALL BY NAME`; `None` when
    /// a run was not compiled.
    pub stacked_sql: Option<String>,
    pub columns: ColumnComparison,
    pub grain: GrainReport,
    pub layout: Vec<LayoutDifference>,
    /// Only when requested.
    pub equivalence: Option<EquivalenceReport>,
    /// What the compiled SQL rests on (Malloy's join assumptions, division).
    pub assumptions: Vec<String>,
    pub unknown: Vec<UnknownItem>,
}

impl ServingReport {
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::to_value(self).unwrap_or(serde_json::Value::Null)
    }
}

// ================================================================================ the model

#[derive(Debug, Clone)]
enum JoinCond {
    With(Vec<Tok>),
    On(Vec<Tok>),
    None,
}

#[derive(Debug, Clone)]
struct JoinDef {
    alias: String,
    /// `one`, `many` or `cross`.
    kind: String,
    source: Option<String>,
    table: Option<String>,
    unread: Option<String>,
    cond: JoinCond,
}

/// What this module reads about a source statement itself: joins with their conditions, renames,
/// views, and timezone directive.
#[derive(Debug, Clone, Default)]
struct SourceExtra {
    extends: Option<String>,
    joins: Vec<JoinDef>,
    renames: Vec<(String, String)>,
    /// Lower-case names of `dimension:`, `measure:` and `join_*:` declared in this source block.
    own_names: BTreeSet<String>,
    views: Vec<(String, Vec<Tok>)>,
    timezone: Option<String>,
    has_include: bool,
    /// Properties that change which names the source has, which this module does not apply.
    unread: Vec<String>,
}

/// A source, inheritance resolved.
#[derive(Debug, Clone, Default)]
struct Src {
    name: String,
    table: Option<String>,
    primary_key: Option<String>,
    timezone: Option<String>,
    /// Lower-case name -> (kind, expression text).
    fields: BTreeMap<String, (String, String)>,
    /// Lower-case renamed name -> underlying physical column name.
    renames: BTreeMap<String, String>,
    /// Lower-case names moved away by `rename:` and not redefined in the source.
    renamed_away: BTreeSet<String>,
    filters: Vec<String>,
    joins: BTreeMap<String, JoinDef>,
    views: BTreeMap<String, Vec<Tok>>,
    unknown: Vec<String>,
}

fn is_valid_timezone(tz: &str) -> bool {
    !tz.is_empty()
        && tz
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'/' | b'+' | b'-' | b':'))
}

fn is_utc_timezone(tz: &str) -> bool {
    tz.eq_ignore_ascii_case("UTC")
        || matches!(
            tz,
            "Z" | "z" | "+00:00" | "-00:00" | "+0000" | "+00" | "-00"
        )
}

#[derive(Debug, Default)]
struct Model {
    sources: BTreeMap<String, Rc<Src>>,
    queries: BTreeMap<String, Vec<Tok>>,
    /// `(line, tokens after "run:")` of the run file.
    runs: Vec<(usize, Vec<Tok>)>,
    unknown: Vec<UnknownItem>,
}

/// `table('...')`, `conn.table('...')`, or a source name.
fn read_base(head: &[Tok]) -> (Option<String>, Option<String>, Option<String>) {
    for (i, t) in head.iter().enumerate() {
        if t.word_is("table") && head.get(i + 1).is_some_and(|n| n.is("(")) {
            if let Some(p) = head.get(i + 2).filter(|p| p.kind == K::Str) {
                if let Some(path) = strip_table_prefix(&p.text) {
                    return (None, Some(path), None);
                }
            }
        }
    }
    if head.len() == 1 && head[0].word() {
        return (Some(head[0].text.clone()), None, None);
    }
    (
        None,
        None,
        Some("a join whose source is not a table or a named source".into()),
    )
}

fn read_join(kind: &str, item: &[Tok]) -> Option<JoinDef> {
    let depth = depths(item).unwrap_or_else(|| vec![0; item.len()]);
    let cut = (0..item.len())
        .find(|&i| depth[i] == 0 && (item[i].word_is("with") || item[i].word_is("on")));
    let (head, cond) = match cut {
        Some(c) => (
            &item[..c],
            if item[c].word_is("with") {
                JoinCond::With(item[c + 1..].to_vec())
            } else {
                JoinCond::On(item[c + 1..].to_vec())
            },
        ),
        None => (item, JoinCond::None),
    };
    let first = head.first().filter(|t| t.word())?;
    let alias = first.text.clone();
    let (source, table, unread) = if head.len() == 1 {
        (Some(alias.clone()), None, None)
    } else if head.len() > 2 && head[1].word_is("is") {
        read_base(&head[2..])
    } else {
        (
            None,
            None,
            Some("a join written in a form this reader does not know".into()),
        )
    };
    Some(JoinDef {
        alias,
        kind: kind.trim_start_matches("join_").to_string(),
        source,
        table,
        unread,
        cond,
    })
}

/// Parse `rename: new is old` entries. Returns `(pairs, errors)`.
fn parse_renames(body: &[Tok]) -> (Vec<(String, String)>, Vec<String>) {
    let mut pairs = Vec::new();
    let mut errors = Vec::new();
    let mut seen = BTreeSet::new();
    for item in split_items(body) {
        if item.len() == 3 && item[0].word() && item[1].word_is("is") && item[2].word() {
            let new_lc = item[0].text.to_ascii_lowercase();
            if !seen.insert(new_lc) {
                errors.push(format!(
                    "`rename:` assigns `{}` more than once",
                    item[0].text
                ));
                continue;
            }
            pairs.push((item[0].text.clone(), item[2].text.clone()));
        } else {
            errors
                .push("`rename:` entry could not be read (expected `new_name is old_name`)".into());
        }
    }
    (pairs, errors)
}

fn find_join_key_ci(joins: &BTreeMap<String, JoinDef>, target_lc: &str) -> Option<String> {
    joins
        .keys()
        .find(|k| k.to_ascii_lowercase() == target_lc)
        .cloned()
}

fn remove_join_ci(joins: &mut BTreeMap<String, JoinDef>, target_lc: &str) -> Option<JoinDef> {
    let key = find_join_key_ci(joins, target_lc)?;
    joins.remove(&key)
}

/// Apply one source block's `rename:` entries simultaneously to `src` before that source's own
/// definitions are added (matching Malloy semantics).
fn apply_renames(src: &mut Src, renames: &[(String, String)], own_names: &BTreeSet<String>) {
    if renames.is_empty() {
        return;
    }
    for (new_name, _) in renames {
        let new_lc = new_name.to_ascii_lowercase();
        if own_names.contains(&new_lc) {
            let reason = format!(
                "`rename:` target `{new_name}` collides with a field or join defined in the same source"
            );
            if !src.unknown.contains(&reason) {
                src.unknown.push(reason);
            }
        }
    }
    let pre_fields = src.fields.clone();
    let pre_joins = src.joins.clone();
    let pre_renames = src.renames.clone();
    let pre_renamed_away = src.renamed_away.clone();
    // Phase 1: move every renamed source name out of scope so swap/free-for-redefinition work.
    for (_, old_name) in renames {
        let old_lc = old_name.to_ascii_lowercase();
        if pre_renamed_away.contains(&old_lc)
            && !pre_fields.contains_key(&old_lc)
            && find_join_key_ci(&pre_joins, &old_lc).is_none()
            && !pre_renames.contains_key(&old_lc)
        {
            let reason = format!("`rename:` source `{old_name}` was already renamed away");
            if !src.unknown.contains(&reason) {
                src.unknown.push(reason);
            }
        }
        src.fields.remove(&old_lc);
        remove_join_ci(&mut src.joins, &old_lc);
        src.renames.remove(&old_lc);
        src.renamed_away.insert(old_lc);
    }
    // Phase 2: bind each new name to the pre-rename entry it points to.
    let mut seen_new = BTreeSet::new();
    for (new_name, old_name) in renames {
        let new_lc = new_name.to_ascii_lowercase();
        let old_lc = old_name.to_ascii_lowercase();
        if !seen_new.insert(new_lc.clone()) {
            continue;
        }
        if src.fields.contains_key(&new_lc)
            || find_join_key_ci(&src.joins, &new_lc).is_some()
            || src.renames.contains_key(&new_lc)
        {
            let reason = format!(
                "`rename:` target `{new_name}` collides with an existing field of the source"
            );
            if !src.unknown.contains(&reason) {
                src.unknown.push(reason);
            }
            continue;
        }
        src.renamed_away.remove(&new_lc);
        if let Some(field) = pre_fields.get(&old_lc) {
            src.fields.insert(new_lc, field.clone());
        } else if let Some(mut join) =
            find_join_key_ci(&pre_joins, &old_lc).and_then(|k| pre_joins.get(&k).cloned())
        {
            join.alias = new_name.clone();
            src.joins.insert(new_name.clone(), join);
        } else if let Some(phys) = pre_renames.get(&old_lc) {
            src.renames.insert(new_lc, phys.clone());
        } else {
            src.renames.insert(new_lc, old_name.clone());
        }
    }
}

/// Joins and views of one `source:` statement (tokens after `source:`).
fn read_source_extra(tokens: &[Tok]) -> Option<(String, SourceExtra)> {
    if tokens.len() < 3 || !tokens[0].word() || !tokens[1].word_is("is") {
        return None;
    }
    let name = tokens[0].text.clone();
    let depth = depths(tokens)?;
    let brace = (2..tokens.len()).find(|&i| depth[i] == 0 && tokens[i].is("{"));
    let header = &tokens[2..brace.unwrap_or(tokens.len())];
    let has_include = header.iter().any(|t| t.word_is("include"));
    let head: Vec<Tok> = header
        .iter()
        .filter(|t| {
            !(t.word_is("extend") || t.word_is("include") || t.word_is("refine") || t.is("+"))
        })
        .cloned()
        .collect();
    let mut extra = SourceExtra {
        has_include,
        ..SourceExtra::default()
    };
    if head.len() == 1 && head[0].word() {
        extra.extends = Some(head[0].text.clone());
    }
    if let Some(b) = brace {
        let end = closing(tokens, b).unwrap_or(tokens.len());
        let inner = &tokens[b + 1..end.min(tokens.len())];
        for (keyword, body) in split_properties(inner) {
            match keyword.as_str() {
                "join_one" | "join_many" | "join_cross" => {
                    for item in split_items(&body) {
                        if let Some(j) = read_join(&keyword, &item) {
                            extra.own_names.insert(j.alias.to_ascii_lowercase());
                            extra.joins.push(j);
                        }
                    }
                }
                "dimension" | "measure" => {
                    let d = depths(&body).unwrap_or_else(|| vec![0; body.len()]);
                    for i in 0..body.len() {
                        if d[i] == 0 && starts_malloy_field(&body, i) {
                            extra.own_names.insert(body[i].text.to_ascii_lowercase());
                        }
                    }
                }
                "rename" => {
                    let (pairs, errors) = parse_renames(&body);
                    extra.renames.extend(pairs);
                    extra.unread.extend(errors);
                }
                "accept" | "except" => extra.unread.push(format!(
                    "`{keyword}:` is not applied by the serving compiler"
                )),
                "timezone" => match body.as_slice() {
                    [s] if s.kind == K::Str && is_valid_timezone(&s.text) => {
                        extra.timezone = Some(s.text.clone());
                    }
                    _ => extra
                        .unread
                        .push("`timezone:` expects a single timezone name string".into()),
                },
                "view" | "query" => {
                    let d = depths(&body).unwrap_or_else(|| vec![0; body.len()]);
                    let marks: Vec<usize> = (0..body.len())
                        .filter(|&i| d[i] == 0 && starts_malloy_field(&body, i))
                        .collect();
                    for (n, &m) in marks.iter().enumerate() {
                        let stop = marks.get(n + 1).copied().unwrap_or(body.len());
                        extra
                            .views
                            .push((body[m].text.clone(), body[(m + 2).min(stop)..stop].to_vec()));
                    }
                }
                _ => {}
            }
        }
    }
    Some((name, extra))
}

struct Loaded {
    name: String,
    text: String,
    parsed: Result<Vec<(String, usize, Vec<Tok>)>, String>,
}

fn build_model(input: &ServingInput<'_>) -> Model {
    let mut model = Model::default();
    // Files in reading order: each file after the files it imports.
    let mut order: Vec<Loaded> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    fn visit(
        name: &str,
        text: &str,
        load: Option<ImportLoader<'_>>,
        seen: &mut BTreeSet<String>,
        order: &mut Vec<Loaded>,
        unknown: &mut Vec<UnknownItem>,
    ) {
        if !seen.insert(name.to_string()) {
            return;
        }
        if seen.len() > MAX_FILES {
            unknown.push(UnknownItem {
                what: format!("import in {name}"),
                reason: format!("more than {MAX_FILES} files; the rest were not read"),
            });
            return;
        }
        let parsed = lex(text).and_then(|tokens| statements(&tokens));
        if let Ok(stmts) = &parsed {
            for (kw, _, toks) in stmts {
                if kw != "import" {
                    continue;
                }
                for spec in toks.iter().filter(|t| t.kind == K::Str) {
                    match load.and_then(|l| l(name, &spec.text)) {
                        Some((n, t)) => visit(&n, &t, load, seen, order, unknown),
                        None => unknown.push(UnknownItem {
                            what: format!("an import in {name}"),
                            reason:
                                "the imported file was not read; sources it defines are unknown"
                                    .into(),
                        }),
                    }
                }
            }
        }
        order.push(Loaded {
            name: name.to_string(),
            text: text.to_string(),
            parsed,
        });
    }
    for (name, text) in &input.files {
        visit(
            name,
            text,
            input.load_import,
            &mut seen,
            &mut order,
            &mut model.unknown,
        );
    }
    let (run_name, run_text) = &input.run_file;
    visit(
        run_name,
        run_text,
        input.load_import,
        &mut seen,
        &mut order,
        &mut model.unknown,
    );

    let mut known: BTreeMap<String, MalloySource> = BTreeMap::new();
    let mut extras: BTreeMap<String, SourceExtra> = BTreeMap::new();
    for file in order {
        let read = read_malloy(&file.text, &known);
        for (what, reason) in &read.unknown {
            model.unknown.push(UnknownItem {
                what: format!("{}: {what}", file.name),
                reason: reason.clone(),
            });
        }
        for s in read.sources {
            known.insert(s.name.clone(), s);
        }
        let stmts = match file.parsed {
            Ok(s) => s,
            Err(reason) => {
                model.unknown.push(UnknownItem {
                    what: file.name,
                    reason: format!("{reason}; the file was not read"),
                });
                continue;
            }
        };
        let is_run_file = file.name == *run_name;
        for (kw, line, toks) in stmts {
            match kw.as_str() {
                "source" | "explore" => {
                    if let Some((name, extra)) = read_source_extra(&toks) {
                        extras.insert(name, extra);
                    }
                }
                "query" => {
                    if toks.len() > 2 && toks[0].word() && toks[1].word_is("is") {
                        model
                            .queries
                            .insert(toks[0].text.clone(), toks[2..].to_vec());
                    } else if is_run_file {
                        // an unnamed `query:` runs like `run:` in older Malloy
                        model.runs.push((line, toks));
                    }
                }
                "run" if is_run_file => model.runs.push((line, toks)),
                _ => {}
            }
        }
    }
    for (name, source) in &known {
        let mut src = Src {
            name: name.clone(),
            table: source.table.clone(),
            primary_key: source.primary_key.clone(),
            filters: source.filters.clone(),
            // `RESHAPED` conflates `rename:` with `accept:`, `except:` and `include`.
            // `rename:` is applied below; the other three record explicit reasons in `unknown`.
            unknown: source
                .unknown
                .iter()
                .filter(|u| u.as_str() != kumosql_pipeline::malloy::RESHAPED)
                .cloned()
                .collect(),
            ..Src::default()
        };
        // Walk the `extends` chain from root ancestor down so `rename:` applies to inherited
        // fields/joins/renames before each source adds its own definitions.
        let mut chain: Vec<String> = Vec::new();
        let mut at = Some(name.clone());
        let mut visited = BTreeSet::new();
        while let Some(n) = at {
            if !visited.insert(n.clone()) {
                break;
            }
            match extras.get(&n) {
                Some(e) => {
                    at = e.extends.clone();
                    chain.push(n);
                }
                None => break,
            }
        }
        if chain.is_empty() {
            src.fields = source
                .fields
                .iter()
                .map(|f| {
                    (
                        f.name.to_ascii_lowercase(),
                        (f.kind.clone(), f.expression.clone()),
                    )
                })
                .collect();
        } else {
            for anc_name in chain.iter().rev() {
                let e = &extras[anc_name];
                if let Some(tz) = &e.timezone {
                    src.timezone = Some(tz.clone());
                }
                apply_renames(&mut src, &e.renames, &e.own_names);
                if let Some(anc) = known.get(anc_name) {
                    for f in &anc.fields {
                        if f.inherited_from.is_none() {
                            let key = f.name.to_ascii_lowercase();
                            src.fields
                                .insert(key.clone(), (f.kind.clone(), f.expression.clone()));
                            src.renames.remove(&key);
                            src.renamed_away.remove(&key);
                        }
                    }
                }
                for j in &e.joins {
                    let key = j.alias.to_ascii_lowercase();
                    remove_join_ci(&mut src.joins, &key);
                    src.joins.insert(j.alias.clone(), j.clone());
                    src.renames.remove(&key);
                    src.renamed_away.remove(&key);
                }
                for (v, toks) in &e.views {
                    src.views.insert(v.clone(), toks.clone());
                }
                if e.has_include {
                    let reason = "`include` is not applied by the serving compiler".to_string();
                    if !src.unknown.contains(&reason) {
                        src.unknown.push(reason);
                    }
                }
                for u in &e.unread {
                    if !src.unknown.contains(u) {
                        src.unknown.push(u.clone());
                    }
                }
            }
        }
        model.sources.insert(name.clone(), Rc::new(src));
    }
    model
}

// ================================================================================ expressions

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AggFn {
    Count,
    Sum,
    Avg,
    Min,
    Max,
}

impl AggFn {
    fn of(name: &str) -> Option<AggFn> {
        Some(match name.to_ascii_lowercase().as_str() {
            "count" => AggFn::Count,
            "sum" => AggFn::Sum,
            "avg" => AggFn::Avg,
            "min" => AggFn::Min,
            "max" => AggFn::Max,
            _ => return None,
        })
    }
    fn sql(self) -> &'static str {
        match self {
            AggFn::Count => "COUNT",
            AggFn::Sum => "SUM",
            AggFn::Avg => "AVG",
            AggFn::Min => "MIN",
            AggFn::Max => "MAX",
        }
    }
}

/// One pattern alternative on the right-hand side of Malloy `~` or `!~`.
#[derive(Debug, Clone)]
enum MPattern {
    Like(MExpr),
    Regex(String),
    /// A Malloy filter literal `f'...'`, read against the matched field's type.
    Filter(String),
}

/// The right-hand side of Malloy's `?` (apply): partial comparisons applied to one value.
#[derive(Debug, Clone)]
enum Partial {
    /// `op value`.
    Cmp(String, MExpr),
    /// A bare value: `= value`, except that a truncated time alone on the right of `?` is the
    /// range of its timeframe.
    Value(MExpr),
    /// `start for N units`: from `start` up to, not including, `start + N units`.
    For(MExpr, MExpr),
    /// `~ pattern` or `!~ pattern`.
    Match(MPattern, bool),
    And(Vec<Partial>),
    Or(Vec<Partial>),
}

/// A Malloy expression as read.
#[derive(Debug, Clone)]
enum MExpr {
    Path(Vec<String>),
    Num(String),
    Str(String),
    DateLit(String),
    TimestampLit {
        value: String,
        has_offset: bool,
    },
    Bool(bool),
    Null,
    Neg(Box<MExpr>),
    Not(Box<MExpr>),
    Bin(String, Box<MExpr>, Box<MExpr>),
    In(Box<MExpr>, Vec<MExpr>, bool),
    Match {
        expr: Box<MExpr>,
        patterns: Vec<MPattern>,
        negated: bool,
    },
    IsNull(Box<MExpr>, bool),
    /// `path` is the receiver of a method aggregate (`x.sum()`, `j.count()`).
    Agg {
        func: AggFn,
        arg: Option<Box<MExpr>>,
        distinct: bool,
        receiver: Vec<String>,
    },
    Filtered(Box<MExpr>, Vec<MExpr>),
    Call(String, Vec<MExpr>),
    Pick(Vec<(MExpr, MExpr)>, Option<Box<MExpr>>),
    /// `value ? partial`.
    Apply(Box<MExpr>, Box<Partial>),
    /// `value ? pick v when partial ... [else e]`; without `else` the value itself.
    ApplyPick(Box<MExpr>, Vec<(MExpr, Partial)>, Option<Box<MExpr>>),
    /// `now`: the query's current time.
    Now,
    Cast(Box<MExpr>, String),
    /// `x.month`: time truncation.
    Trunc(Box<MExpr>, TimeUnit),
    /// `N days`: only meaningful after `+` or `-` on a time, or after `for`.
    Duration(Box<MExpr>, TimeUnit),
    /// `month(x)`: time extraction.
    Extract(ExtractUnit, Box<MExpr>),
    /// `days(a to b)`: whole units from `a` to `b`.
    Measure(ExtractUnit, Box<MExpr>, Box<MExpr>),
}

const SCALAR_FUNCTIONS: [(&str, &str); 19] = [
    ("concat", "CONCAT"),
    ("lower", "LOWER"),
    ("upper", "UPPER"),
    ("trim", "TRIM"),
    ("ltrim", "LTRIM"),
    ("rtrim", "RTRIM"),
    ("length", "LENGTH"),
    ("substr", "SUBSTR"),
    ("coalesce", "COALESCE"),
    ("ifnull", "IFNULL"),
    ("nullif", "NULLIF"),
    ("abs", "ABS"),
    ("round", "ROUND"),
    ("floor", "FLOOR"),
    ("ceil", "CEIL"),
    ("greatest", "GREATEST"),
    ("least", "LEAST"),
    ("starts_with", "STARTS_WITH"),
    ("ends_with", "ENDS_WITH"),
];
/// The timeframe an unquoted word names (`month`, `months`): Malloy reserves these words.
fn timeframe_word(t: &Tok) -> Option<TimeUnit> {
    if t.kind == K::Word {
        TimeUnit::of(&t.text)
    } else {
        None
    }
}

struct Parser<'t> {
    toks: &'t [Tok],
    pos: usize,
    /// Nesting so far, counted across the parsers of nested parts.
    depth: usize,
}

type PResult<T> = Result<T, String>;

impl<'t> Parser<'t> {
    fn peek(&self) -> Option<&'t Tok> {
        self.toks.get(self.pos)
    }
    fn peek_at(&self, n: usize) -> Option<&'t Tok> {
        self.toks.get(self.pos + n)
    }
    fn bump(&mut self) -> Option<&'t Tok> {
        let t = self.toks.get(self.pos);
        self.pos += 1;
        t
    }
    fn expect(&mut self, text: &str) -> PResult<()> {
        match self.bump() {
            Some(t) if t.is(text) => Ok(()),
            Some(t) => Err(format!("expected `{text}`, found {}", t.describe())),
            None => Err(format!("expected `{text}`")),
        }
    }

    fn whole(toks: &'t [Tok]) -> PResult<MExpr> {
        Parser::whole_at(toks, 0)
    }

    fn whole_at(toks: &'t [Tok], depth: usize) -> PResult<MExpr> {
        let mut p = Parser {
            toks,
            pos: 0,
            depth,
        };
        let e = p.expr(0)?;
        match p.peek() {
            None => Ok(e),
            Some(t) => Err(format!("could not read the expression at {}", t.describe())),
        }
    }

    fn infix(t: &Tok) -> Option<(u8, &'static str)> {
        if t.kind == K::Word {
            return match t.text.to_ascii_lowercase().as_str() {
                "or" => Some((1, "OR")),
                "and" => Some((2, "AND")),
                _ => None,
            };
        }
        if t.kind != K::Punct {
            return None;
        }
        Some(match t.text.as_str() {
            "|" => (1, "OR"),
            "=" => (4, "="),
            "!=" => (4, "!="),
            "<>" => (4, "!="),
            ">" => (4, ">"),
            "<" => (4, "<"),
            ">=" => (4, ">="),
            "<=" => (4, "<="),
            "+" => (5, "+"),
            "-" => (5, "-"),
            "*" => (6, "*"),
            "/" => (6, "/"),
            "%" => (6, "%"),
            _ => return None,
        })
    }

    fn is_comparison_start(&self) -> bool {
        let Some(t) = self.peek() else {
            return false;
        };
        (t.kind == K::Punct
            && matches!(
                t.text.as_str(),
                "=" | "!=" | "<>" | ">" | "<" | ">=" | "<=" | "~" | "!~"
            ))
            || t.word_is("is")
    }

    fn parse_paren_value_alts(&mut self) -> Option<Vec<MExpr>> {
        if !self.peek().is_some_and(|t| t.is("(")) {
            return None;
        }
        let saved = self.pos;
        let saved_depth = self.depth;
        self.bump();
        let mut items = Vec::new();
        loop {
            if self.peek().is_some_and(|t| t.word_is("not")) {
                self.pos = saved;
                self.depth = saved_depth;
                return None;
            }
            let Ok(item) = self.expr(5) else {
                self.pos = saved;
                self.depth = saved_depth;
                return None;
            };
            if self.is_comparison_start() {
                self.pos = saved;
                self.depth = saved_depth;
                return None;
            }
            items.push(item);
            if self.peek().is_some_and(|t| t.is("|")) {
                self.bump();
                continue;
            }
            break;
        }
        if items.len() < 2 || !self.peek().is_some_and(|t| t.is(")")) {
            self.pos = saved;
            self.depth = saved_depth;
            return None;
        }
        self.bump();
        // Keep normal parenthesized parsing if an arithmetic/cast operator continues it.
        if self.peek().is_some_and(|t| {
            t.kind == K::Punct && matches!(t.text.as_str(), "+" | "-" | "*" | "/" | "%" | "::")
        }) {
            self.pos = saved;
            self.depth = saved_depth;
            return None;
        }
        Some(items)
    }

    fn parse_value_alts(&mut self) -> PResult<Vec<MExpr>> {
        let mut alts = match self.parse_paren_value_alts() {
            Some(items) => items,
            None => vec![self.expr(5)?],
        };
        while self.peek().is_some_and(|t| t.is("|")) {
            let saved = self.pos;
            let saved_depth = self.depth;
            self.bump();
            if self.peek().is_some_and(|t| t.word_is("not")) {
                self.pos = saved;
                self.depth = saved_depth;
                break;
            }
            if let Some(items) = self.parse_paren_value_alts() {
                alts.extend(items);
                continue;
            }
            let next = self.expr(5)?;
            if self.is_comparison_start() {
                self.pos = saved;
                self.depth = saved_depth;
                break;
            }
            alts.push(next);
        }
        Ok(alts)
    }

    fn parse_one_pattern(&mut self) -> PResult<MPattern> {
        if self.peek().is_some_and(|t| t.word_is("f"))
            && self.peek_at(1).is_some_and(|t| t.kind == K::Str)
        {
            self.bump();
            let s = self.bump().ok_or("a filter literal ends early")?;
            return Ok(MPattern::Filter(s.text.clone()));
        }
        if self.peek().is_some_and(|t| t.word_is("r"))
            && self.peek_at(1).is_some_and(|t| t.kind == K::Str)
        {
            self.bump();
            let s = self.bump().ok_or("a regex literal ends early")?;
            return Ok(MPattern::Regex(s.text.clone()));
        }
        Ok(MPattern::Like(self.expr(5)?))
    }

    fn parse_paren_pattern_alts(&mut self) -> Option<Vec<MPattern>> {
        if !self.peek().is_some_and(|t| t.is("(")) {
            return None;
        }
        let saved = self.pos;
        let saved_depth = self.depth;
        self.bump();
        let mut items = Vec::new();
        loop {
            if self.peek().is_some_and(|t| t.word_is("not")) {
                self.pos = saved;
                self.depth = saved_depth;
                return None;
            }
            let Ok(item) = self.parse_one_pattern() else {
                self.pos = saved;
                self.depth = saved_depth;
                return None;
            };
            if self.is_comparison_start() {
                self.pos = saved;
                self.depth = saved_depth;
                return None;
            }
            items.push(item);
            if self.peek().is_some_and(|t| t.is("|")) {
                self.bump();
                continue;
            }
            break;
        }
        if items.len() < 2 || !self.peek().is_some_and(|t| t.is(")")) {
            self.pos = saved;
            self.depth = saved_depth;
            return None;
        }
        self.bump();
        if self.peek().is_some_and(|t| {
            t.kind == K::Punct && matches!(t.text.as_str(), "+" | "-" | "*" | "/" | "%" | "::")
        }) {
            self.pos = saved;
            self.depth = saved_depth;
            return None;
        }
        Some(items)
    }

    fn parse_pattern_alts(&mut self) -> PResult<Vec<MPattern>> {
        let mut patterns = match self.parse_paren_pattern_alts() {
            Some(items) => items,
            None => vec![self.parse_one_pattern()?],
        };
        while self.peek().is_some_and(|t| t.is("|")) {
            let saved = self.pos;
            let saved_depth = self.depth;
            self.bump();
            if self.peek().is_some_and(|t| t.word_is("not")) {
                self.pos = saved;
                self.depth = saved_depth;
                break;
            }
            if let Some(items) = self.parse_paren_pattern_alts() {
                patterns.extend(items);
                continue;
            }
            let next = self.parse_one_pattern()?;
            if self.is_comparison_start() {
                self.pos = saved;
                self.depth = saved_depth;
                break;
            }
            patterns.push(next);
        }
        Ok(patterns)
    }

    fn parse_at_literal(&mut self, tok: &Tok) -> PResult<MExpr> {
        // the lexer keeps `.month` in the literal's token: `@2024-03-01.month`
        let mut raw = tok.text.strip_prefix('@').unwrap_or(&tok.text);
        let mut truncs = Vec::new();
        while let Some((head, tail)) = raw.rsplit_once('.') {
            match TimeUnit::of(tail) {
                Some(unit) => {
                    truncs.push(unit);
                    raw = head;
                }
                None => break,
            }
        }
        let mut e = self.parse_at_body(tok, raw, truncs.is_empty())?;
        for unit in truncs.into_iter().rev() {
            e = MExpr::Trunc(Box::new(e), unit);
        }
        Ok(e)
    }

    /// The literal `raw` (`tok` without `@` and truncations); `spaced`: a time may follow in the
    /// next tokens (`@2024-01-01 10:00:00`).
    fn parse_at_body(&mut self, tok: &Tok, raw: &str, spaced: bool) -> PResult<MExpr> {
        let unsupported =
            || Err("a Malloy time literal (`@...`) in this form is not compiled".to_string());
        let (date_part, inline_time) = match raw.split_once('T').or_else(|| raw.split_once('t')) {
            Some((d, t)) => (d, Some(t)),
            None => (raw, None),
        };
        if !is_valid_date_str(date_part) {
            return unsupported();
        }
        if let Some(time_raw) = inline_time {
            let Some((time_str, has_offset)) = normalize_time_part(time_raw) else {
                return unsupported();
            };
            return Ok(MExpr::TimestampLit {
                value: format!("{date_part} {time_str}"),
                has_offset,
            });
        }
        // Check for space-separated time on the same line: `@2024-01-01 00:00:00[Z|±HH:MM]`.
        if let (true, Some(h), Some(colon), Some(m)) =
            (spaced, self.peek(), self.peek_at(1), self.peek_at(2))
        {
            if h.line == tok.line
                && h.kind == K::Num
                && h.text.len() == 2
                && h.text.bytes().all(|b| b.is_ascii_digit())
                && colon.is(":")
                && m.kind == K::Num
                && m.text.bytes().all(|b| b.is_ascii_digit() || b == b'.')
            {
                let saved = self.pos;
                let hh = h.text.clone();
                self.bump();
                self.bump();
                let mm_or_frac = m.text.clone();
                self.bump();
                let mut time_raw = format!("{hh}:{mm_or_frac}");
                if self.peek().is_some_and(|t| t.line == tok.line && t.is(":"))
                    && self.peek_at(1).is_some_and(|t| {
                        t.line == tok.line
                            && t.kind == K::Num
                            && t.text.bytes().all(|b| b.is_ascii_digit() || b == b'.')
                    })
                {
                    self.bump();
                    let ss = self.bump().expect("checked").text.clone();
                    time_raw.push(':');
                    time_raw.push_str(&ss);
                }
                if let Some(tz_tok) = self.peek().filter(|t| t.line == tok.line) {
                    if tz_tok.word_is("z") {
                        time_raw.push('Z');
                        self.bump();
                    } else if (tz_tok.is("+") || tz_tok.is("-"))
                        && self.peek_at(1).is_some_and(|n| {
                            n.line == tok.line
                                && n.kind == K::Num
                                && n.text.len() == 2
                                && n.text.bytes().all(|b| b.is_ascii_digit())
                        })
                    {
                        let sign = self.bump().expect("checked").text.clone();
                        let off_h = self.bump().expect("checked").text.clone();
                        time_raw.push_str(&sign);
                        time_raw.push_str(&off_h);
                        if self.peek().is_some_and(|t| t.line == tok.line && t.is(":"))
                            && self.peek_at(1).is_some_and(|n| {
                                n.line == tok.line
                                    && n.kind == K::Num
                                    && n.text.len() == 2
                                    && n.text.bytes().all(|b| b.is_ascii_digit())
                            })
                        {
                            self.bump();
                            let off_m = self.bump().expect("checked").text.clone();
                            time_raw.push(':');
                            time_raw.push_str(&off_m);
                        }
                    }
                }
                if let Some((time_str, has_offset)) = normalize_time_part(&time_raw) {
                    return Ok(MExpr::TimestampLit {
                        value: format!("{date_part} {time_str}"),
                        has_offset,
                    });
                }
                self.pos = saved;
                return unsupported();
            }
        }
        Ok(MExpr::DateLit(date_part.to_string()))
    }

    fn expr(&mut self, min: u8) -> PResult<MExpr> {
        if self.depth >= MAX_PARSE_DEPTH {
            return Err("an expression nests too deeply".into());
        }
        self.depth += 1;
        let out = self.expr_inner(min);
        self.depth -= 1;
        out
    }

    fn expr_inner(&mut self, min: u8) -> PResult<MExpr> {
        let mut left = self.prefix()?;
        while let Some(t) = self.peek() {
            if t.is("::") {
                self.bump();
                let ty = self
                    .bump()
                    .filter(|t| t.word())
                    .ok_or("a cast without a type")?;
                let sql = match ty.text.to_ascii_lowercase().as_str() {
                    "string" => "STRING",
                    "date" => "DATE",
                    "timestamp" => "TIMESTAMP",
                    "boolean" => "BOOL",
                    other => {
                        return Err(format!(
                            "a cast to `{other}`: which BigQuery type Malloy picks is not modelled"
                        ))
                    }
                };
                left = MExpr::Cast(Box::new(left), sql.into());
                continue;
            }
            // `(expr).month`, `now.day`, `x.month.year`: truncation
            if t.is(".") {
                let Some(unit) = self.peek_at(1).and_then(timeframe_word) else {
                    return Err("a `.` after an expression that is not a time truncation".into());
                };
                self.pos += 2;
                left = MExpr::Trunc(Box::new(left), unit);
                continue;
            }
            // `7 days`: a duration
            if let Some(unit) = timeframe_word(t) {
                if matches!(left, MExpr::Duration(..)) {
                    return Err("a duration followed by another unit".into());
                }
                self.bump();
                left = MExpr::Duration(Box::new(left), unit);
                continue;
            }
            if t.is("?") {
                if min > 4 {
                    break;
                }
                self.bump();
                if self.peek().is_some_and(|n| n.word_is("pick")) {
                    self.bump();
                    left = self.applied_pick(left)?;
                } else {
                    let partial = self.partial_or()?;
                    left = MExpr::Apply(Box::new(left), Box::new(partial));
                }
                continue;
            }
            if t.is("~") || t.is("!~") {
                if min > 4 {
                    break;
                }
                let negated = t.is("!~");
                self.bump();
                let patterns = self.parse_pattern_alts()?;
                left = MExpr::Match {
                    expr: Box::new(left),
                    patterns,
                    negated,
                };
                continue;
            }
            if t.kind == K::Punct && matches!(t.text.as_str(), "=" | "!=" | "<>") {
                if min > 4 {
                    break;
                }
                let op = if t.text == "=" { "=" } else { "!=" };
                self.bump();
                let alts = self.parse_value_alts()?;
                if alts.len() == 1 {
                    let right = alts.into_iter().next().expect("checked");
                    left = MExpr::Bin(op.into(), Box::new(left), Box::new(right));
                } else {
                    left = MExpr::In(Box::new(left), alts, op == "!=");
                }
                continue;
            }
            if t.word_is("is") && min <= 4 {
                self.bump();
                let negated = self.peek().is_some_and(|n| n.word_is("not"));
                if negated {
                    self.bump();
                }
                match self.bump() {
                    Some(n) if n.word_is("null") => {}
                    _ => return Err("`is` not followed by `null` or `not null`".into()),
                }
                left = MExpr::IsNull(Box::new(left), negated);
                continue;
            }
            // a value of a partial comparison stops at `to` (`x ? 1 to 10`) and `for`
            // (`x ? a for 3 days`)
            if (t.word_is("to") || t.word_is("for")) && min >= 5 {
                break;
            }
            if t.word_is("in") || t.word_is("for") || t.word_is("to") {
                return Err(format!(
                    "`{}` (a Malloy range or list) is not compiled",
                    t.text
                ));
            }
            let Some((prec, op)) = Self::infix(t) else {
                break;
            };
            if prec < min.max(1) {
                break;
            }
            self.bump();
            let right = self.expr(prec + 1)?;
            left = MExpr::Bin(op.into(), Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn prefix(&mut self) -> PResult<MExpr> {
        let t = self.bump().ok_or("an expression ends early")?;
        match t.kind {
            K::Num => return Ok(MExpr::Num(t.text.clone())),
            K::Str => return Ok(MExpr::Str(t.text.clone())),
            K::At => return self.parse_at_literal(t),
            _ => {}
        }
        if t.word_is("f") && self.peek().is_some_and(|n| n.kind == K::Str) {
            return Err(
                "a Malloy filter literal (`f'...'`) is only compiled after `~` or `!~`".into(),
            );
        }
        if t.word_is("r") && self.peek().is_some_and(|n| n.kind == K::Str) {
            return Err("a regex literal (`r'...'`) is only compiled with `~` or `!~`".into());
        }
        if t.is("(") {
            let e = self.expr(0)?;
            self.expect(")")?;
            return Ok(e);
        }
        if t.is("-") {
            return Ok(MExpr::Neg(Box::new(self.expr(7)?)));
        }
        if t.word_is("not") {
            return Ok(MExpr::Not(Box::new(self.expr(3)?)));
        }
        if t.word_is("true") || t.word_is("false") {
            return Ok(MExpr::Bool(t.word_is("true")));
        }
        if t.word_is("null") {
            return Ok(MExpr::Null);
        }
        if t.word_is("pick") {
            return self.pick();
        }
        if t.word_is("now") {
            // `now.day` is read as a truncation by the caller
            return Ok(MExpr::Now);
        }
        if (t.word_is("ungrouped") || t.word_is("all") || t.word_is("exclude"))
            && self.peek().is_some_and(|n| n.is("("))
        {
            return Err(format!("`{}()` is not compiled", t.text));
        }
        if !t.word() {
            return Err(format!("could not read an expression at {}", t.describe()));
        }
        if self.peek().is_some_and(|n| n.is("!")) {
            return Err(format!(
                "`{}!` (a raw SQL function) is not compiled",
                t.text
            ));
        }
        if t.kind == K::Word && self.peek().is_some_and(|n| n.is("(")) {
            let e = self.call(&t.text, Vec::new())?;
            return self.maybe_filter(e);
        }
        let mut path = vec![t.text.clone()];
        while self.peek().is_some_and(|n| n.is(".")) {
            let name = self
                .peek_at(1)
                .filter(|n| n.word())
                .ok_or("a `.` not followed by a name")?;
            // `x.month` (an unquoted timeframe) truncates; the caller reads it
            if timeframe_word(name).is_some() {
                break;
            }
            self.pos += 2;
            if name.kind == K::Word && self.peek().is_some_and(|n| n.is("(")) {
                let e = self.call(&name.text, path)?;
                return self.maybe_filter(e);
            }
            path.push(name.text.clone());
        }
        self.maybe_filter(MExpr::Path(path))
    }

    fn maybe_filter(&mut self, e: MExpr) -> PResult<MExpr> {
        if !self.peek().is_some_and(|n| n.is("{")) {
            return Ok(e);
        }
        let open = self.pos;
        let close = closing(self.toks, open).ok_or("a `{` that never closes")?;
        let inner = &self.toks[open + 1..close];
        self.pos = close + 1;
        let mut conditions = Vec::new();
        for (kw, body) in split_properties(inner) {
            if kw != "where" {
                return Err("a filtered expression with something other than `where:`".into());
            }
            for item in split_items(&body) {
                conditions.push(Parser::whole_at(&item, self.depth + 1)?);
            }
        }
        if conditions.is_empty() {
            return Err("an empty filter".into());
        }
        Ok(MExpr::Filtered(Box::new(e), conditions))
    }

    /// `name(...)`, with the receiver path of a method call (`x.sum()`).
    fn call(&mut self, name: &str, receiver: Vec<String>) -> PResult<MExpr> {
        self.expect("(")?;
        let close_at = closing(self.toks, self.pos - 1).ok_or("a `(` that never closes")?;
        let inner = &self.toks[self.pos..close_at];
        self.pos = close_at + 1;
        let lower = name.to_ascii_lowercase();
        if let Some(func) = AggFn::of(&lower) {
            let mut distinct = false;
            let mut body = inner;
            if body.first().is_some_and(|t| t.word_is("distinct")) {
                distinct = true;
                body = &body[1..];
            }
            let arg = if body.is_empty() {
                None
            } else {
                Some(Box::new(Parser::whole_at(body, self.depth + 1)?))
            };
            if func == AggFn::Count && arg.is_some() {
                // count(x) counts distinct values in Malloy, like count(distinct x)
                distinct = true;
            } else if distinct {
                return Err(format!("`{lower}(distinct ...)` is not Malloy"));
            }
            // `x.sum()`, `j.count()` and `j.sum(expression)` keep their receiver: it names
            // the grain (aggregate locality)
            return Ok(MExpr::Agg {
                func,
                distinct,
                arg,
                receiver,
            });
        }
        if !receiver.is_empty() {
            return Err(format!("the method `{lower}()` is not compiled"));
        }
        let mut slices: Vec<&[Tok]> = Vec::new();
        if !inner.is_empty() {
            let d = depths(inner).unwrap_or_else(|| vec![0; inner.len()]);
            let mut start = 0;
            for i in 0..=inner.len() {
                if i == inner.len() || (d[i] == 0 && inner[i].is(",")) {
                    slices.push(&inner[start..i]);
                    start = i + 1;
                }
            }
        }
        if let Some(unit) = ExtractUnit::of(&lower) {
            let [arg] = slices.as_slice() else {
                return Err(format!("`{lower}()` takes one argument"));
            };
            // `days(a to b)` measures; `day(x)` extracts
            let mut p = Parser {
                toks: arg,
                pos: 0,
                depth: self.depth + 1,
            };
            if let Ok(first) = p.expr(5) {
                if p.peek().is_some_and(|t| t.word_is("to")) {
                    p.bump();
                    let second = p.expr(5)?;
                    if let Some(t) = p.peek() {
                        return Err(format!("could not read the expression at {}", t.describe()));
                    }
                    return Ok(MExpr::Measure(unit, Box::new(first), Box::new(second)));
                }
            }
            let e = Parser::whole_at(arg, self.depth + 1)?;
            return Ok(MExpr::Extract(unit, Box::new(e)));
        }
        let Some((_, sql)) = SCALAR_FUNCTIONS.iter().find(|(m, _)| *m == lower) else {
            return Err(format!("the function `{lower}` is not compiled"));
        };
        let mut args = Vec::new();
        for slice in slices {
            args.push(Parser::whole_at(slice, self.depth + 1)?);
        }
        Ok(MExpr::Call(sql.to_string(), args))
    }

    fn pick(&mut self) -> PResult<MExpr> {
        let mut arms = Vec::new();
        loop {
            let value = self.expr(0)?;
            match self.bump() {
                Some(t) if t.word_is("when") => {}
                _ => {
                    return Err("a `pick` without `when` (the applied form) is not compiled".into())
                }
            }
            let cond = self.expr(0)?;
            arms.push((value, cond));
            match self.peek() {
                Some(t) if t.word_is("pick") => {
                    self.bump();
                }
                Some(t) if t.word_is("else") => {
                    self.bump();
                    let e = self.expr(0)?;
                    return Ok(MExpr::Pick(arms, Some(Box::new(e))));
                }
                // without `else`, a value no arm picks is NULL
                _ => return Ok(MExpr::Pick(arms, None)),
            }
        }
    }

    /// `pick v when partial [pick ...] [else e]` after `value ?` (the `pick` already read).
    fn applied_pick(&mut self, input: MExpr) -> PResult<MExpr> {
        let mut arms = Vec::new();
        loop {
            // `pick when ...` picks the applied value itself
            let value = if self.peek().is_some_and(|t| t.word_is("when")) {
                input.clone()
            } else {
                self.expr(0)?
            };
            match self.bump() {
                Some(t) if t.word_is("when") => {}
                _ => return Err("an applied `pick` without `when`".into()),
            }
            let cond = self.partial_or()?;
            arms.push((value, cond));
            match self.peek() {
                Some(t) if t.word_is("pick") => {
                    self.bump();
                }
                Some(t) if t.word_is("else") => {
                    self.bump();
                    let e = self.expr(0)?;
                    return Ok(MExpr::ApplyPick(Box::new(input), arms, Some(Box::new(e))));
                }
                // without `else`, a value no arm picks stays itself
                _ => return Ok(MExpr::ApplyPick(Box::new(input), arms, None)),
            }
        }
    }

    /// Partial comparisons joined by `|` (or).
    fn partial_or(&mut self) -> PResult<Partial> {
        let mut items = vec![self.partial_and()?];
        while self.peek().is_some_and(|t| t.is("|")) {
            self.bump();
            items.push(self.partial_and()?);
        }
        Ok(if items.len() == 1 {
            items.pop().expect("one item")
        } else {
            Partial::Or(items)
        })
    }

    /// Partial comparisons joined by `&` (and).
    fn partial_and(&mut self) -> PResult<Partial> {
        let mut items = vec![self.partial_atom()?];
        while self.peek().is_some_and(|t| t.is("&")) {
            self.bump();
            items.push(self.partial_atom()?);
        }
        Ok(if items.len() == 1 {
            items.pop().expect("one item")
        } else {
            Partial::And(items)
        })
    }

    fn partial_atom(&mut self) -> PResult<Partial> {
        if self.depth >= MAX_PARSE_DEPTH {
            return Err("an expression nests too deeply".into());
        }
        let t = self.peek().ok_or("`?` with nothing to apply")?;
        if t.is("(") {
            let (saved, saved_depth) = (self.pos, self.depth);
            self.bump();
            self.depth += 1;
            let inner = self.partial_or();
            self.depth = saved_depth;
            if let Ok(p) = inner {
                if self.peek().is_some_and(|t| t.is(")")) {
                    self.bump();
                    let continues = self.peek().is_some_and(|t| {
                        t.kind == K::Punct
                            && matches!(t.text.as_str(), "+" | "-" | "*" | "/" | "%" | "::")
                    });
                    if !continues {
                        return Ok(p);
                    }
                }
            }
            self.pos = saved;
        }
        if t.kind == K::Punct
            && matches!(t.text.as_str(), "=" | "!=" | "<>" | ">" | "<" | ">=" | "<=")
        {
            let op = if t.text == "<>" {
                "!="
            } else {
                t.text.as_str()
            };
            self.bump();
            return Ok(Partial::Cmp(op.to_string(), self.expr(5)?));
        }
        if t.is("~") || t.is("!~") {
            let negated = t.is("!~");
            self.bump();
            return Ok(Partial::Match(self.parse_one_pattern()?, negated));
        }
        // `? r'...'` matches a regular expression
        if t.word_is("r") && self.peek_at(1).is_some_and(|n| n.kind == K::Str) {
            return Ok(Partial::Match(self.parse_one_pattern()?, false));
        }
        let value = self.expr(5)?;
        // `? a to b`: from `a` up to, not including, `b`
        if self.peek().is_some_and(|t| t.word_is("to")) {
            self.bump();
            let upper = self.expr(5)?;
            return Ok(Partial::And(vec![
                Partial::Cmp(">=".into(), value),
                Partial::Cmp("<".into(), upper),
            ]));
        }
        // `? a for 3 days`: from `a` up to, not including, `a + 3 days`
        if self.peek().is_some_and(|t| t.word_is("for")) {
            self.bump();
            let duration = self.expr(5)?;
            if !matches!(duration, MExpr::Duration(..)) {
                return Err("`for` without a number and a unit".into());
            }
            return Ok(Partial::For(value, duration));
        }
        Ok(Partial::Value(value))
    }
}

fn is_valid_date_str(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return false;
    }
    if !(b[..4].iter().all(u8::is_ascii_digit)
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[8..10].iter().all(u8::is_ascii_digit))
    {
        return false;
    }
    let (Ok(y), Ok(m), Ok(d)) = (
        s[..4].parse::<u32>(),
        s[5..7].parse::<u32>(),
        s[8..10].parse::<u32>(),
    ) else {
        return false;
    };
    if y == 0 || !(1..=12).contains(&m) || d == 0 {
        return false;
    }
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let max_d = match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return false,
    };
    d <= max_d
}

/// Validates `HH:MM[:SS[.frac]][Z|±HH[:MM]]`, returning `(normalized_time, has_offset)`.
fn normalize_time_part(raw: &str) -> Option<(String, bool)> {
    let (clock, tz) = if let Some(s) = raw.strip_suffix('Z').or_else(|| raw.strip_suffix('z')) {
        (s, Some("Z"))
    } else if let Some(idx) = raw.rfind(['+', '-']) {
        let off = &raw[idx..];
        let digits = &off[1..];
        let valid_off = match digits.split_once(':') {
            Some((oh, om)) => {
                oh.len() == 2
                    && om.len() == 2
                    && oh.bytes().all(|b| b.is_ascii_digit())
                    && om.bytes().all(|b| b.is_ascii_digit())
                    && oh.parse::<u32>().is_ok_and(|h| h <= 23)
                    && om.parse::<u32>().is_ok_and(|m| m <= 59)
            }
            None => {
                (digits.len() == 2 || digits.len() == 4)
                    && digits.bytes().all(|b| b.is_ascii_digit())
                    && digits[..2].parse::<u32>().is_ok_and(|h| h <= 23)
                    && (digits.len() == 2 || digits[2..].parse::<u32>().is_ok_and(|m| m <= 59))
            }
        };
        if !valid_off {
            return None;
        }
        (&raw[..idx], Some(off))
    } else {
        (raw, None)
    };
    let (hms, frac) = match clock.split_once('.') {
        Some((h, f)) if !f.is_empty() && f.bytes().all(|b| b.is_ascii_digit()) => (h, Some(f)),
        Some(_) => return None,
        None => (clock, None),
    };
    let parts: Vec<&str> = hms.split(':').collect();
    let (hh, mm, ss) = match parts.as_slice() {
        [h, m] => (*h, *m, "00"),
        [h, m, s] => (*h, *m, *s),
        _ => return None,
    };
    if hh.len() != 2
        || mm.len() != 2
        || ss.len() != 2
        || !hh.bytes().all(|b| b.is_ascii_digit())
        || !mm.bytes().all(|b| b.is_ascii_digit())
        || !ss.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let (h, m, s): (u32, u32, u32) = (hh.parse().ok()?, mm.parse().ok()?, ss.parse().ok()?);
    if h > 23 || m > 59 || s > 59 {
        return None;
    }
    let mut out = format!("{hh}:{mm}:{ss}");
    if let Some(f) = frac {
        out.push('.');
        out.push_str(f);
    }
    if let Some(off) = tz {
        out.push_str(off);
        return Some((out, true));
    }
    Some((out, false))
}

fn sql_raw_string(s: &str) -> String {
    let trailing_bs = s.bytes().rev().take_while(|&b| b == b'\\').count();
    if !s.contains(['\'', '\n', '\r', '\t']) && trailing_bs % 2 == 0 {
        format!("r'{s}'")
    } else {
        sql_string(s)
    }
}

// ================================================================================ compiled SQL

/// A compiled expression.
#[derive(Debug, Clone, PartialEq)]
enum Ir {
    Col {
        alias: String,
        path: Vec<String>,
        ty: Option<String>,
    },
    Lit(String, Option<String>),
    Null,
    Neg(Box<Ir>),
    /// `COALESCE(NOT x, TRUE)`.
    Not(Box<Ir>),
    Bin(String, Box<Ir>, Box<Ir>),
    /// `x IN (...)` or `COALESCE(x NOT IN (...), TRUE)`.
    In(Box<Ir>, Vec<Ir>, bool),
    /// `x LIKE p` or `COALESCE(x NOT LIKE p, TRUE)`.
    Like(Box<Ir>, Box<Ir>, bool),
    IsNull(Box<Ir>, bool),
    Agg {
        func: AggFn,
        distinct: bool,
        arg: Option<Box<Ir>>,
        filter: Option<Box<Ir>>,
        /// Whose rows a `sum`, `avg` or `count()` counts once each. After [`Compiler::settle`],
        /// `Some` only when the joins of the run repeat those rows: the keyed (symmetric) form.
        grain: Option<Grain>,
    },
    Func(String, Vec<Ir>),
    Case(Vec<(Ir, Ir)>, Option<Box<Ir>>),
    Cast(Box<Ir>, String),
    /// A timeframe operation (see `malloy_timeframe`).
    Time(Box<TimeIr>),
}

/// A timeframe operation on a DATE (`date`) or TIMESTAMP value. `tz` is the non-UTC query
/// timezone.
#[derive(Debug, Clone, PartialEq)]
enum TimeIr {
    /// Truncation, then an offset (`add`, count, unit); at least one of the two.
    Shift {
        value: Ir,
        date: bool,
        tz: Option<String>,
        trunc: Option<TimeUnit>,
        offset: Option<(bool, Ir, TimeUnit)>,
    },
    Extract {
        value: Ir,
        unit: ExtractUnit,
        date: bool,
        tz: Option<String>,
    },
    /// Whole units from `left` to `right`.
    Measure {
        left: Ir,
        right: Ir,
        unit: TimeUnit,
        date: bool,
    },
}

impl TimeIr {
    fn kids(&self) -> Vec<&Ir> {
        match self {
            TimeIr::Shift { value, offset, .. } => {
                let mut out = vec![value];
                if let Some((_, n, _)) = offset {
                    out.push(n);
                }
                out
            }
            TimeIr::Extract { value, .. } => vec![value],
            TimeIr::Measure { left, right, .. } => vec![left, right],
        }
    }

    fn kids_mut(&mut self) -> Vec<&mut Ir> {
        match self {
            TimeIr::Shift { value, offset, .. } => {
                let mut out = vec![value];
                if let Some((_, n, _)) = offset {
                    out.push(n);
                }
                out
            }
            TimeIr::Extract { value, .. } => vec![value],
            TimeIr::Measure { left, right, .. } => vec![left, right],
        }
    }

    fn sql(&self) -> String {
        use crate::malloy_timeframe::{extract_sql, measure_sql, shift_sql};
        match self {
            TimeIr::Shift {
                value,
                date,
                tz,
                trunc,
                offset,
            } => {
                let count = offset.as_ref().map(|(_, n, _)| wrap_sql(n));
                shift_sql(
                    &value.sql(),
                    *date,
                    tz.as_deref(),
                    *trunc,
                    offset.as_ref().map(|(add, _, unit)| Offset {
                        add: *add,
                        count: count.as_deref().unwrap_or_default(),
                        unit: *unit,
                    }),
                )
            }
            TimeIr::Extract {
                value,
                unit,
                date,
                tz,
            } => extract_sql(&value.sql(), *unit, *date, tz.as_deref()),
            TimeIr::Measure {
                left,
                right,
                unit,
                date,
            } => measure_sql(&wrap_sql(left), &wrap_sql(right), *unit, *date),
        }
    }

    fn ty(&self) -> &'static str {
        match self {
            TimeIr::Shift { date: true, .. } => "DATE",
            TimeIr::Shift { .. } => "TIMESTAMP",
            TimeIr::Extract { .. } => "INT64",
            // whole calendar periods count with DATE_DIFF; elapsed time is FLOOR(... / n.0)
            TimeIr::Measure { date, unit, .. } if *date && *unit >= TimeUnit::Week => "INT64",
            TimeIr::Measure { .. } => "FLOAT64",
        }
    }
}

/// The rows an aggregate counts once each: a source or join alias and its primary key.
#[derive(Debug, Clone, PartialEq)]
struct Grain {
    alias: String,
    key: Option<Box<Ir>>,
}

/// `value` at 9 decimal places as BIGNUMERIC (exact for INT64 and NUMERIC).
fn sym_value(value: &Ir) -> String {
    let cast = format!("CAST(COALESCE({}, 0) AS BIGNUMERIC)", value.sql());
    match value.ty().as_deref() {
        Some("INT64" | "NUMERIC") => cast,
        _ => format!("ROUND({cast}, 9)"),
    }
}

/// A 64-bit fingerprint of `key` shifted below the 9 decimal places of [`sym_value`], so that
/// `SUM(DISTINCT hash + value) - SUM(DISTINCT hash)` adds each key's value once.
fn sym_hash(key: &Ir) -> String {
    format!(
        "CAST(FARM_FINGERPRINT(CAST({} AS STRING)) AS BIGNUMERIC) * BIGNUMERIC '0.0000000000000000001'",
        key.sql()
    )
}

/// The keyed (symmetric) form of an aggregate whose rows the joins repeat.
fn symmetric_sql(func: AggFn, arg: Option<&Ir>, filter: Option<&Ir>, key: &Ir) -> String {
    let only = |cond: Option<String>, inner: String| match cond {
        Some(c) => format!("CASE WHEN {c} THEN {inner} END"),
        None => inner,
    };
    let filter_sql = filter.map(Ir::sql);
    match (func, arg) {
        (AggFn::Count, _) | (_, None) => {
            format!("COUNT(DISTINCT {})", only(filter_sql, key.sql()))
        }
        (AggFn::Sum, Some(a)) => {
            let hash = sym_hash(key);
            let out = match a.ty().as_deref() {
                Some("INT64") => "INT64",
                Some("NUMERIC") => "NUMERIC",
                _ => "FLOAT64",
            };
            format!(
                "COALESCE(CAST(SUM(DISTINCT {}) - SUM(DISTINCT {}) AS {out}), 0)",
                only(filter_sql.clone(), format!("{hash} + {}", sym_value(a))),
                only(filter_sql, hash.clone()),
            )
        }
        (_, Some(a)) => {
            // avg: the keyed sum over the keyed count, both of non-null values
            let present = format!("{} IS NOT NULL", wrap_sql(a));
            let cond = Some(match filter_sql {
                Some(f) => format!("({f}) AND {present}"),
                None => present,
            });
            let hash = sym_hash(key);
            let out = if a.ty().as_deref() == Some("NUMERIC") {
                "NUMERIC"
            } else {
                "FLOAT64"
            };
            format!(
                "CAST((SUM(DISTINCT {}) - SUM(DISTINCT {})) / NULLIF(COUNT(DISTINCT {}), 0) AS {out})",
                only(cond.clone(), format!("{hash} + {}", sym_value(a))),
                only(cond.clone(), hash.clone()),
                only(cond, key.sql()),
            )
        }
    }
}

fn wrap_sql(e: &Ir) -> String {
    if e.is_simple() {
        e.sql()
    } else {
        format!("({})", e.sql())
    }
}

fn quote_table(path: &str) -> String {
    // Paths arrive quoted per part or not at all; one pair of backticks goes round the whole.
    quote_backtick_ident_escaped(&path.replace('`', ""))
}

impl Ir {
    fn has_agg(&self) -> bool {
        match self {
            Ir::Agg { .. } => true,
            Ir::Col { .. } | Ir::Lit(..) | Ir::Null => false,
            Ir::Neg(e) | Ir::Not(e) | Ir::IsNull(e, _) | Ir::Cast(e, _) => e.has_agg(),
            Ir::Bin(_, a, b) | Ir::Like(a, b, _) => a.has_agg() || b.has_agg(),
            Ir::In(e, items, _) => e.has_agg() || items.iter().any(Ir::has_agg),
            Ir::Func(_, args) => args.iter().any(Ir::has_agg),
            Ir::Case(arms, e) => {
                arms.iter().any(|(a, b)| a.has_agg() || b.has_agg())
                    || e.as_ref().is_some_and(|e| e.has_agg())
            }
            Ir::Time(t) => t.kids().into_iter().any(Ir::has_agg),
        }
    }

    /// The timeframe of a truncated time (`x.month`, and `x.month + 1 month`): Malloy reads such
    /// a value alone on the right of `?` as the range of that timeframe.
    fn granular(&self) -> Option<TimeUnit> {
        match self {
            Ir::Time(t) => match &**t {
                TimeIr::Shift {
                    trunc: Some(unit),
                    offset,
                    ..
                } if offset.as_ref().is_none_or(|(_, _, u)| u == unit) => Some(*unit),
                _ => None,
            },
            _ => None,
        }
    }

    fn aliases(&self, out: &mut BTreeSet<String>) {
        match self {
            Ir::Col { alias, .. } => {
                out.insert(alias.clone());
            }
            Ir::Lit(..) | Ir::Null => {}
            Ir::Neg(e) | Ir::Not(e) | Ir::IsNull(e, _) | Ir::Cast(e, _) => e.aliases(out),
            Ir::Bin(_, a, b) | Ir::Like(a, b, _) => {
                a.aliases(out);
                b.aliases(out);
            }
            Ir::In(e, items, _) => {
                e.aliases(out);
                items.iter().for_each(|i| i.aliases(out));
            }
            Ir::Agg {
                arg, filter, grain, ..
            } => {
                if let Some(a) = arg {
                    a.aliases(out);
                }
                if let Some(f) = filter {
                    f.aliases(out);
                }
                if let Some(k) = grain.as_ref().and_then(|g| g.key.as_ref()) {
                    k.aliases(out);
                }
            }
            Ir::Func(_, args) => args.iter().for_each(|a| a.aliases(out)),
            Ir::Case(arms, e) => {
                for (a, b) in arms {
                    a.aliases(out);
                    b.aliases(out);
                }
                if let Some(e) = e {
                    e.aliases(out);
                }
            }
            Ir::Time(t) => t.kids().into_iter().for_each(|k| k.aliases(out)),
        }
    }

    fn is_simple(&self) -> bool {
        matches!(
            self,
            Ir::Col { .. }
                | Ir::Lit(..)
                | Ir::Null
                | Ir::Agg { .. }
                | Ir::Func(..)
                | Ir::Case(..)
                | Ir::Cast(..)
                | Ir::Time(_)
                | Ir::Not(_)
                | Ir::In(_, _, true)
                | Ir::Like(_, _, true)
        )
    }

    fn sql(&self) -> String {
        let wrap = |e: &Ir| {
            if e.is_simple() {
                e.sql()
            } else {
                format!("({})", e.sql())
            }
        };
        match self {
            Ir::Col { alias, path, .. } => {
                let mut parts = vec![quote(alias)];
                parts.extend(path.iter().map(|p| quote(p)));
                parts.join(".")
            }
            Ir::Lit(text, _) => text.clone(),
            Ir::Null => "NULL".into(),
            Ir::Neg(e) => format!("-{}", wrap(e)),
            Ir::Not(e) => format!("COALESCE(NOT {}, TRUE)", wrap(e)),
            Ir::Bin(op, a, b) if op == "!=" => {
                format!("COALESCE({} != {}, TRUE)", wrap(a), wrap(b))
            }
            // BigQuery has no `%` operator
            Ir::Bin(op, a, b) if op == "%" => format!("MOD({}, {})", a.sql(), b.sql()),
            Ir::Bin(op, a, b) => format!("{} {op} {}", wrap(a), wrap(b)),
            Ir::In(e, items, negated) => {
                let list = items.iter().map(Ir::sql).collect::<Vec<_>>().join(", ");
                if *negated {
                    format!("COALESCE({} NOT IN ({list}), TRUE)", wrap(e))
                } else {
                    format!("{} IN ({list})", wrap(e))
                }
            }
            Ir::Like(e, p, negated) => {
                if *negated {
                    format!("COALESCE({} NOT LIKE {}, TRUE)", wrap(e), wrap(p))
                } else {
                    format!("{} LIKE {}", wrap(e), wrap(p))
                }
            }
            Ir::IsNull(e, negated) => {
                format!("{} IS {}NULL", wrap(e), if *negated { "NOT " } else { "" })
            }
            Ir::Agg {
                func,
                arg,
                filter,
                grain: Some(Grain { key: Some(key), .. }),
                ..
            } => symmetric_sql(*func, arg.as_deref(), filter.as_deref(), key),
            Ir::Agg {
                func,
                distinct,
                arg,
                filter,
                ..
            } => {
                let inner = match (arg, filter) {
                    (None, None) => "*".to_string(),
                    (None, Some(f)) => format!("CASE WHEN {} THEN 1 END", f.sql()),
                    (Some(a), None) => a.sql(),
                    (Some(a), Some(f)) => format!("CASE WHEN {} THEN {} END", f.sql(), a.sql()),
                };
                let agg = format!(
                    "{}({}{inner})",
                    func.sql(),
                    if *distinct { "DISTINCT " } else { "" }
                );
                // Malloy's sum of no values is 0, not NULL
                if *func == AggFn::Sum {
                    format!("COALESCE({agg}, 0)")
                } else {
                    agg
                }
            }
            Ir::Func(name, args) => format!(
                "{name}({})",
                args.iter().map(Ir::sql).collect::<Vec<_>>().join(", ")
            ),
            Ir::Case(arms, otherwise) => {
                let mut out = String::from("CASE");
                for (cond, value) in arms {
                    out.push_str(&format!(" WHEN {} THEN {}", cond.sql(), value.sql()));
                }
                if let Some(e) = otherwise {
                    out.push_str(&format!(" ELSE {}", e.sql()));
                }
                out.push_str(" END");
                out
            }
            Ir::Cast(e, ty) => format!("CAST({} AS {ty})", e.sql()),
            Ir::Time(t) => t.sql(),
        }
    }

    fn ty(&self) -> Option<String> {
        let numeric = |t: &str| matches!(t, "INT64" | "FLOAT64" | "NUMERIC" | "BIGNUMERIC");
        match self {
            Ir::Col { ty, .. } => ty.clone(),
            Ir::Lit(_, ty) => ty.clone(),
            Ir::Null => None,
            Ir::Neg(e) => e.ty().filter(|t| numeric(t)),
            Ir::Not(_) | Ir::IsNull(..) | Ir::In(..) | Ir::Like(..) => Some("BOOL".into()),
            Ir::Bin(op, a, b) => match op.as_str() {
                "AND" | "OR" | "=" | "!=" | ">" | "<" | ">=" | "<=" => Some("BOOL".into()),
                _ => {
                    let (a, b) = (a.ty()?, b.ty()?);
                    arithmetic_type(op, &a, &b)
                }
            },
            Ir::Agg {
                func, arg, grain, ..
            } => match func {
                AggFn::Count => Some("INT64".into()),
                AggFn::Min | AggFn::Max => arg.as_ref()?.ty(),
                // the keyed forms cast to these
                AggFn::Sum | AggFn::Avg if grain.is_some() => {
                    let t = arg.as_ref()?.ty();
                    Some(match (func, t.as_deref()) {
                        (AggFn::Sum, Some("INT64")) => "INT64".into(),
                        (_, Some("NUMERIC")) => "NUMERIC".into(),
                        _ => "FLOAT64".into(),
                    })
                }
                AggFn::Sum => match arg.as_ref()?.ty()?.as_str() {
                    "INT64" => Some("INT64".into()),
                    "FLOAT64" => Some("FLOAT64".into()),
                    "NUMERIC" => Some("NUMERIC".into()),
                    "BIGNUMERIC" => Some("BIGNUMERIC".into()),
                    _ => None,
                },
                AggFn::Avg => match arg.as_ref()?.ty()?.as_str() {
                    "INT64" | "FLOAT64" => Some("FLOAT64".into()),
                    "NUMERIC" => Some("NUMERIC".into()),
                    "BIGNUMERIC" => Some("BIGNUMERIC".into()),
                    _ => None,
                },
            },
            Ir::Func(name, args) => match name.as_str() {
                "CONCAT" | "LOWER" | "UPPER" | "TRIM" | "LTRIM" | "RTRIM" | "SUBSTR" => {
                    let all_strings = args.iter().all(|a| a.ty().as_deref() == Some("STRING"));
                    all_strings.then(|| "STRING".into())
                }
                "LENGTH" => Some("INT64".into()),
                "STARTS_WITH" | "ENDS_WITH" | "REGEXP_CONTAINS" => Some("BOOL".into()),
                "DATE" => Some("DATE".into()),
                "TIMESTAMP" | "CURRENT_TIMESTAMP" => Some("TIMESTAMP".into()),
                "COALESCE" | "IFNULL" | "GREATEST" | "LEAST" | "NULLIF" => {
                    let types: Vec<Option<String>> = args
                        .iter()
                        .filter(|a| **a != Ir::Null)
                        .map(Ir::ty)
                        .collect();
                    let first = types.first().cloned().flatten()?;
                    types
                        .iter()
                        .all(|t| t.as_deref() == Some(first.as_str()))
                        .then_some(first)
                }
                "ABS" => args.first()?.ty().filter(|t| numeric(t)),
                _ => None,
            },
            Ir::Case(arms, otherwise) => {
                let mut types = arms
                    .iter()
                    .map(|(_, v)| v)
                    .chain(otherwise.as_deref())
                    .filter(|v| **v != Ir::Null)
                    .map(Ir::ty);
                let first = types.next()??;
                types
                    .all(|t| t.as_deref() == Some(first.as_str()))
                    .then_some(first)
            }
            Ir::Cast(_, ty) => Some(ty.clone()),
            Ir::Time(t) => Some(t.ty().into()),
        }
    }

    fn additivity(&self) -> Additivity {
        let constant = |e: &Ir| {
            !e.has_agg() && {
                let mut a = BTreeSet::new();
                e.aliases(&mut a);
                a.is_empty()
            }
        };
        match self {
            Ir::Agg { func, distinct, .. } => match (func, distinct) {
                (AggFn::Sum, _) | (AggFn::Count, false) => Additivity::Additive,
                (AggFn::Count, true) | (AggFn::Avg, _) => Additivity::NonAdditive,
                (AggFn::Min | AggFn::Max, _) => Additivity::Reaggregable,
            },
            Ir::Cast(e, _) => e.additivity(),
            Ir::Neg(e) => match e.additivity() {
                Additivity::Additive => Additivity::Additive,
                Additivity::Unknown => Additivity::Unknown,
                _ => Additivity::NonAdditive,
            },
            Ir::Bin(op, a, b) => {
                let (x, y) = (a.additivity(), b.additivity());
                match op.as_str() {
                    "+" | "-" if a.has_agg() && b.has_agg() => match (x, y) {
                        (Additivity::Additive, Additivity::Additive) => Additivity::Additive,
                        (Additivity::Unknown, _) | (_, Additivity::Unknown) => Additivity::Unknown,
                        _ => Additivity::NonAdditive,
                    },
                    "*" if constant(a) && b.has_agg() => scale(y),
                    "*" | "/" if constant(b) && a.has_agg() => scale(x),
                    "/" if a.has_agg() && b.has_agg() => Additivity::NonAdditive,
                    "*" if a.has_agg() && b.has_agg() => Additivity::NonAdditive,
                    _ => Additivity::Unknown,
                }
            }
            Ir::Func(name, args) if name == "COALESCE" || name == "IFNULL" => {
                // COALESCE(SUM(x), 0) sums like SUM(x); COALESCE(MAX(x), 0) is no longer the
                // max of maxes (a 0 from an empty part outranks negative values)
                match args.as_slice() {
                    [a, Ir::Lit(zero, _)] if zero == "0" && a.has_agg() => match a.additivity() {
                        Additivity::Reaggregable => Additivity::Unknown,
                        other => other,
                    },
                    _ => Additivity::Unknown,
                }
            }
            _ => Additivity::Unknown,
        }
    }

    /// AND `cond` into every aggregate's filter.
    fn filter_aggregates(&mut self, cond: &Ir) {
        match self {
            Ir::Agg { filter, .. } => {
                *filter = Some(Box::new(match filter.take() {
                    Some(f) => Ir::Bin("AND".into(), f, Box::new(cond.clone())),
                    None => cond.clone(),
                }));
            }
            Ir::Col { .. } | Ir::Lit(..) | Ir::Null => {}
            Ir::Neg(e) | Ir::Not(e) | Ir::IsNull(e, _) | Ir::Cast(e, _) => {
                e.filter_aggregates(cond)
            }
            Ir::Bin(_, a, b) | Ir::Like(a, b, _) => {
                a.filter_aggregates(cond);
                b.filter_aggregates(cond);
            }
            Ir::In(e, items, _) => {
                e.filter_aggregates(cond);
                items.iter_mut().for_each(|i| i.filter_aggregates(cond));
            }
            Ir::Func(_, args) => args.iter_mut().for_each(|a| a.filter_aggregates(cond)),
            Ir::Case(arms, e) => {
                for (a, b) in arms {
                    a.filter_aggregates(cond);
                    b.filter_aggregates(cond);
                }
                if let Some(e) = e {
                    e.filter_aggregates(cond);
                }
            }
            Ir::Time(t) => t
                .kids_mut()
                .into_iter()
                .for_each(|k| k.filter_aggregates(cond)),
        }
    }
}

fn scale(a: Additivity) -> Additivity {
    match a {
        Additivity::Additive => Additivity::Additive,
        Additivity::NonAdditive => Additivity::NonAdditive,
        _ => Additivity::Unknown,
    }
}

fn arithmetic_type(op: &str, a: &str, b: &str) -> Option<String> {
    let rank = |t: &str| match t {
        "INT64" => Some(0),
        "NUMERIC" => Some(1),
        "BIGNUMERIC" => Some(2),
        "FLOAT64" => Some(3),
        _ => None,
    };
    let (ra, rb) = (rank(a)?, rank(b)?);
    let wider = if ra >= rb { a } else { b };
    match op {
        "/" if wider == "INT64" => Some("FLOAT64".into()),
        "%" if wider != "INT64" => None,
        _ => Some(wider.to_string()),
    }
}

/// BigQuery's name for a type as a schema writes it.
fn normalize_type(t: &str) -> String {
    let upper = t.trim().to_ascii_uppercase();
    if upper.starts_with("STRUCT") || upper.starts_with("ARRAY") {
        return upper;
    }
    let base = upper.split('(').next().unwrap_or(&upper).trim().to_string();
    match base.as_str() {
        "INT" | "INTEGER" | "SMALLINT" | "BIGINT" | "TINYINT" | "BYTEINT" => "INT64".into(),
        "FLOAT" | "DOUBLE" => "FLOAT64".into(),
        "BOOLEAN" => "BOOL".into(),
        "DECIMAL" => "NUMERIC".into(),
        "BIGDECIMAL" => "BIGNUMERIC".into(),
        "RECORD" => "STRUCT".into(),
        _ => base,
    }
}

// ================================================================================ compiling a run

#[derive(Clone)]
struct Scope {
    src: Rc<Src>,
    alias: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JoinState {
    InProgress,
    Done,
}

struct JoinUse {
    alias: String,
    table: String,
    on: String,
}

/// How a join alias hangs off its parent.
#[derive(Debug, Clone)]
struct JoinLink {
    parent: String,
    /// `one`, `many` or `cross`.
    kind: String,
    /// The join condition, compiled.
    on: Ir,
}

/// Column types of tables, from the schema snapshot or the project's declared sources.
struct Catalog<'a> {
    schema: Option<&'a SchemaFile>,
    pipeline: Option<&'a Pipeline>,
}

impl Catalog<'_> {
    fn fields(&self, table: &str) -> Option<Vec<SchemaField>> {
        if let Some(fields) = self.schema.and_then(|s| s.fields(table)) {
            return Some(fields.to_vec());
        }
        let p = self.pipeline?;
        let key = p
            .resolve(table)
            .unwrap_or_else(|| table.to_ascii_lowercase());
        let columns = p.source_schema.get(&key)?;
        Some(
            columns
                .iter()
                .map(|(c, t)| SchemaField {
                    name: c.clone(),
                    field_type: Some(t.clone()),
                    mode: None,
                    fields: Vec::new(),
                })
                .collect(),
        )
    }
}

struct Compiler<'m> {
    model: &'m Model,
    catalog: &'m Catalog<'m>,
    base: Scope,
    timezone: Option<String>,
    joins: Vec<JoinUse>,
    state: BTreeMap<String, JoinState>,
    scopes: BTreeMap<String, Scope>,
    /// Every join of the run: its parent and kind.
    links: BTreeMap<String, JoinLink>,
    /// Whether a keyed (symmetric) aggregate was written.
    symmetric: bool,
    /// The fields being expanded, innermost last.
    expanding: Vec<(String, String)>,
    assumptions: BTreeSet<String>,
    /// Join tables and the keys Malloy assumes unique in them.
    keys: BTreeMap<String, Vec<String>>,
    tables: BTreeSet<String>,
}

impl<'m> Compiler<'m> {
    fn new(model: &'m Model, catalog: &'m Catalog<'m>, src: Rc<Src>) -> Self {
        let mut base_alias = "base".to_string();
        while src.joins.contains_key(&base_alias) {
            base_alias.push('_');
        }
        let mut tables = BTreeSet::new();
        if let Some(t) = &src.table {
            tables.insert(t.clone());
        }
        let timezone = src.timezone.clone();
        Compiler {
            model,
            catalog,
            base: Scope {
                src,
                alias: base_alias,
            },
            timezone,
            joins: Vec::new(),
            state: BTreeMap::new(),
            scopes: BTreeMap::new(),
            links: BTreeMap::new(),
            symmetric: false,
            expanding: Vec::new(),
            assumptions: BTreeSet::new(),
            keys: BTreeMap::new(),
            tables,
        }
    }

    fn non_utc_tz(&self) -> Option<&str> {
        self.timezone.as_deref().filter(|tz| !is_utc_timezone(tz))
    }

    fn column(&self, scope: &Scope, path: &[String]) -> PResult<Ir> {
        let table = scope.src.table.clone();
        let fields = table.as_deref().and_then(|t| self.catalog.fields(t));
        let ty = match &fields {
            None => None,
            Some(fields) => {
                let refs: Vec<&str> = path.iter().map(String::as_str).collect();
                // A repeated record anywhere on the path needs nesting too, not only at its end.
                let repeated_prefix = (1..refs.len()).any(|n| {
                    kumosql_pipeline::schema_file::walk(fields, &refs[..n])
                        .is_ok_and(|f| f.is_repeated())
                });
                match kumosql_pipeline::schema_file::walk(fields, &refs) {
                    Ok(f) if f.is_repeated() || repeated_prefix => {
                        return Err(format!(
                        "`{}` is a repeated field; reading it needs nesting, which is not compiled",
                        path.join(".")
                    ))
                    }
                    Ok(f) => f.field_type.as_deref().map(normalize_type),
                    Err(_) => {
                        return Err(format!(
                            "`{}` is neither a field of source {} nor a column of its table",
                            path.join("."),
                            scope.src.name
                        ))
                    }
                }
            }
        };
        Ok(Ir::Col {
            alias: scope.alias.clone(),
            path: path.to_vec(),
            ty,
        })
    }

    fn is_record(&self, scope: &Scope, name: &str) -> bool {
        scope
            .src
            .table
            .as_deref()
            .and_then(|t| self.catalog.fields(t))
            .is_some_and(|f| {
                f.iter()
                    .any(|x| x.name.eq_ignore_ascii_case(name) && x.is_record() && !x.is_repeated())
            })
    }

    fn validate_renames(&self, src: &Src) -> PResult<()> {
        if src.renames.is_empty() {
            return Ok(());
        }
        let Some(fields) = src.table.as_deref().and_then(|t| self.catalog.fields(t)) else {
            return Ok(());
        };
        let moved_away: BTreeSet<String> = src
            .renames
            .values()
            .map(|old| old.to_ascii_lowercase())
            .collect();
        for new_lc in src.renames.keys() {
            if fields.iter().any(|f| f.name.eq_ignore_ascii_case(new_lc))
                && !src.renamed_away.contains(new_lc)
                && !moved_away.contains(new_lc)
            {
                return Err(format!(
                    "source {}: rename target `{new_lc}` collides with a column of its table",
                    src.name
                ));
            }
        }
        Ok(())
    }

    fn path(&mut self, scope: &Scope, path: &[String], depth: usize) -> PResult<Ir> {
        if depth > MAX_DEPTH {
            return Err("field references nest too deeply (or form a cycle)".into());
        }
        let first = &path[0];
        let first_lc = first.to_ascii_lowercase();
        if path.len() == 1 {
            let key = (scope.alias.clone(), first_lc.clone());
            if let Some((_, text)) = scope.src.fields.get(&key.1) {
                // A definition reading its own name reads the column; a longer cycle is an error.
                if self.expanding.last() != Some(&key) {
                    if self.expanding.contains(&key) {
                        return Err(format!("the definition of `{first}` refers to itself"));
                    }
                    let tokens = lex(text)
                        .map_err(|_| format!("the definition of `{first}` could not be read"))?;
                    let parsed = Parser::whole(&tokens)
                        .map_err(|e| format!("in the definition of `{first}`: {e}"))?;
                    self.expanding.push(key);
                    let out = self.expr(scope, &parsed, depth + 1);
                    self.expanding.pop();
                    return out;
                }
            }
            if let Some(phys) = scope.src.renames.get(&first_lc) {
                return self.column(scope, std::slice::from_ref(phys));
            }
            if scope.src.renamed_away.contains(&first_lc) {
                return Err(format!(
                    "`{first}` was renamed away in source {}",
                    scope.src.name
                ));
            }
            return self.column(scope, path);
        }
        if let Some(join) = scope.src.joins.get(first).cloned() {
            let child = self.join(scope, &join, depth)?;
            return self.path(&child, &path[1..], depth + 1);
        }
        if let Some(phys) = scope.src.renames.get(&first_lc) {
            if self.is_record(scope, phys) {
                let mut phys_path = Vec::with_capacity(path.len());
                phys_path.push(phys.clone());
                phys_path.extend_from_slice(&path[1..]);
                return self.column(scope, &phys_path);
            }
        } else if scope.src.renamed_away.contains(&first_lc) {
            return Err(format!(
                "`{first}` was renamed away in source {}",
                scope.src.name
            ));
        }
        if self.is_record(scope, first) {
            return self.column(scope, path);
        }
        Err(format!(
            "`{}`: `{first}` is not a join of source {}",
            path.join("."),
            scope.src.name
        ))
    }

    fn join(&mut self, parent: &Scope, join: &JoinDef, depth: usize) -> PResult<Scope> {
        let alias = if parent.alias == self.base.alias {
            join.alias.clone()
        } else {
            format!("{}__{}", parent.alias, join.alias)
        };
        if self.state.contains_key(&alias) {
            return self
                .scopes
                .get(&alias)
                .cloned()
                .ok_or_else(|| "a join refers to itself".into());
        }
        if join.kind != "one" && matches!(join.cond, JoinCond::With(_)) {
            return Err(format!(
                "`join_{}: {}` is written with `with`, which Malloy rejects (write `on`)",
                join.kind, join.alias
            ));
        }
        if let Some(reason) = &join.unread {
            return Err(format!("join `{}`: {reason}", join.alias));
        }
        let src: Rc<Src> = match (&join.source, &join.table) {
            (_, Some(table)) => Rc::new(Src {
                name: join.alias.clone(),
                table: Some(table.clone()),
                ..Src::default()
            }),
            (Some(name), None) => self.model.sources.get(name).cloned().ok_or_else(|| {
                format!(
                    "join `{}` reads source {name}, which was not read",
                    join.alias
                )
            })?,
            (None, None) => {
                return Err(format!("join `{}` reads nothing that was read", join.alias))
            }
        };
        let Some(table) = src.table.clone() else {
            return Err(format!("the table of join `{}` is unknown", join.alias));
        };
        if let Some(u) = src.unknown.first() {
            return Err(format!(
                "join `{}` reads source {}: {u}",
                join.alias, src.name
            ));
        }
        if !src.filters.is_empty() {
            return Err(format!(
                "join `{}` reads a source with `where:` filters; where Malloy applies them is not modelled",
                join.alias
            ));
        }
        self.validate_renames(&src)?;
        let scope = Scope {
            src: src.clone(),
            alias: alias.clone(),
        };
        self.state.insert(alias.clone(), JoinState::InProgress);
        self.scopes.insert(alias.clone(), scope.clone());
        let on = match &join.cond {
            JoinCond::With(tokens) => {
                let fk =
                    Parser::whole(tokens).map_err(|e| format!("join `{}`: {e}", join.alias))?;
                let fk = self.expr(parent, &fk, depth + 1)?;
                let Some(pk) = src.primary_key.clone() else {
                    return Err(format!(
                        "join `{}` uses `with`, but the joined source states no primary_key",
                        join.alias
                    ));
                };
                let pk_ir = self.path(&scope, std::slice::from_ref(&pk), depth + 1)?;
                self.keys.entry(table.clone()).or_default().push(pk.clone());
                Ir::Bin("=".into(), Box::new(fk), Box::new(pk_ir))
            }
            JoinCond::On(tokens) => {
                let cond =
                    Parser::whole(tokens).map_err(|e| format!("join `{}`: {e}", join.alias))?;
                self.expr(parent, &cond, depth + 1)?
            }
            // a cross join without a condition pairs every row with every row
            JoinCond::None if join.kind == "cross" => Ir::Lit("TRUE".into(), Some("BOOL".into())),
            JoinCond::None => {
                return Err(format!(
                    "join `{}` has no `with` or `on` condition",
                    join.alias
                ))
            }
        };
        if on.has_agg() {
            return Err(format!(
                "join `{}` has an aggregate in its condition",
                join.alias
            ));
        }
        if join.kind == "one" {
            self.assumptions.insert(format!(
                "join_one `{}` matches at most one row of {table} per row, as Malloy assumes",
                join.alias
            ));
        }
        self.tables.insert(table.clone());
        self.links.insert(
            alias.clone(),
            JoinLink {
                parent: parent.alias.clone(),
                kind: join.kind.clone(),
                on: on.clone(),
            },
        );
        self.joins.push(JoinUse {
            alias: alias.clone(),
            table,
            on: on.sql(),
        });
        self.state.insert(alias, JoinState::Done);
        Ok(scope)
    }

    /// The scope a join path (`a.b`) leads to, when every name on it is a join.
    fn join_path(
        &mut self,
        scope: &Scope,
        path: &[String],
        depth: usize,
    ) -> PResult<Option<Scope>> {
        let mut at = scope.clone();
        for name in path {
            let Some(join) = at.src.joins.get(name).cloned() else {
                return Ok(None);
            };
            at = self.join(&at, &join, depth + 1)?;
        }
        Ok(Some(at))
    }

    /// The scope whose field the last name of `path` is (joins along the way followed).
    fn owner(&mut self, scope: &Scope, path: &[String], depth: usize) -> PResult<Scope> {
        let mut at = scope.clone();
        for name in &path[..path.len().saturating_sub(1)] {
            let Some(join) = at.src.joins.get(name).cloned() else {
                break;
            };
            at = self.join(&at, &join, depth + 1)?;
        }
        Ok(at)
    }

    /// Whether a row of `from` determines the row of `alias`: the same alias, or one reached
    /// from it through `join_one`s only.
    fn determined_by(&self, from: &str, alias: &str) -> bool {
        let mut at = alias;
        loop {
            if at == from {
                return true;
            }
            match self.links.get(at) {
                Some(link) if link.kind == "one" => at = &link.parent,
                _ => return false,
            }
        }
    }

    /// The joins between `alias` and the run's source, nearest first.
    fn chain(&self, alias: &str) -> Vec<(String, JoinLink)> {
        let mut out = Vec::new();
        let mut at = alias.to_string();
        while let Some(link) = self.links.get(&at) {
            out.push((at.clone(), link.clone()));
            at = link.parent.clone();
            if out.len() > self.links.len() {
                break;
            }
        }
        out
    }

    fn describe_grain(&self, alias: &str) -> String {
        if alias == self.base.alias {
            format!("source {}", self.base.src.name)
        } else {
            format!("join `{alias}`")
        }
    }

    /// `sum`, `avg`, `count`, `min` or `max`, with Malloy's aggregate locality: the function
    /// form `sum(x)` and `source.sum(x)` at the grain of the source they are written in,
    /// `j.sum(x)` and `j.count()` at join `j`'s grain, `j.f.sum()` at the grain of `f`'s source.
    fn aggregate(
        &mut self,
        scope: &Scope,
        func: AggFn,
        arg: Option<&MExpr>,
        distinct: bool,
        receiver: &[String],
        depth: usize,
    ) -> PResult<Ir> {
        let mut distinct = distinct;
        let name = func.sql().to_ascii_lowercase();
        let own = receiver.len() == 1
            && (receiver[0] == scope.src.name || receiver[0].eq_ignore_ascii_case("source"))
            && !scope.src.joins.contains_key(&receiver[0]);
        // (grain, value, whether the locality is written, whether it is the `f.sum()` form)
        let (grain, value, explicit, field_form) = if receiver.is_empty() || own {
            let value = match arg {
                Some(a) => Some(self.expr(scope, a, depth + 1)?),
                None => None,
            };
            (scope.clone(), value, own, false)
        } else if let Some(at) = self.join_path(scope, receiver, depth)? {
            match arg {
                Some(a) => (at, Some(self.expr(scope, a, depth + 1)?), true, false),
                None if func == AggFn::Count => (at, None, true, false),
                None => {
                    return Err(format!(
                        "`{}.{name}()` names a join, not a field: write `{}.{name}(expression)`",
                        receiver.join("."),
                        receiver.join(".")
                    ))
                }
            }
        } else {
            if arg.is_some() {
                return Err(format!(
                    "`{}.{name}(...)`: `{}` is neither a join nor the source",
                    receiver.join("."),
                    receiver[0]
                ));
            }
            if func == AggFn::Count {
                // `field.count()` counts the field's distinct values
                distinct = true;
            }
            let owner = self.owner(scope, receiver, depth)?;
            (
                owner,
                Some(self.path(scope, receiver, depth + 1)?),
                true,
                true,
            )
        };
        if value.as_ref().is_some_and(Ir::has_agg) {
            return Err("an aggregate inside an aggregate".into());
        }
        let sensitive =
            matches!(func, AggFn::Sum | AggFn::Avg) || (func == AggFn::Count && !distinct);
        let mut grain_alias = grain.alias.clone();
        if sensitive {
            let mut aliases = BTreeSet::new();
            if let Some(v) = &value {
                v.aliases(&mut aliases);
            }
            // `f.sum()` of a dimension that reads a single join aggregates over that join
            if field_form && receiver.len() == 1 && aliases.len() == 1 {
                let only = aliases.iter().next().expect("one alias").clone();
                if only != grain_alias && self.links.contains_key(&only) {
                    grain_alias = only;
                }
            }
            for a in &aliases {
                if self.determined_by(&grain_alias, a) {
                    continue;
                }
                let crossing = self
                    .chain(a)
                    .into_iter()
                    .find(|(_, link)| link.kind != "one")
                    .map(|(j, link)| (j, link.kind));
                return Err(match crossing {
                    Some((j, kind)) if !explicit || grain_alias == self.base.alias => format!(
                        "cannot compute `{name}` across `join_{kind}` relationship `{j}`; use `{j}.<field>.{name}()` or `{j}.{name}(...)`"
                    ),
                    _ => format!(
                        "`{name}` at the grain of {} reads {}, which one row of it does not determine",
                        self.describe_grain(&grain_alias),
                        self.describe_grain(a)
                    ),
                });
            }
        }
        Ok(Ir::Agg {
            func,
            distinct,
            arg: value.map(Box::new),
            filter: None,
            grain: sensitive.then_some(Grain {
                alias: grain_alias,
                key: None,
            }),
        })
    }

    /// Whether the joins of the run leave each row of `alias` once: no join repeats the
    /// source's rows, or every join that fans out lies on the `join_many` path to `alias`.
    fn rows_once(&self, alias: &str) -> bool {
        let fanning: BTreeSet<&str> = self
            .links
            .iter()
            .filter(|(_, l)| l.kind != "one")
            .map(|(a, _)| a.as_str())
            .collect();
        if alias == self.base.alias {
            return fanning.is_empty();
        }
        let chain = self.chain(alias);
        chain.iter().all(|(_, l)| l.kind == "many")
            && fanning.iter().all(|f| chain.iter().any(|(a, _)| a == f))
    }

    /// The primary key of the grain `alias`, compiled; `None` when the source declares none.
    fn grain_key(&mut self, alias: &str) -> PResult<Option<Ir>> {
        let scope = if alias == self.base.alias {
            self.base.clone()
        } else {
            match self.scopes.get(alias) {
                Some(s) => s.clone(),
                None => return Ok(None),
            }
        };
        let Some(pk) = scope.src.primary_key.clone() else {
            return Ok(None);
        };
        let before = self.joins.len();
        let key = self.path(&scope, std::slice::from_ref(&pk), 0)?;
        if self.joins.len() != before {
            return Err(format!(
                "the primary_key of {} reads a join",
                self.describe_grain(alias)
            ));
        }
        if let Some(table) = &scope.src.table {
            let keys = self.keys.entry(table.clone()).or_default();
            if !keys.contains(&pk) {
                keys.push(pk);
            }
        }
        Ok(Some(key))
    }

    /// Once every join of the run is known: render each `sum`, `avg` and `count()` plainly when
    /// the joins leave its rows once, else in the keyed (symmetric) form on the primary key.
    fn settle(&mut self, ir: &mut Ir) -> PResult<()> {
        match ir {
            Ir::Agg {
                func,
                arg,
                filter,
                grain,
                ..
            } => {
                if let Some(f) = filter {
                    self.settle(f)?;
                }
                let Some(g) = grain.take() else {
                    return Ok(());
                };
                let name = func.sql().to_ascii_lowercase();
                if self.rows_once(&g.alias) {
                    if *func == AggFn::Count && g.alias != self.base.alias {
                        // count the joined rows that matched
                        match self.grain_key(&g.alias)? {
                            Some(k) => *arg = Some(Box::new(k)),
                            None => {
                                return Err(format!(
                                    "`{}.count()` needs a primary_key on the joined source to count its rows",
                                    g.alias
                                ))
                            }
                        }
                    }
                    return Ok(());
                }
                let fanning: Vec<String> = self
                    .links
                    .iter()
                    .filter(|(_, l)| l.kind != "one")
                    .map(|(a, l)| format!("join_{} `{a}`", l.kind))
                    .collect();
                let why = if fanning.is_empty() {
                    "the join repeats its rows".to_string()
                } else {
                    format!("{} repeats its rows", fanning.join(" and "))
                };
                let Some(key) = self.grain_key(&g.alias)? else {
                    let src = if g.alias == self.base.alias {
                        self.base.src.name.clone()
                    } else {
                        self.scopes
                            .get(&g.alias)
                            .map(|s| s.src.name.clone())
                            .unwrap_or_else(|| g.alias.clone())
                    };
                    return Err(format!(
                        "`{name}` at the grain of {}: {why}, and counting each row once needs a primary_key on {src}",
                        self.describe_grain(&g.alias)
                    ));
                };
                if arg
                    .as_ref()
                    .is_some_and(|a| a.ty().as_deref() == Some("BIGNUMERIC"))
                {
                    return Err(format!(
                        "`{name}` of a BIGNUMERIC value at the grain of {}: the keyed form keeps 9 decimal places",
                        self.describe_grain(&g.alias)
                    ));
                }
                self.symmetric = true;
                *grain = Some(Grain {
                    alias: g.alias,
                    key: Some(Box::new(key)),
                });
                Ok(())
            }
            Ir::Col { .. } | Ir::Lit(..) | Ir::Null => Ok(()),
            Ir::Neg(e) | Ir::Not(e) | Ir::IsNull(e, _) | Ir::Cast(e, _) => self.settle(e),
            Ir::Bin(_, a, b) | Ir::Like(a, b, _) => {
                self.settle(a)?;
                self.settle(b)
            }
            Ir::In(e, items, _) => {
                self.settle(e)?;
                items.iter_mut().try_for_each(|i| self.settle(i))
            }
            Ir::Func(_, args) => args.iter_mut().try_for_each(|a| self.settle(a)),
            Ir::Case(arms, e) => {
                for (a, b) in arms {
                    self.settle(a)?;
                    self.settle(b)?;
                }
                match e {
                    Some(e) => self.settle(e),
                    None => Ok(()),
                }
            }
            Ir::Time(t) => t.kids_mut().into_iter().try_for_each(|k| self.settle(k)),
        }
    }

    /// One pattern of `~` / `!~` applied to `l`.
    fn pattern(&mut self, scope: &Scope, l: &Ir, pat: &MPattern, depth: usize) -> PResult<Ir> {
        Ok(match pat {
            MPattern::Like(p) => {
                let r = self.expr(scope, p, depth + 1)?;
                Ir::Like(Box::new(l.clone()), Box::new(r), false)
            }
            MPattern::Regex(re) => Ir::Func(
                "REGEXP_CONTAINS".into(),
                vec![
                    l.clone(),
                    Ir::Lit(sql_raw_string(re), Some("STRING".into())),
                ],
            ),
            MPattern::Filter(text) => self.time_filter(l, text)?,
        })
    }

    /// A temporal filter literal `f'...'` applied to `l`.
    fn time_filter(&mut self, l: &Ir, text: &str) -> PResult<Ir> {
        use crate::malloy_time_filter::{compile, Domain, TCond};
        let domain = match l.ty().as_deref() {
            Some("DATE") => Domain::Date,
            Some("TIMESTAMP") => Domain::Timestamp,
            Some(other) => {
                return Err(format!(
                    "a filter literal (`f'...'`) on a {other} value is not compiled; only DATE and TIMESTAMP values are"
                ))
            }
            None => {
                return Err(
                    "a filter literal (`f'...'`) needs the matched value's type (DATE or TIMESTAMP); pass `--schema` or cast it".into(),
                )
            }
        };
        let ty = match domain {
            Domain::Date => "DATE",
            Domain::Timestamp => "TIMESTAMP",
        };
        let tz = self.non_utc_tz().map(str::to_string);
        let cond = compile(text, domain, tz.as_deref())?;
        let bound = |sql: String| Box::new(Ir::Lit(sql, Some(ty.into())));
        fn build(c: TCond, l: &Ir, bound: &dyn Fn(String) -> Box<Ir>) -> Ir {
            let cmp = |op: &str, b: String| Ir::Bin(op.into(), Box::new(l.clone()), bound(b));
            let fold = |op: &str, items: Vec<TCond>| {
                let mut iter = items.into_iter().map(|c| build(c, l, bound));
                let first = iter
                    .next()
                    .unwrap_or(Ir::Lit("TRUE".into(), Some("BOOL".into())));
                iter.fold(first, |acc, n| {
                    Ir::Bin(op.into(), Box::new(acc), Box::new(n))
                })
            };
            match c {
                TCond::Range(b, e) => {
                    Ir::Bin("AND".into(), Box::new(cmp(">=", b)), Box::new(cmp("<", e)))
                }
                TCond::Eq(b) => cmp("=", b),
                TCond::Lt(b) => cmp("<", b),
                TCond::Gt(b) => cmp(">", b),
                TCond::Ge(b) => cmp(">=", b),
                TCond::IsNull(negated) => Ir::IsNull(Box::new(l.clone()), negated),
                TCond::Const(v) => {
                    Ir::Lit(if v { "TRUE" } else { "FALSE" }.into(), Some("BOOL".into()))
                }
                TCond::And(items) => fold("AND", items),
                TCond::Or(items) => fold("OR", items),
            }
        }
        let out = build(cond, l, &bound);
        if out.sql().contains("CURRENT_") {
            self.assumptions.insert(
                "relative times in filter literals are computed from BigQuery's current time when the query runs, in the query timezone (UTC when none is set), with weeks starting on Sunday".into(),
            );
        }
        Ok(out)
    }

    /// Whether `v` is a DATE (`true`) or a TIMESTAMP (`false`) for `what`, or why it is refused.
    fn time_domain(&self, v: &Ir, what: &str) -> PResult<bool> {
        match v.ty().as_deref() {
            Some("DATE") => Ok(true),
            Some("TIMESTAMP") => Ok(false),
            Some(other) => Err(format!(
                "{what} of a value of type {other} is not compiled; only DATE and TIMESTAMP values are"
            )),
            None => Err(format!(
                "{what} needs the value's type (DATE or TIMESTAMP); pass `--schema` or cast it"
            )),
        }
    }

    /// The query timezone a timestamp is read in, for a timeframe operation.
    fn time_tz(&self, date: bool) -> Option<String> {
        if date {
            None
        } else {
            self.non_utc_tz().map(str::to_string)
        }
    }

    /// `v.unit`.
    fn truncate(&self, v: Ir, unit: TimeUnit) -> PResult<Ir> {
        let what = format!("time truncation (`.{}`)", unit.name());
        let date = self.time_domain(&v, &what)?;
        if date && !unit.is_date_unit() {
            return Err(format!(
                "{what} of a DATE value: Malloy truncates dates to day, week, month, quarter or year"
            ));
        }
        Ok(Ir::Time(Box::new(TimeIr::Shift {
            value: v,
            date,
            tz: self.time_tz(date),
            trunc: Some(unit),
            offset: None,
        })))
    }

    /// `v + n unit` (`add`) or `v - n unit`.
    fn offset(&self, v: Ir, add: bool, n: Ir, unit: TimeUnit) -> PResult<Ir> {
        let what = format!(
            "a time offset (`{} N {}s`)",
            if add { "+" } else { "-" },
            unit.name()
        );
        let date = self.time_domain(&v, &what)?;
        if date && !unit.is_date_unit() {
            return Err(format!(
                "{what} of a DATE value: Malloy offsets dates by days, weeks, months, quarters or years"
            ));
        }
        if n.ty().as_deref() != Some("INT64") {
            return Err(format!("{what}: the count must be a whole number (INT64)"));
        }
        let mut v = v;
        // an offset right after a truncation is written with it, in one civil computation
        if let Ir::Time(t) = &mut v {
            if let TimeIr::Shift {
                trunc: Some(_),
                offset: slot @ None,
                ..
            } = &mut **t
            {
                *slot = Some((add, n, unit));
                return Ok(v);
            }
        }
        Ok(Ir::Time(Box::new(TimeIr::Shift {
            value: v,
            date,
            tz: self.time_tz(date),
            trunc: None,
            offset: Some((add, n, unit)),
        })))
    }

    /// `unit(v)`.
    fn extract(&self, v: Ir, unit: ExtractUnit) -> PResult<Ir> {
        let what = format!("`{}()`", unit.name());
        let date = self.time_domain(&v, &what)?;
        if let ExtractUnit::Unit(u) = unit {
            if date && !u.is_date_unit() {
                return Err(format!(
                    "{what} of a DATE value: a date has no {}",
                    u.name()
                ));
            }
        }
        Ok(Ir::Time(Box::new(TimeIr::Extract {
            value: v,
            unit,
            date,
            tz: self.time_tz(date),
        })))
    }

    /// `units(l to r)`.
    fn measure(&self, l: Ir, r: Ir, unit: ExtractUnit) -> PResult<Ir> {
        let ExtractUnit::Unit(u) = unit else {
            return Err(format!(
                "`{}()` of a range: Malloy measures intervals in seconds, minutes, hours, days, weeks, months, quarters or years",
                unit.name()
            ));
        };
        let what = format!("measuring an interval in {}s", u.name());
        let ld = self.time_domain(&l, &what)?;
        let rd = self.time_domain(&r, &what)?;
        if ld != rd {
            return Err(format!(
                "{what} between a DATE and a TIMESTAMP value is not compiled; cast one side"
            ));
        }
        if u >= TimeUnit::Week && !ld {
            return Err(format!(
                "{what} between TIMESTAMP values: Malloy measures weeks, months, quarters and years between DATE values only"
            ));
        }
        Ok(Ir::Time(Box::new(TimeIr::Measure {
            left: l,
            right: r,
            unit: u,
            date: ld,
        })))
    }

    /// `l` within `[begin, end)`, both of `l`'s type, for `what`.
    fn within(&self, l: &Ir, begin: Ir, end: Ir, what: &str) -> PResult<Ir> {
        let ld = self.time_domain(l, what)?;
        let bd = self.time_domain(&begin, what)?;
        if ld != bd {
            let name = |d: bool| if d { "DATE" } else { "TIMESTAMP" };
            return Err(format!(
                "{what}: a {} range applied to a {} value is not compiled; cast one side",
                name(bd),
                name(ld)
            ));
        }
        Ok(Ir::Bin(
            "AND".into(),
            Box::new(Ir::Bin(">=".into(), Box::new(l.clone()), Box::new(begin))),
            Box::new(Ir::Bin("<".into(), Box::new(l.clone()), Box::new(end))),
        ))
    }

    /// A partial comparison of `?` applied to `l`.
    fn partial(&mut self, scope: &Scope, l: &Ir, p: &Partial, depth: usize) -> PResult<Ir> {
        if depth > MAX_DEPTH * 4 {
            return Err("an expression nests too deeply".into());
        }
        Ok(match p {
            Partial::Cmp(op, MExpr::Null) => match op.as_str() {
                "=" => Ir::IsNull(Box::new(l.clone()), false),
                "!=" => Ir::IsNull(Box::new(l.clone()), true),
                _ => return Err(format!("`? {op} null` is not a comparison Malloy defines")),
            },
            Partial::Cmp(op, v) => {
                let r = self.expr(scope, v, depth + 1)?;
                Ir::Bin(op.clone(), Box::new(l.clone()), Box::new(r))
            }
            // only a value alone on the right of `?` reads a truncated time as a range (see
            // `MExpr::Apply`); inside alternations and picks it is compared as it is
            Partial::Value(v) => {
                return self.partial(scope, l, &Partial::Cmp("=".into(), v.clone()), depth)
            }
            Partial::For(start, duration) => {
                let MExpr::Duration(n, unit) = duration else {
                    return Err("`for` without a number and a unit".into());
                };
                let begin = self.expr(scope, start, depth + 1)?;
                let n = self.expr(scope, n, depth + 1)?;
                let end = self.offset(begin.clone(), true, n, *unit)?;
                self.within(l, begin, end, "`? ... for N units`")?
            }
            Partial::Match(pat, negated) => {
                let m = self.pattern(scope, l, pat, depth)?;
                match (m, negated) {
                    (Ir::Like(a, b, false), true) => Ir::Like(a, b, true),
                    (m, true) => Ir::Not(Box::new(m)),
                    (m, false) => m,
                }
            }
            Partial::And(items) | Partial::Or(items) => {
                let op = if matches!(p, Partial::And(_)) {
                    "AND"
                } else {
                    "OR"
                };
                // `? 'a' | 'b'` is `IN ('a', 'b')`
                if op == "OR"
                    && items.iter().all(|i| {
                        matches!(i, Partial::Cmp(o, v) if o == "=" && !matches!(v, MExpr::Null))
                            || matches!(i, Partial::Value(v) if !matches!(v, MExpr::Null))
                    })
                {
                    let mut values = Vec::new();
                    for i in items {
                        if let Partial::Cmp(_, v) | Partial::Value(v) = i {
                            values.push(self.expr(scope, v, depth + 1)?);
                        }
                    }
                    return Ok(Ir::In(Box::new(l.clone()), values, false));
                }
                let mut out: Option<Ir> = None;
                for i in items {
                    let next = self.partial(scope, l, i, depth + 1)?;
                    out = Some(match out {
                        Some(acc) => Ir::Bin(op.into(), Box::new(acc), Box::new(next)),
                        None => next,
                    });
                }
                out.ok_or("an empty partial comparison")?
            }
        })
    }

    fn expr(&mut self, scope: &Scope, e: &MExpr, depth: usize) -> PResult<Ir> {
        if depth > MAX_DEPTH {
            return Err("field references nest too deeply (or form a cycle)".into());
        }
        Ok(match e {
            MExpr::Path(p) => self.path(scope, p, depth)?,
            MExpr::Num(n) => {
                let ty = if n.contains(['.', 'e', 'E']) {
                    "FLOAT64"
                } else {
                    "INT64"
                };
                Ir::Lit(n.clone(), Some(ty.into()))
            }
            MExpr::Str(s) => Ir::Lit(sql_string(s), Some("STRING".into())),
            MExpr::DateLit(d) => Ir::Lit(format!("DATE {}", sql_string(d)), Some("DATE".into())),
            MExpr::TimestampLit { value, has_offset } => {
                if !has_offset {
                    if let Some(tz) = self.non_utc_tz() {
                        Ir::Lit(
                            format!("TIMESTAMP({}, {})", sql_string(value), sql_string(tz)),
                            Some("TIMESTAMP".into()),
                        )
                    } else {
                        Ir::Lit(
                            format!("TIMESTAMP {}", sql_string(value)),
                            Some("TIMESTAMP".into()),
                        )
                    }
                } else {
                    Ir::Lit(
                        format!("TIMESTAMP {}", sql_string(value)),
                        Some("TIMESTAMP".into()),
                    )
                }
            }
            MExpr::Bool(b) => Ir::Lit(
                if *b { "TRUE" } else { "FALSE" }.into(),
                Some("BOOL".into()),
            ),
            MExpr::Null => Ir::Null,
            MExpr::Neg(x) => Ir::Neg(Box::new(self.expr(scope, x, depth + 1)?)),
            MExpr::Not(x) => Ir::Not(Box::new(self.expr(scope, x, depth + 1)?)),
            MExpr::Bin(op, a, b) => {
                if (op == "=" || op == "!=")
                    && (matches!(**a, MExpr::Null) || matches!(**b, MExpr::Null))
                {
                    return Err("a comparison with `null` (write `is null`) is not compiled".into());
                }
                if let (MExpr::Duration(n, unit), "+" | "-") = (&**b, op.as_str()) {
                    let l = self.expr(scope, a, depth + 1)?;
                    let n = self.expr(scope, n, depth + 1)?;
                    return self.offset(l, op == "+", n, *unit);
                }
                let l = self.expr(scope, a, depth + 1)?;
                let r = self.expr(scope, b, depth + 1)?;
                if op == "/" {
                    self.assumptions.insert(
                        "division is compiled as BigQuery `/`, which fails on a zero divisor"
                            .into(),
                    );
                }
                Ir::Bin(op.clone(), Box::new(l), Box::new(r))
            }
            MExpr::In(lhs, items, negated) => {
                if matches!(**lhs, MExpr::Null) || items.iter().any(|i| matches!(i, MExpr::Null)) {
                    return Err("a comparison with `null` (write `is null`) is not compiled".into());
                }
                let l = self.expr(scope, lhs, depth + 1)?;
                let mut compiled = Vec::with_capacity(items.len());
                for item in items {
                    compiled.push(self.expr(scope, item, depth + 1)?);
                }
                Ir::In(Box::new(l), compiled, *negated)
            }
            MExpr::Match {
                expr: lhs,
                patterns,
                negated,
            } => {
                let l = self.expr(scope, lhs, depth + 1)?;
                let mut atoms = Vec::with_capacity(patterns.len());
                for pat in patterns {
                    atoms.push(self.pattern(scope, &l, pat, depth)?);
                }
                let mut iter = atoms.into_iter();
                let mut combined = iter.next().ok_or("a match without a pattern")?;
                for next in iter {
                    combined = Ir::Bin("OR".into(), Box::new(combined), Box::new(next));
                }
                if *negated {
                    match combined {
                        Ir::Like(a, b, false) => Ir::Like(a, b, true),
                        other => Ir::Not(Box::new(other)),
                    }
                } else {
                    combined
                }
            }
            MExpr::Apply(lhs, partial) => {
                let l = self.expr(scope, lhs, depth + 1)?;
                // `x ? y.month`: within that month (Malloy reads a truncated time alone on the
                // right of `?` as the range of its timeframe)
                if let Partial::Value(v) = &**partial {
                    if !matches!(v, MExpr::Null) {
                        let r = self.expr(scope, v, depth + 1)?;
                        let Some(unit) = r.granular() else {
                            return Ok(Ir::Bin("=".into(), Box::new(l), Box::new(r)));
                        };
                        let end = self.offset(
                            r.clone(),
                            true,
                            Ir::Lit("1".into(), Some("INT64".into())),
                            unit,
                        )?;
                        return self.within(&l, r, end, "`? x.unit` (a truncated time as a range)");
                    }
                }
                self.partial(scope, &l, partial, depth + 1)?
            }
            MExpr::ApplyPick(input, arms, otherwise) => {
                let l = self.expr(scope, input, depth + 1)?;
                let mut out = Vec::new();
                for (value, cond) in arms {
                    let c = self.partial(scope, &l, cond, depth + 1)?;
                    let v = self.expr(scope, value, depth + 1)?;
                    out.push((c, v));
                }
                // without `else`, a value no arm picks stays itself
                let e = match otherwise {
                    Some(e) => self.expr(scope, e, depth + 1)?,
                    None => {
                        let kept = l.ty();
                        let picked = out.iter().find_map(|(_, v)| v.ty());
                        if let (Some(kept), Some(picked)) = (kept, picked) {
                            if kept != picked {
                                return Err(format!(
                                    "an applied `pick` without `else` keeps unmatched {kept} values, but picks {picked} values; add `else`"
                                ));
                            }
                        }
                        l
                    }
                };
                Ir::Case(out, Some(Box::new(e)))
            }
            MExpr::Now => {
                self.assumptions.insert(
                    "`now` is compiled as BigQuery `CURRENT_TIMESTAMP()`: the time the query runs, so results change with it"
                        .into(),
                );
                Ir::Func("CURRENT_TIMESTAMP".into(), Vec::new())
            }
            MExpr::IsNull(x, negated) => {
                Ir::IsNull(Box::new(self.expr(scope, x, depth + 1)?), *negated)
            }
            MExpr::Agg {
                func,
                arg,
                distinct,
                receiver,
            } => self.aggregate(scope, *func, arg.as_deref(), *distinct, receiver, depth)?,
            MExpr::Filtered(inner, conditions) => {
                let mut ir = self.expr(scope, inner, depth + 1)?;
                if !ir.has_agg() {
                    return Err("a filter on an expression that is not an aggregate".into());
                }
                for c in conditions {
                    let cond = self.expr(scope, c, depth + 1)?;
                    if cond.has_agg() {
                        return Err("an aggregate inside an aggregate's filter".into());
                    }
                    ir.filter_aggregates(&cond);
                }
                ir
            }
            MExpr::Call(name, args) => {
                let mut out = Vec::new();
                for a in args {
                    out.push(self.expr(scope, a, depth + 1)?);
                }
                Ir::Func(name.clone(), out)
            }
            MExpr::Pick(arms, otherwise) => {
                let mut out = Vec::new();
                for (value, cond) in arms {
                    let c = self.expr(scope, cond, depth + 1)?;
                    let v = self.expr(scope, value, depth + 1)?;
                    out.push((c, v));
                }
                let e = match otherwise {
                    Some(e) => Some(Box::new(self.expr(scope, e, depth + 1)?)),
                    None => None,
                };
                Ir::Case(out, e)
            }
            MExpr::Cast(x, ty) => {
                let inner = self.expr(scope, x, depth + 1)?;
                if let Some(tz) = self.non_utc_tz().map(str::to_string) {
                    match ty.as_str() {
                        "DATE" => match inner.ty().as_deref() {
                            Some("TIMESTAMP") => {
                                return Ok(Ir::Func(
                                    "DATE".into(),
                                    vec![inner, Ir::Lit(sql_string(&tz), Some("STRING".into()))],
                                ));
                            }
                            Some("DATE" | "DATETIME" | "STRING") => {}
                            _ => {
                                return Err(
                                    "a cast to `date` with a non-UTC `timezone:` requires a known column type (pass `--schema`)"
                                        .into(),
                                );
                            }
                        },
                        "TIMESTAMP" => match inner.ty().as_deref() {
                            Some("TIMESTAMP") => {}
                            Some("DATE" | "DATETIME" | "STRING") => {
                                return Ok(Ir::Func(
                                    "TIMESTAMP".into(),
                                    vec![inner, Ir::Lit(sql_string(&tz), Some("STRING".into()))],
                                ));
                            }
                            _ => {
                                return Err(
                                    "a cast to `timestamp` with a non-UTC `timezone:` requires a known column type (pass `--schema`)"
                                        .into(),
                                );
                            }
                        },
                        _ => {}
                    }
                }
                Ir::Cast(Box::new(inner), ty.clone())
            }
            MExpr::Trunc(x, unit) => {
                let v = self.expr(scope, x, depth + 1)?;
                self.truncate(v, *unit)?
            }
            MExpr::Extract(unit, x) => {
                let v = self.expr(scope, x, depth + 1)?;
                self.extract(v, *unit)?
            }
            MExpr::Measure(unit, a, b) => {
                let l = self.expr(scope, a, depth + 1)?;
                let r = self.expr(scope, b, depth + 1)?;
                self.measure(l, r, *unit)?
            }
            MExpr::Duration(..) => {
                return Err(
                    "a duration (`N days`) is only compiled after `+` or `-` on a DATE or TIMESTAMP value, or after `for`"
                        .into(),
                )
            }
        })
    }
}

/// One compiled output.
struct Output {
    name: String,
    kind: ColumnKind,
    ir: Option<Ir>,
}

/// A compiled run, ready to render.
struct CompiledRun {
    table: String,
    base_alias: String,
    outputs: Vec<(String, ColumnKind, Ir)>,
    joins: Vec<JoinUse>,
    filters: Vec<Ir>,
    having: Vec<Ir>,
    order_by: Vec<(String, bool)>,
    limit: Option<String>,
}

impl CompiledRun {
    /// Whether rendering only `columns` of this run keeps its rows.
    fn can_drop_columns(&self, columns: &[String]) -> bool {
        let has = |name: &str| columns.iter().any(|c| c.eq_ignore_ascii_case(name));
        (self.limit.is_none() || self.order_by.iter().all(|(n, _)| has(n)))
            && self
                .outputs
                .iter()
                .any(|(n, kind, _)| *kind == ColumnKind::Dimension || has(n))
    }

    /// The run's SQL; with `layout`, every column of the layout in its order (a NULL of the
    /// given type for one the run lacks); without, its own columns.
    fn sql(&self, layout: Option<&[(String, Option<String>)]>, ordered: bool) -> String {
        let mut items: Vec<String> = Vec::new();
        match layout {
            Some(columns) => {
                for (name, ty) in columns {
                    match self
                        .outputs
                        .iter()
                        .find(|(n, _, _)| n.eq_ignore_ascii_case(name))
                    {
                        Some((_, _, ir)) => items.push(format!("{} AS {}", ir.sql(), quote(name))),
                        None => items.push(match ty {
                            Some(t) => format!("CAST(NULL AS {t}) AS {}", quote(name)),
                            None => format!("NULL AS {}", quote(name)),
                        }),
                    }
                }
            }
            None => {
                for (name, _, ir) in &self.outputs {
                    items.push(format!("{} AS {}", ir.sql(), quote(name)));
                }
            }
        }
        let mut sql = format!(
            "SELECT\n  {}\nFROM {} AS {}",
            items.join(",\n  "),
            quote_table(&self.table),
            quote(&self.base_alias)
        );
        for j in &self.joins {
            sql.push_str(&format!(
                "\nLEFT JOIN {} AS {} ON {}",
                quote_table(&j.table),
                quote(&j.alias),
                j.on
            ));
        }
        if !self.filters.is_empty() {
            sql.push_str(&format!("\nWHERE {}", and_all(&self.filters)));
        }
        let groups: Vec<String> = self
            .outputs
            .iter()
            .filter(|(_, k, _)| *k == ColumnKind::Dimension)
            .map(|(_, _, ir)| ir.sql())
            .collect();
        if !groups.is_empty() {
            sql.push_str(&format!("\nGROUP BY {}", groups.join(", ")));
        }
        if !self.having.is_empty() {
            sql.push_str(&format!("\nHAVING {}", and_all(&self.having)));
        }
        if ordered || self.limit.is_some() {
            if !self.order_by.is_empty() {
                let items: Vec<String> = self
                    .order_by
                    .iter()
                    .map(|(n, desc)| format!("{}{}", quote(n), if *desc { " DESC" } else { "" }))
                    .collect();
                sql.push_str(&format!("\nORDER BY {}", items.join(", ")));
            }
            if let Some(l) = &self.limit {
                sql.push_str(&format!("\nLIMIT {l}"));
            }
        }
        sql
    }
}

fn and_all(items: &[Ir]) -> String {
    if items.len() == 1 {
        return items[0].sql();
    }
    items
        .iter()
        .map(|i| {
            if i.is_simple() {
                i.sql()
            } else {
                format!("({})", i.sql())
            }
        })
        .collect::<Vec<_>>()
        .join(" AND ")
}

const UNSUPPORTED_PROPERTIES: [&str; 12] = [
    "nest",
    "calculate",
    "select",
    "project",
    "index",
    "sample",
    "extend",
    "declare",
    "partition_by",
    "drill",
    "join_one",
    "join_many",
];

struct RunOutcome {
    report: RunReport,
    compiled: Option<CompiledRun>,
    assumptions: BTreeSet<String>,
    keys: BTreeMap<String, Vec<String>>,
    tables: BTreeSet<String>,
}

enum RunQuery {
    Inline(Vec<Tok>),
    View(String),
}

struct RunTarget {
    source: String,
    extend: Option<Vec<Tok>>,
    query: RunQuery,
}

fn render_malloy_tokens(tokens: &[Tok]) -> String {
    tokens
        .iter()
        .map(|t| match t.kind {
            // Malloy's lexer reads only these escapes, so this is not a SQL literal.
            K::Str => format!(
                "'{}'",
                t.text
                    .replace('\\', "\\\\")
                    .replace('\'', "\\'")
                    .replace('\n', "\\n")
                    .replace('\r', "\\r")
                    .replace('\t', "\\t")
            ),
            K::Quoted => format!("`{}`", t.text.replace('`', "")),
            K::Word | K::Num | K::Punct | K::At => t.text.clone(),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn extend_src(base: &Src, ext_tokens: &[Tok]) -> Src {
    let mut src = base.clone();
    let mut pending_renames: Vec<(String, String)> = Vec::new();
    let mut pending_fields: Vec<(String, String, String)> = Vec::new();
    let mut pending_joins: Vec<JoinDef> = Vec::new();
    let mut own_names: BTreeSet<String> = BTreeSet::new();
    for (keyword, body) in split_properties(ext_tokens) {
        match keyword.as_str() {
            "dimension" | "measure" => {
                for item in split_items(&body) {
                    let (name, rest) = named(&item);
                    match name {
                        Some(n) if !rest.is_empty() => {
                            own_names.insert(n.to_ascii_lowercase());
                            pending_fields.push((
                                n.to_ascii_lowercase(),
                                keyword.clone(),
                                render_malloy_tokens(rest),
                            ));
                        }
                        _ => src.unknown.push(format!(
                            "an unnamed or malformed `{keyword}:` entry in inline extend"
                        )),
                    }
                }
            }
            "join_one" | "join_many" | "join_cross" => {
                for item in split_items(&body) {
                    match read_join(&keyword, &item) {
                        Some(j) => {
                            own_names.insert(j.alias.to_ascii_lowercase());
                            pending_joins.push(j);
                        }
                        None => src
                            .unknown
                            .push(format!("a `{keyword}:` in inline extend could not be read")),
                    }
                }
            }
            "where" => {
                for item in split_items(&body) {
                    if !item.is_empty() {
                        src.filters.push(render_malloy_tokens(&item));
                    }
                }
            }
            "primary_key" => match body.as_slice() {
                [k] if k.word() => src.primary_key = Some(k.text.clone()),
                _ => src
                    .unknown
                    .push("`primary_key:` in inline extend could not be read".into()),
            },
            "timezone" => match body.as_slice() {
                [s] if s.kind == K::Str && is_valid_timezone(&s.text) => {
                    src.timezone = Some(s.text.clone());
                }
                _ => src.unknown.push(
                    "`timezone:` in inline extend expects a single timezone name string".into(),
                ),
            },
            "view" | "query" => {
                let d = depths(&body).unwrap_or_else(|| vec![0; body.len()]);
                let marks: Vec<usize> = (0..body.len())
                    .filter(|&i| d[i] == 0 && starts_malloy_field(&body, i))
                    .collect();
                for (n, &m) in marks.iter().enumerate() {
                    let stop = marks.get(n + 1).copied().unwrap_or(body.len());
                    src.views
                        .insert(body[m].text.clone(), body[(m + 2).min(stop)..stop].to_vec());
                }
            }
            "rename" => {
                let (pairs, errors) = parse_renames(&body);
                pending_renames.extend(pairs);
                for error in errors {
                    if !src.unknown.contains(&error) {
                        src.unknown.push(error);
                    }
                }
            }
            "accept" | "except" => {
                let reason = format!("`{keyword}:` is not applied by the serving compiler");
                if !src.unknown.contains(&reason) {
                    src.unknown.push(reason);
                }
            }
            "" => src
                .unknown
                .push("part of the inline extend is not a `property:` this compiler reads".into()),
            other => src
                .unknown
                .push(if UNSUPPORTED_PROPERTIES.contains(&other) {
                    format!("`{other}:` in inline extend is not compiled")
                } else {
                    format!(
                        "`{other}:` in inline extend is not a source property this compiler reads"
                    )
                }),
        }
    }
    apply_renames(&mut src, &pending_renames, &own_names);
    for (key, kind, expr) in pending_fields {
        src.fields.insert(key.clone(), (kind, expr));
        src.renames.remove(&key);
        src.renamed_away.remove(&key);
    }
    for j in pending_joins {
        let key = j.alias.to_ascii_lowercase();
        remove_join_ci(&mut src.joins, &key);
        src.joins.insert(j.alias.clone(), j);
        src.renames.remove(&key);
        src.renamed_away.remove(&key);
    }
    src
}

/// The source name, optional inline `extend { ... }` body, and query stage of a run:
/// `src -> { ... }`, `src -> view`, `src extend { ... } -> { ... }`, `src extend { ... } -> view`,
/// or `named_query`.
fn run_target(
    model: &Model,
    tokens: &[Tok],
    hops: usize,
) -> Result<RunTarget, (Option<String>, String)> {
    if tokens.is_empty() {
        return Err((None, "an empty run".into()));
    }
    if tokens.len() == 1 && tokens[0].word() {
        let name = &tokens[0].text;
        if let Some(q) = model.queries.get(name) {
            if hops > 4 {
                return Err((None, "named queries refer to each other too deeply".into()));
            }
            return run_target(model, q, hops + 1);
        }
        return Err((
            None,
            format!("`{name}` is not a named query that was read (a source alone is not a query)"),
        ));
    }
    if !tokens[0].word() {
        return Err((
            None,
            "a run whose source this reader does not recognise".into(),
        ));
    }
    let source = tokens[0].text.clone();
    let (extend, after_source) = if tokens.get(1).is_some_and(|t| t.word_is("extend")) {
        if !tokens.get(2).is_some_and(|t| t.is("{")) {
            return Err((
                Some(source),
                "a run over an extended or inline source is not compiled".into(),
            ));
        }
        let Some(close) = closing(tokens, 2) else {
            return Err((
                Some(source),
                "an inline `extend { ... }` block never closes".into(),
            ));
        };
        (Some(tokens[3..close].to_vec()), close + 1)
    } else {
        (None, 1)
    };
    if !tokens.get(after_source).is_some_and(|t| t.is("->")) {
        return Err((
            Some(source),
            "a run over an extended or inline source is not compiled".into(),
        ));
    }
    let depth = depths(tokens).unwrap_or_else(|| vec![0; tokens.len()]);
    let arrows = (after_source..tokens.len())
        .filter(|&i| depth[i] == 0 && tokens[i].is("->"))
        .count();
    if arrows > 1 {
        return Err((
            Some(source),
            "a multi-stage pipeline (`->` more than once) is not compiled".into(),
        ));
    }
    let rest = &tokens[after_source + 1..];
    if rest
        .iter()
        .enumerate()
        .any(|(i, t)| depth[i + after_source + 1] == 0 && t.is("+"))
    {
        return Err((
            Some(source),
            "a refined view (`view + { ... }`) is not compiled".into(),
        ));
    }
    if rest.len() == 1 && rest[0].word() {
        return Ok(RunTarget {
            source,
            extend,
            query: RunQuery::View(rest[0].text.clone()),
        });
    }
    if rest.first().is_some_and(|t| t.is("{")) && closing(rest, 0) == Some(rest.len() - 1) {
        return Ok(RunTarget {
            source,
            extend,
            query: RunQuery::Inline(rest[1..rest.len() - 1].to_vec()),
        });
    }
    Err((
        Some(source),
        "a run in a form this compiler does not read".into(),
    ))
}

/// The output name of an unnamed `group_by:` / `aggregate:` entry: the field of a reference
/// (`a.b` is `b`), also under a truncation (`group_by: x.month` is `x`, as in Malloy).
fn reference_name(e: &MExpr) -> Option<String> {
    match e {
        MExpr::Path(p) => p.last().cloned(),
        MExpr::Trunc(inner, _) => match &**inner {
            MExpr::Path(p) => p.last().cloned(),
            _ => None,
        },
        _ => None,
    }
}

fn compile_run(
    model: &Model,
    catalog: &Catalog<'_>,
    index: usize,
    line: usize,
    tokens: &[Tok],
) -> RunOutcome {
    compile_run_with(model, catalog, index, line, tokens, None)
}

/// [`compile_run`], for a measure `cube-plan` reads from the base tables: `cube` holds that
/// output's structured filters, and turns on the checks a cube spec needs.
fn compile_run_with(
    model: &Model,
    catalog: &Catalog<'_>,
    index: usize,
    line: usize,
    tokens: &[Tok],
    cube: Option<&[CubeFilter<'_>]>,
) -> RunOutcome {
    let mut report = RunReport {
        index,
        source: None,
        line,
        status: RunStatus::Unknown,
        reason: None,
        compiled_sql: None,
        output_columns: Vec::new(),
        outputs_complete: false,
        group_by: Vec::new(),
    };
    let fail = |mut report: RunReport, reason: String| RunOutcome {
        report: {
            report.reason = Some(reason);
            report
        },
        compiled: None,
        assumptions: BTreeSet::new(),
        keys: BTreeMap::new(),
        tables: BTreeSet::new(),
    };
    let target = match run_target(model, tokens, 0) {
        Ok(found) => found,
        Err((source, reason)) => {
            report.source = source;
            return fail(report, reason);
        }
    };
    let source = target.source;
    report.source = Some(source.clone());
    let Some(base_src) = model.sources.get(&source) else {
        return fail(report, format!("source {source} was not read"));
    };
    let src = match &target.extend {
        Some(ext) => Rc::new(extend_src(base_src, ext)),
        None => base_src.clone(),
    };
    let body = match target.query {
        RunQuery::Inline(body) => body,
        RunQuery::View(name) => {
            let Some(view) = src.views.get(&name) else {
                return fail(report, format!("`{name}` is not a view of source {source}"));
            };
            match view.as_slice() {
                [open, inner @ .., close]
                    if open.is("{")
                        && close.is("}")
                        && closing(view, 0) == Some(view.len() - 1) =>
                {
                    inner.to_vec()
                }
                _ => {
                    return fail(
                        report,
                        format!("view `{name}` is not a single `{{ ... }}` stage"),
                    )
                }
            }
        }
    };
    let mut problems: Vec<String> = Vec::new();
    if src.table.is_none() {
        problems.push(format!("the table of source {source} is unknown"));
    }
    for u in &src.unknown {
        problems.push(format!("source {source}: {u}"));
    }
    let mut compiler = Compiler::new(model, catalog, src.clone());
    if let Err(err) = compiler.validate_renames(&src) {
        problems.push(err);
    }
    let properties = split_properties(&body);
    // Apply query-level `timezone:` before compiling filters and outputs, since it can appear
    // anywhere inside `{ ... }`.
    for (keyword, items_tokens) in &properties {
        if keyword == "timezone" {
            match items_tokens.as_slice() {
                [s] if s.kind == K::Str && is_valid_timezone(&s.text) => {
                    compiler.timezone = Some(s.text.clone());
                }
                _ => problems.push("`timezone:` expects a single timezone name string".into()),
            }
        }
    }
    if let Some(tz) = compiler.non_utc_tz().map(str::to_string) {
        compiler.assumptions.insert(format!(
            "query timezone `{tz}` is applied to supported date/timestamp literals, typed casts, filter literals and timestamp truncation, extraction and offsets by days or longer; other expressions are compiled without a BigQuery session timezone"
        ));
    }
    let base = compiler.base.clone();
    let mut outputs: Vec<Output> = Vec::new();
    let mut filters: Vec<Ir> = Vec::new();
    let mut having: Vec<Ir> = Vec::new();
    let mut order_by: Vec<(String, bool)> = Vec::new();
    let mut limit: Option<String> = None;
    let mut complete = true;
    for text in &src.filters {
        match lex(text)
            .map_err(|_| "a source filter could not be read".to_string())
            .and_then(|t| {
                let mut all = Vec::new();
                for item in split_items(&t) {
                    all.push(Parser::whole(&item)?);
                }
                Ok(all)
            }) {
            Ok(items) => {
                for item in items {
                    match compiler.expr(&base, &item, 0) {
                        Ok(ir) if ir.has_agg() => {
                            problems.push(format!("source {source} filters on an aggregate"))
                        }
                        Ok(ir) => filters.push(ir),
                        Err(e) => problems.push(format!("a filter of source {source}: {e}")),
                    }
                }
            }
            Err(e) => problems.push(format!("a filter of source {source}: {e}")),
        }
    }
    for (keyword, items_tokens) in properties {
        match keyword.as_str() {
            "timezone" => {}
            "group_by" | "aggregate" => {
                let kind = if keyword == "group_by" {
                    ColumnKind::Dimension
                } else {
                    ColumnKind::Measure
                };
                for item in split_items(&items_tokens) {
                    let (name, rest) = named(&item);
                    let parsed = Parser::whole(rest);
                    let name = match (name, &parsed) {
                        (Some(n), _) => n,
                        (None, Ok(e)) if reference_name(e).is_some() => {
                            reference_name(e).unwrap_or_default()
                        }
                        (None, Err(e)) => {
                            complete = false;
                            problems.push(format!("an entry of `{keyword}:`: {e}"));
                            continue;
                        }
                        (None, Ok(_)) => {
                            complete = false;
                            problems.push(format!(
                                "an unnamed expression in `{keyword}:` (Malloy needs `name is ...`)"
                            ));
                            continue;
                        }
                    };
                    let ir = match parsed.and_then(|p| compiler.expr(&base, &p, 0)) {
                        Ok(ir) => {
                            if kind == ColumnKind::Dimension && ir.has_agg() {
                                problems.push(format!("`{name}` in group_by: is a measure"));
                                None
                            } else if kind == ColumnKind::Measure && !ir.has_agg() {
                                problems
                                    .push(format!("`{name}` in aggregate: is not an aggregate"));
                                None
                            } else {
                                Some(ir)
                            }
                        }
                        Err(e) => {
                            problems.push(format!("`{name}`: {e}"));
                            None
                        }
                    };
                    outputs.push(Output { name, kind, ir });
                }
            }
            "where" | "having" => {
                for item in split_items(&items_tokens) {
                    match Parser::whole(&item).and_then(|p| compiler.expr(&base, &p, 0)) {
                        Ok(ir) if keyword == "where" && ir.has_agg() => problems.push(
                            "an aggregate in where: (Malloy filters aggregates with having:)"
                                .into(),
                        ),
                        Ok(ir) if keyword == "having" && !ir.has_agg() => problems.push(
                            "a having: condition without an aggregate is not compiled".into(),
                        ),
                        Ok(ir) if keyword == "where" => filters.push(ir),
                        Ok(ir) => having.push(ir),
                        Err(e) => problems.push(format!("{keyword}: {e}")),
                    }
                }
            }
            "limit" | "top" => match items_tokens.as_slice() {
                [n] if n.kind == K::Num && !n.text.contains(['.', 'e', 'E']) => {
                    limit = Some(n.text.clone())
                }
                _ => problems.push(format!("`{keyword}:` is not a whole number")),
            },
            "order_by" => {
                for item in split_items(&items_tokens) {
                    let (field, desc) = match item.as_slice() {
                        [f] => (f, false),
                        [f, d] if d.word_is("desc") => (f, true),
                        [f, a] if a.word_is("asc") => (f, false),
                        _ => {
                            problems.push("an order_by: entry this compiler does not read".into());
                            continue;
                        }
                    };
                    if field.kind == K::Num {
                        match field
                            .text
                            .parse::<usize>()
                            .ok()
                            .and_then(|n| outputs.get(n.wrapping_sub(1)))
                        {
                            Some(o) => order_by.push((o.name.clone(), desc)),
                            None => problems
                                .push("order_by: names a column number that does not exist".into()),
                        }
                    } else if field.word() {
                        order_by.push((field.text.clone(), desc));
                    } else {
                        problems.push("an order_by: entry this compiler does not read".into());
                    }
                }
            }
            "" => {
                complete = false;
                problems.push("part of the query is not a `property:` this compiler reads".into());
            }
            other => {
                complete = false;
                problems.push(if UNSUPPORTED_PROPERTIES.contains(&other) {
                    format!("`{other}:` is not compiled")
                } else {
                    format!("`{other}:` is not a query property this compiler reads")
                });
            }
        }
    }
    for (name, _) in &order_by {
        if !outputs.iter().any(|o| o.name.eq_ignore_ascii_case(name)) {
            problems.push(format!("order_by: `{name}` is not an output of the run"));
        }
    }
    if limit.is_some() && order_by.is_empty() {
        problems.push("limit without order_by: Malloy's default ordering is not modelled".into());
    }
    if let Some(extra) = cube {
        for f in extra {
            match compiler.path(&base, &f.path, 0) {
                Ok(ir) => filters.push(Ir::Lit((f.condition)(&ir.sql()), Some("BOOL".into()))),
                Err(e) => problems.push(format!("a filter of the output: {e}")),
            }
        }
        problems.extend(compiler.cube_problems(&outputs));
    }
    // Every join is known now: settle plain or keyed (symmetric) aggregate forms.
    for o in outputs.iter_mut() {
        if let Some(ir) = o.ir.as_mut() {
            if let Err(e) = compiler.settle(ir) {
                problems.push(format!("`{}`: {e}", o.name));
                o.ir = None;
            }
        }
    }
    for h in having.iter_mut() {
        if let Err(e) = compiler.settle(h) {
            problems.push(format!("having: {e}"));
        }
    }
    if compiler.symmetric {
        compiler.assumptions.insert(
            "aggregates over rows that joins repeat use Malloy's keyed (symmetric) form: each primary key is counted once, identified by its 64-bit FARM_FINGERPRINT, and summed values are rounded to 9 decimal places".into(),
        );
    }
    for (alias, link) in &compiler.links {
        if link.kind != "one" {
            compiler.assumptions.insert(format!(
                "join_{} `{alias}` repeats the rows it matches; aggregates count each row of their grain once, as Malloy does",
                link.kind
            ));
        }
    }
    if outputs.is_empty() && complete {
        problems.push("the run has no group_by: or aggregate: outputs".into());
    }
    let mut names = BTreeSet::new();
    for o in &outputs {
        if !names.insert(o.name.to_ascii_lowercase()) {
            problems.push(format!("two outputs are named `{}`", o.name));
        }
    }
    report.outputs_complete = complete;
    report.group_by = outputs
        .iter()
        .filter(|o| o.kind == ColumnKind::Dimension)
        .map(|o| o.name.clone())
        .collect();
    report.output_columns = outputs
        .iter()
        .map(|o| OutputColumn {
            name: o.name.clone(),
            column_type: o.ir.as_ref().and_then(Ir::ty),
            kind: o.kind,
            additivity: match o.kind {
                ColumnKind::Dimension => None,
                ColumnKind::Measure => Some(
                    o.ir.as_ref()
                        .map(Ir::additivity)
                        .unwrap_or(Additivity::Unknown),
                ),
            },
        })
        .collect();
    let assumptions = std::mem::take(&mut compiler.assumptions);
    let keys = std::mem::take(&mut compiler.keys);
    let tables = std::mem::take(&mut compiler.tables);
    if !problems.is_empty() {
        let mut seen = BTreeSet::new();
        problems.retain(|p| seen.insert(p.clone()));
        report.reason = Some(problems.join("; "));
        return RunOutcome {
            report,
            compiled: None,
            assumptions,
            keys,
            tables,
        };
    }
    let compiled = CompiledRun {
        table: src.table.clone().unwrap_or_default(),
        base_alias: base.alias.clone(),
        outputs: outputs
            .into_iter()
            .filter_map(|o| o.ir.map(|ir| (o.name, o.kind, ir)))
            .collect(),
        joins: std::mem::take(&mut compiler.joins),
        filters,
        having,
        order_by,
        limit,
    };
    report.compiled_sql = Some(compiled.sql(None, true));
    report.status = RunStatus::Compiled;
    RunOutcome {
        report,
        compiled: Some(compiled),
        assumptions,
        keys,
        tables,
    }
}

// ================================================================================ the report

fn lower_set<'a>(names: impl IntoIterator<Item = &'a String>) -> BTreeSet<String> {
    names.into_iter().map(|n| n.to_ascii_lowercase()).collect()
}

/// Check whether the file's runs can serve the target. Never fails: what cannot be read is
/// reported.
pub fn check_serving(input: &ServingInput<'_>) -> ServingReport {
    let model = build_model(input);
    let synthesized: Option<Pipeline>;
    let inline_sql_owned: Option<String> = input
        .target_sql
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            let trimmed = s.trim_end_matches(';').trim();
            kumosql_sql::scripts::analyse_script(s)
                .final_query_with_temps()
                .map(|q| kumosql_sql::to_sql(&kumosql_sql::Statement::Query(Box::new(q))))
                .unwrap_or_else(|| trimmed.to_string())
        });
    let inline_sql = inline_sql_owned.as_deref();
    let effective_pipeline: Option<&Pipeline> = match (input.pipeline, inline_sql) {
        (Some(p), Some(sql))
            if p.resolve(&input.target)
                .filter(|k| p.models.contains_key(k))
                .is_none() =>
        {
            let mut ep = p.clone();
            let target = kumosql_pipeline::Target::from_key(&input.target);
            let key = target.key();
            ep.models.insert(
                key,
                kumosql_pipeline::Model::new(target, kumosql_pipeline::ModelKind::Sql, sql),
            );
            if let Some(s) = input.schema {
                for (table, cols) in s.to_source_schema() {
                    ep.source_schema
                        .entry(table.clone())
                        .or_default()
                        .extend(cols);
                    let src_target = kumosql_pipeline::Target::from_key(&table);
                    let src_key = src_target.key();
                    if !ep.models.contains_key(&src_key) {
                        ep.sources.entry(src_key).or_insert(src_target);
                    }
                }
            }
            ep.invalidate();
            synthesized = Some(ep);
            synthesized.as_ref()
        }
        (Some(p), _) => Some(p),
        (None, Some(sql)) => {
            let schema = input.schema.map(SchemaFile::to_source_schema);
            synthesized = Some(Pipeline::from_queries(
                [(input.target.as_str(), sql)],
                schema,
            ));
            synthesized.as_ref()
        }
        (None, None) => None,
    };
    let catalog = Catalog {
        schema: input.schema,
        pipeline: effective_pipeline,
    };
    let mut unknown = model.unknown.clone();
    let mut assumptions: BTreeSet<String> = BTreeSet::new();
    let mut keys: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut tables: BTreeSet<String> = BTreeSet::new();
    let mut runs = Vec::new();
    let mut compiled: Vec<Option<CompiledRun>> = Vec::new();
    for (i, (line, tokens)) in model.runs.iter().enumerate() {
        let outcome = compile_run(&model, &catalog, i, *line, tokens);
        assumptions.extend(outcome.assumptions);
        for (t, k) in outcome.keys {
            keys.entry(t).or_default().extend(k);
        }
        tables.extend(outcome.tables);
        runs.push(outcome.report);
        compiled.push(outcome.compiled);
    }
    if runs.is_empty() {
        unknown.push(UnknownItem {
            what: input.run_file.0.clone(),
            reason: "the file has no run: statements".into(),
        });
    }

    // ---- the target
    let mut target_model: Option<String> = None;
    let mut target_sql: Option<String> = None;
    let mut target_columns: Option<Vec<String>> = None;
    let mut target_complete = true;
    if let Some(p) = effective_pipeline {
        match p
            .resolve(&input.target)
            .filter(|k| p.models.contains_key(k))
        {
            Some(key) => {
                let model_def = &p.models[&key];
                target_sql = Some(model_def.sql.clone()).filter(|s| !s.trim().is_empty());
                let cols = p.output_columns(&key);
                if cols.iter().any(|c| c == "*") {
                    target_complete = false;
                    unknown.push(UnknownItem {
                        what: format!("target {}", input.target),
                        reason: "some output columns of the target model are not known".into(),
                    });
                }
                let cols: Vec<String> = cols.into_iter().filter(|c| c != "*").collect();
                if !cols.is_empty() {
                    target_columns = Some(cols);
                }
                target_model = Some(key);
            }
            None => unknown.push(UnknownItem {
                what: format!("target {}", input.target),
                reason: "no model of the pipeline has this name".into(),
            }),
        }
    }
    let target_fields: Option<Vec<SchemaField>> = input.schema.and_then(|s| {
        s.fields(&input.target)
            .or_else(|| target_model.as_deref().and_then(|k| s.fields(k)))
            .map(<[SchemaField]>::to_vec)
    });
    if target_columns.is_none() {
        if let Some(fields) = &target_fields {
            target_columns = Some(fields.iter().map(|f| f.name.clone()).collect());
            target_complete = true;
        }
    }
    if target_columns.is_none() {
        unknown.push(UnknownItem {
            what: format!("target {}", input.target),
            reason: "its columns are unknown (no pipeline model and no schema entry)".into(),
        });
    }
    let target_type = |name: &str| -> Option<String> {
        target_fields
            .as_ref()?
            .iter()
            .find(|f| f.name.eq_ignore_ascii_case(name))?
            .field_type
            .as_deref()
            .map(normalize_type)
    };

    // ---- columns
    let mut per_column: Vec<ColumnSummary> = Vec::new();
    for run in &runs {
        for col in &run.output_columns {
            match per_column
                .iter_mut()
                .find(|c| c.name.eq_ignore_ascii_case(&col.name))
            {
                Some(c) => c.runs.push(run.index),
                None => per_column.push(ColumnSummary {
                    name: col.name.clone(),
                    kind: col.kind,
                    column_type: None,
                    target_type: None,
                    additivity: None,
                    runs: vec![run.index],
                    in_target: None,
                }),
            }
        }
    }
    let target_lower: Option<BTreeSet<String>> = target_columns.as_ref().map(lower_set);
    let mut type_mismatches = Vec::new();
    for c in &mut per_column {
        let mine: Vec<(usize, &OutputColumn)> = runs
            .iter()
            .flat_map(|r| r.output_columns.iter().map(move |o| (r.index, o)))
            .filter(|(_, o)| o.name.eq_ignore_ascii_case(&c.name))
            .collect();
        if mine.iter().any(|(_, o)| o.kind != c.kind) {
            unknown.push(UnknownItem {
                what: format!("column {}", c.name),
                reason: "a dimension in some runs and a measure in others".into(),
            });
        }
        let types: BTreeSet<Option<String>> =
            mine.iter().map(|(_, o)| o.column_type.clone()).collect();
        c.column_type = match types.len() {
            1 => types.into_iter().next().flatten(),
            _ => None,
        };
        if c.kind == ColumnKind::Measure {
            let adds: BTreeSet<_> = mine
                .iter()
                .map(|(_, o)| o.additivity.unwrap_or(Additivity::Unknown))
                .map(|a| a as u8)
                .collect();
            c.additivity = Some(if adds.len() == 1 {
                mine[0].1.additivity.unwrap_or(Additivity::Unknown)
            } else {
                Additivity::Unknown
            });
        }
        c.target_type = target_type(&c.name);
        if target_complete {
            c.in_target = target_lower
                .as_ref()
                .map(|t| t.contains(&c.name.to_ascii_lowercase()));
        }
        if let Some(target_t) = &c.target_type {
            let mut by_type: BTreeMap<String, Vec<usize>> = BTreeMap::new();
            for (i, o) in &mine {
                if let Some(t) = &o.column_type {
                    if t != target_t {
                        by_type.entry(t.clone()).or_default().push(*i);
                    }
                }
            }
            for (run_type, runs) in by_type {
                type_mismatches.push(TypeMismatch {
                    column: c.name.clone(),
                    run_type,
                    target_type: target_t.clone(),
                    runs,
                });
            }
        }
    }
    let runs_complete = !runs.is_empty() && runs.iter().all(|r| r.outputs_complete);
    let missing_in_target = match (&target_lower, target_complete) {
        (Some(t), true) => Some(
            per_column
                .iter()
                .filter(|c| !t.contains(&c.name.to_ascii_lowercase()))
                .map(|c| c.name.clone())
                .collect(),
        ),
        _ => None,
    };
    let produced: BTreeSet<String> = lower_set(per_column.iter().map(|c| &c.name));
    let missing_in_runs = match (&target_columns, runs_complete) {
        (Some(t), true) => Some(
            t.iter()
                .filter(|c| !produced.contains(&c.to_ascii_lowercase()))
                .cloned()
                .collect(),
        ),
        (Some(_), false) => {
            unknown.push(UnknownItem {
                what: "missing_in_runs".into(),
                reason: "part of a run was not read, so it may produce more columns".into(),
            });
            None
        }
        _ => None,
    };

    // ---- grain
    let mut union_keys: Vec<String> = Vec::new();
    for r in &runs {
        for k in &r.group_by {
            if !union_keys.iter().any(|u| u.eq_ignore_ascii_case(k)) {
                union_keys.push(k.clone());
            }
        }
    }
    let mut grain = GrainReport {
        runs: runs
            .iter()
            .map(|r| RunGrain {
                index: r.index,
                keys: r.group_by.clone(),
            })
            .collect(),
        union_keys: union_keys.clone(),
        target: None,
        target_status: "unknown".into(),
        target_reason: Some("no target SQL to read a grain from".into()),
    };
    if let (Some(p), Some(sql)) = (effective_pipeline, &target_sql) {
        let profile = profile_query(p, sql, &DeclaredGrains::new());
        grain.target_status = profile.grain.status.as_str().to_string();
        grain.target_reason = profile.grain.reason.clone();
        if profile.grain.known() {
            grain.target = Some(profile.grain.keys.clone());
        }
    }
    if grain.target.is_none() {
        if let Some(keys) = input.target_grain.as_ref().filter(|k| !k.is_empty()) {
            grain.target = Some(keys.clone());
            grain.target_status = "declared".into();
            grain.target_reason = None;
        }
    }

    // ---- layout
    let layout = layout_differences(
        &runs,
        &per_column,
        &grain,
        target_columns.as_deref(),
        target_complete,
    );

    // ---- stacked SQL
    let all_compiled = !compiled.is_empty() && compiled.iter().all(Option::is_some);
    let union_layout: Vec<(String, Option<String>)> = per_column
        .iter()
        .map(|c| (c.name.clone(), c.column_type.clone()))
        .collect();
    let stacked_sql = all_compiled.then(|| {
        compiled
            .iter()
            .flatten()
            .map(|r| format!("(\n{}\n)", r.sql(Some(&union_layout), false)))
            .collect::<Vec<_>>()
            .join("\nUNION ALL BY NAME\n")
    });
    if !all_compiled && !runs.is_empty() {
        unknown.push(UnknownItem {
            what: "stacked_sql".into(),
            reason: "not every run was compiled".into(),
        });
    }

    // ---- equivalence
    let equivalence = (input.options.equivalence || input.options.synthetic).then(|| {
        equivalence_report(
            input,
            effective_pipeline,
            &compiled,
            &per_column,
            target_columns.as_deref(),
            target_complete,
            target_sql.as_deref(),
            target_model.as_deref(),
            &catalog,
            &keys,
            &tables,
            &layout,
        )
    });

    let mut seen = BTreeSet::new();
    unknown.retain(|u| seen.insert((u.what.clone(), u.reason.clone())));
    ServingReport {
        target: input.target.clone(),
        target_model,
        runs,
        stacked_sql,
        columns: ColumnComparison {
            target_columns,
            missing_in_target,
            missing_in_runs,
            type_mismatches,
            per_column,
        },
        grain,
        layout,
        equivalence,
        assumptions: assumptions.into_iter().collect(),
        unknown,
    }
}

fn layout_differences(
    runs: &[RunReport],
    per_column: &[ColumnSummary],
    grain: &GrainReport,
    target_columns: Option<&[String]>,
    target_complete: bool,
) -> Vec<LayoutDifference> {
    let mut out = Vec::new();
    let key_sets: Vec<BTreeSet<String>> = runs.iter().map(|r| lower_set(&r.group_by)).collect();
    let union: BTreeSet<String> = lower_set(&grain.union_keys);
    let target_keys: Option<BTreeSet<String>> = grain.target.as_ref().map(lower_set);
    if runs.len() > 1 {
        let same_keys = key_sets.windows(2).all(|w| w[0] == w[1]);
        if !same_keys && target_keys.as_ref() == Some(&union) {
            out.push(LayoutDifference {
                kind: "stacked_vs_merged_rows".into(),
                detail: "the target has one row per combination of every run's keys, while the stacked runs give each run's rows at its own keys with the other key columns NULL".into(),
                columns: grain.union_keys.clone(),
            });
        } else if same_keys && (target_keys.is_none() || target_keys.as_ref() == key_sets.first()) {
            let target = if target_keys.is_some() {
                "the target once"
            } else {
                "a target with one row per key once (the target's grain is unknown)"
            };
            out.push(LayoutDifference {
                kind: "rows_per_run".into(),
                detail: format!(
                    "every run groups by the same keys: the stacked result holds each key once per run ({} runs), {target}",
                    runs.len()
                ),
                columns: runs[0].group_by.clone(),
            });
        }
        let filled: Vec<String> = per_column
            .iter()
            .filter(|c| c.runs.len() < runs.len())
            .map(|c| c.name.clone())
            .collect();
        if !filled.is_empty() {
            out.push(LayoutDifference {
                kind: "null_filled_columns".into(),
                detail: "columns some runs do not produce: NULL in those runs' rows of the stacked result".into(),
                columns: filled,
            });
        }
    }
    if let (Some(target), true) = (target_columns, target_complete) {
        let mine: Vec<&String> = per_column.iter().map(|c| &c.name).collect();
        if lower_set(mine.iter().copied()) == lower_set(target) {
            let mine_lower: Vec<String> = mine.iter().map(|n| n.to_ascii_lowercase()).collect();
            let target_lower: Vec<String> = target.iter().map(|n| n.to_ascii_lowercase()).collect();
            if mine_lower != target_lower {
                out.push(LayoutDifference {
                    kind: "column_order".into(),
                    detail: "the same columns in a different order (stacking BY NAME does not depend on it)".into(),
                    columns: target.to_vec(),
                });
            }
        }
        let cased: Vec<String> = per_column
            .iter()
            .filter_map(|c| {
                target
                    .iter()
                    .find(|t| t.eq_ignore_ascii_case(&c.name) && **t != c.name)
                    .map(|t| format!("{} / {t}", c.name))
            })
            .collect();
        if !cased.is_empty() {
            out.push(LayoutDifference {
                kind: "name_case".into(),
                detail: "names that differ only in case (BigQuery column names ignore case)".into(),
                columns: cased,
            });
        }
    }
    out
}

// ================================================================================ equivalence

/// Runs queries with the `kumosql-eval` reference evaluator (declining, never guessing, when the
/// result depends on a choice BigQuery leaves open or inexact floating-point arithmetic).
struct EvalRunner;

fn to_eval(value: &kumosql_prover::Value) -> kumosql_eval::Value {
    use kumosql_eval::Value as E;
    use kumosql_prover::Value as V;
    let epoch = chrono::NaiveDate::from_ymd_opt(1970, 1, 1).expect("valid date");
    match value {
        V::Null => E::Null,
        V::Bool(b) => E::Bool(*b),
        V::Int(i) => E::Int64(*i),
        V::Float(f) => E::Float64(*f),
        V::Numeric(d) => match kumosql_eval::Numeric::from_decimal(d) {
            Some(n) => E::Numeric(n),
            None => E::Null,
        },
        V::Str(s) => E::String(s.clone()),
        V::Array(a) => E::Array(a.iter().map(to_eval).collect()),
        V::Date(days) => E::Date(epoch + chrono::Duration::days(i64::from(*days))),
    }
}

fn from_eval(value: &kumosql_eval::Value) -> kumosql_prover::Value {
    use kumosql_eval::Value as E;
    use kumosql_prover::Value as V;
    let epoch = chrono::NaiveDate::from_ymd_opt(1970, 1, 1).expect("valid date");
    match value {
        E::Null => V::Null,
        E::Bool(b) => V::Bool(*b),
        E::Int64(i) => V::Int(*i),
        E::Float64(f) => V::Float(*f),
        E::Numeric(d) => match d.to_decimal() {
            Some(d) => V::Numeric(d),
            None => V::Str(format!("\u{0}NUMERIC:{d}")),
        },
        E::String(s) => V::Str(s.clone()),
        E::Array(a) => V::Array(a.iter().map(from_eval).collect()),
        E::Date(d) => match i32::try_from(d.signed_duration_since(epoch).num_days()) {
            Ok(days) => V::Date(days),
            Err(_) => V::Str(format!("\u{0}DATE:{d}")),
        },
        other => V::Str(format!("\u{0}{other:?}")),
    }
}

impl QueryRunner for EvalRunner {
    fn run(&self, sql: &str, dataset: &SyntheticDataset) -> Result<QueryOutput, RunnerError> {
        let mut db = kumosql_eval::Database::new();
        for (name, table) in &dataset.tables {
            let mut columns = Vec::new();
            for (column, ty) in &table.columns {
                let t = kumosql_eval::EvalType::parse(ty)
                    .ok_or_else(|| RunnerError::Unsupported(format!("column type {ty}")))?;
                columns.push((column.to_lowercase(), t));
            }
            let rows = table
                .rows
                .iter()
                .map(|r| r.iter().map(to_eval).collect())
                .collect();
            db.add(name, kumosql_eval::Table::new(columns, rows));
        }
        let options = kumosql_eval::EvalOptions {
            now_micros: Some(1_704_067_200_000_000),
            ..kumosql_eval::EvalOptions::default()
        };
        let result = kumosql_eval::evaluate(sql, &db, &options).map_err(|e| match e {
            kumosql_eval::EvalFailure::Unsupported(m) => RunnerError::Unsupported(m),
            other => RunnerError::Failed(other.to_string()),
        })?;
        if !result.deterministic {
            return Err(RunnerError::Unsupported(
                "the result depends on a choice BigQuery leaves open".into(),
            ));
        }
        if result.inexact {
            return Err(RunnerError::Unsupported(
                "inexact floating-point arithmetic took part".into(),
            ));
        }
        Ok(QueryOutput {
            columns: result
                .columns
                .iter()
                .enumerate()
                .map(|(i, (name, _))| name.clone().unwrap_or_else(|| format!("_f{i}")))
                .collect(),
            rows: result
                .rows
                .iter()
                .map(|r| r.iter().map(from_eval).collect())
                .collect(),
        })
    }
}

fn level(status: EquivalenceStatus) -> EquivalenceLevel {
    match status {
        EquivalenceStatus::Proven => EquivalenceLevel::Proved,
        EquivalenceStatus::NotEquivalent => EquivalenceLevel::Refuted,
        EquivalenceStatus::Unknown => EquivalenceLevel::Unknown,
    }
}

fn prover_schema(
    catalog: &Catalog<'_>,
    tables: &BTreeSet<String>,
    keys: &BTreeMap<String, Vec<String>>,
) -> ProverSchema {
    let mut schema = ProverSchema::new();
    for table in tables {
        let Some(fields) = catalog.fields(table) else {
            continue;
        };
        let typed: Vec<(String, String)> = fields
            .iter()
            .map(|f| {
                (
                    f.name.clone(),
                    f.field_type
                        .as_deref()
                        .map(normalize_type)
                        .unwrap_or_else(|| "STRING".into()),
                )
            })
            .collect();
        let mut t = TableSchema::new(fields.iter().map(|f| f.name.clone())).with_types(typed);
        for k in keys.get(table).into_iter().flatten() {
            t = t.with_unique_key([k.clone()]);
        }
        let name = catalog
            .schema
            .and_then(|s| s.resolve(table).map(str::to_string))
            .unwrap_or_else(|| table.to_ascii_lowercase());
        schema.add_table(&name, t);
    }
    schema
}

fn compare(left: &str, right: &str, options: &ServingOptions, facts: &ProverSchema) -> Comparison {
    let mut out = Comparison {
        status: EquivalenceLevel::Unknown,
        reason: String::new(),
        left_sql: left.to_string(),
        right_sql: right.to_string(),
        prover: None,
        synthetic: None,
        counterexample: None,
    };
    let example = |found: &Option<kumosql_prover::smt::Counterexample>| {
        found.as_ref().and_then(|c| serde_json::to_value(c).ok())
    };
    if options.equivalence {
        let prove = ProveOptions {
            schema: Some(facts.clone()),
            timeout: options.timeout,
            ..ProveOptions::default()
        };
        let r = prove_equivalent(left, right, &prove);
        out.counterexample = example(&r.counterexample);
        let mut status = level(r.status);
        let mut reason = r.reason.clone();
        // e.g. the queries name or count their columns differently: nothing shows other rows
        if status == EquivalenceLevel::Refuted && out.counterexample.is_none() {
            status = EquivalenceLevel::Unknown;
            reason.push_str(
                "; no counterexample database shows it, so it is not counted as a refutation",
            );
        }
        out.prover = Some(ProverOutcome {
            status,
            reason,
            method: r.proof_method.clone(),
            assumptions: r.assumptions.clone(),
            timed_out: r.timed_out,
        });
    }
    if options.synthetic {
        let parsed = (
            kumosql_sql::parse_query(left),
            kumosql_sql::parse_query(right),
        );
        out.synthetic = Some(match parsed {
            (Ok(l), Ok(r)) => match synthetic_schema_for(&[&l, &r], Some(facts)) {
                Ok(schema) => {
                    let mut engine = "kumosql-prover";
                    let mut result = check_result_equivalence_with_runner(
                        left,
                        right,
                        &schema,
                        Some(facts),
                        &options.seeds,
                        &BuiltinRunner,
                    );
                    if result.status == ResultEquivalenceStatus::Error {
                        let second = check_result_equivalence_with_runner(
                            left,
                            right,
                            &schema,
                            Some(facts),
                            &options.seeds,
                            &EvalRunner,
                        );
                        if second.status != ResultEquivalenceStatus::Error {
                            engine = "kumosql-eval";
                            result = second;
                        }
                    }
                    if out.counterexample.is_none() {
                        out.counterexample = example(&result.counterexample);
                    }
                    SyntheticOutcome {
                        status: match result.status {
                            ResultEquivalenceStatus::Equivalent => "equivalent",
                            ResultEquivalenceStatus::Different => "different",
                            ResultEquivalenceStatus::Error => "error",
                            ResultEquivalenceStatus::Inconclusive => "inconclusive",
                        }
                        .into(),
                        reason: result.reason.clone(),
                        seeds_checked: result.seeds_checked.clone(),
                        failing_seed: result.failing_seed,
                        engine: engine.into(),
                    }
                }
                Err(e) => SyntheticOutcome {
                    status: "error".into(),
                    reason: format!(
                        "no synthetic schema: {}",
                        e.chars().take(200).collect::<String>()
                    ),
                    seeds_checked: Vec::new(),
                    failing_seed: None,
                    engine: "kumosql-prover".into(),
                },
            },
            _ => SyntheticOutcome {
                status: "error".into(),
                reason: "a query does not parse".into(),
                seeds_checked: Vec::new(),
                failing_seed: None,
                engine: "kumosql-prover".into(),
            },
        });
    }
    let prover = out.prover.as_ref().map(|p| p.status);
    let different = out
        .synthetic
        .as_ref()
        .is_some_and(|s| s.status == "different");
    let agreed = out
        .synthetic
        .as_ref()
        .is_some_and(|s| s.status == "equivalent");
    (out.status, out.reason) = match (prover, different) {
        (Some(EquivalenceLevel::Proved), true) => (
            EquivalenceLevel::Unknown,
            "the prover and the synthetic comparison disagree; neither is taken".into(),
        ),
        (Some(EquivalenceLevel::Proved), false) => {
            (EquivalenceLevel::Proved, "proved by kumosql-prover".into())
        }
        (Some(EquivalenceLevel::Refuted), _) => (
            EquivalenceLevel::Refuted,
            "refuted by kumosql-prover".into(),
        ),
        (_, true) => (
            EquivalenceLevel::Refuted,
            "the results differ on synthetic data".into(),
        ),
        (_, false) if agreed => (
            EquivalenceLevel::Unknown,
            "not proved; the results agreed on synthetic data, which is evidence, not proof".into(),
        ),
        _ => (
            EquivalenceLevel::Unknown,
            "neither proved nor refuted".into(),
        ),
    };
    out
}

#[allow(clippy::too_many_arguments)]
fn equivalence_report(
    input: &ServingInput<'_>,
    pipeline: Option<&Pipeline>,
    compiled: &[Option<CompiledRun>],
    per_column: &[ColumnSummary],
    target_columns: Option<&[String]>,
    target_complete: bool,
    target_sql: Option<&str>,
    target_model: Option<&str>,
    catalog: &Catalog<'_>,
    keys: &BTreeMap<String, Vec<String>>,
    tables: &BTreeSet<String>,
    layout: &[LayoutDifference],
) -> EquivalenceReport {
    let mut report = EquivalenceReport {
        status: EquivalenceLevel::Unknown,
        reason: String::new(),
        columns: None,
        check_sql: None,
        stacked: None,
        merged: None,
        notes: Vec::new(),
    };
    let no_sql = "the target has no SQL to compare with (pass the pipeline holding its model)";
    if compiled.is_empty() || compiled.iter().any(Option::is_none) {
        let done: Vec<&CompiledRun> = compiled.iter().flatten().collect();
        report.reason = format!(
            "{} of {} runs compiled (see runs[].reason), so the whole target is not compared",
            done.len(),
            compiled.len()
        );
        report.check_sql = target_columns
            .filter(|_| target_complete)
            .and_then(|t| partial_check(input, &done, per_column, t, target_sql, catalog));
        report.reason.push_str(if report.check_sql.is_some() {
            "; check_sql tests only that the compiled runs' rows are in the target"
        } else {
            "; to settle it, have Malloy compile the runs and compare that SQL with the target (kumosql prove or reconcile-sql)"
        });
        return report;
    }
    let runs: Vec<&CompiledRun> = compiled.iter().flatten().collect();
    // Columns in the target's order when the sets agree, so positions line up.
    let mut order: Vec<(String, Option<String>)> = per_column
        .iter()
        .map(|c| (c.name.clone(), c.column_type.clone()))
        .collect();
    if let (Some(target), true) = (target_columns, target_complete) {
        let produced = lower_set(order.iter().map(|(n, _)| n));
        let wanted = lower_set(target);
        if produced == wanted {
            order = target
                .iter()
                .map(|t| {
                    let ty = per_column
                        .iter()
                        .find(|c| c.name.eq_ignore_ascii_case(t))
                        .and_then(|c| c.column_type.clone());
                    (t.clone(), ty)
                })
                .collect();
        } else {
            report.columns = Some(ColumnScope {
                shared: target
                    .iter()
                    .filter(|t| produced.contains(&t.to_ascii_lowercase()))
                    .cloned()
                    .collect(),
                only_in_runs: order
                    .iter()
                    .filter(|(n, _)| !wanted.contains(&n.to_ascii_lowercase()))
                    .map(|(n, _)| n.clone())
                    .collect(),
                only_in_target: target
                    .iter()
                    .filter(|t| !produced.contains(&t.to_ascii_lowercase()))
                    .cloned()
                    .collect(),
            });
        }
    }
    let align = |layout: &[(String, Option<String>)]| {
        runs.iter()
            .map(|r| {
                let sql = r.sql(Some(layout), false);
                if r.limit.is_some() {
                    format!("({sql})")
                } else {
                    sql
                }
            })
            .collect::<Vec<_>>()
            .join("\nUNION ALL\n")
    };
    let aligned = align(&order);
    // What is compared: every column, or only the shared ones (in the target's order).
    let shared: Option<Vec<String>> = report.columns.as_ref().map(|c| c.shared.clone());
    let kept: Vec<(String, Option<String>)> = match &shared {
        Some(columns) => columns
            .iter()
            .map(|s| {
                let found = order.iter().find(|(n, _)| n.eq_ignore_ascii_case(s));
                (s.clone(), found.and_then(|(_, ty)| ty.clone()))
            })
            .collect(),
        None => order.clone(),
    };
    // Each run's own select list can drop the other columns when its rows stay the same: its
    // GROUP BY does not read the select list. Otherwise the whole union is wrapped.
    let runs_side = match &shared {
        Some(columns) if runs.iter().all(|r| r.can_drop_columns(columns)) => align(&kept),
        Some(columns) => select_from(columns, &aligned, "compiled_rows"),
        None => aligned.clone(),
    };
    // A target without SQL is a table: nothing to prove against, but the check can read it.
    let table = target_sql.is_none().then(|| {
        let name = catalog.schema.and_then(|s| s.resolve(&input.target));
        format!(
            "SELECT * FROM {}",
            quote_table(name.unwrap_or(&input.target))
        )
    });
    // a `;` cannot follow the query inside a subquery
    let target_sql = match (target_sql, &shared) {
        (None, _) => table.clone().unwrap_or_default(),
        (Some(sql), Some(_)) => without_semicolons(sql),
        (Some(sql), None) => sql.to_string(),
    };
    if let Some(scope) = report.columns.as_ref().filter(|c| c.shared.is_empty()) {
        report.reason = format!(
            "no column is shared, so no values can be compared ({}); check_sql only counts each side's rows",
            unmatched(scope)
        );
        let count = format!(
            "SELECT\n  (SELECT COUNT(*) FROM (\n{aligned}\n) AS compiled_rows) AS compiled_row_count,\n  (SELECT COUNT(*) FROM (\n{target_sql}\n) AS target_rows) AS target_row_count"
        );
        report.check_sql = (!count.contains("${")
            && kumosql_sql::validate_readonly_query(&count).is_ok())
        .then_some(count);
        return report;
    }
    if table.is_some() {
        report.reason = format!("{no_sql}; check_sql compares the runs with the table itself");
        let columns = shared.clone().unwrap_or_else(|| {
            target_columns
                .map(<[String]>::to_vec)
                .unwrap_or_else(|| order.iter().map(|(n, _)| n.clone()).collect())
        });
        report.check_sql = build_bag_verifier_sql(
            &runs_side,
            &select_from(&columns, &target_sql, "target_rows"),
        );
        return report;
    }
    if runs.len() > 1 {
        report.notes.push(
            "UNION ALL BY NAME is compared as an aligned UNION ALL (every run NULL-filled to the same columns in the same order), which the prover reads".into(),
        );
    }
    let mut all_tables = tables.clone();
    if let (Some(p), Some(key)) = (pipeline, target_model) {
        if let Some(read) = p.table_reads().get(key) {
            all_tables.extend(read.iter().cloned());
        }
    }
    let facts = prover_schema(catalog, &all_tables, keys);
    if keys.values().any(|k| !k.is_empty()) {
        report.notes.push(
            "the joined tables' primary keys are declared unique to the prover and the synthetic data, as Malloy assumes".into(),
        );
    }
    let target_side = match &shared {
        Some(columns) => prune_select(&target_sql, columns)
            .unwrap_or_else(|| select_from(columns, &target_sql, "target_rows")),
        None => target_sql.clone(),
    };
    let compared = |left: &str| {
        let mut out = compare(left, &target_side, &input.options, &facts);
        if shared.is_some() {
            if out.status == EquivalenceLevel::Proved {
                out.status = EquivalenceLevel::ProvedOnSharedColumns;
                out.reason = format!("equal on shared columns only: {}", out.reason);
            } else if out.status == EquivalenceLevel::Refuted {
                out.reason = format!("the shared columns differ: {}", out.reason);
            }
        }
        out
    };
    let stacked = compared(&runs_side);
    report.status = stacked.status;
    report.reason = stacked.reason.clone();
    report.check_sql = build_bag_verifier_sql(&stacked.left_sql, &stacked.right_sql);
    // One row per key: each measure from the one run producing it.
    let merged_layout = layout.iter().any(|l| l.kind == "rows_per_run");
    if merged_layout {
        let keys_of: BTreeSet<String> = runs[0]
            .outputs
            .iter()
            .filter(|(_, k, _)| *k == ColumnKind::Dimension)
            .map(|(n, _, _)| n.to_ascii_lowercase())
            .collect();
        let single_source = per_column
            .iter()
            .filter(|c| !keys_of.contains(&c.name.to_ascii_lowercase()))
            .all(|c| c.runs.len() == 1);
        if single_source {
            let items: Vec<String> = kept
                .iter()
                .map(|(n, _)| {
                    if keys_of.contains(&n.to_ascii_lowercase()) {
                        quote(n)
                    } else {
                        format!("MAX({}) AS {}", quote(n), quote(n))
                    }
                })
                .collect();
            let group: Vec<String> = order
                .iter()
                .filter(|(n, _)| keys_of.contains(&n.to_ascii_lowercase()))
                .map(|(n, _)| quote(n))
                .collect();
            let mut merged_sql = format!(
                "SELECT\n  {}\nFROM (\n{aligned}\n) AS stacked",
                items.join(",\n  ")
            );
            if !group.is_empty() {
                merged_sql.push_str(&format!("\nGROUP BY {}", group.join(", ")));
            }
            let merged = compared(&merged_sql);
            let equal = |status| {
                matches!(
                    status,
                    EquivalenceLevel::Proved | EquivalenceLevel::ProvedOnSharedColumns
                )
            };
            if equal(merged.status) && !equal(report.status) {
                let on = if shared.is_some() {
                    " on the shared columns"
                } else {
                    ""
                };
                report.reason = format!(
                    "{}; merged to one row per key the runs equal the target{on}, so the difference there is layout only",
                    report.reason
                );
            }
            report.merged = Some(merged);
        }
    }
    report.stacked = Some(stacked);
    if let Some(scope) = &report.columns {
        report.reason = format!(
            "{}; the column lists differ, so this is not full equality ({})",
            report.reason,
            unmatched(scope)
        );
        let dimensions: Vec<&str> = per_column
            .iter()
            .filter(|c| c.kind == ColumnKind::Dimension && scope.only_in_runs.contains(&c.name))
            .map(|c| c.name.as_str())
            .collect();
        if !dimensions.is_empty() {
            report.notes.push(format!(
                "the runs group by columns the target lacks ({}): their extra rows stay when only the shared columns are compared",
                dimensions.join(", ")
            ));
        }
    }
    report
}

/// BigQuery SQL counting the rows of the compiled runs that the target lacks, on the columns both
/// have: what can be checked when another run did not compile.
fn partial_check(
    input: &ServingInput<'_>,
    runs: &[&CompiledRun],
    per_column: &[ColumnSummary],
    target_columns: &[String],
    target_sql: Option<&str>,
    catalog: &Catalog<'_>,
) -> Option<String> {
    let layout: Vec<(String, Option<String>)> = target_columns
        .iter()
        .filter_map(|t| {
            let found = per_column.iter().find(|c| c.name.eq_ignore_ascii_case(t))?;
            Some((t.clone(), found.column_type.clone()))
        })
        .collect();
    if runs.is_empty() || layout.is_empty() {
        return None;
    }
    let columns: Vec<String> = layout.iter().map(|(n, _)| n.clone()).collect();
    let rows = runs
        .iter()
        .map(|r| {
            // a run keeps every column of its own until it is wrapped, so its rows stay the same
            format!(
                "SELECT {} FROM (\n{}\n)",
                layout
                    .iter()
                    .map(|(n, ty)| {
                        if r.outputs.iter().any(|(o, _, _)| o.eq_ignore_ascii_case(n)) {
                            quote(n)
                        } else {
                            let ty = ty.as_deref().unwrap_or("STRING");
                            format!("CAST(NULL AS {ty}) AS {}", quote(n))
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(", "),
                r.sql(None, false)
            )
        })
        .collect::<Vec<_>>()
        .join("\nUNION ALL\n");
    let target = match target_sql {
        Some(sql) => without_semicolons(sql),
        None => {
            let name = catalog.schema.and_then(|s| s.resolve(&input.target));
            format!(
                "SELECT * FROM {}",
                quote_table(name.unwrap_or(&input.target))
            )
        }
    };
    let counts = |sql: &str, side: &str| {
        format!(
            "(\nSELECT TO_JSON_STRING({side}) AS row_signature, COUNT(*) AS row_count\nFROM (\n{sql}\n) AS {side}\nGROUP BY row_signature\n)"
        )
    };
    let sql = format!(
        "SELECT COALESCE(SUM(GREATEST(run_counts.row_count - COALESCE(target_counts.row_count, 0), 0)), 0) AS run_rows_missing_from_target\nFROM {} AS run_counts\nLEFT JOIN {} AS target_counts USING (row_signature)",
        counts(&rows, "run_row"),
        counts(&select_from(&columns, &target, "target_rows"), "target_row"),
    );
    (!sql.contains("${") && kumosql_sql::validate_readonly_query(&sql).is_ok()).then_some(sql)
}

fn unmatched(scope: &ColumnScope) -> String {
    let list = |columns: &[String]| {
        if columns.is_empty() {
            "none".to_string()
        } else {
            columns.join(", ")
        }
    };
    format!(
        "only in the runs: {}; only in the target: {}",
        list(&scope.only_in_runs),
        list(&scope.only_in_target)
    )
}

/// `sql` selecting only `columns` by dropping the other items of its own select list, when that
/// cannot change its rows; `None` when it might (then wrap it instead).
fn prune_select(sql: &str, columns: &[String]) -> Option<String> {
    let mut query = kumosql_sql::parse_query(sql).ok()?;
    if query.limit.is_some() || !query.pipes.is_empty() {
        return None;
    }
    let SetExpr::Select(select) = &mut query.body else {
        return None;
    };
    if select.distinct || select.select_as.is_some() {
        return None;
    }
    let mut items = Vec::new();
    for item in &select.projection {
        let SelectItem::Expr { expr, alias } = item else {
            return None;
        };
        let name = match (alias, expr) {
            (Some(a), _) => Some(&a.value),
            (None, Expr::Identifier(i)) => Some(&i.value),
            (None, Expr::CompoundIdentifier(parts)) => parts.last().map(|p| &p.value),
            _ => None,
        };
        items.push((name.map(|n| n.to_ascii_lowercase()), item.clone()));
    }
    let mut kept = Vec::new();
    for column in columns {
        let wanted = column.to_ascii_lowercase();
        let mut found = items
            .iter()
            .filter(|(n, _)| n.as_deref() == Some(wanted.as_str()));
        match (found.next(), found.next()) {
            (Some((_, item)), None) => kept.push(item.clone()),
            _ => return None,
        }
    }
    let dropped: Vec<&(Option<String>, SelectItem)> = items
        .iter()
        .filter(|(_, item)| !kept.contains(item))
        .collect();
    let group = match &select.group_by {
        None => Vec::new(),
        Some(GroupBy::All) => return None,
        Some(GroupBy::Items(group)) => group.iter().collect(),
    };
    // positions would shift, and an alias of a dropped item would no longer be defined
    let aliases: BTreeSet<String> = dropped
        .iter()
        .filter_map(|(_, item)| match item {
            SelectItem::Expr { alias: Some(a), .. } => Some(a.value.to_ascii_lowercase()),
            _ => None,
        })
        .collect();
    let reads_dropped = |e: &Expr| {
        kumosql_sql::expr_any(e, true, |x| match x {
            Expr::Identifier(i) => aliases.contains(&i.value.to_ascii_lowercase()),
            _ => false,
        })
    };
    if group.iter().any(|g| match g {
        GroupByItem::Expr(Expr::Literal(_)) => true,
        GroupByItem::Expr(e) => reads_dropped(e),
        _ => true,
    }) || [&select.having, &select.qualify]
        .into_iter()
        .flatten()
        .any(reads_dropped)
    {
        return None;
    }
    // without GROUP BY, the last aggregate leaving would turn one row into one per input row
    let aggregates = |item: &SelectItem| match item {
        SelectItem::Expr { expr, .. } => kumosql_prover::util::contains_aggregate(expr),
        _ => false,
    };
    let may_aggregate = |item: &SelectItem| match item {
        SelectItem::Expr { expr, .. } => kumosql_sql::expr_any(expr, false, |x| match x {
            // a qualified name may be a user-defined aggregate
            Expr::Function(f) => f.over.is_none() && f.upper_name().contains('.'),
            _ => false,
        }),
        _ => true,
    };
    if group.is_empty()
        && !kept.iter().any(aggregates)
        && dropped
            .iter()
            .any(|(_, item)| aggregates(item) || may_aggregate(item))
    {
        return None;
    }
    select.projection = kept;
    query.order_by.clear(); // row order is not compared
    Some(kumosql_sql::query_to_sql(&query))
}

fn select_from(columns: &[String], sql: &str, alias: &str) -> String {
    let items: Vec<String> = columns.iter().map(|c| quote(c)).collect();
    format!(
        "SELECT\n  {}\nFROM (\n{sql}\n) AS {alias}",
        items.join(",\n  ")
    )
}

/// `sql` with its statement delimiters blanked (not the `;` of strings or comments).
fn without_semicolons(sql: &str) -> String {
    let mut out = sql.to_string();
    for token in kumosql_sql::tokenize(sql).unwrap_or_default().iter().rev() {
        if token.text == ";" {
            out.replace_range(token.span.start..token.span.end, " ");
        }
    }
    out
}

// ================================================================================ files

/// [`check_serving`] for the `.malloy` file at `run_file`, following its imports inside its
/// folder (see [`kumosql_pipeline::malloy_check::import_loader`]).
pub fn check_serving_path(
    run_file: &Path,
    target: &str,
    pipeline: Option<&Pipeline>,
    schema: Option<&SchemaFile>,
    options: ServingOptions,
) -> Result<ServingReport, MalloyInputError> {
    check_serving_path_with_sql(run_file, target, pipeline, schema, options, None)
}

/// Like [`check_serving_path`], with optional target SQL when no project model is available.
pub fn check_serving_path_with_sql(
    run_file: &Path,
    target: &str,
    pipeline: Option<&Pipeline>,
    schema: Option<&SchemaFile>,
    options: ServingOptions,
    target_sql: Option<&str>,
) -> Result<ServingReport, MalloyInputError> {
    check_serving_path_with_root(
        run_file, target, pipeline, schema, options, target_sql, None,
    )
}

/// Like [`check_serving_path_with_sql`], anchoring relative imports at `models_root` when given.
///
/// When `models_root` is `Some(dir)`, `dir` must be an existing directory that canonically
/// encloses `run_file`, and imports may traverse `../` only within `dir`. When `None`, imports
/// stay inside `run_file.parent()`.
pub fn check_serving_path_with_root(
    run_file: &Path,
    target: &str,
    pipeline: Option<&Pipeline>,
    schema: Option<&SchemaFile>,
    options: ServingOptions,
    target_sql: Option<&str>,
    models_root: Option<&Path>,
) -> Result<ServingReport, MalloyInputError> {
    if !run_file.is_file() {
        return Err(MalloyInputError(format!(
            "{} is not a file: pass the .malloy file holding the run: statements",
            run_file.display()
        )));
    }
    let (mut files, root) = read_files_with_root(run_file, models_root)?;
    let (name, text) = files.remove(0);
    let loader = import_loader(&root);
    let input = ServingInput {
        run_file: (name, text),
        files: Vec::new(),
        load_import: Some(&loader),
        target: target.to_string(),
        pipeline,
        schema,
        target_sql: target_sql.map(str::to_owned),
        target_grain: None,
        options,
    };
    Ok(check_serving(&input))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lexer_reads_numbers_strings_and_arrows() {
        let t = lex("run: a -> { where: x != 'a' and y >= 1.5 }").unwrap();
        assert!(t.iter().any(|t| t.is("->")));
        assert!(t.iter().any(|t| t.is("!=")));
        assert!(t.iter().any(|t| t.kind == K::Num && t.text == "1.5"));
        assert!(lex("x is 'never").is_err());

        // Raw regex literals preserve backslashes for BigQuery RE2.
        let r = lex("name ~ r'^ord_\\d+$'").unwrap();
        assert_eq!(r[2].text, "r");
        assert_eq!(r[3].kind, K::Str);
        assert_eq!(r[3].text, r"^ord_\d+$");

        // `@` literals stop at `;` and `|`.
        let at = lex("dt = @2024-01-01|@2024-01-02; aggregate: n is count()").unwrap();
        assert_eq!(at[2].text, "@2024-01-01");
        assert!(at[3].is("|"));
        assert_eq!(at[4].text, "@2024-01-02");
        assert!(at[5].is(";"));
    }

    #[test]
    fn expressions_parse_and_reject_honestly() {
        let p = |s: &str| Parser::whole(&lex(s).unwrap());
        assert!(matches!(
            p("amount.sum()").unwrap(),
            MExpr::Agg {
                func: AggFn::Sum,
                ..
            }
        ));
        assert!(matches!(
            p("count(distinct id)").unwrap(),
            MExpr::Agg {
                func: AggFn::Count,
                distinct: true,
                ..
            }
        ));
        assert!(matches!(
            p("count(id)").unwrap(),
            MExpr::Agg {
                func: AggFn::Count,
                distinct: true,
                ..
            }
        ));
        assert!(p("a + b * 2").is_ok());
        assert!(p("pick 'x' when a > 1 else 'y'").is_ok());
        assert!(matches!(
            p("state ? 'CA' | 'NY'").unwrap(),
            MExpr::Apply(..)
        ));
        assert!(matches!(
            p("n ? pick 'a' when > 1 pick when 0").unwrap(),
            MExpr::ApplyPick(_, arms, None) if arms.len() == 2
        ));
        assert!(matches!(
            p("pick 'a' when x > 1").unwrap(),
            MExpr::Pick(_, None)
        ));
        assert!(matches!(p("now").unwrap(), MExpr::Now));
        assert!(matches!(
            p("now.day").unwrap(),
            MExpr::Trunc(inner, TimeUnit::Day) if matches!(*inner, MExpr::Now)
        ));
        assert!(matches!(
            p("ts ~ f'last 7 days'").unwrap(),
            MExpr::Match { patterns, .. } if matches!(patterns[0], MPattern::Filter(_))
        ));
        assert!(matches!(
            p("created_at.day").unwrap(),
            MExpr::Trunc(inner, TimeUnit::Day) if matches!(&*inner, MExpr::Path(v) if v.len() == 1)
        ));
        // a quoted unit word is a field name
        assert!(matches!(p("t.`day`").unwrap(), MExpr::Path(v) if v.len() == 2));
        assert!(matches!(
            p("x.month.year").unwrap(),
            MExpr::Trunc(inner, TimeUnit::Year) if matches!(*inner, MExpr::Trunc(_, TimeUnit::Month))
        ));
        assert!(matches!(
            p("x - 7 days").unwrap(),
            MExpr::Bin(op, _, d) if op == "-" && matches!(*d, MExpr::Duration(_, TimeUnit::Day))
        ));
        assert!(matches!(
            p("day_of_week(x)").unwrap(),
            MExpr::Extract(ExtractUnit::DayOfWeek, _)
        ));
        assert!(matches!(
            p("days(x.month to now)").unwrap(),
            MExpr::Measure(ExtractUnit::Unit(TimeUnit::Day), ..)
        ));
        assert!(matches!(
            p("x ? y for 3 months").unwrap(),
            MExpr::Apply(_, part) if matches!(*part, Partial::For(..))
        ));
        assert!(p("now.sum").unwrap_err().contains("not a time truncation"));
        assert!(p("year(a, b)").unwrap_err().contains("one argument"));
        assert!(p("x ? y for 3").unwrap_err().contains("`for` without"));
        assert!(p("count() { where: x > 1 }").is_ok());

        // Alternations, pattern matches, and date/timestamp literals.
        assert!(
            matches!(p("status = 'A' | 'B' | 'C'").unwrap(), MExpr::In(_, v, false) if v.len() == 3)
        );
        assert!(
            matches!(p("status != ('A' | 'B')").unwrap(), MExpr::In(_, v, true) if v.len() == 2)
        );
        assert!(
            matches!(p("status = 'A' | country = 'US'").unwrap(), MExpr::Bin(op, _, _) if op == "OR")
        );
        assert!(
            matches!(p("name ~ 'foo%' | r'^bar\\d+$'").unwrap(), MExpr::Match { patterns, negated: false, .. } if patterns.len() == 2)
        );
        assert!(
            matches!(p("name !~ 'foo%'").unwrap(), MExpr::Match { patterns, negated: true, .. } if patterns.len() == 1)
        );
        // read here; refused when compiled unless the value is a DATE or TIMESTAMP
        assert!(matches!(
            p("name ~ f'foo%'").unwrap(),
            MExpr::Match { patterns, .. } if matches!(&patterns[0], MPattern::Filter(f) if f == "foo%")
        ));
        assert!(p("f'foo'").unwrap_err().contains("filter literal"));
        assert!(p("status = r'^a$'")
            .unwrap_err()
            .contains("only compiled with"));
        assert!(matches!(p("@2024-01-15").unwrap(), MExpr::DateLit(d) if d == "2024-01-15"));
        assert!(matches!(p("@2024-02-29").unwrap(), MExpr::DateLit(d) if d == "2024-02-29"));
        assert!(p("@2023-02-29").unwrap_err().contains("time literal"));
        assert!(p("@2024-13-01").unwrap_err().contains("time literal"));
        assert!(matches!(
            p("@2024-01-15 08:30:00").unwrap(),
            MExpr::TimestampLit { value, has_offset: false } if value == "2024-01-15 08:30:00"
        ));
        assert!(matches!(
            p("@2024-01-15T08:30:00Z").unwrap(),
            MExpr::TimestampLit { value, has_offset: true } if value == "2024-01-15 08:30:00Z"
        ));
        assert!(matches!(
            p("@2024-01-15 08:30:00+02:00").unwrap(),
            MExpr::TimestampLit { value, has_offset: true } if value == "2024-01-15 08:30:00+02:00"
        ));
    }

    #[test]
    fn additivity_rules() {
        let sum = Ir::Agg {
            func: AggFn::Sum,
            distinct: false,
            arg: Some(Box::new(Ir::Null)),
            filter: None,
            grain: None,
        };
        let cnt = Ir::Agg {
            func: AggFn::Count,
            distinct: false,
            arg: None,
            filter: None,
            grain: None,
        };
        let ratio = Ir::Bin("/".into(), Box::new(sum.clone()), Box::new(cnt.clone()));
        assert_eq!(ratio.additivity(), Additivity::NonAdditive);
        let total = Ir::Bin("+".into(), Box::new(sum.clone()), Box::new(cnt));
        assert_eq!(total.additivity(), Additivity::Additive);
        let scaled = Ir::Bin(
            "*".into(),
            Box::new(Ir::Lit("2".into(), None)),
            Box::new(sum),
        );
        assert_eq!(scaled.additivity(), Additivity::Additive);
    }
}
