# Facts and derivations

`kumosql-facts` (`kumosql::facts`) is the shared representation of warehouse guarantees: what must be true of a table, where that guarantee came from, and what else follows from it. It is plain data. It does not load projects, run SQL or search for proofs, so Dataform loaders, standalone manifests, Rust builders and provers all feed and read the same types. It makes no network calls and touches no files.

```text
cargo run -p kumosql-facts --example standalone
```

## Fact kinds

Every fact is about the **bag** of rows of one or more relations, restricted by a **scope**: the rows of a relation for which the scope filter is `TRUE` (the `WHERE` rule, so `FALSE` and `UNKNOWN` rows are out of scope).

| Fact | Builder | Holds when |
| --- | --- | --- |
| Row predicate | `Fact::row_predicate(rel, pred)` | every in-scope row makes `pred` `TRUE`, or with `.unknown_permitted()` not `FALSE` |
| Unique | `Fact::unique(rel).columns([..])` | no two in-scope rows agree on the key under the chosen null matching |
| Non-null | `Fact::not_null(rel, col)` | no in-scope row has `NULL` in `col` |
| Inclusion | `Fact::inclusion(child, [..]).references(parent, [..])` | each in-scope child tuple occurs among the in-scope parent tuples |
| Functional dependency | `Fact::functional_dependency(rel, [det], [dep])` | in-scope rows that agree on `det` agree on `dep` |
| Disjoint keys | `Fact::disjoint_keys(left, [..]).from_keys_of(right, [..])` | no in-scope left key tuple agrees with an in-scope right key tuple |
| Column agreement | `Fact::column_agreement(child, [k]).references(parent, [k]).same_columns([..])` | joining in-scope child rows to in-scope parent rows on the keys (SQL `=`), each child payload column `IS NOT DISTINCT FROM` the parent's |
| Custom | `Fact::custom("vendor/kind")` | defined by the owner of the kind |

### Semantics that matter

- **Comparison and NULL.** `Matching::Sql` is `=`: a tuple with a `NULL` agrees with nothing, so it neither conflicts in a key nor needs a parent (SQL `UNIQUE`, `MATCH SIMPLE`). `Matching::NullSafe` is `IS NOT DISTINCT FROM`: `NULL` agrees with `NULL` (`GROUP BY`, Dataform `uniqueKey`). Unique facts default to `NullSafe`, inclusions to `Sql`. Null-safe uniqueness implies SQL uniqueness, not the reverse.
- **Dependent agreement is always null-safe.** A group that mixes `NULL` and a value violates a functional dependency, the case `HAVING COUNT(DISTINCT b) > 1` misses.
- **Predicate truth.** Predicates evaluate under Kleene three-valued logic (`Truth`). `UnknownHandling::Violates` (default) requires `TRUE`; `Permitted` only forbids `FALSE`, which is how a Dataform `rowConditions` assertion and a SQL `CHECK` behave. A passing `Permitted` check does not prove non-nullness. `IN` follows SQL: a `NULL` on either side yields `UNKNOWN` unless a value matches. Errors (missing column, comparing different types) are errors, never `UNKNOWN`.
- **Multiplicity.** Duplicates are legal unless a unique fact forbids them. A functional dependency holds on identical duplicate rows and does not imply uniqueness. Inclusion is **set** inclusion by default; `.bag()` requires each tuple to occur in the child no more often than in the parent. Mutual inclusion does not imply uniqueness.
- **Both sides of an inclusion carry a scope.** Filtering the child keeps an inclusion true; filtering the parent may break it.
- **Disjoint keys are a set property and symmetric.** Duplicates inside one side are allowed, and a fact and its mirror image have one identity. Filtering either side keeps it true. Under `Sql` matching a `NULL`-containing key is never shared, so `NULL` keys may occur on both sides; `NullSafe` forbids that too. It defaults to `Sql`, like the [disjoint-keys check](relational-checks.md) that establishes it (`DisjointKeysCheck::fact`).

- **Column agreement is a join-shaped equality.** A relation that carries copies of a parent's columns (`orders.(location_id, region)` beside `locations` keyed by `location_id`) states that the copies match. The default `AgreementMode::LeftJoin` compares every in-scope child row with what `child LEFT JOIN parent` supplies, so a child row without an in-scope parent (a `NULL` key included) must have only `NULL` payload columns; `.matched_only()` compares only matched pairs. When several parent rows share a key, each one must agree. The fact says nothing about existence or fan-out: replacing a join with the child's own columns also needs the parent key unique, and for an inner join an inclusion. Its violation check is a `LEFT JOIN` (or `INNER JOIN`) whose `WHERE` lists `child.col IS DISTINCT FROM parent.col`; the parent scope stays in `ON`. Contract manifests declare it as `column_agreement`, and the assertion miner reads `child LEFT JOIN parent ON keys WHERE child.a IS DISTINCT FROM parent.a [OR ...]` back into it (with `OR parent.key IS NULL`, also an inclusion). Propagation does not carry it yet.

