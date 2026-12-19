# Kernel Rust and the `--kernel` translator

Implementation proofs (tier 3 in [PLAN.md](PLAN.md)) need Lean definitions
that are the production Rust. Hand-written models and the token-matching
`--admission`-style projections are not enough. `--kernel` is a general
translator for a documented subset of Rust ("kernel Rust"). It translates
any function in the subset by structural rules, one construct at a time. It
never matches a whole function's shape. For anything outside the subset it
stops with

    unsupported Rust in kernel <file>:<line>:<col>: <construct>

and produces no output.

```
cargo run --locked --manifest-path experiments/proof-coverage/Cargo.toml -- --kernel <path/to/module.rs>
```

It writes one Lean module per Rust module to stdout. The module name is the
Rust module name in CamelCase (`closed_kernel.rs` becomes `ClosedKernel`),
and every declaration is fully qualified (`ClosedKernel.decide`). Output is
deterministic. The first line is
`/- Generated with --kernel <path>. Do not edit: change the Rust and regenerate. -/`.

## Checks

[`check_kernel.py`](check_kernel.py) reads the registry
[`kernel_mutations.json`](kernel_mutations.json). `check_lean.py` runs both of
its checks. Besides `modules`, `mutations` and `refusals`, the registry names
`spec` (Lean files the theorems refer to that do not depend on the generated
modules, compiled once), `support` (files that import the modules, such as a
denotation, recompiled against each mutant) and `proofs` (the theorem files; each
mutation names a theorem declared in exactly one of them).

* **Drift.** Every registered module must equal, byte for byte, what `--kernel`
  generates from the current Rust. A Lean file that starts with the
  `--kernel` header but is not registered is an error.
  `python check_kernel.py --regenerate` rewrites the modules.
* **Negative controls.** Each mutation is a source edit of kernel Rust. The
  harness applies it to a copy of the Rust and regenerates every module. The
  modules must still elaborate, and the named theorem must then fail. Lean
  reports every failing declaration, and each error is attributed to the
  theorem above its line. Each refusal is an out-of-subset edit that must make
  the translator stop with the expected message. A mutation names a theorem
  declared in exactly one registered theorem file, and only that file is
  compiled against the mutant.
  `python check_kernel.py --challenge` runs them standalone.

## Module rules

| Rust | Lean |
|---|---|
| `struct S { f: T, .. }` (named fields) | `structure M.S` with the same fields, or `inductive M.S \| mk (f : T) ..` plus accessor defs when `S` is in a recursive group |
| `enum E { A, B(T, U), C { f: T } }` | `inductive M.E` with the same constructors in the same order. Tuple fields become arguments; struct-variant fields become named arguments |
| types that refer to each other (through `Box`, `Vec`, `Option`, tuples) | one `mutual` block per strongly connected component, in dependency order |
| `type A = T;` | `abbrev M.A := T` |
| `fn f(x: T, ..) -> R` (free function) | `def M.f (x : T) .. : R` |
| mutually recursive functions | one `mutual` block per strongly connected component of the call graph, each `termination_by structural p` |
| `#[derive(PartialEq, Eq)]` | `deriving DecidableEq`. `==` and `!=` are Lean `==` and `!=`. Lean cannot derive equality for a mutual group, so `==` on such a type does not elaborate |
| `#[derive(PartialOrd, Ord)]` on an enum | `M.E.rank` (variant index) and `M.E.rcmp`: variants compare by index, then fields lexicographically, as Rust derives it. `instance : Rust.Cmp M.E` |
| `#[derive(Debug, Clone, Copy, Hash, Serialize, Deserialize, Default)]` | nothing (no effect on values the kernel computes) |
| `use std::cmp::Ordering` | Lean `Ordering` (`Less`, `Equal`, `Greater` are `lt`, `eq`, `gt`) |
| `use crate::m::{a, B}` (another kernel module) | `import M`. The names must be `pub` there |
| `use other_crate::path::{T, ..}` | **mirror**: the named types are translated from `crates/<crate>/src/<path>.rs` into `M.<Crate>.<Path>.T`. Their attributes are ignored. Fields of types that are not imported become `Rust.Opaque`, about which nothing is known |
| `#[cfg(test)] mod` | skipped |

