//! The agent floor of the Python reference (`tools/agent_floor.py`, `benchmarks/results/agent-floor.json`) on the
//! largest public Dataform project in its fixtures: a Google Cloud Logging sample, 107 `.sqlx` files (106
//! models), vendored in `tests/fixtures/dataform-logs`.
//!
//! Standard analyst questions ("what is this table", "where does this column come from", "what breaks if I drop
//! it", "does one like it exist") are asked of the agent-facing server in process, each as the calls an agent makes
//! to answer it. Every answer must fit the server's default bound (2,000 bytes), every task must take at most three
//! calls, every call must answer within the latency bound after the one-time load, and no tool may answer with an
//! error. The tables and columns the questions are about are picked by fixed rules from the project, so the same
//! questions are asked every run. Nothing reaches the network, and nothing is written inside the project.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use kumosql_mcp::index::{Options, Source};
use kumosql_mcp::{Project, Settings};
use serde_json::{json, Value};

const ANSWER_BOUND: usize = 2000;
const MAX_CALLS: usize = 3;
/// One call after the load, the reference's bound: a regression guard, not a benchmark of the machine (a debug build
/// answers each of these in about a tenth of it).
fn latency_bound() -> Duration {
    Duration::from_millis(1000)
}

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/dataform-logs")
}

fn load(profiles: &Path) -> (Project, Duration) {
    let started = Instant::now();
    let options = Options {
        source: Some(Source::Folder(fixture())),
        source_schema: None,
        column_attributes: None,
        cache_dir: None,
        no_cache: true,
        refresh_interval: Duration::ZERO,
        warm_wait: Duration::ZERO,
        ..Options::default()
    };
    let pipeline = kumosql_mcp::index::load(&options, &[]).expect("the project loads");
    let settings = Settings {
        root: Some(fixture()),
        profiles_dir: profiles.to_path_buf(),
        assume_grain: Vec::new(),
        schema_snapshot: None,
        docs: Vec::new(),
        malloy: Vec::new(),
        warehouse: None,
        duckdb_cli: None,
    };
    let project = Project::new(pipeline, Arc::new(settings));
    // Mirror Session's warm-up in index.rs. Report load time separately from each tool call.
    let _ = project.records();
    let _ = project.profiles();
    let _ = project.roles();
    let _ = project.column_types();
    let _ = project.expression_index();
    let _ = kumosql_mcp::tools::compare::project_facts(&project);
    (project, started.elapsed())
}

#[derive(Debug, Clone)]
struct Call {
    tool: String,
    bytes: usize,
    elapsed: Duration,
    error: bool,
}

/// Calls the server's tools in process and records each call.
struct Asker<'p> {
    project: &'p Project,
    calls: Vec<Call>,
}

impl<'p> Asker<'p> {
    fn new(project: &'p Project) -> Self {
        Asker {
            project,
            calls: Vec::new(),
        }
    }

    fn ask(&mut self, tool: &str, args: Value) -> Value {
        let tools = kumosql_mcp::tools::all();
        let t = tools
            .iter()
            .find(|t| t.name == tool)
            .unwrap_or_else(|| panic!("no tool {tool}"));
        let started = Instant::now();
        let (body, failed) = kumosql_mcp::registry::call(t, self.project, Some(&args));
        let text = body.dump();
        self.calls.push(Call {
            tool: tool.to_string(),
            bytes: text.len(),
            elapsed: started.elapsed(),
            error: failed,
        });
        serde_json::from_str(&text).unwrap()
    }
}

fn count(card: &Value, field: &str) -> i64 {
    card["counts"][field].as_i64().unwrap_or(0)
}

fn column_names(card: &Value) -> Vec<String> {
    card["columns"]
        .as_array()
        .map(|c| {
            c.iter()
                .filter_map(Value::as_str)
                .map(|l| l.split(" = ").next().unwrap_or(l).to_string())
                .collect()
        })
        .unwrap_or_default()
}

/// The tables and columns the questions are about, by the reference's fixed rules.
struct Chosen {
    most_read: String,
    mid_read: String,
    leaf: String,
    incremental: String,
    widest: String,
    nested: String,
    reads_most: String,
    most_read_column: String,
    mid_read_column: String,
    leaf_column: String,
    widest_column: String,
    nested_column: String,
    incremental_column: String,
    link_columns: Vec<String>,
    copied_expression: String,
    draft: String,
    typed_draft: String,
}

