//! Command line for the study. Every command is offline. `generate`, `check` and
//! `extract-fixtures` read a local checkout given on the command line; `compare` reads only
//! committed files.

use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use googlesql_signatures_study::resolve::Resolver;
use googlesql_signatures_study::{cases, compare, drift, generate, pin, PRIMARY_TABLE};

const USAGE: &str = "\
usage:
  googlesql-signatures-study generate --checkout DIR [--pin primary|drift-control] [--out FILE]
      Read the pinned files from DIR, verify their hashes, write the table (default: the pin's
      committed path).
  googlesql-signatures-study check --checkout DIR [--pin primary|drift-control]
      Regenerate in memory and fail unless it is byte-identical to the committed table.
  googlesql-signatures-study extract-fixtures --fixtures DIR [--out FILE]
      Select the development-split compliance cases the comparison uses (default:
      corpus/fixture-calls.json).
  googlesql-signatures-study compare [--out-dir DIR]
      Score the committed table and KumoSQL's current rules on the committed cases; write
      RESULTS.md and comparison.json (default: report/).
  googlesql-signatures-study diff OLD.json NEW.json [--out FILE]
      Print the behavioural differences between two generated tables (input hashes ignored).
  googlesql-signatures-study stats
      Time parsing the committed table and resolving every committed call (run with --release).";

fn main() -> ExitCode {
    match run(std::env::args().skip(1).collect()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn flag(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1).cloned())
}

fn run(args: Vec<String>) -> Result<(), String> {
    let Some(command) = args.first() else {
        return Err(USAGE.to_string());
    };
    let pins = pin::load()?;
    match command.as_str() {
        "generate" | "check" => {
            let checkout = PathBuf::from(flag(&args, "--checkout").ok_or(USAGE)?);
            let pin = pins.pin(&flag(&args, "--pin").unwrap_or_else(|| "primary".to_string()))?;
            let started = Instant::now();
            let table = generate::generate_from_checkout(&pins, pin, &checkout)?;
            let bytes = generate::to_bytes(&table);
            let elapsed = started.elapsed();
            let committed = pin::crate_dir().join(&pin.generated);
            if command == "generate" {
                let out = flag(&args, "--out").map(PathBuf::from).unwrap_or(committed);
                fs::write(&out, &bytes).map_err(|e| format!("{}: {e}", out.display()))?;
                println!(
                    "wrote {} ({} bytes, {} casts, {} functions, {} signatures) in {:.0} ms",
                    out.display(),
                    bytes.len(),
                    table.casts.len(),
                    table.functions.len(),
                    table
                        .functions
                        .iter()
                        .map(|f| f.signatures.len())
                        .sum::<usize>(),
                    elapsed.as_secs_f64() * 1000.0
                );
            } else {
                let old =
                    fs::read(&committed).map_err(|e| format!("{}: {e}", committed.display()))?;
                if old != bytes {
                    return Err(format!(
                        "{} differs from a fresh generation from {}; run `generate` and review the diff",
                        committed.display(),
                        checkout.display()
                    ));
                }
                println!(
                    "{} is up to date ({} bytes)",
                    committed.display(),
                    bytes.len()
                );
            }
            Ok(())
        }
        "extract-fixtures" => {
            let dir = PathBuf::from(flag(&args, "--fixtures").ok_or(USAGE)?);
            let out = flag(&args, "--out")
                .map(PathBuf::from)
                .unwrap_or_else(|| pin::crate_dir().join(cases::FIXTURE_CALLS));
            let set = cases::extract_fixture_calls(&dir)?;
            let bytes = cases::fixture_bytes(&set);
            fs::write(&out, &bytes).map_err(|e| format!("{}: {e}", out.display()))?;
            println!(
                "wrote {} ({} calls from {} development files, {} rejected candidates)",
                out.display(),
                set.calls.len(),
                set.files.len(),
                set.skipped.values().sum::<usize>()
            );
            Ok(())
        }
        "compare" => {
            let out_dir = flag(&args, "--out-dir")
                .map(PathBuf::from)
                .unwrap_or_else(|| pin::crate_dir().join("report"));
            let report = compare::run()?;
            fs::create_dir_all(&out_dir).map_err(|e| e.to_string())?;
            fs::write(out_dir.join("RESULTS.md"), compare::markdown(&report))
                .map_err(|e| e.to_string())?;
            fs::write(out_dir.join("comparison.json"), compare::json(&report))
                .map_err(|e| e.to_string())?;
            println!("{}", compare::summary(&report));
            Ok(())
        }
        "stats" => {
            const ROUNDS: u32 = 200;
            let started = Instant::now();
            for _ in 0..ROUNDS {
                generate::from_bytes(PRIMARY_TABLE.as_bytes())?;
            }
            let parse = started.elapsed() / ROUNDS;
            let table = generate::from_bytes(PRIMARY_TABLE.as_bytes())?;
            let profiles = compare::profiles()?;
            let mut calls = cases::spec_probes()?;
            calls.extend(cases::load_fixture_calls()?.calls);
            let resolver = Resolver::new(&table);
            let started = Instant::now();
            for _ in 0..ROUNDS {
                for call in &calls {
                    std::hint::black_box(resolver.resolve(
                        &call.function,
                        &call.inputs,
                        &profiles[&call.profile],
                    ));
                }
            }
            let per_call = started.elapsed() / (ROUNDS * calls.len() as u32);
            println!(
                "table: {} bytes, {} type kinds, {} type entries, {} casts, {} functions, {} signatures, {} supertype rows",
                PRIMARY_TABLE.len(),
                table.type_kinds.len(),
                table.type_support.len(),
                table.casts.len(),
                table.functions.len(),
                table.functions.iter().map(|f| f.signatures.len()).sum::<usize>(),
                table.derived.supertypes.len()
            );
            println!(
                "parse: {:.3} ms per table; resolve: {:.2} us per call over {} calls",
                parse.as_secs_f64() * 1e3,
                per_call.as_secs_f64() * 1e6,
                calls.len()
            );
            Ok(())
        }
        "diff" => {
            let (Some(old), Some(new)) = (args.get(1), args.get(2)) else {
                return Err(USAGE.to_string());
            };
            let read = |p: &String| {
                fs::read(p)
                    .map_err(|e| format!("{p}: {e}"))
                    .and_then(|b| generate::from_bytes(&b))
            };
            let text = drift::markdown(&read(old)?, &read(new)?);
            match flag(&args, "--out") {
                Some(out) => fs::write(&out, &text).map_err(|e| format!("{out}: {e}"))?,
                None => print!("{text}"),
            }
            Ok(())
        }
        _ => Err(USAGE.to_string()),
    }
}
