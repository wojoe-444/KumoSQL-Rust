//! Column lineage through tables the loaded job history only changes with `UPDATE`, `MERGE` or
//! `DELETE`. The statement text says where each value comes from, so the trace must reach it:
//! through aliases, joins, subqueries, script variables, struct fields, unqualified names (the
//! job's default dataset) and chains of such tables. What the text cannot say is reported as such:
//! a column no loaded writer sets, or one set from its own earlier value, ends at
//! `SourceEnd::PriorValues` (its values predate the history), and a `DELETE` alone writes no
//! values (`no_producer`), without either being a gap of the table's writers.

use kumosql_pipeline::job_sql::{parse_job_history_str, with_jobs, JobSet};
use kumosql_pipeline::loader::parse_information_schema_columns_str;
use kumosql_pipeline::*;
use serde_json::{json, Value};

const T0: &str = "2026-11-01T06:00:00Z";
const T1: &str = "2026-11-02T06:00:00Z";
const T2: &str = "2026-11-03T06:00:00Z";

fn destination(table: &str) -> Value {
    let p: Vec<&str> = table.split('.').collect();
    json!({"projectId": p[0], "datasetId": p[1], "tableId": p[2]})
}

/// A job-history row of project `proj`.
fn job(id: &str, kind: &str, table: Option<&str>, query: &str, created: &str) -> Value {
    json!({"job_id": id, "creation_time": created, "project_id": "proj", "statement_type": kind,
           "destination_table": table.map(destination), "query": query})
}

fn history(rows: Vec<Value>) -> JobSet {
    parse_job_history_str(&Value::Array(rows).to_string(), "jobs.json").unwrap()
}

/// The project: one model, `proj.mart.out`, that runs `reader`.
fn reader(sql: &str) -> Pipeline {
    Pipeline::from_sql([("proj.mart.out", sql)])
}

fn joined_with(base: Pipeline, rows: Vec<Value>) -> Pipeline {
    with_jobs(&base, &[history(rows)])
}

fn joined(rows: Vec<Value>, sql: &str) -> Pipeline {
    joined_with(reader(sql), rows)
}

fn roots() -> RootSet {
    RootSet::from_patterns(["proj.raw.*"])
}

fn trace(p: &Pipeline, table: &str, column: &str) -> ColumnTrace {
    p.trace_column_with(
        &ColumnRef::new(table, column),
        &TraceOptions::new().with_roots(roots()),
    )
}

fn out(p: &Pipeline, column: &str) -> ColumnTrace {
    trace(p, "proj.mart.out", column)
}

/// `table.column=end` for every end of the trace, sorted.
fn ends(t: &ColumnTrace) -> Vec<String> {
    let mut found: Vec<String> = t
        .ends
        .iter()
        .map(|(c, e)| format!("{c}={}", e.code()))
        .collect();
    found.sort();
    found
}

/// Asserts the trace ends exactly at the `expected` roots and is complete.
fn assert_reaches(t: &ColumnTrace, expected: &[&str]) {
    let want: Vec<String> = expected.iter().map(|e| format!("{e}=root")).collect();
    assert_eq!(ends(t), want, "unknown: {:?}", t.unknown);
    assert!(t.complete(), "unknown: {:?}", t.unknown);
}

fn codes(p: &Pipeline, code: &str) -> Vec<String> {
    p.all_diagnostics()
        .iter()
        .filter(|d| d.code == code)
        .map(|d| d.model.clone())
        .collect()
}

/// The table's writers are all traced and it is produced: it is not a gap of its own.
fn assert_writers_traced(p: &Pipeline, table: &str) {
    let report = p.table_writers(table).expect("job writers");
    assert!(report.complete(), "{:?}", report.untraced);
    let status = &p.table_statuses(&roots())[table];
    assert_eq!(status.kind, TableStatusKind::Produced, "{status:?}");
    assert!(codes(p, "job_sql_unread").is_empty());
    assert!(codes(p, "job_writer_untraced").is_empty());
}

// ------------------------------------------------------------------------ UPDATE ... FROM

#[test]
fn an_update_with_an_alias_and_a_join_of_two_tables_reaches_both() {
    let p = joined(
        vec![job(
            "u1",
            "UPDATE",
            Some("proj.s.t"),
            "UPDATE `proj.s.t` t SET amount = a.total + b.fee FROM `proj.raw.a` a \
             JOIN `proj.raw.b` b ON a.k = b.k WHERE t.id = a.id",
            T0,
        )],
        "SELECT amount FROM `proj.s.t`",
    );
    assert_reaches(&out(&p, "amount"), &["proj.raw.a.total", "proj.raw.b.fee"]);
    assert_writers_traced(&p, "proj.s.t");
}

