//! The full corpus, from an explicit local checkout. Opt-in: it is ignored by default and needs
//! `KUMOSQL_GOOGLESQL_CHECKOUT` to name a checkout of google/googlesql at the pin.
//!
//! ```text
//! KUMOSQL_GOOGLESQL_CHECKOUT=/path/to/googlesql \
//!   cargo test -p kumosql-googlesql-fixtures --test full_checkout -- --ignored --nocapture
//! ```
//!
//! The counts below were recorded from the pinned checkout. A change means the reader or the
//! classification changed: update them only together with the README's inventory and a note of why.

use std::collections::BTreeMap;

use kumosql_googlesql_fixtures::checkout::load_checkout;
use kumosql_googlesql_fixtures::manifest::HistoricalSplits;
use kumosql_googlesql_fixtures::Inventory;

#[test]
#[ignore = "needs KUMOSQL_GOOGLESQL_CHECKOUT (a local google/googlesql checkout at the pin)"]
fn full_inventory_matches_the_recorded_counts() {
    let path = std::env::var("KUMOSQL_GOOGLESQL_CHECKOUT")
        .expect("set KUMOSQL_GOOGLESQL_CHECKOUT to a google/googlesql checkout at the pin");
    let corpus = load_checkout(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    let mut inventory = Inventory::build(&corpus.files, Some(corpus.revision.clone()), false);
    inventory.compare_historical(&HistoricalSplits::historical());
    println!("{}", inventory.report());

    let t = &inventory.totals;
    assert_eq!(
        (t.files, t.blocks, t.cases, t.prepare_blocks),
        (285, 12_758, 12_062, 673)
    );
    assert_eq!(
        (
            t.option_blocks,
            t.empty_blocks,
            t.tables,
            t.unreadable_tables
        ),
        (5, 18, 493, 0)
    );
    assert!(
        inventory.historical_differences.is_empty(),
        "{:#?}",
        inventory.historical_differences
    );

    let expected: BTreeMap<&str, usize> = [
        ("malformed", 1),
        ("not_a_query", 719),
        ("non_bigquery_feature", 4_252),
        ("proto_or_enum", 207),
        ("non_bigquery_type", 1_113),
        ("query_parameters", 266),
        ("nondeterministic", 243),
        ("unsupported_encoding", 323),
        ("eligible_error", 361),
        ("eligible_rows", 4_577),
    ]
    .into_iter()
    .collect();
    assert_eq!(inventory.by_reason, expected);

    let split = |scheme: &str, split: &str| {
        let s = &inventory.schemes[scheme].splits[split];
        (s.files, s.cases)
    };
    assert_eq!(split("types", "dev"), (222, 9_263));
    assert_eq!(split("types", "heldout"), (63, 2_799));
    assert_eq!(split("conformance", "dev"), (200, 7_997));
    assert_eq!(split("conformance", "heldout"), (85, 4_065));
    assert_eq!(split("expected_results", "dev"), (223, 8_963));
    assert_eq!(split("expected_results", "heldout"), (62, 3_099));
}
