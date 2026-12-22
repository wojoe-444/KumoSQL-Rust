//! The command registry, `kumosql capabilities` and `docs/command-map.md` cannot drift apart:
//!
//! * `capabilities` validates against its schema, equals what `kumosql_api` returns, and lists
//!   exactly the commands the binary has;
//! * every command has a schema file and every schema file belongs to a command;
//! * the tables in `docs/command-map.md` equal the registry;
//! * every public module of the analysis crates is exposed by a command or has a written exception.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};

use kumosql_cli::{capabilities, run, Command, Request, INPUT_FORMATS};
use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

/// The crates whose public modules must each have a command or an exception.
const SCANNED: [&str; 4] = [
    "kumosql-analysis",
    "kumosql-refactor",
    "kumosql-pipeline",
    "kumosql-checks",
];

fn workspace() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn cli(args: &[&str]) -> (String, i32) {
    let out = Process::new(BIN)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("the kumosql binary runs");
    (
        String::from_utf8(out.stdout).expect("UTF-8 stdout"),
        out.status.code().expect("exited"),
    )
}

fn binary_capabilities() -> Value {
    let (stdout, code) = cli(&["capabilities"]);
    assert_eq!(code, 0, "{stdout}");
    serde_json::from_str(&stdout).unwrap()
}

fn commands_of(document: &Value) -> Vec<&Value> {
    document["commands"].as_array().unwrap().iter().collect()
}

/// The data rows of the first table after the heading `heading`, as trimmed cells with
/// backticks removed.
fn table(markdown: &str, heading: &str) -> Vec<Vec<String>> {
    let mut lines = markdown.lines();
    assert!(
        lines.any(|l| l.trim_end() == heading),
        "docs/command-map.md has no heading {heading}"
    );
    let mut rows = Vec::new();
    let mut seen_table = false;
    for line in lines {
        let line = line.trim();
        if line.starts_with('|') {
            seen_table = true;
            rows.push(
                line.trim_matches('|')
                    .split('|')
                    .map(|cell| cell.trim().replace('`', ""))
                    .collect::<Vec<_>>(),
            );
        } else if seen_table {
            break;
        }
    }
    assert!(rows.len() > 2, "empty table under {heading}");
    rows.drain(..2); // header and separator
    rows
}

fn command_map() -> String {
    std::fs::read_to_string(workspace().join("docs/command-map.md")).expect("docs/command-map.md")
}

#[test]
fn capabilities_validates_and_matches_the_library() {
    let document = binary_capabilities();
    let schema: Value = serde_json::from_str(Command::Capabilities.json_schema()).unwrap();
    jsonschema::meta::validate(&schema).unwrap();
    let validator = jsonschema::validator_for(&schema).unwrap();
    let errors: Vec<String> = validator
        .iter_errors(&document)
        .map(|e| e.to_string())
        .collect();
    assert!(errors.is_empty(), "{errors:?}");

    assert_eq!(document["schema"], "kumosql/capabilities/v1");
    assert_eq!(document["kumosql_version"], kumosql_cli::VERSION);
    let features: &[&str] = if cfg!(feature = "lsp") { &["lsp"] } else { &[] };
    let expected = serde_json::to_value(capabilities(features)).unwrap();
    assert_eq!(document, expected);
    let lsp = document["other_commands"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "lsp")
        .unwrap();
    assert_eq!(lsp["available"], cfg!(feature = "lsp"));
}

#[test]
fn capabilities_is_deterministic_and_identical_through_run() {
    let (first, _) = cli(&["capabilities"]);
    let (second, _) = cli(&["capabilities", "--offline"]);
    assert_eq!(first, second);
    let (pretty, _) = cli(&["capabilities", "--pretty"]);
    assert!(pretty.lines().count() > 10);
    assert_eq!(
        serde_json::from_str::<Value>(&pretty).unwrap(),
        serde_json::from_str::<Value>(&first).unwrap()
    );
    let features: Vec<String> = if cfg!(feature = "lsp") {
        vec!["lsp".to_string()]
    } else {
        Vec::new()
    };
    let output = run(&Request::Capabilities { features }, false);
    assert_eq!(output.exit_code, 0);
    assert_eq!(output.stdout, first);
    assert!(first.starts_with("{\"schema\":\"kumosql/capabilities/v1\",\"kumosql_version\":"));
}

#[test]
fn schema_prints_the_capabilities_schema() {
    let (stdout, code) = cli(&["schema", "capabilities"]);
    assert_eq!(code, 0);
    let printed: Value = serde_json::from_str(&stdout).unwrap();
    let shipped: Value = serde_json::from_str(Command::Capabilities.json_schema()).unwrap();
    assert_eq!(printed, shipped);
}