`Fact::check(&Instance)` is the executable specification of the above: it replays a fact on small in-memory rows and returns violations as relation, row indexes and reason. It never reports row values.

## Identity

`Fact::id()` is a `FactId` (`fact1:` plus 128 bits of SHA-256) over `Fact::canonical_text()` of the **normalized** fact. Normalization sorts and deduplicates columns, flattens and orders `AND`/`OR`, rewrites `>`/`>=` as `<`/`<=`, orders symmetric comparisons, removes double negation, and keeps inclusion column pairs aligned. Origin, evidence, verification state and freshness are **not** part of identity; layers above attach those by `FactId`. Changing the canonical text of an existing kind is an identity break and requires a new prefix.

## Derivation graph

`FactGraph` holds facts keyed by id. A fact is **given** (`assume`) and/or has derivations (`derive(conclusion, rule, premises)`), each recording a rule name and exact premise ids. Alternatives accumulate; adding the same derivation twice is a no-op.

- **Support.** A fact is supported when it is given, or some derivation has only supported premises. `supported_without(&[disabled])` and `lost_without(&[disabled])` answer "which proofs are lost if this contract is switched off?"; a fact with a surviving alternative is not lost.
- **No circular support.** A derivation that would make a fact depend on itself, directly or through other facts, is refused with the cycle, even if the fact is also given elsewhere. Deserialization applies the same rule and also rejects mismatched ids and unknown premises.
- **Explanations.** `explain(id)` lists the proof closure once per fact, premises first, with every alternative derivation and exact premise step numbers, in a deterministic order. A diamond shows its shared premise once. `render()` gives text; the struct is serializable.

Serialized graphs use the schema `kumosql/facts/v1`, with facts sorted by id.

## Evidence, admission policies and conflicts

The graph records claimed dependencies. Structural support alone gives no proof authority. It does not say whether a given fact deserves to be believed. That is the job of the **side table** `EvidenceTable`, keyed by `FactId` and kept out of fact identity, and of `admit`.

```rust
use kumosql::facts::*;

let mut graph = FactGraph::new();
let mut evidence = EvidenceTable::new();
let pk = Fact::unique("orders").columns(["order_id"]).build()?;
graph.assume(pk.clone())?;
evidence.attach_to(&pk, Evidence::asserted("assertions/orders_pk")
    .observed(Observation::passed(pk.id(), Timestamp::from_unix_seconds(1_700_000_000))
        .with_population(Population::NonEmpty)))?;

let ctx = AdmissionContext::new().at(Timestamp::from_unix_seconds(1_700_000_600));
let policy = SelectionPolicy::strict().with_max_observation_age(86_400);
let report = admit(&graph, &evidence, policy, &ctx);
assert!(report.authorizes(&pk.id()));
println!("{}", report.explain(&graph, &pk.id())?.render());
# Ok::<(), Box<dyn std::error::Error>>(())
```

Logical derivation, enforcement, declaration and observation are separate dimensions:

| Dimension | Where | Values |
| --- | --- | --- |
| Derivation | `FactGraph` | given, or derived by a rule from exact premises |
| Declaration | `Evidence::origin` | `Declared`, `Asserted`, `Warehouse`, `Hypothesis` |
| Enforcement | `Evidence::enforcement` | `None`, `Detective`, `Enforced` |
| Observation | `Evidence::observations` | `Passed`, `Failed`, `Inconclusive`, with the **fact actually checked**, snapshot, time and population (`Empty`, `NonEmpty`, `Unknown`) |
| Freshness | `Evidence::expires_at`, observation time, `SelectionPolicy::max_observation_age_seconds` | judged against the caller's clock; the crate never reads one |

### Policies

`SelectionPolicy::default()` selects `analysis` with a one-day observation window.
Supply the clock with `AdmissionContext::at`. Adjust the window with
`with_max_observation_age(seconds)`. For example, a matching pass from 61 seconds
ago under `SelectionPolicy::analysis().with_max_observation_age(60)` leaves a
`stale_observation` assumption on the fact and its dependent conclusions.
`SelectionPolicy::strict().with_max_observation_age(60)` excludes that pass.
The explicit `strict()` constructor alone retains its unlimited age window.

