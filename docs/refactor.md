# Project refactoring

## Get advice from SQL or SQLX text

Both advisors run locally on strings. They need no project registration, workspace, settings file, or temporary directory. They never run the SQL.

```rust
use kumosql::refactor::{advisor, incremental_fit};
use serde_json::json;

let sql = "SELECT id, updated_at FROM events";
let fit = incremental_fit::advise_query(sql);
assert_eq!(fit[0].edges[0].watermark.as_deref(), Some("updated_at"));

let jobs = [json!({"referenced_tables": ["recent"], "total_bytes_billed": 25000000})];
let advice = advisor::advise_sql([("recent", sql)], &jobs).unwrap();
assert_eq!(advice.candidates[0]["id"], "store:recent");
```

For incremental fit, `advise_queries` treats each named SQL query as a full refresh. Use `advise_script` or `advise_sql` when supplying a schema or cost assumptions. A suggested pattern still needs verification after conversion.

For materialization advice, `advise_sql` treats named queries as views. Use `advisor::advise_script(sql, &jobs)` for a bare query named `query` or a script with explicit `CREATE VIEW` and `CREATE TABLE ... AS SELECT` definitions. Use the exact model name in `referenced_tables` for reads or `destination_table` for builds. Jobs without billed bytes are excluded. Empty history produces no candidates. An undeclared external input makes freshness conditional.

Both modules accept a single action with `advise_sqlx` or a collection of `(name, sqlx)` pairs with `advise_sqlx_models`. Supply a model name without a file extension. A literal config name takes precedence. The static loader resolves references between actions in memory.

```rust
use kumosql::refactor::incremental_fit;

let actions = [
    ("events", r#"config { type: "view" }
        SELECT id, updated_at FROM raw.events"#),
    ("recent", r#"config { type: "table" }
        SELECT id, updated_at FROM ${ref("events")}"#),
];
let fit = incremental_fit::advise_sqlx_models(actions).unwrap();
assert_eq!(fit[0].model, "recent");
```

Use `advise_sqlx_with_options` in either module to pass the same pairs with custom options. The materialization advisor also takes job records as its second argument.

## Verify and reduce models

Use `kumosql::refactor::pipeline_equivalence::prove_pair` to compare two models in a loaded pipeline. The `consolidate`, `shared_models`, and `table_minimizer` modules expose other specific refactor proposals and their proofs.

Use `kumosql::refactor::project_reduction::reduce_project` with `ReduceOptions` to search for a smaller project that preserves the selected outputs. Inspect the proposed edits and proof evidence before applying changes. A timeout or unknown result leaves the proposed change unproven. Set `ReduceOptions::work_budget` to bound the search by prover work instead of time (equal inputs and budget give the same patch) and `ReduceOptions::proof_cache` to reuse proofs across runs; see [proof records](proof-records.md).

