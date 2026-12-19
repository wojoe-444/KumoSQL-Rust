//! Round trip from generated checks to mined facts: checks written by `kumosql::checks` are loaded
//! as a Dataform project and mined by `kumosql::analysis::assertion_facts`, and what the miner
//! recovers is compared with the obligation the check was generated from.
//!
//! Nothing here touches a warehouse, the file system, or the network. The only engine is the
//! in-repo evaluator (`kumosql::prover::eval`), run over **every** instance of small tables, so
//! "no witness" means none within that bound, not a proof.
//!
//! # Layers, so a failure is attributed to the right owner
//!
//! 1. **Generation** (`kumosql-checks`): the generated SQL returns no rows exactly when the fact it
//!    was generated from holds (`Fact::holds_in`).
//! 2. **SQLX loading** (`kumosql-pipeline`): the generated `.sqlx`, loaded through the in-memory
//!    project loader, resolves its `ref`s to the intended models, has the intended kind and
//!    disabled state, and loads to the same SQL text and pass/fail behavior as the generated query.
//! 3. **Mining** (`kumosql-analysis`): the facts recovered from the loaded assertion are *never
//!    stronger* than what the assertion checks (soundness), and are compared with the intended
//!    obligation: equivalent by meaning, and admitted under the obligation's own `FactId`.
//!
//! # Identity
//!
//! `FactId` includes the row predicates that scope a fact. A scope that means the same thing but
//! is written differently (a parent key `IS NOT NULL` beside `status = 'active'`) is a different
//! fact: it is mined and equivalent by meaning, but does not discharge the obligation by id.
//! `an_equivalent_but_differently_written_scope_is_a_different_fact` pins that limit.

use std::collections::{BTreeMap, BTreeSet};

use kumosql::analysis::assertion_facts::{mine_pipeline, MinedFact};
use kumosql::checks::{dataform_assertion, violation_sql, CheckOptions, TableRef};
use kumosql::facts::{
    admit, col, lit, AdmissionContext, Column, Fact, FactId, Instance, Matching, Predicate,
    Relation, Row, SelectionPolicy, Value,
};
use kumosql::pipeline::{load_from_files, ModelKind, Pipeline};
use kumosql::prover::eval::{evaluate_sql, Database, Table};
use kumosql::prover::Value as Sv;

// ------------------------------------------------------------------ instances

/// A relation whose every bag of up to `max_rows` rows over the column domains is tried.
#[derive(Clone)]
struct Rel {
    key: String,
    cols: Vec<(&'static str, Vec<Value>)>,
    max_rows: usize,
}

fn ints(with_null: bool, values: &[i64]) -> Vec<Value> {
    let mut d = Vec::new();
    if with_null {
        d.push(Value::Null);
    }
    d.extend(values.iter().map(|v| Value::Int(*v)));
    d
}

fn strs(with_null: bool, values: &[&str]) -> Vec<Value> {
    let mut d = Vec::new();
    if with_null {
        d.push(Value::Null);
    }
    d.extend(values.iter().map(|v| Value::Str((*v).to_owned())));
    d
}

impl Rel {
    fn all_rows(&self) -> Vec<Vec<Value>> {
        let mut rows = vec![vec![]];
        for (_, domain) in &self.cols {
            rows = rows
                .into_iter()
                .flat_map(|r| {
                    domain.iter().map(move |v| {
                        let mut r = r.clone();
                        r.push(v.clone());
                        r
                    })
                })
                .collect();
        }
        rows
    }

    /// Every multiset of up to `max_rows` rows.
    fn bags(&self) -> Vec<Vec<Vec<Value>>> {
        fn extend(
            rows: &[Vec<Value>],
            start: usize,
            left: usize,
            current: &mut Vec<Vec<Value>>,
            out: &mut Vec<Vec<Vec<Value>>>,
        ) {
            out.push(current.clone());
            if left == 0 {
                return;
            }
            for i in start..rows.len() {
                current.push(rows[i].clone());
                extend(rows, i, left - 1, current, out);
                current.pop();
            }
        }
        let rows = self.all_rows();
        let mut out = Vec::new();
        extend(&rows, 0, self.max_rows, &mut Vec::new(), &mut out);
        out
    }

    fn column_names(&self) -> Vec<&'static str> {
        self.cols.iter().map(|(c, _)| *c).collect()
    }
}

