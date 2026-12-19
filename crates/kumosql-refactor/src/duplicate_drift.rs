//! Drift between duplicate definitions of one action.
//!
//! When two files define the same table the loader keeps one and replaces the other
//! (`duplicate_model`). Duplicates usually mean a stale copy or an unfinished migration, so this
//! module answers how the copies differ. For each table defined more than once it reports:
//!
//! * **every file**, in the order the loader read them, and which one was kept. The rule is
//!   `last_loaded_wins`: the loader reads plain `.sql` files first, then `.sqlx` files, then
//!   JavaScript actions, each in path order, and the definition read last replaces the others.
//! * **a class**, from comparing each replaced file with the kept one, from the strongest
//!   relation to the weakest:
//!   1. `identical` (`byte_identical`): the files hold the same text.
//!   2. `equivalent` (`normalized_equal`): the text is the same after layout, comments and the
//!      case of SQL keywords and function names are set aside (strings, numbers and every other
//!      name are compared as written, and nothing inside `{ }` is touched).
//!   3. `equivalent` (`proved_equivalent`): the settings are the same and the prover proved the two
//!      queries return the same rows, and admission permits it under the default
//!      [`AdmissionPolicy`] (no premise beyond the proof).
//!   4. `drifted`: anything else, with a unified diff of the two files. `proof` says whether the
//!      prover showed the queries differ (`not_equivalent`) or could not decide (`unknown`,
//!      with the reason); an undecided pair is never reported as equivalent.
//!
//!   A group takes the class of its worst pair (`drifted` over `equivalent` over `identical`).
//! * **a summary** counting groups by class.
//!
//! Settings (table type, partitioning, clustering, tags, description, disabled, assertions) that
//! differ make a pair `drifted` even when the queries are equal, and are listed in
//! `settings_differ`. The difference surface is the output column names only: which names are
//! in one query and not the other. Nothing is run and nothing is written.

use std::collections::BTreeMap;
use std::time::Duration;

use kumosql_pipeline::{Model, ModelKind, Pipeline};
use kumosql_sql::scripts::{lex, TokKind};
use serde::Serialize;
use sha2::{Digest, Sha256};
use similar::TextDiff;

use crate::pipeline_equivalence::{
    decide_proof, opaque, pair_options, prover_schema, stored_rows_differ, Authority,
};
use crate::sqltools::single_query;
use kumosql_prover::{prove_equivalent_shared, EquivalenceStatus};

/// The rule that picks the kept file.
pub const RULE: &str = "last_loaded_wins";
/// The rule in words.
pub const RULE_TEXT: &str = "The loader reads plain .sql files first, then .sqlx files, then JavaScript actions, each in path order, and the definition read last replaces the earlier ones.";
/// A diff longer than this many lines is cut (the pair says so in `diff_truncated`).
pub const MAX_DIFF_LINES: usize = 400;
/// The time one prover call may take when the caller gives no limit.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// Options of [`duplicate_drift`].
#[derive(Debug, Clone, Default)]
pub struct DriftOptions {
    /// The time limit of each prover call (`None`: [`DEFAULT_TIMEOUT`]).
    pub timeout: Option<Duration>,
}

/// How a replaced file compares with the kept one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DriftClass {
    Identical,
    Equivalent,
    Drifted,
}

/// What decided the class of a pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DriftHow {
    ByteIdentical,
    NormalizedEqual,
    ProvedEquivalent,
    /// The settings differ.
    SettingsDiffer,
    /// The queries differ (proved) or could not be shown equal.
    QueriesDiffer,
}

/// What the prover said about the queries of a pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProofStatus {
    /// The prover was not asked: the files were already known equal or the settings differ.
    NotTried,
    Proven,
    NotEquivalent,
    Unknown,
}

/// One file of a group.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DriftFile {
    pub file: String,
    /// `kept` or `replaced`.
    pub role: &'static str,
    /// 1-based position in load order.
    pub order: usize,
    /// SHA-256 of the file text (hex).
    pub sha256: String,
}

/// Output column names that only one side has.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ColumnSurface {
    pub only_in_replaced: Vec<String>,
    pub only_in_kept: Vec<String>,
}