#[test]
fn an_update_from_three_comma_joined_tables_reaches_the_ones_it_reads() {
    let p = joined(
        vec![job(
            "u1",
            "UPDATE",
            Some("proj.s.t"),
            "UPDATE `proj.s.t` AS t SET amount = a.total * c.rate \
             FROM `proj.raw.a` a, `proj.raw.b` b, `proj.raw.c` c \
             WHERE t.id = a.id AND a.k = b.k AND b.cur = c.cur",
            T0,
        )],
        "SELECT amount FROM `proj.s.t`",
    );
    assert_reaches(&out(&p, "amount"), &["proj.raw.a.total", "proj.raw.c.rate"]);
}

#[test]
fn an_update_from_a_subquery_and_from_a_nested_with_reaches_the_root() {
    for from in [
        "(SELECT id, SUM(total) AS total FROM `proj.raw.a` GROUP BY id) x",
        "(WITH agg AS (SELECT id, SUM(total) AS total FROM `proj.raw.a` GROUP BY id) \
          SELECT agg.id, agg.total FROM agg JOIN `proj.raw.b` b ON agg.id = b.id) x",
    ] {
        let p = joined(
            vec![job(
                "u1",
                "UPDATE",
                Some("proj.s.t"),
                &format!("UPDATE `proj.s.t` t SET amount = x.total FROM {from} WHERE t.id = x.id"),
                T0,
            )],
            "SELECT amount FROM `proj.s.t`",
        );
        assert_reaches(&out(&p, "amount"), &["proj.raw.a.total"]);
    }
}

#[test]
fn an_update_from_unnest_and_a_correlated_subquery_reach_the_root() {
    let p = joined(
        vec![job(
            "u1",
            "UPDATE",
            Some("proj.s.t"),
            "UPDATE `proj.s.t` t SET amount = x.v FROM `proj.raw.src` r, UNNEST(r.vals) AS x \
             WHERE t.id = r.oid",
            T0,
        )],
        "SELECT amount FROM `proj.s.t`",
    );
    assert_reaches(&out(&p, "amount"), &["proj.raw.src.vals.v"]);
    let p = joined(
        vec![job(
            "u1",
            "UPDATE",
            Some("proj.s.t"),
            "UPDATE `proj.s.t` t SET amount = (SELECT SUM(r.total) FROM `proj.raw.src` r \
             WHERE r.oid = t.id) WHERE TRUE",
            T0,
        )],
        "SELECT amount FROM `proj.s.t`",
    );
    assert_reaches(&out(&p, "amount"), &["proj.raw.src.total"]);
}

#[test]
fn each_column_an_update_sets_comes_from_its_own_source() {
    let p = joined(
        vec![job(
            "u1",
            "UPDATE",
            Some("proj.s.t"),
            "UPDATE `proj.s.t` t SET amount = a.total, \
             fee = (SELECT MAX(f.fee) FROM `proj.raw.f` f WHERE f.id = t.id), status = 'done' \
             FROM `proj.raw.a` a WHERE t.id = a.id",
            T0,
        )],
        "SELECT amount, fee, status FROM `proj.s.t`",
    );
    assert_reaches(&out(&p, "amount"), &["proj.raw.a.total"]);
    assert_reaches(&out(&p, "fee"), &["proj.raw.f.fee"]);
    // a constant: complete, with nothing upstream
    assert_reaches(&out(&p, "status"), &[]);
}

#[test]
fn several_update_jobs_setting_different_columns_each_trace() {
    let p = joined(
        vec![
            job(
                "u1",
                "UPDATE",
                Some("proj.s.t"),
                "UPDATE `proj.s.t` t SET amount = a.total FROM `proj.raw.a` a WHERE t.id = a.id",
                T0,
            ),
            job(
                "u2",
                "UPDATE",
                Some("proj.s.t"),
                "UPDATE `proj.s.t` t SET fee = b.fee FROM `proj.raw.b` b WHERE t.id = b.id",
                T1,
            ),
        ],
        "SELECT amount, fee FROM `proj.s.t`",
    );
    assert_reaches(&out(&p, "amount"), &["proj.raw.a.total"]);
    assert_reaches(&out(&p, "fee"), &["proj.raw.b.fee"]);
    let report = p.table_writers("proj.s.t").unwrap();
    assert_eq!((report.writers_total, report.writers_traced), (2, 2));
}