fn sv(v: &Value) -> Sv {
    match v {
        Value::Null => Sv::Null,
        Value::Bool(b) => Sv::Bool(*b),
        Value::Int(i) => Sv::Int(*i),
        Value::Str(s) => Sv::Str(s.clone()),
    }
}

fn to_rows(rel: &Rel, bag: &[Vec<Value>]) -> Vec<Row> {
    bag.iter()
        .map(|values| {
            rel.column_names()
                .iter()
                .zip(values)
                .map(|(c, v)| (Column::from(*c), v.clone()))
                .collect()
        })
        .collect()
}

fn to_table(rel: &Rel, bag: &[Vec<Value>]) -> Table {
    Table {
        columns: rel.column_names().iter().map(|c| (*c).to_owned()).collect(),
        rows: bag.iter().map(|r| r.iter().map(sv).collect()).collect(),
    }
}

/// Every pair of bags of the two relations.
fn for_each_instance(orders: &Rel, customers: &Rel, mut f: impl FnMut(&Instance, &Database)) {
    let ob = orders.bags();
    let cb = customers.bags();
    for o in &ob {
        for c in &cb {
            let instance = Instance::new()
                .with_rows(Relation::from(orders.key.as_str()), to_rows(orders, o))
                .with_rows(
                    Relation::from(customers.key.as_str()),
                    to_rows(customers, c),
                );
            let mut db = Database::new();
            db.insert(&orders.key, to_table(orders, o));
            db.insert(&customers.key, to_table(customers, c));
            f(&instance, &db);
        }
    }
}

// ------------------------------------------------------------------ scenarios

/// How the two logical relations are named in the generated SQLX, and where they live.
#[derive(Clone)]
struct Names {
    /// What the fact calls the relations (also the default `ref` name).
    orders_logical: &'static str,
    customers_logical: &'static str,
    /// How the generator is told to reference them (`None`: by logical name).
    orders_ref: Option<TableRef>,
    customers_ref: Option<TableRef>,
    /// The project file of each model and its `config` body.
    orders_file: &'static str,
    orders_config: &'static str,
    customers_file: &'static str,
    customers_config: &'static str,
    /// The project key the miner uses for each.
    orders_key: &'static str,
    customers_key: &'static str,
}

impl Names {
    fn plain() -> Self {
        Names {
            orders_logical: "stg_orders",
            customers_logical: "stg_customers",
            orders_ref: None,
            customers_ref: None,
            orders_file: "definitions/stg_orders.sqlx",
            orders_config: "type: \"table\"",
            customers_file: "definitions/stg_customers.sqlx",
            customers_config: "type: \"table\"",
            orders_key: "p.d.stg_orders",
            customers_key: "p.d.stg_customers",
        }
    }

