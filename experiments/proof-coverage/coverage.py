"""Development-only SQL/SQLX coverage ledger. See README.md for the review protocol."""
import argparse
import ast
import hashlib
import json
import re
import subprocess
import sys
from collections import Counter, defaultdict
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
VERDICTS = HERE.parent / "verdict-inventory"
sys.path.insert(0, str(VERDICTS))
sys.path.insert(0, str(HERE))
import check_inventory as verdict
import check_admission

# External test modules. Their source is still fingerprinted, as are inline
# tests. A change to a module declaration also invalidates its parent's pin.
TESTS = {
    "prover/plan/tests", "prover/plan/tests/reshape", "prover/search/lean",
    "prover/logic/lean", "prover/logic/lean/ordered", "prover/exact/lean",
    "sql/scripts/lean", "eval/functions/lean", "eval/sqlx/lean", "rewrite/rewrite/lean",
}
LOCK = HERE / "inventory.lock"
REPORT = HERE / "PROGRESS.md"
RULE_MODELS = {
    "eval.having": {"rules/HavingPush.bound_defined_iff", "rules/RuleReplay.deferred_eq"},
    "eval.date_add": {"rules/DateAdd.nested_day_ne_fused_iff", "rules/DateAdd.month_clamp_iff"},
    "eval.int64_cast": {"rules/Int64Cast.evalCast_eq", "rules/Int64Cast.prover_disagree_iff"},
}
TRANSLATED = {
    "sqlx.substitution": ({"sql/sqlx:is_table_reference", "prover/sqlx:new", "prover/sqlx:concrete",
                           "sql/sqlx:RefCall::target", "sql/sqlx:RefTarget::from_args",
                           "sql/sqlx:RefTarget::explicit_path", "sql/sqlx:literal_table_reference",
                           "eval/sqlx:table_path"},
                          {"SubstitutionProof." + name for name in (
                              "optional_eq", "object_eq", "positional_eq", "discovery_eq",
                              "external_eq", "explicit_eq", "eval_agrees", "malformed_iff",
                              "strict_eq", "literal_fields", "path_literal", "collected_keys", "decoded_read",
                              "literal_iff", "candidate_iff", "simple_iff", "splice_eq", "write_eq",
                              "loop_spec", "run_spec", "plans", "reverse_unique", "concrete_iff",
                              "collected", "prepared_iff", "planned", "reference", "registered_read")}),
    "sqlx.read_tree": ({"prover/sqlx:concrete", "sql/ast:MatchRecognize::exprs_mut",
                        "sql/ast:Align::exprs_mut"} |
                       {"sql/ast:visit_" + name + "_tables_mut" for name in (
                           "query", "order", "limit", "items", "group", "window", "pivot",
                           "unpivot", "set_expr", "twj", "factor", "function", "expr")},
                       {"ReadTreeProof." + name for name in (
                           "outer", "initial", "direct_eq", "lower_eq", "field_reads",
                           "all_reads", "multiplicity", "static_iff", "static_read", "checked_pair",
                           "admitted_alias", "binding_iff", "collision", "captured")}),
    "proof.float_walk": ({"prover/admission:query_has_no_float::<Check as Visitor>::visit_query"} |
                         {"sql/ast:" + name for name in (
                             "walk_query", "walk_order_by", "walk_pipe", "walk_set_expr",
                             "walk_select_item", "walk_select", "walk_group_by_item",
                             "walk_window_spec", "walk_table_with_joins", "walk_join",
                             "walk_table_factor", "MatchRecognize::exprs", "Align::exprs",
                             "walk_function", "walk_expr")},
                         {"FloatWalkProof." + name for name in (
                             "walk_step", "visited", "child_smaller", "reached", "hazard",
                             "clear_paths", "either_side", "pipe_split", "pipe_callbacks",
                             "query_callbacks", "clear_iff", "projection_refused",
                             "direction_refused")}),
    "proof.closed_syntax": ({"sql/ast:Expr::implicit_name", "sql/ast:SelectItem::output_name",
                             "prover/eval:lower", "prover/eval:Evaluator < '_ >::select"} |
                            {"prover/util:" + name for name in (
                                "children", "visit_shallow", "visit_shallow::go",
                                "contains_aggregate", "contains_window")},
                            {"ClosedSyntaxProof." + name for name in (
                                "implicit_eq", "output_eq", "lower_eq", "trace_exact",
                                "aggregate_eq", "window_eq", "item_exact", "root_exact",
                                "narrowing_safe", "closed_empty", "no_calls", "plain_select",
                                "item_eq", "compile_iff", "sources_iff", "syntax_iff",
                                "narrowed_slot", "collect_safe", "formatted_syntax")}),
    "proof.closed_layout": ({"prover/eval:Evaluator < '_ >::" + name for name in (
                                "from", "twj", "factor", "column_index", "column", "output_names")} |
                            {"prover/eval:width", "prover/eval:star_indices", "prover/eval:column_name"},
                            {"ClosedLayoutProof." + name for name in (
                                "width_pack", "pack_append", "attach_pack", "attach_extend",
                                "stars_pack", "name_pack", "star_names", "star_read",
                                "star_values", "matching_append", "matching_eq", "field_pack",
                                "matching_pack", "index_pack", "read_pack", "resolved_read",
                                "output_names", "render_eq", "scan_eq", "render_frame",
                                "evaluate_eq", "build_eq", "verify_eq", "verdict_iff",
                                "formatted_verdict", "endpoint_bound", "built_layout")}),
    "proof.closed_sources": ({"prover/eval:Evaluator < '_ >::" + name for name in (
                                 "from", "column_index", "column")},
                             {"ClosedSourcesProof." + name for name in (
                                 "absent", "singleton", "qualified_position", "index_sound",
                                 "lookup_sound", "cross_spec", "cross_count", "append_typed",
                                 "extend_valid")} |
                             {"ClosedDerived." + name for name in (
                                 "emit_typed", "scan_sound", "scan_typed", "project_typed",
                                 "execute_typed", "expand_valid", "check_iff",
                                 "projected_success", "verified_pair")} |
                             {"ClosedProjection.eval_with_fits"}),
    "proof.deadline": ({"prover/deadline:" + name for name in (
                           "scope", "<Scope as Drop>::drop", "expired", "tick", "hit")} |
                       {"prover/smt:" + name for name in (
                           "SmtEquivalenceResult::unknown", "SmtEquivalenceResult::proven",
                           "settle_deadline", "dynamic_identity", "prove_with_parser",
                           "prove_equivalent_smt", "prove_equivalent_smt_extended",
                           "prove_queries_with_keys", "prove_queries_for_fallback", "prove_queries")},
                       {"DeadlineProof." + name for name in (
                           "earlier_iff", "own_iff", "enter_limit", "enter_hit",
                           "restore", "expired_iff", "tick_iff", "tick_wrap",
                           "poll_limit", "poll_sticky", "poll_live", "before_mono",
                           "trace_limit", "trace_sticky", "trace_iff", "expired_result",
                           "settled_iff", "fallback_iff", "expired_no_fallback", "scope_iff",
                           "parser_iff", "outer_expired", "identity_iff", "parsed_eq",
                           "parsed_iff", "outer_rechecked", "zero_blocks", "skipped_poll")}),
    "proof.closed_union": ({"prover/closed:" + name for name in (
                               "closed_select", "closed_set_expr", "is_closed",
                               "infer_select", "infer_set_expr", "infer_query")} |
                           {"prover/eval:Evaluator < '_ >::" + name for name in (
                               "truth", "select", "set_expr")} | {"prover/eval:coerce_columns"},
                           {"ClosedUnionProof." + name for name in (
                               "header_iff", "simple_iff", "allowed_iff", "where_iff",
                               "keep_iff", "filter_iff", "schema_iff", "columns_ok",
                               "result_columns", "select_iff", "selects_typed", "merge_iff",
                               "widths", "valid_rows", "row_cons", "widen",
                               "row_widen", "combine_iff", "union_typed", "multiplicity",
                               "run_iff", "returns_typed", "verify_iff", "checked_success",
                               "projected_iff", "counts_agree")}),
    "proof.closed_types": ({"prover/closed:" + name for name in (
                               "closed_expr", "unify_type", "resolve_column", "infer_expr")},
                           {"ClosedTypeProof." + name for name in (
                               "unify_iff", "named_hits", "all_hits", "resolve_iff", "binary_iff",
                               "infer_iff", "closed_binary", "well_typed_closed")} |
                           {"ClosedProjection." + name for name in (
                               "checked_iff_value", "checked_fits", "math_fits", "logic_fits", "rel_fits",
                               "eval_fits", "derive_iff", "produces_typed", "project_iff",
                               "verify_iff", "projected_iff")}),
    "proof.closed": ({"prover/closed:" + name for name in ("prove_closed", "ClosedType::finalized", "kinds")} |
                     {"prover/eval:" + name for name in ("same_bag", "bag", "row_key")} |
                     {"prover/value:Value::" + name for name in ("is_null", "type_name", "group_key")},
                     {"ClosedProof." + name for name in (
                         "split_code", "join_unique", "string_encoding",
                         "key_encoding", "group_code", "key_unique",
                         "lookup_count", "mapEq_iff", "keyed_count",
                         "keyed_perm", "bag_iff", "finalized_eq",
                         "kinds_perm", "accepts_iff", "prove_iff",
                         "valid_iff", "recheck_iff", "checked_iff",
                         "no_forged_bag", "recheck_implies_prove", "count_bound",
                         "collision_refused")} | {"DeadlineProof.closed_success"}),
    "proof.disclosure": ({"prover/volatile:" + name for name in (
                             "order_decides", "count_inner_limits", "classify",
                             "count_inner_limits::<Limits as Visitor>::visit_query")} |
                         {"prover/smt:<ArrayUse as Visitor>::visit_expr",
                          "prover/smt:nondeterminism_with_keys"},
                         {"Disclosure." + name for name in (
                             "order_iff", "call_mem", "inner_mem", "limit_iff", "array_mem", "window_mem",
                             "array_iff", "site_iff", "tie_opt_in", "premise_iff", "project_iff", "clear_sides",
                             "labels_iff", "tie_disclosed", "refusal", "contextual_iff", "routine_iff",
                             "context_disclosed", "routine_disclosed", "dedup_twice", "direct_iff")}),
    "proof.volatility": ({"prover/volatile:" + name for name in (
                             "base_name", "classify", "scan_query", "hard_blocking", "tie_dependent")} |
                         {"prover/volatile:<Scanner < '_ > as Visitor>::visit_" + name for name in (
                             "expr", "table_factor", "query")} | {"prover/smt:nondeterminism_with_keys"},
                         {"VolatilityProof." + name for name in (
                             "per_row_iff", "prefix_disjoint", "approximate_prefix", "call_iff",
                             "hard_iff", "clear_iff", "nonwindow", "no_fresh_key", "checked", "checked_calls")}),
    "proof.identity": ({"prover/smt:" + name for name in (
                           "SmtEquivalenceResult::unknown", "dynamic_identity", "dynamic_identity_within",
                           "check_inputs", "checked_forms")} |
                       {"prover/equivalence:" + name for name in (
                           "EquivalenceResult::unknown", "EquivalenceResult::unsupported",
                           "prove_equivalent", "prove_parsed")} |
                       {"prover/sqlx:restore_assumptions", "prover/sqlx:restore_equivalence",
                        "prover/admission:assess", "prover/admission:premises"},
                       {"IdentityProof." + name for name in (
                           "dedup_mem", "dedup_empty", "output_iff", "checks_iff", "dynamic_iff",
                           "route_iff", "unregistered", "refusal", "observations", "contexts_matter",
                           "no_automatic_rewrite", "plain_registry", "checked_refusal")} | {"DeadlineProof.dynamic_success"}),
    "proof.schema": ({"prover/admission:Registry::new", "prover/schema:base_type",
                      "prover/comparison:Domain::from_base_type", "prover/schema:normalize_table_key",
                      "prover/schema:resolve_table", "prover/schema:ProverSchema::resolve_key",
                      "sql/ast:TableName::parse", "sql/ast:TableName::from_parts",
                      "sql/ast:TableName::dotted"},
                     {"SchemaProof." + name for name in (
                         "alias_table", "canonical", "floating_alias", "eligible_iff", "decimal_iff",
                         "scan_parts", "join_tail", "dotted_parts", "normalize_eq", "resolution",
                         "parent_source", "scope_text", "foreign_text", "type_rows", "column_row",
                         "table_rows", "event_iff", "lookup_iff", "declared_iff", "fact_iff",
                         "fact_event", "requires_authority", "fact_not_note", "containment_authority",
                         "sqlx_iff", "sqlx_authority")} |
                     {"SchemaCertificate.source_write", "SchemaCertificate.unique_table",
                      "SchemaCertificate.represented", "SchemaCertificate.unique_restored_table"}),
    "proof.registry": ({"prover/admission:Registry::new", "prover/schema:column_type_premise",
                        "prover/schema:not_nan_fact", "prover/schema:ScopedUniqueKey::text"},
                       {"RegistryProof." + name for name in (
                           "fixed_kinds", "schema_kinds", "independent", "distinct_labels",
                           "note_write", "written_kind", "fold_lookup", "registered",
                           "fixed_present", "note_present", "missing_label", "event_origin",
                           "type_origin", "fact_policy", "nan_registered", "guarded_projection",
                           "guarded_containment")}),
    "proof.float": ({"prover/admission:query_has_no_float", "prover/admission:expression_excludes_float",
                     "prover/admission:may_hold_float", "prover/admission:Structure::pair",
                     "prover/schema:type_excludes_nan"},
                    {"FloatGuardProof." + name for name in (
                        "any_field", "detected", "justified", "typed_event", "immediate_checks",
                        "reviewed_call", "reviewed_base", "columns", "visits", "both_sides",
                        "no_hazard", "pair_blocked", "rewrite_refused", "projection_blocked",
                        "containment_refused")}),
    "proof.predicates": ({"prover/smt:static_proof_with", "prover/util:dedup",
                          "prover/smt:align_impl"},
                         {"VerdictProof." + name for name in (
                             "aligned_iff", "aligned_slots",
                             "projection", "filter_step", "loop_success", "labels_mem", "disclosed",
                             "projection_requires_value", "fact_required")} |
                         {"VerdictBoolean.inverted", "VerdictBoolean.lowers", "VerdictBoolean.checked",
                          "VerdictRecheck.valid_pair", "VerdictRecheck.checked_query",
                          "VerdictAlignment.recover", "VerdictAlignment.run_slots",
                          "VerdictAlignment.checked_select"}),
    "containment.filter": ({"prover/containment:stronger_filter", "prover/containment:filter_stages",
                            "prover/volatile:is_aggregate_call", "prover/volatile:is_aggregate_name"},
                           {"FilterStages.item_calls", "FilterStages.all_clauses",
                            "FilterStages.count_groups", "FilterStages.window_guard",
                            "FilterStages.monotone_iff", "FilterProof.step_discloses",
                            "FilterProof.step_safe", "FilterProof.slot_result", "FilterProof.collected",
                            "FilterProof.fact_required", "FilterRecheck.checked_slot",
                            "FilterRecheck.checked_optional", "FilterRecheck.checked_pipeline"}),
    "containment.distinct": ({"prover/containment:distinct_root"},
                             {"FilterStages.placement_iff", "FilterStages.preserves_membership",
                              "FilterStages.distinct_equality"}),
    "readonly.ast": ({"sql/validation:validate_readonly_query_with_max",
                      "sql/validation:is_query_shaped", "sql/validation:visit_statement",
                      "sql/ast:<DmlDetector as Visitor>::visit_statement",
                      "sql/ast:contains_dml_or_ddl"},
                     {"ReadonlyAst." + name for name in (
                         "no_statement_edge", "no_nested_statement", "shaped_all",
                         "detectors", "front_agrees", "accepted_iff")}),
    "readonly.bounded": ({"bq/dryrun:" + name for name in (
        "run_bounded_query", "valid_label", "project_base", "bearer", "dry_run",
        "DryRunResult::from_response", "parse_count")} | {"bq/transport:HttpResponse::is_error"},
        {"BoundedProof." + name for name in (
            "count_eq", "success_iff", "nested_field", "estimate_iff", "kind_iff", "permit_iff",
            "local_iff", "plan_eq", "execute_eq", "starts_iff", "trace_shape", "posts_iff",
            "execution_iff", "over_cap_refused", "missing_fields", "page_saturation",
            "wrong_type_refused", "execution_suffix")}),
    "readonly.pages": ({"bq/dryrun:" + name for name in (
        "run_bounded_query", "Field::from_api", "cell_text")},
        {"PageProof." + name for name in (
            "cell_null", "row_width", "row_index", "schema_choice", "token_iff", "complete_iff",
            "push_eq", "overflow_stops", "fetch_ok", "map_ok", "bind_ok", "poll_iff",
            "collect_cons", "collect_one", "pages_step", "pages_iff", "finish_iff", "run_iff",
            "returned_rows", "chain_prefix", "settled_suffix", "batch_concat", "raw_correspondence")}),
    "readonly.lex": ({"bq/sql_validation:" + name for name in (
        "validate_readonly_query", "lex", "scan_string", "scan_until",
        "validate_readonly_query_with_max", "single_query", "is_word", "is_symbol")},
        {"ReadonlyLex." + name for name in (
            "single_iff", "token_iff", "scan_iff", "warehouse_iff")} |
        {"WarehouseProof." + name for name in (
            "seek_iff", "maximal_iff", "run_parts", "literal_eq", "word_eq", "action_eq",
            "grammar_fits", "width_iff", "span_fits", "partition_text", "loop_iff", "lex_iff",
            "partition_unique", "text_iff", "default_iff", "suffix_only")}),
    "sqlx.pair": ({"prover/sqlx:" + name for name in (
        "pair", "interpolated", "static_query", "bindings")},
        {"SqlxBinding.pair_iff", "SqlxBinding.static_iff", "SqlxBinding.binding_lookup",
         "SqlxTargets.exact_target", "SqlxTargets.separate_targets"}),
    "sqlx.reads": ({"prover/sqlx:new", "prover/sqlx:physical_reads", "sql/ast:bound",
                    "sql/ast:visit_query_tables_mut", "sql/ast:visit_factor_tables_mut",
                    "sql/ast:ObjectName::table_name", "sql/ast:ObjectName::dotted"},
                   {"ReadProof." + name for name in (
                       "visible_iff", "local_iff", "read_count", "dynamic_iff", "witnessed",
                       "partition", "single", "uncaptured", "checked_read", "admitted_read")}),
    "sqlx.binding": ({"prover/sqlx:bindings", "prover/sqlx:schema", "prover/admission:assess"},
                     {"SchemaBinding." + name for name in (
                         "ordered", "selected", "effective", "checked_iff", "caller_binding",
                         "caller_authority", "supplied", "provenance", "admitted_source")}),
    "sqlx.registry": ({"prover/sqlx:restore"},
                      {"SqlxBinding.restore_step", "SqlxRegistry.same_inputs",
                       "SqlxRegistry.restored", "SqlxRegistry.collision_refused",
                       "SqlxRegistry.checked_fact", "RegistrySqlx.exact_iff",
                       "RegistrySqlx.collision", "RegistrySqlx.transfer",
                       "RegistrySqlx.restored_fact", "RegistrySqlx.restored_projection"}),
    "containment.rules": ({"prover/containment:prove_contained", "prover/containment:branches"},
                          {"ContainmentSteps." + name for name in (
                              "plain_iff", "alternatives", "expansion", "branch_sound",
                              "recheck_sound", "separate_checked", "checked_use_sound")}),
    "containment.use": ({"prover/containment:implies", "prover/containment:assess_containment",
                         "prover/containment:decide_containment", "prover/admission:premises"},
                        {"ContainmentAdmission." + name for name in (
                            "covers_iff", "witness_iff", "witness_sound", "no_identity",
                            "assessment_scope", "authorization_iff", "usable_iff", "no_pair",
                            "facts_required")}),
    "proof.assess": ({"prover/admission:premise", "prover/admission:classify"},
                     {"AdmissionClassification." + name for name in (
                         "discharge_agrees", "dedup_unique", "fact_detection", "unknown_external",
                         "classified_iff", "missing_refused", "unknown_adds_refusal", "fact_needs_authority")}),
    "proof.authorize": ({"prover/admission:check_premises", "prover/admission:decide",
                         "prover/admission:Admission::refuse"},
                        {"AdmissionCorrespondence." + name for name in (
                            "step_agrees", "loop_agrees", "admission_agrees")}),
    "rewrite.gate": ({"rewrite/rewrite:trusted"}, {"AdmissionCorrespondence." + name for name in (
        "trust_agrees", "automatic_iff", "changed_iff")}),
}
CERTIFICATE_CONTROLS = {
    "cert.plan": {"independent_filter_fixture", "independent_grouped_left_fixture",
                  "rehashing_cannot_authorize_a_near_miss"},
    "cert.group": {"group_distinct_rechecks_every_field_in_both_directions"},
}


