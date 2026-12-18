# Feature profiles

The default build exposes `Kumo` and `Query`. With defaults disabled, enable `rewrite` for the full query API, including optimization.

The `kumosql` crate is a facade over the workspace crates. Each of its modules has a Cargo feature,
so an application that only parses SQL, only proves queries or only reads a Dataform project can
build just that part. You choose features by what the application does, not by the workspace layout.

The ordinary dependency is unchanged: `kumosql = "0.4.0"` turns on the default `local` feature,
which exposes every module that runs on your machine, as before. The `bigquery` and `mcp` features
are still explicit opt-ins, and the default build still has no HTTPS transport.

## Choosing a profile

Turn the default features off and name the profile:

```toml
[dependencies]
# Parse, print and format GoogleSQL.
kumosql = { version = "0.4.0", default-features = false, features = ["parser", "formatter"] }
```

| Profile | Features | Modules exposed | For |
| --- | --- | --- | --- |
| Parser and formatter | `parser`, `formatter` | `core`, `sql` | Tokenize, parse, print and format SQL and SQLX |
| Proof | `proof` | `core`, `sql`, `prover`, `facts`, `contracts`, `checks` | Prove equivalence and containment, declare facts and contracts, generate violation SQL |
| Dataform project and lineage | `dataform`, `lineage` | `core`, `sql`, `prover`, `facts`, `types`, `pipeline` | Load a project from a folder or from memory, order models, trace lineage, assess impact |
| Rewrite | `rewrite` | the project modules, `eval`, `rewrite` | Verified rewrites and the in-memory evaluator |
| Everything local (default) | `local` | every module except `mcp` | Existing applications |
| BigQuery | `bigquery` | `bq`, with `bq::ReqwestTransport` | Requests to your own Google Cloud project over the built-in HTTPS transport |
| MCP | `mcp` | `mcp` | The protocol library over streams you provide |

`parser` and `formatter` are the same build today; name the one that says what the application
does. Likewise `dataform` and `lineage`.

Combine features freely. For example, a language server that formats SQL and proves rewrites uses
`features = ["formatter", "proof"]`, and a project tool that also queries BigQuery uses
`features = ["dataform", "bigquery"]`.

## Module features

Every module except `core` (always present) has a feature of the same name. A module feature also
turns on the modules its API is built on, so the types its functions take and return are always
nameable. `bq` is the exception: the project, rewrite and analysis crates use the offline BigQuery
types internally, but `kumosql::bq` appears only when you ask for `bq` or `bigquery`.

| Feature | Also turns on |
| --- | --- |
| `sql` | |
| `facts` | |
| `checks` | `facts` |
| `prover` | `sql` |
| `contracts` | `facts`, `prover` |
| `eval` | `sql` |
| `duckdb` | `sql` |
| `types` | `sql`; with `prover`, the prover's written-column type inference (below) |
| `bq` | the built-in service-account signer (`bq::RsaJwtSigner`) |
| `pipeline` | `facts`, `prover`, `sql`, `types` |
| `rewrite` | `eval`, `pipeline` and its modules |
| `analysis` | `duckdb`, `eval`, `pipeline` and its modules |
| `refactor` | `analysis`, `contracts`, `rewrite` and their modules |
| `assets` | `pipeline`, `refactor` and their modules |
| `local` | all of the above |
| `bigquery` | `bq`, and the HTTPS transport in `bq` (and in `mcp` when both are on) |
| `mcp` | |

The `kumosql` crate's own documentation carries the same table.

## What each build contains

These are packages in the normal dependency graph (`cargo tree -e normal`, build and dev
dependencies excluded), resolved from the repository's `Cargo.lock` while the workspace version was 0.3.2, before the 0.3.5 release. "Workspace crates"
counts `kumosql` and the `kumosql-*` crates among them.

| Profile | Features (default-features = false) | Packages | Workspace crates |
| --- | --- | ---: | ---: |
| parser | `parser,formatter` | 47 | 3 |
| proof | `proof` | 66 | 7 |
| project | `dataform,lineage` | 104 | 8 |
| rewrite | `rewrite` | 113 | 10 |
| local (default) | `local` | 142 | 16 |
| local + mcp | `local,mcp` | 143 | 17 |
| local + bigquery | `local,bigquery` | 186 | 16 |

Before these features every application built the 142 packages of the default. The project
profile needs `kumosql-bq` for its offline BigQuery types. `kumosql-bq` now builds its RSA signer
only with its `rs256` feature, so the project profile leaves out `rsa`, `rand` and the crates they
bring: `kumosql-pipeline` alone resolved 120 packages before and 103 now. This is the `rsa` part
of finding D-4 of the [maintenance cost audit](maintenance-cost-audit.md); `url` and `uuid` stay.
The offline `kumosql` command and the Python bindings no longer build `rsa` either (16 packages
fewer in `bindings/python/Cargo.lock`).

`scripts/check-feature-profiles.sh deps` prints this table and fails when a profile pulls in a crate
it should not:

