# Fix SQLFluff diagnostics in SQL and SQLX

Pass one GoogleSQL query or Dataform model and the codes you want to fix. Omitting the codes selects all eight. Codes are case-insensitive. KumoSQL edits all supported occurrences in a fixed order, then returns `sql`, `changed` and the distinct `applied` codes in execution order. An unresolved fix leaves the text alone. An unknown code is an input error.

```python
import kumosql

sql = '''config { type: "view" }
SELECT amount FROM ${ref("orders")} o JOIN customers c ON c.id = o.customer_id'''
result = kumosql.fix_sql(
    sql, ["RF02", "AM05", "ST09"],
    schema={
        "orders": {"fields": [{"name": "customer_id", "type": "INT64"},
                              {"name": "amount", "type": "NUMERIC"}]},
        "customers": {"fields": [{"name": "id", "type": "INT64"}]},
    },
)
print(result["sql"])
# config { type: "view" }
# SELECT o.amount FROM ${ref("orders")} o INNER JOIN customers c ON o.customer_id = c.id
```

Supply complete fields in physical column order. Python also accepts a schema path or `schema_text` with JSON or DDL. Pass guaranteed unique keys separately, for example `unique_keys={"customers": [["id"]]}`. A composite key uses one inner list with multiple names. These are caller assertions.

| Code | Edit |
| --- | --- |
| AM04 | Expand projection stars in column order using known table, CTE or derived columns. |
| AM06 | Match mixed GROUP BY and ORDER BY references to the first style where positions and names can be mapped. |
| RF02 | Qualify bare columns with a single known owner in multi-source queries. |
| ST11 | Remove an unused LEFT JOIN when a supplied or inferred key rules out additional rows. |
| ST03 | Remove unused top-level CTEs, including chains. |
| ST05 | Lift eligible FROM and JOIN subqueries into named CTEs using the existing checked lifter. |
| ST09 | Put the earlier relation first in qualified ON comparisons and reverse inequalities as needed. |
| AM05 | Make a bare JOIN explicit as INNER JOIN. |