def require(ok, why):
    if not ok:
        raise ValueError(why)


def read(path):
    return path.read_text(encoding="utf-8")


def digest(text):
    return hashlib.sha256(text.encode("utf-8")).hexdigest()


def relative(path):
    return path.relative_to(ROOT).as_posix()


def source_files(root):
    files = {}
    for parent in ("crates", "bindings"):
        for path in sorted((root / parent).glob("*/src/**/*.rs")):
            name = path.relative_to(root).as_posix()
            crate = name.split("/")[1].removeprefix("kumosql-")
            module = crate + "/" + name.split("/src/", 1)[1][:-3]
            require(module not in files.values(), f"colliding module {module}")
            files[name] = module
    require(set(TESTS) <= set(files.values()), "review test-module exclusions")
    return files


def index(files, *, stderr=None):
    proc = subprocess.run(
        ["cargo", "run", "--quiet", "--locked", "--manifest-path", str(HERE / "Cargo.toml")],
        input="".join(f"{f}\n" for f in sorted(files)), cwd=ROOT, check=True,
        stdout=subprocess.PIPE, stderr=stderr, encoding="utf-8",
    )
    rows = {}
    for line in proc.stdout.splitlines():
        if line.startswith("file\t"):
            file = line.split("\t")[1]
            require(file in files and file not in rows, f"unexpected file {file}")
            rows[file] = []
            continue
        lineno, kind, visibility, symbol, tags = line.split("\t")
        rows[file].append(dict(line=int(lineno), kind=kind, visibility=visibility,
                               symbol=symbol, operations=tags.split(",") if tags else []))
    require(rows.keys() == set(files), "missing source from Rust scan")
    return rows