#[test]
fn every_command_has_a_schema_file_and_every_schema_file_a_command() {
    let dir = workspace().join("crates/kumosql-api/schemas/v1");
    let files: BTreeSet<String> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().is_file())
        .filter_map(|e| {
            e.file_name()
                .to_string_lossy()
                .strip_suffix(".schema.json")
                .map(str::to_string)
        })
        .collect();
    let documents: BTreeSet<String> = Command::ALL.iter().map(|c| c.name().to_string()).collect();
    assert_eq!(files, documents, "schema files and Command::ALL differ");

    let document = binary_capabilities();
    let listed: BTreeSet<String> = commands_of(&document)
        .iter()
        .map(|c| c["name"].as_str().unwrap().to_string())
        .collect();
    let mut with_command = documents.clone();
    with_command.remove("error");
    assert_eq!(listed, with_command);

    for command in commands_of(&document) {
        let name = command["name"].as_str().unwrap();
        assert!(files.contains(name), "{name} has no schema file");
        let (stdout, code) = cli(&["schema", name]);
        assert_eq!(code, 0, "kumosql schema {name}");
        let schema: Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(schema["properties"]["schema"]["const"], command["schema"]);
        assert_eq!(command["schema_version"], 1);
    }
}

#[test]
fn the_binary_has_exactly_the_listed_commands() {
    let document = binary_capabilities();
    let mut expected: BTreeSet<String> = BTreeSet::new();
    for command in commands_of(&document) {
        let invocation = command["invocation"].as_str().unwrap();
        let words: Vec<&str> = invocation.split(' ').collect();
        expected.insert(words[0].to_string());
        let mut args = words.clone();
        args.push("--help");
        let (_, code) = cli(&args);
        assert_eq!(code, 0, "kumosql {invocation} --help");
    }
    for other in document["other_commands"].as_array().unwrap() {
        if other["available"] == true {
            let invocation = other["invocation"].as_str().unwrap();
            expected.insert(invocation.split(' ').next().unwrap().to_string());
        }
    }

    let (help, code) = cli(&["--help"]);
    assert_eq!(code, 0);
    let in_help: BTreeSet<String> = help
        .lines()
        .skip_while(|l| l.trim_end() != "Commands:")
        .skip(1)
        .take_while(|l| l.starts_with("  "))
        .filter(|l| !l.starts_with("   "))
        .filter_map(|l| l.split_whitespace().next())
        .map(str::to_string)
        .collect();
    // clap lists the subcommands of a flattened enum at the top level, so `help` is the only
    // name it can add.
    let in_help: BTreeSet<String> = in_help.into_iter().filter(|c| c != "help").collect();
    assert_eq!(
        in_help, expected,
        "`kumosql --help` and capabilities differ"
    );
}

#[test]
fn the_command_table_equals_the_registry() {
    let markdown = command_map();
    let document = binary_capabilities();
    let rows = table(&markdown, "## Commands");
    let by_name: BTreeMap<&str, &Vec<String>> = rows.iter().map(|r| (r[0].as_str(), r)).collect();
    assert_eq!(by_name.len(), rows.len(), "a command is listed twice");
    let listed = commands_of(&document);
    assert_eq!(
        by_name.len(),
        listed.len(),
        "docs/command-map.md and the registry list different commands"
    );
    let api_source: String = std::fs::read_dir(workspace().join("crates/kumosql-api/src"))
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().is_some_and(|x| x == "rs"))
        .map(|e| std::fs::read_to_string(e.path()).unwrap())
        .collect();
    for command in listed {
        let name = command["name"].as_str().unwrap();
        let row = by_name
            .get(name)
            .unwrap_or_else(|| panic!("docs/command-map.md has no row for {name}"));
        assert_eq!(
            row[1],
            format!("kumosql {}", command["invocation"].as_str().unwrap()),
            "{name}"
        );
        let function = command["api_function"].as_str().unwrap();
        assert_eq!(row[2], format!("kumosql_api::{function}"), "{name}");
        assert!(
            api_source.contains(&format!("pub fn {function}("))
                || api_source.contains(&format!("pub fn {function}<")),
            "{name}: kumosql_api has no pub fn {function}"
        );
        let module = command["library_module"].as_str().unwrap();
        assert_eq!(row[3], module, "{name}");
        assert_eq!(row[4], command["schema"].as_str().unwrap(), "{name}");
        assert_module_exists(module);
    }

    let formats = table(&markdown, "## Input formats");
    let documented: Vec<(String, String)> = formats
        .into_iter()
        .map(|r| (r[0].clone(), r[1].clone()))
        .collect();
    let registry: Vec<(String, String)> = INPUT_FORMATS
        .iter()
        .map(|f| (f.id.to_string(), f.description.replace('`', "")))
        .collect();
    assert_eq!(
        documented, registry,
        "input formats differ from the registry"
    );
    assert_eq!(
        document["input_formats"].as_array().unwrap().len(),
        INPUT_FORMATS.len()
    );
}