/// One replaced file compared with the kept one.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DriftPair {
    pub replaced: String,
    pub kept: String,
    pub class: DriftClass,
    pub how: DriftHow,
    pub proof: ProofStatus,
    /// Why the pair is in its class (the prover's reason for a pair it could not settle).
    pub reason: String,
    /// The settings that differ, by name.
    pub settings_differ: Vec<String>,
    /// Output column names only one side has; left out when a name list is not known for both.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub columns: Option<ColumnSurface>,
    /// A unified diff of the two files, replaced then kept; only for a drifted pair.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub diff_truncated: bool,
}

/// One table defined by more than one file.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DriftGroup {
    pub target: String,
    pub kept: String,
    pub rule: &'static str,
    pub files: Vec<DriftFile>,
    pub class: DriftClass,
    pub pairs: Vec<DriftPair>,
}

/// Groups by class.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct DriftSummary {
    pub groups: usize,
    pub identical: usize,
    pub equivalent: usize,
    pub drifted: usize,
    /// Of the drifted groups, those where no pair is certain to differ: the prover neither
    /// proved the queries equal nor showed them different (and no setting differs).
    pub drifted_undecided: usize,
}

/// The report.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct DriftReport {
    pub rule: &'static str,
    pub rule_text: &'static str,
    pub summary: DriftSummary,
    pub groups: Vec<DriftGroup>,
}

fn sha(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))
}

const KEYWORDS: &[&str] = &[
    "all",
    "and",
    "any",
    "array",
    "as",
    "asc",
    "between",
    "by",
    "case",
    "cast",
    "cross",
    "current",
    "desc",
    "distinct",
    "else",
    "end",
    "except",
    "exists",
    "false",
    "following",
    "from",
    "full",
    "group",
    "having",
    "if",
    "ignore",
    "in",
    "inner",
    "intersect",
    "interval",
    "is",
    "join",
    "left",
    "like",
    "limit",
    "not",
    "null",
    "nulls",
    "offset",
    "on",
    "or",
    "order",
    "outer",
    "over",
    "partition",
    "preceding",
    "range",
    "respect",
    "right",
    "rollup",
    "row",
    "rows",
    "select",
    "struct",
    "then",
    "true",
    "union",
    "unnest",
    "unbounded",
    "using",
    "when",
    "where",
    "window",
    "with",
];

