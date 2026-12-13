# SQLX section and placeholder proofs

Run from this directory with Lean 4.24.0. The file uses only Lean's built-in
library. No Lake project or Cargo build is required.

```sh
lean -DwarningAsError=true Sqlx.lean
```

## What is proved

The input is an ordered list of recognized SQL fragments and whole blocks.
Each fragment is either literal bytes or the original bytes of an interpolation,
including its delimiters. A block carries its kind, any input name and its exact
bytes. The theorems quantify over lists of arbitrary length.

* `split_canonical` groups adjacent SQL fragments into maximal runs and always
  leaves a final SQL section, possibly empty. Consecutive blocks stay adjacent.
  `split_lossless` recovers the exact input lexemes and `split_bytes` recovers
  the concatenated bytes.
* `sentinel_noncollision` proves that all keys are distinct and none occurs
  anywhere in the original SQL section, even inside an interpolation or across
  fragment boundaries. `seek_spec` bounds the search by the finite list of
  substrings. Each skipped ordinal removes one occupied spelling. Injectivity
  ensures that later candidates cannot need that spelling again.
* `restore_mask` proves exact recovery of each SQL run, including literal and
  interpolation tags. Masking emits untagged byte chunks and a table of
  sentinel/original pairs. Restoration uses only byte equality and table
  lookup. `mask_injective` gives a bijection onto the image of masking.
  `file_roundtrip` composes this with splitting and reassembly.
  `sqlx_roundtrip_bytes` specializes the result to the concrete SQLX spelling.
* `blocks_preserved` proves equality of the complete ordered block lists
  before splitting and after any SQL-only transformation, including one
  that deletes all SQL. Byte offsets can change.

The spelling parameter admits any injective encoding. The instance `sqlx`
uses `__sqlx_token_`, ASCII decimal padded to at least three digits, and
`__`. The proof decodes the digits back to the ordinal. Executable checks
cover a pre-existing token split across two fragments, repeated interpolation
text and the transition to four digits.

## Boundary with Rust

This is a model of the successful path in
[`sqlx.rs`](../../crates/kumosql-sql/src/sqlx.rs) and
[`apply_sqlx`](../../crates/kumosql-rewrite/src/engine.rs).
Transferring the result to Rust requires the following correspondences.

1. The scanner must identify the right block and interpolation spans and
   supply nonempty, ordered, gap-free slices of the decoded UTF-8 source.
   Literal fragments include anything the scanner treats as inert. The
   model starts after recognition, so quote, comment, brace and JavaScript
   handling, malformed input, decoding and span arithmetic need Rust tests.
2. Allocation starts at zero for each SQL section and advances past each
   chosen ordinal. This chunk model reserves complete spellings. Rust also
   skips names whose interior occurs without the outer underscores.
   The [flat restoration proofs](../sql-foundations/behavior/README.md#sqlx-placeholders-in-concatenated-text)
   model that stronger condition and prove exact first-match restoration
   for plain placeholders. There is no file-wide uniqueness claim.
3. For `restore_sqlx_interpolations` to implement the modeled lookup, each
   replacement must be recognized at its original chunk boundary, with any
   synthetic keyword or printer quoting removed exactly once. Rust flattens
   the chunks into text. The chunk proof does not verify regex matching,
   matches formed by newly adjacent bytes, or the treatment of original backticks.
   The inverse law covers unchanged masked input. A rewrite that drops or
   duplicates a reference changes that input and needs its own safety policy.
4. `apply_sqlx` must copy each block unchanged and restrict transformations
   to SQL sections. Block preservation concerns the emitted slices. It
   makes no claim about how a subsequent parse classifies rewritten SQL.

No Rust code calls Lean, and these proofs do not establish equivalence between
the model and compiled Rust or the semantics of a SQL rewrite.
