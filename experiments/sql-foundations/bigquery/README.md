# BigQuery closed queries: an independent specification

This directory specifies what BigQuery GoogleSQL does with *closed* queries: queries that read
no table, parameter or function. The Lean namespace is `BqClosed`. The model is written from
the public BigQuery documentation only. It does not refer to any implementation. A refinement
proof can target it: anything an implementation says about two closed queries should follow
from `Equiv` here.

Citations are written `[doc: page#anchor]`, relative to
<https://cloud.google.com/bigquery/docs/reference/standard-sql/>. The pages were read on
2026-12-18. The pages used are `operators`, `query-syntax`, `conversion_rules`, `data-types`,
`lexical` and `conditional_expressions`.

## Fragment

| Construct | Syntax (`BqSyntax.lean`) |
|---|---|
| `INT64`, `BOOL`, `STRING` and `NULL` literals, by value | `Lit` |
| Column references `x` and `t.x` | `Ref` |
| Parentheses | `Expr.paren` |
| Unary `-` and `NOT` | `UnOp` |
| `+ - *`, `= != < <= > >=`, `AND`, `OR` | `BinOp` |
| `IS NULL` and `IS NOT NULL` | `Expr.isNull` |
| `SELECT` lists of `e [AS a]` and plain `*` | `Item` |
| `SELECT` with no `FROM`, or with comma-joined derived tables `(q) [AS t]` | `Query.select`, `From` |
| Optional `WHERE` | `Query.select` |
| Parenthesized queries and `UNION ALL` | `Query.paren`, `Query.unionAll` |

Every constructor is a plain inductive, so a syntax tree from another source maps onto it one
constructor at a time.

## Files

- `BqStatic.lean` holds the static semantics. It covers literal types, the untyped `NULL`
  (`STy.null`) and its `INT64` finalization, and operator typing. It also covers comparability,
  `UNION ALL` supertypes and column counts, `WHERE` typing and case-insensitive name
  resolution. Ambiguity is rejected, and so are range variables that clash with column names.
  The last pieces are output names (explicit alias, implicit alias or anonymous; first branch
  for `UNION ALL`) and the shape checks on a `SELECT`.
- `BqDynamic.lean` holds the dynamic semantics. `Eval` and `EvalQ`/`EvalFrom` are *relations*
  from a query to each outcome BigQuery may produce: a value or an error.
- `BqOutcomes.lean` holds `outE` and `outQ`. They compute each outcome set as at most one value
  plus whether an error is possible. `eval_iff` and `evalQ_iff` prove they match the relations
  exactly. This file also proves determinism: `eval_ok_unique` and `evalQ_ok_unique` say a value
  outcome is unique, and `orderFree_unique` says an expression without `AND`/`OR` has one
  outcome.
- `BqTyping.lean` holds typing soundness. `eval_progress` and `evalQ_progress` say a well-typed
  expression or query has an outcome. `eval_preservation` and `evalQ_preservation` say every
  value fits its type, with `INT64` values in range.
- `BqEquiv.lean` holds observational equivalence `Equiv` and `EquivOk`.
  `resEq_equivalence` shows `ResEq` is an equivalence relation. `bag_iff_multiplicity` reuses
  `BagObservation` (bag equality iff equal multiplicities), and `union_multiplicity` gives the
  `m + n` count. `Equiv.symm` and `Equiv.trans` are proved, and `equiv_self_iff` shows
  `Equiv` is reflexive exactly on determinate queries. `equivB_iff` gives a decision procedure
  and a `Decidable` instance.
- `BqControls.lean` holds the controls. Some show the relation is inhabited:
  `SELECT 1 + 1 AS a` against `SELECT 2 AS a`, and `UNION ALL` order. Others show it
  distinguishes what it must:
  - `NULL AND TRUE` is not `FALSE`.
  - `WHERE NOT NULL` and `WHERE NOT FALSE` differ.
  - Overflow is an error, not a wrapped value.
  - `FALSE AND <overflow>` may fail or give `FALSE`, so it is not determinate.
  - An item may fail on a discarded row.
  - Types are observed when the rows are the same.
  - The wrong rule "all-`NULL` column is `STRING`" contradicts `select_null_int64` and would
    merge a pair the spec separates.
  - Static rejections and name modes.