#[test]
fn two_updates_in_one_script_and_a_script_read_from_its_child_job_trace() {
    let p = joined(
        vec![job(
            "sc",
            "SCRIPT",
            None,
            "UPDATE `proj.s.t` t SET amount = a.total FROM `proj.raw.a` a WHERE t.id = a.id;\n\
             UPDATE `proj.s.t` t SET fee = b.fee FROM `proj.raw.b` b WHERE t.id = b.id;",
            T0,
        )],
        "SELECT amount, fee FROM `proj.s.t`",
    );
    assert_reaches(&out(&p, "amount"), &["proj.raw.a.total"]);
    assert_reaches(&out(&p, "fee"), &["proj.raw.b.fee"]);
    let update = "UPDATE `proj.s.t` t SET amount = a.total FROM `proj.raw.a` a WHERE t.id = a.id";
    let mut child = job("sc_1", "UPDATE", Some("proj.s.t"), update, T0);
    child["parent_job_id"] = json!("sc");
    let p = joined(
        vec![job("sc", "SCRIPT", None, &format!("{update};"), T0), child],
        "SELECT amount FROM `proj.s.t`",
    );
    assert_reaches(&out(&p, "amount"), &["proj.raw.a.total"]);
}

// ------------------------------------------------------------------------ names

#[test]
fn an_unqualified_update_target_takes_the_dataset_of_the_jobs_destination() {
    let query = "UPDATE t SET amount = r.total FROM raw.src r WHERE t.id = r.id";
    let rows: Vec<Value> = vec![
        // the destination as the export's record, as `project:dataset.table` and as dotted text
        job("u1", "UPDATE", Some("proj.s.t"), query, T0),
        json!({"job_id": "u1", "creation_time": T0, "project_id": "proj",
               "statement_type": "UPDATE", "destination_table": "proj:s.t", "query": query}),
        json!({"job_id": "u1", "creation_time": T0, "project_id": "proj",
               "statement_type": "update", "destination_table": "proj.s.t", "query": query}),
        // the jobs API's own resource: its default dataset, no destination
        json!({"jobReference": {"jobId": "u1", "projectId": "proj"},
               "configuration": {"query": {"query": query,
                   "defaultDataset": {"projectId": "proj", "datasetId": "s"}}},
               "statistics": {"creationTime": "1761976800000",
                   "query": {"statementType": "UPDATE"}}}),
        // a default dataset given as text
        json!({"job_id": "u1", "creation_time": T0, "project_id": "proj",
               "statement_type": "UPDATE", "default_dataset": "proj:s", "query": query}),
    ];
    for row in rows {
        let p = joined(vec![row.clone()], "SELECT amount FROM `proj.s.t`");
        assert!(p.models.contains_key("proj.s.t"), "{row}");
        assert!(!p.models.contains_key("t"), "{row}");
        assert_reaches(&out(&p, "amount"), &["proj.raw.src.total"]);
        assert_writers_traced(&p, "proj.s.t");
    }
}

#[test]
fn every_spelling_of_the_target_names_one_table() {
    for target in ["s.t", "`s.t`", "`proj`.`s`.`t`", "`proj.s.t`", "proj.s.t"] {
        for dest in [Some("proj.s.t"), None] {
            let p = joined(
                vec![job(
                    "u1",
                    "UPDATE",
                    dest,
                    &format!(
                        "UPDATE {target} SET amount = r.total FROM `proj`.`raw`.`src` r \
                         WHERE t.id = r.id"
                    ),
                    T0,
                )],
                "SELECT amount FROM `proj.s.t`",
            );
            assert!(p.models.contains_key("proj.s.t"), "{target} {dest:?}");
            assert_reaches(&out(&p, "amount"), &["proj.raw.src.total"]);
        }
    }
}

#[test]
fn an_unqualified_source_resolves_through_the_default_dataset_and_on_to_its_writer() {
    let p = joined(
        vec![
            job(
                "i0",
                "INSERT",
                Some("proj.s.src2"),
                "INSERT INTO `proj.s.src2` (id, total) SELECT oid, total FROM `proj.raw.src`",
                T0,
            ),
            job(
                "u1",
                "UPDATE",
                Some("proj.s.t"),
                "UPDATE t SET amount = r.total FROM src2 r WHERE t.id = r.id",
                T1,
            ),
        ],
        "SELECT amount FROM `proj.s.t`",
    );
    let t = out(&p, "amount");
    assert_reaches(&t, &["proj.raw.src.total"]);
    let models: Vec<&str> = t.hops.iter().map(|h| h.model.as_str()).collect();
    assert_eq!(models, ["proj.mart.out", "proj.s.t", "proj.s.src2"]);
}

