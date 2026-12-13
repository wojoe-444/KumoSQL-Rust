//! The development / held-out assignment.
//!
//! A group is held out when the first eight bytes of `SHA-256("kumosql-regression-bench:" + group)`, read
//! as a big-endian integer, are 0 modulo 5. The group keeps related cases on one side: a whole project for
//! Dataform, a whole file for BigQuery SQL, a whole UDF (all its test inputs) for BigQuery Utils, and one
//! query for the engine suite and the edge cases, which share only their setup tables.
//!
//! The assignment is fixed by the rule, never by a list, so adding sources cannot move an existing case.

use sha2::{Digest, Sha256};

use crate::report::Split;

/// The salt that keeps this assignment independent of the GoogleSQL fixture schemes.
pub const SALT: &str = "kumosql-regression-bench:";

/// The split of `group`.
pub fn assign(group: &str) -> Split {
    let digest = Sha256::digest(format!("{SALT}{group}").as_bytes());
    let mut first = [0u8; 8];
    first.copy_from_slice(&digest[..8]);
    if u64::from_be_bytes(first) % 5 == 0 {
        Split::HeldOut
    } else {
        Split::Dev
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_rule_is_stable_and_holds_out_about_a_fifth() {
        assert_eq!(assign("x"), assign("x"));
        let held = (0..2000)
            .filter(|i| assign(&format!("g{i}")) == Split::HeldOut)
            .count();
        assert!((300..500).contains(&held), "{held}");
    }
}
