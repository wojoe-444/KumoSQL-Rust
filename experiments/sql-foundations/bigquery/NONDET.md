# BigQuery nondeterminism: an independent specification

This specification describes where BigQuery GoogleSQL may give different outcomes when it
evaluates the same expression, query or statement on the same data. The Lean namespace is
`BqNondet`. It is written from the public BigQuery documentation and refers to no
implementation. KumoSQL's nondeterminism gate (VP-01.O2, VP-03.O1, VP-06.O1 and R-GATE-*) is
meant to be proved against it.

Citations are written `[doc: page#anchor]`, relative to
<https://cloud.google.com/bigquery/docs/reference/standard-sql/>, unless a full URL is given.
The pages were read on 2026-12-18. Points the reference does not state are marked *inferred*.

## Files

- `BqNondet.lean` holds the syntax and the evaluation relations. `Eval`, `EvalQ` and `Exec`
  relate an expression, query or statement to every outcome BigQuery may produce: a value, a
  list of rows, or the database after the statement. `Builtins` holds the documented behavior
  of built-in functions that the relations use, and its classification fields are the catalog.
- `BqNondetCatalog.lean` holds the catalog: which built-ins are volatile, per-statement,
  approximate, order-dependent or peer-stable, with citations. `Faithful B` says a model of
  the built-ins classifies functions as the catalog does.
- `BqNondetDeterminacy.lean` defines `CleanE`, `CleanQ`, `ExactQ` and `CleanS`: a term with
  none of the sources below. It proves `expr_determinate`, `query_determinate` (one bag of
  rows), `query_exact` (one list of rows) and `exec_determinate` (one database up to the
  order of stored rows, from databases that agree up to that order).
- `BqNondetControls.lean` shows, in a small model, that each source has two outcomes that
  disagree. It also shows that a clean query has an outcome, and that per-statement calls
  differ between statement runs.

## Fragment

| Construct | Syntax |
| --- | --- |
| Literals, columns of the row in scope, variables (script variables, routine arguments, loop rows, correlated outer columns) | `Expr.lit`, `col`, `var` |
| Function calls, system variables | `Expr.call`, `sys` |
| Scalar subqueries, `IN (subquery)`, `ARRAY(subquery)` | `Expr.sub`, `mem`, `arr` |
| Tables and views by name, table functions | `Query.rel`, `tvf` |
| `SELECT items FROM src WHERE cond`, `TABLESAMPLE` | `Query.select`, `sample` |
| One aggregate over a query, with its optional `ORDER BY` | `Query.agg` |
| `ORDER BY`, `LIMIT`, a window function with its `ORDER BY`, `UNION ALL` | `Query.orderBy`, `limit`, `window`, `unionAll` |
| `INSERT ... SELECT` (optionally leaving a column to its `DEFAULT`), `UPDATE`, `DELETE` | `Stmt.insert`, `update`, `delete` |
| Statement sequences, `FOR ... IN`, `CALL` | `Stmt.seq`, `forIn`, `call` |

A subquery reads the outer row as variables placed before the others (`r ++ env`), which is
how correlation is written. `PARTITION BY p ORDER BY k` is a window ordered by `p` then `k`,
with the window function restarting at each partition. `GROUP BY` is not in the fragment: its
groups are a function of the bag of input rows, so it adds no choice beyond the row orders
already modeled. `MERGE`, `UPDATE ... SET c = DEFAULT`, DDL and transactions are not in the
fragment.

## Sources of nondeterminism

Each source below is a rule of `Eval`, `EvalQ` or `Exec` whose premises leave a choice.

