//! Pass-through exclusion, blocking, pair scoring and clustering.

use kumosql_core::num::round_half_away;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use sha2::{Digest, Sha256};

use super::names::{self, merged_abbreviations};
use super::signals::{prepare, score_pair, Prepared};
use super::{
    CandidateLabel, CandidatePair, CandidateStats, ExcludedPassthrough, MetricCandidateInput,
    MetricCandidateOptions, MetricCandidates, MetricCluster, MetricId, OversizedBlock,
    SignalWeights, DEFAULT_PAIR_THRESHOLD, DEFAULT_SPLIT_THRESHOLD,
};

/// One candidate pair between two compared metrics.
#[derive(Clone, Copy)]
struct Edge {
    a: usize,
    b: usize,
    pair: usize,
}

pub(super) fn run(
    inputs: &[MetricCandidateInput],
    options: &MetricCandidateOptions,
) -> MetricCandidates {
    let options = sane(options);

    // The same result for any input order: sort by id, then name; one metric per id.
    let mut order: Vec<usize> = (0..inputs.len()).collect();
    order.sort_by(|&x, &y| {
        let (a, b) = (&inputs[x], &inputs[y]);
        (&a.id, &a.name, &a.description, &a.consumers)
            .cmp(&(&b.id, &b.name, &b.description, &b.consumers))
            // Two inputs with one id and the same text: the definition decides, so the choice
            // never depends on the order they arrived in.
            .then_with(|| {
                let json = |i: &MetricCandidateInput| {
                    serde_json::to_string(&i.definition).unwrap_or_default()
                };
                json(a).cmp(&json(b))
            })
    });
    order.dedup_by(|y, x| inputs[*x].id == inputs[*y].id);
    let sorted: Vec<&MetricCandidateInput> = order.iter().map(|&i| &inputs[i]).collect();

    let mut stats = CandidateStats {
        inputs: sorted.len(),
        ..CandidateStats::default()
    };

    // ---- pass-through copies: mapped to their origin, not compared
    let by_ref: BTreeMap<(String, String), usize> = sorted
        .iter()
        .enumerate()
        .filter_map(|(i, input)| match &input.id {
            MetricId::Column { model, column } => {
                Some(((model.to_lowercase(), column.to_lowercase()), i))
            }
            MetricId::External { .. } => None,
        })
        .collect();
    let mut excluded = Vec::new();
    let mut extra_consumers: BTreeMap<usize, BTreeSet<String>> = BTreeMap::new();
    let mut is_copy = vec![false; sorted.len()];
    for (i, input) in sorted.iter().enumerate() {
        let Some(first) = &input.definition.passthrough_of else {
            continue;
        };
        is_copy[i] = true;
        // Follow the chain of copies to the first metric that is not a copy. A chain that leaves
        // the compared metrics (or loops) ends at the last column it names.
        let mut origin = (first.model.clone(), first.column.clone());
        let mut root = None;
        let mut seen = BTreeSet::from([i]);
        while let Some(&next) = by_ref.get(&(origin.0.to_lowercase(), origin.1.to_lowercase())) {
            if !seen.insert(next) {
                break;
            }
            match &sorted[next].definition.passthrough_of {
                Some(up) => origin = (up.model.clone(), up.column.clone()),
                None => {
                    root = Some(next);
                    break;
                }
            }
        }
        if let Some(r) = root {
            extra_consumers
                .entry(r)
                .or_default()
                .extend(input.consumers.iter().cloned());
        }
        excluded.push(ExcludedPassthrough {
            id: input.id.clone(),
            origin: match root {
                Some(r) => sorted[r].id.clone(),
                None => MetricId::column(&origin.0, &origin.1),
            },
            origin_compared: root.is_some(),
        });
    }
    excluded.sort_by(|a, b| (&a.id, &a.origin).cmp(&(&b.id, &b.origin)));

    // ---- prepare the compared metrics
    let abbreviations = merged_abbreviations(&options.abbreviations);
    let mut prepared: Vec<Prepared> = Vec::new();
    for (i, input) in sorted.iter().enumerate() {
        if is_copy[i] {
            continue;
        }
        let mut consumers: BTreeSet<String> = input.consumers.iter().cloned().collect();
        if let Some(extra) = extra_consumers.get(&i) {
            consumers.extend(extra.iter().cloned());
        }
        prepared.push(prepare(input, consumers, &abbreviations));
    }
    stats.compared_metrics = prepared.len();

    // ---- blocking
    let mut blocks: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (i, p) in prepared.iter().enumerate() {
        for w in p.name.words.iter().filter(|w| !names::is_generic(w)) {
            blocks.entry(format!("name:{w}")).or_default().push(i);
        }
        if !p.name.words.is_empty() {
            let signature: Vec<&str> = p.name.words.iter().map(String::as_str).collect();
            blocks
                .entry(format!("words:{}", signature.join(",")))
                .or_default()
                .push(i);
        }
        for t in &p.source_tables {
            blocks.entry(format!("table:{t}")).or_default().push(i);
        }
    }
    let mut to_compare: BTreeSet<(usize, usize)> = BTreeSet::new();
    for (key, members) in &blocks {
        if members.len() < 2 {
            continue;
        }
        stats.blocks += 1;
        if members.len() > options.max_block_size {
            stats.oversized_blocks.push(OversizedBlock {
                key: key.clone(),
                size: members.len(),
            });
            continue;
        }
        for (n, &i) in members.iter().enumerate() {
            for &j in &members[n + 1..] {
                if options.compare_within_container
                    || prepared[i].container != prepared[j].container
                {
                    to_compare.insert((i.min(j), i.max(j)));
                }
            }
        }
    }
    stats.compared_pairs = to_compare.len();

    // ---- score
    let mut pairs: Vec<CandidatePair> = Vec::new();
    let mut edges: Vec<Edge> = Vec::new();
    for &(i, j) in &to_compare {
        let pair = score_pair(&prepared[i], &prepared[j], &options);
        if pair.score >= options.pair_threshold {
            edges.push(Edge {
                a: i,
                b: j,
                pair: pairs.len(),
            });
            pairs.push(pair);
        }
    }
    stats.candidate_pairs = pairs.len();

    // ---- clusters
    let nodes: BTreeSet<usize> = edges.iter().flat_map(|e| [e.a, e.b]).collect();
    let mut groups: Vec<(Vec<usize>, bool)> = Vec::new();
    for component in components(&nodes, &edges) {
        if component.len() <= 2 {
            groups.push((component, false));
        } else {
            split(
                &component,
                &edges,
                &pairs,
                options.split_threshold,
                options.max_cluster_size,
                &mut groups,
            );
        }
    }
    let mut clusters = Vec::new();
    let mut in_cluster: BTreeSet<usize> = BTreeSet::new();
    for (members, oversized) in groups {
        let set: BTreeSet<usize> = members.iter().copied().collect();
        let mut cluster_pairs: Vec<CandidatePair> = Vec::new();
        for e in &edges {
            if set.contains(&e.a) && set.contains(&e.b) {
                cluster_pairs.push(pairs[e.pair].clone());
                in_cluster.insert(e.pair);
            }
        }
        sort_pairs(&mut cluster_pairs);
        let mean = cluster_pairs.iter().map(|p| p.score).sum::<f64>() / cluster_pairs.len() as f64;
        let label = if cluster_pairs
            .iter()
            .any(|p| p.label == CandidateLabel::MeaningBacked)
        {
            CandidateLabel::MeaningBacked
        } else {
            CandidateLabel::NameOnly
        };
        let ids: Vec<MetricId> = set.iter().map(|&i| prepared[i].id.clone()).collect();
        clusters.push(MetricCluster {
            id: cluster_id(&ids),
            members: ids,
            pairs: cluster_pairs,
            label,
            score: round_half_away(mean, 4),
            oversized,
        });
    }
    clusters.sort_by(|a, b| {
        (a.label, rev(a.score), &a.id)
            .partial_cmp(&(b.label, rev(b.score), &b.id))
            .unwrap_or(Ordering::Equal)
    });
    let mut weak_pairs: Vec<CandidatePair> = pairs
        .iter()
        .enumerate()
        .filter(|(i, _)| !in_cluster.contains(i))
        .map(|(_, p)| p.clone())
        .collect();
    sort_pairs(&mut weak_pairs);

    MetricCandidates {
        clusters,
        weak_pairs,
        excluded_passthroughs: excluded,
        stats,
    }
}