Allowed items are `use`, `struct`, `enum`, `type`, `fn` and `#[cfg(test)]`
modules. Allowed function attributes are doc comments, `must_use` and
`inline`. Visibility is ignored.

## Types

| Rust | Lean | Note |
|---|---|---|
| `&T`, `Box<T>` | `T` | Kernel Rust has no `&mut`, no interior mutability and no addresses, so references carry no information |
| `Vec<T>`, `&[T]` | `List T` | |
| `Option<T>` | `Option T` | |
| `Result<T, E>` | `Except E T` | |
| `(A, B, ..)` | `A × B × ..` | |
| `String`, `&str` | `String` | Lean strings are sequences of Unicode scalar values, as Rust's are |
| `bool`, `char` | `Bool`, `Char` | |
| `i64`, `i32`, `u8`, `u32`, `u64` | `Int64`, `Int32`, `UInt8`, `UInt32`, `UInt64` | Literals must fit; rustc rejects literals that do not |
| `usize` | `Nat` | `+ - * / %` are refused on every integer type, so `usize` only carries lengths and indices |
| `std::cmp::Ordering` | `Ordering` | |

## Expressions and statements

The body is translated in continuation-passing style, so that `return`, `?`
and updates of `let mut` locals become plain functional Lean.

| Rust | Lean |
|---|---|
| `let p = e;` (irrefutable `p`) | `let p := e; ..` |
| `let p = e else { .. };` | `match e with \| p => .. \| _ => else-branch` |
| `if c { a } else { b }`, `if let p = e { a } else { b }` | `if c then a else b`, `match e with \| p => a \| _ => b` |
| `match e { p if g => a, .. }` | `match e with ..`. A guarded arm becomes `if g then a else` the match of the remaining arms. A tuple scrutinee with tuple patterns becomes a multi-discriminant match |
| `return e` | the value of the whole function, with the rest of the block dropped |
| `e?` on `Option` / `Result` | `match e with \| some x => .. \| none => none` (`.ok`/`.error` for `Except`). Nested `?` is first bound to a fresh name `«?n»` in evaluation order, before the expression that contains it |
| `a && b`, `a \|\| b` | Lean `&&`, `\|\|` (also short-circuit). A `?` inside the right operand is refused, because hoisting it would evaluate it eagerly |
| `a == b`, `a != b` | `a == b`, `a != b` (derived `DecidableEq` agrees with derived `PartialEq`) |
| `a < b`, `<=`, `>`, `>=` | `Rust.lt a b`, `Rust.le`, `Rust.gt`, `Rust.ge` (from `Rust.Cmp`) |
| `!b` | `!b` |
| `-literal` | the negative literal. Any other negation is refused: use `checked_neg` |
| `x.f` (named field) | `x.f` |
| `S { f: e, .. }`, `E::V(e, ..)`, `E::V { f: e }` | the constructor applied in declaration order |
| `Some`, `None`, `Ok`, `Err`, `Box::new(e)`, `Vec::new()`, `String::new()` | `some`, `none`, `.ok`, `.error`, `e`, `[]`, `""` |
| `vec![a, b]`, `matches!(e, p)` | `[a, b]`, `match e with \| p => true \| _ => false` |
| `f(a, ..)` (kernel function) | `M.f a ..` |
| `recv.m(args)` (allowlisted method) | `Rust.m recv args` |
| `\|x\| e` (closure) | `fun x => e` |
| `let mut x = e;` then `x = e2;` / `x.push(e)` / `x.extend(e)` / `x.sort()` | `let x := e2;` / `let x := Rust.push x e;` / … (rebinding) |
| `for p in xs { .. }` updating `let mut` locals `a, b` | `let (a, b) := List.foldl (fun (a, b) p => ..) (a, b) xs` |
| string, char, integer and bool literals | the same literal, with Lean escapes |

