### Fixed

- **`shared-core` rewrites models with unresolved Dataform expressions.** They now get a `check_sql`, and an existing base that holds one can gain columns. Each expression has one name across models, and a note says what it stands for. Before, different expressions of two models could be taken for the same one.
- **`shared-core` rewrites `SELECT *` over tables whose columns are not known.** The base holds their rows whole when nothing narrower can be read.
- **`shared-core` keeps a rewrite whose stated assumptions the prover can break.** A note says so. A rewrite found wrong with nothing assumed is still dropped.