| Source | Rule | Documentation |
| --- | --- | --- |
| Volatile functions | `Eval.volatile`: any value | `RAND` "Generates a pseudo-random value" [doc: mathematical_functions#rand]. `GENERATE_UUID` "Returns a random universally unique identifier" [doc: utility-functions#generate_uuid]. `KEYS.NEW_KEYSET`: "randomly-generated key data" [doc: aead_encryption_functions#keysnew_keyset]. `AEAD.ENCRYPT` is inferred, by contrast with `DETERMINISTIC_ENCRYPT`, which "returns the same ciphertext each time it's invoked". The generative `AI.*` functions are inferred. |
| Per-statement functions | `Eval.perStatement`: the value `Run.clock` gives | "The current timestamp value is set at the start of the query statement that contains this function" [doc: timestamp_functions#current_timestamp], and the same for `CURRENT_DATE` [doc: date_functions#current_date]. `CURRENT_DATETIME` and `CURRENT_TIME` are inferred. `SESSION_USER` returns "the email address of the user that's running the query" [doc: security_functions#session_user]. |
| Routine bodies | `Eval.routine`: the function's body | A user-defined function's SQL body runs on each call. |
| System variables | `Eval.sys`: any value | `@@current_job_id` is the "Job ID of the currently executing job" (<https://cloud.google.com/bigquery/docs/reference/system-variables>). |
| Table functions | `EvalQ.tvf`: any rows | `ML.*` and `AI.*` table functions return model output. A user table function has a SQL body. Both are inferred. |
| `TABLESAMPLE` | `EvalQ.sample`: any subset | "Each execution of the query might return different results" [doc: query-syntax#tablesample_operator]. |
| Approximate aggregates | `EvalQ.approx`: any value | They "produce approximate results instead of exact results" [doc: approximate_aggregate_functions]. `APPROX_COUNT_DISTINCT` gives "a statistical estimate, not necessarily the actual value". |
| Row order | `EvalQ.table`, `select`, `window`, `unionAll`: any order | "If an `ORDER BY` clause isn't present, the order of the results of a query isn't defined" [doc: query-syntax#order_by_clause]. |
| Ties in an `ORDER BY` | `EvalQ.orderBy`, `agg`, `window`: rows that tie in any order | Rows are ordered by the keys only. |
| `LIMIT` | `EvalQ.limit`: the first rows of the order its input took | "The rows that are returned by `LIMIT` and `OFFSET` have undefined order unless these clauses are used after `ORDER BY`" [doc: query-syntax#limit_and_offset_clause]. |
| Order-dependent aggregates | `EvalQ.agg` with an `ordered` class | `ANY_VALUE`: "Which row is chosen is nondeterministic, not random". `ARRAY_AGG`: "The order of elements in the returned array is arbitrary". `SUM` and `AVG` returning a floating-point type: "the result is non-deterministic" [doc: aggregate_functions]. `STRING_AGG`, `ARRAY_CONCAT_AGG`, `MAX_BY`, `MIN_BY` and the floating-point variance family are inferred. |
| Positional window functions | `EvalQ.window` with a `positional` class | `ROW_NUMBER`: "The order of row numbers within their peer group is non-deterministic" [doc: numbering_functions#row_number]. The navigation functions are inferred. `RANK`, `DENSE_RANK`, `PERCENT_RANK` and `CUME_DIST` give peers one value (`peers`). |
| `ARRAY(subquery)` | `Eval.arr`: the subquery's rows in the order it returned them | "Subqueries are unordered, so the elements of the output `ARRAY` aren't guaranteed to preserve any order" [doc: array_functions#array]. |
| `FOR ... IN` | `Exec.forIn`: the body over the rows in the query's order | "The order in which values are assigned to `loop_variable_name` isn't defined" unless the query has a top-level `ORDER BY` [doc: procedural-language#for-in]. |
| Column `DEFAULT` | `DefaultValue`: the default evaluated for each inserted row | A default may be `RAND`, `GENERATE_UUID` or `CURRENT_TIMESTAMP`, and "Functions are evaluated right before the data is written to the table" (<https://cloud.google.com/bigquery/docs/default-values>). |
| View bodies | `EvalQ.view`: the view's query | "The query that defines a logical view runs each time the view is queried" (<https://cloud.google.com/bigquery/docs/views-intro>). |
| Procedure bodies | `Exec.call`: the procedure's body | A `CALL` runs the procedure's statements. |

## Why the list is complete

The list is complete for the model by construction. The proofs of the determinacy theorems
(`det_e`, `det_args`, `det_q`, `det_exact`, `det_s`, `det_loop`) go by cases on every rule of
the relations. Every rule the `Clean` predicates admit is shown to have one outcome, given
one outcome for its parts. The rules they exclude are exactly the sources above. Tie-dependent
constructs (`ORDER BY`, `LIMIT`, positional windows, ordered aggregates, `ARRAY`, `FOR ... IN`)
are admitted only when their order has no ties on the rows they read (`TieFree`). Definitions
a term reaches without naming them (view, function and procedure bodies, column defaults) are
admitted only when they are clean themselves. So no other rule lets a successful run choose.
The controls show the converse: dropping any source from the list would make a determinacy
theorem false.

What the model cannot establish is that it is faithful: that BigQuery has no step the
relations omit. That is a trust point, together with the catalog.

## Trust points

- **The catalog** (`BqNondetCatalog.lean`) classifies BigQuery's functions as the reference
  does. Built-ins outside its lists are taken to be functions of their arguments, because the
  reference describes no randomness or clock dependence for them. Entries marked *inferred*
  have no sentence in the reference.
- **`Builtins` coherence.** An aggregate classed `bag` does not depend on the order of its
  inputs, and a `peers` window function gives tied rows the same value. This is the meaning of
  those classes.
- **The relations** describe BigQuery's evaluation at the level of the fragment. Stored tables
  are bags: reading one returns its rows in any order, and databases are compared up to that
  order (`Same`).

## Scope of determinacy

- **Errors are not outcomes.** A step that raises an error has no rule, so a determinacy
  theorem says any two *successful* runs agree. Whether a run fails can itself vary: the
  operands of `AND` and `OR` may be evaluated in any order, so `FALSE AND <error>` may fail or
  not [doc: operators#logical_operators]. That is outside this specification. KumoSQL records
  it as the runtime-errors assumption.
- **One statement run.** The theorems hold the run context (`Run`) fixed, so per-statement
  functions agree. Two jobs see different clocks and users (`perStatement_run`), which is
  why KumoSQL records the per-statement assumption.
- **Data-dependent ties.** `TieFree` is a property of the rows a query reads. A static check
  establishes it from declared keys that hold in the data.
