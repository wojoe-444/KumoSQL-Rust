//! Regression checks for nondeterministic builtins on successful proof routes.
use kumosql_prover::{
    check_containment, prove_equivalent, volatile, EquivalenceStatus, ProveOptions,
};

const SQL: &str = "SELECT KEYS.NEW_KEYSET('AEAD_AES_GCM_256') AS k FROM t";
const SQLX: &str =
    "SELECT KEYS.NEW_KEYSET('AEAD_AES_GCM_256') AS k FROM t ${when(flag, 'WHERE true')}";

#[test]
fn fresh_keys_block_sql_and_sqlx_identity() {
    for sql in [SQL, SQLX] {
        for same_tie_breaking in [false, true] {
            let options = ProveOptions {
                same_tie_breaking,
                ..Default::default()
            };
            let result = prove_equivalent(sql, sql, &options);
            assert_eq!(result.status, EquivalenceStatus::Unknown, "{result:?}");
            assert!(result
                .diagnostics
                .iter()
                .any(|d| d.starts_with("volatile call ")));
        }
    }
}

#[test]
fn fresh_keys_block_containment() {
    for sql in [SQL, SQLX] {
        assert!(!check_containment(sql, sql, None).contained());
    }
}

#[test]
fn fresh_keys_are_hard_blockers() {
    for name in ["KEYS.NEW_KEYSET", "SAFE.KEYS.NEW_KEYSET"] {
        assert_eq!(volatile::classify(name), volatile::Volatility::PerRow);
    }
}
