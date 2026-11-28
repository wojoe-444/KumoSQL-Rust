//! `cargo run -p kumosql-ui --example serve -- [--port N] [--print-port] [--exit-on-stdin-close]
//! [--no-browser] [--verbose] [--project DIR] [--jobs FILE] [--home DIR] [--offline]`: the local UI
//! (until `kumosql ui` wires it into the CLI).

use kumosql_ui::{Connections, UiOptions};

fn main() {
    let mut options = UiOptions::default();
    let mut args = std::env::args().skip(1);
    let value = |args: &mut dyn Iterator<Item = String>, name: &str| {
        args.next().unwrap_or_else(|| {
            eprintln!("{name} needs a value");
            std::process::exit(2)
        })
    };
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--port" => {
                options.port = value(&mut args, "--port").parse().unwrap_or_else(|_| {
                    eprintln!("--port must be between 0 and 65535 (0 picks a free port)");
                    std::process::exit(2)
                })
            }
            "--print-port" => options.print_port = true,
            "--exit-on-stdin-close" => options.exit_on_stdin_close = true,
            "--no-browser" => options.no_browser = true,
            "--verbose" => options.verbose = true,
            "--project" => options.project = Some(value(&mut args, "--project").into()),
            "--git" => options.git = Some(value(&mut args, "--git")),
            "--branch" => options.branch = Some(value(&mut args, "--branch")),
            "--refresh" => options.refresh = true,
            "--jobs" => options.jobs = Some(value(&mut args, "--jobs").into()),
            "--home" => options.home = Some(value(&mut args, "--home").into()),
            "--offline" => options.connections = Connections::offline(),
            other => {
                eprintln!("unknown argument {other}");
                std::process::exit(2);
            }
        }
    }
    if let Err(error) = kumosql_ui::run(options) {
        eprintln!("kumosql ui: {error}");
        std::process::exit(2);
    }
}
