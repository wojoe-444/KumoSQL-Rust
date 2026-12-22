"""Regenerate a Rust projection and challenge the Lean bridge with source mutants."""
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import re
import subprocess
import sys
from tempfile import TemporaryDirectory
import threading

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
_TRANSLATOR_LOCK = threading.Lock()
_TRANSLATOR = None
BEHAVIOR = HERE.parent / "sql-foundations/behavior"
OUTPUT = BEHAVIOR / "RustAdmission.lean"
CONTAINMENT = BEHAVIOR / "RustContainment.lean"
SQLX = BEHAVIOR / "RustSqlx.lean"
PAGES = BEHAVIOR / "RustPages.lean"
DEADLINE = BEHAVIOR / "RustDeadline.lean"
CLOSED_UNION = BEHAVIOR / "RustClosedUnion.lean"
CLOSED_LAYOUT = BEHAVIOR / "RustClosedLayout.lean"
CLOSED_SYNTAX = BEHAVIOR / "RustClosedSyntax.lean"
CLOSED_SOURCES = BEHAVIOR / "RustClosedSources.lean"
CLOSED_TYPES = BEHAVIOR / "RustClosedTypes.lean"
CLOSED = BEHAVIOR / "RustClosed.lean"
BOUNDED = BEHAVIOR / "RustBounded.lean"
WAREHOUSE_LEX = BEHAVIOR / "RustWarehouse.lean"
READONLY = BEHAVIOR / "RustReadonly.lean"
FILTER = BEHAVIOR / "RustFilter.lean"
VERDICT = BEHAVIOR / "RustVerdict.lean"
FLOAT_WALK = BEHAVIOR / "RustFloatWalk.lean"
FLOAT = BEHAVIOR / "RustFloat.lean"
REGISTRY = BEHAVIOR / "RustRegistry.lean"
SCHEMA_OUTPUT = BEHAVIOR / "RustSchema.lean"
BINDING = BEHAVIOR / "RustSchemaBinding.lean"
SUBSTITUTION = BEHAVIOR / "RustSubstitution.lean"
READ_TREE = BEHAVIOR / "RustReadTree.lean"
READS = BEHAVIOR / "RustReads.lean"
VOLATILITY = BEHAVIOR / "RustVolatility.lean"
IDENTITY = BEHAVIOR / "RustIdentity.lean"
SCRIPT = BEHAVIOR / "RustScript.lean"
CANONICAL_EXIT = BEHAVIOR / "RustCanonical.lean"
FD_REWRITE = BEHAVIOR / "RustFdRewrite.lean"
WRITES = BEHAVIOR / "RustWrites.lean"
FACTS = BEHAVIOR / "RustFacts.lean"
EXTERNAL = BEHAVIOR / "RustExternal.lean"
PROPAGATE = BEHAVIOR / "RustPropagate.lean"
EQUIVALENCE = "crates/kumosql-prover/src/equivalence.rs"
PREMISES = "crates/kumosql-prover/src/statement_premises.rs"
COMPARISON = "crates/kumosql-prover/src/comparison.rs"
CANONICAL = "crates/kumosql-prover/src/canonical.rs"
EXACT = "crates/kumosql-prover/src/exact.rs"
SCHEMA = "crates/kumosql-prover/src/schema.rs"
SMT = "crates/kumosql-prover/src/smt.rs"
FD_REWRITE_SRC = "crates/kumosql-prover/src/fd_rewrite.rs"
UTIL = "crates/kumosql-prover/src/util.rs"
EXPR_WALK = "crates/kumosql-sql/src/expr_walk.rs"
Z3 = "crates/kumosql-prover/src/z3.rs"
SQLSOLVER = "crates/kumosql-prover/src/sqlsolver.rs"
COMMANDS = {OUTPUT: "--admission", CONTAINMENT: "--containment", SQLX: "--sqlx",
            READONLY: "--readonly", FILTER: "--filters", VERDICT: "--verdict", FLOAT: "--float",
            FLOAT_WALK: "--float-walk",
            REGISTRY: "--registry", SCHEMA_OUTPUT: "--schema", BINDING: "--schema-binding",
            SUBSTITUTION: "--substitution", READ_TREE: "--read-tree",
            READS: "--physical-reads", IDENTITY: "--identity", VOLATILITY: "--volatility",
            WAREHOUSE_LEX: "--warehouse", BOUNDED: "--bounded", PAGES: "--pages",
            CLOSED: "--closed", CLOSED_TYPES: "--closed-types",
            CLOSED_UNION: "--closed-union", CLOSED_SOURCES: "--closed-sources",
            CLOSED_LAYOUT: "--closed-layout", CLOSED_SYNTAX: "--closed-syntax", DEADLINE: "--deadline",
            SCRIPT: "--script", CANONICAL_EXIT: "--canonical",
            FD_REWRITE: "--fd-rewrite", WRITES: "--writes", FACTS: "--facts",
            EXTERNAL: "--external", PROPAGATE: "--propagate"}
AST = "crates/kumosql-sql/src/ast.rs"
# One arm of `part_walkers!` lists both children of the two-operand expressions. The mutant adds an
# arm before it that lists only the left operand of a binary operation.
BINARY_ARM = "Expr::BinaryOp { left: a, right: b, .. }"
BINARY_LEFT_ONLY = ("Expr::BinaryOp { left, .. } => f($part::Expr(left)),\n"
                    "                    " + BINARY_ARM)
VALIDATION = "crates/kumosql-sql/src/validation.rs"
TOKEN = "crates/kumosql-sql/src/token.rs"
WAREHOUSE = "crates/kumosql-bq/src/sql_validation.rs"
INPUT = "crates/kumosql-prover/src/sqlx.rs"
ROUTE = "crates/kumosql-prover/src/containment.rs"
VOLATILE = "crates/kumosql-prover/src/volatile.rs"
PROOF = BEHAVIOR / "AdmissionCorrespondence.lean"
CLASSIFIER = BEHAVIOR / "AdmissionClassification.lean"
ADMISSION = "crates/kumosql-prover/src/admission.rs"
REWRITE = "crates/kumosql-rewrite/src/rewrite.rs"


def _workers():
    return max(1, min(8, os.cpu_count() or 2))


def build_translator():
    """Build sql-proof-inventory once and return its executable path."""
    global _TRANSLATOR
    with _TRANSLATOR_LOCK:
        if _TRANSLATOR is not None:
            return _TRANSLATOR
        result = subprocess.run(
            ["cargo", "build", "--locked", "--quiet", "--manifest-path", str(HERE / "Cargo.toml"),
             "--message-format=json"],
            cwd=ROOT, capture_output=True, encoding="utf-8", check=True, timeout=600,
        )
        exe = None
        for line in result.stdout.splitlines():
            try:
                msg = json.loads(line)
            except json.JSONDecodeError:
                continue
            if msg.get("reason") == "compiler-artifact" and msg.get("executable"):
                exe = msg["executable"]
        if not exe:
            raise RuntimeError("cargo build produced no executable for sql-proof-inventory")
        _TRANSLATOR = exe
        return _TRANSLATOR


def translate(root, output, binary=None):
    exe = binary or build_translator()
    return subprocess.run(
        [exe, COMMANDS[output]],
        cwd=root, capture_output=True, encoding="utf-8", timeout=240,
    )


def generated(output, binary=None):
    result = translate(ROOT, output, binary=binary)
    if result.returncode:
        raise ValueError(result.stderr)
    return result.stdout


def verify():
    exe = build_translator()

    def check_one(output):
        if generated(output, binary=exe) != output.read_text(encoding="utf-8"):
            raise ValueError(f"stale {output.name}, review the Rust change and regenerate")

    with ThreadPoolExecutor(max_workers=_workers()) as pool:
        for future in [pool.submit(check_one, output) for output in COMMANDS]:
            future.result()


def mutate(source, old, new):
    if source.count(old) != 1:
        raise ValueError(f"expected one mutation site for {old}")
    return source.replace(old, new)


def challenge_admission_core(lean, compiled):
    sources = {name: (ROOT / name).read_text(encoding="utf-8") for name in (ADMISSION, REWRITE)}
    mutations = [
        (ADMISSION, "if policy.authorized_facts => relied", "if true => relied", "step_agrees"),
        (ADMISSION, "(Discharge::External, _) => refusals.push",
         "(Discharge::External, _) => relied.push", "step_agrees"),
        (ADMISSION, "if !assessment.observation.names {",
         "if assessment.observation.names {", "admission_agrees"),
        (REWRITE, "VerificationStatus::Unchanged | VerificationStatus::Proven",
         "VerificationStatus::Unchanged | VerificationStatus::Proven | VerificationStatus::PlannerChecked",
         "trust_agrees"),
        (ADMISSION, "check_premises(&assessment.premises, policy, &mut refusals, &mut relied);",
         "refusals.clear();", None),
    ]
    verify_mutations(lean, compiled, sources, mutations, PROOF)
    verify_mutations(lean, compiled, sources, [
        (ADMISSION, "if p.kind == PremiseKind::DeclaredFact && p.discharge == Discharge::External",
         "if p.discharge == Discharge::External", "unknown_external"),
        (ADMISSION, "PremiseKind::NoNan if structure.no_float",
         "PremiseKind::NoNan if structure.cannot_fail", "discharge_agrees"),
        (ADMISSION, "if !consumes_fact {", "if consumes_fact {", "kind_agrees"),
    ], CLASSIFIER)
    print("Admission controls rejected seven translated mutations and one unsupported bypass", flush=True)


def challenge_containment_core(lean, compiled):
    sources = {name: (ROOT / name).read_text(encoding="utf-8") for name in (ADMISSION, ROUTE)}
    verify_mutations(lean, compiled, sources, [
        (ROUTE, "self == needed || self == ContainmentSemantics::Bag",
         "self == needed || self == ContainmentSemantics::Set", "covers_iff"),
        (ROUTE, "proved == needed || proved == ContainmentSemantics::Set",
         "proved == needed || proved == ContainmentSemantics::Bag", "witness_iff"),
        (ROUTE, "Structure::pair(&n, &b, schema, false)",
         "Structure::pair(&n, &b, schema, true)", "no_identity"),
        (ROUTE, "Contained => (ProofOutcome::Scoped, None)",
         "Contained => (ProofOutcome::Unconditional, None)", "assessment_scope"),
        (ROUTE, "if !full_columns && !policy.columns_by_position {",
         "if !full_columns && policy.columns_by_position {", "authorization_iff"),
    ], BEHAVIOR / "ContainmentAdmission.lean", CONTAINMENT)
    verify_mutations(lean, compiled, sources, [
        (ROUTE, "q.limit.is_none() && q.pipes.is_empty()", "q.limit.is_none()", "plain_iff"),
        (ROUTE, "SetQuantifier::All) => vec![(left, semantics)]",
         "SetQuantifier::All) => vec![(right, semantics)]", "alternatives"),
        (ROUTE, "*quantifier == SetQuantifier::All || distinct_ok",
         "*quantifier == SetQuantifier::All || !distinct_ok", "expansion"),
    ], BEHAVIOR / "ContainmentSteps.lean", CONTAINMENT)
    print("Containment controls rejected eight translated mutations", flush=True)


