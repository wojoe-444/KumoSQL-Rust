//! Offline premise search for #158. From the workspace root in PowerShell:
//! ```text
//! rustc --edition=2021 --test crates/kumosql-prover/tests/join_premise_lab.rs -o "$env:TEMP/join_premise_lab.exe"
//! & "$env:TEMP/join_premise_lab.exe" --nocapture
//! ```
//! All bags of 0..=2 rows per side, with key in {NULL, 0, 1} and parent.active
//! in {false, true}: 10 child bags x 28 parent bags = 280 databases. Check all
//! 16 premise subsets for each rewrite, both with and without AND parent.active
//! in ON. Both inclusion checks skip NULL child keys; non-nullness is separate.
//! Smallest means fewest total input rows, breaking ties by enumeration order.
//! Minimality is by set inclusion in this vocabulary, not logical strength.
//! #176 minimizes databases, not rows, and only within these 280: four
//! pairwise disjoint refuter sets force four databases for refutation bits,
//! and the strongest set's nonempty support refutes nothing, forcing a fifth
//! to reproduce three-way outcomes and mined minimal sets.
//! Survival on finite synthetic inputs is not a proof.

use std::collections::{BTreeMap, BTreeSet};

type Key = Option<u8>;
const KEYS: [Key; 3] = [None, Some(0), Some(1)];

#[derive(Clone, Debug, PartialEq, Eq)]
struct Database {
    children: Vec<Key>,
    parents: Vec<(Key, bool)>,
}

fn bags<Row: Copy>(domain: &[Row]) -> Vec<Vec<Row>> {
    let mut result = vec![vec![]];
    for (index, &first) in domain.iter().enumerate() {
        result.push(vec![first]);
        for &second in &domain[index..] {
            result.push(vec![first, second]);
        }
    }
    result
}

fn databases() -> Vec<Database> {
    let parent_rows: Vec<_> = KEYS
        .into_iter()
        .flat_map(|key| [(key, false), (key, true)])
        .collect();
    let parents = bags(&parent_rows);
    let mut cases = Vec::new();
    for children in bags(&KEYS) {
        for rows in &parents {
            cases.push(Database {
                children: children.clone(),
                parents: rows.clone(),
            });
        }
    }
    cases.sort_by_key(|case| case.children.len() + case.parents.len());
    cases
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Premise {
    ParentUnique,
    ChildNotNull,
    Inclusion,
    FilteredCoverage,
}
use Premise::*;
type Facts = BTreeSet<Premise>;

fn subsets() -> Vec<Facts> {
    let mut sets = vec![Facts::new()];
    for premise in [ParentUnique, ChildNotNull, Inclusion, FilteredCoverage] {
        for index in 0..sets.len() {
            let mut extended = sets[index].clone();
            extended.insert(premise);
            sets.push(extended);
        }
    }
    sets
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scope {
    All,
    Active,
}
use Scope::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rewrite {
    LeftToInner,
    RemoveLeft,
    RemoveInner,
}
use Rewrite::*;

impl Database {
    fn facts(&self) -> Facts {
        let mut facts = Facts::new();
        let mut all = BTreeSet::new();
        let mut active = BTreeSet::new();
        let mut unique = true;
        for &(key, enabled) in &self.parents {
            if let Some(value) = key {
                unique &= all.insert(value);
                if enabled {
                    active.insert(value);
                }
            }
        }
        if unique {
            facts.insert(ParentUnique);
        }
        if self.children.iter().all(Option::is_some) {
            facts.insert(ChildNotNull);
        }
        let required: BTreeSet<_> = self.children.iter().flatten().copied().collect();
        if required.is_subset(&all) {
            facts.insert(Inclusion);
        }
        if required.is_subset(&active) {
            facts.insert(FilteredCoverage);
        }
        facts
    }

    fn projected_joins(&self, scope: Scope) -> (Vec<Key>, Vec<Key>) {
        let mut left = Vec::new();
        let mut inner = Vec::new();
        for &child in &self.children {
            let mut matched = false;
            for &(parent, active) in &self.parents {
                if matches!(scope, Active) && !active {
                    continue;
                }
                if child.is_some() && child == parent {
                    matched = true;
                    inner.push(child);
                    left.push(child);
                }
            }
            if !matched {
                left.push(child);
            }
        }
        (left, inner)
    }

    fn differs(&self, scope: Scope, rewrite: Rewrite) -> bool {
        let (left, inner) = self.projected_joins(scope);
        match rewrite {
            LeftToInner => left != inner,
            RemoveLeft => left != self.children,
            RemoveInner => inner != self.children,
        }
    }
}

#[derive(Debug)]
enum Outcome<'a> {
    Vacuous,
    Refuted(&'a Database),
    Survived,
}

fn check<'a>(
    cases: &'a [Database],
    scope: Scope,
    rewrite: Rewrite,
    premises: &Facts,
) -> Outcome<'a> {
    let mut outcome = Outcome::Vacuous;
    for case in cases {
        if !premises.is_subset(&case.facts()) {
            continue;
        }
        if case.differs(scope, rewrite) {
            return Outcome::Refuted(case);
        }
        if !case.children.is_empty() {
            outcome = Outcome::Survived;
        }
    }
    outcome
}