A file whose header marks it as generated from a spec (see [generated files](config.md#generated-files)) is left as written by `reduce_project` and refused by `consolidate_tables`: the next generation run would overwrite the edit. Set `ReduceOptions::include_generated` or `ConsolidateOptions::include_generated` (CLI `--include-generated`, Python `include_generated=True`) to allow it. `ReduceOptions::generated_marker` overrides the default marker. The reduction lists each generated file in `ProjectReduction::generated` and names its spec in the `removed` and `fixed` entries.

Set `ReduceOptions::keep_policy` (`project_reduction::keep_set::KeepPolicy`) to protect and preview. `usage` lists the tables usage exports name (`UsageRef { table, source }`), `protect_schemas` and `protect_names` hold globs, `allow_delete` names actions that may go anyway, `keep_file` carries a saved `KeepSet`, and `preview` plans without proving. Put `"auto"` in the keep list to also keep every action that only assertions read, or nothing reads. Every root (a usage-export table, a protected match, an `auto` pick) stays in the project as written: it is never deleted, rewritten away or folded. `ProjectReduction::to_json` adds `keep_set` (`{explicit, auto_roots: {no_readers, usage_exports, protected}}`, readable back with `KeepSet::from_json`), `keep_refusals`, `deletion_groups` (every deletion and fold by reason, with its evidence) and `preview`. See [the CLI guide](cli.md#reduce-the-keep-set-and-the-preview).

`ReduceOptions::assertions` (`project_reduction::AssertionMode`) sets how assertions are treated. The default, `Guarding`, keeps every assertion that checks a table a kept action reads (and what it reads), and drops only an assertion that checks nothing a kept action reads; `Strict` drops none. `ProjectReduction::retained_assertions` lists each kept assertion with the dependency that keeps it, `dropped_assertions` gives each drop a `code` and reason, and `fact_dependencies` names the assertion or declaration that supplies each declared key or NOT NULL column and the kept outputs whose proofs may rest on it. A declared fact whose running assertions are all dropped or disabled is removed before the search, so no move rests on it. See [the CLI guide](cli.md#reduce-assertions).

Set `ReduceOptions::compiled_graph` to a parsed `dataform compile --json` value to take dependencies and declarations from the compiled graph. The edits still apply to the original `.sqlx` text, so `${...}` expressions and `js` blocks keep their bytes. `ProjectReduction::resolution` counts actions taken from the graph and from raw SQLX.

### Congruence

Set `ProveModelsOptions::congruence` (and `shared_choice`) or `MinimizeOptions::congruence` to try [congruence](prove-and-checks.md#prove-an-edit-by-congruence) when the layer and inlined proofs fail: the changed CTEs, derived tables or branches are proven one by one and everything outside them must be identical. An unchanged tie-dependent clause no longer blocks the model, but a proof that rests on it needs `shared_choice` and is never admitted automatically. The method is `congruence` and `lemmas` lists each changed subtree.

## Refactor inline SQL and SQLX

Pass named snippets directly. These calls run locally in memory and require no workspace, settings file, source catalog, or project directory.

For plain SQL, use `shared_models::repeated_ctes_sql` and `extract_shared_cte_sql` to get rewritten queries. Use `project_reduction::reduce_queries` with `None` for the optional schema to get a patch with `<name>.sql` paths.

For SQLX, the following example finds a common CTE and separately reduces the original inputs to one requested output.

```rust
use kumosql::refactor::project_reduction::{reduce_sqlx, ReduceOptions};
use kumosql::refactor::shared_models::{
    extract_shared_model_sqlx, repeated_ctes_sqlx, ExtractOptions,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let models = [
        ("orders", "SELECT 1 AS id, 2 AS amount"),
        ("ids", r#"config { type: "view" }
            WITH paid AS (SELECT id, amount FROM ${ref("orders")} WHERE amount > 0)
            SELECT id FROM paid"#),
        ("amounts", r#"WITH paid AS (SELECT id, amount FROM ${ref("orders")} WHERE amount > 0)
            SELECT amount FROM paid"#),
    ];
    let options = ExtractOptions { min_nodes: Some(3), ..Default::default() };
    for group in repeated_ctes_sqlx(models, 3)? {
        if group.extractable() {
            let patch = extract_shared_model_sqlx(models, &group.id, &options)?;
            println!("{} {}", patch.new_file, patch.verdict());
        }
    }
    let reduction = reduce_sqlx(models, &["ids"], &ReduceOptions::default())?;
    println!("{} {}", reduction.verdict(), reduction.actions_after);
    Ok(())
}
```

Each SQLX pair supplies a unique file stem and the original source text. Patch paths are virtual `definitions/<name>.sqlx` paths. A SQLX config can override the target name used by `ref()` and the list of outputs to keep. Use the same minimum node count for discovery and extraction. Without a default dataset, a generated name such as `paid_shared` avoids colliding with the local `paid` CTE. Inspect the patch's `files`, `checks`, and `diagnostics` before using the edits.

To compare complexity, `project_reduction::project_score_sql` accepts SQL strings and `project_score_sqlx` accepts named SQLX pairs. The SQLX score counts rendered queries and excludes declarations. Only an explicit call to `ProjectReduction::apply` writes changes to disk.
