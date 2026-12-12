# Conditional-proof fixtures

A self-contained corpus of adversarial cases for rewrites that are only valid **under premises**
(functional dependencies, keys, inclusions, disjointness, row conditions, cardinality), and a runner
that re-derives everything a case claims. It is part of epic #53 (issue #55) and is meant to be
imported by the rule work (#63, #64, #65 and others) before their rules exist.

| File | What it is |
|---|---|
| `tests/fixtures/conditional_proofs.json` | The data. Add cases here; no Rust needed. |
| `tests/conditional_fixtures/mod.rs` | Types, loader, executor, runner and the rule harness. |
| `tests/conditional_proofs.rs` | Tests of the corpus and of the runner itself. |

Everything runs with `cargo test -p kumosql-prover`. The only execution engine is the bounded evaluator
inside `kumosql-prover` (`kumosql_prover::eval`): no warehouse, no network, no DuckDB, no new crate.
Fixture data is tiny synthetic rows; diagnostics print nothing else.

## What a case records

```jsonc
{
  "id": "fanout-semi-join-to-inner-join",          // unique, kebab-case
  "category": "fanout",                             // fd_duplicate_rows | nullable_composite_key | filtered_parent
                                                    // | fanout | disjoint_branches | outer_join_null_extension | empty_input
  "validity": "valid",                              // valid: equal on every database meeting ALL premises
                                                    // invalid: some database meets ALL premises and results differ
  "why": "...",
  "rule_families": ["inclusion_join"],              // free tags so a rule can pick its cases
  "rewrite": { "original": "SELECT ...", "proposed": "SELECT ..." },
  "tables": { "t": { "columns": ["a", "b"] } },
  "premises": [{
    "id": "customers_id_unique",
    "kind": "unique_key",                           // functional_dependency | unique_key | not_null | inclusion
                                                    // | disjointness | cardinality | row_condition
    "description": "words, including NULL and duplicate semantics",
    "violation_sql": "SELECT ... returns zero rows exactly when the premise holds",
    "necessary": true,                              // default; false needs "unnecessary_reason"
    "in_prover_schema": true                        // also declared in "prover_schema" (see below)
  }],
  "prover_schema": { "tables": { ... } },           // optional ProverSchema JSON for the premises the current prover knows
  "instances": [{                                   // tiny databases
    "id": "duplicated-parent-key",
    "role": "witness",                              // support | witness | counterexample | edge
    "note": "why this database is here",
    "tables": { "customers": [[10], [10]] },        // omitted table = empty
    "violates": ["customers_id_unique"],            // premises this database breaks; the rest must hold
    "original": [[1]],                              // expected result bags (order irrelevant)
    "proposed": [[1], [1]]
  }],
  "execution": { "status": "supported" }            // default; see "Unsupported execution" below
}
```

Roles are claims the runner checks against executed results:

* `support`: satisfies every premise and the two queries agree (the premises are not vacuous).
* `witness`: violates the premises in `violates` and the queries differ. A *necessary* premise needs a
  witness that violates **exactly that premise**: that is the "witness when a premise is dropped".
* `counterexample`: satisfies every premise and the queries differ. An `invalid` case needs one.
* `edge`: anything else (for example a violated premise that does not matter for this rewrite).

The premise's `violation_sql` is its executable meaning. The runner runs it on every instance and fails if
`violates` disagrees, so a mislabelled fixture cannot pass. Write violation queries with NULL-safe
semantics (see the FD fixture: `COUNT(DISTINCT b) > 1` alone misses a group mixing a value and NULL).

## What the runner checks (`run_case`)

1. Structure: ids, references, required roles, expected bags present.
2. Each instance's `violates` list against the premises' `violation_sql`.
3. Each instance's expected result bags against the evaluator (as bags, not lists).
4. Each role against the executed results.
5. `valid`: no instance satisfying every premise differs; every necessary premise has a witness.
   `invalid`: some instance satisfying every premise differs.
6. The current prover is never contradicted by executed evidence: `prove_equivalent` must not return
   `Proven` with no premises when some instance differs, must not return `Proven` for an `invalid` case under its
   full premise set (when every premise is in `prover_schema`), and must not return `NotEquivalent` for a
   `valid` case under it. Its other answers (`Unknown`, or `Proven` for a valid case) are printed, not asserted:
   they change when rules land.

## Reusing the fixtures in a rule

In your test target (any file under `tests/`):

```rust
#[path = "conditional_fixtures/mod.rs"]
mod conditional_fixtures;
use conditional_fixtures::*;

#[test]
fn my_rule_is_sound_on_the_corpus() {
    let corpus = load_corpus();
    let (findings, skipped) = check_rule(&corpus, |case| {
        // Decide with YOUR rule, from case.rewrite.original/proposed and the premises you can use.
        match my_rule(&case.rewrite.original, &case.rewrite.proposed, &available_premises(case)) {
            Some(used) => RuleVerdict::Admits { assumes: used },  // premise ids the rule relies on
            None => RuleVerdict::Abstains,                         // never a failure
        }
    });
    assert_eq!(findings, vec![]);          // no admission refuted by an executed instance
    // `skipped` lists cases the evaluator cannot run: an admission there is unverified, not endorsed.
}
```

* `check_rule` fails an admission when some instance satisfies the premises the rule *assumed* and the queries
  differ. A rule that forgets a necessary premise (a duplicate-free branch, a NOT NULL key, a scoped parent) is
  therefore caught by the witness for that premise.
* Also assert what the rule **must** admit (`corpus.case("...")`, `corpus.for_rule_family("inclusion_join")`,
  `corpus.in_category(Category::Fanout)`), so abstaining everywhere does not pass.
* `case.premises[i].kind` and `.description` map to your fact types; `in_prover_schema` and `prover_schema` are the
  subset the current `ProverSchema` can express. Importing a fixture does not require a new fact model.
* Other helpers: `execute_case` (run a case, keep the results), `Case::refuting_instances`, `Case::database`
  (an `eval::Database` for a fixture instance), `run_corpus`/`assert_corpus_ok`.

## Adding a case

Add an object to `cases` in `conditional_proofs.json`; keep databases tiny. For each premise a rewrite needs, add a
witness that violates exactly it, plus a `support` instance. For an `invalid` case, add a `counterexample` that
satisfies every stated premise (and say in `why` what is missing). Run `cargo test -p kumosql-prover --test
conditional_proofs -- --nocapture`: the printed table shows each case's outcome and what the prover said.
`tests/conditional_proofs.rs` requires every category to keep both a valid and an invalid case.

Do **not** put real data, customer names or credentials in fixtures.

## Unsupported execution is not verification

`run_case` returns one of three outcomes:

* `Outcome::Verified`: every claim above was re-derived by execution.
* `Outcome::Unsupported { reasons }`: the evaluator refused (`EvalError::Unsupported`: `LIMIT`, window functions,
  `QUALIFY`, `UNNEST`, unknown functions, ...). **Nothing about the rewrite is verified**; the case is counted
  separately by `tally` and a rule admitted on it is only *skipped* by `check_rule`, never endorsed.
* `Outcome::Failed { problems }`: the fixture and the execution disagree.

Unsupported is never inferred silently. A case the evaluator cannot run must declare
`"execution": {"status": "unsupported", "reason_contains": "window functions"}` and then leaves its `original` and
`proposed` bags out. The runner fails if the evaluator refuses a case declared supported, if a declared-unsupported
case now runs (a stale label), or if it is refused for a different reason. A runtime error (for example division
by zero) is a failure, not an unsupported outcome. Premise checks (`violation_sql`) must always be executable.

Currently unsupported: `fd-row-number-latest-row-per-key` (a `ROW_NUMBER()` window function; kept as the target
for functional-dependency tie determinism, #65). It becomes verifiable once the evaluator models window functions
or a runner backed by an executing engine is plugged in; then remove its `execution` declaration and add bags.

## Limits

* The evaluator models a subset of BigQuery (see `kumosql_prover::eval`). Corpus databases are tiny and chosen by
  hand: agreement on them is evidence, not a proof; a refutation is a real counterexample.
* Counterexamples refute a claim; their absence never establishes one (epic #53).
* Premises are executable predicates over one database. Hypotheses, provenance, freshness and scope of a fact
  (#54, #57) are out of scope here.
