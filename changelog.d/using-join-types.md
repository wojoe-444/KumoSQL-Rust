### New

- **`USING` joins prove from declared types.** The premise that both sides of `USING (k)` hold one type is discharged when `--schema` declares equal types (through `SELECT *` CTEs too), and is never proved across differing ones. Where a type is not declared, the premise names the columns, comes with an `INFORMATION_SCHEMA.COLUMNS` check query and is admitted by `--admit data`.
- **Rust API.** `AdmissionPolicy` has a new field, `authorized_column_types`, and `MissingPremise` of `unadmitted` has `check_sql`; code that builds either with a struct literal must name them.
