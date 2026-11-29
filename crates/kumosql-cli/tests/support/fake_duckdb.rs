//! A stand-in for the `duckdb` command-line program, for the tests of `q run --duckdb`. It runs no
//! SQL: it speaks the CLI's protocol (the flags, a script on standard input, `-json` output) with
//! canned answers, records what it was given, and can fail in the ways the real one does.
//!
//! Controlled by environment variables: `FAKE_DUCKDB_LOG` (file to append what it received to),
//! `FAKE_DUCKDB_VERSION`, `FAKE_DUCKDB_DESCRIBE` (`name:TYPE|name:TYPE`), `FAKE_DUCKDB_ROWS` (one
//! JSON object per line, the wrapper query's rows), `FAKE_DUCKDB_COUNT` (that many `{"c0":i}` rows
//! instead), and `FAKE_DUCKDB_MODE`: `ok`, `open_error` (fails before any statement), `bind_error`
//! (the DESCRIBE fails), `crash` (stops after the begin marker, exit 0), `stray` (prints a line that
//! is not JSON among the rows), `hang` (never finishes).

use std::io::{Read, Write};

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

fn log(text: &str) {
    if let Some(path) = env("FAKE_DUCKDB_LOG") {
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let _ = writeln!(file, "{text}");
        }
    }
}

fn json_text(text: &str) -> String {
    text.replace('\\', "\\\\").replace('"', "\\\"")
}

fn print_rows(objects: &[String]) {
    let out = std::io::stdout();
    let mut out = out.lock();
    if objects.is_empty() {
        let _ = writeln!(out, "[]");
    } else {
        for (i, object) in objects.iter().enumerate() {
            let open = if i == 0 { "[" } else { "" };
            let close = if i + 1 == objects.len() { "]" } else { "," };
            let _ = writeln!(out, "{open}{object}{close}");
        }
    }
    let _ = out.flush();
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("-version") {
        println!(
            "{} 19864453f7",
            env("FAKE_DUCKDB_VERSION").unwrap_or_else(|| "v1.5.6".into())
        );
        return;
    }
    let mut script = String::new();
    let mut stdin = std::io::stdin();
    let _ = stdin.read_to_string(&mut script);
    log(&format!("ARGS {}", args.join("\u{1f}")));
    log(&format!("HOME {}", env("HOME").unwrap_or_default()));
    log(&format!(
        "USERPROFILE {}",
        env("USERPROFILE").unwrap_or_default()
    ));
    log(&format!(
        "CWD {}",
        std::env::current_dir()
            .map(|d| d.display().to_string())
            .unwrap_or_default()
    ));
    for line in script.lines() {
        log(&format!("STMT {line}"));
    }
    let mode = env("FAKE_DUCKDB_MODE").unwrap_or_else(|| "ok".into());
    if mode == "open_error" {
        eprintln!("IO Error: Could not open database file: not a DuckDB database");
        std::process::exit(1);
    }
    for line in script.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with("SET ") {
            continue;
        }
        if line.contains("'kumosql:begin'") {
            print_rows(&["{\"marker\":\"kumosql:begin\"}".to_string()]);
            if mode == "crash" {
                return;
            }
            if mode == "hang" {
                std::thread::sleep(std::time::Duration::from_secs(120));
                return;
            }
        } else if line.contains("'kumosql:end'") {
            print_rows(&["{\"marker\":\"kumosql:end\"}".to_string()]);
        } else if line.starts_with("DESCRIBE ") {
            if mode == "bind_error" {
                eprintln!("Binder Error: Referenced column \"nope\" not found in FROM clause!");
                eprintln!("Candidate bindings: \"id\", \"name\"");
                std::process::exit(1);
            }
            let columns = env("FAKE_DUCKDB_DESCRIBE").unwrap_or_else(|| "x:INTEGER".into());
            let objects: Vec<String> = columns
                .split('|')
                .filter_map(|c| c.split_once(':'))
                .map(|(name, kind)| {
                    format!(
                        "{{\"column_name\":\"{}\",\"column_type\":\"{}\",\"null\":\"YES\",\"key\":null,\"default\":null,\"extra\":null}}",
                        json_text(name),
                        json_text(kind)
                    )
                })
                .collect();
            print_rows(&objects);
        } else if line.starts_with("SELECT ") && line.contains(" AS \"t\"(\"c0\"") {
            let mut objects: Vec<String> =
                match env("FAKE_DUCKDB_COUNT").and_then(|n| n.parse::<u64>().ok()) {
                    Some(count) => (0..count).map(|i| format!("{{\"c0\":{i}}}")).collect(),
                    None => env("FAKE_DUCKDB_ROWS")
                        .unwrap_or_default()
                        .lines()
                        .map(str::to_string)
                        .collect(),
                };
            if mode == "stray" {
                objects.insert(0, "Warning: something unexpected".to_string());
            }
            print_rows(&objects);
        }
    }
}
