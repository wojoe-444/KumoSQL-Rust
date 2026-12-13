//! Prove queries equivalent with `kumosql` built for the `proof` profile
//! (`default-features = false`): `core`, `sql`, `prover`, `facts`, `contracts` and `checks`.

use kumosql::prover::{prove_equivalent, ProveOptions};

fn main() {
    let pairs = [
        ("SELECT 1 + 2 AS n", "SELECT 3 AS n"),
        (
            "SELECT a FROM t WHERE b > 1 AND c = 2",
            "SELECT a FROM t WHERE c = 2 AND b > 1",
        ),
        ("SELECT a FROM t", "SELECT b FROM t"),
    ];
    for (left, right) in pairs {
        let proof = prove_equivalent(left, right, &ProveOptions::default());
        println!("{:<7} {left}  <=>  {right}", proof.proven());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proves_and_refuses() {
        let options = ProveOptions::default();
        assert!(prove_equivalent("SELECT 1 + 2 AS n", "SELECT 3 AS n", &options).proven());
        assert!(prove_equivalent(
            "SELECT a FROM t WHERE b > 1 AND c = 2",
            "SELECT a FROM t WHERE c = 2 AND b > 1",
            &options
        )
        .proven());
        assert!(!prove_equivalent("SELECT a FROM t", "SELECT b FROM t", &options).proven());
    }

    #[test]
    fn proof_profile_exposes_facts_and_contracts() {
        // The modules exist in this build; their types are nameable.
        let _ = std::any::type_name::<kumosql::contracts::ContractSet>();
        let _ = std::any::type_name::<kumosql::checks::CheckOptions>();
    }
}