Patterns: wildcards, bindings, literals, tuples, enum variants (tuple, struct
and unit), struct patterns, or-patterns, slice patterns with an optional
trailing `rest @ ..`, and `&` patterns (erased).

## Recursion

Functions are grouped by strongly connected components of the call graph. A
group is accepted only if each function has a parameter on which every
recursive call in the group passes a value bound by a pattern inside that
parameter. Such a value is a strict subterm. The group is emitted with
`termination_by structural`, so Lean checks the claim. Recursion through a
closure, or on a value that is not a pattern subterm, is refused. The Lean
definitions are therefore total and compute the same values as the Rust on
every input. A Rust stack overflow on an extremely deep input aborts the
process. It does not produce a different answer.

## Standard library: the prelude

[`KernelPrelude.lean`](../sql-foundations/kernel/KernelPrelude.lean) gives the
Lean model of every allowed method and operator. Each definition cites the Rust
documentation it follows. The allowlist in `src/kernel/body.rs` (`METHODS`,
`MUTATORS`) names exactly the functions the prelude defines:

* conversions that keep the value: `clone iter into_iter as_slice as_ref as_str as_deref to_vec to_owned to_string cloned copied collect`
* sequences: `len is_empty map filter all any zip enumerate flat_map count rev find position chain concat first last get contains fold`, mutators `push extend sort`
* `Option`, `Result`, `bool`: `is_some is_none and_then unwrap_or unwrap_or_default ok_or or or_else then_some`
* strings: `chars to_lowercase to_ascii_lowercase is_ascii strip_prefix starts_with`
* integers and ordering: `checked_add checked_sub checked_mul checked_neg cmp is_eq is_ne is_lt is_le is_gt is_ge reverse`

Some prelude models are not literally the Rust algorithm. Each one states why
it computes the same value:

* **Iterators are lists.** Kernel iterators are finite and free of side
  effects, so evaluating an adaptor chain eagerly gives the same sequence.
  `collect` is the identity. A `collect` into anything but a `Vec` fails to
  elaborate, because the types differ.
* **`str` ordering.** Rust compares UTF-8 bytes. The prelude compares
  characters lexicographically by scalar value. RFC 3629 §1 states that the
  two orders agree.
* **`sort`.** `slice::sort` is stable. A stable sort's result depends only on
  the input and the comparison, so Lean's stable `List.mergeSort` with the
  same `≤` returns the same list.
* **`checked_*`.** These return `none` exactly when the mathematical result is
  outside the type's range. Lemma `Rust.int64Of_toInt` proves this.
* **`to_lowercase`.** This is an `opaque` constant: the full Unicode lowercase
  mapping is not modeled. Every theorem therefore holds for any mapping.
  Proofs that need its values cannot be written. This is deliberate, and the
  limit is stated here. `to_ascii_lowercase` and `is_ascii` are modelled
  exactly (ASCII case mapping, all scalar values below 128), and the closed
  route uses only those.

The prelude also proves the lemmas that generated-code proofs need.
`LawfulCmp` is the total-order contract that Rust's `Ord` requires. It is
proved for `Int64`, `Bool`, `Char` and `String`, and for lists of any lawful
type. Further lemmas: `sort_perm`, `sort_eq_of_perm` (sorting maps
permutations to one list) and `simp` unfolding lemmas for the identity
conversions.

## What is trusted

* **rustc** compiles the Rust that the translator reads. Literal ranges, type
  inference, exhaustiveness and the borrow checker belong to rustc.
* **syn** parses that Rust.
* **The per-construct rules** in `src/kernel/` (`mod.rs` items and types,
  `body.rs` expressions, `doc.rs` Lean printing) and the tables above. A wrong
  rule would make generated Lean differ from the Rust. The negative controls
  test the rules on real mutations, but they do not prove them.
* **The prelude models** and their documentation citations.
* **Mirrors.** A mirrored AST type keeps its constructors and field order.
  Fields of types that are not imported are `Rust.Opaque`. Lowering may only
  test such fields for presence (`None`, `is_empty`). It cannot read them.