def verify_graph(claims):
    by_id = {c["id"]: c for c in claims}
    require(len(by_id) == len(claims), "duplicate obligation")
    done = set()

    def visit(key, stack):
        require(key in by_id, f"unresolved prerequisite {key}")
        require(key not in stack, f"cycle at {key}")
        if key not in done:
            for dep in by_id[key]["requires"]:
                visit(dep, stack | {key})
            done.add(key)

    for key in by_id:
        visit(key, set())


def model_path(module):
    roots = {"": "sql-foundations/behavior", "joins": "lean-joins", "rules": "rule-research",
             "kernel": "sql-foundations/kernel", "bigquery": "sql-foundations/bigquery"}
    prefix, _, name = module.rpartition("/")
    require(prefix in roots and not module.startswith("/") and re.fullmatch(r"\w+", name),
            f"invalid module {module}")
    return HERE.parent / roots[prefix] / (name + ".lean")


def require_theorem(key, ref):
    module, _, theorem = ref.partition(".")
    path = model_path(module)
    require(re.fullmatch(r"\w+", theorem) and path.is_file() and
            re.search(rf"^(?:theorem|lemma)\s+{re.escape(theorem)}(?=\s|:)", read(path), re.M),
            f"{key}: missing model result {ref}")


KERNEL_REGISTRY = HERE / "kernel_mutations.json"
KERNEL_HEADER = "/- Generated with --kernel {}. Do not edit: change the Rust and regenerate. -/"
# Lean features that would let a generated definition escape the theorems about it: an opaque
# or partial definition has no unfolding equations, and the attributes swap in other code at
# run time. A generated module may contain none of them.
KERNEL_ESCAPES = re.compile(r"\b(partial|unsafe|opaque|implemented_by|extern|sorry|axiom)\b")