| Policy | A given fact is admitted when | Assumption left |
| --- | --- | --- |
| `analysis` | as strict, or a pass qualifies in every respect except age | the stale fact still holds |
| `strict` | the warehouse enforces it, or a passing check of exactly this fact is applicable, fresh and non-vacuous | none |
| `contractual` | as strict, or a live declaration or assertion stands behind it | the unverified claim, plus why (stale, other snapshot, mismatched check, ...) |
| `snapshot` | a passing check of exactly this fact ran on the context snapshot. Enforcement alone does not speak for a past snapshot | none, but the result is valid for that snapshot only |
| `exploratory` | anything not disabled or refuted: hypotheses, expired and unevidenced claims | every one of them; `authorizes` is always false |

Under every policy a **failed** check of the fact excludes it, a **disabled** source is ignored, and a check that covered **another fact or scope**, ran on **another snapshot**, is **stale**, **inconclusive**, or passed over **no rows** is never counted as verification. A hypothesis stays a hypothesis even if a check passes. With several evidence records for one fact, the best qualifying record admits it, but a failed check in any live record excludes it.

`AdmissionReport::authorizes(id)` is the only "this is established" answer: admitted, a non-exploratory policy, and an alternative that assumes nothing. Everything else is conditional (`Decision::conditions`) or a suggestion.

A pass needs `Population::NonEmpty`. The default `Unknown` is inconclusive. The caller attests that the check covered the entire claimed scope. A sample cannot verify a broader claim. With a supplied clock, future passes never qualify, even without an age limit or on an immutable snapshot. Without a clock the caller accepts the observation time unless an expiry or applicable age limit requires one. Snapshot selection ignores age limits.

Pinning a snapshot with `AdmissionContext::on_snapshot` makes it the subject of the proof under every policy. Current enforcement cannot verify that snapshot. A given needs a qualifying pass on that exact snapshot for unconditional support. Contractual and exploratory selection may still carry an unverified claim as an assumption. Pinning alone leaves the policy's age and failure rules unchanged.

An exact failure from an enabled source blocks the conclusion before consistency checks and propagation, even for derived-only facts or multiple paths. Only snapshot policy ignores a failure explicitly tied to a different known snapshot. A missing snapshot cannot establish that exception. Expiry and age limits on positive evidence never erase a violation. Positive records can seed only given facts.

Snapshot policy requires a nonblank context snapshot for every decision, including premise-free filter guarantees. Supply a complete, trusted evidence table for the proof. The graph must resolve each applicable failed check to its fact. A fact ID alone cannot identify the scope or predicate. An unresolved failure excludes all claims with `unresolved_evidence`. The same safeguard applies to an unresolved qualifying input when checking predicate failures, because it could hide a contributor. Disabled records and failures known to belong to another snapshot under snapshot policy do not trigger this safeguard.

Admission also excludes each graph fact that alone implies the failed fact under the checked conjunction rules below. For example, a failed `NOT NULL(x)` rules out both `x IS NOT NULL` and `x IS NOT NULL AND y IS NOT NULL` in the same scope. The latter cannot support even its `y` conjunct, though independent evidence for `y` survives.

A failed conjunction does not identify the false conjunct. If qualifying givens together cover all its terms in the exact same scope, admission withholds every given supplying any required term. A `Conflicting` reason lists the failed fact IDs. These evidence conflicts appear in decisions, separately from the row consistency report. Incomplete coverage leaves the individual claims alone.

For example, if a check of `X AND Y` fails, qualifying `X` and `Y AND Z` are withheld together. This also removes support for `Z` extracted from the latter, even through several steps. An independent `Z AND W` can still establish `Z`. Within one report, even combining separately admitted facts cannot reconstruct a failed conjunction under these rules. Recompute admission over all inputs before combining facts from different reports.

Every checked edge copies terms from its premises. Indexing the qualifying givens by scope and term therefore covers all derivation depths without enumerating proof combinations. The additional pass uses ordered map lookups per term plus visits to matching sources for fully covered failures, with storage for the index and distinct source–failure pairs. It may withhold redundant sources, including conditional claims or claims with stronger evidence, because it cannot choose which contributor to trust. All failures use the same pool after individual exclusions and before row consistency removals.

### Inheritance and alternatives