def challenge_sqlx_core(lean, compiled):
    sources = {INPUT: (ROOT / INPUT).read_text(encoding="utf-8")}
    verify_mutations(lean, compiled, sources, [
        (INPUT, "l.dynamic || r.dynamic", "l.dynamic && r.dynamic", "pair_iff"),
        (INPUT, "if l.names != r.names", "if false", "pair_iff"),
        (INPUT, "self.interpolated() && !self.dynamic && self.blocks.is_empty()",
         "self.interpolated() && !self.dynamic", "static_iff"),
        (INPUT, "if !tables.contains_key(key)", "if tables.contains_key(key)", "binding_lookup"),
        (INPUT, '.replace(&format!("`{key}`"), original)', "", "restore_step"),
    ], BEHAVIOR / "SqlxBinding.lean", SQLX)
    print("SQLX controls rejected five translated mutations", flush=True)


def challenge(lean, compiled):
    """Require every generated module to elaborate and its intended proof to fail."""
    build_translator()
    groups = [
        challenge_admission_core,
        challenge_containment_core,
        challenge_sqlx_core,
        challenge_readonly,
        challenge_warehouse,
        challenge_bounded,
        challenge_pages,
        challenge_closed,
        challenge_closed_types,
        challenge_closed_union,
        challenge_closed_sources,
        challenge_closed_layout,
        challenge_closed_syntax,
        challenge_deadline,
        challenge_filters,
        challenge_verdict,
        challenge_float,
        challenge_float_walk,
        challenge_registry,
        challenge_schema,
        challenge_binding,
        challenge_reads,
        challenge_read_tree,
        challenge_substitution,
        challenge_identity,
        challenge_script,
        challenge_canonical,
        challenge_fd_rewrite,
        challenge_writes,
        challenge_facts,
        challenge_external,
        challenge_propagate,
        challenge_volatility,
        challenge_disclosure,
    ]
    with ThreadPoolExecutor(max_workers=_workers()) as pool:
        for future in [pool.submit(fn, lean, compiled) for fn in groups]:
            future.result()


def challenge_disclosure(lean, compiled):
    sources = {name: (ROOT / name).read_text(encoding="utf-8") for name in (SMT, VOLATILE)}
    verify_mutations(lean, compiled, sources, [
        (VOLATILE, "o.expr.unnested() == first", "o.expr.unnested() != first", "order_iff"),
        (SMT, "if !scan.stable.is_empty() {", "if false {", "premise_iff"),
        (SMT, "if !scan.routines.is_empty() {", "if false {", "premise_iff"),
        (VOLATILE, '    "SESSION_USER",', '    "SESSION_VALUE",', "contextual_iff"),
    ], BEHAVIOR / "Disclosure.lean", VOLATILITY)
    print("Disclosure controls rejected four translated mutations")


def challenge_volatility(lean, compiled):
    sources = {name: (ROOT / name).read_text(encoding="utf-8") for name in (SMT, VOLATILE)}
    verify_mutations(lean, compiled, sources, [
        (VOLATILE, '    "KEYS.NEW_KEYSET",\n', "", "per_row_iff"),
        (VOLATILE, '    "CURRENT_DATE",', '    "APPROX_NEW",', "prefix_disjoint"),
        (VOLATILE, '    "HLL_COUNT.INIT",', '    "OTHER",', "approximate_prefix"),
        (VOLATILE, "if self.sampling {", "if !self.sampling {", "hard_iff"),
        (SMT, "if arrays.constructed {", "if false {", "clear_iff"),
        (SMT, "if scan.inner_limits > 0 {", "if false {", "clear_iff"),
        (SMT, "if !scan.positional_windows.is_empty() || !scan.row_frames.is_empty() {",
         "if false {", "clear_iff"),
        (SMT, "if q.limit.is_some() && q.order_by.is_empty() {", "if false {", "clear_iff"),
        (SMT, "if same_tie_breaking {", "if !same_tie_breaking {", "clear_iff"),
    ], BEHAVIOR / "VolatilityProof.lean", VOLATILITY)
    # The system variable blocker has no guard to translate: dropping it fails closed.
    for old in ('        out.extend(\n            self.system\n                .iter()\n'
                '                .map(|v| format!("system variable {v} can differ between runs")),\n'
                '        );\n',
                '        if let Expr::Parameter(Parameter::System(name)) = expr {\n'
                '            self.found.system.push(format!("@@{name}"));\n        }\n'):
        verify_mutations(lean, compiled, sources, [(VOLATILE, old, "", None)],
                         BEHAVIOR / "VolatilityProof.lean", VOLATILITY, "unsupported Rust in")
    print("Volatility controls rejected nine translated mutations and two unsupported bypasses")


def challenge_identity(lean, compiled):
    sources = {name: (ROOT / name).read_text(encoding="utf-8") for name in (SMT, EQUIVALENCE, INPUT, ADMISSION)}
    verify_mutations(lean, compiled, sources, [
        (SMT, "if ln.len() != rn.len()", "if ln.len() == rn.len()", "output_iff"),
        (SMT, "&& ln != rn", "&& ln == rn", "output_iff"),
        (SMT, "if !blocking.is_empty()", "if blocking.is_empty()", "checks_iff"),
        (SMT, "if structural_only {\n        assumptions.push(crate::canonical",
         "if !structural_only {\n        assumptions.push(crate::canonical", "checks_iff"),
        (SMT, "if opts.exact_arithmetic && !structural_only",
         "if opts.exact_arithmetic || !structural_only", "checks_iff"),
        (SMT, "if l != r {", "if l == r {", "dynamic_iff"),
        (SMT, "a masked Dataform expression compiles to the same deterministic SQL on both sides",
         "FLOAT64 values are never NaN", "unregistered"),
    ], BEHAVIOR / "IdentityProof.lean", IDENTITY)
    print("Dynamic identity controls rejected seven translated mutations")


def challenge_script(lean, compiled):
    sources = {name: (ROOT / name).read_text(encoding="utf-8") for name in (EQUIVALENCE, AST)}
    verify_mutations(lean, compiled, sources, [
        (EQUIVALENCE, "calls(a) == calls(b)", "calls(a) != calls(b)", "routines_agree"),
        (EQUIVALENCE, "if created.is_empty() {", "if !created.is_empty() {", "routines_agree"),
        (EQUIVALENCE, "if created.contains(&f.upper_name()) {",
         "if !created.contains(&f.upper_name()) {", "localCalls_agree"),
        (EQUIVALENCE, "if ls.len() != rs.len() {", "if ls.len() == rs.len() {", "script_sound"),
        (EQUIVALENCE, "if !script_routine_calls_match(&ls, &rs) {",
         "if script_routine_calls_match(&ls, &rs) {", "script_routines"),
        (EQUIVALENCE, "if ls.len() == 1 {", "if true {", "script_sound"),
        (EQUIVALENCE, "if dynamic {\n                        // As for a dynamic query",
         "if !dynamic {\n                        // As for a dynamic query", "pair_discloses"),
        (EQUIVALENCE, "a masked Dataform expression compiles to the same deterministic SQL on both sides",
         "FLOAT64 values are never NaN", "premise_eq"),
    ], BEHAVIOR / "ScriptProof.lean", SCRIPT)
    verify_mutations(lean, compiled, sources, [
        (EQUIVALENCE, "let inner_opts = if view && opts.schema.is_some() {",
         "let inner_opts = if view && opts.schema.is_none() {", "header_sound"),
        (EQUIVALENCE, "if !blockers.is_empty() {", "if blockers.is_empty() {", "header_sound"),
        (EQUIVALENCE, "if lh != rh {", "if lh == rh {", "header_sound"),
    ], BEHAVIOR / "HeaderProof.lean", SCRIPT)
    placeholder = "            let q = c.query.take()?;\n            c.query = Some(placeholder());\n"
    dotted = "    pub fn dotted(&self) -> String {\n        self.parts().join(\".\")\n"
    for path, old, new in (
        (EQUIVALENCE, "        writes.extend(crate::statement_premises::written(b));\n", ""),
        (EQUIVALENCE, "out.assumptions.push(MASKED_PREMISE.into());", ""),
        (EQUIVALENCE, "                inner.assumptions.extend(premises);\n", ""),
        # the header must keep the statement's options (dispatch primitive)
        (EQUIVALENCE, placeholder, placeholder + "            c.options.clear();\n"),
        # routine names are compared as spelled (folded_unsafe)
        (AST, dotted, dotted.replace('join(\".\")', 'join(\".\").to_lowercase()')),
    ):
        verify_mutations(lean, compiled, sources, [(path, old, new, None)],
                         BEHAVIOR / "ScriptProof.lean", SCRIPT, "unsupported Rust in")
    print("Script controls rejected eleven translated mutations and five unsupported bypasses")

def challenge_canonical(lean, compiled):
    sources = {SMT: (ROOT / SMT).read_text(encoding="utf-8")}
    verify_mutations(lean, compiled, sources, [
        (SMT, "if lc.text == rc.text && lc.query == rc.query {",
         "if lc.text == rc.text || lc.query == rc.query {", "canonical_sound"),
        (SMT, "(l.order_by.is_empty() || r.order_by.is_empty())",
         "(l.order_by.is_empty() && r.order_by.is_empty())", "canonical_sound"),
        # Rust's == on queries ignores identifier quoting: the text keeps such forms apart
        (SMT, "if lc.text == rc.text && lc.query == rc.query {",
         "if lc.text != rc.text && lc.query == rc.query {", "canonical_sound"),
    ], BEHAVIOR / "CanonicalRoute.lean", CANONICAL_EXIT)
    for old, new in (("assumptions.extend(proof.assumptions);", ""),
                     # both passes must compare l with r
                     ("let plain = static_proof_with(l, r, schema, opts, false);",
                      "let plain = static_proof_with(l, l, schema, opts, false);")):
        verify_mutations(lean, compiled, sources, [(SMT, old, new, None)],
                         BEHAVIOR / "CanonicalRoute.lean", CANONICAL_EXIT, "unsupported Rust in")
    print("Canonical exit controls rejected three translated mutations and two unsupported bypasses")