def declaration(text, name):
    """The text of `theorem name` or `lemma name` up to the next top-level command."""
    m = re.search(rf"^(?:theorem|lemma)\s+{re.escape(name)}(?=\s|:)", text, re.M)
    if not m:
        return None
    end = re.search(r"^(?:theorem|lemma|def|abbrev|structure|inductive|instance|namespace|end|"
                    r"section|open|#print|/-)", text[m.end():], re.M)
    return text[m.start(): m.end() + end.start() if end else len(text)]


def check_implementation(key, entries, registry=KERNEL_REGISTRY, root=ROOT):
    """Validate tier 3 evidence (PLAN.md): theorems about Lean generated by `--kernel`.

    An entry names a registered kernel module, the generated definitions it relies on, the
    theorems about them and the production call sites that reach them. Regeneration (drift)
    and the mutation challenge run in check_kernel.py under check_lean.py. This check makes
    sure every claimed binding is the kind of evidence those runs actually test: the module is
    registered and generated, the definitions are real and transparent, each theorem imports
    the module, states something about a cited definition, prints its axioms and has at
    least one registered source mutation that must make it fail, and production calls the
    kernel function the evidence is about.
    """
    require(isinstance(entries, list), f"{key}: invalid implementation binding")
    if not entries:
        return
    require(registry.is_file(), f"{key}: implementation binding without a kernel registry")
    reg = json.loads(read(registry))
    modules = {m["source"]: m["output"] for m in reg.get("modules", [])}
    for entry in entries:
        require(isinstance(entry, dict) and set(entry) == {"kernel", "entry", "theorems", "production"},
                f"{key}: invalid implementation binding")
        source = entry["kernel"]
        require(source in modules, f"{key}: kernel module {source} is not registered")
        out = root / modules[source]
        require(out.is_file(), f"{key}: generated module {modules[source]} is missing")
        text = read(out)
        require(text.startswith(KERNEL_HEADER.format(source)),
                f"{key}: {modules[source]} is not generated by --kernel")
        require(not KERNEL_ESCAPES.search(text), f"{key}: {modules[source]} has an opaque definition")
        names = entry["entry"]
        require(isinstance(names, list) and names and all(isinstance(n, str) for n in names),
                f"{key}: implementation binding names no kernel definition")
        for name in names:
            require(re.search(rf"^def\s+{re.escape(name)}(?=\s|:)", text, re.M),
                    f"{key}: {name} is not a generated definition")
        theorems = entry["theorems"]
        require(isinstance(theorems, list) and theorems, f"{key}: implementation binding cites no theorem")
        mutated = {m.get("theorem") for m in reg.get("mutations", [])}
        for ref in theorems:
            module, _, theorem = ref.partition(".")
            path = model_path(module)
            require(path.is_file(), f"{key}: missing implementation theorem {ref}")
            proof = read(path)
            body = declaration(proof, theorem)
            require(body is not None, f"{key}: missing implementation theorem {ref}")
            require(re.search(rf"^import\s+{re.escape(out.stem)}\s*$", proof, re.M),
                    f"{key}: {ref} does not import {out.stem}")
            statement = body.split(":=", 1)[0]
            short = {n.rpartition(".")[2] for n in names}
            require(any(re.search(rf"\b{re.escape(n)}\b", statement) for n in short | set(names)),
                    f"{key}: {ref} states nothing about {', '.join(names)}")
            require(re.search(rf"^#print axioms\s+(?:\S+\.)?{re.escape(theorem)}\s*$", proof, re.M),
                    f"{key}: {ref} does not print its axioms")
            require(theorem in mutated, f"{key}: no registered mutation challenges {ref}")
        sites = entry["production"]
        require(isinstance(sites, list) and sites, f"{key}: no production call site")
        for site in sites:
            require(isinstance(site, dict) and set(site) == {"file", "contains"},
                    f"{key}: invalid production call site")
            require(site["file"] != source, f"{key}: the kernel module is not a production call site")
            prod = root / site["file"]
            require(prod.is_file() and read(prod).count(site["contains"]) == 1,
                    f"{key}: production anchor {site['file']} must occur exactly once")
            require(any(re.search(rf"\b{re.escape(n.rpartition('.')[2])}\s*\(", site["contains"])
                        for n in names),
                    f"{key}: production anchor does not call a cited kernel function")