Treat every graph edge as untrusted provenance, including edges loaded from JSON. Under all policies, admission checks the normalized facts independently of the rule name. It can combine or extract conjuncts of row predicates requiring TRUE, including the equivalence of `NOT NULL(x)` and `x IS NOT NULL`. Relations and scope filters must match exactly. Each premise must supply a requested conjunct. Every requested conjunct must be present. Zero-premise edges, weaker UNKNOWN semantics and unsupported rules get `UncheckedDerivation`.

Projection, filter, grouping, union and join propagation need independent validation against the actual operation and bindings. A graph alone cannot establish those transformations. Keep their provenance for inspection and replay the operation with admitted inputs before extending the checker. Evidence, context and enforcement declarations are caller trust inputs. Recompute admission locally from trusted inputs before using a serialized report, which is only a record of a prior decision.

A derived fact is admitted when a checked derivation has only admitted premises and no applicable failure blocks the conclusion, and it inherits **every** outstanding assumption of those premises. Alternative derivations stay alternatives: `Decision::conditions` lists the minimal assumption sets, the fact holds if any one holds, and an assumption-free alternative makes it unconditional (supersets are dropped). At most `MAX_ALTERNATIVES` are kept per fact; dropping one never over-claims, and `Decision::truncated` says it happened. Circular justification cannot arise: the graph refuses it, and a fact whose own evidence failed cannot be rescued by something derived from it.

`AdmissionReport::explain(&graph, id)` shows, for every fact under the target, its status, the reasons it was admitted, excluded or withheld (`ReasonCode`, evidence label, the other facts involved), the assumptions it rests on, and each derivation with whether it provides checked support for the admitted conclusion.

### Contradictions, vacuity and withheld conclusions

Admission checks consistency before it recomputes final support. During plan replay it checks qualifying sources and independently reconstructed exports together. A checked same-scope derivation can only rearrange existing conjuncts, so adding or deleting such a node cannot change this input. Reconstructed exports supply no positive support.

Within each exact scope the checker splits strong constraints and the filter at top-level ANDs, deduplicates terms and groups them by shared columns, including indirect connections. OR and NOT stay intact. For example, `k IS NOT NULL`, `a IS NOT NULL` and `k IS NULL OR a IS NULL` cannot all hold on a row. No conjunction node is needed. An independent claim about `b` stays separate. The checker flags every contributor to an impossible group, which can include redundant constraints. It does not search subsets for a minimal conflict.

Each group has a budget of 256 alternatives. Admission withholds contributors to an over-budget group with `ConsistencyLimit` and recomputes dependent support. Exhaustion alone establishes neither conflict nor vacuity, so the standalone `check_consistency` report lists only proven findings.

* **Conflict**: facts that cannot all be true of a **nonempty** population: an impossible range (`x > 5 AND x < 3`, also `x > 5 AND x < 6` over `INT64`), `NOT NULL` against `IS NULL`, two row predicates on overlapping scopes, an inclusion into a parent scope that can hold no row. Nonemptiness comes from `AdmissionContext::with_nonempty(scope)` or a passing observation recorded with `Population::NonEmpty`; a hint matches a fact scope when relation and normalized filter are equal. Conflicting facts are **withheld**, and so is every conclusion whose every support goes through them. A conclusion with a surviving alternative stays admitted.
* **Vacuity**: the same contradiction without a known nonempty population, or a scope that can contain no row. The facts hold only because nothing is in scope. They are admitted but carry a `VacuousPopulation` assumption that flows to what depends on them, and are listed in `AdmissionReport::consistency.vacuities`, apart from conflicts. A vacuous passing observation is never verification.

**Limits of consistency checking.** The check is one-sided and bounded. It can prove "no row can satisfy this", never "this is consistent": `Satisfiability::NotRefuted` only means no direct contradiction was found. It handles column-versus-literal comparisons, `IS [NOT] NULL`, `IN`/`NOT IN`, `AND`/`OR`/`NOT` (expanded to at most 256 alternatives), whole-number range tightening, a column against itself, and a column comparison next to its complement. It does **not** handle transitive column-to-column order, mixed value types in one column (left alone), joint checks beyond pairs across distinct scopes, row predicates that permit `UNKNOWN`, uniqueness or functional dependencies, custom facts (beyond their scopes), or any live data. Pairwise checking is quadratic in the number of row constraints per relation. A missed contradiction means a proof may rest on inconsistent premises; callers who need more run a solver over the same facts.

### Privacy