/// The tokens of `text` with layout and comments gone and the case of keywords and function
/// names folded. Words that may name a table or column, strings, numbers and everything inside
/// braces keep their text (BigQuery table names and JavaScript are case-sensitive).
fn normalized_tokens(text: &str) -> Vec<(TokKind, String)> {
    let tokens = lex(text);
    let mut out = Vec::with_capacity(tokens.len());
    let mut depth = 0usize;
    for (i, token) in tokens.iter().enumerate() {
        if token.kind == TokKind::Punct {
            match token.text.as_str() {
                "{" => depth += 1,
                "}" => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
        let folds = token.kind == TokKind::Word
            && depth == 0
            && (KEYWORDS.contains(&token.text.to_ascii_lowercase().as_str())
                || tokens
                    .get(i + 1)
                    .is_some_and(|n| n.kind == TokKind::Punct && n.text == "("));
        let text = if folds {
            token.text.to_ascii_lowercase()
        } else {
            token.text.clone()
        };
        out.push((token.kind, text));
    }
    out
}

/// The settings of two models that differ, by name. SQL text is not a setting.
fn settings_differ(a: &Model, b: &Model) -> Vec<String> {
    let norm = |texts: &[String]| -> Vec<Vec<(TokKind, String)>> {
        texts.iter().map(|t| normalized_tokens(t)).collect()
    };
    let mut out = Vec::new();
    let mut check = |name: &str, same: bool| {
        if !same {
            out.push(name.to_string());
        }
    };
    check("type", a.kind == b.kind);
    check("disabled", a.disabled == b.disabled);
    check("description", a.description == b.description);
    check("tags", a.tags == b.tags);
    check("partition_by", a.partition_by == b.partition_by);
    check("cluster_by", a.cluster_by == b.cluster_by);
    check(
        "require_partition_filter",
        a.require_partition_filter == b.require_partition_filter,
    );
    check("non_null", a.non_null == b.non_null);
    check("unique_keys", a.unique_keys == b.unique_keys);
    check("row_conditions", a.row_conditions == b.row_conditions);
    check(
        "pre_operations",
        norm(&a.pre_operations) == norm(&b.pre_operations),
    );
    check(
        "post_operations",
        norm(&a.post_operations) == norm(&b.post_operations),
    );
    check(
        "incremental_query",
        a.incremental_query.as_deref().map(normalized_tokens)
            == b.incremental_query.as_deref().map(normalized_tokens),
    );
    out
}

fn same_lines(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// A unified diff of `a` to `b` named by the two files, cut after [`MAX_DIFF_LINES`] lines.
fn unified_diff(a: (&str, &str), b: (&str, &str)) -> (String, bool) {
    let left = same_lines(a.1);
    let right = same_lines(b.1);
    let diff = TextDiff::from_lines(left.as_str(), right.as_str())
        .unified_diff()
        .context_radius(3)
        .header(a.0, b.0)
        .to_string();
    let lines: Vec<&str> = diff.lines().collect();
    if lines.len() <= MAX_DIFF_LINES {
        let mut text = lines.join("\n");
        text.push('\n');
        return (text, false);
    }
    let mut text = lines[..MAX_DIFF_LINES].join("\n");
    text.push('\n');
    (text, true)
}

fn column_surface(a: &Model, b: &Model) -> Option<ColumnSurface> {
    let names = |m: &Model| -> Option<Vec<String>> {
        let list = single_query(&m.sql)?.output_names()?;
        if list.iter().any(String::is_empty) {
            return None;
        }
        Some(list.iter().map(|n| n.to_lowercase()).collect())
    };
    let (left, right) = (names(a)?, names(b)?);
    let only = |from: &[String], other: &[String]| -> Vec<String> {
        let mut v: Vec<String> = from
            .iter()
            .filter(|n| !other.contains(n))
            .cloned()
            .collect();
        v.sort();
        v.dedup();
        v
    };
    let surface = ColumnSurface {
        only_in_replaced: only(&left, &right),
        only_in_kept: only(&right, &left),
    };
    if surface.only_in_replaced.is_empty() && surface.only_in_kept.is_empty() {
        return None;
    }
    Some(surface)
}

fn file_of(model: &Model) -> String {
    model.path.clone().unwrap_or_default()
}

fn compare(
    schema: &kumosql_prover::ProverSchema,
    replaced: &Model,
    kept: &Model,
    timeout: Duration,
) -> DriftPair {
    let (a, b) = (file_of(replaced), file_of(kept));
    let pair = |class, how, proof, reason: String, differ: Vec<String>| {
        let mut out = DriftPair {
            replaced: a.clone(),
            kept: b.clone(),
            class,
            how,
            proof,
            reason,
            settings_differ: differ,
            columns: None,
            diff: None,
            diff_truncated: false,
        };
        if class == DriftClass::Drifted {
            let (diff, cut) = unified_diff((&a, &replaced.raw_text), (&b, &kept.raw_text));
            out.diff = Some(diff);
            out.diff_truncated = cut;
            out.columns = column_surface(replaced, kept);
        }
        out
    };
    if replaced.raw_text == kept.raw_text {
        return pair(
            DriftClass::Identical,
            DriftHow::ByteIdentical,
            ProofStatus::NotTried,
            "the two files hold the same text".into(),
            Vec::new(),
        );
    }
    if normalized_tokens(&replaced.raw_text) == normalized_tokens(&kept.raw_text) {
        return pair(
            DriftClass::Equivalent,
            DriftHow::NormalizedEqual,
            ProofStatus::NotTried,
            "the files differ only in layout, comments or the case of keywords and function names"
                .into(),
            Vec::new(),
        );
    }
    let differ = settings_differ(replaced, kept);
    if !differ.is_empty() {
        return pair(
            DriftClass::Drifted,
            DriftHow::SettingsDiffer,
            ProofStatus::NotTried,
            format!("the settings differ: {}", differ.join(", ")),
            differ,
        );
    }
    if normalized_tokens(&replaced.sql) == normalized_tokens(&kept.sql)
        && replaced.masked_expressions == kept.masked_expressions
    {
        return pair(
            DriftClass::Equivalent,
            DriftHow::NormalizedEqual,
            ProofStatus::NotTried,
            "the queries differ only in layout, comments or the case of keywords and function names"
                .into(),
            Vec::new(),
        );
    }
    let unproven = |reason: String| {
        pair(
            DriftClass::Drifted,
            DriftHow::QueriesDiffer,
            ProofStatus::Unknown,
            reason,
            Vec::new(),
        )
    };
    if opaque(replaced) || opaque(kept) {
        return unproven(
            "a query holds an expression that is computed when the project compiles or is not a single query, so the prover was not asked; not shown equivalent"
                .into(),
        );
    }
    for model in [replaced, kept] {
        let why = stored_rows_differ(model);
        if !why.is_empty() {
            return unproven(format!(
                "{} {why}, so equal queries would not make equal tables; not shown equivalent",
                file_of(model)
            ));
        }
    }
    let options = pair_options(schema, false, Some(timeout));
    let result = prove_equivalent_shared(&replaced.sql, &kept.sql, &options);
    let decision = decide_proof(
        "duplicate definitions",
        &replaced.sql,
        &kept.sql,
        &result,
        &options,
        Authority::default(),
        false,
    );
    // Only the admission decision turns a proof into "equivalent": a proof that rests on a
    // premise the default policy does not admit stays undecided.
    if decision.admission.permitted && result.status != EquivalenceStatus::NotEquivalent {
        return pair(
            DriftClass::Equivalent,
            DriftHow::ProvedEquivalent,
            ProofStatus::Proven,
            "the prover proved the two queries return the same rows".into(),
            Vec::new(),
        );
    }
    if result.status == EquivalenceStatus::NotEquivalent {
        return pair(
            DriftClass::Drifted,
            DriftHow::QueriesDiffer,
            ProofStatus::NotEquivalent,
            "the prover showed the two queries return different rows".into(),
            Vec::new(),
        );
    }
    let timed = if result.timed_out {
        " (stopped at the time limit)"
    } else {
        ""
    };
    unproven(format!(
        "the prover could not show that the queries return the same rows{timed}, or showed it only under premises the default policy does not admit; not shown equivalent"
    ))
}

/// The groups of `pipeline`'s tables that more than one file defined, compared.
pub fn duplicate_drift(pipeline: &Pipeline, options: &DriftOptions) -> DriftReport {
    let timeout = options.timeout.unwrap_or(DEFAULT_TIMEOUT);
    let mut by_key: BTreeMap<String, Vec<&Model>> = BTreeMap::new();
    for model in &pipeline.replaced_definitions {
        by_key.entry(model.key()).or_default().push(model);
    }
    let mut groups = Vec::new();
    let mut schema = None;
    for (key, replaced) in by_key {
        let Some(kept) = pipeline.models.get(&key).filter(|m| m.path.is_some()) else {
            continue;
        };
        if kept.kind == ModelKind::Declaration {
            continue;
        }
        let schema = schema.get_or_insert_with(|| prover_schema(pipeline));
        let files: Vec<DriftFile> = replaced
            .iter()
            .map(|m| (*m, "replaced"))
            .chain(std::iter::once((kept, "kept")))
            .enumerate()
            .map(|(i, (m, role))| DriftFile {
                file: file_of(m),
                role,
                order: i + 1,
                sha256: sha(&m.raw_text),
            })
            .collect();
        let pairs: Vec<DriftPair> = replaced
            .iter()
            .map(|m| compare(schema, m, kept, timeout))
            .collect();
        let class = pairs
            .iter()
            .map(|p| p.class)
            .max()
            .unwrap_or(DriftClass::Identical);
        groups.push(DriftGroup {
            target: key,
            kept: file_of(kept),
            rule: RULE,
            files,
            class,
            pairs,
        });
    }
    let mut summary = DriftSummary {
        groups: groups.len(),
        ..DriftSummary::default()
    };
    for group in &groups {
        match group.class {
            DriftClass::Identical => summary.identical += 1,
            DriftClass::Equivalent => summary.equivalent += 1,
            DriftClass::Drifted => {
                summary.drifted += 1;
                if !group.pairs.iter().any(|p| {
                    p.how == DriftHow::SettingsDiffer || p.proof == ProofStatus::NotEquivalent
                }) {
                    summary.drifted_undecided += 1;
                }
            }
        }
    }
    DriftReport {
        rule: RULE,
        rule_text: RULE_TEXT,
        summary,
        groups,
    }
}
