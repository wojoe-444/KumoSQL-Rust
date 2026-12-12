# Project refactoring

Use `kumosql::refactor::pipeline_equivalence::prove_pair` to compare two models in a loaded pipeline. The `consolidate`, `shared_models`, and `table_minimizer` modules expose other specific refactor proposals and their proofs.

Use `kumosql::refactor::project_reduction::reduce_project` with `ReduceOptions` to search for a smaller project that preserves the selected outputs. Inspect the proposed edits and proof evidence before applying changes. A timeout or unknown result leaves the proposed change unproven.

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