* no profile except `bigquery` builds `reqwest`, `hyper`, `h2`, `rustls`, `native-tls` or `openssl`;
* the parser profile builds none of the prover, pipeline, evaluator or BigQuery crates;
* the proof profile builds no pipeline, evaluator, types or BigQuery crate;
* the project profile builds no evaluator, DuckDB, analysis, rewrite or workbook (`zip`,
  `roxmltree`) crate, and no `rsa`.

### Proofs without `types`

`kumosql-prover` has its own `types` feature, off by default, which the `kumosql` features
`types`, `pipeline` and everything built on them turn on (as do the command, the API and MCP
crates and the Python bindings). With it, `prove_statements` infers the output column types of
`CREATE TABLE ... AS`, `CREATE VIEW ... AS` and `INSERT ... SELECT` queries to show that the
written columns agree. The proof profile builds no `kumosql-types`, so there only the structural
rules apply: identical queries, the same item over the same sources, or the same base column. A
pair whose written column types those rules do not establish, such as
`SELECT a AS x ... WHERE a = 1` against `SELECT 1 AS x ... WHERE a = 1`, is `Unknown` in the proof
profile and `Proven` with `types`. No profile proves a pair whose written columns are not shown to
agree. Add the `types` feature to the proof profile to get the inferred cases.

## Example applications

[`examples/profiles`](../examples/profiles) holds one small application per profile. Each depends
on `kumosql` by path with `default-features = false`, as an independent project would, and has
tests:

| Application | Features | What it does |
| --- | --- | --- |
| `kumosql-profile-parser` | `parser`, `formatter` | Parses a query, prints it canonically and formats it |
| `kumosql-profile-proof` | `proof` | Proves and refutes query equivalences |
| `kumosql-profile-project` | `dataform`, `lineage` | Loads a three-file Dataform project from memory with `pipeline::load_from_bytes`, orders it and traces a column to its source; nothing is read from or written to disk |

```sh
cargo run --locked -p kumosql-profile-project
cargo test --locked -p kumosql-profile-parser -p kumosql-profile-proof -p kumosql-profile-project
```

Run them with `-p`: Cargo then resolves only that application's features. A `--workspace` build
unifies features across all members and turns everything on.

Release binaries of the examples (`scripts/check-feature-profiles.sh sizes`: `cargo build
--locked --release`, the workspace's `opt-level = 3` and thin LTO), measured with Rust 1.100.1 on
x86_64 Windows (MSVC):

| Application | Release binary (bytes) |
| --- | ---: |
| `kumosql-profile-parser` | 4,332,804 |
| `kumosql-profile-proof` | 7,748,674 |
| `kumosql-profile-project` | 8,443,256 |

The `feature profiles` CI job prints the dependency table and the Linux sizes in its step summary
on every run. Sizes vary with the compiler and target; the dependency counts depend only on
`Cargo.lock`.

## Checks

`scripts/check-feature-profiles.sh` runs from the repository root (Bash and Node.js):

| Command | Checks |
| --- | --- |
| `deps` | The table above, the forbidden crates, and that the default build has no HTTPS stack |
| `features` | `cargo check --all-targets` of `kumosql` with no features and with each feature alone, so no supported combination fails for a missing feature |
| `independent` | Copies each example outside the workspace with the repository's `Cargo.lock`, builds and tests it, and checks it resolves the same packages and versions as inside the workspace |
| `sizes` | Release binary sizes of the examples |

CI runs all four in the `feature profiles` job, besides the workspace tests with all features and
the `kumosql` tests with default features. Everything runs locally; Cargo may download missing
crates into its cache.

## Migrating

* **`kumosql = "…"` with default features:** nothing changes. The default `local` feature exposes
  the same modules as before.
* **`default-features = false`:** through 0.3.2 the `kumosql` crate had no default features, so this
  setting changed nothing and every module was present. It now leaves only `kumosql::core`. Add the
  modules or a profile you use, or `features = ["local"]` to keep everything. No crate on crates.io
  depends on `kumosql` (checked on the crates.io reverse-dependency API), and no manifest in this
  repository sets it.
* **`features = ["bigquery"]` or `["mcp"]` with default features:** unchanged. With
  `default-features = false`, `bigquery` alone gives `bq` and `mcp` alone gives `mcp`; add `local`
  or the modules you use.
* **`kumosql-bq` directly with `default-features = false`:** the built-in RS256 signer
  (`rs256::RsaJwtSigner`) and the default service-account signing of `Authenticator::new` now
  need the `rs256` feature, which `kumosql-bq`'s defaults and `reqwest-transport` turn on. Without
  it a service-account key is refused with `AuthError::Unsupported` naming the alternatives, and
  no other account is used instead; supply your own signer with `Authenticator::with_signer`.
  The workspace crates that depend on `kumosql-bq` this way do not sign service-account JWTs.

## Privacy

Every profile except `bigquery` is built without an HTTP client. Turning a feature on starts no
service and sends nothing; the examples read nothing from disk and write nothing. Diagnostics of
the project loader name the path and a reason code, not file contents, and a service-account
refusal never contains the key.
