//! The four signals of a pair, computed from [`Prepared`] metrics.

use kumosql_core::num::round_half_away;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use regex::Regex;

use super::names::{self, description_words, name_info, weighted_jaccard, NameInfo};
use super::{
    CandidateLabel, CandidatePair, ConsumerEvidence, DescriptionEvidence, MeaningEvidence,
    MetricCandidateInput, MetricCandidateOptions, MetricId, NameEvidence, Signal, SignalBreakdown,
};
use crate::metrics::{AggregateFunction, MetricDefinition, MetricGrain};

/// A metric reduced to what the signals compare.
pub(super) struct Prepared {
    pub id: MetricId,
    pub container: String,
    pub name: NameInfo,
    pub description: Option<BTreeSet<String>>,
    pub family: Option<String>,
    pub source_columns: BTreeSet<String>,
    pub source_tables: BTreeSet<String>,
    /// For a ratio: the sources of each side.
    pub numerator: Option<BTreeSet<String>>,
    pub denominator: Option<BTreeSet<String>>,
    pub consumers: BTreeSet<String>,
}

fn col_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"col:[^\s,()=<>!'"+*/]+"#).expect("valid regex"))
}

/// The `col:` meanings in a predicate or meaning text.
fn columns_in(text: &str, out: &mut BTreeSet<String>) {
    for m in col_regex().find_iter(text) {
        out.insert(m.as_str().trim_end_matches(['.', ';']).to_lowercase());
    }
}

/// `col:proj.raw.orders.amount` to `proj.raw.orders`.
fn table_of(column: &str) -> Option<String> {
    let rest = column.strip_prefix("col:")?;
    rest.rsplit_once('.').map(|(table, _)| table.to_string())
}

/// What the aggregate or the condition of `def` (and of both sides of a ratio) reads.
fn sources_of(def: &MetricDefinition, out: &mut BTreeSet<String>) {
    if let Some(m) = &def.measure {
        for s in &m.sources {
            out.insert(s.to_lowercase());
        }
        columns_in(&m.expression, out);
    }
    if let Some(c) = &def.conditional {
        columns_in(&c.predicate, out);
    }
    if let Some(r) = &def.ratio {
        sources_of(&r.numerator, out);
        sources_of(&r.denominator, out);
    }
}

/// Every table `def` reads: its sources, its row scope and its grain.
fn tables_of(def: &MetricDefinition, sources: &BTreeSet<String>, out: &mut BTreeSet<String>) {
    out.extend(sources.iter().filter_map(|c| table_of(c)));
    let mut cols = BTreeSet::new();
    for p in &def.row_scope {
        columns_in(&p.predicate, &mut cols);
    }
    if let MetricGrain::Keys(keys) = &def.grain {
        for k in keys {
            columns_in(k, &mut cols);
        }
    }
    out.extend(cols.iter().filter_map(|c| table_of(c)));
    if let Some(r) = &def.ratio {
        for side in [&r.numerator, &r.denominator] {
            let mut s = BTreeSet::new();
            sources_of(side, &mut s);
            tables_of(side, &s, out);
        }
    }
}

/// The family of the aggregate: ratios, counts, sums, averages, extremes. `None` when the column
/// is not aggregated.
fn family_of(def: &MetricDefinition) -> Option<String> {
    if def.ratio.is_some() {
        return Some("ratio".into());
    }
    def.aggregate.as_ref().map(|a| {
        match &a.function {
            AggregateFunction::Count | AggregateFunction::ApproxCountDistinct => "count",
            AggregateFunction::Sum => "sum",
            AggregateFunction::Avg => "average",
            AggregateFunction::Min | AggregateFunction::Max => "extreme",
            AggregateFunction::AnyValue => "any_value",
            AggregateFunction::ApproxQuantiles | AggregateFunction::Other(_) => "other",
        }
        .to_string()
    })
}

pub(super) fn prepare(
    input: &MetricCandidateInput,
    consumers: BTreeSet<String>,
    abbreviations: &BTreeMap<String, String>,
) -> Prepared {
    let def = &input.definition;
    let mut source_columns = BTreeSet::new();
    sources_of(def, &mut source_columns);
    let mut source_tables = BTreeSet::new();
    tables_of(def, &source_columns, &mut source_tables);
    let (numerator, denominator) = match &def.ratio {
        Some(r) => (
            Some(side_sources(&r.numerator)),
            Some(side_sources(&r.denominator)),
        ),
        None => (None, None),
    };
    Prepared {
        id: input.id.clone(),
        container: input.id.container(),
        name: name_info(&input.name, abbreviations),
        description: input
            .description
            .as_deref()
            .map(|d| description_words(d, abbreviations))
            .filter(|w| !w.is_empty()),
        family: family_of(def),
        source_columns,
        source_tables,
        numerator,
        denominator,
        consumers,
    }
}

/// The sources of one side of a ratio. A side that counts rows (`COUNT(*)`) reads no column, so it
/// is written `*`: two such sides agree when the metrics also read a common table.
fn side_sources(def: &MetricDefinition) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    sources_of(def, &mut out);
    if def.measure.as_ref().is_some_and(|m| m.expression == "*") {
        out.insert(ROWS.to_string());
    }
    out
}

const ROWS: &str = "*";

fn jaccard(a: &BTreeSet<String>, b: &BTreeSet<String>) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    a.intersection(b).count() as f64 / a.union(b).count() as f64
}

fn shared(a: &BTreeSet<String>, b: &BTreeSet<String>) -> Vec<String> {
    a.intersection(b).cloned().collect()
}

