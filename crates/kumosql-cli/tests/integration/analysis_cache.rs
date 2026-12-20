//! `--cache`, `--cache-dir`, `--no-cache`, the `cache` key and `kumosql cache clear` on a small
//! Dataform project: a warm run reports hits and prints the same document, a change re-analyses
//! only what it affects, `--no-cache` writes nothing, and `cache clear` empties only the cache.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as Process;

use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let dir =
            std::env::temp_dir().join(format!("kumosql-cli-cache-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.0.join(rel)
    }

    fn text(&self, rel: &str) -> String {
        self.path(rel).to_string_lossy().into_owned()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write_project(root: &Path, raw: &str) {
    fs::create_dir_all(root.join("definitions")).unwrap();
    fs::write(
        root.join("workflow_settings.yaml"),
        "defaultProject: p\ndefaultDataset: d\n",
    )
    .unwrap();
    for (name, body) in [
        ("raw_orders", raw),
        (
            "stg_orders",
            "select order_id, region, amount from ${ref(\"raw_orders\")}",
        ),
        (
            "orders_by_region",
            "select region, sum(amount) as total from ${ref(\"stg_orders\")} group by region",
        ),
        ("unrelated", "select 1 as k"),
    ] {
        fs::write(
            root.join(format!("definitions/{name}.sqlx")),
            format!("config {{ type: \"table\" }}\n{body}"),
        )
        .unwrap();
    }
}

const RAW: &str = "select 1 as order_id, 'north' as region, 10 as amount";

struct Run {
    stdout: String,
    stderr: String,
    code: Option<i32>,
}

fn kumosql(args: &[&str], envs: &[(&str, &str)]) -> Run {
    let mut command = Process::new(BIN);
    command.args(args);
    // a run never reads or writes the real per-user folders
    command.env_remove("KUMOSQL_CACHE_DIR");
    for (key, value) in envs {
        command.env(key, value);
    }
    let out = command.output().unwrap();
    Run {
        stdout: String::from_utf8(out.stdout).unwrap(),
        stderr: String::from_utf8(out.stderr).unwrap(),
        code: out.status.code(),
    }
}

fn cached(project: &str, cache: &str) -> Run {
    kumosql(
        &["--no-config", "--cache-dir", cache, "transforms", project],
        &[],
    )
}

fn uncached(project: &str) -> Run {
    kumosql(&["--no-config", "--no-cache", "transforms", project], &[])
}

/// The numbers of the stderr line, `(parse hits, parse misses, lineage hits, lineage misses)`.
fn counts(stderr: &str) -> (u64, u64, u64, u64) {
    let line = stderr
        .lines()
        .find(|l| l.starts_with("analysis cache: "))
        .unwrap_or_else(|| panic!("no cache line in {stderr:?}"));
    let words: Vec<&str> = line
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let number = |label: &str, kind: &str| -> u64 {
        let at = words.iter().position(|w| *w == label).unwrap();
        words[at + 1..]
            .iter()
            .zip(&words[at + 2..])
            .find(|(_, word)| word.starts_with(kind))
            .map(|(n, _)| n.parse().unwrap())
            .unwrap_or_else(|| panic!("{label} {kind} in {line}"))
    };
    (
        number("parse", "hit"),
        number("parse", "miss"),
        number("lineage", "hit"),
        number("lineage", "miss"),
    )
}

fn entry_files(dir: &Path) -> usize {
    fn walk(dir: &Path, found: &mut usize) {
        let Ok(read) = fs::read_dir(dir) else { return };
        for entry in read.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, found);
            } else if path.extension().is_some_and(|e| e == "json")
                && path
                    .file_name()
                    .is_some_and(|n| n != "kumosql-analysis-cache.json")
            {
                *found += 1;
            }
        }
    }
    let mut found = 0;
    walk(dir, &mut found);
    found
}

#[test]
fn a_second_run_hits_and_prints_the_same_document() {
    let scratch = Scratch::new("warm");
    write_project(&scratch.path("project"), RAW);
    let project = scratch.text("project");
    let cache = scratch.text("cache");

    let plain = uncached(&project);
    assert_eq!(plain.code, Some(0), "{}", plain.stderr);
    assert!(
        !plain.stderr.contains("analysis cache"),
        "no cache, no cache line: {}",
        plain.stderr
    );

    let cold = cached(&project, &cache);
    assert_eq!(cold.code, Some(0), "{}", cold.stderr);
    assert_eq!(cold.stdout, plain.stdout, "cold run differs from no cache");
    let (parse_hits, parse_misses, lineage_hits, lineage_misses) = counts(&cold.stderr);
    assert_eq!((parse_hits, lineage_hits), (0, 0));
    assert!(parse_misses >= 4 && lineage_misses >= 4, "{}", cold.stderr);

    let warm = cached(&project, &cache);
    assert_eq!(warm.stdout, plain.stdout, "warm run differs from no cache");
    assert_eq!(
        counts(&warm.stderr),
        (parse_misses, 0, lineage_misses, 0),
        "{}",
        warm.stderr
    );
}

#[test]
fn a_changed_file_is_the_only_miss_unless_columns_change() {
    let scratch = Scratch::new("change");
    write_project(&scratch.path("project"), RAW);
    let project = scratch.text("project");
    let cache = scratch.text("cache");
    cached(&project, &cache);

    // one more column in the first model: it and the model reading its columns are traced again
    let changed = format!("{RAW}, 'web' as channel");
    fs::write(
        scratch.path("project/definitions/raw_orders.sqlx"),
        format!("config {{ type: \"table\" }}\n{changed}"),
    )
    .unwrap();
    let run = cached(&project, &cache);
    assert_eq!(run.stdout, uncached(&project).stdout);
    let (parse_hits, parse_misses, lineage_hits, lineage_misses) = counts(&run.stderr);
    assert_eq!(parse_misses, 1, "{}", run.stderr);
    assert!(parse_hits >= 3, "{}", run.stderr);
    assert_eq!(lineage_misses, 2, "{}", run.stderr);
    assert!(lineage_hits >= 2, "{}", run.stderr);
    assert!(run.stderr.contains("1 invalidated"), "{}", run.stderr);
}

