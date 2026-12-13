//! Offline checks of the committed study. Every test here reads only committed files, except the
//! `#[ignore]`d ones at the end, which need `GOOGLESQL_SIGNATURES_CHECKOUT` (and, for the drift
//! control, `GOOGLESQL_SIGNATURES_DRIFT_CHECKOUT`) pointing at a local checkout of the pinned
//! upstream files.

use std::fs;
use std::path::PathBuf;

use googlesql_signatures_study::model::{CastKind, Table, TypeKind};
use googlesql_signatures_study::resolve::{Input, Outcome, Resolver, Ty};
use googlesql_signatures_study::{compare, drift, extract, generate, pin, primary_table};

fn committed(path: &str) -> Vec<u8> {
    let full = pin::crate_dir().join(path);
    fs::read(&full).unwrap_or_else(|e| panic!("{}: {e}", full.display()))
}

fn table(pin_name: &str) -> Table {
    let pins = pin::load().unwrap();
    let pin = pins.pin(pin_name).unwrap();
    generate::from_bytes(&committed(&pin.generated)).unwrap()
}

// ------------------------------------------------------------------------------ committed data

#[test]
fn committed_tables_record_their_pins() {
    let pins = pin::load().unwrap();
    assert!(pins.pins.len() >= 2);
    for pin in &pins.pins {
        let t = table(&pin.name);
        assert_eq!(t.source.commit, pin.commit, "{}", pin.name);
        assert_eq!(t.source.release, pin.release, "{}", pin.name);
        assert_eq!(t.source.repository, pins.repository);
        assert_eq!(t.source.licence, pins.licence);
        assert_eq!(t.source.inputs, pin.files, "{}", pin.name);
        let names: Vec<&str> = t.functions.iter().map(|f| f.name.as_str()).collect();
        let wanted: Vec<&str> = pins.functions.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, wanted, "{}", pin.name);
    }
}

#[test]
fn the_licence_copy_is_the_pinned_upstream_licence() {
    let pins = pin::load().unwrap();
    for pin in &pins.pins {
        let (_, sha, bytes) = pin.files.iter().find(|(p, ..)| p == "LICENSE").unwrap();
        let copy = committed("LICENSE-googlesql");
        assert_eq!(&pin::sha256_hex(&copy), sha, "{}", pin.name);
        assert_eq!(copy.len() as u64, *bytes);
    }
}

#[test]
fn committed_tables_are_canonical() {
    for name in ["primary", "drift-control"] {
        let pins = pin::load().unwrap();
        let bytes = committed(&pins.pin(name).unwrap().generated);
        let t = generate::from_bytes(&bytes).unwrap();
        assert_eq!(
            generate::to_bytes(&t),
            bytes,
            "{name} is not in canonical form"
        );
    }
}

#[test]
fn primary_table_is_the_embedded_one() {
    assert_eq!(*primary_table(), table("primary"));
}

#[test]
fn committed_drift_report_matches_the_tables() {
    let text = drift::markdown(&table("drift-control"), &table("primary"));
    assert_eq!(
        text.as_bytes(),
        committed("report/drift-d82db99-to-2026.12.2.md"),
        "run `cargo run -- diff generated/drift-control-d82db99.json generated/googlesql-2026.12.2.json --out report/drift-d82db99-to-2026.12.2.md`"
    );
}

#[test]
fn committed_comparison_is_reproducible() {
    let report = compare::run().unwrap();
    let hint = "run `cargo run -- compare` and review the diff";
    assert_eq!(
        compare::json(&report),
        committed("report/comparison.json"),
        "{hint}"
    );
    assert_eq!(
        compare::markdown(&report).as_bytes(),
        committed("report/RESULTS.md"),
        "{hint}"
    );
}

// ------------------------------------------------------------------------------- semantic diff

