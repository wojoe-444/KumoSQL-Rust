# Try KumoSQL 0.4.4 offline

Install the [published CLI](cli.md#published-cli-036) and use a repository checkout for the fixtures. From the repository root, run

```sh
kumosql --version
cd crates/kumosql-cli/tests/fixtures
kumosql actions dataform
kumosql malloy resolve malloy orders regions.region_label customer.address.city customer.zip --schema schema.json
kumosql containment profiles.json sales.region_code regions.code
kumosql containment profiles.json sales.country regions.code
```

These commands read local fixtures and print results. They need no credentials, warehouse access, or project of your own. Check that the version is `0.4.4` and compare the reports:

- **Dataform:** `orphans` has an unresolved reference to `missing_table`. The intentionally broken `definitions/broken.sqlx` appears in `unknown` with code `sqlx_parse_error`. Exit status 0 means the report was produced, not that every file parsed.
- **Malloy:** the joined field and nested city resolve as `ok`; `customer.zip` is `missing`.
- **Containment:** the first result is `contained` with `nulls_in_a` equal to 1. The second is `not_contained` with missing examples `DE` and `FR`. These results describe saved profiles, not live tables.

For an intentional input error, stay in the fixtures directory and run `kumosql actions dataform --schema bad_schema.json`. Expect exit status 2, a JSON error with kind `bad_schema_file` on stdout, and a diagnostic on stderr.

## Check the published guides

Before publishing, run `node docs/check-release.mjs --local` from the repository
root to check the CLI and compile the examples against the checkout. This builds
the CLI in the workspace target directory and creates a separate Cargo project
under `target/release-check`. Cargo may download dependencies.

From the repository root, run `node docs/check-release.mjs` with Node.js and
Cargo installed. This downloads crates as needed, installs the published CLI under
`target/release-check` and compares its help with the published command table.
It also builds the Rust examples in an independent project there and runs the
self-contained examples, including the assertion round trip.

## Optional feedback

KumoSQL sends no test results automatically. If you choose to [open an issue](https://github.com/wojoe-444/KumoSQL-Rust/issues/new), include the version, OS, fixture command, and expected versus actual status. For a different case, use the smallest synthetic example that reproduces it. Omit credentials, real SQL or data, private identifiers, local paths, and full reports or logs.
