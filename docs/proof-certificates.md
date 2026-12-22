# Local proof replay (#106)

`kumosql::prover::certificate::record(before, after, &options)` returns a serializable
`Certificate`. To check a claim, deserialize it with Serde and call
`replay(&certificate, before, after, &options)` using **independently supplied** inputs.
Neither path invokes the production prover, an oracle, a solver, a file or the network.
The caller controls storage. Fingerprints omit raw SQL, names and literals but can be
guessed or correlated. Keep certificates local like the SQL; do not log untrusted
serialized data or decoder errors.

`Ok(())` checks only the [successful-results scope](equivalence-contract.md) for two
valid BigQuery queries in the same resolution context: equal unordered typed bags,
including exact exposed names unless `compare_names` is false. It does not certify
error freedom, authorize a substitution, or change production verdicts. Unsupported
shapes or settings return `Unsupported`; inconsistent evidence returns `Invalid` or
fails decoding. None is a refutation.

## Command line

```sh
kumosql certificate "SELECT id FROM orders WHERE k > 10 AND k > 5" "SELECT id FROM orders WHERE k > 10" --schema schema.sql --save filter.json
kumosql certificate "$(cat before.sql)" "$(cat after.sql)" --schema schema.sql --check filter.json
```

The first command prints and saves a certificate (`status` is `certified`). The second replays it
on the queries and the schema given then: `still_holds`, `invalid` or `unsupported`. It also covers
`GROUP BY` of one `INT64` key against `SELECT DISTINCT`, in both directions
(`certificate::group_distinct` in Rust). `--ignore-names` leaves the output names out of the claim;
give it both times. A certificate file holds fingerprints and column positions, not SQL.

## Two directional rules

- `SELECT id FROM orders WHERE k > 10 AND k > 5` → `SELECT id FROM orders WHERE k > 10`.
  Both tests must use the same direct INT64 column and INT64 literals with the larger
  threshold first. A TRUE first test implies the second; a NULL fails both filters.
  Replacing 5 by 11 makes `k = 11` a witness against dropping the second test.
- `SELECT o.id FROM orders o LEFT JOIN (SELECT k FROM dim GROUP BY k) d ON o.k = d.k`
  → `SELECT o.id FROM orders o`. Grouping supplies uniqueness, not a declared key.
  Direct INT64 equality against a fixed probe cannot match two different groups.
  Each left row contributes one output, even for NULL or no match. The sole projected
  column must come from the unchanged left scan. Without grouping, one order and two
  dimension rows with `k = 1` give two outputs instead of one.

Supply exact lower-case table identities and complete ordered column layouts in
`ProveOptions.schema`. Only direct INT64 references are used. V1 rejects stars, CTEs,
additional joins or predicates, mixed comparisons, ordered observations, tie coupling,
extended syntax and inputs outside 8192 ASCII bytes or 96 significant tokens per query.
Version 1 rejects backslashes anywhere in either input before tokenization, even in
comments, to avoid interpreting escaped identifiers as different columns or tables.
Search, timeout and conditional-proof options do not take part. Replay reconstructs
the one allowed proof for the claimed conclusion from fresh typed plans; it does not
search for another proof or trust the graph. Every step must match in order, including
its version, scan ordinals and exact backwards references. Assumptions, observations
and candidate conditions are never admitted. No schema key, non-null declaration,
foreign key or unrelated table enters the certificate.

## Reproduction and invalidation

The [synthetic join certificate](../crates/kumosql-prover/tests/fixtures/grouped_left_certificate.json)
uses the two join SQL strings above verbatim (no semicolons), default bag/name options
and the following compact JSON as the schema fingerprint input. Tables are sorted;
column order is significant. All three digests are lowercase SHA-256 over UTF-8 bytes.

```json
{"dim":[["k","INT64"]],"orders":[["id","INT64"],["k","INT64"]]}
```

Run `cargo test --locked --offline -j2 -p kumosql-prover --test certificate`.
The fixture test checks replay before recording and comparing the serialized value.
Hashes bind inputs, not authorship. On a rule correction bump the emitted step version
(currently shared across rules); for changed binding, lowering or observation semantics
bump the format version. Reject old certificates and regenerate from the original
inputs with the corrected checker, never by editing versions or fingerprints.
