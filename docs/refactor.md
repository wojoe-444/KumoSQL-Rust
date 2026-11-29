# Project refactoring

Use `kumosql::refactor::pipeline_equivalence::prove_pair` to compare two models in a loaded pipeline. The `consolidate`, `shared_models`, and `table_minimizer` modules expose other specific refactor proposals and their proofs.

Use `kumosql::refactor::project_reduction::reduce_project` with `ReduceOptions` to search for a smaller project that preserves the selected outputs. Inspect the proposed edits and proof evidence before applying changes. A timeout or unknown result leaves the proposed change unproven.