// ------------------------------------------------------------------------ script variables

#[test]
fn script_variables_in_an_update_are_read_as_the_values_the_script_gave_them() {
    let cases = [
        // SET from a query, read in the SET beside a FROM source
        (
            "DECLARE rate NUMERIC DEFAULT 1.0;\n\
             SET rate = (SELECT MAX(r.rate) FROM `proj.raw.rates` r);\n\
             UPDATE `proj.s.t` t SET amount = a.total * rate FROM `proj.raw.a` a WHERE t.id = a.id;",
            vec!["proj.raw.a.total=root", "proj.raw.rates.rate=root"],
        ),
        // a column named like the variable inside its own SET, from an unqualified table
        (
            "DECLARE rate NUMERIC;\n\
             SET rate = (SELECT MAX(rate) FROM raw.rates);\n\
             UPDATE `proj.s.t` t SET amount = a.total * rate FROM `proj.raw.a` a WHERE t.id = a.id;",
            vec!["proj.raw.a.total=root", "proj.raw.rates.rate=root"],
        ),
        // set in a branch: either value
        (
            "DECLARE rate NUMERIC DEFAULT (SELECT MIN(d.rate) FROM `proj.raw.defaults` d);\n\
             IF CURRENT_DATE() > '2026-01-01' THEN\n\
               SET rate = (SELECT MAX(r.rate) FROM `proj.raw.rates` r);\n\
             END IF;\n\
             UPDATE `proj.s.t` t SET amount = a.total * rate FROM `proj.raw.a` a WHERE t.id = a.id;",
            vec![
                "proj.raw.a.total=root",
                "proj.raw.defaults.rate=root",
                "proj.raw.rates.rate=root",
            ],
        ),
        // SET (a, b) = (SELECT ...): each its own item; a variable built from another
        (
            "DECLARE lo, hi, mid NUMERIC;\n\
             SET (lo, hi) = (SELECT AS STRUCT MIN(r.low), MAX(r.high) FROM `proj.raw.rates` r);\n\
             SET mid = hi * 2;\n\
             UPDATE `proj.s.t` t SET amount = a.total * mid FROM `proj.raw.a` a WHERE t.id = a.id;",
            vec!["proj.raw.a.total=root", "proj.raw.rates.high=root"],
        ),
    ];
    for (script, expected) in cases {
        let p = joined(
            vec![job("sc", "SCRIPT", None, script, T0)],
            "SELECT amount FROM `proj.s.t`",
        );
        let t = out(&p, "amount");
        assert_eq!(ends(&t), expected, "{script}");
        assert!(t.complete(), "{script}: {:?}", t.unknown);
    }
}

#[test]
fn a_variable_and_the_column_it_updates_both_trace() {
    let p = joined(
        vec![job(
            "sc",
            "SCRIPT",
            None,
            "DECLARE rate NUMERIC;\n\
             SET rate = (SELECT MAX(r.rate) FROM `proj.raw.rates` r);\n\
             UPDATE `proj.s.t` SET amount = amount * rate WHERE TRUE;",
            T0,
        )],
        "SELECT amount FROM `proj.s.t`",
    );
    // before: the variable was read as a column `rate` of the table
    assert_eq!(
        ends(&out(&p, "amount")),
        ["proj.raw.rates.rate=root", "proj.s.t.amount=prior_values"]
    );
}

#[test]
fn script_variables_in_insert_and_merge_are_read_the_same_way() {
    for statement in [
        "INSERT INTO `proj.s.t` (amount) SELECT a.total * rate FROM `proj.raw.a` a;",
        "MERGE `proj.s.t` T USING `proj.raw.a` a ON T.id = a.id \
         WHEN MATCHED THEN UPDATE SET amount = a.total * rate;",
    ] {
        let script = format!(
            "DECLARE rate NUMERIC DEFAULT 1.0;\n\
             SET rate = (SELECT MAX(r.rate) FROM `proj.raw.rates` r);\n{statement}"
        );
        let p = joined(
            vec![job("sc", "SCRIPT", None, &script, T0)],
            "SELECT amount FROM `proj.s.t`",
        );
        assert_reaches(
            &out(&p, "amount"),
            &["proj.raw.a.total", "proj.raw.rates.rate"],
        );
    }
}