def model_index(claims, vi, rules):
    modules = {relative(path): [] for path in sorted(HERE.parent.rglob("*.lean"))}
    for c in claims:
        for ref in c["model"]:
            module, theorem = ref.split(".")
            modules[relative(model_path(module))].append(dict(theorem=theorem, obligation=c["id"]))
    for key, rule in rules.items():
        for ref in rule.get("model", []):
            module, theorem = ref.split(".")
            modules[relative(model_path(module))].append(dict(theorem=theorem, rule=key))
    for route in vi["paths"]:
        for ob in route["obligations"]:
            for ref in ob["lean"].get("refs", []):
                path = (ROOT / vi["lean"]["directory"] / ref["file"]).resolve()
                modules[relative(path)].append(dict(theorem=ref["name"], obligation=ob["id"]))
    return modules


def evidence(claims):
    verify_graph(claims)
    dependencies = {c["id"]: set(c["requires"]) for c in claims}
    require(RULE_MODELS.keys() <= dependencies.keys(), "missing rule study")
    require(all("proof.deadline" in dependencies.get(k, set())
                for k in ("proof.input", "proof.closed", "proof.identity")),
            "disconnected deadline gate")
    require({"proof.volatility", "proof.identity"} <= dependencies.get("proof.disclosure", set()),
            "disconnected dynamic disclosure")
    require("proof.volatility" in dependencies.get("proof.input", set()) and
            "proof.ties" in dependencies.get("proof.volatility", set()), "disconnected volatility gate")
    require({"proof.input", "proof.registry", "sqlx.pair", "sqlx.restore"} <=
            dependencies.get("proof.identity", set()), "disconnected dynamic identity proof")
    require("sqlx.binding" in dependencies.get("proof.assess", set()) and
            {"proof.schema", "sqlx.pair", "sqlx.registry"} <= dependencies.get("sqlx.binding", set()),
            "disconnected SQLX catalog proof")
    require("sqlx.substitution" in dependencies.get("sqlx.eval", set()) and
            "sqlx.substitution" in dependencies.get("proof.assess", set()) and
            {"sqlx.pair", "sqlx.read_tree"} <= dependencies.get("sqlx.substitution", set()),
            "disconnected SQLX substitution proof")
    require("sqlx.read_tree" in dependencies.get("proof.assess", set()) and
            "sqlx.reads" in dependencies.get("sqlx.read_tree", set()),
            "disconnected SQLX traversal proof")
    require("sqlx.reads" in dependencies.get("proof.assess", set()) and
            "sqlx.binding" in dependencies.get("sqlx.reads", set()),
            "disconnected SQLX read proof")
    require("readonly.lex" in dependencies.get("readonly.bounded", set()),
            "disconnected warehouse text gate")
    require("proof.float_walk" in dependencies.get("proof.assess", set()) and
            {"proof.float", "proof.registry"} <= dependencies.get("proof.float_walk", set()),
            "disconnected float traversal proof")
    require("proof.closed_syntax" in dependencies.get("proof.closed", set()) and
            {"proof.closed_layout", "containment.filter"} <= dependencies.get("proof.closed_syntax", set()),
            "disconnected closed syntax proof")
    require("proof.closed_layout" in dependencies.get("proof.closed", set()) and
            "proof.closed_sources" in dependencies.get("proof.closed_layout", set()),
            "disconnected closed layout proof")
    require("proof.closed_sources" in dependencies.get("proof.closed", set()) and
            "proof.closed_union" in dependencies.get("proof.closed_sources", set()),
            "disconnected closed sources proof")
    require("proof.closed_union" in dependencies.get("proof.closed", set()) and
            "proof.closed_types" in dependencies.get("proof.closed_union", set()),
            "disconnected closed union proof")
    require("proof.closed_types" in dependencies.get("proof.closed", set()) and
            "proof.input" in dependencies.get("proof.closed_types", set()),
            "disconnected closed expression typing")
    require("proof.input" in dependencies.get("proof.closed", set()),
            "disconnected closed input gate")
    require("readonly.bounded" in dependencies.get("readonly.pages", set()),
            "disconnected execution authorization")
    reviewed = set()
    require(TRANSLATED.keys() <= {c["id"] for c in claims}, "missing translation obligation")
    require(CERTIFICATE_CONTROLS.keys() <= {c["id"] for c in claims},
            "missing certificate obligations")
    # Evidence links describe scope. The Lean job compiles the modules and runs
    # the replay. Neither a valid name nor a passing sample discharges a route.
    runner = ast.parse(read(HERE.parent / "check_lean.py"))
    stages = {n.name for n in runner.body if isinstance(n, ast.FunctionDef)}
    check = next(n for n in runner.body if isinstance(n, ast.FunctionDef) and n.name == "check")
    called = {n.func.id for n in ast.walk(check) if isinstance(n, ast.Call)
              and isinstance(n.func, ast.Name) and n.args and isinstance(n.args[0], ast.Name)
              and n.args[0].id == "tmp"}
    recorded = {stage for c in claims for stage in c["replay"]}
    require(not ((stages & called) - recorded),
            f"unmapped replay stages: {sorted((stages & called) - recorded)}")
    tests = read(ROOT / "crates/kumosql-prover/tests/certificate.rs")
    sources = {HERE.parent / "check_lean.py", ROOT / "crates/kumosql-prover/tests/certificate.rs",
               *HERE.joinpath("src").rglob("*.rs"), HERE / "check_admission.py",
               ROOT / "crates/kumosql-prover/tests/sqlx_inputs.rs",
               ROOT / "crates/kumosql-eval/tests/sqlx.rs",
               ROOT / "crates/kumosql-prover/tests/lean_rule_boundaries.rs",
               ROOT / "crates/kumosql-prover/tests/containment_admission.rs",
               ROOT / "crates/kumosql-prover/tests/closed_bags.rs",
               ROOT / "crates/kumosql-prover/tests/dynamic_identity.rs",
               ROOT / "crates/kumosql-prover/tests/volatile_identity.rs"}
    for c in claims:
        key = c["id"]
        # Coverage gate: every focused obligation cites at least one checked model theorem.
        require(c["model"], f"{key}: no Lean model theorem")
        fields = {"id", "rule", "entry", "requires", "trust", "model", "replay",
                  "certificate", "implementation"}
        if "reviewed_dispatch" in c:
            fields.add("reviewed_dispatch")
            sites = c["reviewed_dispatch"]
            require(isinstance(sites, list) and sites and all(isinstance(s, str) for s in sites)
                    and len(set(sites)) == len(sites) and set(sites) <= set(c["entry"])
                    and reviewed.isdisjoint(sites), f"{key}: invalid operation scope")
            reviewed.update(sites)
        if key == "proof.closed_sources":
            require({"prover/eval:width", "prover/eval:star_indices",
                     "prover/eval:Evaluator < '_ >::twj", "prover/eval:Evaluator < '_ >::factor"}
                    <= set(c["entry"]), "missing source layout prerequisites")
        if key in TRANSLATED:
            fields.add("translated")
            entries, proofs = TRANSLATED[key]
            require(set(c.get("translated", [])) == entries <= set(c["entry"]) and
                    proofs <= set(c["model"]),
                    f"{key}: incomplete translation links")
        require(set(c) == fields, f"{key}: unknown or missing fields")
        require(c["rule"].strip() and c["trust"].strip() and c["entry"], f"{key}: empty scope")
        for field in ("entry", "model", "replay", "certificate", "requires"):
            require(isinstance(c[field], list) and all(isinstance(s, str) and s for s in c[field])
                    and len(set(c[field])) == len(c[field]), f"{key}: invalid {field}")
        check_implementation(key, c["implementation"])
        for ref in c["model"]:
            require_theorem(key, ref)
        for stage in c["replay"]:
            require(stage in stages & called, f"{key}: disconnected replay {stage}")
        require(("schema_registry" in c["replay"]) == (key == "proof.schema"),
                f"{key}: schema replay misassigned")
        require(("rule_boundaries" in c["replay"]) == (key in RULE_MODELS),
                f"{key}: rule boundary replay misassigned")
        if key in RULE_MODELS:
            require(RULE_MODELS[key] <= set(c["model"]), f"{key}: missing rule model")
        require(("deadlines" in c["replay"]) == (key == "proof.deadline"),
                "deadline replay misassigned")
        require(("float_walk" in c["replay"]) == (key == "proof.float_walk"),
                "float traversal replay misassigned")
        require(("closed_syntax" in c["replay"]) == (key == "proof.closed_syntax"),
                "closed syntax replay misassigned")
        require(("closed_layout" in c["replay"]) == (key == "proof.closed_layout"),
                "closed layout replay misassigned")
        require(("closed_sources" in c["replay"]) == (key == "proof.closed_sources"),
                "closed sources replay misassigned")
        require(("closed_unions" in c["replay"]) == (key == "proof.closed_union"),
                "closed union replay misassigned")
        require(("closed_projections" in c["replay"]) == (key == "proof.closed_types"),
                "projection replay misassigned")
        require(("closed_bags" in c["replay"]) == (key == "proof.closed"),
                "closed replay misassigned")
        require(("query_pages" in c["replay"]) == (key == "readonly.pages"),
                "page replay misassigned")
        require(("bounded_posts" in c["replay"]) == (key == "readonly.bounded"),
                "bounded replay misassigned")
        require(("warehouse_text" in c["replay"]) == (key == "readonly.lex"),
                "warehouse replay misassigned")
        require(("dynamic_disclosure" in c["replay"]) == (key == "proof.disclosure"),
                "dynamic replay misassigned")
        require(("targets" in c["replay"]) == (key == "sqlx.eval"),
                "SQLX target replay misassigned")
        require(("substitution" in c["replay"]) == (key == "sqlx.substitution"),
                "SQLX substitution replay misassigned")
        require(("read_tree" in c["replay"]) == (key == "sqlx.read_tree"),
                "SQLX traversal replay misassigned")
        require(("physical_reads" in c["replay"]) == (key == "sqlx.reads"),
                f"{key}: physical read replay misassigned")
        require(set(c["certificate"]) == CERTIFICATE_CONTROLS.get(key, set()),
                f"{key}: certificate controls changed")
        for test in c["certificate"]:
            require(re.search(rf"^#\[test\]\s+fn {re.escape(test)}\(", tests, re.M),
                    f"{key}: missing certificate control {test}")
    require(reviewed == json.loads(read(HERE / "operations.json")).keys(),
            "reviewed dispatch sites changed")
    return sources