Explanations contain fact descriptions, evidence labels and structural text, never row values. Labels are caller-chosen: use an assertion or file name, not data, and never credentials. Admission performs no I/O and reads no clock.

## Propagation

`kumosql_facts::propagation` carries facts through query structure. It is **independent of project loading**: a query is described as data (`Step`: `Project`, `Filter`, `Group`, `Union`, `Join`, `Opaque`, naming relations, column maps and predicates), so this crate never reads SQL, a project or a catalog. The bridge that turns parsed queries and lineage into steps lives in `kumosql_pipeline::fact_propagation` (`plan_query`, `plan_pipeline`, `propagate_pipeline`).

Each rule records `derive(conclusion, rule, premises)` in the `FactGraph`. Use `lost_without` and `explain` to inspect structural dependencies. Every input fact of a step is either a premise of a recorded derivation or listed in `PropagationReport::dropped` with a `DropReason` (`code()` is stable): `hidden_column`, `opaque_expression`, `transformed_value`, `parent_filter_may_destroy_inclusion`, `not_preserved`, `scope_not_carried`, `branch_missing`, `branches_not_disjoint`, `join_not_modeled`, `join_fanout`, `join_may_drop_rows`, `join_null_extension`, `join_input_absent`, `incremental_boundary`, `unmodeled_step` and others. Unknown over wrong: anything not proven to carry is dropped.

| Step | Carried | Dropped or weakened |
|---|---|---|
| Project | facts whose columns all survive unchanged (renames, aliases), including either side of a disjoint-keys fact; through a `Transformed` column, keys and determinants when it reflects identity (and is null-faithful for SQL matching), non-null when it is null-faithful, dependents when it preserves identity | any fact reading a hidden column or an opaque expression; row predicates, scopes, inclusions and disjoint keys through a transformed column (`transformed_value`) |
| Filter (`WHERE`, `QUALIFY`, `LIMIT`, `DISTINCT`) | keys, FDs, non-null, disjoint keys (either side); row predicates strengthened by the condition; null-rejecting conditions add non-null; `col = literal` adds a constant-column FD; inclusion with the filtered relation as the **child** | inclusion with the filtered relation as the **parent**, unless the filter is exact, reads only parent key columns and each conjunct already holds on the child side |
| Group (`GROUP BY`, global aggregate) | key uniqueness (null-safe); non-null and FDs among keys; bag inclusion weakens to set | anything reading an aggregate or a hidden key |
| Union (`ALL`, `DISTINCT`) | non-null (all branches); disjunction of row conditions; uniqueness only with unique branches **and** provable pairwise disjointness on the key (contradictory row conditions or a disjoint-keys fact, see below); inclusion as child (all branches, set) or parent (one branch); `DISTINCT` adds all-column uniqueness | FDs, scoped and custom facts; bag inclusion into `UNION DISTINCT`; disjoint-keys facts that do not separate two branches on columns the union keeps |
| Join (`INNER`, `LEFT`, `RIGHT`, `FULL`, `CROSS`, semi, anti) | each input's facts renamed; on a null-extended side, row predicates and non-null are **guarded** (`key IS NULL OR P`), uniqueness is null-extended; inclusions as child (bag becomes set under fanout) or as parent when every row is kept; a key of one side stays a key only when the other side is unique on the equated columns (`JoinRule`) | facts mentioning a hidden column; with a fanout the left key (`join_fanout`); an unmodeled residual disables coverage (`join_may_drop_rows`, `join_null_extension`, `join_input_absent`) |
| Opaque (incremental models, `INTERSECT`/`EXCEPT`, `ROLLUP`, `UNNEST`, pivots, table functions, recursive CTEs, unresolved lineage) | nothing | everything |

The driver orders steps by the relations they read, skips cycles and relations with several producers (`SkippedStep`), and still runs steps downstream of them. Soundness is tested against the reference evaluator on random executed plans (`tests/propagation_soundness.rs`, including tests that show the harness catches an unsound rule) and against the #55 fixture corpus (`kumosql-pipeline/tests/fact_propagation_fixtures.rs`).

### Unions and partitions

A union is unique on a key exactly when every branch is unique on it **and** every pair of branches is separated on it. Neither premise implies the other: disjoint branches can repeat a key inside one branch, and unique branches can share a key. `union/unique_disjoint` derives the key only with both, and records every premise: one unique fact per branch, and per pair of branches either the contradictory row conditions or the disjoint-keys fact that separates them (plus non-null facts when it upgrades the matching). `lost_without` on any of them loses the key.

