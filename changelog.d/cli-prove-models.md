### New

- **`kumosql prove-models PROJECT LEFT RIGHT`** proves that two models of a project return the same rows, through the models upstream of them. When they differ, it shows source rows on which they do. With `--equivalences` the proof can use the tables that `kumosql equivalence add --whole` saved as equal; no command read them until now.

### Fixed

- **A `--schema` table named without its project** now supplies columns and types to the proofs of `consolidate` when the project names the table in full.