/// Options that name a file, with the input format id their commands list in `capabilities`.
const FILE_OPTIONS: [(&str, &str); 18] = [
    ("--column-attributes", "column-docs"),
    ("--compiled", "compiled-graph-json"),
    ("--contracts", "contracts"),
    ("--conventions", "conventions-file"),
    ("--docs", "column-docs"),
    ("--facts", "json-input"),
    ("--functions", "sql-definitions"),
    ("--jobs", "job-history"),
    ("--malloy", "malloy-dir"),
    ("--procedures", "sql-definitions"),
    ("--profiles", "profiles-json"),
    ("--project", "dataform-project"),
    ("--reports", "report-dependencies"),
    ("--schema", "table-schema"),
    ("--sizes", "table-sizes"),
    ("--usage", "usage-export"),
    ("--views", "sql-definitions"),
    ("--workflows", "dataform-schedules"),
];

/// Where one of [`FILE_OPTIONS`] takes something else, and what.
const OTHER_FILES: [(&str, &str, &str); 7] = [
    ("fd-contracts", "--contracts", "fd-contracts"),
    ("stand-ins", "--contracts", "stand-in-contracts"),
    // the name of a warehouse project
    ("assets", "--project", ""),
    ("script-lineage", "--project", ""),
    // it searches the folder for table names
    ("asset-index add", "--docs", ""),
    // it prints the settings the file and the flags give, and reads none of the files they name
    ("config", "--schema", ""),
    ("config", "--usage", ""),
];

#[test]
fn a_command_lists_the_input_of_every_file_option() {
    let document = binary_capabilities();
    let mut missing = Vec::new();
    for command in commands_of(&document) {
        let invocation = command["invocation"].as_str().unwrap();
        let words: Vec<&str> = invocation.split_whitespace().collect();
        let (help, code) = cli(&[&words[..], &["--help"]].concat());
        assert_eq!(code, 0, "{invocation}");
        let name = words.join(" ");
        for (option, input) in FILE_OPTIONS {
            let shown = help.lines().any(|line| {
                let line = line.trim_start();
                line.strip_prefix(option)
                    .is_some_and(|rest| rest.starts_with([' ', '\r']) || rest.is_empty())
            });
            let other = OTHER_FILES
                .iter()
                .find(|(command, flag, _)| *command == name && *flag == option);
            let input = other.map_or(input, |(_, _, input)| input);
            let inputs = command["inputs"].as_array().unwrap();
            if shown && !input.is_empty() && !inputs.iter().any(|id| id == input) {
                missing.push(format!("{name} {option}: {input}"));
            }
        }
    }
    assert!(missing.is_empty(), "not in capabilities: {missing:#?}");
}

/// `kumosql_x::module` names a module of a workspace crate (or `kumosql_x` alone, a crate).
fn assert_module_exists(path: &str) {
    let mut parts = path.split("::");
    let krate = parts.next().unwrap().replace('_', "-");
    let dir = workspace().join("crates").join(&krate);
    assert!(dir.is_dir(), "{path}: no crate {krate}");
    if let Some(module) = parts.next() {
        let src = dir.join("src");
        let found = src.join(format!("{module}.rs")).is_file() || src.join(module).is_dir();
        let lib = std::fs::read_to_string(src.join("lib.rs")).unwrap_or_default();
        assert!(
            found
                || lib.contains(&format!("mod {module}"))
                || lib.contains(&format!("::{module};")),
            "{path}: no module {module}"
        );
    }
}

fn public_modules(krate: &str) -> BTreeSet<String> {
    let lib = workspace().join("crates").join(krate).join("src/lib.rs");
    let name = krate.replace('-', "_");
    std::fs::read_to_string(lib)
        .unwrap()
        .lines()
        .filter_map(|line| {
            let module = line
                .trim_end()
                .strip_prefix("pub mod ")?
                .strip_suffix(';')?;
            Some(format!("{name}::{module}"))
        })
        .collect()
}

