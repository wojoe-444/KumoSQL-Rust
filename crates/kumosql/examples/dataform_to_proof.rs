//! From a Dataform assertion to a decision on a rewrite, offline.
//!
//! An analyst wants to drop an unused `LEFT JOIN` to `customers` from an orders model. The
//! example walks the evidence KumoSQL can give for that edit:
//!
//! 1. **Dataform**: a synthetic project, loaded from file text held in memory.
//! 2. **Assertion facts**: the `uniqueKey` assertion on `customers`, read as the fact it
//!    guarantees when it passes.
//! 3. **Checks**: the SQL that tests the fact on real data, and the equivalent Dataform assertion.
//! 4. **Contracts**: the mined fact passed to the prover as a premise, with its residual assumption.
//! 5. **Proof**: the edited model compared with the original, with and without the premise.
//! 6. **Decision**: whether the rewrite may replace the original, and why.
//!
//! Everything is in memory. It reads no files, writes none, needs no credentials and makes no
//! network call. Run it from the workspace root:
//!
//! ```sh
//! cargo run --offline -p kumosql --example dataform_to_proof
//! ```
//!
//! The walkthrough is `docs/dataform-to-proof.md`.

#[cfg(feature = "local")]
mod walkthrough {
    use std::collections::BTreeMap;

    use kumosql::analysis::assertion_facts::mine_pipeline;
    use kumosql::checks::{dataform_assertion, violation_sql, CheckOptions, TableRef};
    use kumosql::contracts::ProverBridge;
    use kumosql::facts::{AdmissionContext, Fact, SelectionPolicy};
    use kumosql::pipeline::{load_from_files, Pipeline, SourceSchema};
    use kumosql::prover::{
        assess, prove_equivalent, AdmissionPolicy, EquivalenceResult, ProveOptions, ProverSchema,
        TableSchema,
    };
    use kumosql::rewrite::verify_rewrite_admitting;

    const ORDERS: &str = "synthetic-project.raw.orders";
    const RECORDS: &str = "synthetic-project.raw.customer_records";
    const CUSTOMERS: &str = "synthetic-project.mart.customers";
    const ENRICHED: &str = "synthetic-project.mart.orders_enriched";

    /// The orders model before (`join = true`) and after the edit.
    fn orders_model(join: bool) -> String {
        let mut sql = String::from(
            "config { type: \"table\" }\n\
             SELECT o.order_id, o.customer_id, o.amount\n\
             FROM ${ref(\"orders\")} AS o\n",
        );
        if join {
            sql.push_str(
                "LEFT JOIN ${ref(\"customers\")} AS c\n  ON o.customer_id = c.customer_id\n",
            );
        }
        sql
    }

    /// The customers table, with or without its `uniqueKey` assertion.
    fn customers_model(asserted: bool) -> String {
        let assertions = if asserted {
            ", assertions: { uniqueKey: [\"customer_id\"] }"
        } else {
            ""
        };
        format!(
            "config {{ type: \"table\"{assertions} }}\n\
             SELECT customer_id, region FROM ${{ref(\"customer_records\")}}\n"
        )
    }

    fn project(join: bool, asserted: bool) -> Pipeline {
        let files: BTreeMap<String, String> = [
            (
                "workflow_settings.yaml",
                "defaultProject: synthetic-project\ndefaultDataset: mart\n\
                 defaultAssertionDataset: assertions\n"
                    .to_string(),
            ),
            (
                "definitions/sources/orders.sqlx",
                "config { type: \"declaration\", schema: \"raw\", name: \"orders\" }".to_string(),
            ),
            (
                "definitions/sources/customer_records.sqlx",
                "config { type: \"declaration\", schema: \"raw\", name: \"customer_records\" }"
                    .to_string(),
            ),
            ("definitions/customers.sqlx", customers_model(asserted)),
            ("definitions/orders_enriched.sqlx", orders_model(join)),
        ]
        .into_iter()
        .map(|(path, text)| (path.to_string(), text))
        .collect();
        let mut sources = SourceSchema::new();
        for (table, columns) in [
            (
                ORDERS,
                &[
                    ("order_id", "INT64"),
                    ("customer_id", "INT64"),
                    ("amount", "INT64"),
                ][..],
            ),
            (
                RECORDS,
                &[("customer_id", "INT64"), ("region", "STRING")][..],
            ),
        ] {
            sources.insert(
                table.into(),
                columns
                    .iter()
                    .map(|(c, t)| (c.to_string(), t.to_string()))
                    .collect(),
            );
        }
        load_from_files(&files, Some(sources)).expect("the synthetic project loads")
    }

    /// Column lists and types of the sources: bound inputs, not premises.
    fn with_inputs(mut schema: ProverSchema) -> ProveOptions {
        schema.add_table(
            ORDERS,
            TableSchema::new(["order_id", "customer_id", "amount"]).with_types([
                ("order_id", "INT64"),
                ("customer_id", "INT64"),
                ("amount", "INT64"),
            ]),
        );
        schema.add_table(
            CUSTOMERS,
            TableSchema::new(["customer_id", "region"])
                .with_types([("customer_id", "INT64"), ("region", "STRING")]),
        );
        ProveOptions {
            schema: Some(schema),
            ..ProveOptions::default()
        }
    }

    /// The caller accepts the facts passed to the prover. Runtime errors stay observable.
    fn accepting_facts() -> AdmissionPolicy {
        AdmissionPolicy {
            authorized_facts: true,
            accept_error_scope: false,
        }
    }

