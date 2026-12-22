### New

- **`kumosql prove --statements`** compares scripts, `MERGE` and other DML, and whole SQLX files, one statement at a time. Before, `prove` took only queries.
- **`kumosql prove --facts FILE`** lets a proof use declared keys, `NOT NULL` columns and functional dependencies. A fact can also say that a `FLOAT64` column never holds `NaN` (`not_nan`), here and in every other command that takes `--facts`.
- **`--trust-checks` and `--trust-enforcement`** of `contracts-admit`, `contracts-withdraw` and `facts-propagate` say that a claim in a contract file is true. Without them the `strict` policy admits nothing, and until now that needed the Rust API. `--policy snapshot --snapshot ID` admits only facts that were checked on one table snapshot.
- **`kumosql prove --now SECONDS`** judges contracts at a moment, so a contract with an `expires_at` can be used.
- **`kumosql join-order --table NAME=FILE`** collects its statistics from data files, and `--save-stats FILE` keeps them. Before, only the Rust API could create a statistics file.