def challenge_fd_rewrite(lean, compiled):
    sources = {name: (ROOT / name).read_text(encoding="utf-8")
               for name in (FD_REWRITE_SRC, SCHEMA, VOLATILE)}
    route = BEHAVIOR / "FdRewriteRoute.lean"
    mutations = [
        (FD_REWRITE_SRC, "if kept.len() == 1 {\n                // never a GROUP BY",
         "if kept.len() == 0 {\n                // never a GROUP BY", "groupStep_cases"),
        (FD_REWRITE_SRC, "if c.contains(&elems[i]) {", "if !c.contains(&elems[i]) {",
         "distinctStep_cases"),
        (FD_REWRITE_SRC, "if closure.contains(el) {\n                    removed.push",
         "if !closure.contains(el) {\n                    removed.push", "partitionStep_cases"),
        (FD_REWRITE_SRC, "KeyComparison::Inexact => {\n                    return Err(format!(\n"
         '                        "{e} groups distinct values together (FLOAT64, INTERVAL or a '
         'non-binary collation)"\n                    ))\n                }',
         "KeyComparison::Inexact => {}", "exactComparison_mem"),
        (FD_REWRITE_SRC, '(Representative::AnyValue, _) => Ok("ANY_VALUE"),',
         '(Representative::AnyValue, _) => Ok("SUM"),', "representative_names"),
        (FD_REWRITE_SRC, "if !s.distinct || s.group_by.is_some() || s.having.is_some()",
         "if !s.distinct || s.having.is_some()", "distinct_to_group_by_keeps"),
        (FD_REWRITE_SRC, ".all(|a| !a.is_empty() && closure.determines_source(a))",
         ".any(|a| !a.is_empty() && closure.determines_source(a))", "distinct_removed_keeps"),
        (FD_REWRITE_SRC, "\n            || !s.window.is_empty()\n", "\n", "partition_keeps"),
        (FD_REWRITE_SRC, '"ANY_VALUE" | "MIN" | "MAX")', '"ANY_VALUE" | "MIN" | "MAX" | "SUM")',
         "canonicalCall_some"),
        (FD_REWRITE_SRC, "if !closure.contains(&el) {", "if closure.contains(&el) {",
         "canonicalCall_some"),
        (FD_REWRITE_SRC, "KeyComparison::Exact(p) | KeyComparison::Assumed(p) => premises.push(p),",
         "KeyComparison::Exact(p) => premises.push(p),\n                KeyComparison::Assumed(p) => {}",
         "exactComparison_mem"),
        # MAX must be defined on the stand-in's type
        (FD_REWRITE_SRC, '    "BYTES",\n];', '    "BYTES",\n    "GEOGRAPHY",\n];',
         "representative_max_defined"),
        (FD_REWRITE_SRC, '(Representative::Auto, _) => Ok("ANY_VALUE"),',
         '(Representative::Auto, _) => Ok("MAX"),', "representative_max_defined"),
        # FD-6: canonical_aggregates leaves a select with QUALIFY alone
        (FD_REWRITE_SRC, "if s.qualify.is_some() {\n            return;\n        }\n"
         "        // The rows of a group agree",
         "if s.having.is_some() {\n            return;\n        }\n"
         "        // The rows of a group agree", "canonical_qualify"),
    ]
    verify_mutations(lean, compiled, sources, mutations, route, FD_REWRITE)
    bypasses = [
        ("let Ok(comparison) = env.exact_comparison(&group) else {\n            return;\n        };",
         ""),
        # a FLOAT64, INTERVAL or collated dependent read through MAX, or written as MAX
        ("            KeyComparison::Inexact => {\n                return Err(format!(\n"
         '                    "{element} is FLOAT64, INTERVAL or collated: values that group '
         "together (0.0 and -0.0, 'A' and 'a') can still be told apart\"\n"
         "                ))\n            }\n", ""),
        ("KeyComparison::Inexact => return,", "KeyComparison::Inexact => false,"),
        # the declared type, COLLATE included, classifies a column
        ("key_comparison(element, self.declared(element).as_deref())",
         "key_comparison(element, self.type_of(element).as_deref())"),
        # a dependent read without its qualifier is refused
        ("    if let Some(reference) = unresolved_target(order, s, targets, env) {\n"
         "        return Err(format!(\n", "    if let Some(reference) = None::<String> {\n"
         "        return Err(format!(\n"),
        ("if let Some(why) = Self::grouping_blocker(s) {\n            self.decline(label, "
         'format!("GROUP BY left alone: {why}"));\n            return;\n        }', ""),
    ]
    for old, new in bypasses:
        verify_mutations(lean, compiled, sources, [(FD_REWRITE_SRC, old, new, None)], route,
                         FD_REWRITE, "unsupported Rust in")
    # a window call counted as an aggregate would let MIN(b) OVER () be read as MAX(b) OVER ()
    verify_mutations(lean, compiled, sources, [
        (VOLATILE, "    f.over.is_none() && is_aggregate_name(&f.upper_name())",
         "    is_aggregate_name(&f.upper_name())", None)], route, FD_REWRITE, "unsupported Rust in")
    print(f"FD rewrite controls rejected {len(mutations)} translated mutations and "
          f"{len(bypasses) + 1} unsupported bypasses")
def challenge_writes(lean, compiled):
    sources = {name: (ROOT / name).read_text(encoding="utf-8") for name in (PREMISES, AST, SCHEMA)}
    module = BEHAVIOR / "WritesProof.lean"
    verify_mutations(lean, compiled, sources, [
        (PREMISES, "Statement::Insert(i) => Writes::rows(&i.table),",
         "Statement::Insert(i) => Writes::default(),", "written_covers"),
        (PREMISES, "Statement::Truncate { name } => Writes::rows(name),",
         "Statement::Truncate { name } => Writes::default(),", "written_covers"),
        (PREMISES, "t if t.is_relation() => Writes::schema(&d.name),",
         "t if t.is_relation() => Writes::default(),", "written_covers"),
        (AST, "                | ObjectType::View\n", "", "written_covers"),
        (PREMISES, ".retain(|fk| !touched(&crate::schema::normalize_table_key(&fk.parent)));",
         ".retain(|fk| !touched(&fk.parent));", "mem_restrict"),
        (PREMISES, "if writes.schema.contains(&b) {", "if writes.rows.contains(&b) {", "mem_restrict"),
        (PREMISES, "writes.rows.contains(&b) || writes.schema.contains(&b)",
         "writes.rows.contains(&b) && writes.schema.contains(&b)", "mem_restrict"),
        (PREMISES, "if writes.is_empty() {", "if !writes.is_empty() {", "mem_restrict"),
    ], module, WRITES)
    for old in ("out.extend(Writes::schema(to));",
                "        Statement::Call { .. } | Statement::ExecuteImmediate { .. } | Statement::Raw(_) => {\n"
                "            Writes::all()\n        }\n"):
        verify_mutations(lean, compiled, sources, [(PREMISES, old, "", None)], module, WRITES,
                         "unsupported Rust in")
    print("Write controls rejected eight translated mutations and two unsupported bypasses")


FACTS_OTHER_TYPES = "                _ => {}\n            }\n        }\n        if rows {"
FACTS_NUMERIC = ("                    facts.exact.insert(term);\n                    texts.push(format!(\n"
                 "                        \"{key}.{c} holds exact NUMERIC values (declared type)\"\n"
                 "                    ));")


FACTS_HAVING = ("            kind: SlotKind::Having,\n            expr: h,\n"
                "            facts: PredicateFacts::default(),")
FACTS_QUALIFY = ("            kind: SlotKind::Qualify,\n            expr: q,\n"
                 "            facts: PredicateFacts::default(),")


def challenge_facts(lean, compiled):
    sources = {name: (ROOT / name).read_text(encoding="utf-8") for name in (CANONICAL, SMT, AST)}
    module = BEHAVIOR / "FactsSlots.lean"
    verify_mutations(lean, compiled, sources, [
        (CANONICAL, "JoinKind::Left => out.extend(right.iter().cloned()),",
         "JoinKind::Left => {}", "joined_good"),
        (CANONICAL, "JoinKind::Right => out.extend(left.iter().cloned()),",
         "JoinKind::Right => out.extend(right.iter().cloned()),", "joined_good"),
        (SMT, 'Some("INT64") => {', 'Some("FLOAT64") => {', "integer_sound"),
        (SMT, 'Some("NUMERIC") | Some("BIGNUMERIC") => {', 'Some("NUMERIC") | Some("FLOAT64") => {',
         "exact_sound"),
        (SMT, "if !nullable.contains(alias) && table.is_not_null(&c) {",
         "if table.is_not_null(&c) {", "slot_facts"),
        (SMT, ".filter(|a| !extended.contains(*a))", ".filter(|a| true)", "on_loop"),
        (SMT, "JoinKind::Right => extended.extend(seen.iter().cloned()),",
         "JoinKind::Right => {}", "on_loop"),
        (SMT, "let (facts, texts) = facts_for(&here, &nullable, aliases, schema, rows);",
         "let (facts, texts) = facts_for(&here, &HashSet::new(), aliases, schema, rows);",
         "where_facts"),
        (SMT, "let nullable = null_supplied(s);", "let nullable = HashSet::new();", "where_facts"),
        (SMT, "let mut extended: HashSet<String> = crate::canonical::null_supplied_inside(&t.relation);",
         "let mut extended: HashSet<String> = HashSet::new();", "on_facts"),
        (SMT, "JoinKind::Left => extended.extend(right.iter().cloned()),", "JoinKind::Left => {}",
         "on_loop"),
        (SMT, "                JoinKind::Full => {\n                    extended.extend(seen.iter().cloned());\n"
         "                    extended.extend(right.iter().cloned());",
         "                JoinKind::Full => {\n                    extended.extend(right.iter().cloned());",
         "on_loop"),
        (CANONICAL, "            JoinKind::Full => {\n                out.extend(left.iter().cloned());\n"
         "                out.extend(right.iter().cloned());",
         "            JoinKind::Full => {\n                out.extend(left.iter().cloned());", "joined_good"),
        (SMT, FACTS_OTHER_TYPES, FACTS_OTHER_TYPES.replace(
            "_ => {}", "_ => {\n                    facts.exact.insert(term);\n                }"), "exact_sound"),
    ], module, FACTS)
    for path, old, new in (
        (SMT, "            extended.extend(crate::canonical::null_supplied_inside(&j.relation));\n", ""),
        (CANONICAL, "        null_supplied_nested(&j.relation, out);\n", ""),
        # a fact inserted inside the diagnostic text the translator skips
        (SMT, FACTS_OTHER_TYPES, FACTS_OTHER_TYPES.replace(
            "_ => {}", "_ => {\n                    texts.push({\n                        facts.exact.insert(term);\n"
            "                        String::new()\n                    });\n                }")),
        (SMT, FACTS_NUMERIC, "                    texts.push({\n                        facts.integer.insert(term.clone());\n"
         "                        format!(\"{key}.{c} holds exact NUMERIC values (declared type)\")\n"
         "                    });\n                    facts.exact.insert(term);"),
        # HAVING and QUALIFY read groups and window values: no per-row fact holds for them
        (SMT, FACTS_HAVING, FACTS_HAVING.replace("PredicateFacts::default()", "facts.clone()")),
        (SMT, FACTS_QUALIFY, FACTS_QUALIFY.replace("PredicateFacts::default()", "facts.clone()")),
    ):
        verify_mutations(lean, compiled, sources, [(path, old, new, None)], module, FACTS,
                         "unsupported Rust in")
    print("Fact provenance controls rejected fourteen translated mutations and six unsupported bypasses")


