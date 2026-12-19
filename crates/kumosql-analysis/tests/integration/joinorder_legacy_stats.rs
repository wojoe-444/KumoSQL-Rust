//! Statistics files written by earlier Rust versions (plain JSON, no version field, scalars
//! stored plain, frequent values named by a string key, range bounds) load into the current
//! structures, are validated, and are saved from then on in the versioned gzip form. The
//! options and `collect_statistics` of those versions keep their meaning.
//!
//! `tests/data/rust_legacy_stats.json` was written by commit 1a703fd's `collect_statistics` and
//! `Statistics::save` (sample_size 20, nbins 6, heavy 2, seed 7) over tables named `Orders`,
//! `Customers`, `regions`, `measure` and `bucket`, with negative integer, string, float and
//! boolean join keys.

#![allow(clippy::type_complexity)]

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::PathBuf;

use kumosql_analysis::joinorder::*;
use serde_json::Value as Json;

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("data")
        .join("rust_legacy_stats.json")
}

fn fixture_json() -> Json {
    serde_json::from_str(&std::fs::read_to_string(fixture()).unwrap()).unwrap()
}

fn heavy(stats: &Statistics, domain: &str) -> Vec<(Scalar, usize)> {
    let mut h = stats.domains[domain].heavy.clone();
    h.sort_by_key(|(_, b)| *b);
    h
}

fn set(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|s| s.to_string()).collect()
}

#[test]
fn an_old_file_loads_and_is_converted() {
    let stats = Statistics::load(&fixture()).unwrap();
    // table and column names are stored in lower case
    assert_eq!(
        stats.tables.keys().cloned().collect::<Vec<_>>(),
        ["bucket", "customers", "measure", "orders", "regions"]
    );
    let orders = &stats.tables["orders"];
    assert_eq!(orders.name, "orders");
    assert_eq!(orders.rows, 60);
    assert_eq!(orders.sample.len(), 20);
    assert_eq!((orders.pinned, orders.weight), (0, 3.0));
    assert!(!orders.exact() && stats.tables["customers"].exact());
    assert_eq!(orders.columns, ["id", "cust", "region", "amount"]);
    assert_eq!(
        orders.sample[1][..3],
        [Scalar::Int(7), Scalar::Int(-3), Scalar::Str("west".into())]
    );
    assert_eq!(orders.sample[2][2], Scalar::Null);
    assert_eq!(orders.sample[2][3], Scalar::Float(2.5));

    let customers = &stats.domains["Customers.id"];
    assert_eq!((customers.nbins, customers.binning), (6, Binning::Range));
    // the old keys name the value exactly, zero padded and signed
    assert_eq!(
        heavy(&stats, "Customers.id"),
        [(Scalar::Int(-3), 0), (Scalar::Int(-1), 1)]
    );
    assert_eq!(customers.heavy_bin(&Scalar::Int(-3)), Some(0));
    assert_eq!(customers.heavy_bin(&Scalar::Float(-1.0)), Some(1)); // equal numbers share a bin
    assert_eq!(
        heavy(&stats, "regions.code"),
        [
            (Scalar::Str("east".into()), 0),
            (Scalar::Str("north".into()), 1)
        ]
    );
    assert_eq!(
        heavy(&stats, "bucket.x"),
        [(Scalar::Float(1.0), 0), (Scalar::Float(2.5), 1)]
    );
    assert_eq!(
        heavy(&stats, "bucket.ok"),
        [(Scalar::Bool(false), 0), (Scalar::Bool(true), 1)]
    );
    // bins of the stored rows and counts carry over; nothing is pinned or exact
    let cust = &orders.keys["cust"];
    assert_eq!(cust.domain, "Customers.id");
    assert_eq!(cust.count, [26.0, 6.0, 12.0, 6.0, 5.0, 5.0]);
    assert_eq!(cust.sample_bins.len(), 20);
    assert_eq!(cust.sample_bins[0], Some(3));
    assert!(cust.exact_bins.is_empty());
    assert_eq!(orders.keys["region"].sample_bins[2], None); // NULL has no bin
    assert_eq!(
        stats.column_domain()[&("orders".to_string(), "cust".to_string())],
        "Customers.id"
    );
}