    fn report_proof(left: &str, right: &str, proof: &EquivalenceResult, opts: &ProveOptions) {
        println!("   status: {:?}", proof.status);
        println!("   outcome: {:?}", assess(left, right, proof, opts).outcome);
        for assumption in &proof.assumptions {
            println!("   rests on: {assumption}");
        }
        if let Some(witness) = &proof.counterexample {
            println!("   counterexample: {}", witness.description);
            for (table, rows) in &witness.tables {
                println!("     {table}: {} row(s) {rows:?}", rows.len());
            }
        }
    }

    fn step(n: u32, title: &str) {
        println!("\n{n}. {title}");
    }

    pub fn run() -> Result<(), Box<dyn std::error::Error>> {
        // 1. Dataform ---------------------------------------------------------------------------
        step(1, "Dataform: load the project before and after the edit");
        let before = project(true, true);
        let after = project(false, true);
        let left = before.models[ENRICHED].sql.trim().to_string();
        let right = after.models[ENRICHED].sql.trim().to_string();
        println!("   before:\n{}", indent(&left));
        println!("   after:\n{}", indent(&right));

        // 2. Assertion facts ----------------------------------------------------------------------
        step(2, "Assertion facts: what the passing assertion guarantees");
        let mined = mine_pipeline(&before);
        for m in &mined.mined {
            println!("   {}  <- {}", m.fact, m.origin.label());
        }
        for u in &mined.unmined {
            println!("   not mined: {} ({:?})", u.model, u.code);
        }
        let key = Fact::unique(CUSTOMERS).columns(["customer_id"]).build()?;
        assert!(
            mined.of(&key.id()).next().is_some(),
            "the uniqueKey assertion is read as a unique key on customer_id"
        );
        let (graph, evidence) = mined.graph()?;

        // 3. Checks -----------------------------------------------------------------------------
        step(3, "Checks: how to test the fact on the data");
        let check = violation_sql(
            &key,
            &CheckOptions::new().bind(CUSTOMERS, TableRef::table(CUSTOMERS)),
        )?;
        println!(
            "   violation query (zero rows means the key holds):\n{}",
            indent(&check.sql)
        );
        let assertion = dataform_assertion(
            &key,
            &CheckOptions::new().bind(CUSTOMERS, TableRef::dataform("customers")),
        )?;
        println!(
            "   as a Dataform assertion, {}:\n{}",
            assertion.file_name,
            indent(&assertion.source)
        );

        // 4. Contracts ----------------------------------------------------------------------------
        step(4, "Contracts: pass the mined fact to the prover");
        let bridge = ProverBridge::build(
            &graph,
            &evidence,
            SelectionPolicy::contractual(),
            &AdmissionContext::new(),
        );
        let (premises, applied) = bridge.to_schema();
        for converted in bridge.converted() {
            println!(
                "   premise: {} (authorized by evidence: {})",
                converted.description, converted.authorized
            );
        }
        for note in bridge.notes(&applied).assumptions {
            println!("   assumption: {note}");
        }

        // 5. Proof -------------------------------------------------------------------------------
        step(5, "Proof: compare the edited model with the original");
        println!("   without the key:");
        let bare = with_inputs(ProverSchema::new());
        let unkeyed = prove_equivalent(&left, &right, &bare);
        report_proof(&left, &right, &unkeyed, &bare);
        assert!(
            !unkeyed.proven(),
            "a duplicate customer would repeat an order"
        );

        println!("   with the asserted key:");
        let opts = with_inputs(premises);
        let keyed = prove_equivalent(&left, &right, &opts);
        report_proof(&left, &right, &keyed, &opts);
        assert!(keyed.proven(), "{}", keyed.reason);

        // 6. Decision ----------------------------------------------------------------------------
        step(6, "Decision: may the rewrite replace the original?");
        let strict =
            verify_rewrite_admitting(&left, &right, None, &opts, &AdmissionPolicy::default());
        println!(
            "   default policy: {:?}, permitted: {}",
            strict.status,
            strict.trusted()
        );
        for reason in &strict.admission.reasons {
            println!("     {:?}: {}", reason.code, reason.detail);
        }
        let accepted = verify_rewrite_admitting(&left, &right, None, &opts, &accepting_facts());
        println!(
            "   accepting the asserted key: {:?}, permitted: {}",
            accepted.status,
            accepted.trusted()
        );
        assert!(accepted.trusted());

        // Without the assertion there is no fact to mine, so the edit is refused.
        let unasserted = project(true, false);
        let none = mine_pipeline(&unasserted);
        assert!(none.of(&key.id()).next().is_none());
        let refused = verify_rewrite_admitting(&left, &right, None, &bare, &accepting_facts());
        println!(
            "   without the assertion: {:?}, permitted: {}",
            refused.status,
            refused.trusted()
        );
        assert!(!refused.trusted());

        println!(
            "\nVerdict: removing the join is safe exactly when customer_id is unique in customers.\n\
             The proof is conditional on that key. The assertion states it, and the check above\n\
             tests it on the data you run it against. A snapshot that passes today can fail later."
        );
        Ok(())
    }

    fn indent(text: &str) -> String {
        text.trim_end()
            .lines()
            .map(|line| format!("     | {line}"))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

#[cfg(feature = "local")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    walkthrough::run()
}

#[cfg(not(feature = "local"))]
fn main() {
    eprintln!("dataform_to_proof needs the `local` feature (on by default).");
}
