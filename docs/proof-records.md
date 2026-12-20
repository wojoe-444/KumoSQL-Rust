# Proof records, replay, work budgets and the proof cache

A proof result says what it found. A *record* says what produced it, so that someone else can audit
it, check it again later, or stop a long search at the same place every time. Everything here runs
locally and offline. The only files written are the ones you ask for: a record (`prove --record`)
and a cache folder (`reduce --proof-cache`, `minimize --proof-cache`).

## What a proof result carries

Every `kumosql prove` report has a `record` (`kumosql/proof-record/v1`, defined under
`$defs/proofRecord` in `kumosql schema prove`):

| Field | Meaning |
| --- | --- |
| `kumosql_version`, `kumosql_commit` | The build that made the result. The commit is the `HEAD` of the source checkout the binary was built from, read with `git rev-parse` by the build script (offline, read-only). It is `null` for a build from a packaged crate, from a source tree without `git`, and when a packager sets no `KUMOSQL_GIT_COMMIT`. Uncommitted changes are not marked. |
| `status`, `method` | The result and how it was decided. |
| `rule_ids` | The rules that fired, in the order they first fired. `fd/...` are the functional-dependency rewrites that made the pair comparable. `canonical/...` are the canonicalizer's steps. Only a proof reports them. |
| `facts` | The facts the proof used, each with its `source`: `declaration`, `assertion`, `warehouse` or `hypothesis` for a contract fact (its `fact1:` ID), `schema` for a table of the schema file that either query reads (`schema:<table>`). |
| `assumptions` | What the proof assumes besides its facts. |
| `left_fingerprint`, `right_fingerprint` | SHA-256 of the two normalized queries. Equal fingerprints are what a canonical proof is. |

A rule ID is the rule's name in the source (`canonical/double-negation-removed`). It changes only if
the rule is renamed, and a record names the version it came from. The report's record never holds
query text.

## Writing a record and replaying it

```sh
kumosql prove "$left" "$right" --contracts fd.json --schema schema.json --record proof.json
kumosql replay proof.json
kumosql replay proof.json --contracts fd.json --schema schema.json
```

`--record FILE` writes the record **with its inputs**: both queries as written, the contract
manifest and the schema the proof ran under. A record file therefore contains SQL (and identifiers
from your declarations). Writing one is always your explicit choice, the command never writes it
otherwise, and it refuses a path whose folder is missing or that is not a regular file. The file is
the one thing the command writes. Treat it like the queries themselves.

Inputs are embedded, not referenced by path and hash, so a record is one file that replays anywhere,
holds no absolute paths and never goes stale because a file moved.

`kumosql replay RECORD` re-proves the pair with this build, from the embedded queries and
declarations, and prints `kumosql/replay/v1` (the exit status is 0 for either verdict):

| `verdict` | `reason_code` | When |
| --- | --- | --- |
| `still_holds` | `reproduced` | Same status and the same two fingerprints. |
| `invalidated` | `facts_not_declared` | A fact the proof used is not declared any more (or its table left the schema). `missing_facts` lists them. |
| `invalidated` | `status_changed` | The pair now has another status. |
| `invalidated` | `fingerprints_changed` | The normalized queries are not the ones the record names (the prover changed). |

`--contracts` and `--schema` replace the recorded declarations with the current ones. That is how a
changed declaration invalidates a record: edit or remove the declaration in your manifest and replay
against it. A declaration that was disabled counts as removed. `version_changed` says this build is
not the one that made the record (the pair is proved again by this build, so a different version is
a note, not a verdict), and `rules_changed` that a different set of rules fired. The report holds no
query text.

## Records of per-output proofs

A `reduce`, `minimize`, `verify` or `apply-plan` report lists a proof for each output it proved
(`checks`, `outputs` or `proofs`), and `consolidate` reports one for the folded table. Each proved
entry carries a `record` (`kumosql/output-proof-record/v1`, `$defs/output_record` in those schemas):