#[test]
fn semantic_diff_ignores_hashes_and_sees_a_changed_cast() {
    let base = table("primary");
    let mut rehashed = base.clone();
    rehashed.source.inputs[0].1 = "0".repeat(64);
    assert!(drift::semantic_diff(&base, &rehashed).is_empty());

    let mut changed = base.clone();
    let cast = changed
        .casts
        .iter_mut()
        .find(|c| c.from == "INT64" && c.to == "NUMERIC")
        .unwrap();
    assert_eq!(cast.cast, CastKind::Implicit);
    cast.cast = CastKind::Explicit;
    let diff = drift::semantic_diff(&base, &changed);
    assert_eq!(diff.len(), 1, "{diff:?}");
    assert!(diff[0].starts_with("- cast changed"), "{diff:?}");

    let mut reordered = base.clone();
    reordered.functions[0].signatures.reverse();
    let diff = drift::semantic_diff(&base, &reordered);
    assert!(
        diff.iter().any(|l| l.contains("signature order changed")),
        "{diff:?}"
    );
}

// ---------------------------------------------------------------------------- resolver controls

fn resolve(profile: &str, name: &str, inputs: &[Input]) -> Outcome {
    let profiles = compare::profiles().unwrap();
    Resolver::new(primary_table()).resolve(name, inputs, &profiles[profile])
}

fn signature(outcome: &Outcome) -> &str {
    match outcome {
        Outcome::Resolved { signature, .. } => signature,
        other => panic!("not resolved: {other:?}"),
    }
}

fn typed(kind: &str) -> Input {
    Input::Typed(Ty::simple(kind))
}

fn literal(kind: &str) -> Input {
    Input::Literal(Ty::simple(kind))
}

#[test]
fn literal_coercion_beats_a_value_coercion() {
    // NUMERIC + 1.5: the DOUBLE literal coerces to NUMERIC, so FN_ADD_NUMERIC wins (#310).
    let got = resolve("bigquery", "$add", &[typed("NUMERIC"), literal("DOUBLE")]);
    assert_eq!(signature(&got), "FN_ADD_NUMERIC");
    // A DOUBLE value does not coerce to NUMERIC.
    let got = resolve("bigquery", "$add", &[typed("NUMERIC"), typed("DOUBLE")]);
    assert_eq!(signature(&got), "FN_ADD_DOUBLE");
}

#[test]
fn untyped_null_ties_take_the_first_signature_and_float32_is_a_profile_question() {
    let got = resolve("bigquery", "round", &[Input::Null]);
    assert_eq!(signature(&got), "FN_ROUND_FLOAT");
    let got = resolve(compare::OVERRIDE_PROFILE, "round", &[Input::Null]);
    assert_eq!(signature(&got), "FN_ROUND_DOUBLE");
}

#[test]
fn invalid_calls_do_not_match() {
    assert_eq!(
        resolve("bigquery", "$add", &[typed("STRING"), literal("INT64")]),
        Outcome::NoMatch
    );
    assert_eq!(
        resolve("bigquery", "abs", &[typed("INT64"), typed("INT64")]),
        Outcome::NoMatch
    );
    assert_eq!(
        resolve("bigquery", "coalesce", &[typed("STRING"), typed("INT64")]),
        Outcome::NoMatch
    );
}

#[test]
fn a_function_with_dropped_signatures_never_claims_no_match() {
    let got = resolve(
        "bigquery",
        "round",
        &[typed("NUMERIC"), literal("INT64"), literal("STRING")],
    );
    assert!(matches!(got, Outcome::Unsupported { .. }), "{got:?}");
}

#[test]
fn coercion_explicit_cast_and_supertype_are_separate() {
    let profiles = compare::profiles().unwrap();
    let p = &profiles["bigquery"];
    let r = Resolver::new(primary_table());
    let (int, numeric, double, string, date) = (
        Ty::simple("INT64"),
        Ty::simple("NUMERIC"),
        Ty::simple("DOUBLE"),
        Ty::simple("STRING"),
        Ty::simple("DATE"),
    );
    // Implicit coercion: INT64 -> NUMERIC, not back.
    assert!(r.type_coerces(&int, &numeric, p));
    assert!(!r.type_coerces(&numeric, &int, p));
    // Explicit cast both ways; STRING literal -> DATE is a literal coercion only.
    assert!(r.explicit_cast(&numeric, &int, p));
    assert!(!r.type_coerces(&string, &date, p));
    assert!(r.literal_coerces(&string, &date, p));
    // Supertypes: NUMERIC and DOUBLE meet at DOUBLE; a DOUBLE literal joins NUMERIC.
    let st = |inputs: &[Input]| r.supertype(inputs, p).unwrap();
    assert_eq!(
        st(&[typed("NUMERIC"), typed("DOUBLE")]),
        Some(double.clone())
    );
    assert_eq!(st(&[typed("NUMERIC"), literal("DOUBLE")]), Some(numeric));
    assert_eq!(st(&[typed("STRING"), typed("INT64")]), None);
    assert_eq!(st(&[Input::Null, Input::Null]), Some(int));
}