#[test]
fn a_variable_a_call_may_set_is_left_as_written() {
    let script = "DECLARE rate NUMERIC DEFAULT 1.0;\n\
                  CALL `proj.ops.pick_rate`(rate);\n\
                  UPDATE `proj.s.t` t SET amount = a.total * rate FROM `proj.raw.a` a WHERE t.id = a.id;";
    let p = joined(
        vec![job("sc", "SCRIPT", None, script, T0)],
        "SELECT amount FROM `proj.s.t`",
    );
    // the value the CALL gives it is not known, so none is made up
    let writer = &p.table_writers("proj.s.t").unwrap().writers[0].writer;
    assert!(writer.sql.contains("rate"), "{}", writer.sql);
    assert!(!writer.sql.contains("1.0)"), "{}", writer.sql);
}

// ------------------------------------------------------------------------ values before the history

#[test]
fn a_column_no_writer_sets_ends_at_prior_values_and_the_set_one_traces() {
    let rows = vec![job(
        "u1",
        "UPDATE",
        Some("proj.s.t"),
        "UPDATE `proj.s.t` t SET amount = r.total FROM `proj.raw.src` r WHERE t.id = r.oid",
        T0,
    )];
    let sql = "SELECT amount, note FROM `proj.s.t`";
    let p = joined(rows.clone(), sql);
    assert_reaches(&out(&p, "amount"), &["proj.raw.src.total"]);
    let note = out(&p, "note");
    // before: unknown_column at the table, as if the reader named a column that does not exist
    assert_eq!(ends(&note), ["proj.s.t.note=prior_values"]);
    assert!(note.unknown.is_empty(), "{:?}", note.unknown);
    assert!(!note.complete());
    let gaps = note.incompleteness();
    assert_eq!(gaps.len(), 1);
    assert_eq!(gaps[0].kind, IncompleteKind::NoProducer);
    assert_eq!(gaps[0].reason, "prior_values");
    // the table itself is produced and every writer traced: not a gap of its own
    assert_writers_traced(&p, "proj.s.t");
    // traced from the table's own column too
    assert_eq!(
        ends(&trace(&p, "proj.s.t", "note")),
        ["proj.s.t.note=prior_values"]
    );

    // the warehouse lineage table says the same
    let table = LineageTableInputs::new()
        .with_job_history(history(rows))
        .with_project(reader(sql))
        .with_roots(roots())
        .build();
    let row = |column: &str| {
        table
            .columns
            .iter()
            .find(|r| r.table == "proj.mart.out" && r.column == column)
            .expect("a row for the reader's column")
    };
    assert!(!row("note").complete);
    let note_ends: Vec<EndKind> = row("note").ends.iter().map(|e| e.end).collect();
    assert_eq!(note_ends, [EndKind::PriorValues]);
    assert!(row("amount").complete, "{:?}", row("amount").incomplete);
}

#[test]
fn a_column_the_snapshot_lists_predates_the_history_and_one_it_does_not_is_unknown() {
    let snapshot = parse_information_schema_columns_str(
        "table_catalog,table_schema,table_name,column_name,ordinal_position,data_type\n\
         proj,s,t,id,1,INT64\nproj,s,t,amount,2,NUMERIC\nproj,s,t,note,3,STRING\n",
        "columns.csv",
    )
    .unwrap();
    let p = joined_with(
        reader("SELECT note, nope FROM `proj.s.t`").with_warehouse_schema(snapshot),
        vec![job(
            "u1",
            "UPDATE",
            Some("proj.s.t"),
            "UPDATE `proj.s.t` t SET amount = r.total FROM `proj.raw.src` r WHERE t.id = r.oid",
            T0,
        )],
    );
    assert_eq!(ends(&out(&p, "note")), ["proj.s.t.note=prior_values"]);
    // a column the table does not have is not made a value from before the history
    let nope = out(&p, "nope");
    assert!(ends(&nope).is_empty(), "{:?}", ends(&nope));
    assert!(!nope.complete());
}