| Field | Meaning |
| --- | --- |
| `kumosql_version`, `kumosql_commit` | The build that made the proof, as in a `prove` record. |
| `method` | `direct`, `composed` or `consolidation`. |
| `assumptions` | What the proof assumes. |
| `before_fingerprint`, `after_fingerprint` | SHA-256 of the output's SQL as the project had it and as the candidate has it. |

The record is part of the report: nothing is written for it and it holds no SQL. If either text
changes, so does a fingerprint and the record no longer applies. It is not replayable with
`kumosql replay`: the proof also read the models upstream of the output, so only a fresh run
re-proves it. An output that was not proved (unchanged, unknown) has no record.

## Deterministic work budgets

A wall-clock limit cuts a long search at a different place on a slower machine. A **work budget**
counts units of prover work instead: the steps the canonicalizer, the predicate search, the bounded
evaluator and the exact-arithmetic code take (`kumosql_prover::work::tick`). Equal inputs and an
equal budget stop at the same step.

```sh
kumosql reduce project --keep sales_daily --work-budget 50000
kumosql minimize tables.json --protect report --work-budget 50000
```

`minimize` takes the same two flags; its report adds `work_budget` and `work_units` and, with a
cache, `proof_cache`.

- The budget covers the rewrite search of `reduce`. The search stops with `stopped: "work limit"`
  and keeps what it had proved. A proof the budget cut short is `unknown`, never a proof, and its
  call counts under `timed_out`. The final proof of the patch is not budgeted, so a reduced project
  is still fully verified.
- The report adds `work_budget` and `work_units` (what the search used). `--max-attempts` counts whole prover checks instead and, with `--resume`, makes an interrupted search resume exactly ([composed proofs and resuming](cli.md#reduce-composed-proofs-and-resuming)).
- Candidate moves are tried in a fixed order: cheaper resulting projects first, ties broken by
  the move's name. The same inputs and budget therefore give the same moves and the same patch.
  Output is byte-identical except `seconds`, which is wall-clock time. Leave `--max-seconds` at a
  value the search does not reach: a time limit that is reached makes the result depend on the
  machine again.
- The counterexample trial loop counts one unit per trial. Optional backends that run outside the
  canonicalizer and the search (an external solver) are not counted. In Rust, `ReduceOptions::work_budget` and `MinimizeOptions::work_budget` do the same, and
  `work::with_budget` or `work::scope` put a budget around any prover call. Nested scopes draw
  from one budget.

## The proof cache

```sh
kumosql reduce project --keep sales_daily --proof-cache ~/.cache/kumosql-proofs
kumosql minimize tables.json --protect report --proof-cache ~/.cache/kumosql-proofs
```

`--proof-cache DIR` remembers *proofs* in `DIR` (created if missing) across runs. Nothing is cached
without the flag, and the folder is wherever you point it: never inside the analyzed project unless
you say so. The report adds `proof_cache` with `lookups`, `hits`, `misses`, `stored` and `hit_rate`.
A second run on an unchanged project answers from the cache.

- **Key.** SHA-256 of the KumoSQL version and commit, both queries as written, every option that
  can change a proof, and the whole declared schema (keys, NOT NULL columns, foreign keys and
  dependencies are the facts a proof may use). Change a query, a fact or the build and the key
  changes, so a stale entry is never read. An entry also records its version and commit and is
  ignored when they differ from this build's.
- **What is stored.** Only unconditional proofs that nothing cut short. Hashes, the method, the
  reason, the assumptions (which can name tables and columns) and the rule names. No SQL text.
- **Budgets.** An entry records the work its proof took. A hit counts that work against the budget,
  and an entry that would not have fit in the remaining budget is not used, so a run under a budget
  stops at the same place with a cold or a warm cache.
- **Trust.** Entries are not signed. Keep the folder as private as the project: whoever can write
  to it can make a run believe a proof.

The cache is for the `reduce` and `minimize` rewrite search and its verification. In Rust, give
`ReduceOptions::proof_cache` or `MinimizeOptions::proof_cache` an `Arc<ProofCache>`, or call
`ProofCache::prove` in place of `prove_equivalent`.