type Witnesses<'a> = BTreeMap<Premise, &'a Database>;

fn mine(cases: &[Database], scope: Scope, rewrite: Rewrite) -> BTreeMap<Facts, Witnesses<'_>> {
    let outcomes: BTreeMap<_, _> = subsets()
        .into_iter()
        .map(|set| {
            let outcome = check(cases, scope, rewrite, &set);
            (set, outcome)
        })
        .collect();
    let mut minimal = BTreeMap::new();
    for (set, outcome) in &outcomes {
        if !matches!(outcome, Outcome::Survived) {
            continue;
        }
        let mut witnesses = Witnesses::new();
        for &removed in set {
            let mut weaker = set.clone();
            weaker.remove(&removed);
            if let Outcome::Refuted(case) = outcomes[&weaker] {
                witnesses.insert(removed, case);
            }
        }
        if witnesses.len() == set.len() {
            minimal.insert(set.clone(), witnesses);
        }
    }
    minimal
}

#[test]
fn minimal_sets_and_smallest_witnesses() {
    let cases = databases();
    assert_eq!(cases.len(), 280);
    assert_eq!(subsets().len(), 16);
    for scope in [All, Active] {
        let mut coverage = vec![Facts::from([ChildNotNull, FilteredCoverage])];
        if matches!(scope, All) {
            coverage.push(Facts::from([ChildNotNull, Inclusion]));
        }
        let mut exactly_one = coverage.clone();
        for set in &mut exactly_one {
            set.insert(ParentUnique);
        }
        for (rewrite, expected) in [
            (LeftToInner, coverage),
            (RemoveLeft, vec![Facts::from([ParentUnique])]),
            (RemoveInner, exactly_one),
        ] {
            let found = mine(&cases, scope, rewrite);
            println!("{scope:?} {rewrite:?}: {found:?}");
            assert_eq!(
                found.keys().cloned().collect::<BTreeSet<_>>(),
                expected.into_iter().collect(),
            );
            for (set, witnesses) in found {
                for &removed in &set {
                    let witness = witnesses[&removed];
                    assert_eq!(
                        set.difference(&witness.facts())
                            .copied()
                            .collect::<Vec<_>>(),
                        [removed]
                    );
                    assert!(witness.differs(scope, rewrite));
                    let size = witness.children.len() + witness.parents.len();
                    assert_eq!(size, if removed == ParentUnique { 3 } else { 1 });
                }
            }
        }
    }
}

#[test]
fn no_support_or_only_empty_children_is_vacuous() {
    let empty = Database {
        children: vec![],
        parents: vec![],
    };
    assert!(mine(&[], All, RemoveLeft).is_empty());
    assert!(mine(&[empty], Active, LeftToInner).is_empty());
}

#[test]
fn inactive_parent_breaks_unfiltered_inclusion_as_a_coverage_argument() {
    let case = Database {
        children: vec![Some(0)],
        parents: vec![(Some(0), false)],
    };
    assert_eq!(
        case.facts(),
        Facts::from([ParentUnique, ChildNotNull, Inclusion])
    );
    for rewrite in [LeftToInner, RemoveInner] {
        assert!(!case.differs(All, rewrite));
        assert!(case.differs(Active, rewrite));
    }
}