#[test]
fn a_column_set_from_a_column_no_writer_sets_ends_there() {
    let p = joined(
        vec![job(
            "u1",
            "UPDATE",
            Some("proj.s.t"),
            "UPDATE `proj.s.t` SET note = reason WHERE TRUE",
            T0,
        )],
        "SELECT note FROM `proj.s.t`",
    );
    let t = out(&p, "note");
    assert_eq!(ends(&t), ["proj.s.t.reason=prior_values"]);
    assert!(t.unknown.is_empty(), "{:?}", t.unknown);
}

#[test]
fn a_column_set_from_its_own_value_also_ends_at_its_prior_values() {
    let p = joined(
        vec![job(
            "u1",
            "UPDATE",
            Some("proj.s.t"),
            "UPDATE `proj.s.t` SET amount = amount * 2 WHERE id > 0",
            T0,
        )],
        "SELECT amount FROM `proj.s.t`",
    );
    let t = out(&p, "amount");
    // before: complete with no end at all, hiding that the values come from before the history
    assert_eq!(ends(&t), ["proj.s.t.amount=prior_values"]);
    assert!(!t.complete());

    // CASE and COALESCE mixing the column itself with a source: both
    let p = joined(
        vec![job(
            "u1",
            "UPDATE",
            Some("proj.s.t"),
            "UPDATE `proj.s.t` t SET amount = CASE WHEN a.total IS NULL THEN t.amount \
             ELSE a.total END, fee = COALESCE(a.fee, t.fee) FROM `proj.raw.a` a WHERE t.id = a.id",
            T0,
        )],
        "SELECT amount, fee FROM `proj.s.t`",
    );
    assert_eq!(
        ends(&out(&p, "amount")),
        ["proj.raw.a.total=root", "proj.s.t.amount=prior_values"]
    );
    assert_eq!(
        ends(&out(&p, "fee")),
        ["proj.raw.a.fee=root", "proj.s.t.fee=prior_values"]
    );
    assert_writers_traced(&p, "proj.s.t");
}

#[test]
fn a_self_reference_in_a_table_a_loaded_writer_fills_is_not_a_prior_value() {
    // the INSERT adds the rows, so what the UPDATE reads of them is the INSERT's values
    let p = joined(
        vec![
            job(
                "i1",
                "INSERT",
                Some("proj.s.t"),
                "INSERT INTO `proj.s.t` (id, amount) SELECT oid, total FROM `proj.raw.src`",
                T0,
            ),
            job(
                "u1",
                "UPDATE",
                Some("proj.s.t"),
                "UPDATE `proj.s.t` SET amount = amount * 2 WHERE TRUE",
                T1,
            ),
        ],
        "SELECT amount FROM `proj.s.t`",
    );
    assert_reaches(&out(&p, "amount"), &["proj.raw.src.total"]);
    // as does a MERGE that inserts the rows it does not match
    let p = joined(
        vec![job(
            "m1",
            "MERGE",
            Some("proj.s.t"),
            "MERGE `proj.s.t` T USING `proj.raw.src` S ON T.id = S.oid \
             WHEN MATCHED THEN UPDATE SET amount = T.amount + S.total \
             WHEN NOT MATCHED THEN INSERT (id, amount) VALUES (S.oid, S.total)",
            T0,
        )],
        "SELECT amount FROM `proj.s.t`",
    );
    assert_reaches(&out(&p, "amount"), &["proj.raw.src.total"]);
}

// ------------------------------------------------------------------------ struct fields

#[test]
fn an_update_of_struct_fields_keeps_the_fields_it_does_not_set() {
    let p = joined(
        vec![job(
            "u1",
            "UPDATE",
            Some("proj.s.t"),
            "UPDATE `proj.s.t` t SET info.city = r.city, t.info.zip = r.zip \
             FROM `proj.raw.src` r WHERE t.id = r.id",
            T0,
        )],
        "SELECT info.city AS city, info.street AS street, info FROM `proj.s.t`",
    );
    let info = &p.explain_lineage()[&ColumnRef::new("proj.s.t", "info")];
    let sources: Vec<String> = info.sources.iter().map(|s| s.to_string()).collect();
    // both fields it sets (before, the second replaced the first), and the struct's own value
    // for the fields it keeps
    assert_eq!(
        sources,
        ["proj.raw.src.city", "proj.raw.src.zip", "proj.s.t.info"]
    );
    // a field read is not narrowed into the scalar it was set from (before: `src.city.city`);
    // fields of a STRUCT value are not traced one by one, so each read gets the whole struct's
    let expected = [
        "proj.raw.src.city=root",
        "proj.raw.src.zip=root",
        "proj.s.t.info=prior_values",
    ];
    for column in ["city", "street", "info"] {
        assert_eq!(ends(&out(&p, column)), expected, "{column}");
    }
}

