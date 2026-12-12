//! #180: offline search for missing assumptions to remove an inner join.
//! One projected child row survives unchanged iff exactly one parent matches.
//! Optimality is relative to these fixtures only; no result represents proof.
//! Bounded is a proposal: replay the witness and rescan the supplied corpus
//! for countermodels. This trusts the local fixture semantics, not the oracle.
//! Stop at the first replayed success. Tied unknowns cannot improve its rank;
//! cheaper unresolved sets block minimality even if a later probe could settle them.
//! rustc --edition=2021 --test crates/kumosql-prover/tests/contract_search_lab.rs

type Mask = u8;
const U: Mask = 1;
const N: Mask = 2;
const I: Mask = 4;
const F: Mask = 8;
const ALL: Mask = U | N | I | F;

fn closure(facts: Mask) -> Mask {
    facts | if facts & F != 0 { I } else { 0 }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Case(Option<u8>, &'static [(u8, bool)]);

const CASES: [Case; 5] = [
    Case(None, &[]),
    Case(Some(0), &[]),
    Case(Some(0), &[(0, false)]),
    Case(Some(0), &[(0, true), (0, true)]),
    Case(Some(0), &[(0, true)]),
];

impl Case {
    fn matches(self, active: bool) -> usize {
        self.1
            .iter()
            .filter(|&&(key, enabled)| Some(key) == self.0 && (!active || enabled))
            .count()
    }

    fn facts(self) -> Mask {
        let unique = self
            .1
            .iter()
            .enumerate()
            .all(|(index, row)| self.1[..index].iter().all(|other| other.0 != row.0));
        let mut facts = if unique { U } else { 0 };
        if self.0.is_none() {
            return facts | I | F;
        }
        facts |= N;
        if self.matches(false) > 0 {
            facts |= I;
        }
        if self.matches(true) > 0 {
            facts |= F;
        }
        facts
    }
}

enum Evidence {
    Countermodel(Case),
    Bounded(Case),
    Unknown,
}

fn check(cases: &[Case], required: Mask, active: bool) -> Evidence {
    let mut result = Evidence::Unknown;
    for &case in cases {
        if required & !case.facts() == 0 {
            if case.matches(active) != 1 {
                return Evidence::Countermodel(case);
            }
            result = Evidence::Bounded(case);
        }
    }
    result
}

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    BoundedMinimum(Mask),
    Inconclusive(Option<Mask>),
    RefutedAll,
}

struct Problem {
    trusted: Mask,
    available: Mask,
    costs: [u16; 4],
    active: bool,
}

impl Problem {
    fn rank(&self, added: Mask) -> (u32, u32) {
        let cost = (0..4)
            .filter(|bit| added & (1 << bit) != 0)
            .map(|bit| u32::from(self.costs[bit]))
            .sum();
        (cost, added.count_ones())
    }

    fn search(&self, cases: &[Case], mut oracle: impl FnMut(Mask) -> Evidence) -> Outcome {
        let selectable = self.available & !closure(self.trusted);
        let mut queue: Vec<_> = (0..=ALL).filter(|set| set & !selectable == 0).collect();
        queue.sort_by_key(|&set| self.rank(set));
        let mut unknown = Vec::new();
        while let Some(added) = queue.first().copied() {
            queue.remove(0);
            let required = closure(self.trusted | added);
            match oracle(required) {
                Evidence::Countermodel(case)
                    if cases.contains(&case)
                        && required & !case.facts() == 0
                        && case.matches(self.active) != 1 =>
                {
                    let violated = selectable & !case.facts();
                    queue.retain(|set| set & violated != 0);
                    unknown.retain(|set| set & violated != 0);
                }
                Evidence::Bounded(case)
                    if cases.contains(&case)
                        && required & !case.facts() == 0
                        && case.matches(self.active) == 1
                        && matches!(check(cases, required, self.active), Evidence::Bounded(_)) =>
                {
                    return if unknown.iter().any(|&set| self.rank(set) < self.rank(added)) {
                        Outcome::Inconclusive(Some(added))
                    } else {
                        Outcome::BoundedMinimum(added)
                    };
                }
                _ => unknown.push(added),
            }
        }
        if unknown.is_empty() {
            Outcome::RefutedAll
        } else {
            Outcome::Inconclusive(None)
        }
    }

    fn run(&self) -> Outcome {
        self.search(&CASES, |required| check(&CASES, required, self.active))
    }
}

fn exhaustive(problem: &Problem, subset: u8) -> Outcome {
    const TABLE: [(Mask, [usize; 2]); 5] = [
        (U | I | F, [0, 0]),
        (U | N, [0, 0]),
        (U | N | I, [1, 0]),
        (N | I | F, [2, 2]),
        (U | N | I | F, [1, 1]),
    ];
    let mut best = None;
    let mut vacuous = None;
    for added in 0..=ALL {
        if added & !problem.available != 0 {
            continue;
        }
        let required = problem.trusted | added;
        let mut eligible = TABLE
            .iter()
            .enumerate()
            .filter(|(index, (facts, _))| {
                subset & (1 << index) != 0 && facts & required == required
            })
            .peekable();
        let chosen = [U, N, I, F]
            .into_iter()
            .zip(problem.costs)
            .filter(|(atom, _)| added & atom != 0);
        let rank = (
            chosen
                .clone()
                .map(|(_, price)| u32::from(price))
                .sum::<u32>(),
            chosen.count(),
        );
        if eligible.peek().is_none() {
            vacuous = Some(vacuous.map_or(rank, |previous| rank.min(previous)));
        } else if eligible.all(|(_, (_, counts))| counts[usize::from(problem.active)] == 1) {
            let candidate = (rank, added);
            best = Some(best.map_or(candidate, |previous| candidate.min(previous)));
        }
    }
    match best {
        Some((rank, added)) if vacuous.is_some_and(|other| other < rank) => {
            Outcome::Inconclusive(Some(added))
        }
        Some((_, added)) => Outcome::BoundedMinimum(added),
        None if vacuous.is_some() => Outcome::Inconclusive(None),
        None => Outcome::RefutedAll,
    }
}

#[test]
fn agrees_with_unpruned_search() {
    for subset in 1u8..32 {
        let cases: Vec<_> = CASES
            .iter()
            .enumerate()
            .filter(|(index, _)| subset & (1 << index) != 0)
            .map(|(_, case)| *case)
            .collect();
        for trusted in 0..=ALL {
            for available in 0..=ALL {
                for active in [false, true] {
                    for costs in [[1; 4], [0; 4], [2, 0, 9, 1], [1, 2, 0, u16::MAX]] {
                        let problem = Problem {
                            trusted,
                            available,
                            costs,
                            active,
                        };
                        let actual =
                            problem.search(&cases, |required| check(&cases, required, active));
                        assert_eq!(actual, exhaustive(&problem, subset));
                    }
                }
            }
        }
    }
}

#[test]
fn cost_precedes_cardinality_and_tied_unknowns_do_not_block() {
    let problem = Problem {
        trusted: U | N,
        available: I | F,
        costs: [0, 2, 3, 3],
        active: false,
    };
    assert!(problem.rank(U | N) < problem.rank(I));
    assert_eq!(problem.rank(U | N), (2, 2));
    assert!(problem.rank(I) < problem.rank(U | I));
    let result = problem.search(&CASES, |required| {
        if required == U | N | I {
            Evidence::Unknown
        } else {
            check(&CASES, required, false)
        }
    });
    assert_eq!(result, Outcome::BoundedMinimum(F));
}

#[test]
fn replay_both_witness_conditions_and_the_whole_corpus() {
    for (trusted, witness) in [(U | N | F, CASES[2]), (U | N, CASES[1]), (U | N, CASES[4])] {
        let problem = Problem {
            trusted,
            available: 0,
            costs: [1; 4],
            active: false,
        };
        assert_eq!(
            problem.search(&CASES, |_| Evidence::Bounded(witness)),
            Outcome::Inconclusive(None)
        );
    }
}

#[test]
fn coverage_cost_and_availability() {
    let mut problem = Problem {
        trusted: U | N,
        available: I | F,
        costs: [0, 0, 8, 1],
        active: false,
    };
    let mut calls = Vec::new();
    let result = problem.search(&CASES, |required| {
        calls.push(required);
        check(&CASES, required, false)
    });
    assert_eq!(calls, [U | N, ALL]);
    assert_eq!(result, Outcome::BoundedMinimum(F));
    problem.available = I;
    assert_eq!(problem.run(), Outcome::BoundedMinimum(I));
    problem.active = true;
    assert_eq!(problem.run(), Outcome::RefutedAll);
    problem.trusted |= F;
    assert_eq!(problem.run(), Outcome::BoundedMinimum(0));
}

#[test]
fn null_child_excludes_every_candidate_without_nonnull() {
    let problem = Problem {
        trusted: 0,
        available: U | I | F,
        costs: [1; 4],
        active: false,
    };
    let mut calls = 0;
    let result = problem.search(&CASES, |required| {
        calls += 1;
        check(&CASES, required, false)
    });
    assert_eq!(result, Outcome::RefutedAll);
    assert_eq!(calls, 1);
}

#[test]
fn cheaper_unknown_needs_independent_exclusion() {
    let mut problem = Problem {
        trusted: U | N,
        available: I,
        costs: [1; 4],
        active: false,
    };
    let timeout = |required| {
        if required == U | N {
            Evidence::Unknown
        } else {
            check(&CASES, required, false)
        }
    };
    assert_eq!(
        problem.search(&CASES, timeout),
        Outcome::Inconclusive(Some(I))
    );
    problem.trusted = N;
    problem.available |= U;
    let mut calls = 0;
    let result = problem.search(&CASES, |required| {
        calls += 1;
        if required == N {
            Evidence::Unknown
        } else {
            check(&CASES, required, false)
        }
    });
    assert_eq!(result, Outcome::BoundedMinimum(U | I));
    assert_eq!(calls, 4);
}

#[test]
fn reject_mutated_evidence_and_vacuity() {
    let problem = Problem {
        trusted: U | N,
        available: I,
        costs: [1; 4],
        active: false,
    };
    for invalid in [CASES[0], CASES[3], CASES[4]] {
        assert_eq!(
            problem.search(&CASES, |_| Evidence::Countermodel(invalid)),
            Outcome::Inconclusive(None)
        );
    }
    assert_eq!(
        problem.search(&CASES, |_| Evidence::Bounded(CASES[0])),
        Outcome::Inconclusive(None)
    );
    assert_eq!(
        problem.search(&CASES[..2], |required| check(&CASES[..2], required, false)),
        Outcome::Inconclusive(None)
    );
    assert_eq!(
        Case(Some(0), &[(0, true), (1, false), (1, true)]).facts(),
        N | I | F
    );
}
