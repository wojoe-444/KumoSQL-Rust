//! `cargo run -p kumosql-ui --example smoke [-- --repo URL [--branch B]] [--keep]`: the offline
//! end-to-end smoke test (until `kumosql smoke` wires it into the CLI). Exit status 0 means every
//! step passed.

fn main() {
    let mut options = kumosql_ui::SmokeOptions::default();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--repo" => options.repo = args.next(),
            "--branch" => options.branch = args.next(),
            "--work-dir" => options.work_dir = args.next().map(Into::into),
            "--keep" => options.keep = true,
            "--no-second-start" => options.second_start = false,
            other => {
                eprintln!("unknown argument {other}");
                std::process::exit(2);
            }
        }
    }
    let report = kumosql_ui::smoke::run(&options);
    std::process::exit(if report.ok() { 0 } else { 1 });
}