fn choose(project: &Project) -> Chosen {
    let mut asker = Asker::new(project);
    let mut cards: BTreeMap<String, Value> = BTreeMap::new();
    let keys: BTreeSet<String> = project.pipeline.models.keys().cloned().collect();
    for key in &keys {
        cards.insert(
            key.clone(),
            asker.ask("describe_table", json!({"table": key})),
        );
    }
    let names: Vec<String> = cards.keys().cloned().collect();
    // the name with the largest count (ties: the largest name), as the reference's max(key=(count, name))
    let top_by = |field: &str, among: &[String]| -> Option<String> {
        among
            .iter()
            .max_by_key(|k| (count(&cards[k.as_str()], field), k.to_string()))
            .cloned()
    };
    let most_read = top_by("read_by", &names).unwrap();
    let top = count(&cards[&most_read], "read_by");
    let middle: Vec<String> = names
        .iter()
        .filter(|k| {
            let n = count(&cards[k.as_str()], "read_by");
            n > 0 && n < top
        })
        .cloned()
        .collect();
    let mid_read = top_by("read_by", &middle).unwrap_or_else(|| most_read.clone());
    let kind = |k: &str| cards[k]["kind"].as_str().unwrap_or("").to_string();
    let leaf = names
        .iter()
        .find(|k| {
            count(&cards[k.as_str()], "read_by") == 0
                && ["table", "view", "incremental"].contains(&kind(k).as_str())
        })
        .expect("a model nothing reads")
        .to_string();
    let incremental = names
        .iter()
        .find(|k| kind(k) == "incremental" && !column_names(&cards[k.as_str()]).is_empty())
        .map(|k| k.to_string())
        .unwrap_or_else(|| most_read.clone());
    let widest = top_by("columns", &names).unwrap();
    let nested = names
        .iter()
        .find(|k| {
            count(&cards[k.as_str()], "meaning_unknown") > 0
                && !column_names(&cards[k.as_str()]).is_empty()
        })
        .map(|k| k.to_string())
        .unwrap_or_else(|| most_read.clone());
    let reads_most = top_by("reads", &names).unwrap();
    let first = |k: &str| {
        column_names(&cards[k])
            .first()
            .cloned()
            .unwrap_or_else(|| "x".into())
    };
    let last = |k: &str| {
        column_names(&cards[k])
            .last()
            .cloned()
            .unwrap_or_else(|| "x".into())
    };
    // the first columns of the widest table: a card carries its references, so ask for a full page
    let widest_card = asker.ask(
        "describe_table",
        json!({"table": widest, "max_bytes": 20000}),
    );
    let widest_columns = column_names(&widest_card);
    // the computation that appears in the most models (then the longest text)
    let index = project.expression_index();
    let copied_expression = index
        .exact
        .values()
        .filter(|group| group[0].text.as_deref().is_some_and(|t| !t.contains("${")))
        .max_by_key(|group| {
            let models: BTreeSet<&str> = group.iter().map(|o| o.model.as_str()).collect();
            let text = group[0].text.clone().unwrap_or_default();
            (models.len(), text.len(), text)
        })
        .and_then(|group| group[0].text.clone())
        .unwrap_or_else(|| "1".into());
    let most_read_column = first(&most_read);
    Chosen {
        draft: format!("SELECT {most_read_column} FROM `{most_read}`"),
        typed_draft: format!(
            "SELECT {most_read_column} FROM `{most_read}` WHERE {most_read_column} = 1"
        ),
        mid_read_column: first(&mid_read),
        leaf_column: first(&leaf),
        widest_column: last(&widest),
        nested_column: last(&nested),
        incremental_column: first(&incremental),
        link_columns: widest_columns.iter().take(2).cloned().collect(),
        most_read_column,
        most_read,
        mid_read,
        leaf,
        incremental,
        widest,
        nested,
        reads_most,
        copied_expression,
    }
}

type Steps = Box<dyn Fn(&mut Asker)>;