def challenge_substitution(lean, compiled):
    sql = "crates/kumosql-sql/src/sqlx.rs"
    evaluator = "crates/kumosql-eval/src/sqlx.rs"
    sources = {p: (ROOT / p).read_text(encoding="utf-8") for p in (sql, INPUT, evaluator)}
    mutations = [
        (sql, "matches!(self.function, RefFunction::Ref | RefFunction::Resolve)",
         "matches!(self.function, RefFunction::Ref | RefFunction::When)", "discovery_eq"),
        (sql, "Some(_) => None,", "Some(_) => Some(None),", "optional_eq"),
        (sql, 'map.get("name")?.as_str()?', 'map.get("schema")?.as_str()?', "object_eq"),
        (sql, 'field("database")?.or(field("project")?)',
         'field("project")?.or(field("database")?)', "object_eq"),
        (sql, 'field("schema")?.or(field("dataset")?)',
         'field("dataset")?.or(field("schema")?)', "object_eq"),
        (sql, "schema: Some(schema.clone()),\n                name: name.clone()",
         "schema: Some(name.clone()),\n                name: name.clone()", "positional_eq"),
        (sql, "database: Some(db.clone()),\n                    schema: Some(schema.clone())",
         "database: Some(db.clone()),\n                    schema: Some(db.clone())", "positional_eq"),
        (sql, '"database" | "project" | "schema" | "dataset" | "name"',
         '"database" | "project" | "schema" | "dataset" | "name" | "extra"', "external_eq"),
        (sql, "self.database.is_some() && self.schema.is_none()",
         "self.database.is_some() && self.schema.is_some()", "explicit_eq"),
        (sql, ".database\n            .into_iter()\n            .chain(self.schema)",
         ".schema\n            .into_iter()\n            .chain(self.database)", "explicit_eq"),
        (sql, "path.split('.').count() > 3", "path.split('.').count() > 4", "explicit_eq"),
        (sql, "part.contains('\x60')", "part.contains('/')", "explicit_eq"),
        (evaluator, "TableReference::Target(target) => target",
         "TableReference::Target(target) => return Some(target.name)", "eval_agrees"),
        (INPUT, "input.dynamic = true;", "input.dynamic = false;", "malformed_iff"),
        (INPUT, "!part.is_empty()",
         "part.len() == 0", "simple_iff"),
        (INPUT, "b == b'-'",
         "b == b'/'", "simple_iff"),
        (INPUT, "sql.replace(&format!(\"`{key}`\"), key)",
         "sql.replace(&format!(\"`{key}`\"), &format!(\"`{key}`\"))", "write_eq"),
        (INPUT, ".replace(key, &format!(\"`{target}`\"))",
         ".replace(key, target)", "write_eq"),
        (INPUT, ".insert(target, self.sql.matches(key).count())",
         ".insert(target, self.sql.matches(key).count() + 1)", "write_eq"),
        (INPUT, "if known(key) {",
         "if !known(key) {", "loop_spec"),
        (INPUT, "known(t)\n                        && t.split",
         "!known(t)\n                        && t.split", "loop_spec"),
        (INPUT, ".insert(target, self.sql.matches(key).count())\n                .is_some()",
         ".insert(target, self.sql.matches(key).count())\n                .is_none()", "loop_spec"),
        (INPUT, "if self.dynamic {\n            return Err(DYNAMIC.into());",
         "if !self.dynamic {\n            return Err(DYNAMIC.into());", "run_spec"),
    ]
    module = BEHAVIOR / "SubstitutionProof.lean"
    verify_mutations(lean, compiled, sources, mutations, module, SUBSTITUTION)
    verify_mutations(lean, compiled, sources, [
        (INPUT, "literal_table_reference(&item.original)", "None", None),
    ], module, SUBSTITUTION, "unsupported Rust in SQLX substitution new")
    print(f"Substitution rejected {len(mutations)} mutations and a literal gate bypass")


def challenge_read_tree(lean, compiled):
    sources = {p: (ROOT / p).read_text(encoding="utf-8") for p in (AST, INPUT, EXPR_WALK)}
    mutations = [
        (EXPR_WALK, "order_by(& $($m)? q.order_by, f)?;",
         "let _ = & $($m)? q.order_by;", "lower_eq"),
        (EXPR_WALK, "limit(l, f)?;", "let _ = l;", "lower_eq"),
        (EXPR_WALK, "payload.$iter()", "payload.$iter().take(0)", "lower_eq"),
        (EXPR_WALK, "f($part::Expr(collate))?;", "let _ = collate;", "lower_eq"),
        (EXPR_WALK, "Some(offset) => f($part::Expr(offset)),",
         "Some(offset) => { let _ = offset; ControlFlow::Continue(()) }", "lower_eq"),
        (EXPR_WALK, "f($part::Expr(& $($m)? r.expr))?;",
         "let _ = & $($m)? r.expr;", "lower_eq"),
        (EXPR_WALK, "sets.$iter().try_for_each(|i| group_item(i, f))",
         "sets.$iter().try_for_each(|i| { let _ = i; ControlFlow::Continue(()) })", "lower_eq"),
        (EXPR_WALK, ".chain(frame.end.$iter())", ".chain(frame.end.$iter().take(0))", "lower_eq"),
        (EXPR_WALK, ".chain(values.$iter())", ".chain(values.$iter().take(0))", "lower_eq"),
        (EXPR_WALK, ".flat_map(|c| c.alias.$iter())",
         ".flat_map(|c| c.alias.$iter().take(0))", "lower_eq"),
        (EXPR_WALK, "s.window\n                    .$iter()",
         "s.window\n                    .$iter().take(0)", "lower_eq"),
        (EXPR_WALK, "if let Some(e) = system_time {\n                            f($part::Expr(e))?;",
         "if let Some(e) = system_time {\n                            let _ = e;", "lower_eq"),
        (EXPR_WALK, "Some(WindowType::Spec(spec)) => window(spec, f),",
         "Some(WindowType::Spec(spec)) => { let _ = spec; ControlFlow::Continue(()) }", "lower_eq"),
        (EXPR_WALK, "time_zone.$iter().try_for_each(",
         "time_zone.$iter().take(0).try_for_each(", "lower_eq"),
        (INPUT, "original.contains_key(target)",
         "false", "binding_iff"),
        (INPUT, "reads.get(target) != Some(&count)",
         "reads.get(target) == Some(&count)", "binding_iff"),
    ]
    module = BEHAVIOR / "ReadTreeProof.lean"
    verify_mutations(lean, compiled, sources, mutations, module, READ_TREE)
    verify_mutations(lean, compiled, sources, [
        (AST, "scopes.push(visible_ctes(with, index));", "scopes.push(vec![]);", None),
        (AST, "tables_mut_in(PartMut::Query(&mut with.ctes[index].query), scopes, f)?;", "", None),
    ], module, READ_TREE, "unsupported Rust in read walker tables")
    verify_mutations(lean, compiled, sources, [
        (EXPR_WALK, "set_expr(& $($m)? q.body, f)?;", "", None),
    ], module, READ_TREE, "unsupported Rust in PartMut walker query")
    print(f"Read traversal rejected {len(mutations)} translated mutations and three scope bypasses")


def challenge_reads(lean, compiled):
    sources = {name: (ROOT / name).read_text(encoding="utf-8") for name in (INPUT, AST, EXPR_WALK)}
    verify_mutations(lean, compiled, sources, [
        (EXPR_WALK, "let end = if with.recursive", "let end = if !with.recursive", "visible_iff"),
        (EXPR_WALK, "name.project.is_none()\n        && name.dataset.is_none()",
         "name.project.is_none()", "local_iff"),
        (EXPR_WALK, "n.eq_ignore_ascii_case(&name.name)", "n == &name.name", "local_iff"),
        (INPUT, "if !cte {", "if cte {", "read_count"),
        (INPUT, "*reads.entry(name.dotted()).or_default() += 1;",
         "*reads.entry(name.dotted()).or_default() += 2;", "read_count"),
        (INPUT, "!input.targets.contains_key(key)", "input.targets.contains_key(key)", "dynamic_iff"),
        (INPUT, "!= input.sql.matches(key).count()", "== input.sql.matches(key).count()", "dynamic_iff"),
        (INPUT, "if input.interpolated() && !input.dynamic", "if input.interpolated()", "dynamic_iff"),
    ], BEHAVIOR / "ReadProof.lean", READS)
    print("SQLX read controls rejected eight translated mutations")


def challenge_binding(lean, compiled):
    sources = {name: (ROOT / name).read_text(encoding="utf-8") for name in (INPUT, ADMISSION)}
    verify_mutations(lean, compiled, sources, [
        (INPUT, "if !tables.contains_key(key)", "if tables.contains_key(key)", "ordered"),
        (ADMISSION, "let schema = bound.as_ref().or(schema);",
         "let schema = bound.as_ref();", "selected"),
    ], BEHAVIOR / "SchemaBinding.lean", BINDING)
    print("SQLX schema controls rejected inverted insertion and missing fallback")


def challenge_schema(lean, compiled):
    sources = {name: (ROOT / name).read_text(encoding="utf-8")
               for name in (ADMISSION, SCHEMA, COMPARISON, AST)}
    verify_mutations(lean, compiled, sources, [
        (SCHEMA, '"FLOAT64" | "FLOAT" | "DOUBLE" => "FLOAT64".to_string()',
         '"FLOAT64" | "FLOAT" | "DOUBLE" => "INT64".to_string()', "alias_table"),
        (SCHEMA, "matches.next().is_none().then_some(first)", "Some(first)", "resolution"),
        (AST, 'let project = if parts.is_empty() {\n            None\n        } else {\n'
         '            Some(parts.join("."))\n        };', "let project = parts.pop();", "dotted_parts"),
        (COMPARISON, '"BOOL" => Bool,', '"BOOL" => Unknown,', "eligible_iff"),
        (COMPARISON, '"FLOAT64" => Float64,', '"FLOAT64" => Int64,', "floating_alias"),
        (ADMISSION, "if !table.columns.is_empty() {", "if table.columns.is_empty() {", "column_row"),
        (ADMISSION, "Domain::Unknown | Domain::Float64", "Domain::Unknown", "floating_alias"),
        (ADMISSION, "Domain::Unknown | Domain::Float64", "Domain::Float64", "eligible_iff"),
        (ADMISSION, 'matches!(t.as_str(), "NUMERIC" | "BIGNUMERIC")',
         'matches!(t.as_str(), "NUMERIC")', "decimal_iff"),
    ], BEHAVIOR / "SchemaProof.lean", SCHEMA_OUTPUT)
    print("Schema controls rejected nine translated mutations")