SQLX config and operation blocks stay intact. Literal ref and resolve calls retain their spelling when their relation survives. A computed interpolation can affect bindings, so the fixer leaves that query alone. No JavaScript or SQL runs. The CLI reads only the input and any requested schema file. The text form writes no source files; [fixing files](#format-and-fix-sqlx-files-in-place) writes only with `--write`. Review the returned edits before applying them. For proof-gated optimization use `rewrite`.

## Other callers

```sh
kumosql fix 'SELECT * FROM orders' --rule AM04 --schema schema.json
kumosql fix 'SELECT o.id FROM orders o LEFT JOIN customers c ON o.customer_id = c.id' \
  --rule ST11 --schema schema.json --unique-keys '{"customers":[["id"]]}'
```

```rust
use kumosql::{fix_sql, types::TypeCatalog, UniqueKeys};

let mut tables = TypeCatalog::new();
tables.add_table("orders", vec![("id".into(), None), ("amount".into(), None)]);
let result = fix_sql("SELECT * FROM orders", &["AM04"], &tables, &UniqueKeys::new()).unwrap();
assert_eq!(result.sql, "SELECT id, amount FROM orders");
```

The Rust facade exposes `fix_sql` with the default or `rewrite` feature. A parsed `Kumo` query also offers `query.fix(&["AM04"], &keys)` using its schema. The implementation lives in `kumosql_rewrite::fix_sql`. JSON clients can use `kumosql_api::fix_sql` or native protocol operation `fix` with `sql`, optional `rules`, `schema_text` and `unique_keys`. MCP offers `fix_query` with project schemas, optional rule codes and a JSON string for unique keys.

## Format and fix SQLX files in place

`format` and `fix` also work on files and folders. Name a file or a folder as the SQL argument (an existing path is read as one) or pass `--path` once per path. A folder is searched for `.sqlx` files, and with `--include-sql` for `.sql` files; hidden folders, `node_modules` and symbolic links are skipped. `sql_files_not_read` counts the `.sql` files that were left out. A file named on the command line is read whatever its extension.

```sh
kumosql format definitions/                  # a diff in the "diff" member; nothing is written
kumosql format definitions/ --check          # exit status 1 when any file would change
kumosql format definitions/ --write          # replace each changed file in place
kumosql fix definitions/ --rule AM05 --write
kumosql format --path a.sqlx --path b.sqlx --sqlfluff ci/.sqlfluff
```

The document keeps `schema` `kumosql/format/v1` (or `fix/v1`) and carries `changed`, `mode` (`diff`, `write` or `check`), `files`, `written`, `sqlfluff` and `diff` in place of `sql`. `diff` is one `git apply` compatible unified diff of every changed file. `files` has one entry per file with `status` `unchanged`, `changed` or `skipped`. A skipped file has a `reason` code and is never touched: `not_utf8`, `mixed_line_endings`, `file_too_large` (over 4 MiB), `parse_error` (it does not parse), `template_changed` (a safety check, see below) or `not_one_parseable_query` (`fix`). Paths are shown as given with forward slashes, never absolute.

**Local side effect.** `--write` is the one place these commands write files. It replaces only the files that changed and that you named or that sit under a folder you named, in place, with the same bytes otherwise: a UTF-8 byte-order mark and uniform CRLF line endings are kept. Without `--write` nothing is written. `--write` and `--check` cannot be combined. The commands read the files, the `.sqlfluff` files and any `--schema`; they contact no service.

### What stays byte for byte

Config blocks, `js` blocks, `pre_operations` and `post_operations` blocks and every `${...}` expression stay exactly as written, including nested braces, backticks inside JavaScript and expressions inside string literals, comments and names such as `tbl_${n}_end`. Content is never reordered around them. Before a file is replaced, the ordered list of those spans is compared before and after; if it differs the file is skipped as `template_changed`. The formatter itself only changes whitespace and the case of keywords, built-in function names, literals and types, and re-checks the token stream and the parsed statements before it returns.

### The project's SQLFluff configuration

`format` reads the `.sqlfluff` files from the folder of each file up to the repository root (the first folder that holds `.git`, else the filesystem root); the nearest file wins key by key. `--sqlfluff FILE` uses one file for every path instead. SQL given as text or on standard input has no folder, so `format` uses its own style for it unless `--sqlfluff FILE` names one. The format is SQLFluff's INI (`[section]`, `key = value`, `#` and `;` comments, indented continuation lines). Nothing is evaluated, and `setup.cfg`, `tox.ini` and `pyproject.toml` are not read.

| Setting | Honored as |
| --- | --- |
| `dialect` | `bigquery` only; any other dialect is listed in `not_honored` |
| `rules`, `exclude_rules` | Codes (`LT01`), names (`layout.indent`), groups (`layout`, `capitalisation`, `core`, `all`). Absent `rules` selects every rule below except `CP02`. |
| `max_line_length` | LT05 reflow width, 20 to 500; `0` turns LT05 off |
| `indent_unit`, `tab_space_size` | LT02 indentation (`space` or `tab`; size 1 to 8). Read from `[sqlfluff:indentation]`, `[sqlfluff:rules]` or `[sqlfluff]`. |
| `capitalisation_policy` / `extended_capitalisation_policy` | Per rule: `capitalisation.keywords` (CP01), `.functions` (CP03), `.literals` (CP04), `.types` (CP05). `consistent`, `upper`, `lower`, `capitalise`. |
| `[sqlfluff:layout:type:comma] line_position`, `comma_style` | `trailing` or `leading` commas (LT04) |

The layout rules LT01 to LT15 are applied as one formatter whose output is already SQLFluff's default layout for the elements listed in [the rule table](#format-rules). A project that has a `.sqlfluff` is formatted with SQLFluff's defaults for every key it leaves out (`consistent` capitalisation, four-space indents, 80 columns); with none, KumoSQL's own defaults apply (upper case, two spaces, 80 columns).

`sqlfluff` in the output lists `found`, the `sources` read (relative to the folder you gave, `..` for a parent), the `applied_rules` and `not_honored`: every configured rule or setting KumoSQL cannot honor, by rule name, with a reason. Nothing configured is ignored silently. Cases include:

- `capitalisation.identifiers` (CP02): re-casing an unquoted name can change which table or column it refers to in BigQuery, so it is never applied.
- Rules KumoSQL does not implement for formatting (for example `aliasing.table`, `AL01`), and non-default values of layout and indentation settings it does not read (`indented_joins`, `layout:type:...` spacing, `ignore_words`, and the policies `pascal`, `snake` and `camel`).

For `fix`, `rules` and `exclude_rules` choose among the eight fix codes when no `--rule` is given (an explicit `--rule` wins). Any other configured rule is listed in `not_honored`; formatting rules say that `format` applies them.

Rust callers use `kumosql_api::format_files` and `kumosql_api::fix_files` with a `FileOptions` (`paths`, `sqlfluff`, `write`, `check`), or `Request::FormatFiles` and `Request::FixFiles` with `kumosql_api::run`, whose `Output::exit_code` is `EXIT_CHANGES` (1) when `check` finds a change. The settings reader is `kumosql_sql::sqlfluff_config::SqlfluffConfig`.

### Format rules

LT01 spacing, LT02 indentation, LT03 operators, LT04 commas, LT05 long lines, LT06 function calls, LT07 and LT08 CTE brackets and blank lines, LT09 select targets, LT10 select modifiers, LT11 set operators, LT12 and LT13 file start and end, LT14 keyword newlines, LT15 blank lines, and the capitalisation rules CP01, CP03, CP04 and CP05.

### Not checked against SQLFluff

The tests check the formatted output of a fixture project against the honored rules (capitalisation, indentation, trailing whitespace, line length, commas, final newline) with the project's `.sqlfluff`. They do not run SQLFluff: it is Python, and KumoSQL's tests stay offline and Python-free. Run `sqlfluff lint` on the result in your own CI to confirm.