def audited_rules(paths, links, claims):
    refs = defaultdict(set)
    routes = defaultdict(set)
    for p in paths:
        for rule in p.get("audit_refs", []):
            routes[rule].add(p["id"])
        for ob in p["obligations"]:
            for rule in ob.get("audit_refs", []):
                refs[rule].add(ob["id"])
    rules = {}
    for row in read(ROOT / "docs/prover-rule-audit.md").splitlines():
        if not re.match(r"^\| [A-Z]+-", row):
            continue
        fields = [x.strip() for x in row.split("|")]
        key = fields[1].split()[0]
        require(key not in rules, f"duplicate rule {key}")
        rules[key] = dict(category="rule" if key.startswith("R-") else "historical",
                          description=fields[3] if key.startswith(("F-", "C-", "I-")) else fields[2],
                          verdict_obligations=sorted(refs[key]), verdict_routes=sorted(routes[key]),
                          source_row=row, implementation=[], status="open")
    require(rules and rules.keys() == links.keys(),
            f"semantic rule mappings changed: {sorted(rules.keys() ^ links.keys())}")
    require((refs.keys() | routes.keys()) <= rules.keys(), "unknown rule in verdict ledger")
    for key, link in links.items():
        semantic = key.startswith("R-")
        require(set(link) == {"entry", "obligation"} | ({"model"} if semantic else set()) and
                link["entry"] and link["obligation"] in claims, f"{key}: invalid semantic rule mapping")
        if semantic:
            # A semantic rule needs its own Lean theorems: one that states the
            # rule's transformation or check, plus negative controls.
            model = link["model"]
            require(isinstance(model, list) and model, f"{key}: no Lean rule theorem")
            require(all(isinstance(r, str) for r in model) and len(set(model)) == len(model),
                    f"{key}: invalid rule model")
            for ref in model:
                require_theorem(key, ref)
        rules[key].update(link)
    return rules