def challenge_registry(lean, compiled):
    sources = {name: (ROOT / name).read_text(encoding="utf-8")
               for name in (ADMISSION, CANONICAL, SCHEMA, SMT, EXACT)}
    mutations = [
        (ADMISSION, "(NAN_ASSUMPTION, PremiseKind::NoNan)",
         "(NAN_ASSUMPTION, PremiseKind::DeclaredType)", "fixed_kinds"),
        (ADMISSION, "(ERRORS_ASSUMPTION, PremiseKind::SuccessfulResultsScope)",
         "(ERRORS_ASSUMPTION, PremiseKind::DeclaredFact)", "fixed_kinds"),
        (ADMISSION, "DECLARED_FACTS_NOTE.to_string(), PremiseKind::DeclaredFact",
         "DECLARED_FACTS_NOTE.to_string(), PremiseKind::DeclaredType", "note_write"),
        (ADMISSION, "k.text(key), PremiseKind::DeclaredFact",
         "k.text(key), PremiseKind::DeclaredType", "schema_kinds"),
        (CANONICAL, '"FLOAT64 values are never NaN"', '"user-defined functions are deterministic"',
         "distinct_labels"),
        (CANONICAL, '"FLOAT64 values are never NaN"', '"t.x is NOT NULL (declared)"',
         "distinct_labels"),
    ]
    for label in ('crate::schema::not_nan_fact(key, c)', 'format!("{key}.{c} is NOT NULL (declared)")'):
        site = label + ",\n                        PremiseKind::DeclaredFact"
        mutations.append((ADMISSION, site, site.replace("DeclaredFact", "DeclaredType"), "schema_kinds"))
    verify_mutations(lean, compiled, sources, mutations, BEHAVIOR / "RegistryProof.lean", REGISTRY)
    print("Registry controls rejected eight translated mutations")


def challenge_float_walk(lean, compiled):
    sources = {p: (ROOT / p).read_text(encoding="utf-8") for p in (ADMISSION, AST, EXPR_WALK)}
    mutations = [
        (AST, "walk_query(&cte.query, v);",
         "let _ = &cte.query;", "walk_step"),
        (EXPR_WALK, "set_expr(left, f)?;\n                        set_expr(right, f)",
         "set_expr(left, f)?;\n                        let _ = right;\n"
         "                        ControlFlow::Continue(())", "walk_step"),
        (EXPR_WALK, ".chain(s.qualify.$iter())", ".chain(s.qualify.$iter().take(0))", "walk_step"),
        (EXPR_WALK, "f($part::Expr(qualifier))?;", "let _ = qualifier;", "walk_step"),
        (EXPR_WALK, ".chain(frame.end.$iter())", ".chain(frame.end.$iter().take(0))", "walk_step"),
        (EXPR_WALK, "f($part::Query(subquery))?;\n                        if let Some(s) = sample {\n"
         "                            f($part::Expr(& $($m)? s.size))?;",
         "f($part::Query(subquery))?;\n                        if let Some(s) = sample {\n"
         "                            let _ = & $($m)? s.size;", "walk_step"),
        (AST, "out.extend(order.collate.iter());",
         "out.extend(order.collate.iter().take(0));", "walk_step"),
        (EXPR_WALK, BINARY_ARM, BINARY_LEFT_ONLY, "walk_step"),
        (EXPR_WALK, "f($part::Expr(& $($m)? b.result))?;",
         "let _ = & $($m)? b.result;", "walk_step"),
        (EXPR_WALK, ".chain(time_zone.$iter())", ".chain(time_zone.$iter().take(0))", "walk_step"),
        (ADMISSION, "PipeOperator::Call { .. } => self.0 = false,",
         "PipeOperator::Call { .. } => {},", "walk_step"),
        (ADMISSION, "walk_expr(key, self);",
         "let _ = key;", "walk_step"),
    ]
    verify_mutations(lean, compiled, sources, mutations, BEHAVIOR / "FloatWalkProof.lean",
                     FLOAT_WALK)
    verify_mutations(lean, compiled, sources, [
        (AST, "Part::Query(q) => v.visit_query(q),", "Part::Query(_) => {}", None),
    ], BEHAVIOR / "FloatWalkProof.lean", FLOAT_WALK, "unsupported Rust in float walk walk_part")
    print(f"Float traversal rejected {len(mutations)} translated mutations and a callback bypass")


def challenge_float(lean, compiled):
    sources = {name: (ROOT / name).read_text(encoding="utf-8") for name in (ADMISSION, SCHEMA)}
    verify_mutations(lean, compiled, sources, [
        (ADMISSION, "!may_hold_float(t)", "true", "typed_event"),
        (ADMISSION, "!may_hold_float(data_type)", "true", "typed_event"),
        (ADMISSION, "!may_hold_float(element)", "true", "typed_event"),
        (ADMISSION, "*op != BinaryOperator::Divide", "true", "immediate_checks"),
        (ADMISSION, '| "SUBSTR"', '| "SUBSTR" | "AVG"', "reviewed_call"),
        (ADMISSION, "=> may_hold_float(inner)", "=> false", "detected"),
        (ADMISSION, "=> fields.iter().any(|f| may_hold_float(&f.data_type))", "=> false", "detected"),
        (ADMISSION, "!fields.iter().any(|f| may_hold_float(&f.data_type))", "true", "typed_event"),
        (ADMISSION, "DataType::Other(_) => true", "DataType::Other(_) => false", "detected"),
        (ADMISSION, "query_has_no_float(l, schema) && query_has_no_float(r, schema)",
         "query_has_no_float(l, schema) || query_has_no_float(r, schema)", "both_sides"),
        (SCHEMA, 'base,\n        "INT64"\n            | "NUMERIC"',
         'base,\n        "INT64" | "FLOAT64"\n            | "NUMERIC"', "reviewed_base"),
    ], BEHAVIOR / "FloatGuardProof.lean", FLOAT)
    print("FLOAT64 controls rejected eleven translated mutations")


def challenge_verdict(lean, compiled):
    sources = {name: (ROOT / name).read_text(encoding="utf-8") for name in (SMT, UTIL)}
    facts = "used.extend(a.fact_texts.iter().cloned());"
    verify_mutations(lean, compiled, sources, [
        (SMT, "ls.len() != rs.len() || ", "", "aligned_iff"),
        (SMT, "rs.len() || query_to_sql_compact(&lq)",
         "rs.len() && query_to_sql_compact(&lq)", "aligned_iff"),
        (SMT, " || lq != rq {", " && lq != rq {", "aligned_iff"),
        (SMT, "a.kind != SlotKind::Projection", "true", "projection"),
        (SMT, facts + "\n                            continue;", "continue;", "filter_step"),
        (SMT, facts + "\n                    used.extend(proof.premises);",
         "used.extend(proof.premises);", "projection"),
        (SMT, "used.extend(proof.premises);", "", "projection"),
        (SMT, "used.extend(proof.notes);", "", "projection"),
        (SMT, "all = false;\n                    break;", "continue;", "projection"),
        (SMT, "if beyond_solver {", "if false {", "disclosed"),
        (UTIL, "if !out.contains(&item)", "if out.contains(&item)", "labels_mem"),
    ], BEHAVIOR / "VerdictProof.lean", VERDICT)
    print("Predicate verdict controls rejected eleven translated mutations")


def challenge_filters(lean, compiled):
    sources = {name: (ROOT / name).read_text(encoding="utf-8") for name in (ROUTE, VOLATILE)}
    verify_mutations(lean, compiled, sources, [
        (ROUTE, "if q.limit.is_some() || !q.pipes.is_empty() {",
         "if q.limit.is_some() && !q.pipes.is_empty() {", "placement_iff"),
        (ROUTE, "SelectItem::Wildcard(options) => options.replace.iter().any(|r| test(&r.expr))",
         "SelectItem::Wildcard(options) => false", "item_calls"),
        (ROUTE, "root.having.as_ref().is_some_and(test)", "false", "all_clauses"),
        (VOLATILE, 'AGGREGATES: &[&str] = &[\n    "COUNT",', 'AGGREGATES: &[&str] = &[',
         "count_groups"),
        (ROUTE, "SlotKind::Having => !windows", "SlotKind::Having => true", "monotone_iff"),
    ], BEHAVIOR / "FilterStages.lean", FILTER)
    verify_mutations(lean, compiled, sources, [
        (ROUTE, "assumptions.extend(a.fact_texts.iter().cloned());\n            continue;",
         "continue;", "step_discloses"),
        (ROUTE, "left.windowed || right.windowed", "left.windowed && right.windowed", "step_safe"),
    ], BEHAVIOR / "FilterProof.lean", FILTER)
    print("Filter controls rejected seven translated mutations")


def challenge_readonly(lean, compiled):
    sources = {name: (ROOT / name).read_text(encoding="utf-8")
               for name in (AST, VALIDATION, TOKEN, WAREHOUSE)}
    verify_mutations(lean, compiled, sources, [
        (AST, "pub pipes: Vec<PipeOperator>,",
         "pub pipes: Vec<PipeOperator>, pub commands: Vec<Box<Statement>>,", "no_statement_edge"),
        (VALIDATION, "if !matches!(statement, Statement::Query(_))", "if false", "detectors"),
        (VALIDATION, "sql.chars().count() > max_chars", "sql.chars().count() >= max_chars",
         "front_agrees"),
        (VALIDATION, "writes.found || statement.contains_dml_or_ddl()",
         "writes.found && !statement.contains_dml_or_ddl()", "front_agrees"),
    ], BEHAVIOR / "ReadonlyAst.lean", READONLY)
    verify_mutations(lean, compiled, sources, [
        (WAREHOUSE, 'tokens[end..].iter().any(|token| !token.is_symbol(";"))',
         "false", "single_iff"),
        (WAREHOUSE, '"CREATE", "MERGE", "SET"', '"CREATE", "SET"', "token_iff"),
        (WAREHOUSE, 'index > 0 && statement[index - 1].is_symbol(".")', "index > 0", "token_iff"),
        (WAREHOUSE, 'n.is_word("UPDATE") || n.is_word("SHARE")', 'n.is_word("UPDATE")', "token_iff"),
    ], BEHAVIOR / "ReadonlyLex.lean", READONLY)
    print("Read-only controls rejected eight translated mutations")


