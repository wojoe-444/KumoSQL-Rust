# Generating function signatures and coercion rules from GoogleSQL (development experiment)

Feasibility study for issue #311: could KumoSQL's hand-written type rules (`kumosql-types`: coercion, literal coercion, supertypes, function signatures) be generated from the pinned GoogleSQL sources instead?

It is not part of KumoSQL. The crate declares its own `[workspace]` and `publish = false`. The root workspace's members are `crates/*`, so builds, tests and releases at the root never compile it. No shipped crate depends on it, and nothing here changes a shipped crate. Every command is offline. Nothing reads credentials, calls BigQuery or uses a service.

**Recommendation: a hybrid, starting as a test oracle.** Generate the *static data* (type costs and specificity, type availability and feature gates, the cast table and the supertypes derived from it) from a pinned revision. Commit it as reviewed data, with a byte-for-byte drift check, and use it to test KumoSQL's hand-written tables. Keep overload resolution hand-written. Do not generate function signatures for production. The evidence and limits are [below](#decision).

## Source, pin and licence

| | |
| --- | --- |
| Upstream | [google/googlesql](https://github.com/google/googlesql) (formerly ZetaSQL) |
| Primary pin | release `2026.12.2`, commit `2222014a4f44d99f2e2029f7fc315329ba451efd`. This is the analyzer #310 recorded, so the two studies share one revision. |
| Drift-control pin | commit `d82db99a923a46571f543a13899dc791a7b6f743`, the compliance fixtures of #305 |
| Licence | Apache-2.0. The upstream repository has no NOTICE file at either commit. [`LICENSE-googlesql`](LICENSE-googlesql) is the upstream `LICENSE`, unmodified (a test checks its hash). [`NOTICE`](NOTICE) lists every derived file. |
| Inputs | 7 C++ files plus `LICENSE`, each pinned by SHA-256 and size in [`pin.json`](pin.json). The generator refuses a file that differs, including one whose line endings Git converted. |

| Input | What the generator reads |
| --- | --- |
| `googlesql/public/types/type.cc` | `MakeTypeKindInfoList`: coercion cost, supertype specificity and simplicity per type kind |
| `googlesql/public/types/simple_type.cc` | `GetSimpleTypeKindInfo`: which simple types exist in external mode and under which language feature |
| `googlesql/public/cast.cc` | `InitializeGoogleSQLCasts`: every `ADD_TO_MAP(from, to, IMPLICIT / EXPLICIT / EXPLICIT_OR_LITERAL / EXPLICIT_OR_LITERAL_OR_PARAMETER)` |
| `googlesql/common/builtin_function_internal_1.cc` | the bodies of the argument-constraint functions (`CheckHasFloatingPointArgument` and the others), fingerprinted so that a changed body stops the generator |
| `googlesql/common/builtin_function_internal_{2,3}.cc`, `builtin_function_array.cc` | the registrations (`InsertFunction`, `InsertSimpleFunction`) of the 25 sample functions |

The upstream files the resolver ports by hand are not inputs: `coercer.cc`, `analyzer/function_resolver.cc` and `analyzer/function_signature_matcher.cc` at the primary pin. They were read to write [`src/resolve.rs`](src/resolve.rs).

## What is data and what is code upstream

GoogleSQL keeps some of these rules in data and builds the rest in C++ at runtime. Only the data can be extracted mechanically.

| Rule | Upstream form | In the table? |
| --- | --- | --- |
| Type coercion cost and supertype specificity | static array (`type.cc`) | yes, `type_kinds` |
| Type availability: internal-only types, feature-gated types (`FEATURE_NUMERIC_TYPE`, `FEATURE_CIVIL_TIME`, `FEATURE_DISABLE_FLOAT32`, ...) | `create_and_assign` calls (`simple_type.cc`) | yes, `type_support` |
| Implicit coercion, literal-only coercion, parameter coercion, explicit casts | static table (`cast.cc`) | yes, `casts`, kind per pair |
| Common supertypes of simple types | built at startup from the cast table (`CreateBuiltinSuperTypesMap`) | yes, recomputed the same way into `derived.supertypes` |
| Function signatures: argument and result types, cardinality, templated `ANY_1` / `ARRAY_ANY_1`, required features, argument constraints, `arguments_are_coercible`, aliases | C++ builder calls with option objects | yes, for the 25 sample functions. A registration that uses anything the reader does not understand stops the generator. |
| Universal VARIANT casts, VARIANT feature gate | a loop and an `if` in `cast.cc` | no (noted; VARIANT is off in both profiles) |
| `ROUND(x, digits, rounding_mode)` | enum argument type `RoundingMode` | no: two signatures are dropped and recorded |
| Pre-resolution checks: `GREATEST`/`LEAST` orderability, `ARRAY_CONCAT` argument checks | C++ callbacks | no: recorded as code hooks, not applied |
| Registrations that depend on runtime options (`ROUND` is registered twice, chosen by `FEATURE_ROUND_WITH_ROUNDING_MODE`) | `if` around the registration | chosen by a rule in `pin.json` that states the condition |
| Overload resolution: matching, cost ranking (`SignatureMatchResult`), ties, templated-type inference, literal and untyped-`NULL` handling, supertype selection (`GetCommonSuperTypeImpl`) | C++ algorithms | no, and they cannot be data. [`src/resolve.rs`](src/resolve.rs) ports them by hand (about 650 lines). |
| Typed literals (`DATE '...'`, `NUMERIC '...'`, `CAST(1 AS INT64)`) count as non-literals | analyzer code (`has_explicit_type`) | ported by hand |
| Literal value ranges (for example, does `3000000000` fit INT32) | checked after matching | no |
| A product such as BigQuery | not in the repository: there is no BigQuery profile | an override layer (below) |

Each generated table ends with a `not_represented` list naming every item the generator saw and left out.

## Method

1. **Generate** ([`src/extract.rs`](src/extract.rs), [`src/generate.rs`](src/generate.rs)). Narrow readers find specific functions in the pinned files and parse only the forms they know. Anything else stops generation: an unknown option setter, an unknown type getter in a kept signature, a changed constraint body, a cast row it cannot read, a half-present VARIANT rule, or too few rows. Output is pretty-printed JSON in a fixed order ([`generated/googlesql-2026.12.2.json`](generated/googlesql-2026.12.2.json)).
2. **Resolve** ([`src/resolve.rs`](src/resolve.rs)). A port of GoogleSQL's signature matching and supertype rules runs on the table under a language profile.
3. **Score** ([`src/compare.rs`](src/compare.rs)). The same calls go to the generated table and to KumoSQL's current `kumosql_types::check_operands_sql`. The two are scored against the truth of the call's set. **The generated table is never the truth.**

### Case sets

| Set | Calls | Truth | Source |
| --- | ---: | --- | --- |
| #310 analyzer | 88 (44 calls × 2 profiles; 8 are rejections) | resolved signature and argument types, or the analyzer's "No matching signature" | [`../googlesql-analyzer/recorded/googlesql-2026.12.2.json`](../googlesql-analyzer/recorded/googlesql-2026.12.2.json), reconstructed from the resolved AST |
| #305 fixtures, development split | 23, from 222 development files | the fixture's result type | [`corpus/fixture-calls.json`](corpus/fixture-calls.json), extracted from the shared fixture cache by `extract-fixtures` |
| Spec probes | 51 | none | [`corpus/spec-probes.json`](corpus/spec-probes.json), written for coverage: overloaded numeric and temporal operators, polymorphic functions, supertypes, literals, arrays, untyped `NULL` and `[]`, invalid calls, profile questions |

Fixture selection uses #305's `Scheme::Types` split. Held-out files are never read for cases. Only calls with one sample function over simple arguments (literals, typed literals, `CAST(literal AS T)`, `NULL`, `[]`) are kept; the rest are counted by reason in the report. Most math cases in the compliance suite use query parameters, which #305 excludes, or are in held-out files. That is why the fixture set is small.

### Profiles and the BigQuery override

- `bigquery`: #310's flag list (`--product_mode=external` plus the archived 57-feature BigQuery list).
- `maximum`: #310's `MAXIMUM` profile.
- `bigquery+no_float32`: `bigquery` plus `FEATURE_DISABLE_FLOAT32`. BigQuery has no FLOAT32 type, but the archived list does not disable it, and the resolver then picks FLOAT signatures on ties. It is the only override the study applies. Its effect is reported separately and is never used to score the analyzer set, whose truth was recorded with the unmodified `bigquery` flags.

## Results

Full tables: [`report/RESULTS.md`](report/RESULTS.md) (every differing call) and [`report/comparison.json`](report/comparison.json).

| System and set | Calls | Correct | Wrong | False rejection | Missed rejection | Unknown |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Generated, #310 analyzer | 88 | **88** | 0 | 0 | 0 | 0 |
| KumoSQL, #310 analyzer | 88 | 86 | 0 | 0 | 0 | 2 |
| Generated, #305 fixtures (dev) | 23 | 14 | 0 | 0 | 0 | 9 |
| KumoSQL, #305 fixtures (dev) | 23 | **23** | 0 | 0 | 0 | 0 |

From KumoSQL to generated:

- **Two newly correct observations of one expression.** Both analyzer profiles resolve `NUMERIC + 1.5` as `$add(NUMERIC, NUMERIC)` by coercing the DOUBLE literal to NUMERIC. KumoSQL returns unknown. [Issue #353](https://github.com/wojoe-444/KumoSQL-Rust/issues/353) tracks the gap first observed in #310.
- **Newly wrong: 0.**
- **Generated unknown where KumoSQL is correct: 9.** All are `ROUND(NUMERIC|BIGNUMERIC, digits, rounding_mode)`. Their signatures take the `RoundingMode` enum, which the generator cannot represent, so it drops them.
- **Rejected:** all 8 analyzer rejections are reproduced by both systems. No missed or false rejections.

The 12 spec-probe disagreements have no truth. Each is a lead to settle with a fixture or documentation, not a result:

| Kind | Probes | Generated | KumoSQL |
| --- | --- | --- | --- |
| Untyped `NULL` arguments | `abs(NULL)`, `NULL + NULL`, `SUM(NULL)`, `-NULL` | INT64 (GoogleSQL types an untyped NULL as INT64, and ties take the first signature) | unknown |
| BigQuery override | `ROUND(NULL)` | FLOAT32 under `bigquery`, FLOAT64 with the override | unknown |
| Invalid calls KumoSQL does not reject | `COALESCE(STRING, INT64)`, `COALESCE(TIMESTAMP, DATETIME)`, `SQRT('x')` | no matching signature | unknown |
| Wrong arity | `ABS(x, y)` | no matching signature | INT64, which looks like a KumoSQL gap |
| Profile question | `DATE + INT64` | no matching signature: `bigquery` lacks `FEATURE_DATE_ARITHMETICS` | DATE. If BigQuery accepts it, the archived feature list is missing this feature too, as #310 found for `CONCAT`. |
| Not modelled | `ARRAY_CONCAT(ARRAY<INT64>, ARRAY<FLOAT64>)` | unsupported: supertypes of different array types | unknown |

Rule tables, profile `bigquery`, 18 kinds (the 14 BigQuery kinds plus INT32, UINT32, UINT64 and FLOAT):

| Rule | Pairs | Agree |
| --- | ---: | ---: |
| Implicit coercion of a value (`cast.cc` vs `kumosql_types::can_coerce`) | 306 | 306 |
| Coercion of an untyped literal (vs `literal_can_coerce`) | 68 | 67: INT64 literal to FLOAT32 differs, the FLOAT32 profile question again |
| Common supertype of two values (vs `common_supertype`) | 91 | 91 |
| Common supertype of a value and an untyped literal (vs `gtype::supertype`) | 39 | 39 |

The explicit-cast kinds for the 182 ordered pairs of BigQuery kinds are counted in the report. KumoSQL has no explicit-cast table to compare them with.

### Drift

The drift-control table is generated from d82db99 by the same code ([`generated/drift-control-d82db99.json`](generated/drift-control-d82db99.json)). Between the two pins, 7 of 8 input files differ in bytes. [`report/drift-d82db99-to-2026.12.2.md`](report/drift-d82db99-to-2026.12.2.md) (`cargo run -- diff`) shows the behavioural change: one new cast, `GEOGRAPHY → JSON` (explicit), and the VARIANT rules (no loop or gate at d82db99, both at the primary pin). The 25 sample functions did not change.

That refresh needed one extractor change. At first the generator **stopped** on d82db99, because it required the VARIANT gate it had seen at the primary pin. The rule now accepts "loop and gate" or "neither" and refuses either one alone. This is the expected cost of a fail-closed reader: an upstream refactor needs a person, not a silent wrong table.

## Costs

| | Measured |
| --- | --- |
| Table size | 83,708 bytes of pretty JSON: 35 type kinds, 22 type-availability rows, 179 casts, 25 functions, 112 signatures, 8 derived supertype rows. Most of the size is the 25 functions. |
| Scale of the sample | 25 of about 565 registration calls in `googlesql/common/builtin_function*.cc` |
| Generation | about 0.2 s (debug build) for either pin |
| Runtime cost if embedded | parse 0.15 ms per table and about 2 µs per call to resolve (release, 74 calls, this machine) |
| Compile cost | clean `-j2` debug build of the experiment, all dependencies included: 2 min 39 s. Almost all of it is KumoSQL's own crates. Rebuilding only this crate: 9.7 s. |
| Dependencies | none new for a consumer: `kumosql-types` already depends on `serde`, `serde_json` and `regex`. The generator alone adds `sha2` (already in the workspace lockfile). |
| Code | extractor 840 lines, resolver 655, comparison and case loading about 1,700, tests 430 |
| Refresh effort | sparse checkout of the new commit; update hashes in `pin.json`; `generate`; review `diff`; re-run `compare`. Expect extractor changes when upstream restructures code; there was one between these two pins. |

## Decision

- **Adopt (hybrid): generated static data as a test oracle.**
  - The type, availability, cast and supertype data are real tables upstream, so they extract cleanly.
  - They agree with KumoSQL's hand-written tables on 503 of 504 rule pairs; the one difference is a profile question, not a bug.
  - A committed, reviewed table with a `check` test would catch upstream drift at refresh time and keep KumoSQL's rules honest.
  - It needs no runtime dependency and no change to the public API.
  - Replacing `kumosql-types`' tables with the generated ones at runtime is a separate decision. Equivalence is already demonstrated, so the gain there would be refresh effort, not correctness.
- **Do not adopt: generated function signatures for production.**
  - The table is only half of the behaviour. Overload ranking, ties, templated inference, untyped-`NULL` and literal handling, and supertype selection are C++ algorithms that must be ported by hand anyway.
  - Enum arguments, pre-resolution hooks and option-dependent registrations are not data.
  - Covering 565 registrations would mean many more readers, each brittle by design.
  - On the evidence, the generated path fixed 2 analyzer calls and lost 9 fixture calls, and KumoSQL is never wrong where the generated path is correct.
- **Retain current rules, and fix the leads by hand.** The study found KumoSQL gaps that a hand fix with a fixture would close:
  - the NUMERIC + float literal supertype, confirmed by the analyzer;
  - untyped-`NULL` arithmetic and aggregates;
  - wrong arity;
  - rejecting `COALESCE` over types without a supertype.
  These belong in separate issues.
- **BigQuery needs its own layer whatever the choice.** Upstream has no BigQuery profile. The archived feature list leaves FLOAT32 available and leaves out `DATE_ARITHMETICS` (and `CONCAT_MIXED_TYPES`, per #310), so generated behaviour depends on a product decision the sources cannot make.

### Limits of this evidence

- **The analyzer set is development data.** #310's recording was used to check the resolver while it was written. 88/88 is therefore in-sample: it shows that the port is faithful on those calls, not that it generalises. No held-out analyzer set exists.
- **The fixture set is small** (23 calls, three functions: `COALESCE`, `ROUND`, `IEEE_DIVIDE`) because of query parameters and the split.
- **Two changes were made after looking at development results.** Both are documented here, and neither used held-out data:
  - a function with dropped signatures now reports "unsupported" instead of "no match", prompted by the 9 `ROUND` fixture calls;
  - the VARIANT rule, prompted by the drift pin.
- **Held-out exposure while scoping.** The investigator listed fixture names and printed about 40 lines of SQL from `arithmetic_functions.test` without expected results. The study excluded held-out cases from selection and scoring. Under the [type benchmark rules](../../docs/googlesql-types-benchmark.md#held-out-discipline), subsequent Rust measurements count as *tuned on test*.
- **Not modelled:** different array types in supertypes, value-range checks on literals, query parameters, SAFE mode, named arguments, collation, STRUCT/JSON/RANGE arguments, aggregate modifiers and analytic windows.
- **KumoSQL is called through `check_operands_sql`** on synthesized `SELECT` statements (`CAST(NULL AS T)` for typed values), not through an internal resolver API, so an "unknown" can come from the SQL path rather than the rule.

## Commands

All commands run from this directory. Cargo is limited to two jobs.

```sh
# Offline: tests (including reproduction of report/ and the drift report), lint, format.
cargo test --offline -j2
cargo clippy --offline -j2 --all-targets -- -D warnings
cargo fmt --check

# Offline: rescore the committed table and cases; rewrite report/RESULTS.md and comparison.json.
cargo run --offline -j2 -- compare
cargo run --offline -j2 -- diff generated/drift-control-d82db99.json generated/googlesql-2026.12.2.json --out report/drift-d82db99-to-2026.12.2.md
cargo run --offline -j2 --release -- stats
```

Regeneration needs the pinned upstream files in a local, git-ignored `.cache/`. This is a deliberate download from GitHub's public repository, never part of a build:

```sh
# With Git Bash on Windows, set MSYS_NO_PATHCONV=1 so the /paths are not rewritten.
git clone --filter=blob:none --no-checkout https://github.com/google/googlesql .cache/upstream
git -C .cache/upstream config core.autocrlf false
git -C .cache/upstream sparse-checkout set --no-cone /LICENSE /googlesql/public/types/type.cc \
  /googlesql/public/types/simple_type.cc /googlesql/public/cast.cc \
  /googlesql/common/builtin_function_internal_1.cc /googlesql/common/builtin_function_internal_2.cc \
  /googlesql/common/builtin_function_internal_3.cc /googlesql/common/builtin_function_array.cc
git -C .cache/upstream checkout 2222014a4f44d99f2e2029f7fc315329ba451efd
# Same again into .cache/upstream-d82db99 at d82db99a923a46571f543a13899dc791a7b6f743.

cargo run --offline -j2 -- check --checkout .cache/upstream                       # byte-compare
cargo run --offline -j2 -- generate --checkout .cache/upstream-d82db99 --pin drift-control
GOOGLESQL_SIGNATURES_CHECKOUT=$PWD/.cache/upstream \
GOOGLESQL_SIGNATURES_DRIFT_CHECKOUT=$PWD/.cache/upstream-d82db99 \
  cargo test --offline -j2 -- --ignored   # regeneration and mutated-input controls
```

`extract-fixtures --fixtures DIR` re-selects the fixture calls from a #305 fixture checkout (read only).

## Tests

[`tests/offline.rs`](tests/offline.rs), 15 offline tests plus 4 that need the checkout:

- **Pins:** each committed table names its pin's commit, release, input hashes and sample. The licence copy matches the pinned hash.
- **Determinism:** each committed table is in canonical form (parse and re-serialize is byte-identical). The embedded table equals the committed file.
- **Reproduction:** `compare` reproduces `report/RESULTS.md` and `report/comparison.json` exactly, and `diff` reproduces the drift report.
- **Semantic diff:** input hashes alone give an empty diff; a changed cast kind and a reordered signature list are reported.
- **Resolver controls:**
  - `NUMERIC + 1.5` gives NUMERIC;
  - `ROUND(NULL)` gives FLOAT32, or FLOAT64 with the override;
  - `STRING + 1`, `ABS(x, y)` and `COALESCE(STRING, INT64)` do not match;
  - a function with dropped signatures never claims "no match";
  - implicit coercion, explicit casts, literal coercion and supertypes stay separate.
- **Extractor negative controls on synthetic C++:** duplicate cast rows; unknown cast kinds, unreadable rows and unknown type kinds; half-present VARIANT rules; unknown `TypeKindInfo` fields.
- **With a checkout (`--ignored`):**
  - both pins regenerate byte for byte;
  - the drift pin refuses the primary checkout;
  - mutating the real inputs either changes the expected part of the table (an `INT64 → NUMERIC` cast flipped to explicit changes the cast and the derived supertypes) or stops generation (an unknown function option, a changed constraint body).
