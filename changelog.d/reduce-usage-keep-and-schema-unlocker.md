### Changed

- **`reduce` accepts a usage export or protected pattern as its only keep root.** `kumosql reduce PROJECT --usage views.csv` (or a `usage` or `protected` key in `kumosql.yaml`, `--protect-schema`, `--protect-name`) no longer needs `--keep` or `--keep-file`. The same holds for `kumosql_api::reduce` with an empty `keep` and for Python `kumosql.reduce`, whose `keep` argument is now optional. With no keep root at all, `reduce` fails with a `bad_arguments` error that names every input that would do. Roots that match no action give a `bad_arguments` error saying the keep-set is empty, instead of a generic failure.
- **`--keep-file` shape errors name the accepted fields.** A keep file that holds none of the accepted fields, an unknown list under `auto_roots`, or a member that is not a list of names is refused with an error naming `explicit` and `auto_roots.{no_readers,usage_exports,protected}`.

### Fixed

- **A floating-point aggregation reason now asks for the schema.** The `missing_schema` reason for an aggregate over a FLOAT64 or untyped column resolves through the schema (`resolution.kind: schema_column`), so its unlocker is `{"kind": "missing_input", "input": "schema"}` instead of `facts`, matching its message (declare exact numeric types in the schema).