def challenge_warehouse(lean, compiled):
    sources = {WAREHOUSE: (ROOT / WAREHOUSE).read_text(encoding="utf-8")}
    mutations = [
        (WAREHOUSE, "byte == b'#'", "byte == b'!'", "action_eq"),
        (WAREHOUSE, "next == Some(b'-')", "next == Some(b'+')", "action_eq"),
        (WAREHOUSE, r".position(|&b| b == b'\n')", r".position(|&b| b == b'\r')", "action_eq"),
        (WAREHOUSE, '.find("*/")?', '.find("*#")?', "action_eq"),
        (WAREHOUSE, "scan_until(bytes, index + 1, b'`')?",
         "scan_until(bytes, index + 1, b'!')?", "action_eq"),
        (WAREHOUSE, "bytes[index] == b'.'", "bytes[index] == b','", "action_eq"),
        (WAREHOUSE, r"if bytes[index] == b'\\' {", "if bytes[index] == b'!' {", "literal_eq"),
        (WAREHOUSE, r"b'\\' => index += 2,", "b'!' => index += 2,", "literal_eq"),
        (WAREHOUSE, "MAX_QUERY_CHARS: usize = 20_000;", "MAX_QUERY_CHARS: usize = 20_001;",
         "default_iff"),
    ]
    verify_mutations(lean, compiled, sources, mutations, BEHAVIOR / "WarehouseProof.lean",
                     WAREHOUSE_LEX)
    print(f"Warehouse lexer controls rejected {len(mutations)} translated mutations")


def challenge_bounded(lean, compiled):
    dry = "crates/kumosql-bq/src/dryrun.rs"
    transport = "crates/kumosql-bq/src/transport.rs"
    sources = {p: (ROOT / p).read_text(encoding="utf-8") for p in (dry, transport)}
    mutations = [
        (transport, "self.status >= 400", "self.status > 400", "success_iff"),
        (transport, 'self.body.get("error").is_some()', 'self.body.get("error").is_none()',
         "success_iff"),
        (dry, "text.trim().parse().ok()", "text.parse().ok()", "count_eq"),
        (dry, 'parse_count(statistics.get("totalBytesProcessed"))\n'
         '            .or_else(|| parse_count(query_stats.get("totalBytesProcessed")))',
         'parse_count(query_stats.get("totalBytesProcessed"))'
         '.or_else(|| parse_count(statistics.get("totalBytesProcessed")))', "estimate_iff"),
        (dry, 'if !plan.ok {', 'if plan.ok == true {', "permit_iff"),
        (dry, '*kind != "SELECT"', '*kind != "SCRIPT"', "permit_iff"),
        (dry, '*estimate > options.byte_cap', '*estimate >= options.byte_cap', "permit_iff"),
        (dry, "options.byte_cap == 0", "options.byte_cap == 1", "local_iff"),
        (dry, "label.chars().count() <= 63", "label.chars().count() <= 64", "local_iff"),
        (dry, '"dryRun": true,', '"dryRun": false,', "plan_eq"),
        (dry, '"useLegacySql": false,\n        "useQueryCache"',
         '"useLegacySql": true,\n        "useQueryCache"', "execute_eq"),
        (dry, '"maximumBytesBilled": options.byte_cap.to_string()',
         '"maximumBytesBilled": options.max_rows.to_string()', "execute_eq"),
    ]
    verify_mutations(lean, compiled, sources, mutations, BEHAVIOR / "BoundedProof.lean", BOUNDED)
    bypass = [(dry, "validate_readonly_query(sql)?;", "", None)]
    verify_mutations(lean, compiled, sources, bypass, BEHAVIOR / "BoundedProof.lean", BOUNDED,
                     "unsupported Rust in bounded run_bounded_query")
    print(f"Bounded query controls rejected {len(mutations)} translated mutations and a bypass")


def challenge_pages(lean, compiled):
    dry = "crates/kumosql-bq/src/dryrun.rs"
    transport = "crates/kumosql-bq/src/transport.rs"
    sources = {p: (ROOT / p).read_text(encoding="utf-8") for p in (dry, transport)}
    mutations = [
        (dry, "Value::Null => None,", "Value::Null => Some(String::new()),", "cell_null"),
        (dry, "(0..columns.len())", "(0..columns.len() + 1)", "row_width"),
        (dry, "plan.schema.iter().map(|field| field.name.clone()).collect()",
         "plan.schema.iter().skip(1).map(|field| field.name.clone()).collect()", "schema_choice"),
        (dry, "|token| !token.is_empty()", "|token| token.is_empty()", "token_iff"),
        (dry, ".unwrap_or(true)", ".unwrap_or(false)", "complete_iff"),
        (dry, "rows.push(values);", "rows.insert(0, values);", "push_eq"),
        (dry, "rows.len() > options.max_rows", "rows.len() >= options.max_rows", "push_eq"),
        (dry, "started.elapsed() >= options.timeout", "started.elapsed() > options.timeout",
         "poll_iff"),
        (dry, 'POLL_TIMEOUT_MS: &str = "30000"', 'POLL_TIMEOUT_MS: &str = "1"', "poll_iff"),
        (dry, 'bytes_billed.or_else(|| parse_count(payload.get("totalBytesBilled")))',
         'parse_count(payload.get("totalBytesBilled")).or(bytes_billed)', "pages_step"),
        (dry, '.get("cacheHit")\n        .and_then(Value::as_bool)\n        .unwrap_or(false)',
         '.get("cacheHit").and_then(Value::as_bool).unwrap_or(true)', "finish_iff"),
    ]
    verify_mutations(lean, compiled, sources, mutations, BEHAVIOR / "PageProof.lean", PAGES)
    print(f"Result loop controls rejected {len(mutations)} translated mutations")


MASKED_EXIT = '    out.diagnostics.push("masked SQLX expression".into());\n    out\n}'


def challenge_deadline(lean, compiled):
    clock = "crates/kumosql-prover/src/deadline.rs"
    backends = "crates/kumosql-prover/src/sqlsolver.rs"
    sources = {p: (ROOT / p).read_text(encoding="utf-8") for p in (SMT, clock, backends)}
    mutations = [
        (clock, "a.min(b)", "a.max(b)", "earlier_iff"),
        (clock, "Instant::now() >= limit)", "Instant::now() > limit)", "enter_hit"),
        (clock, "HIT.set(self.previous_hit);", "HIT.set(false);", "restore"),
        (clock, "Instant::now() >= limit =>", "Instant::now() > limit =>", "expired_iff"),
        (clock, "CHECK_EVERY: u32 = 32;", "CHECK_EVERY: u32 = 31;", "tick_iff"),
        (SMT, "!crate::deadline::expired()", "crate::deadline::expired() == true", "expired_result"),
        (SMT, "result.status == SmtStatus::NotEquivalent", "result.status == SmtStatus::Proven",
         "expired_result"),
        (SMT, "result.assumptions.clear();", "result.assumptions.shrink_to_fit();", "expired_result"),
        (SMT, "result.timed_out = true;", "result.timed_out = false;", "expired_result"),
        (SMT, "!result.timed_out", "result.timed_out == true", "fallback_iff"),
    ]
    proof = BEHAVIOR / "DeadlineProof.lean"
    verify_mutations(lean, compiled, sources, mutations, proof, DEADLINE)
    for unit, old, new in [
        ("dynamic_identity", "dynamic_identity_within(l, r, opts)\n    };\n    settle_deadline(result, opts)",
         "dynamic_identity_within(l, r, opts)\n    };\n    result"),
        ("prove_with_parser", "settle_deadline(result, opts)\n}\n\n/// Only called after comparing",
         "result\n}\n\n/// Only called after comparing"),
        ("prove_queries_with_keys", "settle_deadline(prove_queries_within(l, r, opts, forms), opts)",
         "prove_queries_within(l, r, opts, forms)"),
    ]:
        verify_mutations(lean, compiled, sources, [(SMT, old, new, None)], proof, DEADLINE,
                         f"unsupported Rust in deadline {unit}")
    for unit, path, old, new in [
        ("guard use", SMT, "let _limit = crate::deadline::scope(opts.timeout);\n    let result = if",
         "let _limit = crate::deadline::scope(opts.timeout);\n    drop(_limit);\n    let result = if"),
        ("guard pattern", SMT, "let _limit = crate::deadline::scope(opts.timeout);\n    let result = if",
         "let _ = crate::deadline::scope(opts.timeout);\n    let result = if"),
        ("guards", SMT, "let _limit = crate::deadline::scope(opts.timeout);\n    let result = if",
         "let _limit = async { crate::deadline::scope(opts.timeout) };\n    let result = if"),
        ("guards", SMT, "{\n    prove_queries_with_keys(l, r, opts, &[])\n}",
         "{\n    let f = crate::deadline::scope;\n    prove_queries_with_keys(l, r, opts, &[])\n}"),
        ("producer calls", SMT, "{\n    prove_queries_with_keys(l, r, opts, &[])\n}",
         "{\n    let _ = dynamic_identity_within;\n    prove_queries_with_keys(l, r, opts, &[])\n}"),
        ("storage access", clock, "pub fn hit() -> bool {",
         "pub fn reset() {\n    HIT.set(false);\n}\n\npub fn hit() -> bool {"),
        # a producer call the syntax visitor does not enter: a macro body or a child module file
        ("producer calls", SMT, "#[derive(Default)]\nstruct ArrayUse {",
         "pub fn identity_now(l: &Query, r: &Query, opts: &SmtOptions) -> SmtEquivalenceResult {\n"
         "    vec![dynamic_identity_within(l, r, opts)].remove(0)\n}\n\n"
         "#[derive(Default)]\nstruct ArrayUse {"),
        ("producer modules", SMT, "#[derive(Default)]\nstruct ArrayUse {",
         "mod quick;\n\n#[derive(Default)]\nstruct ArrayUse {"),
        # a guard reached through a renamed import or built inside a macro
        ("scope import", SMT, MASKED_EXIT, MASKED_EXIT.replace(
            "    out\n", "    use crate::deadline as dl;\n    let held = dl::scope(opts.timeout);\n"
            "    drop(held);\n    out\n")),
        ("guard in macro", SMT, MASKED_EXIT, MASKED_EXIT.replace(
            "    out\n", "    let held = vec![crate::deadline::scope(opts.timeout)];\n"
            "    drop(held);\n    out\n")),
        # a guard built outside scope(), or copied, restores a bound of its own on drop
        ("guard constructor", clock, "/// Whether the deadline has passed (reads the clock).",
         "impl Scope {\n    /// A guard that clears every deadline when dropped.\n"
         "    pub fn detached() -> Scope {\n        Scope {\n            installed: true,\n"
         "            previous: None,\n            previous_hit: false,\n"
         "            _thread_bound: PhantomData,\n        }\n    }\n}\n\n"
         "/// Whether the deadline has passed (reads the clock)."),
        ("guard type", clock,
         "/// Keeps a deadline installed; dropping it restores the previous one.\n",
         "/// Keeps a deadline installed; dropping it restores the previous one.\n"
         "#[derive(Clone)]\n"),
        # D-4: SQLSolver and Z3 settle their result like dynamic identity
        ("prove_equivalent_with_backend", backends,
         "    };\n    crate::smt::settle_deadline(result, &opts)\n}", "    };\n    result\n}"),
        ("prove_equivalent_with_backend", backends, "timeout: Some(timeout),", "timeout: None,"),
        ("producer visibility", backends, "\nfn backend_within(", "\npub fn backend_within("),
        ("producer calls", backends,
         "// ----------------------------------------------------------------------------- backends",
         "pub fn sqlsolver_now(\n    l: &str,\n    r: &str,\n    schema: &SqlSolverSchema,\n"
         "    timeout: Duration,\n    runner: &dyn SqlSolverRunner,\n) -> SmtEquivalenceResult {\n"
         "    run_sqlsolver(l, r, schema, None, timeout, runner)\n}\n\n"
         "// ----------------------------------------------------------------------------- backends"),
    ]:
        verify_mutations(lean, compiled, sources, [(path, old, new, None)], proof, DEADLINE,
                         f"unsupported Rust in deadline {unit}")
    print(f"Deadline controls rejected {len(mutations)} translated mutations and nineteen bypasses")