def rewrite_registry():
    """Recover two ordered lists hidden inside vec! rather than ignoring macro bodies."""
    directory = ROOT / "crates/kumosql-rewrite/src"
    registry = {}
    for file, marker, pattern in [
        ("engine", "pub fn builtin()", r"Arc::new\(crate::(\w+)::(\w+Rule)(?:::default\(\))?\),"),
        ("query_optimizer", "pub fn rules()", r'\("(\w+)", (rule_\w+)(?: as OptimizerRule)?\),'),
    ]:
        source = read(directory / (file + ".rs"))
        body = source.split(marker, 1)[1].split("vec![", 1)[1].split("]", 1)[0]
        for line in body.strip().splitlines():
            match = re.fullmatch(pattern, line.strip())
            require(match, f"review rewrite registry in {file}")
            name, symbol = match.groups()
            if file == "engine":
                method = "apply" if symbol in ("LiftSubqueriesRule", "FormatSqlRule") else "rewrite_statement"
                entry = f"rewrite/{name}:<{symbol} as RewriteRule>::{method}"
                name = symbol
            else:
                entry = "rewrite/query_optimizer:" + symbol
            key = file + "/" + name
            require(key not in registry, f"duplicate rewrite rule {key}")
            registry[key] = dict(entry=entry, obligation="rewrite.rules", status="open")
    return registry


def pin(source, records):
    # Include complete text, even for behavior outside syn's item traversal.
    return f"{digest(source)} {digest(json.dumps(records, sort_keys=True))} {len(records):5d}"


def operation_rules(functions, links):
    seen = set()
    for name, claims in links.items():
        require(len(functions.get(name, [])) == 1, f"ambiguous or missing operation site {name}")
        item = functions[name][0]
        require(id(item) not in seen, f"duplicate operation site {name}")
        seen.add(id(item))
        require(item.get("obligations") and claims and all(s.strip() for s in claims.values()),
                f"unscoped operation {name}")
        require(set(item["operations"]) == claims.keys(), f"operation set changed at {name}")
        item["operation_rules"] = claims


def inventory():
    check_admission.verify()
    data = json.loads(read(HERE / "obligations.json"))
    claims, families = data["obligations"], data["families"]
    evidence_sources = evidence(claims)
    ids = {c["id"] for c in claims}
    vi = verdict.load(VERDICTS / "inventory.json")
    problems, stats = verdict.check(ROOT, vi)
    require(not problems, "\n".join(problems))
    routes = data["verdict_routes"]
    require(routes.get("VP-02") == "proof.closed", "closed route misassigned")
    require(routes.get("VP-01") == "proof.identity", "dynamic identity route misassigned")
    require(routes.keys() == {p["id"] for p in vi["paths"]} and set(routes.values()) <= ids,
            "incomplete verdict route mapping")
    files = source_files(ROOT)
    rows = index(files)
    functions = defaultdict(list)
    pins = {}
    totals = defaultdict(Counter)
    for file, items in rows.items():
        module = files[file]
        pins[file] = pin(read(ROOT / file), items)
        if module in TESTS:
            continue
        family = module.split("/")[0]
        require(family in families, f"new production family {family}")
        require(families[family].strip(), f"missing family obligation {family}")
        counts = totals[family]
        counts["files"] += 1
        for item in items:
            counts[item["kind"]] += 1
            if item["kind"] == "fn":
                name = item["symbol"].split("::")[-1]
                functions[f"{module}:{name}"].append(item)
                if item["symbol"] != name:
                    functions[f"{module}:{item['symbol']}"].append(item)
                else:
                    # Disambiguate a module-level function from a method with the same name.
                    functions[f"{module}:self::{name}"].append(item)
                counts["pub"] += int(item["visibility"] == "pub")
                counts["dispatch"] += len(item["operations"])
    require(totals.keys() == families.keys(), "family list changed")

    def attach(name, key, kind="obligations"):
        require(len(functions[name]) == 1, f"{key}: missing or ambiguous entry {name}")
        attached = functions[name][0].setdefault(kind, [])
        if key not in attached:
            attached.append(key)

    for claim in claims:
        for name in claim["entry"]:
            attach(name, claim["id"])
    for route in vi["route_functions"]:
        if route["item"].startswith("fn "):
            name = "prover/" + route["file"][:-3] + ":" + route["item"][3:]
            for pid in route["paths"]:
                attach(name, pid, "verdict_routes")
                attach(name, routes[pid])
    rules = audited_rules(vi["paths"], json.loads(read(HERE / "rules.json")), ids)
    models = model_index(claims, vi, rules)
    for key, rule in rules.items():
        for name in rule["entry"]:
            attach(name, key, "rules")
            attach(name, rule["obligation"])
    registry = rewrite_registry()
    for key, rule in registry.items():
        attach(rule["entry"], key, "rewrites")
        attach(rule["entry"], rule["obligation"])
    operation_rules(functions, json.loads(read(HERE / "operations.json")))
    for source in models:
        pins[source] = digest(read(ROOT / source))
    for path in (*evidence_sources, ROOT / "docs/prover-rule-audit.md", VERDICTS / "inventory.json",
                 HERE / "obligations.json", HERE / "rules.json", HERE / "operations.json", ROOT / "Cargo.toml",
                 ROOT / "Cargo.lock", *ROOT.glob("crates/*/Cargo.toml"),
                 *ROOT.glob("bindings/*/Cargo.toml"), *ROOT.glob("bindings/*/Cargo.lock")):
        pins[relative(path)] = digest(read(path))
    # Full module pins cover test-only files too. Do not give them entry credit.
    for file in list(rows):
        if files[file] in TESTS:
            del rows[file]
            continue
        occurrence = Counter()
        for item in rows[file]:
            item["family"] = files[file].split("/")[0]
            key = f"{files[file]}:{item['kind']}:{item['symbol']}"
            occurrence[key] += 1
            item["id"] = key + "#" + str(occurrence[key])
            item["status"] = "open"
            ops = item.pop("operation_rules", {})
            totals[item["family"]]["mapped"] += len(ops)
            item["operations"] = [dict(label=tag, status="open", rule=ops.get(tag))
                                  for tag in item["operations"]]
            if item.get("obligations"):
                totals[item["family"]]["focused"] += 1
    lock = "".join(f"{pins[f]}  {f}\n" for f in sorted(pins))
    report = progress(totals, claims, stats, rules, registry, families, models)
    return lock, report, dict(families=families, sites=rows, obligations=claims, rules=rules, models=models,
                              verdicts=vi, verdict_routes=routes, rewrites=registry,
                              excluded_modules=sorted(TESTS))


