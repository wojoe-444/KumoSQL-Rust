# Known differences

Teams often accept, and document, a difference between an old and a new model: a reclassification
that moves a small share of rows between categories, a column dropped on purpose. Every comparison
then reports the pair as `broken`, which trains people to ignore the tool. A **known-differences
file** records those differences. A comparison that differs only inside them reports
`known_difference` with the entry ids. Anything outside them still fails, exactly as before.

Nothing here runs SQL, calls a service or writes a file. The file is read from the path you give.

## The file

YAML or JSON: a list of entries, or a mapping with one key, `known_differences`. A `.json` file is
JSON, `.yml` and `.yaml` are YAML; any other name is read as JSON when the text starts with `{` or
`[`, and as YAML otherwise. The file is limited to 2 MB and 500 entries.

```yaml
known_differences:
  - id: tier_remap
    models: {old: shop.orders_v1, new: shop.orders_v2}
    columns: [tier]
    predicate: "l.tier = 'basic'"
    expected: {max_row_share: 0.02, max_rows: 500}
    reason: Basic accounts were merged into the standard tier.
    owner: data-platform
```

| Key | Required | Meaning |
| --- | --- | --- |
| `id` | yes | Letters, digits, `_`, `.` or `-`, at most 80 characters. Unique, case ignored. It is what the report carries. |
| `models` | no | `{old: NAME, new: NAME}` or `[OLD, NEW]`. Without it the entry applies to every comparison. With it, the entry applies only when the compared models are named and match: a name matches when it equals the other, or is a dotted suffix of it (`orders_v1` matches `shop.orders_v1`). |
| `columns` | one of `columns` and `predicate` | Output columns whose values may differ. |
| `predicate` | one of `columns` and `predicate` | One read-only SQL condition over a joined row of a keyed comparison: `l.col` is the old side, `r.col` the new side, a bare `col` matches when either side's row satisfies it. It is embedded as text in generated SQL and never run by KumoSQL. It must be one condition: no semicolon, subquery, aggregate, window function or query parameter. |
| `expected` | no | `max_row_share` (0 to 1: the share of the keys present on either side) and/or `max_rows`. See below. |
| `reason`, `owner` | no | Text for the reader, at most 500 characters. |

An entry needs `columns` or a `predicate`, because with neither it would excuse every difference.
Unknown keys, a duplicate `id` and a predicate that is not one condition are input errors
(`bad_input`). The message names the entry or the key and never repeats the rest of the file.

## Where it applies

Give the file with `--known-differences FILE`, or set `known_differences` in
[`kumosql.yaml`](config.md); the flag wins. `--old-model` and `--new-model` name the models the
entries' `models` are matched against.

### `semantic-parity`

The legacy query and the replacement are compared again with the columns of the applicable
**column entries** left out of both sides (the same mechanism as `--columns`). The verdict becomes
`known_difference` only when that comparison is `equivalent` or `parity_with_assumptions`, so a
difference is called known only when every differing column is inside an entry. This applies to a
`broken` and to an `unproven` pair.

* A difference outside every entry keeps the verdict (`broken` or `unproven`) and every break. The entries whose
  columns a break names are listed under `known_differences.applied`, and a note says that a
  difference outside them remains.
* `known_difference` is never `equivalent`. `admission_permitted` is `false` with the rule
  `known_difference.not_equivalent`, so nothing is applied automatically on its strength. The
  breaks the entries account for move to `known_differences.known_breaks`, the assumptions and
  `reconciliation_sql` are those of the comparison without the known columns, and the verdict
  carries the entry ids in `known_differences.applied`.
* An `equivalent` or `parity_with_assumptions` result is never changed. Every entry that applies to
  these models is then `stale`.
* An entry the final verdict does not need (the pair still agrees with its columns put back) is
  `stale`, not `applied`.
* An entry with a `predicate` is about rows, and no offline check can show that the differing rows
  lie inside it. It is listed under `unchecked`, and the verdict does not rely on it. Use it with
  `reconcile-sql`.
* An entry with `expected` is a claim about data. Offline, it is listed under
  `magnitude_unchecked`; `reconcile-sql` checks it.

### `reconcile`

Runs the comparison of `reconcile-sql` on [local rows](cli.md#checks-on-local-rows), so the rows each
entry accounts for, its staleness and its expected size are in the result.

### `reconcile-sql`

Each applicable entry is written into the comparison as one more condition, after any rules, and
the rows it accounts for count as `explained` the way a [rule](upstream/docs/reconcile.md#known-difference-rules)'s
rows do. A row is accounted for by an entry only when:

* both sides have the row and no compared column outside the entry's `columns` differs (when the
  entry has `columns`), and
* its `predicate` holds (when it has one).

An entry with only a `predicate` explains whole rows, including keys present on one side only, like
a rule does. A row that differs in a column outside every entry stays unexplained.

**Expected size.** An entry with `expected` explains rows only while the rows it matches stay
within the bound; past it, none of its rows are explained, so the difference is reported normally.
The generated query holds the check in two columns of its result, `k<N>_rows` (the rows the entry
matches) and `k<N>_within` (whether that is within `max_rows` and within `max_row_share` of the
keys present on either side); `known_differences.checks` names them. `<N>` counts entries after
any rules, starting at 1 (no rules are read by `reconcile-sql`, so it is the entry's position among
the entries that apply).

The report's `known_differences` member lists:

* `applied`: the entries written into the query;
* `stale`: entries that can match nothing in this comparison, because none of their columns is
  compared or their predicate names a column a side lacks (a note says which). An entry that is
  well-formed but matches no row in the data cannot be known offline: when the query is run, the
  entry's `matching_rows` of the result is `0`. `kumosql reconcile`, which runs on local rows, lists every
  entry with `matched_rows`, `matching_rows`, `within_expected` and `stale`;
* `not_applicable`: entries about other models.

Reconciliation SQL is still read-only and is validated by `validate_readonly_query`. The
billing and read-only safeguards of the commands that run it are unchanged.

## Library

`kumosql_analysis::known_differences` parses the file (`parse_text`, `load`) and reads a
`semantic-parity` request through it (`check_with_known_differences`).
`kumosql_analysis::reconcile::ReconcileOptions::known` takes the entries for a reconciliation
(`plan_reconcile`, `reconcile`); its plan carries a `KnownDifferenceReport`.