* **Lean** (4.24.0) and the three standard axioms (`propext`, `Quot.sound`,
  `Classical.choice`).

## Refused

Among others: methods with receivers (`self`), generics, traits and impls,
`unsafe`, `async` and `const` functions, macros other than `vec!` and
`matches!`, `while`, `loop`, labeled blocks, `break`, `continue`, ranges,
indexing (`x[i]`, which can panic; use `get`), `as` casts, unchecked `+ - * / %`
and bit operators, compound assignment, `&mut`, `mut` bindings in patterns,
`let mut` inside closures, `?` inside closures, loops and short-circuit
operands, `return` inside closures and loops, tuple fields (`t.0`), struct
update syntax, methods outside the allowlist, and recursion that is not
structural.

## The closed route (VP-02)

| | |
|---|---|
| Kernel module | `crates/kumosql-prover/src/closed_kernel.rs` → `experiments/sql-foundations/kernel/ClosedKernel.lean` |
| Lowering | `crates/kumosql-prover/src/closed_lower.rs` → `experiments/sql-foundations/kernel/ClosedLower.lean` (mirrors `kumosql_sql::ast` from `crates/kumosql-sql/src/ast.rs`) |
| Prelude | `experiments/sql-foundations/kernel/KernelPrelude.lean` |
| Denotation (trusted) | `experiments/sql-foundations/kernel/ClosedDenote.lean` (`denQuery`: mirrored AST → `BqClosed.Query`) |
| Theorems | `experiments/sql-foundations/kernel/ClosedRefinement.lean`, route composition `experiments/sql-foundations/kernel/ClosedRoute.lean` |
| Controls | `experiments/proof-coverage/kernel_mutations.json` |

The IR (`CType`, `CValue`, `CBinOp`, `CExpr`, `CItem`, `CSource`, `CSelect`,
`CQuery`, `CColumn`, `Scope`, `Relation`) is plain data with public fields.
The decision is `closed_kernel::decide(l, r, compare_names) -> Option<usize>`
(`ClosedKernel.decide`), and it is composed of:

* type inference: `infer_query`, `infer_sources`, `infer_items`, `infer_expr`, `resolve_type`, `unify`, `supertype`, `finalized`
* evaluation: `eval_query`, `eval_from`, `select_rows`, `passes`, `project`, `constants_ok`, `resolve_value`, `eval_expr`, `binary`, `compare_values`, `arith`, `parse_int_literal`
* comparison: `same_bag` (sort-based bag equality) and the names

`closed_lower::lower_query` (`ClosedLower.lower_query`) lowers a parsed
`kumosql_sql::ast::Query` to `CQuery` and refuses everything outside the
closed fragment. `closed_lower::decide_queries` (`ClosedLower.decide_queries`)
composes the two.

`closed::prove_closed` returns a success only when `decide_queries` does. It
first runs the earlier bounded evaluator (`legacy_prove_closed`), which is kept
only for the step budget and the deadline polls (and keeps the `--closed`
projection chain, which reads that function, valid). It can turn a kernel
success into Unknown but never cause one. Debug builds assert that the two agree
on the row count.

### Refinement against BigQuery

`ClosedRefinement` proves the kernel against the independent BigQuery closed-query
specification (`experiments/sql-foundations/bigquery`, `BqClosed`), through the
denotation `ClosedDenote.denQuery`. The denotation is trusted: it reads the
mirrored AST the way BigQuery reads the SQL text (identifier case folding,
literal syntax, implicit column names), and it is the only place where the two
sides meet. Each step is a theorem about the generated definitions:

* lowering is erasure of the denotation (`lower_query_spec`, `lower_expr_spec`,
  `lower_ident_spec`, `lower_binop_spec`, `parse_int_spec`, `parse_digits_spec`);
* inference computes BigQuery's static types, including untyped `NULL`
  finalized to `INT64` (`infer_query_erase`, `resolve_type_kT`);