def challenge_closed_syntax(lean, compiled):
    evaluator, util = (f"crates/kumosql-prover/src/{f}.rs" for f in ("eval", "util"))
    sources = {p: (ROOT / p).read_text(encoding="utf-8") for p in (AST, evaluator, util, EXPR_WALK)}
    mutations = [
        (AST, "parts.last().map(|p| p.value.clone())", "parts.first().map(|p| p.value.clone())",
         "implicit_eq"),
        (AST, "inner.implicit_name()", "inner.implicit_name().and(None)", "implicit_eq"),
        (AST, "Some(alias.value.clone())", "Some(alias.value.to_uppercase())", "output_eq"),
        (evaluator, "    s.to_lowercase()\n", "    s.to_uppercase()\n", "lower_eq"),
        (EXPR_WALK, BINARY_ARM, BINARY_LEFT_ONLY, "trace_exact"),
        (EXPR_WALK, "for e in & $($m)? spec.partition_by {",
         "for e in spec.partition_by.$iter().take(0) {", "trace_exact"),
        (util, "        f(e);", "        let _ = &f;", "trace_exact"),
        (util, "go(expr, f),", "{ let _ = expr; },", "trace_exact"),
        (util, "if is_aggregate_call(f) {", "if !is_aggregate_call(f) {", "aggregate_eq"),
        (util, "if f.over.is_some() {", "if f.over.is_none() {", "window_eq"),
        (evaluator, "let aggregated = s.group_by.is_some()", "let aggregated = s.group_by.is_none()",
         "plain_select"),
    ]
    verify_mutations(lean, compiled, sources, mutations, BEHAVIOR / "ClosedSyntaxProof.lean",
                     CLOSED_SYNTAX)
    # children the Lean trace has no slot for: the translator must refuse a source that drops one
    bypasses = [
        (EXPR_WALK, "if let Some(collate) = & $($m)? o.collate {",
         "if let Some(collate) = None::<&Expr> {", None),
        (EXPR_WALK, "std::iter::once(& $($m)? frame.start).chain(frame.end.$iter())",
         "frame.end.$iter()", None),
        (EXPR_WALK, "[expr, low, high]", "[expr, high]", None),
    ]
    verify_mutations(lean, compiled, sources, bypasses, BEHAVIOR / "ClosedSyntaxProof.lean",
                     CLOSED_SYNTAX, unsupported="unsupported Rust in Part walker")
    print(f"Closed syntax controls rejected {len(mutations)} translated mutations "
          f"and {len(bypasses)} unsupported bypasses")


def challenge_closed_layout(lean, compiled):
    path = "crates/kumosql-prover/src/eval.rs"
    sources = {path: (ROOT / path).read_text(encoding="utf-8")}
    copy = "columns: rel.columns.clone(),\n                        offset,"
    labels = ("for idx in star_indices(sources, using, None, o)? {\n"
              "                        names.push(column_name(sources, idx));")
    mutations = [
        (path, "|s| s.offset + s.columns.len()", "|s| s.columns.len()", "width_pack"),
        (path, "self.twj(t, env, width(&sources))", "self.twj(t, env, 0)", "attach_pack"),
        (path, "self.factor(&t.relation, env, offset)", "self.factor(&t.relation, env, offset + 1)",
         "attach_pack"),
        (path, copy, copy.replace("clone()", "clone().into_iter().skip(1).collect()"), "attach_pack"),
        (path, "out.push(s.offset + i);", "out.push(i);", "stars_pack"),
        (path, "s.columns[idx - s.offset]", "s.columns[idx]", "name_pack"),
        (path, labels, labels.replace("sources, idx", "sources, idx + 1"), "output_names"),
    ]
    verify_mutations(lean, compiled, sources, mutations, BEHAVIOR / "ClosedLayoutProof.lean",
                     CLOSED_LAYOUT)
    print(f"Closed layout controls rejected {len(mutations)} translated mutations")


def challenge_closed_sources(lean, compiled):
    path = "crates/kumosql-prover/src/eval.rs"
    sources = {path: (ROOT / path).read_text(encoding="utf-8")}
    mutations = [
        (path, "[i] => Ok(Some(src.offset + i)),", "[i] => Ok(Some(*i)),", "qualified_position"),
        (path, "frame.row[idx]", "frame.row[idx + 1]", "lookup_sound"),
        (path, "row.extend(b.iter().cloned());", "row.extend(b.iter().skip(1).cloned());", "cross_spec"),
    ]
    proof = BEHAVIOR / "ClosedSourcesProof.lean"
    verify_mutations(lean, compiled, sources, mutations, proof, CLOSED_SOURCES)
    bypass = [(path, "s.offset + s.columns.len())\n        .max()", "s.offset + s.columns.len())\n        .min()", None)]
    verify_mutations(lean, compiled, sources, bypass, proof, CLOSED_SOURCES,
                     "unsupported Rust in closed width")
    print(f"Closed source controls rejected {len(mutations)} translated mutations and a width bypass")


def challenge_closed_union(lean, compiled):
    closed, evaluator = (f"crates/kumosql-prover/src/{f}.rs" for f in ("closed", "eval"))
    sources = {p: (ROOT / p).read_text(encoding="utf-8") for p in (closed, evaluator)}
    mutations = [
        (closed, "q.order_by.is_empty()", "!q.order_by.is_empty()", "header_iff"),
        (closed, "!s.distinct", "s.distinct == true", "simple_iff"),
        (closed, "infer_expr(where_clause, &sources)?,\n            ClosedType::Bool | ClosedType::Null",
         "infer_expr(where_clause, &sources)?,\n            ClosedType::Bool | ClosedType::String",
         "where_iff"),
        (closed, "l.len() != r.len()", "l.len() < r.len()", "merge_iff"),
        (evaluator, "Value::Null => Ok(None),", "Value::Null => Ok(Some(true)),", "keep_iff"),
        (evaluator, "self.truth(w, &e2)? != Some(true)", "self.truth(w, &e2)? != Some(false)",
         "keep_iff"),
        (evaluator, "mode.is_some() || corresponding.is_some()",
         "mode.is_none() || corresponding.is_some()", "allowed_iff"),
        (evaluator, "columns: l.columns,", "columns: r.columns,", "combine_iff"),
        (evaluator, "rows.extend(r.rows);", "rows.extend(r.rows.into_iter().skip(1));", "combine_iff"),
    ]
    proof = BEHAVIOR / "ClosedUnionProof.lean"
    verify_mutations(lean, compiled, sources, mutations, proof, CLOSED_UNION)
    bypass = [(evaluator, "if has_float {", "if true {", None)]
    verify_mutations(lean, compiled, sources, bypass, proof, CLOSED_UNION,
                     "unsupported Rust in closed coerce_columns")
    print(f"Closed union controls rejected {len(mutations)} translated mutations and a coercion bypass")


def challenge_closed_types(lean, compiled):
    path = "crates/kumosql-prover/src/closed.rs"
    sources = {path: (ROOT / path).read_text(encoding="utf-8")}
    mutations = [
        ("&& closed_expr(right)", "&& !closed_expr(right)", "closed_binary"),
        ("x == y", "x != y", "unify_iff"),
        ("s.alias.as_deref() == Some", "s.alias.as_deref() != Some", "resolve_iff"),
        ("}\n            match hits.as_slice() {\n                [t] => Some(*t),",
         "}\n            match hits.as_slice() {\n                [t, ..] => Some(*t),", "resolve_iff"),
        ("Literal::String(_)) => Some(ClosedType::String)",
         "Literal::String(_)) => Some(ClosedType::Int64)", "infer_iff"),
        ("&& matches!(rt, ClosedType::Int64", "|| matches!(rt, ClosedType::Int64", "binary_iff"),
        ("&& matches!(rt, ClosedType::Bool", "|| matches!(rt, ClosedType::Bool", "binary_iff"),
        ("unify_type(lt, rt).map(|_| ClosedType::Bool)",
         "unify_type(lt, rt).map(|_| ClosedType::Int64)", "binary_iff"),
        ("infer_expr(expr, sources)?;\n            Some(ClosedType::Bool)",
         "infer_expr(expr, sources)?;\n            Some(ClosedType::String)", "infer_iff"),
    ]
    verify_mutations(lean, compiled, sources, [(path, *m) for m in mutations],
                     BEHAVIOR / "ClosedTypeProof.lean", CLOSED_TYPES)
    print(f"Closed typing controls rejected {len(mutations)} translated mutations")


def challenge_closed(lean, compiled):
    closed, value, eval_rs = (
        f"crates/kumosql-prover/src/{name}.rs" for name in ("closed", "value", "eval"))
    sources = {p: (ROOT / p).read_text(encoding="utf-8") for p in (closed, value, eval_rs)}
    mutations = [
        (value, 'format!("S{s:?}")', 'format!("S{s}")', "string_encoding"),
        (eval_rs, r'.join("\u{1f}")', '.join("|")', "key_encoding"),
        (eval_rs, "*out.entry(row_key(r)).or_insert(0) += 1;",
         "*out.entry(row_key(r)).or_insert(0) = 1;", "lookup_count"),
        (eval_rs, "a.columns.len() != b.columns.len()", "a.columns.len() < b.columns.len()",
         "bag_iff"),
        (closed, "ClosedType::Null => ClosedType::Int64,", "ClosedType::Null => ClosedType::String,",
         "finalized_eq"),
        (closed, "l_types != r_types", "l_types == r_types", "accepts_iff"),
        (closed, "(compare_names && a.columns", "(!compare_names && a.columns", "accepts_iff"),
        (closed, "!same_bag(&a, &b)", "same_bag(&a, &b) == true", "accepts_iff"),
    ]
    verify_mutations(lean, compiled, sources, mutations, BEHAVIOR / "ClosedProof.lean", CLOSED)
    print(f"Closed comparison controls rejected {len(mutations)} translated mutations")


