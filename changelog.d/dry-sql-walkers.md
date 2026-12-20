### Changed

- **Canonical `kumosql-core` & `kumosql-sql` DRY primitives**: Added shared `fs::write_atomic`, `hash::sha256_*`, `text::{clip_ellipsis, truncate_chars}`, `glob::glob_match`, `expr_walk`, `quote`, `catalog`, and `has_sqlx_placeholder`, and migrated `kumosql-core`, `kumosql-bq`, `kumosql-rewrite`, `kumosql-eval`, `kumosql-types`, and `kumosql-duckdb` to eliminate ~580 lines of duplicated helpers and AST traversal loops.
