"""Exercise source drift and invalid evidence without writing to tracked files."""
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
import coverage as ledger


class Controls(unittest.TestCase):
    def setUp(self):
        data = json.loads(ledger.read(ledger.HERE / "obligations.json"))
        self.claims = data["obligations"]
        self.by_id = {c["id"]: c for c in self.claims}

    def test_positive(self):
        ledger.evidence(self.claims)
        rules = ledger.rewrite_registry()
        self.assertIn("engine/FormatSqlRule", rules)
        self.assertIn("query_optimizer/merge_filter", rules)

    def test_model_definition_is_not_theorem(self):
        self.by_id["readonly.ast"]["model"].append("Front.allow")
        with self.assertRaisesRegex(ValueError, "missing model"):
            ledger.evidence(self.claims)

    def test_every_obligation_cites_a_model(self):
        self.assertTrue(all(c["model"] for c in self.claims))
        self.by_id["readonly.ast"]["model"].clear()
        with self.assertRaisesRegex(ValueError, "readonly.ast: no Lean model theorem"):
            ledger.evidence(self.claims)

    def test_misspelled_model_theorem_fails(self):
        self.by_id["proof.closed"]["model"].append("ClosedProof.no_such_theorem")
        with self.assertRaisesRegex(ValueError, "missing model result"):
            ledger.evidence(self.claims)

    def test_progress_refuses_incomplete_coverage(self):
        stats = dict(lean_own_obligation_level={"partial": 39, "absent": 1})
        with self.assertRaisesRegex(ValueError, "incomplete Lean model coverage"):
            ledger.progress({}, self.claims, stats, {}, {}, {}, {})

    def test_rule_model_paths_are_confined(self):
        self.assertEqual(ledger.model_path("rules/FilterAggregate"),
                         ledger.HERE.parent / "rule-research/FilterAggregate.lean")
        for module in ("/FilterAggregate", "rules/../FilterAggregate", "other/Module", "rules/"):
            with self.assertRaisesRegex(ValueError, "invalid module"):
                ledger.model_path(module)

    def test_rule_replay_links_each_study(self):
        for key in ("eval.having", "eval.date_add", "eval.int64_cast"):
            stages = self.by_id[key]["replay"]
            stages.remove("rule_boundaries")
            with self.assertRaisesRegex(ValueError, "rule boundary replay misassigned"):
                ledger.evidence(self.claims)
            stages.append("rule_boundaries")

    def test_rule_replay_cannot_replace_a_model(self):
        for key, theorem in [
            ("eval.having", "rules/RuleReplay.deferred_eq"),
            ("eval.date_add", "rules/DateAdd.month_clamp_iff"),
            ("eval.int64_cast", "rules/Int64Cast.prover_disagree_iff"),
        ]:
            models = self.by_id[key]["model"]
            models.remove(theorem)
            with self.assertRaisesRegex(ValueError, "missing rule model"):
                ledger.evidence(self.claims)
            models.append(theorem)

    def test_dynamic_and_closed_routes_require_deadline(self):
        for key in ("proof.identity", "proof.input", "proof.closed"):
            deps = self.by_id[key]["requires"]
            deps.remove("proof.deadline")
            with self.assertRaisesRegex(ValueError, "disconnected deadline gate"):
                ledger.evidence(self.claims)
            deps.append("proof.deadline")

    def test_deadline_requires_clock_and_settlement_composition(self):
        for key, kind, item in [
            ("proof.deadline", "translated", "prover/deadline:expired"),
            ("proof.deadline", "translated", "prover/smt:settle_deadline"),
            ("proof.deadline", "model", "DeadlineProof.trace_iff"),
            ("proof.closed", "model", "DeadlineProof.closed_success"),
            ("proof.identity", "model", "DeadlineProof.dynamic_success"),
        ]:
            entries = self.by_id[key][kind]
            entries.remove(item)
            with self.assertRaisesRegex(ValueError, "incomplete translation links"):
                ledger.evidence(self.claims)
            entries.append(item)

    def test_deadline_replay_requires_its_own_link(self):
        self.by_id["proof.deadline"]["replay"].remove("deadlines")
        self.by_id["proof.input"]["replay"].append("deadlines")
        with self.assertRaisesRegex(ValueError, "deadline replay misassigned"):
            ledger.evidence(self.claims)

    def test_float_traversal_requires_ast_and_authorization(self):
        claim = self.by_id["proof.float_walk"]
        for key, item, reason in [
                ("requires", "proof.float", "disconnected float traversal proof"),
                ("requires", "proof.registry", "disconnected float traversal proof"),
                ("translated", "sql/ast:walk_table_factor", "incomplete translation links"),
                ("translated", "sql/ast:MatchRecognize::exprs", "incomplete translation links"),
                ("model", "FloatWalkProof.query_callbacks", "incomplete translation links"),
                ("model", "FloatWalkProof.clear_iff", "incomplete translation links"),
                ("model", "FloatWalkProof.projection_refused", "incomplete translation links"),
                ("model", "FloatWalkProof.direction_refused", "incomplete translation links")]:
            claim[key].remove(item)
            with self.assertRaisesRegex(ValueError, reason):
                ledger.evidence(self.claims)
            claim[key].append(item)

    def test_float_traversal_replay_link(self):
        self.by_id["proof.float_walk"]["replay"].remove("float_walk")
        self.by_id["proof.float"]["replay"].append("float_walk")
        with self.assertRaisesRegex(ValueError, "float traversal replay misassigned"):
            ledger.evidence(self.claims)

    def test_closed_syntax_requires_labels_calls_and_filter_composition(self):
        claim = self.by_id["proof.closed_syntax"]
        for key, item, reason in [
                ("requires", "proof.closed_layout", "disconnected closed syntax proof"),
                ("requires", "containment.filter", "disconnected closed syntax proof"),
                ("translated", "sql/ast:Expr::implicit_name", "incomplete translation links"),
                ("translated", "prover/util:visit_shallow::go", "incomplete translation links"),
                ("model", "ClosedSyntaxProof.plain_select", "incomplete translation links"),
                ("model", "ClosedSyntaxProof.collect_safe", "incomplete translation links"),
                ("model", "ClosedSyntaxProof.syntax_iff", "incomplete translation links")]:
            claim[key].remove(item)
            with self.assertRaisesRegex(ValueError, reason):
                ledger.evidence(self.claims)
            claim[key].append(item)

    def test_closed_syntax_replay_requires_its_own_link(self):
        self.by_id["proof.closed_syntax"]["replay"].remove("closed_syntax")
        self.by_id["proof.closed_layout"]["replay"].append("closed_syntax")
        with self.assertRaisesRegex(ValueError, "closed syntax replay misassigned"):
            ledger.evidence(self.claims)

    def test_closed_layout_requires_sources_and_expansion(self):
        claim = self.by_id["proof.closed_layout"]
        for key, item, reason in [
                ("requires", "proof.closed_sources", "disconnected closed layout proof"),
                ("translated", "prover/eval:width", "incomplete translation links"),
                ("translated", "prover/eval:Evaluator < '_ >::output_names", "incomplete translation links"),
                ("model", "ClosedLayoutProof.built_layout", "incomplete translation links"),
                ("model", "ClosedLayoutProof.evaluate_eq", "incomplete translation links"),
                ("model", "ClosedLayoutProof.verdict_iff", "incomplete translation links")]:
            claim[key].remove(item)
            with self.assertRaisesRegex(ValueError, reason):
                ledger.evidence(self.claims)
            claim[key].append(item)

    def test_closed_layout_replay_requires_its_own_link(self):
        self.by_id["proof.closed_layout"]["replay"].remove("closed_layout")
        self.by_id["proof.closed_sources"]["replay"].append("closed_layout")
        with self.assertRaisesRegex(ValueError, "closed layout replay misassigned"):
            ledger.evidence(self.claims)

    def test_closed_sources_require_union_and_binding(self):
        claim = self.by_id["proof.closed_sources"]
        for key, item, reason in [
                ("entry", "prover/eval:width", "missing source layout prerequisites"),
                ("requires", "proof.closed_union", "disconnected closed sources proof"),
                ("translated", "prover/eval:Evaluator < '_ >::column_index", "incomplete translation links"),
                ("model", "ClosedSourcesProof.lookup_sound", "incomplete translation links"),
                ("model", "ClosedDerived.verified_pair", "incomplete translation links")]:
            claim[key].remove(item)
            with self.assertRaisesRegex(ValueError, reason):
                ledger.evidence(self.claims)
            claim[key].append(item)

    def test_closed_sources_need_dedicated_replay(self):
        self.by_id["proof.closed_sources"]["replay"].remove("closed_sources")
        self.by_id["proof.closed_union"]["replay"].append("closed_sources")
        with self.assertRaisesRegex(ValueError, "closed sources replay misassigned"):
            ledger.evidence(self.claims)

    def test_closed_requires_union_inference_and_projection(self):
        for key, dependency in [("proof.closed", "proof.closed_union"),
                                ("proof.closed_union", "proof.closed_types")]:
            deps = self.by_id[key]["requires"]
            deps.remove(dependency)
            with self.assertRaisesRegex(ValueError, "disconnected closed union proof"):
                ledger.evidence(self.claims)
            deps.append(dependency)

    def test_closed_union_requires_filter_and_bag_composition(self):
        claim = self.by_id["proof.closed_union"]
        for key, item in [("translated", "prover/closed:infer_set_expr"),
                          ("translated", "prover/eval:coerce_columns"),
                          ("model", "ClosedUnionProof.filter_iff"),
                          ("model", "ClosedUnionProof.multiplicity"),
                          ("model", "ClosedUnionProof.projected_iff")]:
            claim[key].remove(item)
            with self.assertRaisesRegex(ValueError, "incomplete translation links"):
                ledger.evidence(self.claims)
            claim[key].append(item)

    def test_closed_union_replay_requires_its_own_link(self):
        self.by_id["proof.closed_union"]["replay"].remove("closed_unions")
        self.by_id["proof.closed_types"]["replay"].append("closed_unions")
        with self.assertRaisesRegex(ValueError, "closed union replay misassigned"):
            ledger.evidence(self.claims)

    def test_closed_requires_expression_inference(self):
        self.by_id["proof.closed"]["requires"].remove("proof.closed_types")
        with self.assertRaisesRegex(ValueError, "disconnected closed expression typing"):
            ledger.evidence(self.claims)

    def test_projection_requires_resolution_inference_and_composition(self):
        claim = self.by_id["proof.closed_types"]
        for key, item in [("translated", "prover/closed:resolve_column"),
                          ("translated", "prover/closed:infer_expr"),
                          ("model", "ClosedTypeProof.infer_iff"),
                          ("model", "ClosedProjection.eval_fits"),
                          ("model", "ClosedProjection.projected_iff")]:
            claim[key].remove(item)
            with self.assertRaisesRegex(ValueError, "incomplete translation links"):
                ledger.evidence(self.claims)
            claim[key].append(item)

    def test_projection_replay_requires_its_own_link(self):
        self.by_id["proof.closed_types"]["replay"].remove("closed_projections")
        self.by_id["proof.closed"]["replay"].append("closed_projections")
        with self.assertRaisesRegex(ValueError, "projection replay misassigned"):
            ledger.evidence(self.claims)

    def test_closed_requires_input_gate(self):
        self.by_id["proof.closed"]["requires"].remove("proof.input")
        with self.assertRaisesRegex(ValueError, "disconnected closed input gate"):
            ledger.evidence(self.claims)

    def test_closed_requires_keys_counts_and_independent_recheck(self):
        claim = self.by_id["proof.closed"]
        for key, item in [("translated", "prover/value:Value::group_key"),
                          ("translated", "prover/eval:bag"),
                          ("model", "ClosedProof.key_unique"),
                          ("model", "ClosedProof.prove_iff"),
                          ("model", "ClosedProof.recheck_iff"),
                          ("model", "ClosedProof.collision_refused")]:
            claim[key].remove(item)
            with self.assertRaisesRegex(ValueError, "incomplete translation links"):
                ledger.evidence(self.claims)
            claim[key].append(item)

    def test_closed_replay_requires_its_own_link(self):
        self.by_id["proof.closed"]["replay"].remove("closed_bags")
        self.by_id["proof.input"]["replay"].append("closed_bags")
        with self.assertRaisesRegex(ValueError, "closed replay misassigned"):
            ledger.evidence(self.claims)

    def test_page_result_requires_authorization(self):
        self.by_id["readonly.pages"]["requires"].remove("readonly.bounded")
        with self.assertRaisesRegex(ValueError, "disconnected execution authorization"):
            ledger.evidence(self.claims)

    def test_page_result_requires_row_order_limit_and_polling(self):
        claim = self.by_id["readonly.pages"]
        for key, item in [("translated", "bq/dryrun:cell_text"),
                          ("translated", "bq/dryrun:Field::from_api"),
                          ("model", "PageProof.overflow_stops"),
                          ("model", "PageProof.run_iff"),
                          ("model", "PageProof.poll_iff"),
                          ("model", "PageProof.raw_correspondence")]:
            claim[key].remove(item)
            with self.assertRaisesRegex(ValueError, "incomplete translation links"):
                ledger.evidence(self.claims)
            claim[key].append(item)

    def test_page_replay_requires_its_own_link(self):
        self.by_id["readonly.pages"]["replay"].remove("query_pages")
        self.by_id["readonly.bounded"]["replay"].append("query_pages")
        with self.assertRaisesRegex(ValueError, "page replay misassigned"):
            ledger.evidence(self.claims)

    def test_bounded_query_requires_response_decoding_and_request_guards(self):
        claim = self.by_id["readonly.bounded"]
        for key, item in [("translated", "bq/dryrun:DryRunResult::from_response"),
                          ("translated", "bq/transport:HttpResponse::is_error"),
                          ("model", "BoundedProof.estimate_iff"),
                          ("model", "BoundedProof.execution_iff"),
                          ("model", "BoundedProof.execution_suffix")]:
            claim[key].remove(item)
            with self.assertRaisesRegex(ValueError, "incomplete translation links"):
                ledger.evidence(self.claims)
            claim[key].append(item)

    def test_bounded_query_requires_warehouse_gate(self):
        self.by_id["readonly.bounded"]["requires"].remove("readonly.lex")
        with self.assertRaisesRegex(ValueError, "disconnected warehouse text gate"):
            ledger.evidence(self.claims)

    def test_execution_replay_cannot_count_as_lexing(self):
        self.by_id["readonly.bounded"]["replay"].remove("bounded_posts")
        self.by_id["readonly.lex"]["replay"].append("bounded_posts")
        with self.assertRaisesRegex(ValueError, "bounded replay misassigned"):
            ledger.evidence(self.claims)

    def test_warehouse_text_requires_lexer_and_composition(self):
        claim = self.by_id["readonly.lex"]
        for key, item in [("translated", "bq/sql_validation:lex"),
                          ("translated", "bq/sql_validation:scan_until"),
                          ("model", "WarehouseProof.text_iff"),
                          ("model", "WarehouseProof.partition_unique"),
                          ("model", "WarehouseProof.suffix_only")]:
            claim[key].remove(item)
            with self.assertRaisesRegex(ValueError, "incomplete translation links"):
                ledger.evidence(self.claims)
            claim[key].append(item)

    def test_warehouse_replay_cannot_count_as_ast_validation(self):
        self.by_id["readonly.lex"]["replay"].remove("warehouse_text")
        self.by_id["readonly.ast"]["replay"].append("warehouse_text")
        with self.assertRaisesRegex(ValueError, "warehouse replay misassigned"):
            ledger.evidence(self.claims)

    def test_ast_graph_evidence_required(self):
        self.by_id["readonly.ast"]["model"].remove("ReadonlyAst.no_nested_statement")
        with self.assertRaisesRegex(ValueError, "incomplete translation links"):
            ledger.evidence(self.claims)

    def test_no_claim_has_unchecked_implementation_evidence(self):
        for claim in self.claims:
            ledger.check_implementation(claim["id"], claim["implementation"])

    def test_replay_is_not_correspondence(self):
        claim = self.by_id["rewrite.gate"]
        claim["implementation"] = claim["replay"]
        with self.assertRaisesRegex(ValueError, "implementation binding"):
            ledger.evidence(self.claims)

    def test_projection_needs_its_proof(self):
        self.by_id["proof.authorize"]["model"].remove("AdmissionCorrespondence.admission_agrees")
        with self.assertRaisesRegex(ValueError, "incomplete translation links"):
            ledger.evidence(self.claims)

    def test_no_translation_credit_for_entire_assessment(self):
        self.by_id["proof.assess"]["translated"].append("prover/admission:assess")
        with self.assertRaisesRegex(ValueError, "incomplete translation links"):
            ledger.evidence(self.claims)

    def test_float_requires_predicate_composition(self):
        self.by_id["proof.float"]["model"].remove("FloatGuardProof.projection_blocked")
        with self.assertRaisesRegex(ValueError, "incomplete translation links"):
            ledger.evidence(self.claims)

    def test_float_trace_does_not_verify_ast_traversal(self):
        self.by_id["proof.float"]["translated"].append("sql/ast:walk_query")
        with self.assertRaisesRegex(ValueError, "incomplete translation links"):
            ledger.evidence(self.claims)

    def test_no_translation_credit_for_row_proofs(self):
        self.by_id["proof.predicates"]["translated"].append("prover/row_conditions:prove_pair")
        with self.assertRaisesRegex(ValueError, "incomplete translation links"):
            ledger.evidence(self.claims)

    def test_alignment_requires_both_streams_and_query_theorem(self):
        claim = self.by_id["proof.predicates"]
        for name in ("VerdictProof.aligned_slots", "VerdictAlignment.checked_select"):
            claim["model"].remove(name)
            with self.assertRaisesRegex(ValueError, "incomplete translation links"):
                ledger.evidence(self.claims)
            claim["model"].append(name)

    def test_predicate_recheck_required(self):
        self.by_id["proof.predicates"]["model"].remove("VerdictRecheck.checked_query")
        with self.assertRaisesRegex(ValueError, "incomplete translation links"):
            ledger.evidence(self.claims)

    def test_no_translation_credit_for_filter_inference(self):
        self.by_id["containment.filter"]["translated"].append("prover/logic:implies")
        with self.assertRaisesRegex(ValueError, "incomplete translation links"):
            ledger.evidence(self.claims)

    def test_equivalent_slot_fact_disclosure_required(self):
        self.by_id["containment.filter"]["model"].remove("FilterProof.fact_required")
        with self.assertRaisesRegex(ValueError, "incomplete translation links"):
            ledger.evidence(self.claims)

    def test_registry_requires_evidence_for_every_trace(self):
        claim = self.by_id["proof.registry"]
        for proof in ("registered", "fact_policy", "guarded_projection", "guarded_containment"):
            name = "RegistryProof." + proof
            claim["model"].remove(name)
            with self.assertRaisesRegex(ValueError, "incomplete translation links"):
                ledger.evidence(self.claims)
            claim["model"].append(name)

    def test_registry_does_not_establish_schema_resolution(self):
        self.by_id["proof.registry"]["translated"].append("prover/schema:resolve_key")
        with self.assertRaisesRegex(ValueError, "incomplete translation links"):
            ledger.evidence(self.claims)

    def test_schema_requires_provenance_and_authority(self):
        claim = self.by_id["proof.schema"]
        for name in ("SchemaProof.normalize_eq", "SchemaProof.declared_iff", "SchemaProof.fact_iff",
                     "SchemaProof.requires_authority", "SchemaProof.containment_authority",
                     "SchemaProof.sqlx_iff", "SchemaProof.sqlx_authority",
                     "SchemaCertificate.unique_restored_table"):
            claim["model"].remove(name)
            with self.assertRaisesRegex(ValueError, "incomplete translation links"):
                ledger.evidence(self.claims)
            claim["model"].append(name)

    def test_catalog_does_not_prove_sqlx_binding(self):
        self.by_id["proof.schema"]["translated"].append("prover/sqlx:schema")
        with self.assertRaisesRegex(ValueError, "incomplete translation links"):
            ledger.evidence(self.claims)

    def test_schema_replay_cannot_move_to_general_resolution(self):
        self.by_id["proof.schema"]["replay"].remove("schema_registry")
        self.by_id["proof.resolve"]["replay"].append("schema_registry")
        with self.assertRaisesRegex(ValueError, "schema replay misassigned"):
            ledger.evidence(self.claims)

    def test_sqlx_binding_requires_both_directions(self):
        claim = self.by_id["sqlx.binding"]
        for name in ("ordered", "selected", "caller_authority", "provenance", "admitted_source"):
            claim["model"].remove("SchemaBinding." + name)
            with self.assertRaisesRegex(ValueError, "incomplete translation links"):
                ledger.evidence(self.claims)
            claim["model"].append("SchemaBinding." + name)

    def test_assessment_cannot_skip_caller_binding(self):
        self.by_id["proof.assess"]["requires"].remove("sqlx.binding")
        with self.assertRaisesRegex(ValueError, "disconnected SQLX catalog proof"):
            ledger.evidence(self.claims)

    def test_dynamic_success_requires_disclosure_and_limits(self):
        claim = self.by_id["proof.identity"]
        for proof in ("route_iff", "checks_iff", "observations", "contexts_matter",
                      "plain_registry", "checked_refusal"):
            claim["model"].remove("IdentityProof." + proof)
            with self.assertRaisesRegex(ValueError, "incomplete translation links"):
                ledger.evidence(self.claims)
            claim["model"].append("IdentityProof." + proof)

    def test_dynamic_identity_cannot_claim_volatility_scan(self):
        self.by_id["proof.identity"]["translated"].append("prover/smt:nondeterminism_with_keys")
        with self.assertRaisesRegex(ValueError, "incomplete translation links"):
            ledger.evidence(self.claims)

    def test_success_needs_volatility_review(self):
        self.by_id["proof.input"]["requires"].remove("proof.volatility")
        with self.assertRaisesRegex(ValueError, "disconnected volatility gate"):
            ledger.evidence(self.claims)

    def test_volatility_requires_both_calls_and_blocker_decision(self):
        claim = self.by_id["proof.volatility"]
        for proof in ("per_row_iff", "hard_iff", "clear_iff", "checked_calls"):
            claim["model"].remove("VolatilityProof." + proof)
            with self.assertRaisesRegex(ValueError, "incomplete translation links"):
                ledger.evidence(self.claims)
            claim["model"].append("VolatilityProof." + proof)

    def test_disclosure_needs_both_analyses_and_public_verdict(self):
        claim = self.by_id["proof.disclosure"]
        for dep in ("proof.volatility", "proof.identity"):
            claim["requires"].remove(dep)
            with self.assertRaisesRegex(ValueError, "disconnected dynamic disclosure"):
                ledger.evidence(self.claims)
            claim["requires"].append(dep)

    def test_disclosure_requires_full_label_provenance(self):
        claim = self.by_id["proof.disclosure"]
        for proof in ("order_iff", "tie_opt_in", "premise_iff", "labels_iff", "direct_iff", "refusal"):
            claim["model"].remove("Disclosure." + proof)
            with self.assertRaisesRegex(ValueError, "incomplete translation links"):
                ledger.evidence(self.claims)
            claim["model"].append("Disclosure." + proof)

    def test_disclosure_replay_cannot_count_as_parser_traversal(self):
        self.by_id["proof.disclosure"]["replay"].remove("dynamic_disclosure")
        self.by_id["proof.input"]["replay"].append("dynamic_disclosure")
        with self.assertRaisesRegex(ValueError, "dynamic replay misassigned"):
            ledger.evidence(self.claims)

    def test_dynamic_identity_needs_registry(self):
        self.by_id["proof.identity"]["requires"].remove("proof.registry")
        with self.assertRaisesRegex(ValueError, "disconnected dynamic identity proof"):
            ledger.evidence(self.claims)

    def test_substitution_requires_literal_gate_and_concrete_reads(self):
        claim = self.by_id["sqlx.substitution"]
        for key, item, reason in [
                ("requires", "sqlx.read_tree", "disconnected SQLX substitution proof"),
                ("requires", "sqlx.pair", "disconnected SQLX substitution proof"),
                ("translated", "sql/sqlx:is_table_reference", "incomplete translation links"),
                ("translated", "prover/sqlx:concrete", "incomplete translation links"),
                ("model", "SubstitutionProof.concrete_iff", "incomplete translation links"),
                ("model", "SubstitutionProof.registered_read", "incomplete translation links"),
                ("model", "SubstitutionProof.reference", "incomplete translation links")]:
            claim[key].remove(item)
            with self.assertRaisesRegex(ValueError, reason):
                ledger.evidence(self.claims)
            claim[key].append(item)

    def test_target_selection_requires_shared_builders(self):
        claim = self.by_id["sqlx.substitution"]
        for key, item in [
                ("translated", "sql/sqlx:RefTarget::from_args"),
                ("translated", "sql/sqlx:RefTarget::explicit_path"),
                ("translated", "eval/sqlx:table_path"),
                ("model", "SubstitutionProof.decoded_read"),
                ("model", "SubstitutionProof.literal_fields")]:
            claim[key].remove(item)
            with self.assertRaisesRegex(ValueError, "incomplete translation links"):
                ledger.evidence(self.claims)
            claim[key].append(item)
        self.by_id["sqlx.eval"]["requires"].remove("sqlx.substitution")
        with self.assertRaisesRegex(ValueError, "disconnected SQLX substitution proof"):
            ledger.evidence(self.claims)

    def test_target_replay_link(self):
        self.by_id["sqlx.eval"]["replay"].remove("targets")
        self.by_id["sqlx.substitution"]["replay"].append("targets")
        with self.assertRaisesRegex(ValueError, "SQLX target replay misassigned"):
            ledger.evidence(self.claims)

    def test_substitution_replay_link(self):
        self.by_id["sqlx.substitution"]["replay"].remove("substitution")
        self.by_id["sqlx.read_tree"]["replay"].append("substitution")
        with self.assertRaisesRegex(ValueError, "SQLX substitution replay misassigned"):
            ledger.evidence(self.claims)

    def test_read_tree_requires_scope_and_binding(self):
        claim = self.by_id["sqlx.read_tree"]
        for key, item, reason in [
                ("requires", "sqlx.reads", "disconnected SQLX traversal proof"),
                ("translated", "sql/ast:visit_query_tables_mut", "incomplete translation links"),
                ("translated", "prover/sqlx:concrete", "incomplete translation links"),
                ("model", "ReadTreeProof.direct_eq", "incomplete translation links"),
                ("model", "ReadTreeProof.checked_pair", "incomplete translation links"),
                ("model", "ReadTreeProof.admitted_alias", "incomplete translation links"),
                ("model", "ReadTreeProof.binding_iff", "incomplete translation links")]:
            claim[key].remove(item)
            with self.assertRaisesRegex(ValueError, reason):
                ledger.evidence(self.claims)
            claim[key].append(item)

    def test_read_tree_replay_link(self):
        self.by_id["sqlx.read_tree"]["replay"].remove("read_tree")
        self.by_id["sqlx.reads"]["replay"].append("read_tree")
        with self.assertRaisesRegex(ValueError, "SQLX traversal replay misassigned"):
            ledger.evidence(self.claims)

    def test_read_proof_requires_scope_and_authority(self):
        claim = self.by_id["sqlx.reads"]
        for name in ("visible_iff", "read_count", "dynamic_iff", "uncaptured", "admitted_read"):
            claim["model"].remove("ReadProof." + name)
            with self.assertRaisesRegex(ValueError, "incomplete translation links"):
                ledger.evidence(self.claims)
            claim["model"].append("ReadProof." + name)

    def test_reads_do_not_verify_the_parser(self):
        self.by_id["sqlx.reads"]["translated"].append("sql/ast:ObjectName::parts")
        with self.assertRaisesRegex(ValueError, "incomplete translation links"):
            ledger.evidence(self.claims)

    def test_reads_need_catalog_proof(self):
        self.by_id["sqlx.reads"]["requires"].remove("sqlx.binding")
        with self.assertRaisesRegex(ValueError, "disconnected SQLX read proof"):
            ledger.evidence(self.claims)

    def test_read_replay_scope(self):
        self.by_id["sqlx.reads"]["replay"].remove("physical_reads")
        self.by_id["sqlx.pair"]["replay"].append("physical_reads")
        with self.assertRaisesRegex(ValueError, "physical read replay misassigned"):
            ledger.evidence(self.claims)

    def test_sqlx_requires_registry_completeness(self):
        self.by_id["sqlx.registry"]["model"].remove("RegistrySqlx.exact_iff")
        with self.assertRaisesRegex(ValueError, "incomplete translation links"):
            ledger.evidence(self.claims)

    def test_sqlx_scope(self):
        self.by_id["sqlx.pair"]["translated"].append("prover/sqlx:new")
        with self.assertRaisesRegex(ValueError, "incomplete translation links"):
            ledger.evidence(self.claims)

    def test_sqlx_collision_evidence(self):
        self.by_id["sqlx.registry"]["model"].remove("SqlxRegistry.collision_refused")
        with self.assertRaisesRegex(ValueError, "incomplete translation links"):
            ledger.evidence(self.claims)

    def test_replay_must_run(self):
        self.by_id["proof.authorize"]["replay"].append("compile_module")
        with self.assertRaisesRegex(ValueError, "disconnected replay"):
            ledger.evidence(self.claims)

    def test_unmapped_replay(self):
        self.by_id["parser.literal"]["replay"].clear()
        with self.assertRaisesRegex(ValueError, "unmapped replay"):
            ledger.evidence(self.claims)

    def test_certificate_test_cannot_be_reassigned(self):
        self.by_id["proof.input"]["certificate"] = self.by_id["cert.plan"]["certificate"]
        with self.assertRaisesRegex(ValueError, "certificate controls changed"):
            ledger.evidence(self.claims)

    def test_unknown_dependency(self):
        self.by_id["proof.input"]["requires"].append("unproved")
        with self.assertRaisesRegex(ValueError, "unresolved prerequisite"):
            ledger.evidence(self.claims)

    def test_circular_authorization(self):
        self.by_id["proof.assess"]["requires"].append("rewrite.gate")
        with self.assertRaisesRegex(ValueError, "cycle"):
            ledger.evidence(self.claims)

    def test_rule_omission(self):
        links = json.loads(ledger.read(ledger.HERE / "rules.json"))
        del links["R-GATE-01"]
        with self.assertRaisesRegex(ValueError, "mappings changed"):
            ledger.audited_rules([], links, self.by_id)

    def test_semantic_rule_needs_a_theorem(self):
        for change in (lambda link: link.pop("model"), lambda link: link["model"].clear()):
            links = json.loads(ledger.read(ledger.HERE / "rules.json"))
            change(links["R-EXPR-07"])
            with self.assertRaisesRegex(ValueError, "R-EXPR-07: (invalid semantic rule mapping|no Lean rule theorem)"):
                ledger.audited_rules([], links, self.by_id)

    def test_rule_theorem_must_exist(self):
        for ref in ("ExprRuleProof.no_such_theorem", "ExprRuleProof.Truth", "NoSuchModule.fold_sound",
                    "rules/../ExprRuleProof.fold_sound", "ExprRuleProof"):
            links = json.loads(ledger.read(ledger.HERE / "rules.json"))
            links["R-EXPR-07"]["model"].append(ref)
            with self.assertRaisesRegex(ValueError, "missing model result|invalid module"):
                ledger.audited_rules([], links, self.by_id)

    def test_rule_theorems_are_unique(self):
        links = json.loads(ledger.read(ledger.HERE / "rules.json"))
        links["R-EXPR-07"]["model"].append(links["R-EXPR-07"]["model"][0])
        with self.assertRaisesRegex(ValueError, "R-EXPR-07: invalid rule model"):
            ledger.audited_rules([], links, self.by_id)

    def test_historical_items_take_no_model(self):
        links = json.loads(ledger.read(ledger.HERE / "rules.json"))
        links["U-01"]["model"] = ["ExprRuleProof.fold_sound"]
        with self.assertRaisesRegex(ValueError, "U-01: invalid semantic rule mapping"):
            ledger.audited_rules([], links, self.by_id)

    def test_every_semantic_rule_has_theorems(self):
        rules = ledger.audited_rules([], json.loads(ledger.read(ledger.HERE / "rules.json")), self.by_id)
        semantic = [r for r in rules.values() if r["category"] == "rule"]
        self.assertEqual(len(semantic), 73)
        self.assertTrue(all(r["model"] for r in semantic))

    def test_reviewed_operation_site_cannot_disappear(self):
        del self.by_id["readonly.lex"]["reviewed_dispatch"]
        with self.assertRaisesRegex(ValueError, "reviewed dispatch sites changed"):
            ledger.evidence(self.claims)

    def test_reviewed_operation_site_must_belong_to_claim(self):
        self.by_id["readonly.ast"]["reviewed_dispatch"].append("prover/smt:static_proof_with")
        with self.assertRaisesRegex(ValueError, "invalid operation scope"):
            ledger.evidence(self.claims)

    def test_two_names_cannot_replace_one_sites_rules(self):
        item = dict(operations=["Run"], obligations=["execution"])
        with self.assertRaisesRegex(ValueError, "duplicate operation site"):
            ledger.operation_rules({"run": [item], "self::run": [item]},
                                   {"run": {"Run": "check"}, "self::run": {"Run": "replace"}})

    def test_new_operation_in_reviewed_match(self):
        item = dict(operations=["Accept", "Bypass"], obligations=["decision"])
        with self.assertRaisesRegex(ValueError, "operation set changed"):
            ledger.operation_rules({"gate": [item]}, {"gate": {"Accept": "require evidence"}})

    def test_body_change_without_new_function_or_dispatch(self):
        for file, old, new in [
            ("crates/kumosql-rewrite/src/rewrite.rs", "self.admission.permitted", "true"),
            ("crates/kumosql-sql/src/validation.rs", "writes.found ||", "writes.found &&"),
        ]:
            with self.subTest(file=file), tempfile.TemporaryDirectory() as tmp:
                path = Path(tmp) / "modified.rs"
                text = ledger.read(ledger.ROOT / file)
                self.assertIn(old, text)
                path.write_bytes(text.replace(old, new, 1).encode())
                records = ledger.index([str(path)])[str(path)]
                actual = ledger.pin(ledger.read(path), records)
                expected = next(line for line in ledger.read(ledger.LOCK).splitlines()
                                if line.endswith("  " + file))
                # The syntactic records and counts still match.
                self.assertEqual(actual.split()[1:], expected.split()[1:3])
                with self.assertRaisesRegex(ValueError, "coverage drift"):
                    ledger.compare(expected, actual + "  " + file)

    def test_nested_dispatch_and_keyword_guards(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "guards.rs"
            path.write_bytes(b'''
                fn route(x: Expr, key: &str) {
                    let Expr::Call { args: [Arg::Name("COUNT" | "SUM")], .. } = x else { return };
                    if let Some(Bin::And | Bin::Or) = op() {}
                    match x {
                        Expr::Wrap(inner @ Expr::Op { op: Op::Plus, .. })
                            if key == "IF" && key != "EXCEPT" => (),
                        _ => (),
                    }
                    if std::matches!(x, | Expr::Lit(Lit::Bool(_)) | Expr::Other
                        if matches!(key, "TRUE" | "NULL"),) {}
                    if key.eq_ignore_ascii_case("SELECT") || BLOCKED.contains(&key) {}
                    if parser.peek_nth_keyword(1, "WITH") && parser.parse_keywords(&["ORDER","BY"]) {}
                    if tok.is_symbol(";") && parser.consume_punct(Punct::Dot) {}
                    if "UNION" == key && key != "||" && status == Status::Unknown {}
                    fn inner() { if matches!(key, "INNER") {} }
                    report("DIAGNOSTIC");
                }
                const BLOCKED: &[&str] = &["CREATE", "MERGE"];
                const UNUSED: &[&str] = &["UNUSED"];
            ''')
            sites = ledger.index([str(path)])[str(path)]
            ops = {x["symbol"]: x["operations"] for x in sites}
            self.assertEqual(ops["route::inner"], ["INNER"])
            self.assertEqual(ops["route"], sorted([
                "Arg::Name", "Bin::And", "Bin::Or", "COUNT", "SUM", "Expr::Call",
                "Expr::Wrap", "Expr::Op", "Op::Plus", "IF", "EXCEPT", "Expr::Lit",
                "Lit::Bool", "Expr::Other", "TRUE", "NULL", "SELECT", "CREATE", "MERGE",
                "WITH", "ORDER", "BY", ";", "Punct::Dot", "UNION", "||", "Status::Unknown",
            ]))

    def test_guarded_operation_drift_requires_review(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "changed.rs"
            path.write_bytes(b'fn f() { if matches!(x, Call::Op(Op::Add | Op::Div)) {} }')
            item, = ledger.index([str(path)])[str(path)]
            item["obligations"] = ["eval"]
            with self.assertRaisesRegex(ValueError, "operation set changed"):
                ledger.operation_rules({"f": [item]}, {"f": {"Call::Op": "op", "Op::Add": "add"}})

    def test_unparsed_matches_body_fails_the_scan(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "unparsed.rs"
            path.write_bytes(b'fn f() { let ok = matches!(x, Kind::Sql, ignored); }')
            with self.assertRaises(subprocess.CalledProcessError) as caught:
                ledger.index([str(path)], stderr=subprocess.PIPE)
            self.assertIn("matches! at line 1", caught.exception.stderr)

    def test_site_and_operation_extraction(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "dispatch.rs"
            path.write_bytes(b'''
                #[cfg(test)] mod tests { fn hidden() {} }
                pub enum Call { Query, Write }
                impl Call {
                    fn run(self, name: &str) {
                        match (self, name) {
                            (Call::Query, "ABS" | "COUNT") => (),
                            _ => (),
                        }
                    }
                }
                generate!();
            ''')
            items = ledger.index([str(path)])[str(path)]
            self.assertEqual([x["kind"] for x in items], ["variant", "variant", "fn", "macro"])
            self.assertEqual(items[2]["operations"], ["ABS", "COUNT", "Call::Query"])
            self.assertEqual(items[2]["symbol"], "Call::run")

    def test_new_and_deleted_file(self):
        for a, b in [("", "pin  new.rs\n"), ("pin  old.rs\n", "")]:
            with self.assertRaisesRegex(ValueError, "coverage drift"):
                ledger.compare(a, b)


class ImplementationEvidence(unittest.TestCase):
    """Tier 3 bindings (PLAN.md) on a temporary kernel module, proof and call site."""

    SOURCE = "crates/demo/src/kernel.rs"

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        self.write(self.SOURCE, "pub fn decide(a: bool) -> bool { a }\n")
        self.write("out/Kernel.lean", ledger.KERNEL_HEADER.format(self.SOURCE) +
                   "\nnamespace Kernel\nend Kernel\ndef Kernel.decide (a : Bool) : Bool := a\n")
        self.write("proofs/KernelProofs.lean",
                   "import Kernel\n\ntheorem decide_id (a : Bool) : Kernel.decide a = a := rfl\n\n"
                   "#print axioms decide_id\n")
        self.write("crates/demo/src/api.rs", "pub fn api(a: bool) -> bool { kernel::decide(a) }\n")
        self.registry = {
            "modules": [{"source": self.SOURCE, "output": "out/Kernel.lean"}],
            "mutations": [{"source": self.SOURCE, "old": "{ a }", "new": "{ !a }",
                           "theorem": "decide_id"}],
        }
        self.entry = {"kernel": self.SOURCE, "entry": ["Kernel.decide"],
                      "theorems": ["kernel/KernelProofs.decide_id"],
                      "production": [{"file": "crates/demo/src/api.rs", "contains": "kernel::decide(a)"}]}
        original = ledger.model_path
        self.addCleanup(setattr, ledger, "model_path", original)
        ledger.model_path = lambda module: (self.root / "proofs" / (module.rpartition("/")[2] + ".lean")
                                            if module.startswith("kernel/") else original(module))
        self.addCleanup(self.tmp.cleanup)

    def write(self, rel, text):
        path = self.root / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")

    def check(self, entries=None):
        reg = self.root / "registry.json"
        reg.write_text(json.dumps(self.registry), encoding="utf-8")
        ledger.check_implementation("demo", [self.entry] if entries is None else entries,
                                    registry=reg, root=self.root)

    def fails(self, pattern):
        with self.assertRaisesRegex(ValueError, pattern):
            self.check()

    def test_valid_binding(self):
        self.check()
        self.check([])

    def test_text_is_not_a_binding(self):
        with self.assertRaisesRegex(ValueError, "invalid implementation binding"):
            self.check(["ClosedKernel.decide"])

    def test_unregistered_module(self):
        self.registry["modules"] = []
        self.fails("is not registered")

    def test_hand_written_module(self):
        self.write("out/Kernel.lean", "def Kernel.decide (a : Bool) : Bool := a\n")
        self.fails("is not generated by --kernel")

    def test_opaque_definition(self):
        for escape in ("partial def", "opaque", "@[implemented_by f] def", "unsafe def"):
            self.write("out/Kernel.lean", ledger.KERNEL_HEADER.format(self.SOURCE) +
                       f"\n{escape} Kernel.decide (a : Bool) : Bool := a\n")
            self.fails("opaque definition")

    def test_missing_definition(self):
        self.entry["entry"] = ["Kernel.other"]
        self.fails("is not a generated definition")

    def test_missing_theorem(self):
        self.entry["theorems"] = ["kernel/KernelProofs.no_such"]
        self.fails("missing implementation theorem")

    def test_theorem_without_import(self):
        self.write("proofs/KernelProofs.lean",
                   "def Kernel.decide (a : Bool) : Bool := a\n"
                   "theorem decide_id (a : Bool) : Kernel.decide a = a := rfl\n#print axioms decide_id\n")
        self.fails("does not import Kernel")

    def test_theorem_about_something_else(self):
        self.write("proofs/KernelProofs.lean",
                   "import Kernel\ntheorem decide_id (a : Bool) : a = a := rfl\n#print axioms decide_id\n")
        self.fails("states nothing about")

    def test_definition_only_in_proof_body(self):
        self.write("proofs/KernelProofs.lean",
                   "import Kernel\ntheorem decide_id (a : Bool) : a = a := by\n"
                   "  have := Kernel.decide a\n  rfl\n#print axioms decide_id\n")
        self.fails("states nothing about")

    def test_axioms_not_printed(self):
        self.write("proofs/KernelProofs.lean",
                   "import Kernel\ntheorem decide_id (a : Bool) : Kernel.decide a = a := rfl\n")
        self.fails("does not print its axioms")

    def test_unchallenged_theorem(self):
        self.registry["mutations"] = []
        self.fails("no registered mutation challenges")

    def test_production_must_call_the_kernel(self):
        self.entry["production"] = [{"file": "crates/demo/src/api.rs", "contains": "pub fn api"}]
        self.fails("does not call a cited kernel function")
        self.entry["production"] = [{"file": self.SOURCE, "contains": "decide(a"}]
        self.fails("not a production call site")
        self.entry["production"] = [{"file": "crates/demo/src/api.rs", "contains": "missing::decide("}]
        self.fails("must occur exactly once")


if __name__ == "__main__":
    unittest.main(verbosity=2)