// ------------------------------------------------------------------------ MERGE

#[test]
fn merge_forms_reach_the_root() {
    let cases = [
        // USING a subquery
        "MERGE `proj.s.t` T USING (SELECT oid, SUM(total) AS total FROM `proj.raw.src` GROUP BY oid) S \
         ON T.id = S.oid WHEN MATCHED THEN UPDATE SET amount = S.total \
         WHEN NOT MATCHED THEN INSERT (id, amount) VALUES (S.oid, S.total)",
        // a target alias, a qualified SET and a clause condition
        "MERGE INTO `proj.s.t` AS tgt USING `proj.raw.src` AS src ON tgt.id = src.oid \
         WHEN MATCHED AND src.total > 0 THEN UPDATE SET tgt.amount = src.total \
         WHEN NOT MATCHED THEN INSERT (id, amount) VALUES (src.oid, src.total)",
        // INSERT ROW from a subquery that names the target's columns
        "MERGE `proj.s.t` T USING (SELECT oid AS id, total AS amount FROM `proj.raw.src`) S \
         ON T.id = S.id WHEN NOT MATCHED THEN INSERT ROW",
        // NOT MATCHED BY SOURCE THEN DELETE beside an update
        "MERGE `proj.s.t` T USING `proj.raw.src` S ON T.id = S.oid \
         WHEN MATCHED THEN UPDATE SET amount = S.total WHEN NOT MATCHED BY SOURCE THEN DELETE",
    ];
    for merge in cases {
        let p = joined(
            vec![job("m1", "MERGE", Some("proj.s.t"), merge, T0)],
            "SELECT amount FROM `proj.s.t`",
        );
        assert_reaches(&out(&p, "amount"), &["proj.raw.src.total"]);
        assert_writers_traced(&p, "proj.s.t");
    }
}

#[test]
fn a_merge_update_when_not_matched_by_source_sets_a_constant() {
    let p = joined(
        vec![job(
            "m1",
            "MERGE",
            Some("proj.s.t"),
            "MERGE `proj.s.t` T USING `proj.raw.src` S ON T.id = S.oid \
             WHEN MATCHED THEN UPDATE SET amount = S.total, status = 'live' \
             WHEN NOT MATCHED BY SOURCE THEN UPDATE SET status = 'gone'",
            T0,
        )],
        "SELECT amount, status FROM `proj.s.t`",
    );
    assert_reaches(&out(&p, "amount"), &["proj.raw.src.total"]);
    assert_reaches(&out(&p, "status"), &[]);
}

const TARGET_COLUMNS: &str = "\
table_catalog,table_schema,table_name,column_name,ordinal_position,data_type
proj,s,t,id,1,INT64
proj,s,t,amount,2,NUMERIC
proj,raw,src,oid,1,INT64
proj,raw,src,total,2,NUMERIC
";

#[test]
fn a_merge_that_inserts_by_position_maps_to_the_targets_known_columns() {
    for merge in [
        "MERGE `proj.s.t` T USING `proj.raw.src` S ON T.id = S.oid \
         WHEN MATCHED THEN UPDATE SET amount = S.total \
         WHEN NOT MATCHED THEN INSERT VALUES (S.oid, S.total)",
        // INSERT ROW takes the source's columns by position: oid, total -> id, amount
        "MERGE `proj.s.t` T USING `proj.raw.src` S ON T.id = S.oid \
         WHEN NOT MATCHED THEN INSERT ROW",
    ] {
        let snapshot = parse_information_schema_columns_str(TARGET_COLUMNS, "columns.csv").unwrap();
        let p = joined_with(
            reader("SELECT id, amount FROM `proj.s.t`").with_warehouse_schema(snapshot),
            vec![job("m1", "MERGE", Some("proj.s.t"), merge, T0)],
        );
        assert_reaches(&out(&p, "amount"), &["proj.raw.src.total"]);
        assert_reaches(&out(&p, "id"), &["proj.raw.src.oid"]);
        assert_writers_traced(&p, "proj.s.t");
    }
    // without the target's columns the positions cannot be read, and the writer says so
    let p = joined(
        vec![job(
            "m1",
            "MERGE",
            Some("proj.s.t"),
            "MERGE `proj.s.t` T USING `proj.raw.src` S ON T.id = S.oid \
             WHEN NOT MATCHED THEN INSERT VALUES (S.oid, S.total)",
            T0,
        )],
        "SELECT amount FROM `proj.s.t`",
    );
    assert!(!out(&p, "amount").complete());
    let report = p.table_writers("proj.s.t").unwrap();
    assert_eq!(report.untraced.len(), 1);
    assert_eq!(report.untraced[0].reason, WriterGap::NotTraced);
}

