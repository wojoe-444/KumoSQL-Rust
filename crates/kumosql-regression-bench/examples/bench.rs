//! Run the regression benchmark.
//!
//! ```text
//! cargo run -p kumosql-regression-bench --example bench                       # offline sample, counts
//! cargo run -p kumosql-regression-bench --example bench -- --id ID --details  # replay one case
//! cargo run -p kumosql-regression-bench --example bench -- --no-sample \
//!     --slt /path/to/sqllogictest/test/select2.test --slt-max 200 --log run.jsonl --json run.json
//! ```
//!
//! Inputs are this crate's fixtures (`--no-sample` drops them) plus explicit local paths:
//! `--slt FILE` (SQLLogicTest; `--slt-stride N`, `--slt-offset N`, `--slt-max N`), `--edge FILE`
//! (archived edge-case JSON), `--dataform NAME=DIR` and `--sql NAME=DIR`. Selection: `--family F`,
//! `--id ID` (repeatable), `--dev-only`, `--held-out-only`, `--max-cases N`. `--log FILE` appends
//! each case's records as JSON lines and skips cases already there (resume). `--json FILE` writes the
//! counts. `--details` prints each record; held-out details are hidden unless `--show-held-out`.
//! `--bless` rewrites `fixtures/baseline.json` from an unfiltered offline-sample run.
//! Nothing is fetched and nothing else is written.

use std::path::PathBuf;
use std::process::ExitCode;

use kumosql_regression_bench::report::{Family, Split};
use kumosql_regression_bench::{log, run_streaming, Inputs, Ledger, Report, Selection};

fn main() -> ExitCode {
    match real_main() {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(2)
        }
    }
}

fn value(args: &mut impl Iterator<Item = String>, flag: &str) -> Result<String, String> {
    args.next().ok_or_else(|| format!("{flag} needs a value"))
}

fn named(v: &str, flag: &str) -> Result<(String, PathBuf), String> {
    let (name, dir) = v
        .split_once('=')
        .ok_or_else(|| format!("{flag} takes NAME=DIR"))?;
    Ok((name.to_string(), PathBuf::from(dir)))
}