fn tasks(c: &Chosen) -> Vec<(&'static str, Steps)> {
    let s = |x: &String| x.clone();
    let (most_read, mid_read, leaf, incremental, widest, nested, reads_most) = (
        s(&c.most_read),
        s(&c.mid_read),
        s(&c.leaf),
        s(&c.incremental),
        s(&c.widest),
        s(&c.nested),
        s(&c.reads_most),
    );
    let (mrc, mdc, lfc, wdc, nsc, inc) = (
        s(&c.most_read_column),
        s(&c.mid_read_column),
        s(&c.leaf_column),
        s(&c.widest_column),
        s(&c.nested_column),
        s(&c.incremental_column),
    );
    let (draft, typed_draft, copied, links) = (
        s(&c.draft),
        s(&c.typed_draft),
        s(&c.copied_expression),
        c.link_columns.clone(),
    );
    let subject = most_read.replace('_', " ");
    macro_rules! one {
        ($q:expr, $tool:expr, $args:expr) => {{
            let args = $args;
            (
                $q,
                Box::new(move |a: &mut Asker| {
                    a.ask($tool, args.clone());
                }) as Steps,
            )
        }};
    }
    vec![
        one!("What is the most-read table?", "describe_table", json!({"table": most_read})),
        one!("What is a table nothing reads?", "describe_table", json!({"table": leaf})),
        one!("What is an incremental table?", "describe_table", json!({"table": incremental})),
        one!("What is the widest table?", "describe_table", json!({"table": widest})),
        one!("What is the table that reads the most others?", "describe_table", json!({"table": reads_most})),
        one!("What does a table with unknown column meanings say about them?", "describe_table", json!({"table": nested})),
        one!("Where does a column of the most-read table come from?", "trace_column", json!({"table": most_read, "column": mrc})),
        one!("Where does a column of a middle table come from?", "trace_column", json!({"table": mid_read, "column": mdc})),
        one!("Where does the last column of the widest table come from?", "trace_column", json!({"table": widest, "column": wdc})),
        one!("Where does a column that reads a nested field come from?", "trace_column", json!({"table": nested, "column": nsc})),
        one!("Where does a column of an incremental table come from?", "trace_column", json!({"table": incremental, "column": inc})),
        one!("What breaks if I drop a column of the most-read table?", "impact", json!({"table": most_read, "column": mrc, "change": "drop_column"})),
        one!("What breaks if I rename a column of a middle table?", "impact", json!({"table": mid_read, "column": mdc, "change": "rename_column"})),
        one!("What breaks if I change how a column is computed?", "impact", json!({"table": mid_read, "column": mdc, "change": "change_expression"})),
        one!("What breaks if I drop the most-read table?", "impact", json!({"table": most_read, "change": "drop_table"})),
        one!("Is a column nothing reads used anywhere?", "impact", json!({"table": leaf, "column": lfc})),
        one!("Does a table like the most-read one already exist?", "find_existing", json!({"table": most_read})),
        one!("Does a table for this draft query already exist?", "find_existing", json!({"sql": draft})),
        one!("Is a computation that appears in several models copied, and do the copies differ?", "find_existing", json!({"expression": copied})),
        one!("Is there a table or view that carries two given columns together?", "find_tables", json!({"has_columns": links})),
        one!("Is there a table that already holds the most-read table's subject?", "find_tables", json!({"need": subject})),
        one!("Is there a table with a given column?", "find_tables", json!({"need": subject, "column": mrc})),
        one!("What is in this project?", "list_tables", json!({})),
        one!("Which tables does nothing read?", "list_tables", json!({"max_readers": 0, "kind": "view"})),
        ("Which tables read two or more other models, and which sit deepest?", Box::new(|a: &mut Asker| {
            a.ask("list_tables", json!({"min_reads": 2, "sort": "reads"}));
            a.ask("list_tables", json!({"sort": "depth", "max_bytes": 1000}));
        }) as Steps),
        one!("Does the repository itself have problems (a name declared and built, a disabled model still read)?", "project_checks", json!({})),
        one!("Can I plan a profile of a table without touching BigQuery?", "profile_table", json!({"table": most_read})),
        one!(
            "Can I plan the profile of a join of two tables (cardinality, match rates) without touching BigQuery?",
            "join_profile",
            json!({"left": most_read, "right": widest, "keys": mrc, "split_by": mrc})
        ),
        one!("Is my draft query free of certain problems before I run it?", "check_query", json!({"sql": draft})),
        one!("Is my draft's use of today's date safe from a silent UTC default?", "check_query", json!({"sql": "SELECT CURRENT_DATE() AS today"})),
        one!("Do the columns my draft compares have types that can be compared?", "check_query", json!({"sql": typed_draft})),
        one!("Is my SELECT * from a wide table free of certain problems?", "check_query", json!({"sql": format!("SELECT * FROM `{widest}`")})),
        one!("Does my draft use a word BigQuery reserves as an alias?", "check_query", json!({"sql": format!("SELECT {mrc} AS new FROM `{most_read}`")})),
        one!(
            "Is my rewrite of a draft query equivalent to the original?",
            "compare_queries",
            json!({"left": draft, "right": format!("SELECT * FROM (SELECT {}) AS t", &draft["SELECT ".len()..])})
        ),
        one!(
            "Can my messy draft be tidied, and what exactly changes?",
            "clean_query",
            json!({"sql": "WITH a AS (SELECT * FROM t WHERE 1=1 AND x > 0), unused AS (SELECT 1) SELECT (a.x), a.y FROM a WHERE (TRUE)"})
        ),
        one!("Can the most-read table's own file be tidied?", "clean_query", json!({"table": most_read})),
        one!(
            "Why don't my example rows show up in a middle table? (the conditions on the way to a column)",
            "rows_filtered",
            json!({"table": mid_read, "column": mdc})
        ),
        one!(
            "Which conditions upstream remove the rows I expect from a column of the widest table?",
            "rows_filtered",
            json!({"table": widest, "column": wdc, "predicate": format!("{wdc} IS NULL")})
        ),
        one!(
            "Is the most-read table built in the warehouse and does it match the repository? (unknown without a snapshot)",
            "deployed_status",
            json!({"table": most_read})
        ),
        {
            let leaf = leaf.clone();
            ("Can I delete a table nothing reads? (describe it, then ask what breaks)", Box::new(move |a: &mut Asker| {
                a.ask("describe_table", json!({"table": leaf}));
                a.ask("impact", json!({"table": leaf, "change": "drop_table"}));
            }) as Steps)
        },
        {
            let (mid_read, mdc) = (mid_read.clone(), mdc.clone());
            (
                "Orient me in an unfamiliar table: what is it, where does a column come from, what reads it?",
                Box::new(move |a: &mut Asker| {
                    a.ask("describe_table", json!({"table": mid_read}));
                    a.ask("trace_column", json!({"table": mid_read, "column": mdc}));
                    a.ask("impact", json!({"table": mid_read}));
                }) as Steps,
            )
        },
    ]
}