* every kernel result is BigQuery's outcome, with checked `INT64` overflow,
  three-valued logic and the `AND`/`OR` error absorption
  (`eval_query_sim`, `eval_sim`, `arith_sim`, `logic_sim`, `cmp_sim`,
  `select_rows_sim`, `const_here`);
* `same_bag` is bag equality (`perm_of_same_bag`), and `decide` implies
  `EquivOk` (`decide_erase`).

The route theorems over `ClosedLower.decide_queries` are `decide_queries_sound`,
`closed_eval_exact` (VP-02.O1: both queries have exactly one outcome, those
row bags are permutations, with the reported count) and `closed_types_exact`
(VP-02.O2: identical BigQuery column types and names under the comparison
policy). `ClosedRoute.vp02_route` adds VP-02.O3 from `DeadlineProof.parsed_iff`.
The glue between them (the candidate is a success only when `prove_closed`
returned `Some`) is ordinary control flow that is not translated.

Every theorem above has a registered source mutation that makes it fail.

Open correspondence items, stated rather than hidden:

* The step budget and deadline are enforced by the legacy evaluator that runs
  first, not by the kernel.
* The denotation `ClosedDenote` and the specification `BqClosed` are trusted
  to describe BigQuery; the fixtures in `crates/kumosql-prover/tests/closed_bags.rs`
  check the kernel's decisions on concrete queries.
* The theorems start from the parsed AST, so the `kumosql_sql` parser is
  trusted: lexing, string escapes, operator precedence, and the extended
  mode's rewrite of Spark/Calcite `VALUES` and `LEFT SEMI`/`ANTI JOIN` into
  BigQuery syntax (`parse_query_extended`, reached through
  `prove_equivalent_smt_extended`). For such input the claim is about the
  rewritten BigQuery query.
* Mirror erasure: lowering cannot see `Rust.Opaque` fields, beyond presence
  tests.
* The specification orders `STRING` by Unicode scalar value (the prelude's
  `str` ordering note); that this is BigQuery's order is part of the trusted
  specification.

## The nondeterminism gate (VP-03.O1, VP-06.O1)

| | |
|---|---|
| Kernel module | `crates/kumosql-prover/src/gate_kernel.rs` → `experiments/sql-foundations/kernel/GateKernel.lean` |
| Lowering (not kernel Rust) | `crates/kumosql-prover/src/gate_lower.rs`, and `lower_gate`, `lower_header`, `lower_defaults` and `lower_views` in `statement_premises.rs` |
| Production | `smt::nondeterminism_with_keys` (the query gate), `statement_premises::statement_nondeterminism` and `header_nondeterminism` (the statement gate) |
| Specification | `experiments/sql-foundations/bigquery/BqNondet*.lean` ([NONDET.md](../sql-foundations/bigquery/NONDET.md)) |

The kernel decides on a summary of what a query or statement runs. The summary keeps
every source of nondeterminism the gate reads as an explicit item:

* each function call (`Site::Call`), by upper-case name, with its SQL text, its window
  (`Over`) and whether its `ORDER BY` decides an order-dependent aggregate;
* system variables and `TABLESAMPLE` clauses;
* the table functions a statement calls;
* for each query, the tie analysis's report where the gate reads it (`QueryFacts`), and
  for statements, the row pick at the top of each query (`TopLimit`) and the row orders a
  statement keeps (`RowOrder`);
* the column defaults a statement writes (`DefaultUse`);
* the relations it reads (`ViewRead`), with the body of each view the schema records,
  summarized in turn;
* the statements nested in it (`Gate.runs`), each summarized with the facts that hold
  before it runs.

The kernel's parts:

* the volatility catalog: `per_row`, `stable`, `order_dependent`, `approximate`,
  `positional_windows`, `aggregates`, `deterministic_builtins`, `base_name` and
  `classify`. A unit test in `volatile.rs` checks that they equal the lists and the
  classification of `volatile.rs`;