#[test]
fn no_cache_writes_nothing_even_when_the_config_turns_the_cache_on() {
    let scratch = Scratch::new("off");
    write_project(&scratch.path("project"), RAW);
    fs::write(scratch.path("kumosql.yaml"), "cache: true\n").unwrap();
    let project = scratch.text("project");
    let config = scratch.text("kumosql.yaml");
    let home = scratch.text("home");
    let envs = [("KUMOSQL_CACHE_DIR", home.as_str())];

    let off = kumosql(
        &["--config", &config, "--no-cache", "transforms", &project],
        &envs,
    );
    assert_eq!(off.code, Some(0), "{}", off.stderr);
    assert!(!off.stderr.contains("analysis cache"), "{}", off.stderr);
    assert!(
        !scratch.path("home").exists(),
        "--no-cache must not create the cache folder"
    );

    // the key alone turns it on, in the folder KUMOSQL_CACHE_DIR names
    let on = kumosql(&["--config", &config, "transforms", &project], &envs);
    assert_eq!(on.code, Some(0), "{}", on.stderr);
    assert!(entry_files(&scratch.path("home")) > 0);
    // the document differs from a run without the cache only by the `config` reference
    let plain = kumosql(&["--no-config", "transforms", &project], &envs);
    assert!(!plain.stderr.contains("analysis cache"), "off by default");
    let mut doc: Value = serde_json::from_str(&on.stdout).unwrap();
    doc.as_object_mut().unwrap().remove("config");
    let base: Value = serde_json::from_str(&plain.stdout).unwrap();
    assert_eq!(doc, base);
}

#[test]
fn a_cache_folder_inside_the_project_is_refused() {
    let scratch = Scratch::new("inside");
    write_project(&scratch.path("project"), RAW);
    let project = scratch.text("project");
    let inside = scratch.text("project/.cache");
    let run = cached(&project, &inside);
    assert_eq!(run.code, Some(2), "{}", run.stdout);
    assert!(run.stdout.contains("outside"), "{}", run.stdout);
    assert!(!scratch.path("project/.cache").exists());
}

#[test]
fn cache_and_no_cache_cannot_be_combined() {
    let run = kumosql(&["--cache", "--no-cache", "capabilities"], &[]);
    assert_eq!(run.code, Some(2), "{}", run.stdout);
}

#[test]
fn cache_clear_empties_the_cache_and_nothing_else() {
    let scratch = Scratch::new("clear");
    write_project(&scratch.path("project"), RAW);
    let project = scratch.text("project");
    let cache = scratch.text("cache");
    cached(&project, &cache);
    let written = entry_files(&scratch.path("cache"));
    assert!(written >= 8, "{written}");
    fs::write(scratch.path("cache/notes.txt"), "mine").unwrap();
    fs::write(scratch.path("outside.txt"), "mine").unwrap();

    let cleared = kumosql(
        &["--no-config", "--cache-dir", &cache, "cache", "clear"],
        &[],
    );
    assert_eq!(cleared.code, Some(0), "{}", cleared.stdout);
    let doc: Value = serde_json::from_str(&cleared.stdout).unwrap();
    assert_eq!(doc["schema"], "kumosql/cache-clear/v1");
    assert_eq!(doc["existed"], true);
    assert_eq!(doc["entries_removed"], written);
    assert!(doc["bytes_removed"].as_u64().unwrap() > 0);
    assert_eq!(entry_files(&scratch.path("cache")), 0);
    assert_eq!(
        fs::read_to_string(scratch.path("cache/notes.txt")).unwrap(),
        "mine"
    );
    assert_eq!(
        fs::read_to_string(scratch.path("outside.txt")).unwrap(),
        "mine"
    );
    assert!(scratch.path("project/definitions").exists());

    // a folder that is gone is not an error
    let again = kumosql(
        &[
            "--no-config",
            "--cache-dir",
            &scratch.text("never-made"),
            "cache",
            "clear",
        ],
        &[],
    );
    assert_eq!(again.code, Some(0));
    let doc: Value = serde_json::from_str(&again.stdout).unwrap();
    assert_eq!(doc["existed"], false);
    assert_eq!(doc["entries_removed"], 0);
}

#[test]
fn cache_clear_refuses_a_folder_that_is_not_a_cache() {
    let scratch = Scratch::new("refuse");
    fs::write(scratch.path("report.json"), "{}").unwrap();
    let run = kumosql(
        &[
            "--no-config",
            "--cache-dir",
            &scratch.text(""),
            "cache",
            "clear",
        ],
        &[],
    );
    assert_eq!(run.code, Some(2), "{}", run.stdout);
    assert!(scratch.path("report.json").exists());
}

#[test]
fn cache_clear_is_listed_by_capabilities() {
    let run = kumosql(&["capabilities"], &[]);
    let doc: Value = serde_json::from_str(&run.stdout).unwrap();
    let names: Vec<&str> = doc["commands"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"cache-clear"), "{names:?}");
    let schema = kumosql(&["schema", "cache-clear"], &[]);
    assert_eq!(schema.code, Some(0));
}
