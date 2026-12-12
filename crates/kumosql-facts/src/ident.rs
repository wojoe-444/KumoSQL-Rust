//! Names and stable identifiers.

use std::fmt;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

macro_rules! name_type {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            /// Wraps a name. No normalization happens: names compare byte for byte.
            pub fn new(name: impl Into<String>) -> Self {
                Self(name.into())
            }

            /// The name as text.
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl From<&str> for $name {
            fn from(name: &str) -> Self {
                Self(name.to_owned())
            }
        }

        impl From<String> for $name {
            fn from(name: String) -> Self {
                Self(name)
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

name_type!(
    /// An opaque relation name: a table, view or model, as the caller names it.
    ///
    /// The facts crate never resolves, case-folds or qualifies names. Callers must use one
    /// spelling per relation (for example a fully qualified `project.dataset.table`).
    Relation
);
name_type!(
    /// An opaque column name inside one relation. Compared byte for byte.
    Column
);
name_type!(
    /// The stable identity of a fact: a digest of its normalized logical content.
    ///
    /// Two facts that mean the same thing under normalization (see
    /// [`Fact::normalized`](crate::Fact::normalized)) have the same id. Origin, evidence and
    /// verification state are not part of identity.
    FactId
);
name_type!(
    /// The stable identity of one derivation: a digest of its conclusion, rule and premises.
    DerivationId
);

const FACT_DOMAIN: &str = "kumosql-facts/fact/v1";
const DERIVATION_DOMAIN: &str = "kumosql-facts/derivation/v1";

fn digest(domain: &str, text: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(domain.as_bytes());
    hasher.update([0]);
    hasher.update(text.as_bytes());
    hex::encode(&hasher.finalize()[..16])
}

impl FactId {
    pub(crate) fn from_canonical(text: &str) -> Self {
        Self(format!("fact1:{}", digest(FACT_DOMAIN, text)))
    }
}

impl DerivationId {
    pub(crate) fn compute(conclusion: &FactId, rule: &str, premises: &[FactId]) -> Self {
        let mut text = String::new();
        text.push_str(conclusion.as_str());
        text.push('\0');
        text.push_str(rule);
        for premise in premises {
            text.push('\0');
            text.push_str(premise.as_str());
        }
        Self(format!("drv1:{}", digest(DERIVATION_DOMAIN, &text)))
    }
}

/// Quotes a string for canonical text: double quotes, with `\"`, `\\` and `\u{..}` escapes.
pub(crate) fn quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() => out.push_str(&format!("\\u{{{:04x}}}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}