// ------------------------------------------------------------------- extractor negative controls

fn kinds() -> Vec<TypeKind> {
    ["INT64", "NUMERIC", "DOUBLE", "STRING"]
        .iter()
        .enumerate()
        .map(|(i, k)| TypeKind {
            kind: k.to_string(),
            cost: i as i32,
            specificity: i as i32,
            simple: true,
        })
        .collect()
}

/// A cast.cc with enough rows to pass the extractor's size floor, plus `extra` lines.
fn cast_cc(extra: &str, gate: bool) -> String {
    let mut body = String::new();
    for _ in 0..30 {
        for (f, t) in [
            ("INT64", "NUMERIC"),
            ("INT64", "DOUBLE"),
            ("NUMERIC", "DOUBLE"),
            ("STRING", "INT64"),
        ] {
            body.push_str(&format!("  ADD_TO_MAP({f}, {t}, IMPLICIT);\n"));
        }
    }
    format!(
        "const CastHashMap* InitializeGoogleSQLCasts() {{\n{body}{extra}\n  return map;\n}}\n{}",
        if gate {
            "// gate\nbool g = FEATURE_VARIANT_TYPE;\n"
        } else {
            ""
        }
    )
}

#[test]
fn casts_note_duplicates_and_refuse_unreadable_rows() {
    let mut notes = Vec::new();
    // 120 rows over 4 distinct pairs: duplicates are noted and dropped, then the floor trips.
    let err = extract::casts(&cast_cc("", false), &kinds(), &mut notes).unwrap_err();
    assert!(err.contains("casts found"), "{err}");
    assert!(notes.iter().any(|n| n.contains("duplicate ADD_TO_MAP")));

    for (extra, want) in [
        (
            "  ADD_TO_MAP(INT64, STRING, SOMETIMES);",
            "unknown cast type",
        ),
        ("  ADD_TO_MAP(INT64, STRING);", "unreadable cast line"),
        ("  ADD_TO_MAP(INT64, ROW, IMPLICIT);", "unknown kinds"),
    ] {
        let err = extract::casts(&cast_cc(extra, false), &kinds(), &mut Vec::new()).unwrap_err();
        assert!(err.contains(want), "{extra}: {err}");
    }
}

#[test]
fn casts_refuse_a_half_present_variant_rule() {
    let looped =
        "  for (TypeKind kind : kinds) { AddToCastMap(kind, TYPE_VARIANT, IMPLICIT, map); }";
    let err = extract::casts(&cast_cc(looped, false), &kinds(), &mut Vec::new()).unwrap_err();
    assert!(
        err.contains("without the FEATURE_VARIANT_TYPE gate"),
        "{err}"
    );
    let err = extract::casts(&cast_cc("", true), &kinds(), &mut Vec::new()).unwrap_err();
    assert!(err.contains("without the VARIANT cast loop"), "{err}");
}

#[test]
fn type_kinds_refuse_an_unknown_field() {
    let mut body = String::new();
    for i in 0..25 {
        body.push_str(&format!(
            "  kinds[TYPE_K{i}] = {{.name = \"K{i}\", .cost = {i}, .specificity = {i}, .simple = true,}};\n"
        ));
    }
    let ok = format!(
        "constexpr TypeKindInfoList MakeTypeKindInfoList() {{\n{body}  return kinds;\n}}\n"
    );
    assert_eq!(extract::type_kinds(&ok).unwrap().len(), 25);
    let bad = ok.replace(".simple = true,}", ".simple = true, .weight = 2,}");
    let err = extract::type_kinds(&bad).unwrap_err();
    assert!(err.contains("has fields"), "{err}");
}