#[test]
fn duplicate_matches_do_not_cancel_a_missing_match_in_a_bag() {
    let case = Database {
        children: vec![Some(0), Some(1)],
        parents: vec![(Some(0), true); 2],
    };
    let (left, inner) = case.projected_joins(Active);
    assert_eq!(left, [Some(0), Some(0), Some(1)]);
    assert_eq!(inner, [Some(0), Some(0)]);
    assert!(case.differs(Active, RemoveLeft));
    assert!(case.differs(Active, RemoveInner));
}

#[test]
fn null_keys_never_match_and_duplicate_children_survive_left_join() {
    let case = Database {
        children: vec![None; 2],
        parents: vec![(None, true); 2],
    };
    assert_eq!(case.projected_joins(Active), (vec![None; 2], vec![]));
    assert!(!case.facts().contains(&ChildNotNull));
}

#[derive(Debug)]
struct Candidate {
    scope: Scope,
    rewrite: Rewrite,
    premises: Facts,
    refuters: BTreeSet<usize>,
}

impl Candidate {
    fn replay(&self, cases: &[Database]) -> Verdict {
        match check(cases, self.scope, self.rewrite, &self.premises) {
            Outcome::Vacuous => Verdict::Vacuous,
            Outcome::Refuted(_) => Verdict::Refuted,
            Outcome::Survived => Verdict::Survived,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    Vacuous,
    Refuted,
    Survived,
}

fn candidates(cases: &[Database]) -> Vec<Candidate> {
    let mut result = Vec::new();
    for scope in [All, Active] {
        for rewrite in [LeftToInner, RemoveLeft, RemoveInner] {
            for premises in subsets() {
                let refuters = cases
                    .iter()
                    .enumerate()
                    .filter_map(|(index, case)| {
                        (premises.is_subset(&case.facts()) && case.differs(scope, rewrite))
                            .then_some(index)
                    })
                    .collect();
                result.push(Candidate {
                    scope,
                    rewrite,
                    premises,
                    refuters,
                });
            }
        }
    }
    result
}

/// Greedily picks candidates with pairwise disjoint nonempty refuter sets,
/// smallest first. Each needs its own database, so their count is a lower bound
/// on any refuting corpus drawn from these cases. The test re-checks
/// disjointness and attainment itself.
fn pack(candidates: &[Candidate]) -> Vec<usize> {
    let mut ordered: Vec<_> = (0..candidates.len())
        .filter(|&index| !candidates[index].refuters.is_empty())
        .collect();
    ordered.sort_by_key(|&index| candidates[index].refuters.len());
    let mut used = BTreeSet::new();
    let mut obligations = Vec::new();
    for index in ordered {
        let refuters = &candidates[index].refuters;
        if used.is_disjoint(refuters) {
            used.extend(refuters.iter().copied());
            obligations.push(index);
        }
    }
    obligations
}

fn db(children: &[Key], parents: &[(Key, bool)]) -> Database {
    Database {
        children: children.to_vec(),
        parents: parents.to_vec(),
    }
}

fn minimal_keys(cases: &[Database], scope: Scope, rewrite: Rewrite) -> BTreeSet<Facts> {
    mine(cases, scope, rewrite).into_keys().collect()
}

#[test]
fn minimum_bounded_corpus() {
    let cases = databases();
    let candidates = candidates(&cases);
    assert_eq!(candidates.len(), 96);

    // Lower bound: four obligations whose refuter sets are nonempty and
    // pairwise disjoint, checked here rather than trusted from `pack`.
    let obligations: Vec<_> = pack(&candidates)
        .into_iter()
        .map(|index| &candidates[index])
        .collect();
    let named: Vec<_> = obligations
        .iter()
        .map(|candidate| {
            (
                candidate.scope,
                candidate.rewrite,
                candidate.premises.clone(),
            )
        })
        .collect();
    assert_eq!(
        named,
        [
            (Active, RemoveLeft, Facts::from([ChildNotNull, Inclusion])),
            (
                Active,
                LeftToInner,
                Facts::from([ParentUnique, ChildNotNull, Inclusion])
            ),
            (
                All,
                LeftToInner,
                Facts::from([ParentUnique, FilteredCoverage])
            ),
            (All, LeftToInner, Facts::from([ParentUnique, ChildNotNull])),
        ]
    );
    for (position, first) in obligations.iter().enumerate() {
        assert!(!first.refuters.is_empty(), "{first:?}");
        for second in &obligations[position + 1..] {
            assert!(
                first.refuters.is_disjoint(&second.refuters),
                "{first:?} {second:?}"
            );
        }
    }
    println!(
        "obligation choices: {:?}",
        obligations
            .iter()
            .map(|candidate| candidate.refuters.len())
            .collect::<Vec<_>>()
    );

    // Attainment: four named databases, located in the enumeration by content.
    let mut corpus = vec![
        db(&[Some(0)], &[(Some(0), true), (Some(0), true)]),
        db(&[Some(0)], &[(Some(0), false)]),
        db(&[None], &[]),
        db(&[Some(0)], &[]),
    ];
    let ids: Vec<_> = corpus
        .iter()
        .map(|named| cases.iter().position(|case| case == named).unwrap())
        .collect();
    assert_eq!(ids, [109, 42, 7, 8]);
    // Every obligation is refuted by exactly one corpus database; no pairing
    // by position is assumed.
    for obligation in &obligations {
        let hits = ids
            .iter()
            .filter(|index| obligation.refuters.contains(index))
            .count();
        assert_eq!(hits, 1, "{obligation:?}");
    }
    let mut refuted = 0;
    for candidate in &candidates {
        let covered = ids.iter().any(|index| candidate.refuters.contains(index));
        assert_eq!(covered, !candidate.refuters.is_empty(), "{candidate:?}");
        assert_eq!(
            covered,
            candidate.replay(&cases) == Verdict::Refuted,
            "{candidate:?}"
        );
        assert_eq!(
            covered,
            candidate.replay(&corpus) == Verdict::Refuted,
            "{candidate:?}"
        );
        refuted += usize::from(covered);
    }
    assert_eq!(refuted, 65);
    println!("{refuted} refuted");
    for removed in 0..corpus.len() {
        let mut mutant = corpus.clone();
        mutant.remove(removed);
        assert!(
            candidates.iter().any(|candidate| {
                !candidate.refuters.is_empty() && candidate.replay(&mutant) != Verdict::Refuted
            }),
            "removing database {} lost no refutations",
            ids[removed]
        );
    }

    // Fifth database: the strongest set survives on all 280 but is vacuous on
    // the four. Every database that supports it refutes no candidate, so no
    // refuting database can also supply support.
    let strongest = candidates
        .iter()
        .max_by_key(|candidate| candidate.premises.len())
        .unwrap();
    assert_eq!(strongest.replay(&cases), Verdict::Survived);
    assert_eq!(strongest.replay(&corpus), Verdict::Vacuous);
    let support: Vec<_> = (0..cases.len())
        .filter(|&index| {
            !cases[index].children.is_empty() && strongest.premises.is_subset(&cases[index].facts())
        })
        .collect();
    for index in &support {
        assert!(candidates
            .iter()
            .all(|candidate| !candidate.refuters.contains(index)));
    }
    let fifth = db(&[Some(0)], &[(Some(0), true)]);
    assert_eq!(cases[support[0]], fifth);
    assert_eq!(support[0], 43);
    println!("support {} ({} choices)", support[0], support.len());
    corpus.push(fifth);
    for candidate in &candidates {
        let full = candidate.replay(&cases);
        assert_ne!(full, Verdict::Vacuous);
        assert_eq!(candidate.replay(&corpus), full, "{candidate:?}");
    }
    // Mined minimal premise keys, not witness sizes, must match all 280 for
    // every family with five databases. The four alone lose RemoveInner's.
    let mut lost_without_fifth = Vec::new();
    for scope in [All, Active] {
        for rewrite in [LeftToInner, RemoveLeft, RemoveInner] {
            let full = minimal_keys(&cases, scope, rewrite);
            assert!(!full.is_empty(), "{scope:?} {rewrite:?}");
            assert_eq!(
                minimal_keys(&corpus, scope, rewrite),
                full,
                "{scope:?} {rewrite:?}"
            );
            if minimal_keys(&corpus[..4], scope, rewrite) != full {
                lost_without_fifth.push((scope, rewrite));
            }
        }
    }
    println!("four databases lose minimal keys for {lost_without_fifth:?}");
    assert_eq!(
        lost_without_fifth,
        [(All, RemoveInner), (Active, RemoveInner)]
    );

    corpus[1].parents[0].1 = true;
    assert!(candidates.iter().any(|candidate| {
        matches!(candidate.scope, Active)
            && candidate.replay(&corpus) == Verdict::Survived
            && !candidate.refuters.is_empty()
    }));
}