fn rev(score: f64) -> f64 {
    -score
}

fn sort_pairs(pairs: &mut [CandidatePair]) {
    pairs.sort_by(|x, y| {
        (x.label, rev(x.score), &x.a, &x.b)
            .partial_cmp(&(y.label, rev(y.score), &y.a, &y.b))
            .unwrap_or(Ordering::Equal)
    });
}

fn cluster_id(members: &[MetricId]) -> String {
    let mut hasher = Sha256::new();
    for m in members {
        hasher.update(m.key().as_bytes());
        hasher.update([0]);
    }
    let digest = hasher.finalize();
    let hex: String = digest.iter().take(6).map(|b| format!("{b:02x}")).collect();
    format!("mc-{hex}")
}

/// Connected components of `nodes` over `edges`, each sorted, ordered by smallest member.
fn components(nodes: &BTreeSet<usize>, edges: &[Edge]) -> Vec<Vec<usize>> {
    let mut parent: BTreeMap<usize, usize> = nodes.iter().map(|&n| (n, n)).collect();
    fn find(parent: &mut BTreeMap<usize, usize>, x: usize) -> usize {
        let mut root = x;
        while parent[&root] != root {
            root = parent[&root];
        }
        let mut at = x;
        while parent[&at] != root {
            let next = parent[&at];
            parent.insert(at, root);
            at = next;
        }
        root
    }
    for e in edges {
        if parent.contains_key(&e.a) && parent.contains_key(&e.b) {
            let (ra, rb) = (find(&mut parent, e.a), find(&mut parent, e.b));
            if ra != rb {
                parent.insert(ra.max(rb), ra.min(rb));
            }
        }
    }
    let mut groups: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for &n in nodes {
        let root = find(&mut parent, n);
        groups.entry(root).or_default().push(n);
    }
    groups.into_values().collect()
}