// ------------------------------------------------------------- upstream checkout (opt-in, ignored)

fn checkout(var: &str) -> Option<PathBuf> {
    match std::env::var_os(var) {
        Some(dir) => Some(PathBuf::from(dir)),
        None => {
            eprintln!("skipped: set {var} to a checkout of the pinned upstream files");
            None
        }
    }
}

fn regenerate(pin_name: &str, var: &str) {
    let Some(dir) = checkout(var) else { return };
    let pins = pin::load().unwrap();
    let pin = pins.pin(pin_name).unwrap();
    let fresh = generate::to_bytes(&generate::generate_from_checkout(&pins, pin, &dir).unwrap());
    assert!(
        fresh == committed(&pin.generated),
        "{pin_name}: regeneration differs from the committed table"
    );
}

#[test]
#[ignore = "needs GOOGLESQL_SIGNATURES_CHECKOUT"]
fn regeneration_from_the_primary_pin_is_byte_identical() {
    regenerate("primary", "GOOGLESQL_SIGNATURES_CHECKOUT");
}

#[test]
#[ignore = "needs GOOGLESQL_SIGNATURES_DRIFT_CHECKOUT"]
fn regeneration_from_the_drift_pin_is_byte_identical() {
    regenerate("drift-control", "GOOGLESQL_SIGNATURES_DRIFT_CHECKOUT");
}

#[test]
#[ignore = "needs GOOGLESQL_SIGNATURES_CHECKOUT"]
fn the_drift_pin_refuses_the_primary_checkout() {
    let Some(dir) = checkout("GOOGLESQL_SIGNATURES_CHECKOUT") else {
        return;
    };
    let pins = pin::load().unwrap();
    let err = pin::read_inputs(pins.pin("drift-control").unwrap(), &dir).unwrap_err();
    assert!(err.contains("expected sha256"), "{err}");
}

/// Mutations of the real pinned inputs: each either changes the table in the expected place or
/// stops the generator.
#[test]
#[ignore = "needs GOOGLESQL_SIGNATURES_CHECKOUT"]
fn mutated_upstream_inputs_change_or_stop_generation() {
    let Some(dir) = checkout("GOOGLESQL_SIGNATURES_CHECKOUT") else {
        return;
    };
    let pins = pin::load().unwrap();
    let pin = pins.pin("primary").unwrap();
    let inputs = pin::read_inputs(pin, &dir).unwrap();
    let base = generate::generate(&pins, pin, &inputs).unwrap();
    let mutate = |path: &str, from: &str, to: &str| {
        let mut changed = inputs.clone();
        let entry = changed.iter_mut().find(|(p, _)| p.ends_with(path)).unwrap();
        assert!(entry.1.contains(from), "{path} no longer contains {from}");
        entry.1 = entry.1.replacen(from, to, 1);
        generate::generate(&pins, pin, &changed)
    };

    // A cast kind change reaches both the cast table and the derived supertypes.
    let t = mutate(
        "cast.cc",
        "ADD_TO_MAP(INT64,      NUMERIC,    IMPLICIT);",
        "ADD_TO_MAP(INT64,      NUMERIC,    EXPLICIT);",
    )
    .unwrap();
    let diff = drift::semantic_diff(&base, &t);
    assert!(
        diff.iter().any(|l| l.starts_with("- cast changed")),
        "{diff:?}"
    );
    assert!(
        diff.iter()
            .any(|l| l.starts_with("- derived supertypes changed")),
        "{diff:?}"
    );

    // An unknown function option stops generation.
    let err = mutate(
        "builtin_function_internal_2.cc",
        ".set_arguments_are_coercible(false)",
        ".set_arguments_are_coercible(false).set_new_behaviour(true)",
    )
    .unwrap_err();
    assert!(err.contains("set_new_behaviour"), "{err}");

    // A changed constraint body stops generation.
    let err = mutate(
        "builtin_function_internal_1.cc",
        "IsFloatingPoint()",
        "IsFloatingPointOrNumeric()",
    )
    .unwrap_err();
    assert!(!err.is_empty());
}