fn snapshot(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                out.insert(path.clone(), std::fs::read(&path).unwrap());
            }
        }
    }
    out
}

#[test]
fn the_big_project_is_the_pinned_one() {
    let root = fixture();
    let sqlx = snapshot(&root)
        .keys()
        .filter(|p| p.extension().is_some_and(|e| e == "sqlx"))
        .count();
    assert_eq!(sqlx, 107);
    assert!(root.join("LICENSE").is_file() && root.join("dataform.json").is_file());
}

#[test]
fn analyst_questions_on_the_big_project_stay_inside_their_bounds() {
    let before = snapshot(&fixture());
    let profiles = tempfile::tempdir().unwrap();
    let (project, load_time) = load(profiles.path());
    assert_eq!(
        project.pipeline.models.len(),
        106,
        "models of dataform-logs"
    );
    let chosen = choose(&project);
    let mut problems = Vec::new();
    let mut sizes = Vec::new();
    let mut slowest = Duration::ZERO;
    let all = tasks(&chosen);
    assert_eq!(all.len(), 41, "the reference's 41 measured questions");
    for (question, steps) in &all {
        let mut asker = Asker::new(&project);
        steps(&mut asker);
        let calls = &asker.calls;
        if calls.len() > MAX_CALLS {
            problems.push(format!(
                "{question}: {} calls, limit {MAX_CALLS}",
                calls.len()
            ));
        }
        for call in calls {
            sizes.push(call.bytes);
            slowest = slowest.max(call.elapsed);
            if call.bytes > ANSWER_BOUND {
                problems.push(format!(
                    "{question}: {} answered {} bytes, bound {ANSWER_BOUND}",
                    call.tool, call.bytes
                ));
            }
            if call.elapsed > latency_bound() {
                problems.push(format!(
                    "{question}: {} took {:?}, bound {:?}",
                    call.tool,
                    call.elapsed,
                    latency_bound()
                ));
            }
            if call.error {
                problems.push(format!("{question}: {} answered with an error", call.tool));
            }
        }
    }
    assert!(problems.is_empty(), "{problems:#?}");
    let largest = sizes.iter().copied().max().unwrap_or(0);
    println!(
        "agent floor: 41/41 within bounds, largest answer {largest} B, slowest call {slowest:?}, load {load_time:?}"
    );
    // the server reads the project and never writes into it
    assert_eq!(snapshot(&fixture()), before);
}

#[test]
fn every_default_answer_on_the_big_project_fits_the_bound() {
    let profiles = tempfile::tempdir().unwrap();
    let (project, _) = load(profiles.path());
    let mut asker = Asker::new(&project);
    let keys: Vec<String> = project.pipeline.models.keys().cloned().collect();
    let mut traces = 0;
    for (number, key) in keys.iter().enumerate() {
        asker.ask("describe_table", json!({"table": key}));
        let columns = project.columns_of(key);
        for column in &columns {
            asker.ask("trace_column", json!({"table": key, "column": column}));
            traces += 1;
        }
        asker.ask("impact", json!({"table": key}));
        if number % 6 == 0 {
            for column in columns.iter().take(2) {
                asker.ask("impact", json!({"table": key, "column": column}));
            }
        }
    }
    for key in keys.iter().take(6) {
        asker.ask("find_existing", json!({"table": key}));
    }
    assert!(traces >= 600, "{traces} trace_column calls");
    let mut largest: BTreeMap<&str, usize> = BTreeMap::new();
    for call in &asker.calls {
        assert!(!call.error, "{} answered with an error", call.tool);
        let e = largest.entry(call.tool.as_str()).or_default();
        *e = (*e).max(call.bytes);
    }
    for (tool, bytes) in &largest {
        assert!(*bytes <= ANSWER_BOUND, "{tool}: {bytes} bytes");
    }
}
