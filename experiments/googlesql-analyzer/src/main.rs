//! `record`: run the pinned GoogleSQL analyzer (live, local) and write the recording.
//! `compare`: compare KumoSQL with the recording (offline) and write `report/`.

use std::path::PathBuf;
use std::process::ExitCode;

use googlesql_analyzer_comparison::{
    corpus, offline_report, record, report, timing_path, RECORDING,
};

fn usage() -> ExitCode {
    eprintln!(
        "usage:\n  googlesql-analyzer-comparison record --binary PATH [--wsl DISTRO] [--out FILE]\n  googlesql-analyzer-comparison compare [--recording FILE]"
    );
    ExitCode::from(2)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let flag = |name: &str| {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };
    let root = corpus::root();
    match args.first().map(String::as_str) {
        Some("record") => {
            let Some(binary) = flag("--binary") else {
                return usage();
            };
            let launcher = record::Launcher {
                binary: PathBuf::from(binary),
                wsl: flag("--wsl"),
            };
            let out = flag("--out")
                .map(PathBuf::from)
                .unwrap_or_else(|| root.join(RECORDING));
            let timing_out = timing_path(&out);
            let work = root.join(".cache/run");
            match record::record_all(
                &launcher,
                &corpus::load_pin(),
                &corpus::load_catalog(),
                &corpus::load_cases(),
                &work,
            ) {
                Ok((recording, timing)) => {
                    let json = serde_json::to_string_pretty(&recording).unwrap() + "\n";
                    std::fs::write(&out, json).expect("write the recording");
                    let json = serde_json::to_string_pretty(&timing).unwrap() + "\n";
                    std::fs::write(&timing_out, json).expect("write the timing");
                    for r in &timing.runs {
                        println!(
                            "{} {}: {} statements in {} ms",
                            r.profile, r.what, r.statements, r.millis
                        );
                    }
                    println!("wrote {} and {}", out.display(), timing_out.display());
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("record failed: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        Some("compare") => {
            let recording = flag("--recording")
                .map(PathBuf::from)
                .unwrap_or_else(|| root.join(RECORDING));
            match offline_report(&recording) {
                Ok((report, timing)) => {
                    let dir = root.join("report");
                    std::fs::create_dir_all(&dir).expect("report dir");
                    let json = serde_json::to_string_pretty(&report).unwrap() + "\n";
                    std::fs::write(dir.join("report.json"), json).expect("write report.json");
                    std::fs::write(
                        dir.join("RESULTS.md"),
                        report::markdown(&report, timing.as_ref()),
                    )
                    .expect("write RESULTS.md");
                    println!(
                        "{} cases, {} disagreements, {} problems",
                        report.cases.len(),
                        report.disagreements.len(),
                        report.problems.len()
                    );
                    for p in &report.problems {
                        println!("problem: {p}");
                    }
                    if report.ok() {
                        ExitCode::SUCCESS
                    } else {
                        ExitCode::FAILURE
                    }
                }
                Err(e) => {
                    eprintln!("compare failed: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        _ => usage(),
    }
}