#[test]
fn an_old_file_gives_usable_estimates() {
    let stats = Statistics::load(&fixture()).unwrap();
    let mut est = FactorEstimator::new(&stats);
    // a whole table: exact
    let q = parse_join_query("SELECT 1 FROM customers c WHERE c.id > 0").unwrap();
    assert!((est.estimate(&q, &set(&["c"])) - 3.0).abs() < 1e-9);
    // a sampled table: the sample's passing rows times its weight (9 of 20 rows, weight 3)
    let q = parse_join_query("SELECT 1 FROM orders o WHERE o.cust = -3").unwrap();
    assert!((est.estimate(&q, &set(&["o"])) - 27.0).abs() < 1e-9);
    // a join: finite, positive and no more than the cross product
    let q = parse_join_query(
        "SELECT 1 FROM orders o, customers c, regions r WHERE o.cust = c.id AND o.region = r.code",
    )
    .unwrap();
    let all = est.estimate(&q, &set(&["o", "c", "r"]));
    assert!(
        all.is_finite() && all > 0.0 && all <= 60.0 * 7.0 * 5.0,
        "{all}"
    );
    let plan = optimize(&q, &mut |s| est.estimate(&q, s), "cout").unwrap();
    assert_eq!(plan.aliases.len(), 3);
}

