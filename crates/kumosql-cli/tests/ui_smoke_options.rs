//! End-to-end tests of the `ui` options `--diagnose-repo`, `--lookup` and `--no-redact`, and of the
//! `smoke` options `--no-browser`, `--browser`, `--browser-path`, `--page-timeout` and `--allow-ssh`,
//! through the real `kumosql` binary, in both the `--flag value` and `--flag=value` forms.
//!
//! Everything is local: repositories are folders, and the browser tests drive a browser already
//! installed on this computer (skipped with a note when there is none).

mod common;

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, Instant};

use common::Env;
use kumosql_ui::client::Client;
use serde_json::Value;

const BRANCH: &str = "release-acme-9";

fn have_git() -> bool {
    std::process::Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

/// The Dataform fixture as a local git repository on a branch with a recognisable name.
fn repository(env: &Env) -> PathBuf {
    use kumosql_pipeline::git_repo::git;
    let repo = env.project("finance-dataform");
    let git = |args: &[&str]| git(args, Some(&repo), None).unwrap();
    git(&["init", "-qb", BRANCH]);
    git(&["add", "."]);
    git(&[
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.invalid",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "-qm",
        "fixture",
    ]);
    repo
}

// ---------------------------------------------------------------------------------- --diagnose-repo / --lookup

#[test]
fn diagnose_repo_prints_a_redacted_report_and_lookup_reads_the_private_map() {
    if !have_git() {
        eprintln!("skipped: git is not on PATH");
        return;
    }
    let env = Env::new();
    let repo = repository(&env);
    let repo_text = repo.to_str().unwrap();
    let run = env.run(&["ui", "--diagnose-repo", repo_text, "--branch", BRANCH]);
    run.expect(0);
    // one trace of git; no server was started (the command returned), nothing else printed
    assert!(
        run.stdout.contains("git calls, in order:"),
        "{}",
        run.stdout
    );
    assert!(run.stdout.contains("Result: OK: loaded"), "{}", run.stdout);
    assert!(
        run.stdout.contains("Remote: repo#1   Branch: branch#1"),
        "{}",
        run.stdout
    );
    let lowered = run.stdout.to_lowercase();
    assert!(
        !lowered.contains("finance-dataform") && !lowered.contains("acme"),
        "{}",
        run.stdout
    );
    assert!(
        !lowered.contains(&repo_text.to_lowercase()),
        "{}",
        run.stdout
    );
    assert!(
        env.home.join("redaction-map.json").is_file(),
        "the private map is saved in the data folder"
    );

    // --lookup finds the real names, in either spelling of the option
    let found = env.run(&["ui", "--lookup", "branch#1"]);
    found.expect(0);
    assert!(
        found.stdout.contains(&format!("branch#1  =  {BRANCH}")),
        "{}",
        found.stdout
    );
    let found = env.run(&["ui", "--lookup=repo#1"]);
    found.expect(0);
    assert!(
        found.stdout.to_lowercase().contains("finance-dataform"),
        "{}",
        found.stdout
    );
    // a placeholder nobody saved: exit 1 and a sentence, as the Python command does
    let missing = env.run(&["ui", "--lookup", "model#999"]);
    missing.expect(1);
    assert!(
        missing.stdout.starts_with("No saved name for model#999"),
        "{}",
        missing.stdout
    );
}

#[test]
fn diagnose_repo_takes_its_branch_in_both_forms_and_ignores_refresh_like_python() {
    if !have_git() {
        eprintln!("skipped: git is not on PATH");
        return;
    }
    let env = Env::new();
    let repo = repository(&env);
    let url = format!("--diagnose-repo={}", repo.to_str().unwrap());
    let run = env.run(&["ui", &url, &format!("--branch={BRANCH}"), "--refresh"]);
    run.expect(0);
    assert!(run.stdout.contains("Result: OK: loaded"), "{}", run.stdout);
    // a branch that does not exist is part of the report (exit 0 as in Python), not a crash
    let run = env.run(&["ui", &url, "--branch", "no-such-branch"]);
    run.expect(0);
    assert!(run.stdout.contains("Result: FAILED ["), "{}", run.stdout);
    assert!(!run.stdout.contains("no-such-branch"), "{}", run.stdout);
}

#[test]
fn diagnose_repo_refuses_a_credential_in_the_url_without_printing_or_saving_it() {
    let env = Env::new();
    let run = env.run(&[
        "ui",
        "--diagnose-repo",
        "https://user:FAKE_SECRET@example.invalid/acme/finance.git",
    ]);
    run.expect(0);
    assert!(
        run.stdout.contains("FAILED [KS-REMOTE-REFUSED]"),
        "{}",
        run.stdout
    );
    assert!(
        !run.stdout.contains("FAKE_SECRET") && !run.stdout.contains("acme"),
        "{}",
        run.stdout
    );
    let map = std::fs::read_to_string(env.home.join("redaction-map.json")).unwrap_or_default();
    assert!(!map.contains("FAKE_SECRET"), "{map}");

    let run = env.run(&[
        "ui",
        "--diagnose-repo",
        "https://example.invalid/finance.git?custom_parameter=FAKE_SECRET",
    ]);
    run.expect(0);
    assert!(
        run.stdout.contains("FAILED [KS-REMOTE-REFUSED]"),
        "{}",
        run.stdout
    );
    assert!(!run.stdout.contains("FAKE_SECRET"), "{}", run.stdout);
    let map = std::fs::read_to_string(env.home.join("redaction-map.json")).unwrap_or_default();
    assert!(!map.contains("FAKE_SECRET"), "{map}");
}

#[test]
fn branch_and_refresh_still_need_git_or_diagnose_repo() {
    let env = Env::new();
    env.run(&["ui", "--branch", "main"]).expect(2);
    env.run(&["ui", "--refresh"]).expect(2);
    env.run(&["ui", "--no-redact", "--branch", "main"])
        .expect(2);
}

// ---------------------------------------------------------------------------------- --no-redact

/// Start `kumosql ui --git REPO` on a free port, ask the server for its diagnostics report, stop it,
/// and return what `ui.log` and the report held.
fn ui_log_and_report(
    env: &Env,
    repo: &str,
    extra: &[&str],
    variable: Option<(&str, &str)>,
) -> (String, String) {
    let home = env.path("ui-home");
    let mut args = vec![
        "ui",
        "--git",
        repo,
        "--branch",
        BRANCH,
        "--port",
        "0",
        "--print-port",
        "--no-browser",
        "--offline",
        "--exit-on-stdin-close",
        "--home",
        home.to_str().unwrap(),
    ];
    args.extend_from_slice(extra);
    let mut command = env.command(&args);
    command.env_remove("KUMOSQL_NO_REDACT");
    if let Some((name, value)) = variable {
        command.env(name, value);
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn kumosql ui");
    let mut first = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut first)
        .unwrap();
    let port: u16 = first
        .trim()
        .strip_prefix("PORT ")
        .unwrap_or_else(|| panic!("first line is not PORT <n>: {first:?}"))
        .parse()
        .unwrap();
    let mut client = Client::new(port).with_timeout(Duration::from_secs(60));
    client.bootstrap().expect("the page hands out the token");
    let report = client.get("/api/diagnostics").expect("diagnostics").json();
    drop(child.stdin.take());
    let started = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if started.elapsed() > Duration::from_secs(30) {
            let _ = child.kill();
            panic!("the UI did not stop after its stdin closed");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let log = std::fs::read_to_string(home.join("ui.log")).unwrap_or_default();
    (log, report["text"].as_str().unwrap_or("").to_string())
}

#[test]
fn the_ui_log_holds_placeholders_by_default_and_real_names_only_with_no_redact() {
    if !have_git() {
        eprintln!("skipped: git is not on PATH");
        return;
    }
    let env = Env::new();
    let repo = repository(&env);
    let repo_text = repo.to_str().unwrap().to_string();

    let (log, report) = ui_log_and_report(&env, &repo_text, &[], None);
    assert!(log.contains("repo load: repo#1 branch branch#1"), "{log}");
    assert!(
        !log.contains(BRANCH) && !log.to_lowercase().contains("finance-dataform"),
        "{log}"
    );
    assert!(
        !report.contains(BRANCH) && !report.to_lowercase().contains("finance-dataform"),
        "{report}"
    );
    assert!(env.path("ui-home/redaction-map.json").is_file());
    std::fs::remove_dir_all(env.path("ui-home")).unwrap();

    for (extra, variable) in [
        (vec!["--no-redact"], None),
        (vec![], Some(("KUMOSQL_NO_REDACT", "1"))),
    ] {
        let (log, report) = ui_log_and_report(&env, &repo_text, &extra, variable);
        assert!(log.contains(BRANCH), "{extra:?} {variable:?}: {log}");
        assert!(log.to_lowercase().contains("finance-dataform"), "{log}");
        // the report meant for sharing never carries those names, nor the log that does
        assert!(
            !report.contains(BRANCH) && !report.to_lowercase().contains("finance-dataform"),
            "{report}"
        );
        assert!(report.contains("--no-redact"), "{report}");
        std::fs::remove_dir_all(env.path("ui-home")).unwrap();
    }
}

// ---------------------------------------------------------------------------------- smoke

fn smoke_report(env: &Env, work: &str) -> Value {
    serde_json::from_str(&env.read(&format!("{work}/smoke-report.json"))).unwrap()
}

fn step_names(report: &Value) -> Vec<String> {
    report["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["step"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn smoke_rejects_bad_browser_and_timeout_values() {
    let env = Env::new();
    env.run(&["smoke", "--browser", "firefox"]).expect(2);
    env.run(&["smoke", "--page-timeout", "0"]).expect(2);
    env.run(&["smoke", "--page-timeout=-3"]).expect(2);
    env.run(&["smoke", "--page-timeout", "soon"]).expect(2);
    env.run(&["smoke", "--page-timeout", "NaN"]).expect(2);
}

#[test]
fn smoke_stays_offline_without_a_browser_by_default_and_with_no_browser() {
    let env = Env::new();
    // every option is accepted together, in both forms; --no-browser wins over the others
    let run = env.run(&[
        "smoke",
        "--no-browser",
        "--browser=chrome",
        "--browser-path",
        "no-such-browser",
        "--page-timeout=5",
        "--allow-ssh",
        "--work-dir",
        "offline",
        "--no-second-start",
        "--quiet",
    ]);
    run.expect(0);
    let names = step_names(&smoke_report(&env, "offline"));
    assert!(
        !names
            .iter()
            .any(|n| n.starts_with("page ") || n == "browser available"),
        "{names:?}"
    );
    // with nothing asked for, no browser is looked for either
    let plain = env.run(&[
        "smoke",
        "--work-dir",
        "plain",
        "--no-second-start",
        "--quiet",
    ]);
    plain.expect(0);
    assert!(!step_names(&smoke_report(&env, "plain")).contains(&"browser available".to_string()));
}

#[test]
fn smoke_fails_when_a_browser_that_was_asked_for_is_missing() {
    let env = Env::new();
    let run = env.run(&[
        "smoke",
        "--browser-path",
        "no-such-browser.exe",
        "--work-dir",
        "missing",
        "--no-second-start",
        "--quiet",
    ]);
    run.expect(3);
    assert!(
        run.stderr.contains("failed: browser available"),
        "{}",
        run.stderr
    );
    let report = smoke_report(&env, "missing");
    let step = report["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["step"] == "browser available")
        .unwrap();
    assert_eq!(step["ok"], false);
    assert!(
        step["detail"].as_str().unwrap().contains("no browser at"),
        "{step}"
    );

    // the environment variable asks for a browser too, and --no-browser overrides it
    let mut command = env.command(&[
        "smoke",
        "--work-dir",
        "from-env",
        "--no-second-start",
        "--quiet",
    ]);
    command.env("KUMOSQL_SMOKE_BROWSER_PATH", "no-such-browser.exe");
    let output = command.stdin(Stdio::null()).output().unwrap();
    assert_eq!(output.status.code(), Some(3));
    let mut command = env.command(&[
        "smoke",
        "--no-browser",
        "--work-dir",
        "from-env-off",
        "--no-second-start",
        "--quiet",
    ]);
    command.env("KUMOSQL_SMOKE_BROWSER_PATH", "no-such-browser.exe");
    let output = command.stdin(Stdio::null()).output().unwrap();
    assert_eq!(output.status.code(), Some(0));
}

#[test]
fn smoke_blocks_ssh_for_a_repository_unless_allowed() {
    if !have_git() {
        eprintln!("skipped: git is not on PATH");
        return;
    }
    let env = Env::new();
    let repo = repository(&env);
    let repo_text = repo.to_str().unwrap();
    let blocked = env.run(&[
        "smoke",
        "--repo",
        repo_text,
        "--branch",
        BRANCH,
        "--work-dir",
        "blocked",
        "--no-second-start",
        "--quiet",
    ]);
    blocked.expect(0);
    let report = smoke_report(&env, "blocked");
    let step = report["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["step"] == "SSH is blocked for the test")
        .expect("the block is checked");
    assert_eq!(step["ok"], true, "{step}");
    let allowed = env.run(&[
        "smoke",
        "--repo",
        repo_text,
        "--branch",
        BRANCH,
        "--allow-ssh",
        "--work-dir",
        "allowed",
        "--no-second-start",
        "--quiet",
    ]);
    allowed.expect(0);
    assert!(!step_names(&smoke_report(&env, "allowed"))
        .contains(&"SSH is blocked for the test".to_string()));
}

#[test]
fn smoke_drives_a_real_browser_when_enabled() {
    if std::env::var("KUMOSQL_TEST_BROWSER").as_deref() != Ok("1") {
        return;
    }
    let (path, name) = kumosql_ui::browser::find_browser(&kumosql_ui::BrowserMode::Auto)
        .expect("KUMOSQL_TEST_BROWSER=1 needs Chromium");
    let env = Env::new();
    // by name, and by path in the `=` form
    for args in [
        vec!["smoke".to_string(), "--browser".into(), "auto".into()],
        vec![
            "smoke".to_string(),
            format!("--browser-path={}", path.display()),
        ],
    ] {
        let work = format!("browser-{}", args.len());
        let mut full: Vec<&str> = args.iter().map(String::as_str).collect();
        full.extend([
            "--work-dir",
            &work,
            "--no-second-start",
            "--quiet",
            "--page-timeout",
            "60",
        ]);
        let run = env.run(&full);
        let report = smoke_report(&env, &work);
        assert_eq!(run.code, 0, "{}\n{report}", run.stderr);
        let names = step_names(&report);
        assert!(
            names.contains(&"browser available".to_string()),
            "{name}: {names:?}"
        );
        assert!(
            names.contains(&"page Settings sections".to_string()),
            "{names:?}"
        );
        assert!(env.path(&format!("{work}/screens/workspace.png")).is_file());
    }
}