def challenge_external(lean, compiled):
    sources = {name: (ROOT / name).read_text(encoding="utf-8") for name in (Z3, SQLSOLVER, AST)}
    verify_mutations(lean, compiled, sources, [
        (Z3, "if verdict_of(Check::Lazy) == Some(Verdict::Sat) {",
         "if verdict_of(Check::Lazy) == Some(Verdict::Unknown) {", "z3_verdict"),
        (Z3, "if verdict_of(Check::Errors) == Some(Verdict::Sat) {",
         "if verdict_of(Check::Errors) == None {", "z3_verdict"),
        (Z3, "Some(Verdict::Unsat) => {", "Some(Verdict::Sat) => {", "z3_verdict"),
        (Z3, "verdict_of(Check::Domain) != Some(Verdict::Sat)",
         "verdict_of(Check::Domain) == None", "vacuous_refused"),
        (Z3, "verdict_of(Check::Control) != Some(Verdict::Unsat)",
         "verdict_of(Check::Control) == None", "controls_checked"),
        (SQLSOLVER, 'if left_control == "EQ" || right_control == "EQ" {',
         'if left_control == "EQ" && right_control == "EQ" {', "sqlsolver_verdict"),
        (SQLSOLVER, 'if main == "EQ" {', 'if main != "NEQ" {', "sqlsolver_verdict"),
    ], BEHAVIOR / "ExternalProof.lean", EXTERNAL)
    for path, old, new in (
        (Z3, "let unknown_check = verdicts.iter().find(|(_, v, _)| *v == Verdict::Unknown);",
         "let unknown_check = verdicts.iter().find(|(_, v, _)| *v == Verdict::Sat);"),
        (Z3, "if !with_model && lines.len() != 2 * checks.len() {", "if false {"),
        (Z3, "checks.push(Check::Errors);", ""),
        (Z3, 'Check::Rows => "kumo:rows",', 'Check::Rows => "kumo:errors",'),
        (SQLSOLVER, "(left.clone(), control(&left)),", "(left.clone(), control(&right)),"),
        # a hand-written equality in place of the derive (Unsat == Sat proves on all-unsat runs)
        (Z3, "#[derive(Debug, Clone, PartialEq, Eq)]\nenum Verdict {",
         "#[derive(Debug, Clone)]\nenum Verdict {"),
        # a wrapper that comments the query out is read whether or not the query is
        (SQLSOLVER, 'const LIMITED_WRAPPER_PREFIX: &str = "SELECT * FROM (";',
         'const LIMITED_WRAPPER_PREFIX: &str = "SELECT 1 FROM t -- (";'),
    ):
        verify_mutations(lean, compiled, sources, [(path, old, new, None)],
                         BEHAVIOR / "ExternalProof.lean", EXTERNAL, "unsupported Rust in")
    bags = [
        (Z3, "if !matches!(join.kind, JoinKind::Inner | JoinKind::Cross) || join.natural {",
         "if !matches!(join.kind, JoinKind::Inner | JoinKind::Left) || join.natural {", "joined_plain"),
        (Z3, "|| join.natural {", "|| false {", "joined_plain"),
        (Z3, "if system_time.is_some() || sample.is_some() {", "if system_time.is_some() {",
         "source_plain"),
        (Z3, "if select.group_by.is_some() || select.having.is_some() {",
         "if select.group_by.is_some() {", "side_plain"),
        (Z3, "if select.distinct {", "if false {", "side_plain"),
        (Z3, "if select.from.is_empty() {", "if false {", "side_plain"),
        (Z3, "if l.tables != r.tables {", "if l.tables == r.tables {", "sameTables_eq"),
    ]
    verify_mutations(lean, compiled, sources, bags, BEHAVIOR / "ExternalBags.lean", EXTERNAL)
    for path, old, new in (
        (Z3, 'JoinConstraint::Using(_) => return Err("JOIN ... USING is not encoded".into()),',
         "JoinConstraint::Using(_) => {}"),
        (Z3, "tables: self.sources.iter().map(|s| s.table.clone()).collect(),",
         "tables: self.sources.iter().rev().map(|s| s.table.clone()).collect(),"),
        # the tables come from self.sources, which nothing but side and add_source may change
        (Z3, "        if let Some(existing) = self.rows.get(&(index, col.clone())) {",
         "        self.sources.reverse();\n        if let Some(existing) = self.rows.get(&(index, col.clone())) {"),
        (Z3, "let r = enc.side(right)?;", "let r = enc.side(left)?;"),
    ):
        verify_mutations(lean, compiled, sources, [(path, old, new, None)],
                         BEHAVIOR / "ExternalBags.lean", EXTERNAL, "unsupported Rust in")
    print("External backend controls rejected seven translated mutations and seven unsupported bypasses")
    print("Z3 FROM controls rejected seven translated mutations and four unsupported bypasses")


def challenge_propagate(lean, compiled):
    sources = {name: (ROOT / name).read_text(encoding="utf-8")
               for name in (CANONICAL, UTIL, AST, EXPR_WALK)}
    module = BEHAVIOR / "PropagateProof.lean"
    mutations = [
        (CANONICAL, "                    op: BinaryOperator::Eq,\n                    right,\n"
         "                } => match (int_value(left), int_value(right)) {",
         "                    op: BinaryOperator::NotEq,\n                    right,\n"
         "                } => match (int_value(left), int_value(right)) {", "fixedOf_spec"),
        (CANONICAL, "                    negated: false,\n                } => ((**expr).clone(), Expr::null()),",
         "                    negated: true,\n                } => ((**expr).clone(), Expr::null()),",
         "fixedOf_spec"),
        (CANONICAL, 'if !fact.ends_with(" holds INT64 values (declared type)") {',
         'if !fact.ends_with(" holds NUMERIC values (declared type)") {', "fixedOf_spec"),
        (CANONICAL, "            || s.qualify.is_some()\n            || !s.window.is_empty()\n"
         "            || s.select_as.is_some()\n        {\n            return;\n        }\n"
         "        let Some(w) = s.where_clause.clone() else {",
         "            || !s.window.is_empty()\n"
         "            || s.select_as.is_some()\n        {\n            return;\n        }\n"
         "        let Some(w) = s.where_clause.clone() else {", "propagate_plain"),
        (CANONICAL, "SelectItem::Expr { expr, .. } => contains_aggregate(expr) || contains_window(expr),",
         "SelectItem::Expr { expr, .. } => contains_aggregate(expr),", "propagate_plain"),
    ]
    verify_mutations(lean, compiled, sources, mutations, module, PROPAGATE)
    for path, old, new in (
        (CANONICAL, "(None, Some(v)) => ((**left).clone(), int_expr(v)),",
         "(None, Some(v)) => ((**right).clone(), int_expr(v)),"),
        # replacing inside subqueries would read a shadowing column as the constant
        (CANONICAL, "                walk_expr_mut(expr, false, &mut |x| {\n"
         "                    if let Some((_, value, fact)) = fixed.iter().find(|(c, _, _)| c == x) {",
         "                walk_expr_mut(expr, true, &mut |x| {\n"
         "                    if let Some((_, value, fact)) = fixed.iter().find(|(c, _, _)| c == x) {"),
        (CANONICAL, 'Some(t @ ("INT64" | "NUMERIC" | "BIGNUMERIC")) => {',
         'Some(t @ ("INT64" | "NUMERIC" | "BIGNUMERIC" | "FLOAT64")) => {'),
        (CANONICAL, "            None => Expr::Literal(Literal::Int(v.to_string())),",
         "            None => Expr::Literal(Literal::Int(\"0\".to_string())),"),
        (EXPR_WALK, "                    op: BinaryOperator::And,\n                    right,\n"
         "                } => {\n                    go(left, out);",
         "                    op: BinaryOperator::Or,\n                    right,\n"
         "                } => {\n                    go(left, out);"),
    ):
        verify_mutations(lean, compiled, sources, [(path, old, new, None)], module, PROPAGATE,
                         "unsupported Rust in")
    print("Constant propagation controls rejected five translated mutations and five unsupported bypasses")


def verify_mutations(lean, compiled, sources, mutations, module, output=OUTPUT,
                     unsupported="unsupported Rust in final admission"):
    proof = module.read_text(encoding="utf-8")
    for path, old, new, theorem in mutations:
        with TemporaryDirectory(prefix="kumosql-admission-") as directory:
            tmp = Path(directory)
            for name, text in sources.items():
                dest = tmp / name
                dest.parent.mkdir(parents=True, exist_ok=True)
                dest.write_bytes((mutate(text, old, new) if name == path else text).encode())
            result = translate(tmp, output)
            if theorem is None:
                if not result.returncode or unsupported not in result.stderr:
                    raise ValueError(f"unsupported bypass did not fail closed for {old}")
                continue
            if result.returncode or result.stdout == output.read_text(encoding="utf-8"):
                raise ValueError(f"mutation not translated for {old}: {result.stderr}")
            env = dict(os.environ, LEAN_PATH=os.pathsep.join((directory, str(compiled))))
            env.pop("LEAN_SRC_PATH", None)
            (tmp / output.name).write_bytes(result.stdout.encode())
            subprocess.run([lean, "-j1", "-DwarningAsError=true", "-o", output.stem + ".olean",
                            output.name], env=env, cwd=tmp, check=True, timeout=120)
            (tmp / module.name).write_bytes(proof.encode())
            rejected = subprocess.run([lean, "-j1", module.name], env=env, cwd=tmp,
                                      capture_output=True, encoding="utf-8", timeout=120)
            report = rejected.stdout + rejected.stderr
            first = re.search(re.escape(module.name) + r":(\d+):\d+: error:", report)
            line = int(first[1]) if first else 0
            declarations = re.findall(r"^theorem (\w+)", "\n".join(proof.splitlines()[:line]), re.M)
            if rejected.returncode != 1 or declarations[-1:] != [theorem]:
                raise ValueError(f"expected {theorem} to reject {old}: {report[:500]}")


if __name__ == "__main__":
    if sys.argv[1:] == ["--regenerate"]:
        for output in COMMANDS:
            output.write_bytes(generated(output).encode())
    elif not sys.argv[1:]:
        verify()
    else:
        sys.exit("use --regenerate to update the translated source")