#[test]
fn an_old_file_is_saved_in_the_versioned_form_from_then_on() {
    let stats = Statistics::load(&fixture()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("stats.json.gz");
    stats.save(&path).unwrap();
    let bytes = std::fs::read(&path).unwrap();
    assert_eq!(&bytes[..2], [0x1f, 0x8b]);
    let json = stats.to_json_value().unwrap();
    assert_eq!(json["version"], 1);
    assert!(json["tables"]["orders"]["pinned"].is_number());
    assert_eq!(Statistics::load(&path).unwrap(), stats);
    // the old form is still read from text, from bytes, compressed or not, and through serde
    let text = std::fs::read_to_string(fixture()).unwrap();
    assert_eq!(Statistics::from_json(&text).unwrap(), stats);
    assert_eq!(Statistics::from_bytes(text.as_bytes()).unwrap(), stats);
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gz.write_all(text.as_bytes()).unwrap();
    assert_eq!(
        Statistics::from_bytes(&gz.finish().unwrap()).unwrap(),
        stats
    );
    assert_eq!(serde_json::from_str::<Statistics>(&text).unwrap(), stats);
    let back: Statistics = serde_json::from_str(&serde_json::to_string(&stats).unwrap()).unwrap();
    assert_eq!(back, stats);
}

/// The fixture with `edit` applied, as text.
fn edited(edit: impl FnOnce(&mut Json)) -> String {
    let mut json = fixture_json();
    edit(&mut json);
    json.to_string()
}

#[test]
fn damaged_old_files_are_refused() {
    type Edit = fn(&mut Json);
    let cases: Vec<(&str, Edit)> = vec![
        ("heavy key of an unknown kind", |j| {
            j["domains"]["regions.code"]["heavy"] = serde_json::json!({"qeast": 0, "snorth": 1});
        }),
        ("heavy key that is not the old spelling", |j| {
            j["domains"]["Customers.id"]["heavy"] =
                serde_json::json!({"i-3": 0, "i-0000000000000000001": 1});
        }),
        ("heavy NULL", |j| {
            j["domains"]["regions.code"]["heavy"] = serde_json::json!({"n": 0, "snorth": 1});
        }),
        ("heavy float that is not finite", |j| {
            j["domains"]["bucket.x"]["heavy"] = serde_json::json!({"fNaN": 0, "f2.5": 1});
        }),
        ("heavy bin twice", |j| {
            j["domains"]["regions.code"]["heavy"] = serde_json::json!({"seast": 0, "snorth": 0});
        }),
        ("heavy bin out of range", |j| {
            j["domains"]["regions.code"]["heavy"] = serde_json::json!({"seast": 0, "snorth": 6});
        }),
        ("heavy value twice under two spellings", |j| {
            j["domains"]["bucket.x"]["heavy"] =
                serde_json::json!({"f1": 0, "i00000000000000000001": 1});
        }),
        ("bin count that does not follow from the bounds", |j| {
            j["domains"]["regions.code"]["nbins"] = serde_json::json!(7);
        }),
        ("bounds that descend", |j| {
            j["domains"]["regions.code"]["bounds"] =
                serde_json::json!(["west", "up", "south", "south"]);
        }),
        ("bound that is not a scalar", |j| {
            j["domains"]["regions.code"]["bounds"] = serde_json::json!([["up"], "up", "up", "up"]);
        }),
        ("no bins", |j| {
            j["domains"]["regions.code"]["nbins"] = serde_json::json!(0);
        }),
        ("domain under another name", |j| {
            j["domains"]["regions.code"]["name"] = serde_json::json!("other");
        }),
        ("extra domain field", |j| {
            j["domains"]["regions.code"]["extra"] = serde_json::json!(1);
        }),
        ("table under another name", |j| {
            j["tables"]["Orders"]["name"] = serde_json::json!("x");
        }),
        ("missing table field", |j| {
            j["tables"]["Orders"]
                .as_object_mut()
                .unwrap()
                .remove("weight");
        }),
        ("duplicate columns", |j| {
            j["tables"]["Orders"]["columns"] = serde_json::json!(["id", "cust", "region", "CUST"]);
        }),
        ("sample cell that is a list", |j| {
            j["tables"]["Orders"]["sample"][0][0] = serde_json::json!([1]);
        }),
        ("sample integer out of range", |j| {
            j["tables"]["Orders"]["sample"][0][0] = serde_json::json!(u64::MAX);
        }),
        ("weight below one", |j| {
            j["tables"]["Orders"]["weight"] = serde_json::json!(0.5);
        }),
        ("whole table with fewer rows stored", |j| {
            j["tables"]["Orders"]["weight"] = serde_json::json!(1.0);
        }),
        ("weight that does not scale the sample to the table", |j| {
            j["tables"]["Orders"]["weight"] = serde_json::json!(2.0);
        }),
        ("more rows stored than the table has", |j| {
            j["tables"]["Customers"]["rows"] = serde_json::json!(3);
        }),
        ("key of a column that does not exist", |j| {
            let key = j["tables"]["Customers"]["keys"]["id"].clone();
            j["tables"]["Customers"]["keys"]["nope"] = key;
        }),
        ("key in an unknown domain", |j| {
            j["tables"]["Customers"]["keys"]["id"]["domain"] = serde_json::json!("nowhere");
        }),
        ("counts of the wrong length", |j| {
            j["tables"]["Customers"]["keys"]["id"]["count"] = serde_json::json!([1.0, 1.0]);
        }),
        ("negative count", |j| {
            j["tables"]["Customers"]["keys"]["id"]["count"][0] = serde_json::json!(-1.0);
        }),
        ("more distinct values than rows", |j| {
            j["tables"]["Customers"]["keys"]["id"]["distinct"][0] = serde_json::json!(9.0);
        }),
        ("bins of the wrong length", |j| {
            j["tables"]["Customers"]["keys"]["id"]["sample_bins"] = serde_json::json!([0, 1]);
        }),
        ("bin out of range", |j| {
            j["tables"]["Customers"]["keys"]["id"]["sample_bins"][0] = serde_json::json!(6);
        }),
        ("bin of a NULL", |j| {
            j["tables"]["Orders"]["keys"]["region"]["sample_bins"][2] = serde_json::json!(0);
        }),
        ("no bin for a value", |j| {
            j["tables"]["Orders"]["keys"]["region"]["sample_bins"][0] = Json::Null;
        }),
        ("bin that is not an integer", |j| {
            j["tables"]["Customers"]["keys"]["id"]["sample_bins"][0] = serde_json::json!("0");
        }),
        ("key field that is not a list", |j| {
            j["tables"]["Customers"]["keys"]["id"]["distinct"] = serde_json::json!(1);
        }),
    ];
    for (what, edit) in cases {
        let text = edited(edit);
        let err = Statistics::from_json(&text).expect_err(what);
        assert!(!err.is_empty(), "{what}");
        let err = Statistics::from_bytes(text.as_bytes()).expect_err(what);
        assert!(err.contains("regenerate statistics"), "{what}: {err}");
    }
    // nothing above is refused for being old: the unedited file loads
    assert!(Statistics::from_json(&fixture_json().to_string()).is_ok());
    // an object with other keys is neither form
    assert!(Statistics::from_json(r#"{"tables":{},"domains":{},"extra":1}"#).is_err());
    assert!(Statistics::from_json(r#"{"tables":{}}"#).is_err());
    // an empty old file is an empty set of statistics
    assert_eq!(
        Statistics::from_json(r#"{"tables":{},"domains":{}}"#).unwrap(),
        Statistics::default()
    );
}

#[test]
fn a_version_field_always_means_the_versioned_form() {
    let mut json = fixture_json();
    json["version"] = serde_json::json!(1);
    // an old document with a version field is not an old document, and fails as a new one
    assert!(Statistics::from_json(&json.to_string()).is_err());
    json["version"] = serde_json::json!(2);
    assert!(Statistics::from_json(&json.to_string()).is_err());
}

// ---------------------------------------------------------------- the old API

fn tables() -> (
    BTreeMap<String, TableData>,
    Vec<((String, String), (String, String))>,
) {
    let users: Vec<Vec<Scalar>> = (0..50).map(|i| vec![Scalar::Int(i)]).collect();
    // user 3 and user 7 own most posts
    let posts: Vec<Vec<Scalar>> = (0..80)
        .map(|i| {
            vec![Scalar::Int(match i {
                0..=29 => 3,
                30..=49 => 7,
                _ => i - 50,
            })]
        })
        .collect();
    let tables = BTreeMap::from([
        ("users".to_string(), (vec!["id".to_string()], users)),
        ("posts".to_string(), (vec!["owner".to_string()], posts)),
    ]);
    let joins = vec![(
        ("users".to_string(), "id".to_string()),
        ("posts".to_string(), "owner".to_string()),
    )];
    (tables, joins)
}

#[test]
fn the_old_options_and_collect_statistics_keep_their_meaning() {
    let (tables, joins) = tables();
    // a struct literal of the old options, and the old defaults
    let old = StatsOptions {
        sample_size: 10,
        nbins: 6,
        heavy: 2,
        seed: 3,
    };
    let defaults = StatsOptions::default();
    assert_eq!(
        (
            defaults.sample_size,
            defaults.nbins,
            defaults.heavy,
            defaults.seed
        ),
        (2000, 32, 8, 0)
    );
    let stats = collect_statistics(&tables, &joins, &old);
    let users = &stats.tables["users"];
    // a uniform sample of sample_size rows, no rows stored in full for being frequent keys
    assert_eq!(users.sample.len(), 10);
    assert_eq!((users.pinned, users.weight, users.rows), (0, 5.0, 50));
    assert!(users.keys["id"].exact_bins.is_empty());
    // at most nbins bins, of which the frequent values are heavy, the rest ranges
    let domain = stats.domains.values().next().unwrap();
    assert_eq!(domain.nbins, 6);
    assert_eq!(domain.heavy.len(), 2);
    assert_eq!(
        heavy(&stats, &domain.name)
            .into_iter()
            .map(|(v, _)| v)
            .collect::<Vec<_>>(),
        [Scalar::Int(3), Scalar::Int(7)]
    );
    assert_eq!(users.keys["id"].count.iter().sum::<f64>(), 50.0);
    // heavy is at most half the bins
    let few = collect_statistics(
        &tables,
        &joins,
        &StatsOptions {
            nbins: 4,
            heavy: 8,
            ..old.clone()
        },
    );
    let domain = few.domains.values().next().unwrap();
    assert_eq!((domain.heavy.len(), domain.nbins), (2, 4));
    // the full collector does store those rows in full
    let full = collect_statistics_with(
        &tables,
        &joins,
        &CollectOptions {
            sample_rows: 10,
            heavy_bins: 2,
            range_bins: 4,
            ..CollectOptions::default()
        },
    );
    assert!(full.tables["users"].pinned > 0);
    assert_eq!(
        collect_statistics_with(&tables, &joins, &old.to_collect_options()),
        stats
    );
}

#[test]
fn the_old_save_signature_and_serde_traits_remain() {
    let (tables, joins) = tables();
    let stats = collect_statistics(&tables, &joins, &StatsOptions::default());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("stats.json");
    let saved: std::io::Result<()> = stats.save(&path);
    saved.unwrap();
    assert_eq!(Statistics::load(&path).unwrap(), stats);
    // a stats value that cannot be stored is an io error, not a panic or an empty file
    let mut bad = stats.clone();
    bad.tables.get_mut("users").unwrap().sample[0][0] = Scalar::Float(f64::NAN);
    let err = bad.save(&dir.path().join("bad.json")).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    assert!(!dir.path().join("bad.json").exists());
    // Scalar and Statistics still serialize with serde, and Scalar still orders by kind
    assert_eq!(serde_json::to_string(&Scalar::Int(3)).unwrap(), "3");
    assert_eq!(
        serde_json::from_str::<Scalar>("1.5").unwrap(),
        Scalar::Float(1.5)
    );
    assert_eq!(
        serde_json::from_str::<Scalar>("\"a\"").unwrap(),
        Scalar::Str("a".into())
    );
    assert!(serde_json::from_str::<Scalar>("[1]").is_err());
    assert!(Scalar::Null < Scalar::Bool(false) && Scalar::Int(9) < Scalar::Float(0.0));
    let again: Statistics = serde_json::from_str(&serde_json::to_string(&stats).unwrap()).unwrap();
    assert_eq!(again, stats);
}
