//! The vendored files are the pinned upstream bytes, each source keeps its licence, and nothing
//! unlisted is present.

use kumosql_regression_bench::manifest::{fixtures_dir, Manifest};
use kumosql_regression_bench::report::Family;

#[test]
fn every_file_matches_its_pinned_hash() {
    let manifest = Manifest::load().unwrap();
    let problems = manifest.verify(&fixtures_dir());
    assert!(problems.is_empty(), "{problems:#?}");
}

#[test]
fn every_source_is_pinned_and_licensed() {
    let manifest = Manifest::load().unwrap();
    for s in &manifest.sources {
        assert_eq!(s.commit.len(), 40, "{}: full commit SHA", s.id);
        assert!(s.commit.chars().all(|c| c.is_ascii_hexdigit()), "{}", s.id);
        assert!(s.repo.starts_with("https://github.com/"), "{}", s.id);
        assert!(!s.licence.is_empty() && !s.selection.is_empty(), "{}", s.id);
        assert!(!s.files.is_empty(), "{}", s.id);
        // A third-party source keeps its licence file beside the copies.
        if s.id == "bq-edge" {
            assert!(s
                .licence
                .starts_with("MIT (original Rust benchmark fixtures only)"));
            assert!(s.licence_file.is_none());
        } else {
            let licence = s.licence_file.as_ref().expect("licence file");
            assert!(s.files.contains_key(licence), "{}", s.id);
        }
        for renamed in s.renamed_from.keys() {
            assert!(s.files.contains_key(renamed), "{}: {renamed}", s.id);
        }
    }
    for family in Family::ALL {
        assert!(
            manifest.sources.iter().any(|s| s.family == family),
            "no source for {family:?}"
        );
    }
    assert!(!manifest.left_out.is_empty());
}

#[test]
fn a_changed_or_extra_file_is_reported() {
    let manifest = Manifest::load().unwrap();
    let source = manifest.source("sqlite-slt").unwrap().clone();
    let dir = tempfile::tempdir().unwrap();
    let copy = dir.path().join(&source.dir);
    std::fs::create_dir_all(&copy).unwrap();
    for file in source.files.keys() {
        std::fs::copy(fixtures_dir().join(&source.dir).join(file), copy.join(file)).unwrap();
    }
    let one = Manifest {
        sources: vec![source],
        ..manifest
    };
    assert!(one.verify(dir.path()).is_empty());
    std::fs::write(copy.join("select1.test"), "statement ok\nSELECT 1\n").unwrap();
    std::fs::write(copy.join("extra.test"), "").unwrap();
    let problems = one.verify(dir.path());
    assert_eq!(problems.len(), 2, "{problems:#?}");
}
