# SQL and SQLX proof inventory

Start with [progress and open assumptions](PROGRESS.md). This directory is an isolated development workspace. Neither KumoSQL nor the Python binding depends on Lean or on this scanner. The scanner reads source text locally and builds a small Rust syntax visitor. Cargo can populate its dependency cache and this directory's ignored target directory.

## Check and inspect

From the repository root with Python 3.10 or later and stable Rust, run

```sh
python3 -ISB experiments/proof-coverage/coverage.py
python3 -ISB experiments/proof-coverage/test_coverage.py
python3 -ISB experiments/verdict-inventory/test_check_inventory.py
cargo test --locked -p kumosql-prover --test certificate
```

Use `--export inventory.json` on the first command to write the full index to a **new** local file. The checked-in lock and report are the compact representation. For example, to find the evidence and remaining work behind a rewrite decision, use

```sh
jq '.sites["crates/kumosql-rewrite/src/rewrite.rs"][] | select(.symbol | endswith("::trusted"))' inventory.json
jq '.obligations[] | select(.id == "rewrite.gate" or .id == "proof.authorize")' inventory.json
jq '.rules["R-GATE-01"], .verdict_routes["VP-01"]' inventory.json
jq '.models | to_entries[] | select(.value == []) | .key' inventory.json
```

## How to read a row

For each function named in `reviewed_dispatch` in [obligations.json](obligations.json), the scanner requires an exact match between the indexed dispatch labels and the open rules in [operations.json](operations.json). The two lists of functions must also match. A null operation rule in the export marks a remaining review item. Each label is counted once per function, even if several branches use it. A label can be a syntactic candidate unrelated to SQL semantics.

For example, a comparison inside `Solver::pred` can match an `Expr::BinaryOp` pattern, then test for `BinaryOperator::Eq` inside a `matches!` guard. Both labels get individual open rules. The scanner also follows nested destructuring, `let` and `if let`, direct equality and inequality comparisons, ASCII case tests, and selected keyword and punctuation methods. It reads inline array arguments and simple file-level constant arrays used in membership or keyword tests. This includes the warehouse validator's forbidden words. Unparseable `matches!` inputs stop the scan.

- Each site has a module, item kind, scoped symbol and occurrence number. The file and line locate it in this revision. Reordering duplicate symbols can change their occurrence numbers. Each dispatch label has an open obligation scoped to its site. Each site inherits its family rule in [obligations.json](obligations.json).
- Use a scoped name when a method and a free function share a spelling. For example, `kumosql/query:Query::optimize` names the method and `kumosql/query:self::optimize` names the module-level helper. Ambiguous short names fail the inventory check.
- A focused obligation adds a semantic rule, production anchors, open prerequisites and a statement of what is trusted. Edges describe proof dependencies for the relevant cases. They do not imply every path calls every prerequisite. Follow `verdict_routes` into [the verdict ledger](../verdict-inventory/README.md) for concrete branch conditions and inherited obligations.
- [rules.json](rules.json) maps every numbered row of the historical [prover audit](../../docs/prover-rule-audit.md) to current review targets. The exported source row preserves the original wording. Findings, examples, assumptions, gaps and proposals are historical context. Their presence does not certify their current status. Separate registry rows identify built-in and optimizer transformations in order.
- `models` reverses the direct theorem links by Lean source file. An empty list may indicate supporting definitions, a missing mapping, or a result with no production use. Generated replay files live outside the source index.

## Evidence and trust

| Field | Evidence | What remains |
| --- | --- | --- |
| model | A named Lean theorem or lemma about the stated model, possibly under hypotheses | Justify representation, domain and premises for Rust inputs. |
| replay | A finite observation stage invoked by [check_lean.py](../check_lean.py) | Generalize beyond sampled inputs. |
| certificate | A Rust checker reconstructs and rechecks a particular claim independently of search | Justify shared lowering, the checker and scope of each accepted certificate. |
| translated | A [source projection](TRANSLATION.md) generated from a restricted Rust fragment agrees with a Lean specification for all modeled inputs | Validate the translator, primitives, representations and all upstream classifications. |
| implementation | Reserved for checked correspondence with production code | Empty everywhere. Adding prose or a replay here fails CI. |

The inventory also enforces model coverage. Every focused obligation must cite at least one model theorem. Every cited name must be a `theorem` or `lemma` in the named Lean source, and no verdict obligation may be `absent`. [PROGRESS.md](PROGRESS.md) reports the counts. Coverage means a model exists. It does not prove the implementation. A verdict obligation is `exact` only with a checked [source-projection binding](../verdict-inventory/README.md#review-units). That still trusts the translator and the listed primitives. The focused `implementation` field stays empty.

These are separate kinds of evidence. The inventory checks source links, dependency closure and drift. The Lean job compiles the modules and runs the observations separately. Reviewers must still check that a cited theorem states the intended property, that its assumptions are appropriate and that a replay exercises the claimed route. A fresh lock cannot establish any of those facts.

## Change protocol

The [proof ledger workflow](../../.github/workflows/proof-ledger.yml) checks the inventory on pull requests that touch crates, bindings or experiments and on every push to main. It is not a required check, so a stale ledger does not block a merge; refresh it in a follow-up. The [Lean workflow](../../.github/workflows/lean.yml) runs mutation controls, proofs and replays. After integrating another production branch, check the combined tree again. Two individually consistent branches can have different source pins or report totals.

1. Inspect the reported files, changed entry points and behavior, including failure paths. When prover routes change, update the verdict ledger first. Review the relevant rules, assumptions and prerequisite edges. Add or revise focused obligations and negative controls when the scope changes.
2. Run `python3 -ISB experiments/proof-coverage/coverage.py --refresh`. Review the diff of `inventory.lock` and `PROGRESS.md`. Commit them with the change. Normal CI never refreshes them.
3. Re-run the checks above. Run `python3 -ISB experiments/check_lean.py` with the pinned Lean toolchain for model and replay changes.

The lock covers the full newline-normalized text of Rust files under `crates/*/src` and `bindings/*/src`, including test code and comments. It also pins extracted records, workspace and crate manifests, production Cargo locks, the ledgers, audit, Lean sources, replay runner and certificate tests. A body-only edit needs review even if names and counts stay constant. This deliberately catches formatting and release metadata edits too.

## Limits and next verification work

The Rust visitor parses syntax under all features before expansion. It records functions, methods, enum variants, public use declarations, opaque item macros and selected strings and qualified paths. It skips simple test attributes and explicitly named external test modules. Literal filtering accepts nonempty ASCII names and selected operator punctuation. Constant references are matched by spelling in one file, so shadowing can add false candidates. Guards are traversed without evaluating them. Bare variants, wildcard semantics, complex cfg expressions, generated code, other macro bodies, indirect dispatch and files outside the scanned roots need separate review. Public visibility does not establish reachability. Family obligations are a backlog.

The [source translations](TRANSLATION.md) cover parts of predicate verdicts, proof admission, rewrite trust, containment, SQLX and both read-only validators. Parser correctness, AST traversal, primitive semantics and the translator remain separate dependencies. Extending the dispatch index confers no additional proof credit.