#[test]
fn every_public_analysis_module_has_a_command_or_an_exception() {
    let markdown = command_map();
    let document = binary_capabilities();
    let known: BTreeSet<String> = commands_of(&document)
        .iter()
        .map(|c| c["name"].as_str().unwrap().to_string())
        .collect();

    let rows = table(&markdown, "## Library modules and their commands");
    let mut registered: BTreeSet<String> = BTreeSet::new();
    for row in &rows {
        assert_eq!(row.len(), 3, "{row:?}");
        let (module, commands, exception) = (&row[0], &row[1], &row[2]);
        assert!(
            registered.insert(module.clone()),
            "{module} is listed twice"
        );
        let named: Vec<&str> = commands
            .split(',')
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .collect();
        match (named.is_empty(), exception.is_empty()) {
            (true, true) => panic!("{module} has no command and no documented exception"),
            (false, false) => panic!("{module} has both a command and an exception"),
            _ => {}
        }
        for command in named {
            assert!(
                known.contains(command),
                "{module}: unknown command {command}"
            );
        }
        assert_module_exists(module);
    }

    let mut actual = BTreeSet::new();
    for krate in SCANNED {
        actual.extend(public_modules(krate));
    }
    let missing: Vec<&String> = actual.difference(&registered).collect();
    assert!(
        missing.is_empty(),
        "public modules with no command and no documented exception; add a command, or a row \
         with a reason to docs/command-map.md: {missing:?}"
    );
    let stale: Vec<&String> = registered.difference(&actual).collect();
    assert!(
        stale.is_empty(),
        "rows for modules that do not exist: {stale:?}"
    );
}

#[test]
fn every_crate_is_scanned_or_explained() {
    let markdown = command_map();
    let rows = table(&markdown, "## Crates");
    let mut listed = BTreeMap::new();
    for row in &rows {
        assert_eq!(row.len(), 3, "{row:?}");
        assert!(
            listed.insert(row[0].clone(), row.clone()).is_none(),
            "{} twice",
            row[0]
        );
        if row[1] == "no" {
            assert!(!row[2].is_empty(), "{} has no reason", row[0]);
        } else {
            assert_eq!(row[1], "yes", "{}", row[0]);
        }
    }
    let on_disk: BTreeSet<String> = std::fs::read_dir(workspace().join("crates"))
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().join("Cargo.toml").is_file())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    let names: BTreeSet<String> = listed.keys().cloned().collect();
    assert_eq!(
        names, on_disk,
        "docs/command-map.md and crates/ list different crates"
    );
    let scanned: BTreeSet<String> = listed
        .values()
        .filter(|r| r[1] == "yes")
        .map(|r| r[0].clone())
        .collect();
    let expected: BTreeSet<String> = SCANNED.iter().map(|s| s.to_string()).collect();
    assert_eq!(scanned, expected);
}

#[test]
fn repeated_work_runs_and_matches_its_schema() {
    let project = workspace().join("crates/kumosql-cli/tests/fixtures/parity_analysis/project");
    let project = project.to_string_lossy().into_owned();
    let args = [
        "repeated-work",
        &project,
        "--min-nodes",
        "1",
        "--min-readers",
        "2",
    ];
    let (first, code) = cli(&args);
    assert_eq!(code, 0, "{first}");
    let (second, _) = cli(&args);
    assert_eq!(first, second, "output is deterministic");

    let document: Value = serde_json::from_str(&first).unwrap();
    assert_eq!(document["schema"], "kumosql/repeated-work/v1");
    let schema: Value = serde_json::from_str(Command::RepeatedWork.json_schema()).unwrap();
    jsonschema::meta::validate(&schema).unwrap();
    let errors: Vec<String> = jsonschema::validator_for(&schema)
        .unwrap()
        .iter_errors(&document)
        .map(|e| e.to_string())
        .collect();
    assert!(errors.is_empty(), "{errors:?}");
    assert!(
        !document["opportunities"].as_array().unwrap().is_empty(),
        "the fixture reads one table from several models: {first}"
    );
    assert!(!first.contains(&project), "no absolute paths");

    let direct = run(
        &Request::RepeatedWork {
            jobs: None,
            project_dir: PathBuf::from(&project),
            compiled: None,
            min_nodes: 1,
            similarity: kumosql_cli::FloatArg::from_f64(0.7).unwrap(),
            min_readers: 2,
            schema: None,
        },
        false,
    );
    assert_eq!(direct.stdout, first, "the binary and kumosql_api agree");
}

#[test]
fn repeated_work_refuses_bad_arguments_with_an_error_document() {
    let project = workspace().join("crates/kumosql-cli/tests/fixtures/parity_analysis/project");
    let project = project.to_string_lossy().into_owned();
    for bad in [
        vec!["--min-nodes", "0"],
        vec!["--min-readers", "1"],
        vec!["--similarity", "1.5"],
    ] {
        let mut args = vec!["repeated-work", project.as_str()];
        args.extend(bad.iter().copied());
        let (stdout, code) = cli(&args);
        assert_eq!(code, 2, "{bad:?}: {stdout}");
        let document: Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(document["schema"], "kumosql/error/v1");
    }
    let (stdout, code) = cli(&["repeated-work", "no/such/folder"]);
    assert_eq!(code, 2);
    assert!(stdout.contains("kumosql/error/v1"));
}
