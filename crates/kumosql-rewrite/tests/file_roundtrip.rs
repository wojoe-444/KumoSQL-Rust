//! Rewriting files in place: every test works in its own temporary directory.

use std::fs;

use kumosql_rewrite::{apply_rules, canonical_rule_order, VerificationStatus};
use tempfile::TempDir;

#[test]
fn rewritten_files_are_trusted_and_a_second_pass_changes_nothing() {
    let dir = TempDir::new().unwrap();
    let files = [
        (
            "orders.sql",
            "WITH unused AS (SELECT 1 AS z),\n  base AS (SELECT id, amount FROM `p.d.orders` WHERE 1 = 1)\n-- keep this note\nSELECT id FROM base WHERE ((amount > 0))\n",
        ),
        (
            "orders.sqlx",
            "config { type: \"view\" }\nSELECT id FROM ${ref(\"orders\")} WHERE TRUE AND (id > 0)\n",
        ),
    ];
    let order = canonical_rule_order();
    for (name, text) in files {
        let path = dir.path().join(name);
        fs::write(&path, text).unwrap();
        let source = fs::read_to_string(&path).unwrap();
        let first = apply_rules(&order, &source).unwrap();
        assert!(
            first.verification.trusted(),
            "{name}: {:?}",
            first.verification
        );
        assert_ne!(first.sql, source, "{name}");
        fs::write(&path, &first.sql).unwrap();

        let again = fs::read_to_string(&path).unwrap();
        let second = apply_rules(&order, &again).unwrap();
        assert_eq!(second.sql, again, "{name}");
        assert_eq!(
            second.verification.status,
            VerificationStatus::Unchanged,
            "{name}"
        );
    }
    let sql = fs::read_to_string(dir.path().join("orders.sql")).unwrap();
    assert!(sql.contains("-- keep this note"), "{sql}");
    assert!(!sql.contains("unused") && !sql.contains("1 = 1"), "{sql}");
    let sqlx = fs::read_to_string(dir.path().join("orders.sqlx")).unwrap();
    assert!(sqlx.starts_with("config { type: \"view\" }"), "{sqlx}");
    assert!(
        sqlx.contains("${ref(\"orders\")}") && !sqlx.contains("TRUE"),
        "{sqlx}"
    );
}