/// Split a component of candidate pairs at its weak links: keep only the pairs at or above
/// `threshold`, take the connected groups of two or more, and when a group is larger than `max`
/// do the same inside it at the next higher score present among its pairs. Members left alone are
/// not clustered; their pairs are reported as weak pairs.
fn split(
    component: &[usize],
    edges: &[Edge],
    pairs: &[CandidatePair],
    threshold: f64,
    max: usize,
    out: &mut Vec<(Vec<usize>, bool)>,
) {
    let set: BTreeSet<usize> = component.iter().copied().collect();
    let strong: Vec<Edge> = edges
        .iter()
        .filter(|e| set.contains(&e.a) && set.contains(&e.b) && pairs[e.pair].score >= threshold)
        .copied()
        .collect();
    let nodes: BTreeSet<usize> = strong.iter().flat_map(|e| [e.a, e.b]).collect();
    for group in components(&nodes, &strong) {
        if group.len() < 2 {
            continue;
        }
        if group.len() <= max {
            out.push((group, false));
            continue;
        }
        let members: BTreeSet<usize> = group.iter().copied().collect();
        let inside: Vec<Edge> = strong
            .iter()
            .filter(|e| members.contains(&e.a) && members.contains(&e.b))
            .copied()
            .collect();
        let lowest = inside
            .iter()
            .map(|e| pairs[e.pair].score)
            .fold(f64::INFINITY, f64::min);
        let next = inside
            .iter()
            .map(|e| pairs[e.pair].score)
            .filter(|s| *s > lowest)
            .fold(f64::INFINITY, f64::min);
        if next.is_finite() {
            split(&group, &inside, pairs, next, max, out);
        } else {
            out.push((group, true));
        }
    }
}

/// Options with an invalid number replaced by its default.
fn sane(options: &MetricCandidateOptions) -> MetricCandidateOptions {
    let mut o = options.clone();
    if o.validate().is_err() {
        let d = MetricCandidateOptions::default();
        let fine = |v: f64| v.is_finite() && (0.0..=1.0).contains(&v);
        if !fine(o.pair_threshold)
            || !fine(o.split_threshold)
            || o.split_threshold < o.pair_threshold
        {
            o.pair_threshold = DEFAULT_PAIR_THRESHOLD;
            o.split_threshold = DEFAULT_SPLIT_THRESHOLD;
        }
        if !fine(o.evidence_floor) {
            o.evidence_floor = d.evidence_floor;
        }
        let w = o.weights;
        if [w.name, w.description, w.meaning, w.consumers]
            .iter()
            .any(|v| !v.is_finite() || *v < 0.0)
        {
            o.weights = SignalWeights::default();
        }
        o.abbreviations
            .retain(|k, v| names::split_words(k).len() == 1 && !names::split_words(v).is_empty());
    }
    o
}