// ------------------------------------------------------------------------ DELETE

#[test]
fn a_delete_beside_an_update_is_row_scope_and_the_update_traces() {
    let p = joined(
        vec![
            job(
                "d1",
                "DELETE",
                Some("proj.s.t"),
                "DELETE FROM `proj.s.t` WHERE amount < 0",
                T0,
            ),
            job(
                "u1",
                "UPDATE",
                Some("proj.s.t"),
                "UPDATE `proj.s.t` t SET amount = r.total FROM `proj.raw.src` r WHERE t.id = r.oid",
                T1,
            ),
        ],
        "SELECT amount FROM `proj.s.t`",
    );
    assert_reaches(&out(&p, "amount"), &["proj.raw.src.total"]);
    // before: the DELETE job was reported as SQL that could not be read
    assert_writers_traced(&p, "proj.s.t");
    let report = p.table_writers("proj.s.t").unwrap();
    let delete = report
        .writers
        .iter()
        .find(|w| w.writer.statement_kind == "delete")
        .expect("the DELETE is a writer");
    assert_eq!(delete.writer.row_scope.len(), 1);
    assert_eq!(delete.writer.row_scope[0].kind, RowScopeKind::Delete);
}

#[test]
fn a_table_only_deleted_from_ends_at_no_producer_without_a_writer_gap() {
    let p = joined(
        vec![job(
            "d1",
            "DELETE",
            Some("proj.s.t"),
            "DELETE FROM `proj.s.t` WHERE amount < 0",
            T0,
        )],
        "SELECT amount FROM `proj.s.t`",
    );
    let t = out(&p, "amount");
    assert_eq!(ends(&t), ["proj.s.t.amount=no_producer"]);
    assert!(t.unknown.is_empty(), "{:?}", t.unknown);
    // the DELETE was read: it is not SQL that could not be read
    assert!(
        codes(&p, "job_sql_unread").is_empty(),
        "{:?}",
        p.diagnostics
    );
    assert!(p.table_writers("proj.s.t").unwrap().complete());
    // nothing loaded writes its values: not `produced`, and the DELETE is still listed
    let status = &p.table_statuses(&roots())["proj.s.t"];
    assert_eq!(status.kind, TableStatusKind::NoWriterInWindow);
    assert_eq!(status.writers.len(), 1);
    assert!(status.writers[0].traced);
    assert!(!status.has_writer());
}

// ------------------------------------------------------------------------ chains

#[test]
fn a_chain_of_tables_only_updated_and_merged_reaches_the_root() {
    let p = joined(
        vec![
            job(
                "m1",
                "MERGE",
                Some("proj.s.b"),
                "MERGE `proj.s.b` B USING `proj.raw.src` S ON B.id = S.oid \
                 WHEN MATCHED THEN UPDATE SET total = S.total \
                 WHEN NOT MATCHED THEN INSERT (id, total) VALUES (S.oid, S.total)",
                T0,
            ),
            job(
                "u1",
                "UPDATE",
                Some("proj.s.a"),
                "UPDATE a SET amount = b.total FROM b WHERE a.id = b.id",
                T1,
            ),
            job(
                "u2",
                "UPDATE",
                Some("proj.s.c"),
                "UPDATE `proj.s.c` c SET amount = a.amount * 2 FROM `proj.s.a` a WHERE c.id = a.id",
                T2,
            ),
        ],
        "SELECT amount FROM `proj.s.c`",
    );
    let t = out(&p, "amount");
    assert_reaches(&t, &["proj.raw.src.total"]);
    let models: Vec<&str> = t.hops.iter().map(|h| h.model.as_str()).collect();
    assert_eq!(
        models,
        ["proj.mart.out", "proj.s.c", "proj.s.a", "proj.s.b"]
    );
    let jobs: Vec<Option<&str>> = t.hops.iter().map(|h| h.job_id.as_deref()).collect();
    assert_eq!(jobs, [None, Some("u2"), Some("u1"), Some("m1")]);
}