## Observation and errors

`Equiv m q₁ q₂` requires all of the following:

- both queries are well typed with the same output column types;
- the names agree under `m` (`ignore`, `exact`, or `caseless` with ASCII folding);
- every allowed outcome of `q₁` equals every allowed outcome of `q₂` (`ResEq`).

Rows are compared as bags, because "If an `ORDER BY` clause isn't present, the order of the
results of a query isn't defined". Values are compared by identity, so `NULL` matches `NULL`.

All errors are treated as one observation. Two error outcomes are equal, and an error never
equals a value. A query with both a value outcome and an error outcome is therefore equivalent
to nothing, not even itself. `EquivOk` additionally excludes errors on both sides.

## Trust points

These assumptions about BigQuery are not proved.

### Documented

- **`INT64` range and overflow.** The range is "-9,223,372,036,854,775,808 to
  9,223,372,036,854,775,807" [doc: data-types#integer_types]. "All operators will throw an
  error if the computation result overflows" [doc: operators].
- **Arithmetic types.** `INT64 op INT64` is `INT64` for `+ - *` and unary `-`
  [doc: operators#arithmetic_operators].
- **Comparisons.**
  - "The operands must be comparable", and a comparison "generally requires both operands to
    be of the same type".
  - "Strings are compared codepoint-by-codepoint". The spec uses the default collation and no
    normalization: canonically equivalent strings with different code points differ.
  - "`FALSE` is less than `TRUE`".
  - A `NULL` operand gives `NULL` [doc: operators#comparison_operators].
  - `INT64`, `BOOL` and `STRING` are comparable and orderable
    [doc: data-types#comparable_data_types, #orderable_data_types].
- **No coercion between the fragment's types.** "String literals don't coerce to numeric
  types" [doc: conversion_rules#literal_coercion]. The only supertype of `BOOL` is `BOOL` and
  the only supertype of `STRING` is `STRING`; those of `INT64` are `INT64`, `FLOAT64`,
  `NUMERIC` and `BIGNUMERIC`. So no two of the three have a common supertype
  [doc: conversion_rules#supertypes].
- **Logic.**
  - The `AND`/`OR`/`NOT` truth tables, and "Logical operators allow only `BOOL` or `NULL`
    input".
  - "The order of evaluation of operands to `AND` and `OR` can vary, and evaluation can be
    skipped if unnecessary" [doc: operators#logical_operators].
  - Regular operators: "all inputs are evaluated before calling"
    [doc: conditional_expressions, "Evaluation order and short-circuiting"].
- **`IS [NOT] NULL`.** These operators "never return `NULL`" [doc: operators#is_operators].
- **Untyped `NULL` supertype.** "If all input types are related to `NULL` literals, then the
  resulting supertype is `INT64`" [doc: conversion_rules, "Supertypes and literals"].
- **`UNION ALL`.**
  - Inputs must have the same number of columns, and columns are matched by position.
  - The result uses "the supertypes of input types in corresponding columns" and "the column
    names from the first input query".
  - A row appears "exactly `m + n` times".
  - A chain is "combined incrementally from left to right" [doc: query-syntax#set_operators].
- **Cross join and `WHERE`.**
  - A comma join is the "Cartesian product", with "M * N rows", including zero
    [doc: query-syntax#cross_join].
  - `WHERE` keeps rows whose condition is `TRUE` and discards `NULL` and `FALSE`. It cannot
    see select-list aliases [doc: query-syntax, "WHERE clause"].
- **Derived tables.** Subqueries in `FROM` cannot see other items of the same `FROM`, and
  table subqueries have no implicit alias [doc: query-syntax, "Visibility in the FROM clause",
  #implicit_aliases].
- **Names.**
  - Implicit aliases come from identifiers and the last identifier of a path. Other columns are
    anonymous [doc: query-syntax#implicit_aliases].
  - An ambiguous name is an error [doc: query-syntax#ambiguous_aliases].
  - Column names and aliases are case insensitive [doc: lexical#case_sensitivity].
  - Duplicate result names are renamed (`a`, `a_1`). They are not an error
    [doc: query-syntax, "Duplicate aliases"].

### Inferred

The documentation is silent on these points. Where a rule rejects, it was chosen to reject:
the spec then makes no claim, rather than a possibly wrong one.

- A bare `NULL` output column (`SELECT NULL`) is `INT64`. This extends the documented supertype
  rule to a single input. `-NULL`, and `+ - *` with only `NULL` operands, are `INT64`.
  `WHERE NULL` is accepted.
- A column of a derived table is typed, never an untyped `NULL`. A parenthesized query
  finalizes its untyped `NULL` columns to `INT64`, so `(SELECT NULL) UNION ALL SELECT 'x'` is
  rejected.
- These are rejected:
  - an integer literal outside the `INT64` range;
  - `*` or `WHERE` without `FROM`;
  - duplicate range variables in one `FROM`;
  - a bare name that is also a range variable;
  - a qualifier that is also a column name;
  - non-ASCII identifiers. Their case folding is undocumented, and a finer folding could hide
    an ambiguity.
- Parentheses keep the implicit alias: `(x)` is named `x`.
- `*` lists the `FROM` items' columns left to right, as documented for `ON` joins.
- A `SELECT` without `FROM` produces one row.

### Conservative (extra outcomes)

These add outcomes that BigQuery may or may not produce. They only make `Equiv` harder to
establish.

- An item may be evaluated, and fail, on a row that `WHERE` discards. The basis is "Evaluation
  order doesn't always match syntax order" [doc: query-syntax, "WHERE clause"].
- A column-free subexpression may be evaluated, and fail, with no rows at all (constant
  folding).
- One input of a cross join need not be evaluated once another input is empty.

## Excluded

These are outside the model:

- Lexing and parsing: keywords, precedence, escapes, and signed integer literals.
- Collations, and the reusable select-list alias feature.
- Error kinds and messages, and the display labels (`f0_`) of anonymous columns.
- Quotas, limits, timeouts, internal errors and resource exhaustion.
- Every construct not listed under Fragment. This includes `SELECT DISTINCT`, `GROUP BY`,
  `ORDER BY`, `LIMIT`, `WITH`, `EXCEPT`/`REPLACE`, `t.*`, other set operations, functions and
  casts.

## Refinement target

The specification files above refer to no implementation. One proof uses them as its target:
`../kernel/ClosedRefinement.lean` proves that KumoSQL's closed-query decision (the Lean
generated from `crates/kumosql-prover/src/closed_kernel.rs` and `closed_lower.rs`) only
reports pairs that `EquivOk` relates. It does so through the denotation
`../kernel/ClosedDenote.lean` (`denQuery`), which maps KumoSQL's parsed SQL syntax onto
`BqSyntax`. That map is a trust point of the proof, next to the ones above: it states which
`BqSyntax` construct each AST node denotes, including the value of an integer literal as
written (decimal or `0x` hexadecimal; a sign is a separate unary minus). Case folding and
implicit aliases stay in the specification. It refuses every construct outside the fragment.
The AST comes from KumoSQL's parser (`kumosql_sql`), which is trusted too: lexing, string
escapes and operator precedence are its own, and its extended mode
(`parse_query_extended`) rewrites Spark/Calcite `VALUES` lists and `LEFT SEMI`/`ANTI JOIN`
into BigQuery syntax before the denotation sees them. See
`experiments/proof-coverage/KERNEL.md`, "The closed route (VP-02)".
