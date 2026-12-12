use kumosql_prover::{
    certificate::{record, replay, Certificate, Premise, ReplayError, Rule},
    ProveOptions, ProverSchema, TableSchema,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const JOIN: &str =
    "SELECT o.id FROM orders o LEFT JOIN (SELECT k FROM dim GROUP BY k) d ON o.k = d.k";
const SCAN: &str = "SELECT o.id FROM orders o";
const FILTER: &str = "SELECT id FROM orders WHERE k > 10 AND k > 5";
const SIMPLE: &str = "SELECT id FROM orders WHERE k > 10";
const FIXTURE: &str = include_str!("fixtures/grouped_left_certificate.json");

const GROUP: &str = "SELECT k FROM orders GROUP BY k";
const DISTINCT: &str = "SELECT DISTINCT k FROM orders";

#[test]
fn group_distinct_rechecks_every_field_in_both_directions() {
    use kumosql_prover::certificate::group_distinct as gd;
    let opts = options();
    for (before, after) in [(GROUP, DISTINCT), (DISTINCT, GROUP)] {
        let cert = gd::record(before, after, &opts).unwrap();
        gd::replay(&cert, before, after, &opts).unwrap();
        assert!(gd::replay(&cert, after, before, &opts).is_err());
        assert!(gd::replay(&cert, &format!(" {before}"), after, &opts).is_err());
        let mut changed = opts.clone();
        changed.compare_names = !opts.compare_names;
        assert!(gd::replay(&cert, before, after, &changed).is_err());
        let encoded = serde_json::to_value(cert).unwrap();
        assert_eq!(encoded["group_column"], 1);
        let decoded = serde_json::from_str(&encoded.to_string()).unwrap();
        gd::replay(&decoded, before, after, &opts).unwrap();
        let mut wrapped = encoded.clone();
        let direction = encoded["direction"].as_str().unwrap();
        wrapped["direction"] = json!({(direction): null});
        assert!(serde_json::from_str::<gd::Certificate>(&wrapped.to_string()).is_err());
        let mut wrong = encoded.clone();
        for field in ["group_column", "before_column", "after_column"] {
            wrong[field] = json!(0);
        }
        let forged = serde_json::from_value(wrong).unwrap();
        assert_eq!(
            gd::replay(&forged, before, after, &opts),
            Err(ReplayError::Invalid)
        );
        for (field, value) in encoded.as_object().unwrap() {
            let mut altered = encoded.clone();
            altered[field] = match value {
                Value::Bool(flag) => json!(!flag),
                Value::Number(_) => json!(99),
                Value::String(text) if text == "GroupByToDistinct" => json!("DistinctToGroupBy"),
                Value::String(text) if text == "DistinctToGroupBy" => json!("GroupByToDistinct"),
                Value::String(_) => json!("0".repeat(64)),
                _ => unreachable!(),
            };
            let forged = serde_json::from_value(altered).unwrap();
            assert_eq!(
                gd::replay(&forged, before, after, &opts),
                Err(ReplayError::Invalid),
                "{field}"
            );
        }
    }
}

#[test]
fn group_distinct_binds_layout_and_requested_names() {
    use kumosql_prover::certificate::group_distinct as gd;
    let mut opts = options();
    opts.compare_names = true;
    let cert = gd::record(GROUP, DISTINCT, &opts).unwrap();
    let renamed = "SELECT DISTINCT k AS renamed FROM orders";
    assert!(gd::record(GROUP, renamed, &opts).is_err());
    opts.compare_names = false;
    let unnamed = gd::record(GROUP, renamed, &opts).unwrap();
    gd::replay(&unnamed, GROUP, renamed, &opts).unwrap();
    opts.compare_names = true;
    for columns in [
        [("k", "INT64"), ("id", "INT64")],
        [("id", "STRING"), ("k", "INT64")],
    ] {
        let mut schema = ProverSchema::new();
        schema.add_table("orders", TableSchema::default().with_types(columns));
        opts.schema = Some(schema);
        let fresh = gd::record(GROUP, DISTINCT, &opts).unwrap();
        gd::replay(&fresh, GROUP, DISTINCT, &opts).unwrap();
        assert_eq!(
            gd::replay(&cert, GROUP, DISTINCT, &opts),
            Err(ReplayError::Invalid)
        );
    }
}

#[test]
fn group_distinct_refuses_other_shapes_and_domains() {
    use kumosql_prover::certificate::group_distinct as gd;
    let mut opts = options();
    opts.compare_names = false;
    for other in [
        "SELECT DISTINCT id FROM orders",
        "SELECT DISTINCT k FROM dim",
        "SELECT DISTINCT k FROM orders WHERE id > 0",
        "SELECT DISTINCT CAST(k AS INT64) FROM orders",
        "SELECT DISTINCT bad.k FROM orders",
        "SELECT k FROM orders",
        GROUP,
    ] {
        assert!(gd::record(GROUP, other, &opts).is_err(), "{other}");
    }
    for other in [
        "SELECT k FROM orders GROUP BY k, id",
        "SELECT k FROM orders WHERE FALSE GROUP BY k",
        "SELECT k FROM orders GROUP BY k HAVING FALSE",
        "SELECT k FROM orders GROUP BY k LIMIT 0",
        "SELECT k FROM orders AS `` GROUP BY k",
        "SELECT id AS k FROM orders GROUP BY 1",
        "SELECT k FROM orders GROUP BY 1",
        "SELECT k AS id FROM orders GROUP BY id",
        "SELECT k FROM orders GROUP BY id",
        "SELECT COUNT(k) FROM orders GROUP BY k",
        DISTINCT,
    ] {
        assert!(gd::record(other, DISTINCT, &opts).is_err(), "{other}");
    }
    for domain in ["FLOAT64", "STRING", "INT64 COLLATE 'und:ci'"] {
        let mut schema = ProverSchema::new();
        schema.add_table("orders", TableSchema::default().with_types([("k", domain)]));
        opts.schema = Some(schema);
        assert!(gd::record(GROUP, DISTINCT, &opts).is_err());
    }
    opts.schema = None;
    assert!(gd::record(GROUP, DISTINCT, &opts).is_err());
}

fn options() -> ProveOptions {
    let mut schema = ProverSchema::new();
    schema.add_table(
        "orders",
        TableSchema::default().with_types([("id", "INT64"), ("k", "INT64")]),
    );
    schema.add_table("dim", TableSchema::default().with_types([("k", "INT64")]));
    ProveOptions {
        schema: Some(schema),
        ..Default::default()
    }
}

fn reject_digest_changes(encoded: &str, before: &str, after: &str, opts: &ProveOptions) {
    let original: Value = serde_json::from_str(encoded).unwrap();
    for (field, other) in [
        ("before_sha256", "after_sha256"),
        ("after_sha256", "schema_sha256"),
        ("schema_sha256", "before_sha256"),
    ] {
        let mut flipped = original[field].as_str().unwrap().to_owned();
        let last = flipped.pop().unwrap();
        flipped.push(if last == '0' { '1' } else { '0' });
        for replacement in [json!(flipped), original[other].clone()] {
            assert_ne!(replacement, original[field]);
            let mut changed = original.clone();
            changed[field] = replacement;
            let certificate: Certificate = serde_json::from_value(changed).unwrap();
            assert_eq!(
                replay(&certificate, before, after, opts),
                Err(ReplayError::Invalid),
                "{field}"
            );
        }
    }
}

#[test]
fn independent_grouped_left_fixture() {
    let fixture: Certificate = serde_json::from_str(FIXTURE).unwrap();
    replay(&fixture, JOIN, SCAN, &options()).unwrap();
    reject_digest_changes(FIXTURE, JOIN, SCAN, &options());
    let recorded = record(JOIN, SCAN, &options()).unwrap();
    assert_eq!(
        serde_json::to_value(recorded).unwrap(),
        serde_json::from_str::<Value>(FIXTURE).unwrap()
    );
}

#[test]
fn independent_filter_fixture() {
    let mut schema = ProverSchema::new();
    schema.add_table(
        "orders",
        TableSchema::default().with_types([("id", "INT64"), ("k", "INT64")]),
    );
    let opts = ProveOptions {
        schema: Some(schema),
        ..Default::default()
    };
    let encoded = include_str!("fixtures/filter_certificate.json");
    let fixture: Certificate = serde_json::from_str(encoded).unwrap();
    replay(&fixture, FILTER, SIMPLE, &opts).unwrap();
    reject_digest_changes(encoded, FILTER, SIMPLE, &opts);
    let recorded = record(FILTER, SIMPLE, &opts).unwrap();
    assert_eq!(
        serde_json::to_value(recorded).unwrap(),
        serde_json::from_str::<Value>(encoded).unwrap()
    );
}

#[test]
fn stronger_filter_round_trip_and_scope() {
    let mut opts = options();
    let certificate = record(FILTER, SIMPLE, &opts).unwrap();
    let encoded = serde_json::to_string(&certificate).unwrap();
    for sensitive in ["orders", "WHERE", "SELECT", "INT64"] {
        assert!(!encoded.contains(sensitive));
    }
    let decoded: Certificate = serde_json::from_str(&encoded).unwrap();
    replay(&decoded, FILTER, SIMPLE, &opts).unwrap();
    assert_eq!(
        decoded.steps[0].rule,
        Rule::Int64GreaterImplies { column: 1 }
    );
    let renamed = SIMPLE.replace("id", "id AS renamed");
    assert!(record(FILTER, &renamed, &opts).is_err());
    opts.compare_names = false;
    assert_eq!(
        replay(&decoded, FILTER, SIMPLE, &opts),
        Err(ReplayError::Invalid)
    );
    let positional = record(FILTER, &renamed, &opts).unwrap();
    replay(&positional, FILTER, &renamed, &opts).unwrap();
    opts.ignore_row_order = false;
    assert_eq!(
        replay(&positional, FILTER, &renamed, &opts),
        Err(ReplayError::Unsupported)
    );
}

#[test]
fn exact_premises_only() {
    for (before, after) in [(JOIN, SCAN), (FILTER, SIMPLE)] {
        let original = record(before, after, &options()).unwrap();
        let reject =
            |claim: &Certificate| assert!(replay(claim, before, after, &options()).is_err());
        for index in 0..original.steps.len() {
            let mut claim = original.clone();
            claim.steps[index].version += 1;
            reject(&claim);
            let mut claim = original.clone();
            claim.steps[index].premises.clear();
            reject(&claim);
            for forged in [
                Premise::Derived(index as u32),
                Premise::Derived(u32::MAX),
                Premise::Assumption(0),
                Premise::CandidateCondition(0),
                Premise::Observation(0),
            ] {
                let mut claim = original.clone();
                *claim.steps[index].premises.last_mut().unwrap() = forged;
                reject(&claim);
            }
            let mut claim = original.clone();
            claim.steps.remove(index);
            reject(&claim);
        }
        let mut claim = original.clone();
        claim.steps[0].rule = Rule::Int64GreaterImplies { column: 0 };
        reject(&claim);
        claim.steps.clear();
        reject(&claim);
    }
}

#[test]
fn stale_or_unknown_wire_evidence() {
    let original: Value = serde_json::from_str(FIXTURE).unwrap();
    for (path, value) in [
        ("/format_version", json!(0)),
        ("/steps/0/rule", json!("TrustDeclaredKey")),
        ("/steps/1/rule/AtMostOneMatch/left_column", json!(0)),
        ("/steps/1/premises/2/Derived", json!(2)),
        ("/before_sha256", json!("old")),
        ("/after_sha256", json!("old")),
        ("/schema_sha256", json!("old")),
        ("/ignore_row_order", json!(false)),
    ] {
        let mut modified = original.clone();
        *modified.pointer_mut(path).unwrap() = value;
        if let Ok(decoded) = serde_json::from_value::<Certificate>(modified) {
            assert!(replay(&decoded, JOIN, SCAN, &options()).is_err());
        }
    }
    let mut extra = original;
    extra["steps"][0]["approved"] = json!(true);
    assert!(serde_json::from_value::<Certificate>(extra).is_err());
}

#[test]
fn exact_layout_not_declared_constraints() {
    let mut opts = options();
    let cert = record(JOIN, SCAN, &opts).unwrap();
    let schema = opts.schema.as_mut().unwrap();
    schema.tables["dim"].unique_keys.push(vec!["k".into()]);
    schema.tables["orders"].not_null.push("k".into());
    schema.add_table("unrelated", TableSchema::new(["unrelated"]));
    replay(&cert, JOIN, SCAN, &opts).unwrap();
    assert!(record(&JOIN.replace(" GROUP BY k", ""), SCAN, &opts).is_err());
    opts.schema.as_mut().unwrap().tables["orders"]
        .columns
        .swap(0, 1);
    assert_eq!(replay(&cert, JOIN, SCAN, &opts), Err(ReplayError::Invalid));
    opts.schema.as_mut().unwrap().tables["orders"]
        .columns
        .push("id".into());
    assert!(record(JOIN, SCAN, &opts).is_err());
    for ty in ["FLOAT64", "STRING", "INT64(10)", ""] {
        let mut opts = options();
        opts.schema.as_mut().unwrap().tables["dim"].types["k"] = ty.into();
        assert!(replay(&cert, JOIN, SCAN, &opts).is_err());
    }
    assert!(record(JOIN, SCAN, &ProveOptions::default()).is_err());
}

#[test]
fn input_boundaries_fail_closed() {
    let mut opts = options();
    for before in [
        format!("{FILTER}; SELECT 1"),
        format!("{FILTER}{}", " ".repeat(8192)),
        FILTER.replace("orders", "Orders"),
        FILTER.replace("orders", "ds.orders"),
        FILTER.replace("id", "*"),
        FILTER.replace("id", "private_column"),
    ] {
        let error = record(&before, SIMPLE, &opts).err().unwrap();
        assert_eq!(error, ReplayError::Unsupported);
        assert!(!error.to_string().contains("private_column"));
    }
    opts.extended_syntax = true;
    assert!(record(JOIN, SCAN, &opts).is_err());
    opts.extended_syntax = false;
    opts.same_tie_breaking = true;
    assert!(record(JOIN, SCAN, &opts).is_err());
    opts.same_tie_breaking = false;
    let schema = opts.schema.as_mut().unwrap();
    schema.tables["orders"].types.shift_remove("k");
    assert!(record(FILTER, SIMPLE, &opts).is_err());
}

#[test]
fn escaped_identifiers_cannot_change_bindings_after_rehashing() {
    let mut opts = options();
    for table in ["t141", "ta"] {
        opts.schema.as_mut().unwrap().add_table(
            table,
            TableSchema::default().with_types([
                ("id", "INT64"),
                ("xa", "INT64"),
                ("x141", "INT64"),
            ]),
        );
    }
    let before = "SELECT id AS a141 FROM t141 WHERE x141 > 10 AND x141 > 5";
    let after = "SELECT id AS a141 FROM t141 WHERE x141 > 10";
    let valid = record(before, after, &opts).unwrap();
    for name in ["x141", "t141", "a141"] {
        let escaped = format!("`{}\\141`", &name[..1]);
        for (first, second) in [
            (before.replacen(name, &escaped, 1), after.to_owned()),
            (before.to_owned(), after.replacen(name, &escaped, 1)),
        ] {
            let mut forged = serde_json::to_value(&valid).unwrap();
            forged["before_sha256"] = json!(hex::encode(Sha256::digest(&first)));
            forged["after_sha256"] = json!(hex::encode(Sha256::digest(&second)));
            let forged = serde_json::from_value(forged).unwrap();
            assert_eq!(
                replay(&forged, &first, &second, &opts),
                Err(ReplayError::Unsupported)
            );
            assert!(matches!(
                record(&first, &second, &opts),
                Err(ReplayError::Unsupported)
            ));
        }
    }
}

#[test]
fn rehashing_cannot_authorize_a_near_miss() {
    for (before, after, near_misses) in [
        (
            JOIN,
            SCAN,
            vec![
                JOIN.replace("LEFT", "INNER"),
                JOIN.replace(" GROUP BY k", ""),
                JOIN.replace("GROUP BY k", "GROUP BY ROLLUP(k)"),
                JOIN.replace("FROM dim GROUP BY k", "FROM orders GROUP BY k, id"),
                JOIN.replace("o.id", "d.k AS id"),
                JOIN.replace("o.k = d.k", "d.k = d.k"),
                JOIN.replace("o.k = d.k", "o.k = d.k OR TRUE"),
                JOIN.replace("o.k", "CAST(o.k AS FLOAT64)"),
                format!("{JOIN} WHERE d.k > 0"),
            ],
        ),
        (
            FILTER,
            SIMPLE,
            vec![
                FILTER.replace("k > 5", "k > 11"),
                FILTER.replace("k > 5", "id > 5"),
                FILTER.replace("10", "11"),
                FILTER.replace("AND", "OR"),
                FILTER.replace("k > 5", "RAND() > 0.5"),
                FILTER.replace("10", "9223372036854775808"),
                format!("{FILTER} LIMIT 1"),
            ],
        ),
    ] {
        let certificate = record(before, after, &options()).unwrap();
        for sql in near_misses {
            let mut forged = serde_json::to_value(&certificate).unwrap();
            forged["before_sha256"] = json!(hex::encode(Sha256::digest(&sql)));
            let forged = serde_json::from_value(forged).unwrap();
            assert_eq!(
                replay(&forged, &sql, after, &options()),
                Err(ReplayError::Unsupported)
            );
        }
        assert!(replay(&certificate, &format!("{before} "), after, &options()).is_err());
        assert!(record(before, &after.replace("id", "k AS id"), &options()).is_err());
    }
}