def progress(totals, claims, stats, rules, registry, families, models):
    overall = sum(totals.values(), Counter())
    semantic = [r for r in rules.values() if r["category"] == "rule"]
    levels = stats["lean_own_obligation_level"]
    require(all(c["model"] for c in claims) and not levels.get("absent"), "incomplete Lean model coverage")
    proved = sum(bool(c["implementation"]) for c in claims)
    lines = [
        "# SQL and SQLX proof progress", "",
        f"Generated by [coverage.py](coverage.py). {proved} of {len(claims)} focused obligations "
        "have an implementation proof (tier 3 in [PLAN.md](PLAN.md)).",
        "Counts below describe syntax sites and evidence, never verified fractions of production behavior.",
        "",
        f"The scan found {overall['fn']:,} function sites in {overall['files']} source files, "
        f"including {overall['pub']:,} with explicit public visibility. It also records "
        f"{overall['variant']:,} enum variants, {overall['use']} public use declarations and "
        f"{overall['macro']} opaque item macros. Visibility does not imply reachability.",
        "",
        f"The [verdict ledger](../verdict-inventory/inventory.json) tracks {stats['paths']} routes, "
        f"{stats['own_obligations']} direct obligations and {stats['public_success_producers']} "
        f"success producers. {stats['lean_own_obligation_level'].get('partial', 0)} obligations "
        "have partial model references. Exact means a source projection (tier 2), not an "
        "implementation proof.",
        f"The [rule audit](../../docs/prover-rule-audit.md) contributes {len(semantic)} semantic rules "
        f"and {len(rules) - len(semantic)} historical review items. "
        "Each has a Rust entry and an open obligation. "
        f"{sum(bool(r['verdict_obligations']) for r in semantic)} rules also link directly to a verdict obligation.",
        f"The rewrite registries contribute {len(registry)} transformations with open obligations.",
        "",
        f"Lean model coverage: {sum(bool(c['model']) for c in claims)}/{len(claims)} focused obligations "
        f"cite a model theorem. Verdict obligations: {levels.get('exact', 0)} exact, "
        f"{levels.get('partial', 0)} partial, {levels.get('absent', 0)} absent. "
        "A model theorem is not an implementation proof. Implementation proofs: "
        f"{proved}/{len(claims)} focused obligations.",
        f"Rules with Lean theorems: {sum(bool(r.get('model')) for r in semantic)}/{len(semantic)} "
        "semantic rules cite theorems that state the rule, with negative controls for dropped "
        "conditions. Historical review items need none.",
        "",
        f"Of {len(models)} Lean source files, {sum(not refs for refs in models.values())} have no "
        "direct theorem link in either ledger. Some are supporting modules. Inspect the exported "
        "models index before adding a new proof.",
        f"Of {overall['fn']:,} functions, {overall['focused']} have individual links and "
        f"{overall['fn'] - overall['focused']:,} have only a family obligation. "
        f"Of {overall['dispatch']:,} dispatch labels, {overall['mapped']} have "
        "[specific open rules](operations.json). The rest still need operation-level review.",
        "",
        "## Next priorities", "",
        "1. Verify premise completeness and structural discharges from successful proof producers. "
        "Extend the [projected FLOAT64 traversal](TRANSLATION.md#from-projected-query-trees-to-admission) to complete physical reads, schema resolution and SQL coercions. "
        "Extend the [predicate recheck](TRANSLATION.md) to nested slot alignment, shallow call traversal, "
        "typed comparisons and general predicate implications.",
        "2. Derive the [SQLX read trace](TRANSLATION.md#physical-reads) from parsed text. "
        "Verify mask construction, projection from parser nodes, JS argument decoding, self config, edit boundaries "
        "and restoration beyond the static assessment path.",
        "3. Derive strict parser results and visitor traces for AST validation. Verify UTF-8 "
        "byte scanning, URL and JSON correspondence, cell rendering and the termination "
        "assumptions for [query results](TRANSLATION.md#bounded-query-results).",
        "4. Expand evaluator and parser review by operation, including failure behavior.",
        "",
        "## Remaining work by family", "",
        "Each site inherits its family obligation. Focused sites also link to more specific review items. "
        "Every other function needs individual semantic review. Dispatch counts include syntactic candidates.",
        "",
        "| Family | Files | Functions | Public | Dispatch labels | Labels with open rules | Focused functions | Awaiting individual review |",
        "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |",
    ]
    for family, t in sorted(totals.items()):
        lines.append(f"| {family} | {t['files']} | {t['fn']} | {t['pub']} | {t['dispatch']} | {t['mapped']} "
                     f"| {t['focused']} | {t['fn'] - t['focused']} |")
    lines.extend(["", "## Obligations inherited by every site and dispatch label", ""])
    for family in sorted(families):
        lines.append(f"- **{family}** {families[family]}")
    lines.extend(["", "## Open obligations and trust boundaries", "",
                  "Model results are universal only within the stated models. Replay is finite. "
                  "Certificate controls refer to independent rechecking of individual claims. "
                  "Translated entries have a checked Lean projection with a trusted translator. "
                  "No compiled Rust correspondence is claimed. "
                  "See [obligations.json](obligations.json) for Rust entry points and prerequisite edges.", ""])
    lines.extend(["## Semantic rule models", "",
                  "Each semantic rule of the [rule audit](../../docs/prover-rule-audit.md) and the Lean "
                  "theorems that model it. The models are trusted translations of the Rust rule.", "",
                  "| Rule | Obligation | Model theorems |", "| --- | --- | --- |"])
    for key, r in rules.items():
        if r["category"] == "rule":
            lines.append(f"| {key} | {r['obligation']} | " +
                         ", ".join(f"\x60{x}\x60" for x in r.get("model", [])) + " |")
    lines.extend(["", "## Obligation details", ""])
    for c in claims:
        lines.extend([f"### {c['id']}", "", c["rule"], "", c["trust"], ""])
        for key, label in [("reviewed_dispatch", "Open operation rules"),
                           ("translated", "Source projection"), ("model", "Model theorems"),
                           ("replay", "Finite replay"),
                           ("certificate", "Certificate controls"), ("requires", "Open prerequisites")]:
            if c.get(key):
                lines.append(f"- **{label}** " + ", ".join(f"\x60{x}\x60" for x in c[key]))
        if lines[-1]:
            lines.append("")
    return "\n".join(lines).rstrip() + "\n"


def compare(expected, actual):
    old = {s.rsplit("  ", 1)[1]: s for s in expected.splitlines()}
    new = {s.rsplit("  ", 1)[1]: s for s in actual.splitlines()}
    changed = [f for f in sorted(old.keys() | new.keys()) if old.get(f) != new.get(f)]
    require(expected == actual, "Review coverage drift in " + ", ".join(changed))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--refresh", action="store_true", help="update reviewed pins and progress")
    parser.add_argument("--export", type=Path, help="write the expanded JSON inventory")
    args = parser.parse_args()
    lock, report, data = inventory()
    if args.refresh:
        LOCK.write_bytes(lock.encode())
        REPORT.write_bytes(report.encode())
    else:
        compare(read(LOCK), lock)
        require(read(REPORT) == report, "stale proof progress report")
    if args.export:
        with args.export.open("x", encoding="utf-8") as out:
            json.dump(data, out, indent=2)
    print(report.splitlines()[5])


if __name__ == "__main__":
    try:
        main()
    except (ValueError, OSError, subprocess.CalledProcessError) as err:
        sys.exit(str(err))