A disjoint-keys fact separates two branches when:

- both sides are branches of the union (a fact about one branch, or a branch and another relation, is dropped with `not_carried_by_step`), and both are unscoped (`scope_not_carried`);
- every key column is selected by the union (`hidden_column`: disjointness on `(id, region)` says nothing once `region` is dropped), and lands in **the same output column** on both sides (`branches_not_disjoint`: the union compares rows by position, not by source name);
- those output columns lie inside the candidate key. A disjoint-keys fact on a partition column also extends each branch key: shards unique on `id` and disjoint on `region` make `(id, region)` a key of the union.

`NULL` semantics follow the weakest premise. A SQL disjoint-keys fact lets `NULL` keys occur on both sides, and a SQL key lets one branch repeat a `NULL` key, so the result is a SQL key. Either becomes null-safe when the branch has non-null facts for its key columns, which are then premises too. Contradictory `TRUE`-required row conditions separate null-safely.

`propagation::union_all_equivalence(step, facts)` answers whether `UNION ALL` of the branches already equals `UNION DISTINCT`: `Proven` with a null-safe key of the `UNION ALL` output and its exact premises, or `Withheld` with what is missing and why each unused fact fell short. A null-safe key means no two rows are identical, so `DISTINCT` removes nothing. It does not rewrite SQL; a caller still needs admitted premises (see below) before dropping a `DISTINCT`. The Lean model is [`UnionPartition.lean`](../experiments/lean-joins/README.md#union-partitions-409).

### Admission with a trusted plan

`FactGraph::supported` describes structural reachability. Plain `admit` cannot establish cross-relation transfers or premise-free filter guarantees. To replay a subset of the table above, supply the current resolved plan independently of the recorded report.

```rust
let trace = Propagator::new().run(&plan, &mut graph);
let decisions = trace.admit_with_plan(&plan, &graph, &evidence, policy, &ctx);
```

The caller vouches for relation identities, resolved columns, types and the plan's correspondence to the actual query. Keep the plan and predicates local. The report stores a versioned SHA-256 digest of the entire serialized plan. Changing even an unrelated step invalidates replay. Missing fingerprints, cycles and duplicate producers disable replay. The digest detects stale input and provides no authentication. Replay separately checks the scheduled step, exact graph edge, scopes, column bindings, matching semantics and conclusion. Unsupported edges receive no extra authority. Independent support can still qualify.

Replay carries all-row uniqueness and non-null facts through complete filters without deduplication and projections containing only direct bindings with unique output names. A projection with a transformed or opaque binding is not replayed, so facts carried through a cast receive no extra authority from the plan. It can establish the exact TRUE filter predicate and non-nullness from strict comparisons or explicit IS NOT NULL in positive conjunctions. A filter guarantee needs a matching recorded edge. Evidence stays on its original fact. Admission rechecks policy, failures and conflicts, and carries each surviving path's assumptions. Use `authorizes` for unconditional decisions.

For contradictions, vacuity and joint failures, admission independently follows non-null columns and filter guarantees through the supported plan steps. A missing report record, graph edge or intermediate node cannot hide those contributions. Qualifying evidence on a resolved fact counts as a possible contributor even if the graph omitted its given flag and no check failed. These additional claims can only withhold support or require a vacuity assumption. They cannot create decisions or authorize missing edges. Regenerate reports created before the v3 replay digest.

Pass a complete, trusted evidence table scoped to this proof. With `admit_with_plan`, the graph must resolve every qualifying evidence ID even when there are no failed checks. An ID alone cannot identify which claims might conflict, so an unresolved qualifying input excludes all claims with `unresolved_evidence`. Disabled records and positive records that do not qualify under the selected policy do not trigger this safeguard. Intermediate facts without evidence need no graph node for conflict reconstruction.

This is a bounded precursor to #106. It excludes scoped transfers, expression projections, partial filters, grouping, unions, joins, dependencies and inclusions. It does not bind SQL, schema or comparison options outside the plan. Rebuild the trusted plan after those change. Bump the replay digest domain on rule corrections and regenerate reports. Serialized decisions are for inspection only. Rerun admission for each new context.

### Joins

`propagation::JoinRule` (the default join rule) and `propagation::JoinAnalysis` share one analysis of a `JoinStep`. A `JoinStep` carries the equi pairs, the one-sided `ON` conjuncts (`left_condition`, `right_condition`, input column names), an optional cross-side residual, and the kind. No new fact kind is needed: coverage is an `Inclusion` plus non-null child columns, "at most one match" is a `Unique` on the equated columns of the other side, and conclusions are ordinary derivations with exact premise ids.

`JoinAnalysis` answers, per side, with the supporting facts and the first missing premise:

- `matches(side)` returns separate lower (`Zero`/`Scoped`/`AtLeastOne`) and upper (`Unbounded`/`AtMostOne`) bounds, and `cardinality(side)` returns `ZeroOrOne`, `ExactlyOne`, `OneOrMore` or `Unknown`;
- `preserves_rows(side)` (can the join drop rows of this input?), `avoids_fanout(side)` (can it duplicate them?), `avoids_null_extension(side)`, `preserves_grain(side)` and `grain(side)`;
- `output_keys()` lists keys of the output, and `explain()` renders structure only, never row values.

Soundness rules: both sides are tracked; a left join can duplicate left rows; facts on a null-extended side are guarded unless an inclusion collapses the outer join to an inner join; a parent filter in `ON` must be contained in the inclusion's parent scope; inclusion is not uniqueness and mutual inclusion is not uniqueness; `NULL` keys never match, so coverage needs non-null child columns. Soundness is tested against an independent executor on random joins of every kind (`tests/join_soundness.rs`, trial count via `JOIN_TRIALS`, including a test that shows the harness catches an unsound rule) and against the #55 fixture corpus.

Unsupported (nothing is concluded): composing inclusions, non-emptiness (so cross joins preserve nothing), functional-dependency-based uniqueness, equalities other than `=`, alias closure of equated keys, `NOT IN` as an anti join, and anti joins claiming row preservation. The pipeline bridge splits `ON` conjuncts into equi pairs, one-sided conditions and residual text, and emits semi and anti steps from the subqueries described below.

### The SQL bridge: value transformations and subqueries

`kumosql_pipeline::fact_propagation` describes two more shapes as steps. Both are conservative: anything outside the supported subset keeps the previous behavior (an opaque binding or an unknown sub-bag) and the plan notes say why.

**Value transformations (#419).** A select item that is a function of one column becomes a `ColumnSource::Transformed` binding carrying a `ValueTransform`: the function's name and three guarantees (`preserves`, `reflects`, `null_faithful`) taken from `kumosql_prover::comparison::Transform::transfer` (see [comparison guarantees](comparison-guarantees.md)). The facts crate only reads the guarantees, so it keeps no dependency on the prover or on SQL. The input domain is the declared type of the base column in the source schema, followed through aliases, CTEs, derived tables, filters and join aliases. A model column or an undeclared source has no declared type, so every guarantee is unknown.

| Select item | Input type | Keys and determinants | Non-null | Dependents |
| --- | --- | --- | --- | --- |
| `CAST`/`SAFE_CAST(x AS NUMERIC or BIGNUMERIC)` | `INT64`, `NUMERIC` (exact widening) | carried (`project/unique_transformed`) | carried | carried |
| `CAST(x AS T)` with `x` already of type `T` | any of `INT64`, `NUMERIC`, `BIGNUMERIC`, `FLOAT64` | carried | carried | carried |
| `CAST(x AS FLOAT64)` | `INT64` | dropped: 2^53 + 1 rounds to 2^53 | carried | carried |
| `LOWER(x)`, `ROUND(x)`, `DATE(x)` | `STRING`, `NUMERIC`, `TIMESTAMP` | dropped with the collision | carried | carried |
| `COALESCE(x, 0)` | `INT64` | dropped | dropped: `NULL` maps to 0 | carried |
| any of the above | unknown, or another type | dropped: unknown | dropped | dropped |

A key with SQL matching also needs a null-faithful function, because two `NULL` inputs may not collide but their transformed values could. Row predicates, scopes and inclusions never cross a transformed column (`transformed_value`). Values change domain, and the predicate language has no numeric or float values to restate them. Parameterized targets (`NUMERIC(20, 0)`), `FORMAT`, casts to other types and functions of several columns stay opaque. The lineage trace must agree that a transformed output reads exactly the one base column, or the whole query is opaque. Derivations through a transformation use the `..._transformed` rule names, so `explain` shows where a key crossed a cast.

**Subqueries in `WHERE` (#420).** Each top-level `WHERE` conjunct of these shapes becomes a semi or anti `JoinStep` after the filter of the other conjuncts:

- `EXISTS (SELECT ... FROM t [AS a] WHERE ...)` is a semi join, and `NOT EXISTS (...)` is an anti join.
- `x IN (SELECT c FROM t [AS a] WHERE ...)` is a semi join on `x = c`. In a `WHERE`, only TRUE keeps a row. `IN` is TRUE exactly when some row has `c = x` TRUE, and UNKNOWN (a `NULL` on either side) drops the row as a semi join does.

The subquery reads one table or CTE with known columns. It has no joins, `WITH`, `LIMIT`, grouping, `HAVING`, `QUALIFY`, function calls in its select list (`EXISTS (SELECT COUNT(*) ...)` is always TRUE), and no nested subqueries. Its `WHERE` conjuncts are split into `inner = outer` column equalities (the equi keys, at least one, counting the `IN` probe), conditions over inner columns only (`right_condition`), conditions over outer columns only (`left_condition`) and a residual for the rest. A residual only makes matches rarer, so the join rule never claims coverage through one. Every column name must resolve to exactly one side. A name the inner table and the outer query both provide is refused even though SQL would pick the inner one, so qualify correlated columns. When either key type is missing or the declared types do not compare by value identity (`INT64` against `FLOAT64`), the equality becomes residual.

The join rule then decides what flows. A semi join keeps each left row once, however many right rows match, so left keys survive duplicate or `NULL` right keys. It also makes the equated left columns non-null and adds the matched inclusion into the right table. An anti join keeps left facts only, and concludes neither non-null nor coverage, since a `NULL` left key never matches. `NOT IN` is never an anti join: one `NULL` in the subquery makes it UNKNOWN for every row. `NOT IN`, subqueries under `OR` or `NOT`, and unsupported subquery shapes keep the conjunct as an unknown sub-bag with a note. `kumosql-pipeline/tests/fact_propagation_subqueries.rs` compares the SQL route with hand-written semi and anti steps and checks every derived fact against executed results on bag and `NULL` fixtures.

## Where facts come from

[Assertions as facts](assertion-facts.md) fills these types from Dataform `assertions` config and standalone assertion SQL (`kumosql_analysis::assertion_facts`), keeping scope, `NULL` semantics, disabled status and source places, and declining what it cannot state exactly.

## Extension points

1. **A new fact kind without changing this crate.** Use `Fact::custom("vendor/kind")` with `scopes` and JSON `parameters`. Identity, serialization, graph membership and explanations work; `check` returns `UnsupportedKind`. Parameters sort object keys for identity, so document the parameter schema where the kind is defined.
2. **Promote a kind into this crate.** Add a struct and a `Fact` variant (the enum is `#[non_exhaustive]`), then extend `validate`, `normalized`, `canonical_text`, `scopes`, `Display`, `kind_name` and `check`, with a builder in `builder.rs` and tests for normalization, identity, semantics and round trip. Never reuse an existing canonical prefix.
3. **A new inference rule.** Pick a stable rule name (`lineage/rename`, `join/left_to_inner`) and call `derive` with the exact premises consumed. This records provenance. Proof admission also requires an independent semantic check.
4. **Evidence and policy.** Origin, enforcement, verification and freshness live in `EvidenceTable`, keyed by `FactId`; policy lives in `SelectionPolicy`. Do not add them to `Fact`. A new evidence dimension is a new `Evidence` field with a documented default and a new `ReasonCode`.
5. **More value types.** `Value` covers `NULL`, `BOOL`, `INT64` and `STRING`. A type with a total SQL order and unambiguous literals can be added as a variant; floating point, dates and timestamps need an agreed comparison semantics first.

## Unsupported cases

- Expressions: predicates compare columns and literals only. No arithmetic, functions, `LIKE`, regular expressions, subqueries or cross-column expressions inside facts; use a custom fact.
- Value types beyond `NULL`, `BOOL`, `INT64` and `STRING`.
- Uniqueness with an empty key (at most one row) and inclusion with `MATCH FULL` semantics.
- Cross-relation predicates and aggregate facts such as conservation or cardinality bounds.
- Admission is exact-fact: a check covers a fact only when it checked that fact's own id. A stronger or differently scoped check never substitutes.
- Join steps do not carry disjoint-keys facts yet (`unknown_fact_kind`), and contract manifests cannot declare them. Build them with `Fact::disjoint_keys` or `DisjointKeysCheck::fact`.
- Implication between facts (for example, that a scoped fact follows from an unscoped one) and any proof search. These belong to the propagation and prover layers.
- SQL generation: `Display` output is for diagnostics, not SQL. Use [`kumosql-checks`](violation-sql.md) to turn a fact into a zero-row check or a Dataform assertion.