* the classification of sites: `call_kind`, `classify_site`, `scan`;
* the decisions: `query_gate`, `gate` and `header_gate`. Each returns a `Verdict`, the
  `Note`s that block and the `Note`s that are assumed, in the order production reports
  them.

`gate_lower::render` turns each note into the message production has always reported.

Each production entry builds the summary, renders the kernel's verdict and also runs the
earlier implementation: `legacy_nondeterminism_with_keys` (which the `--volatility`
projection reads), `legacy_header_nondeterminism` and `gate`. Debug builds assert that the
two agree. `gate_lower::agreed` returns the kernel's verdict when they agree. Otherwise it
returns a verdict blocked by what blocks either and assuming what either assumes, so the
gate never admits what the kernel does not. `crates/kumosql-prover/tests/gate_kernel.rs`
reaches every source, with and without `same_tie_breaking`.

### Theorems

[`GateKernelProofs.lean`](../sql-foundations/kernel/GateKernelProofs.lean) states the
generated gate against the specification:

* **Catalog.** `volatile_blocked`, `per_statement_disclosed`, `approximate_blocked`,
  `ordered_tied` and `safe_volatile` check the kernel's `classify` on every name the
  specification's catalog lists (`by decide`).
* **What admission means.** `query_clear` and `gate_admits`: an admitted query has only
  admitted sites; an admitted statement has no blocked kind, no table function, only
  admitted sites outside its queries, and every query, column default, view body and
  nested statement admitted. `query_routine` and `gate_assumes`: a routine call, a `CALL`,
  and every part's assumptions are recorded. `query_same_ties`: `same_tie_breaking` only
  moves tie notes to `SameTies` assumptions.
* **Refinement.** `query_gate_sound` and `gate_sound`: a specification term the summary
  records (`RecQ`, `RecS`, the lowering's contract), which the generated gate admits
  without `same_tie_breaking`, is clean (`CleanQ`, `CleanS`). `query_gate_determinate`
  and `gate_determinate` then give one outcome through the specification's
  `query_determinate` and `exec_determinate`. Each recorded assumption maps to a named
  hypothesis (`Guards`): `ROUTINE_ASSUMPTION` to `Routines`, `VIEWS_PREMISE` to
  `ViewsClean`, `DEFAULTS_PREMISE` to `DefaultsClean`. The per-statement functions are
  covered by the shared run. `Catalog` is the external trust point, derived from the
  specification's `Faithful` by `catalog_of_faithful`.
* **Controls.** `upper_admitted` and an `example` apply `gate_sound` to an admitted
  statement, and `rand_blocked` shows `RAND()` blocks with or without
  `same_tie_breaking`. Fourteen `gate_kernel.rs` mutations in `kernel_mutations.json` each
  make a named theorem fail.

Open correspondence items, stated rather than hidden:

* **Float aggregation.** The gate admits `SUM` and `AVG` over `FLOAT64` with no assumption
  on the identical-statement path. The specification classes floating-point summation as
  order-dependent, so `catalog_of_faithful` needs the aggregates to read no floating-point
  values (`exact`).
* **The query gate does not read view bodies.** Only the statement gate does.
  `query_gate_sound` assumes every view body clean with no recorded assumption.
* **Tie-dependent constructs are outside the refinement.** Ordered aggregates, windows,
  `LIMIT`, `ARRAY(SELECT ...)` and `FOR ... IN` are decided from the tie analysis's
  reports. `RecS` covers `INSERT`, `UPDATE`, `DELETE`, blocks, `CALL` and no-ops.
* **`header_gate`** has no refinement theorem.
* **Lowering is trusted.** The AST walk that records sites uses the same `Visitor` hooks as
  `volatile::Scanner` and `scan_shallow`, and the translator refuses traits. The agreement
  assertion checks the walk against the earlier scan. It does not prove it.
* **The tie analysis is an input.** `tie_determinism` decides whether a row pick, an array
  order or a window depends on ties, and which keys that verdict rests on. The kernel
  decides only what its reports block or assume.
* `to_lowercase` is not used. Names are compared as the parser upper-cases them.