    /// The customers model is renamed and moved to another dataset by its config, and the
    /// generator is told to `ref` it by schema and new name.
    fn renamed() -> Self {
        Names {
            orders_logical: "orders",
            customers_logical: "customers",
            orders_ref: Some(TableRef::dataform("stg_orders")),
            customers_ref: Some(TableRef::dataform_in("staging", "dim_customer")),
            customers_file: "definitions/stg_customers.sqlx",
            customers_config: "type: \"table\", name: \"dim_customer\", schema: \"staging\"",
            customers_key: "p.staging.dim_customer",
            ..Names::plain()
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Disabled {
    No,
    /// `disabled: true` added to the generated assertion's config.
    Yes,
    /// `disabled: vars.off` added: computed, so unknown.
    Computed,
}

/// A fact builder over (orders relation, customers relation), so that the same shape can be
/// written with logical names (to generate), and with project keys (to compare and evaluate).
type Build = fn(&str, &str) -> Fact;

fn active() -> Predicate {
    Predicate::eq(col("status"), lit("active"))
}

fn inclusion(o: &str, c: &str, parent: Predicate, matching: Matching) -> Fact {
    Fact::inclusion(o, ["customer_id"])
        .references(c, ["customer_id"])
        .parent_filter(parent)
        .matching(matching)
        .build()
        .unwrap()
}

// The facts. Each is a function of the two relation names.
fn f_active_inclusion(o: &str, c: &str) -> Fact {
    inclusion(o, c, active(), Matching::Sql)
}
fn f_active_inclusion_null_safe(o: &str, c: &str) -> Fact {
    inclusion(o, c, active(), Matching::NullSafe)
}
fn f_child_not_null(o: &str, _c: &str) -> Fact {
    Fact::not_null(o, "customer_id").build().unwrap()
}
fn f_composite_filtered(o: &str, c: &str) -> Fact {
    Fact::inclusion(o, ["customer_id", "region"])
        .references(c, ["customer_id", "region"])
        .parent_filter(active())
        .child_filter(Predicate::ne(col("order_status"), lit("cancelled")))
        .build()
        .unwrap()
}
fn f_unscoped_inclusion(o: &str, c: &str) -> Fact {
    inclusion(o, c, Predicate::always(), Matching::Sql)
}
fn f_guarded_inclusion(o: &str, c: &str) -> Fact {
    Fact::inclusion(o, ["customer_id"])
        .references(c, ["customer_id"])
        .child_filter(Predicate::is_not_null(col("customer_id")))
        .matching(Matching::Sql)
        .build()
        .unwrap()
}
fn f_broader_parent(o: &str, c: &str) -> Fact {
    inclusion(
        o,
        c,
        Predicate::in_list(col("status"), ["active", "trial"]),
        Matching::Sql,
    )
}
fn f_other_parent(o: &str, c: &str) -> Fact {
    inclusion(
        o,
        c,
        Predicate::eq(col("status"), lit("trial")),
        Matching::Sql,
    )
}
fn f_narrower_parent(o: &str, c: &str) -> Fact {
    inclusion(
        o,
        c,
        active().and(Predicate::ne(col("customer_id"), lit(2))),
        Matching::Sql,
    )
}
/// Narrower in syntax, equal in meaning: a parent `NULL` key never matches under `=`.
fn f_parent_key_not_null(o: &str, c: &str) -> Fact {
    inclusion(
        o,
        c,
        active().and(Predicate::is_not_null(col("customer_id"))),
        Matching::Sql,
    )
}
fn f_filtered_child(o: &str, c: &str) -> Fact {
    Fact::inclusion(o, ["customer_id"])
        .references(c, ["customer_id"])
        .parent_filter(active())
        .child_filter(Predicate::eq(col("order_status"), lit("open")))
        .build()
        .unwrap()
}
fn f_unique_active(_o: &str, c: &str) -> Fact {
    Fact::unique(c)
        .columns(["customer_id"])
        .filter(active())
        .build()
        .unwrap()
}

struct Scenario {
    name: &'static str,
    names: Names,
    orders: Rel,
    customers: Rel,
    /// What the developer needs to be true.
    intended: Vec<Build>,
    /// What is generated and loaded (differs from `intended` for wrong-scope cases).
    planned: Vec<Build>,
    disabled: Disabled,
}

fn single_orders(key: &str) -> Rel {
    Rel {
        key: key.to_owned(),
        cols: vec![
            ("customer_id", ints(true, &[1, 2])),
            ("order_status", strs(false, &["open", "cancelled"])),
        ],
        max_rows: 2,
    }
}

fn single_customers(key: &str) -> Rel {
    Rel {
        key: key.to_owned(),
        cols: vec![
            ("customer_id", ints(true, &[1, 2])),
            ("status", strs(true, &["active", "trial"])),
        ],
        max_rows: 2,
    }
}

fn composite_orders(key: &str) -> Rel {
    Rel {
        key: key.to_owned(),
        cols: vec![
            ("customer_id", ints(true, &[1])),
            ("region", strs(true, &["e"])),
            ("order_status", strs(false, &["open", "cancelled"])),
        ],
        max_rows: 2,
    }
}

fn composite_customers(key: &str) -> Rel {
    Rel {
        key: key.to_owned(),
        cols: vec![
            ("customer_id", ints(true, &[1])),
            ("region", strs(true, &["e"])),
            ("status", strs(true, &["active", "trial"])),
        ],
        max_rows: 2,
    }
}

fn scenario(name: &'static str, intended: Vec<Build>, planned: Vec<Build>) -> Scenario {
    let names = Names::plain();
    Scenario {
        name,
        orders: single_orders(names.orders_key),
        customers: single_customers(names.customers_key),
        names,
        intended,
        planned,
        disabled: Disabled::No,
    }
}

fn scenarios() -> Vec<Scenario> {
    let mut all = Vec::new();
    all.push(scenario(
        "active_inclusion",
        vec![f_active_inclusion],
        vec![f_active_inclusion],
    ));
    // Nullable child: the check must stay a null-exempt SQL inclusion; non-null is its own fact.
    all.push(scenario(
        "nullable_child_pair",
        vec![f_active_inclusion, f_child_not_null],
        vec![f_active_inclusion, f_child_not_null],
    ));
    all.push(scenario(
        "nullable_child_null_safe",
        vec![f_active_inclusion_null_safe],
        vec![f_active_inclusion_null_safe],
    ));
    let mut composite = scenario(
        "composite_filtered_parent",
        vec![f_composite_filtered],
        vec![f_composite_filtered],
    );
    composite.orders = composite_orders(composite.names.orders_key);
    composite.customers = composite_customers(composite.names.customers_key);
    all.push(composite);
    for (name, disabled) in [
        ("disabled_assertion", Disabled::Yes),
        ("computed_disabled_assertion", Disabled::Computed),
    ] {
        let mut s = scenario(name, vec![f_active_inclusion], vec![f_active_inclusion]);
        s.disabled = disabled;
        all.push(s);
    }
    // Wrong scope: the intended obligation is the active-customer inclusion, but a different
    // check is what the project has.
    all.push(scenario(
        "wrong_scope_broader_parent",
        vec![f_active_inclusion],
        vec![f_broader_parent],
    ));
    all.push(scenario(
        "wrong_scope_other_parent",
        vec![f_active_inclusion],
        vec![f_other_parent],
    ));
    all.push(scenario(
        "wrong_scope_filtered_child",
        vec![f_active_inclusion],
        vec![f_filtered_child],
    ));
    all.push(scenario(
        "wrong_scope_narrower_parent",
        vec![f_active_inclusion],
        vec![f_narrower_parent],
    ));
    all.push(scenario(
        "equivalent_parent_key_not_null",
        vec![f_active_inclusion],
        vec![f_parent_key_not_null],
    ));
    // SQL matching already exempts null child keys, even without an explicit guard.
    all.push(scenario(
        "explicit_child_key_not_null",
        vec![f_guarded_inclusion],
        vec![f_guarded_inclusion],
    ));
    all.push(scenario(
        "unscoped_control",
        vec![f_unscoped_inclusion],
        vec![f_unscoped_inclusion],
    ));
    all.push(scenario(
        "unscoped_check_for_scoped_obligation",
        vec![f_active_inclusion],
        vec![f_unscoped_inclusion],
    ));
    // Model rename, schema move and an explicit `ref("schema", "name")`.
    let names = Names::renamed();
    all.push(Scenario {
        name: "renamed_models",
        orders: single_orders(names.orders_key),
        customers: single_customers(names.customers_key),
        names,
        intended: vec![f_active_inclusion],
        planned: vec![f_active_inclusion],
        disabled: Disabled::No,
    });
    // A check kind that round-trips as generated, to prove the harness itself.
    let mut control = scenario(
        "control_unique_active_customers",
        vec![f_unique_active],
        vec![f_unique_active],
    );
    control.orders = single_orders(control.names.orders_key);
    all.push(control);
    all
}

// ------------------------------------------------------------------ the run

/// Adds the `disabled` setting after the generated `type: "assertion",` line.
fn with_disabled(source: &str, disabled: Disabled) -> String {
    let setting = match disabled {
        Disabled::No => return source.to_owned(),
        Disabled::Yes => "  disabled: true,\n",
        Disabled::Computed => "  disabled: vars.off,\n",
    };
    source.replacen(
        "  type: \"assertion\",\n",
        &format!("  type: \"assertion\",\n{setting}"),
        1,
    )
}

fn target_key(t: &kumosql::pipeline::Target) -> String {
    format!("{}.{}.{}", t.database, t.schema, t.name)
}

#[derive(Debug, Default)]
struct Witnesses {
    /// The generated query's emptiness differs from `Fact::holds_in` of the fact it was made from.
    generation: Option<String>,
    /// The loaded query's emptiness differs from the generated query's.
    loading: Option<String>,
    /// The assertion passes but a recovered fact fails: the miner stated more than was checked.
    strengthening: Option<String>,
    /// Recovered facts hold but the intended obligation fails.
    recovered_does_not_imply_intended: Option<String>,
    /// The intended obligation holds but a recovered fact fails.
    intended_does_not_imply_recovered: Option<String>,
}

#[derive(Debug)]
struct Run {
    instances: usize,
    /// Structural problems of the generated SQLX as loaded (layer 2).
    sqlx_issues: Vec<String>,
    mined: Vec<MinedFact>,
    declined: BTreeSet<&'static str>,
    status: BTreeSet<String>,
    w: Witnesses,
    /// Every intended fact id is admitted (contractual policy) from the mined evidence.
    intended_admitted_by_id: bool,
    intended_ids: Vec<FactId>,
    /// How many of the recovered facts the contractual admission policy admits (evidence that
    /// is disabled or possibly disabled is ignored).
    admitted_recovered: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Outcome {
    /// Layer 1: generated SQL does not mean its fact.
    GenerationDiverges,
    /// Layer 2: the loaded project is not what was generated.
    SqlxLoading,
    /// Layer 3: a recovered fact is stronger than the assertion.
    Strengthens,
    /// Layer 3: nothing recovered.
    Declined,
    /// Recovered facts and the intended obligation agree on every instance tried.
    Equivalent,
    /// Intended implies recovered, not the reverse: recovered is weaker.
    Weaker,
    /// Recovered implies intended, not the reverse: recovered is stronger than needed, but sound.
    Stronger,
    Incomparable,
}

impl Run {
    fn outcome(&self) -> Outcome {
        if self.w.generation.is_some() {
            return Outcome::GenerationDiverges;
        }
        if self.w.loading.is_some() || !self.sqlx_issues.is_empty() {
            return Outcome::SqlxLoading;
        }
        if self.w.strengthening.is_some() {
            return Outcome::Strengthens;
        }
        if self.mined.is_empty() {
            return Outcome::Declined;
        }
        match (
            self.w.recovered_does_not_imply_intended.is_some(),
            self.w.intended_does_not_imply_recovered.is_some(),
        ) {
            (false, false) => Outcome::Equivalent,
            (true, false) => Outcome::Weaker,
            (false, true) => Outcome::Stronger,
            (true, true) => Outcome::Incomparable,
        }
    }

    fn exact(&self) -> bool {
        self.intended_admitted_by_id
    }
}

fn project_files(s: &Scenario, assertions: &[(String, String)]) -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();
    files.insert(
        "workflow_settings.yaml".to_owned(),
        "defaultProject: p\ndefaultDataset: d\n".to_owned(),
    );
    files.insert(
        s.names.orders_file.to_owned(),
        format!(
            "config {{ {} }}\nSELECT 1 AS order_id, 1 AS customer_id, 'e' AS region, 'open' AS order_status",
            s.names.orders_config
        ),
    );
    files.insert(
        s.names.customers_file.to_owned(),
        format!(
            "config {{ {} }}\nSELECT 1 AS customer_id, 'e' AS region, 'active' AS status",
            s.names.customers_config
        ),
    );
    for (name, source) in assertions {
        files.insert(format!("definitions/{name}"), source.clone());
    }
    files
}

fn run(s: &Scenario) -> Run {
    let n = &s.names;
    // --- generate (layer 1 inputs)
    let mut options = CheckOptions::new();
    if let Some(r) = &n.orders_ref {
        options = options.bind(n.orders_logical, r.clone());
    }
    if let Some(r) = &n.customers_ref {
        options = options.bind(n.customers_logical, r.clone());
    }
    // the same fact written with project keys, and the options that write its SQL with the keys
    let key_options = CheckOptions::new();
    let mut assertions = Vec::new();
    let mut planned_keyed = Vec::new();
    let mut generated_sql = Vec::new();
    let mut sqlx_issues = Vec::new();
    for build in &s.planned {
        let logical = build(n.orders_logical, n.customers_logical);
        let keyed = build(n.orders_key, n.customers_key);
        let a = dataform_assertion(&logical, &options).expect("the fact has a Dataform check");
        let v = violation_sql(&keyed, &key_options).expect("the fact has a SQL check");
        assertions.push((a.file_name.clone(), with_disabled(&a.source, s.disabled)));
        planned_keyed.push(keyed);
        generated_sql.push(v.sql);
    }

    // --- load (layer 2)
    let files = project_files(s, &assertions);
    let pipeline: Pipeline = load_from_files(&files, None).expect("the project loads");
    if !pipeline.diagnostics.is_empty() {
        sqlx_issues.push(format!(
            "loader diagnostics: {}",
            pipeline.diagnostics.len()
        ));
    }
    for key in [n.orders_key, n.customers_key] {
        if !pipeline.models.contains_key(key) {
            sqlx_issues.push(format!("model {key} was not loaded under that key"));
        }
    }
    let mut loaded_sql = Vec::new();
    let mut assertion_keys = Vec::new();
    for (file_name, _) in &assertions {
        let stem = file_name.trim_end_matches(".sqlx");
        match pipeline.models.values().find(|m| m.name == stem) {
            None => sqlx_issues.push(format!("assertion {stem} was not loaded")),
            Some(m) => {
                if m.kind != ModelKind::Assertion {
                    sqlx_issues.push(format!("{stem} loaded as {:?}", m.kind));
                }
                let deps: BTreeSet<String> = m.dependencies.iter().map(target_key).collect();
                let want: BTreeSet<String> = [n.orders_key, n.customers_key]
                    .iter()
                    .map(|k| (*k).to_owned())
                    .collect();
                // every relation the check names is a declared dependency, and nothing else is
                let named: BTreeSet<String> = want
                    .iter()
                    .filter(|k| m.sql.contains(&format!("`{k}`")))
                    .cloned()
                    .collect();
                if deps != named {
                    sqlx_issues.push(format!("{stem}: dependencies {deps:?} but reads {named:?}"));
                }
                let want_disabled = s.disabled == Disabled::Yes;
                if m.disabled != want_disabled && s.disabled != Disabled::Computed {
                    sqlx_issues.push(format!("{stem}: disabled is {}", m.disabled));
                }
                loaded_sql.push(m.sql.trim().to_owned());
                assertion_keys.push(
                    pipeline
                        .models
                        .iter()
                        .find(|(_, mm)| mm.name == stem)
                        .map(|(k, _)| k.clone())
                        .unwrap(),
                );
            }
        }
    }
    // the SQLX must load to exactly the generated query (refs resolved)
    for (g, l) in generated_sql.iter().zip(&loaded_sql) {
        if g.trim() != l.as_str() {
            sqlx_issues.push("loaded SQL text differs from the generated query".to_owned());
        }
    }

    // --- mine (layer 3)
    let report = mine_pipeline(&pipeline);
    let mined: Vec<MinedFact> = report
        .mined
        .iter()
        .filter(|m| assertion_keys.contains(&m.origin.model))
        .cloned()
        .collect();
    let declined: BTreeSet<&'static str> = report
        .unmined
        .iter()
        .filter(|u| assertion_keys.contains(&u.model))
        .map(|u| u.code.as_str())
        .collect();
    let status: BTreeSet<String> = mined.iter().map(|m| format!("{:?}", m.status)).collect();
    let intended: Vec<Fact> = s
        .intended
        .iter()
        .map(|b| b(n.orders_key, n.customers_key))
        .collect();
    let intended_ids: Vec<FactId> = intended.iter().map(Fact::id).collect();
    let (graph, evidence) = report.graph().expect("mined facts form a graph");
    let admitted = admit(
        &graph,
        &evidence,
        SelectionPolicy::contractual(),
        &AdmissionContext::new(),
    )
    .admitted();
    let intended_admitted_by_id =
        !intended_ids.is_empty() && intended_ids.iter().all(|id| admitted.contains(id));
    let admitted_recovered = mined.iter().filter(|m| admitted.contains(&m.id)).count();
    let recovered: Vec<&Fact> = mined.iter().map(|m| &m.fact).collect();

    // --- compare on every instance
    let mut w = Witnesses::default();
    let mut instances = 0usize;
    for_each_instance(&s.orders, &s.customers, |inst, db| {
        instances += 1;
        let planned_holds = planned_keyed.iter().all(|f| f.holds_in(inst).unwrap());
        let gen_pass = generated_sql.iter().all(|q| {
            evaluate_sql(q, db)
                .expect("generated SQL evaluates")
                .rows
                .is_empty()
        });
        // Evaluate every assertion even after a sibling fails. A failing non-null
        // check could otherwise mask an inclusion that wrongly implies non-null.
        let mut loaded_pass = true;
        for (key, q) in assertion_keys.iter().zip(&loaded_sql) {
            let passes = evaluate_sql(q, db)
                .expect("loaded SQL evaluates")
                .rows
                .is_empty();
            loaded_pass &= passes;
            if !passes || w.strengthening.is_some() {
                continue;
            }
            if let Some(m) = mined
                .iter()
                .find(|m| &m.origin.model == key && !m.fact.holds_in(inst).unwrap())
            {
                w.strengthening = Some(format!("{key} passes but {:?} fails on {inst:?}", m.id));
            }
        }
        let intended_holds = intended.iter().all(|f| f.holds_in(inst).unwrap());
        let recovered_holds = recovered.iter().all(|f| f.holds_in(inst).unwrap());
        let note = || format!("{inst:?}");
        let set = |slot: &mut Option<String>, hit: bool| {
            if hit && slot.is_none() {
                *slot = Some(note());
            }
        };
        set(&mut w.generation, gen_pass != planned_holds);
        set(&mut w.loading, loaded_pass != gen_pass);
        set(&mut w.strengthening, loaded_pass && !recovered_holds);
        set(
            &mut w.recovered_does_not_imply_intended,
            recovered_holds && !intended_holds,
        );
        set(
            &mut w.intended_does_not_imply_recovered,
            intended_holds && !recovered_holds,
        );
    });

    Run {
        instances,
        sqlx_issues,
        mined,
        declined,
        status,
        w,
        intended_admitted_by_id,
        admitted_recovered,
        intended_ids,
    }
}

// ------------------------------------------------------------------ the matrix

/// Runs a single named scenario and verifies the shared Layer 1/2/3 invariants:
/// - Layer 1: generated SQL matches `Fact::holds_in` over a non-vacuous domain.
/// - Layer 2: generated SQLX loads to the same query without structural issues.
/// - Layer 3: recovered facts never strengthen what the assertion actually checks.
fn run_checked(name: &str) -> Run {
    let s = scenarios()
        .into_iter()
        .find(|s| s.name == name)
        .unwrap_or_else(|| panic!("no scenario {name}"));
    let r = run(&s);
    assert!(
        r.instances > 1,
        "{name}: the bounded domain must not be vacuous"
    );
    assert!(
        r.w.generation.is_none(),
        "GENERATION: {name} diverges from Fact::holds_in on {:?}",
        r.w.generation
    );
    assert!(
        r.sqlx_issues.is_empty(),
        "SQLX LOADING: {name}: {:?}",
        r.sqlx_issues
    );
    assert!(
        r.w.loading.is_none(),
        "SQLX LOADING: {name} loaded SQL passes/fails differently on {:?}",
        r.w.loading
    );
    assert!(
        r.w.strengthening.is_none(),
        "MINING STRENGTHENS: {name} on instance {:?}",
        r.w.strengthening
    );
    r
}

fn assert_exact_roundtrip(name: &str) {
    let r = run_checked(name);
    assert!(r.declined.is_empty(), "{name}: declined {:?}", r.declined);
    assert_eq!(r.outcome(), Outcome::Equivalent, "{name}");
    assert!(
        r.exact(),
        "{name}: obligation ids {:?} not admitted",
        r.intended_ids
    );
    assert_eq!(r.status, BTreeSet::from(["Enabled".to_owned()]), "{name}");
}

fn assert_disabled(name: &str, status: &str) {
    let r = run_checked(name);
    assert_eq!(r.outcome(), Outcome::Equivalent, "{name}");
    assert_eq!(r.status, BTreeSet::from([status.to_owned()]), "{name}");
    assert!(!r.mined.is_empty(), "{name}");
    assert_eq!(r.admitted_recovered, 0, "{name}: nothing may be admitted");
    assert!(!r.exact(), "{name}");
}

fn assert_wrong_scope(name: &str, outcome: Outcome) {
    let r = run_checked(name);
    assert_eq!(r.outcome(), outcome, "{name}");
    assert!(
        r.w.recovered_does_not_imply_intended.is_some(),
        "{name}: must have a witness that the recovered facts do not give the obligation"
    );
    assert!(!r.exact(), "{name}");
}

// ------------------------------------------------------------------ invariants

#[test]
fn all_scenarios_are_covered_by_dedicated_tests() {
    let covered: BTreeSet<&str> = [
        "active_inclusion",
        "nullable_child_pair",
        "nullable_child_null_safe",
        "composite_filtered_parent",
        "unscoped_control",
        "renamed_models",
        "control_unique_active_customers",
        "disabled_assertion",
        "computed_disabled_assertion",
        "wrong_scope_broader_parent",
        "wrong_scope_other_parent",
        "wrong_scope_filtered_child",
        "wrong_scope_narrower_parent",
        "unscoped_check_for_scoped_obligation",
        "equivalent_parent_key_not_null",
        "explicit_child_key_not_null",
    ]
    .into_iter()
    .collect();
    let defined: BTreeSet<&str> = scenarios().iter().map(|s| s.name).collect();
    assert_eq!(defined, covered);
}

#[test]
fn roundtrip_active_inclusion() {
    assert_exact_roundtrip("active_inclusion");
}

#[test]
fn roundtrip_nullable_child_pair() {
    assert_exact_roundtrip("nullable_child_pair");
}

#[test]
fn roundtrip_nullable_child_null_safe() {
    assert_exact_roundtrip("nullable_child_null_safe");
}

#[test]
fn roundtrip_composite_filtered_parent() {
    assert_exact_roundtrip("composite_filtered_parent");
}

#[test]
fn roundtrip_unscoped_control() {
    assert_exact_roundtrip("unscoped_control");
}

#[test]
fn roundtrip_renamed_models() {
    assert_exact_roundtrip("renamed_models");
}

#[test]
fn roundtrip_control_unique_active_customers() {
    assert_exact_roundtrip("control_unique_active_customers");
}

#[test]
fn disabled_assertion_keeps_facts_but_not_admission() {
    assert_disabled("disabled_assertion", "Disabled");
}

#[test]
fn computed_disabled_assertion_keeps_facts_but_not_admission() {
    assert_disabled("computed_disabled_assertion", "Unknown");
}

#[test]
fn wrong_scope_broader_parent_does_not_discharge() {
    assert_wrong_scope("wrong_scope_broader_parent", Outcome::Weaker);
}

#[test]
fn wrong_scope_other_parent_does_not_discharge() {
    assert_wrong_scope("wrong_scope_other_parent", Outcome::Incomparable);
}

#[test]
fn wrong_scope_filtered_child_does_not_discharge() {
    assert_wrong_scope("wrong_scope_filtered_child", Outcome::Weaker);
}

#[test]
fn unscoped_check_for_scoped_obligation_does_not_discharge() {
    assert_wrong_scope("unscoped_check_for_scoped_obligation", Outcome::Weaker);
}

#[test]
fn wrong_scope_narrower_parent_is_stronger_but_not_exact() {
    let narrower = run_checked("wrong_scope_narrower_parent");
    assert_eq!(narrower.outcome(), Outcome::Stronger);
    assert!(narrower.w.recovered_does_not_imply_intended.is_none());
    assert!(!narrower.exact());
}

/// The identity limit: a parent scope that adds `customer_id IS NOT NULL` means the same as the
/// obligation (an SQL-matching inclusion never matches a `NULL` parent key) but is written
/// differently, so it is a different `FactId` and is not admitted as the obligation.
#[test]
fn an_equivalent_but_differently_written_scope_is_a_different_fact() {
    let r = run_checked("equivalent_parent_key_not_null");
    assert_eq!(r.outcome(), Outcome::Equivalent);
    assert!(r.declined.is_empty());
    assert!(!r.exact());
}

#[test]
fn explicit_sql_child_guard_round_trips_to_the_unscoped_id() {
    let r = run_checked("explicit_child_key_not_null");
    let names = Names::plain();
    let unscoped_id = f_unscoped_inclusion(names.orders_key, names.customers_key).id();
    assert_eq!(r.outcome(), Outcome::Equivalent);
    assert!(r.declined.is_empty());
    assert_eq!(r.mined.len(), 1);
    assert_eq!(r.mined[0].id, unscoped_id);
    assert_ne!(r.mined[0].id, r.intended_ids[0]);
    assert_eq!(r.admitted_recovered, 1);
    assert!(!r.exact());
}
