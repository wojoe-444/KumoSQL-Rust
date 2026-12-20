### Changed

- **Dedicated `oracle` Cargo profile for the 10k-script lineage oracle.** Moved `[profile.dev.package.{kumosql-sql,kumosql-eval,kumosql-lineage}] opt-level = 2` out of `[profile.dev]` into `[profile.oracle]` (inheriting `test`) so normal dev and test builds compile unoptimized and faster. Default `kumosql-lineage` tests run a 64-script smoke slice; CI and `cargo test --profile oracle -p kumosql-lineage --test oracle -- --ignored` run the full 10,000-script sharded oracle.
