//! Full local inventory of a pinned GoogleSQL checkout. Development only; reads local files, writes
//! only the JSON path it is given, and makes no network connection.
//!
//! ```text
//! cargo run -p kumosql-googlesql-fixtures --example inventory -- <googlesql checkout> [--json PATH] [--cases]
//! cargo run -p kumosql-googlesql-fixtures --example inventory -- --sample [--json PATH] [--cases]
//! ```
//!
//! `<googlesql checkout>` is the repository root or its `googlesql/compliance/testdata` directory.
//! The run refuses a checkout whose files differ from the pinned manifest.

use std::process::ExitCode;

use kumosql_googlesql_fixtures::checkout::load_checkout;
use kumosql_googlesql_fixtures::manifest::HistoricalSplits;
use kumosql_googlesql_fixtures::sample::load_sample;
use kumosql_googlesql_fixtures::Inventory;

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let mut source = None;
    let mut json = None;
    let mut with_cases = false;
    let mut sample = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--json" => json = args.next(),
            "--cases" => with_cases = true,
            "--sample" => sample = true,
            "-h" | "--help" => {
                eprintln!(
                    "usage: inventory (<googlesql checkout> | --sample) [--json PATH] [--cases]"
                );
                return ExitCode::SUCCESS;
            }
            _ => source = Some(arg),
        }
    }
    let (files, revision) = if sample {
        match load_sample() {
            Ok(files) => (files, None),
            Err(error) => {
                eprintln!("sample: {error}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        let Some(path) = source else {
            eprintln!("usage: inventory (<googlesql checkout> | --sample) [--json PATH] [--cases]");
            return ExitCode::from(2);
        };
        match load_checkout(&path) {
            Ok(corpus) => (corpus.files, Some(corpus.revision)),
            Err(error) => {
                eprintln!("{path}: {error}");
                return ExitCode::FAILURE;
            }
        }
    };
    let mut inventory = Inventory::build(&files, revision, with_cases);
    if !sample {
        inventory.compare_historical(&HistoricalSplits::historical());
    }
    print!("{}", inventory.report());
    if let Some(path) = json {
        let text = serde_json::to_string_pretty(&inventory).expect("the inventory serialises");
        if let Err(error) = std::fs::write(&path, text + "\n") {
            eprintln!("{path}: {error}");
            return ExitCode::FAILURE;
        }
        eprintln!("wrote {path}");
    }
    ExitCode::SUCCESS
}
