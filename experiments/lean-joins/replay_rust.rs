use kumosql_prover::{
    certificate::{replay, Certificate, ReplayError},
    ProveOptions, ProverSchema, TableSchema,
};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

type Layout = BTreeMap<String, Vec<(String, String)>>;
type Request = (String, String, String, Layout, String, String);

fn main() {
    let requests: Vec<Request> = serde_json::from_reader(std::io::stdin().lock())
        .unwrap_or_else(|_| panic!("synthetic request decoding failed"));
    for (name, before, after, layout, wire, expected) in requests {
        if format!("{:x}", Sha256::digest(wire.as_bytes())) != expected {
            panic!("synthetic certificate transport mismatch");
        }
        let Ok(certificate) = serde_json::from_str::<Certificate>(&wire) else {
            println!("{name} decode-rejected");
            continue;
        };
        let mut schema = ProverSchema::new();
        for (table, columns) in layout {
            schema.add_table(&table, TableSchema::default().with_types(columns));
        }
        let options = ProveOptions {
            schema: Some(schema),
            ..Default::default()
        };
        let check = |options: &ProveOptions| match replay(&certificate, &before, &after, options) {
            Ok(()) => "accepted",
            Err(ReplayError::Invalid) => "invalid",
            Err(ReplayError::Unsupported) => "unsupported",
        };
        println!("{name} {}", check(&options));
        if matches!(name.as_str(), "grouped_left" | "filter") {
            let mut changed = options;
            changed.compare_names = false;
            println!("{name}-caller-names {}", check(&changed));
            changed.compare_names = true;
            changed.ignore_row_order = false;
            println!("{name}-caller-order {}", check(&changed));
            changed.ignore_row_order = true;
            changed.extended_syntax = true;
            println!("{name}-caller-syntax {}", check(&changed));
            changed.extended_syntax = false;
            changed.same_tie_breaking = true;
            println!("{name}-caller-ties {}", check(&changed));
        }
    }
}
