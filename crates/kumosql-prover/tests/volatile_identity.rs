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
            let result = prove_equivalent(sql, &format!("{sql} "), &options);
            assert_eq!(result.status, EquivalenceStatus::Unknown, "{result:?}");
            assert!(result.unknown_reason.is_some(), "{result:?}");
            if sql == SQL {
                assert!(result
                    .diagnostics
                    .iter()
                    .any(|d| d.starts_with("volatile call ")));
            }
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

/// Rotated or KMS-wrapped key material and AEAD ciphertexts are fresh draws too: BigQuery
/// generates a new key or nonce on each call, so identical text does not mean identical rows.
#[test]
fn randomized_key_and_ciphertext_builtins_block_identity() {
    for name in [
        "KEYS.NEW_WRAPPED_KEYSET",
        "KEYS.ROTATE_KEYSET",
        "KEYS.ROTATE_WRAPPED_KEYSET",
        "KEYS.REWRAP_KEYSET",
        "AEAD.ENCRYPT",
    ] {
        for spelled in [name.to_string(), format!("SAFE.{name}")] {
            assert_eq!(
                volatile::classify(&spelled),
                volatile::Volatility::PerRow,
                "{spelled}"
            );
        }
    }
    for sql in [
        "SELECT KEYS.ROTATE_KEYSET(k, 'AEAD_AES_GCM_256') AS k FROM t",
        "SELECT KEYS.NEW_WRAPPED_KEYSET(uri, 'AEAD_AES_GCM_256') AS k FROM t",
        "SELECT KEYS.ROTATE_WRAPPED_KEYSET(uri, k) AS k FROM t",
        "SELECT KEYS.REWRAP_KEYSET(uri, other_uri, k) AS k FROM t",
        "SELECT AEAD.ENCRYPT(k, 'x', 'ad') AS c FROM t",
        "SELECT SAFE.AEAD.ENCRYPT(k, 'x', 'ad') AS c FROM t",
        "SELECT AEAD.ENCRYPT(k, 'x', 'ad') AS c FROM t ${when(flag, 'WHERE true')}",
    ] {
        for same_tie_breaking in [false, true] {
            let options = ProveOptions {
                same_tie_breaking,
                ..Default::default()
            };
            let result = prove_equivalent(sql, &format!("{sql} "), &options);
            assert_eq!(
                result.status,
                EquivalenceStatus::Unknown,
                "{sql}: {result:?}"
            );
        }
        assert!(!check_containment(sql, sql, None).contained(), "{sql}");
    }
    // the deterministic variants stay ordinary builtins
    for name in ["DETERMINISTIC_ENCRYPT", "AEAD.DECRYPT_STRING"] {
        assert_ne!(
            volatile::classify(name),
            volatile::Volatility::PerRow,
            "{name}"
        );
    }
}

#[test]
fn generated_outputs_are_not_stable_across_runs() {
    for name in [
        "AI.GENERATE",
        "AI.GENERATE_BOOL",
        "AI.GENERATE_DOUBLE",
        "AI.GENERATE_INT",
        "AI.IF",
        "AI.SCORE",
        "AI.CLASSIFY",
        "AI.EMBED",
        "AI.SIMILARITY",
    ] {
        let sql = format!("SELECT {name}(prompt) AS result FROM t");
        assert_eq!(volatile::classify(name), volatile::Volatility::PerRow);
        assert_eq!(
            prove_equivalent(&sql, &format!("{sql} "), &ProveOptions::default()).status,
            EquivalenceStatus::Unknown
        );
        assert!(!check_containment(&sql, &sql, None).contained());
    }
}
