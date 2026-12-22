# Scalar SQL functions in lineage

Column lineage traces a call of a BigQuery SQL user-defined function (UDF) through the function's body. A call such as `norm_state(state)` is read as the expression its body computes, with each parameter replaced by the argument the call passes. The trace hop then shows the real transformation, and an argument the body ignores is not counted as a source.

```sql
CREATE TEMP FUNCTION norm_state(s STRING) AS (
  CASE UPPER(TRIM(s)) WHEN 'CALIF' THEN 'CA' WHEN 'CALIFORNIA' THEN 'CA' ELSE UPPER(TRIM(s)) END
);
CREATE OR REPLACE TABLE d.addresses AS
SELECT id, norm_state(a.state) AS state FROM raw.addresses AS a;
```

```rust
use kumosql::pipeline::{ColumnRef, Pipeline};

let pipeline = Pipeline::from_sql(script);
let trace = pipeline.trace_column(&ColumnRef::new("d.addresses", "state"));
// "CASE UPPER(TRIM(state)) WHEN 'CALIF' THEN 'CA' ..."
println!("{:?}", trace.hops[0].expression);
// Which functions were modeled, and which calls were left as written.
println!("{:?}", pipeline.modeled_functions("d.addresses"));
```

The function is never run. KumoSQL reads the definitions locally and sends nothing anywhere.

## Where definitions come from

A model can use three kinds of definitions:

| Definition | Visible to |
| --- | --- |
| `CREATE TEMP FUNCTION` in the model's own SQL, its pre or post operations, or its incremental query | That model only |
| `CREATE [OR REPLACE] FUNCTION ds.f` in any model, operation or script of the project | Every model |
| SQL you pass to `Pipeline::add_function_definitions` or `Pipeline::with_function_definitions`, or on the command line with [`--functions`](cli.md#functions-defined-outside-the-project) | Every model |

Use the last kind for persistent UDFs defined outside the project, such as routines exported from another repository. Each string can hold one or more `CREATE FUNCTION` or `CREATE TABLE FUNCTION` statements. Temporary functions you supply this way are also visible to every model.

```rust
let pipeline = Pipeline::from_sql([("mart.people", "SELECT id, util.clean(name) AS name FROM raw.people")])
    .with_function_definitions("CREATE FUNCTION `acme.util.clean`(s STRING) AS (LOWER(TRIM(s)))");
```

A call matches a definition by its full name or by a dotted suffix, so `util.clean(...)` and `` `acme.util.clean`(...) `` both match `acme.util.clean`. A call with a one-part name, such as `clean(...)`, only matches a function with that exact name, which is normally a temporary function. When a call matches several different definitions, it is left as written.

A script passed to `Pipeline::from_sql` shares its functions with every table the script creates. In a [scheduled job](pipeline-analysis.md), each step's SQL keeps the `CREATE TEMP FUNCTION` statements that the step calls, directly or through another function. The step's lineage therefore follows those functions too. `trace_query_sql` models the functions its own script defines.

## When a call is left as written

A call is replaced only when the replacement means the same thing as the call. Otherwise the call stays in the query, and its argument columns remain its sources. Each such call adds a `udf_not_modeled` diagnostic that names the function and gives the reason code:

| Code | Cause |
| --- | --- |
| `not_sql` | The body is JavaScript or another language, or there is no body |
| `remote` | It is a remote function |
| `aggregate` | It is a user-defined aggregate function |
| `table_parameter` | It takes a `TABLE` parameter |
| `reads_tables` | The body has a subquery. A subquery could capture a column of the argument, so the body is not substituted |
| `call_form` | The call uses `*`, `TABLE`, named arguments, `DISTINCT`, `OVER`, or `ORDER BY`, `LIMIT` or `HAVING` inside the call |
| `argument_count` | The number of arguments differs from the number of parameters |
| `repeated_argument` | The body uses a parameter more than once and its argument might change between uses, for example because it contains `RAND()`, `GENERATE_UUID()`, a subquery or a non-deterministic function |
| `shadowed_parameter` | A lambda parameter, a `WITH(...)` binding or a date part in the body has the same name as a parameter |
| `ambiguous` | The name matches more than one definition |
| `recursive` | The function calls itself, directly or through other functions |
| `depth_limit` | Calls are nested more than 16 functions deep |

A body with a subquery can read a table, directly or through another function. Such a call adds `udf_reads_tables` instead. The tables count as reads of the model: they are its parents in the graph, and `impact` lists the model as an unknown reader of the columns that the body names. The value is traced to the arguments of the call, and its trace is incomplete because the columns of those tables are not among its sources. A subquery over an argument alone, such as `(SELECT SUM(x) FROM UNNEST(items) AS x)`, reads no table and stays `udf_not_modeled`.

Diagnostics contain function names and reason codes. They do not contain function bodies or argument values.

## Table functions

A call of a table function in `FROM` is traced through its query when a `CREATE TABLE FUNCTION` statement for it is in the project or in the definitions you supply. Without one, the call is the gap `table_function_unread`: the tables it reads are not known, so neither the graph nor `impact` is complete. The table functions of BigQuery itself, such as `ML.PREDICT` and `VECTOR_SEARCH`, are not this gap.

## Types

When a typed parameter accepts implicit coercion (`NUMERIC`, `BIGNUMERIC`, `FLOAT64`, `DATETIME`, `TIMESTAMP`, arrays, structs or ranges), its argument is passed through a `CAST`. A literal or query parameter passed to any typed parameter is cast too. A declared `RETURNS` type of these kinds is applied to the body in the same way. `ANY TYPE` parameters receive their arguments unchanged. For example, `cents(amount)` with `cents(x NUMERIC) AS (CAST(ROUND(x * 100) AS INT64))` traces as `CAST(ROUND(CAST(amount AS NUMERIC) * 100) AS INT64)`.

## What changes and what does not

Only column lineage reads the modeled query. This covers trace hops, their expressions, sources, row filters and grain. `Pipeline::model_query` and `Pipeline::parsed_queries` still return each query as written. Duplicate detection, expression search, refactors and other tools that compare or edit SQL therefore see the calls and not the inlined bodies.

`transform_summary` classifies columns from the query as written. A UDF call is classed as `derived_expression` even when its body only copies or casts its argument.

`kumosql::sql::udf` exposes the same machinery for a single query: `UdfRegistry::add_sql` reads definitions, and `inline_query` returns what it modeled and what it left as written.

[Project sessions](project-session.md) analyse a project that defines a persistent function as one part, because a call in any model may resolve to it.