fn name_signal(a: &Prepared, b: &Prepared, weight: f64) -> Signal<NameEvidence> {
    let mut score = weighted_jaccard(&a.name.words, &b.name.words);
    let kind_conflict = !a.name.shapes.is_empty()
        && !b.name.shapes.is_empty()
        && a.name.shapes.is_disjoint(&b.name.shapes);
    if kind_conflict {
        score *= 0.5;
    }
    let score = round_half_away(score, 4);
    Signal {
        score,
        weight,
        contribution: round_half_away(score * weight, 4),
        evidence: NameEvidence {
            words_a: a.name.words.iter().cloned().collect(),
            words_b: b.name.words.iter().cloned().collect(),
            matched: shared(&a.name.words, &b.name.words),
            shared_unit_family: a.name.unit_family && b.name.unit_family,
            kind_conflict,
        },
    }
}

fn description_signal(a: &Prepared, b: &Prepared, weight: f64) -> Signal<DescriptionEvidence> {
    let (Some(da), Some(db)) = (&a.description, &b.description) else {
        return Signal {
            score: 0.0,
            weight,
            contribution: 0.0,
            evidence: DescriptionEvidence {
                available: false,
                matched: Vec::new(),
            },
        };
    };
    let matched = shared(da, db);
    // The overlap coefficient: a short description inside a long one still matches. Two shared
    // words are needed; one word is a coincidence.
    let score = if matched.len() < 2 {
        0.0
    } else {
        let w = |s: &BTreeSet<String>| s.iter().map(|x| names::weight(x)).sum::<f64>();
        let inter: f64 = matched.iter().map(|x| names::weight(x)).sum();
        let smaller = w(da).min(w(db));
        if smaller == 0.0 {
            0.0
        } else {
            (inter / smaller).min(1.0)
        }
    };
    let score = round_half_away(score, 4);
    Signal {
        score,
        weight,
        contribution: round_half_away(score * weight, 4),
        evidence: DescriptionEvidence {
            available: true,
            matched,
        },
    }
}

fn meaning_signal(a: &Prepared, b: &Prepared, weight: f64) -> Signal<MeaningEvidence> {
    let shared_columns = shared(&a.source_columns, &b.source_columns);
    let shared_tables = shared(&a.source_tables, &b.source_tables);
    let same_family = a.family.is_some() && a.family == b.family;
    let (mut shared_num, mut shared_den) = (Vec::new(), Vec::new());
    let base = match (&a.numerator, &a.denominator, &b.numerator, &b.denominator) {
        (Some(an), Some(ad), Some(bn), Some(bd)) => {
            // `*` (a side that counts rows) is shared evidence only next to a shared table.
            let keep = |set: &BTreeSet<String>| -> BTreeSet<String> {
                set.iter()
                    .filter(|s| s.as_str() != ROWS || !shared_tables.is_empty())
                    .cloned()
                    .collect()
            };
            let (an, ad, bn, bd) = (keep(an), keep(ad), keep(bn), keep(bd));
            shared_num = shared(&an, &bn);
            shared_den = shared(&ad, &bd);
            0.5 * (jaccard(&an, &bn) + jaccard(&ad, &bd))
        }
        _ => jaccard(&a.source_columns, &b.source_columns),
    };
    // Without a shared source column, reading the same table is weak evidence.
    let base = if base > 0.0 {
        base
    } else {
        0.4 * jaccard(&a.source_tables, &b.source_tables)
    };
    let score = if base > 0.0 {
        round_half_away(0.75 * base + 0.25 * f64::from(u8::from(same_family)), 4)
    } else {
        0.0
    };
    Signal {
        score,
        weight,
        contribution: round_half_away(score * weight, 4),
        evidence: MeaningEvidence {
            shared_source_columns: shared_columns,
            shared_source_tables: shared_tables,
            aggregate_family_a: a.family.clone(),
            aggregate_family_b: b.family.clone(),
            same_aggregate_family: same_family,
            shared_numerator_sources: shared_num,
            shared_denominator_sources: shared_den,
        },
    }
}

fn consumer_signal(a: &Prepared, b: &Prepared, weight: f64) -> Signal<ConsumerEvidence> {
    let score = round_half_away(jaccard(&a.consumers, &b.consumers), 4);
    Signal {
        score,
        weight,
        contribution: round_half_away(score * weight, 4),
        evidence: ConsumerEvidence {
            shared: shared(&a.consumers, &b.consumers),
            consumers_a: a.consumers.len(),
            consumers_b: b.consumers.len(),
        },
    }
}

/// The scored pair. `a` and `b` must already be in id order.
pub(super) fn score_pair(
    a: &Prepared,
    b: &Prepared,
    options: &MetricCandidateOptions,
) -> CandidatePair {
    let w = &options.weights;
    let signals = SignalBreakdown {
        name: name_signal(a, b, w.name),
        description: description_signal(a, b, w.description),
        meaning: meaning_signal(a, b, w.meaning),
        consumers: consumer_signal(a, b, w.consumers),
    };
    let score = round_half_away(
        signals.name.contribution
            + signals.description.contribution
            + signals.meaning.contribution
            + signals.consumers.contribution,
        4,
    );
    let floor = options.evidence_floor;
    let backed = [
        signals.description.score,
        signals.meaning.score,
        signals.consumers.score,
    ]
    .iter()
    .any(|s| *s > 0.0 && *s >= floor);
    CandidatePair {
        a: a.id.clone(),
        b: b.id.clone(),
        score,
        label: if backed {
            CandidateLabel::MeaningBacked
        } else {
            CandidateLabel::NameOnly
        },
        signals,
    }
}