fn real_main() -> Result<ExitCode, String> {
    let mut inputs = Inputs::offline_sample();
    let mut extra = Inputs::empty();
    let mut sample = true;
    let mut selection = Selection::default();
    let (mut log_path, mut json_path) = (None::<PathBuf>, None::<PathBuf>);
    let (mut details, mut show_held_out, mut bless) = (false, false, false);
    let (mut stride, mut offset, mut max) = (None, None, None);
    let mut args = std::env::args().skip(1);
    while let Some(flag) = args.next() {
        let parse_n = |v: String| {
            v.parse::<usize>()
                .map_err(|_| format!("{flag}: not a number"))
        };
        match flag.as_str() {
            "--no-sample" => sample = false,
            "--slt" => {
                let path = PathBuf::from(value(&mut args, &flag)?);
                let name = format!(
                    "local/{}",
                    path.file_name().unwrap_or_default().to_string_lossy()
                );
                extra.slt_files.push((name, path));
            }
            "--slt-stride" => stride = Some(parse_n(value(&mut args, &flag)?)?),
            "--slt-offset" => offset = Some(parse_n(value(&mut args, &flag)?)?),
            "--slt-max" => max = Some(parse_n(value(&mut args, &flag)?)?),
            "--edge" => extra
                .edge_case_files
                .push(PathBuf::from(value(&mut args, &flag)?)),
            "--dataform" => extra
                .dataform_projects
                .push(named(&value(&mut args, &flag)?, &flag)?),
            "--sql" => extra
                .sql_folders
                .push(named(&value(&mut args, &flag)?, &flag)?),
            "--family" => {
                let v = value(&mut args, &flag)?;
                selection
                    .families
                    .insert(Family::parse(&v).ok_or_else(|| format!("unknown family {v}"))?);
            }
            "--id" => {
                selection
                    .ids
                    .get_or_insert_with(Default::default)
                    .insert(value(&mut args, &flag)?);
            }
            "--dev-only" => selection.dev_only = true,
            "--held-out-only" => selection.held_out_only = true,
            "--max-cases" => selection.max_cases = Some(parse_n(value(&mut args, &flag)?)?),
            "--log" => log_path = Some(PathBuf::from(value(&mut args, &flag)?)),
            "--json" => json_path = Some(PathBuf::from(value(&mut args, &flag)?)),
            "--details" => details = true,
            "--show-held-out" => show_held_out = true,
            "--bless" => bless = true,
            "--help" | "-h" => {
                println!("see the comment at the top of examples/bench.rs");
                return Ok(ExitCode::SUCCESS);
            }
            other => return Err(format!("unknown argument {other}")),
        }
    }
    if bless
        && (!extra.slt_files.is_empty()
            || !extra.edge_case_files.is_empty()
            || !extra.dataform_projects.is_empty()
            || !extra.sql_folders.is_empty()
            || offset.is_some()
            || max.is_some())
    {
        return Err("--bless cannot include external inputs or sample bounds".into());
    }
    if !sample {
        inputs = Inputs::empty();
    }
    inputs.slt_files.extend(extra.slt_files);
    inputs.edge_case_files.extend(extra.edge_case_files);
    inputs.dataform_projects.extend(extra.dataform_projects);
    inputs.sql_folders.extend(extra.sql_folders);
    if let Some(s) = stride {
        inputs.slt_stride = s;
    }
    if let Some(o) = offset {
        inputs.slt_offset = o;
    }
    inputs.slt_max_queries = max.or(inputs.slt_max_queries);
    if bless
        && (!sample
            || inputs.slt_stride != 10
            || selection.ids.is_some()
            || !selection.families.is_empty()
            || selection.dev_only
            || selection.held_out_only
            || selection.max_cases.is_some()
            || log_path.is_some())
    {
        return Err("--bless needs an unfiltered offline-sample run".into());
    }

    let ledger = Ledger::load()?;
    let mut report = match &log_path {
        Some(p) => log::read(p)?,
        None => Report::default(),
    };
    if !report.records.is_empty() {
        eprintln!(
            "resuming: {} cases already in the log",
            log::done(&report).len()
        );
    }
    selection.skip = log::done(&report);
    let mut write_error = None;
    run_streaming(&inputs, &selection, &ledger, &mut |records| {
        if let Some(p) = &log_path {
            if let Err(e) = log::append(p, &records) {
                write_error.get_or_insert(e);
            }
        }
        if details {
            for r in &records {
                if r.split == Split::HeldOut && !show_held_out {
                    println!("{} [{}] held out: {}", r.case, r.check, r.outcome.name());
                } else {
                    println!(
                        "{} [{}] {:?} {}: {}{}",
                        r.case,
                        r.check,
                        r.evidence,
                        r.outcome.name(),
                        r.detail,
                        r.adjudication
                            .as_ref()
                            .map(|a| format!(" ({a})"))
                            .unwrap_or_default()
                    );
                }
            }
        }
        report.records.extend(records);
    })?;
    if let Some(e) = write_error {
        return Err(e);
    }
    if let Some(ids) = &selection.ids {
        let done = log::done(&report);
        if let Some(missing) = ids.difference(&done).next() {
            return Err(format!("no result for requested case {missing}"));
        }
    }

    print!("{}", report.summary_text());
    let failures = report.unadjudicated_failures();
    for r in &failures {
        if !details || (r.split == Split::HeldOut && !show_held_out) {
            println!(
                "UNADJUDICATED {} [{}] {}",
                r.case,
                r.check,
                r.outcome.name()
            );
        } else {
            println!(
                "UNADJUDICATED {} [{}] {}: {}",
                r.case,
                r.check,
                r.outcome.name(),
                r.detail
            );
        }
    }
    let summary = serde_json::json!({
        "cases": report.case_counts(),
        "counts": report.counts(),
        "unadjudicated": failures.iter().map(|r| format!("{} [{}]", r.case, r.check)).collect::<Vec<_>>(),
    });
    if let Some(p) = &json_path {
        std::fs::write(p, serde_json::to_string_pretty(&summary).unwrap() + "\n")
            .map_err(|e| format!("{}: {e}", p.display()))?;
    }
    if bless {
        if !failures.is_empty() || !ledger.stale(&report.records).is_empty() {
            return Err("resolve unadjudicated failures and stale entries before --bless".into());
        }
        let path = kumosql_regression_bench::manifest::fixtures_dir().join("baseline.json");
        let baseline = serde_json::json!({
            "about": "Counts of the offline sample: family -> split -> check -> outcome. Rewritten only by `--bless`.",
            "cases": report.case_counts(),
            "counts": report.counts(),
        });
        std::fs::write(
            &path,
            serde_json::to_string_pretty(&baseline).unwrap() + "\n",
        )
        .map_err(|e| format!("{}: {e}", path.display()))?;
        println!("wrote {}", path.display());
    }
    Ok(if failures.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}
