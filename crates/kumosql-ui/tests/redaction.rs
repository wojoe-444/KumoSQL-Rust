//! Names in the local log: placeholders by default (`repo#1`), real names only with `no_redact`
//! (`kumosql ui --no-redact`), credentials never, and the shareable diagnostics report always
//! without names. Also `--diagnose-repo` and `--lookup`, over a local git repository.
//!
//! Everything is local: the repository is a folder, nothing is sent anywhere. Skipped when git is
//! not on PATH.

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Once;

use kumosql_ui::diagnose::{diagnose_repo, lookup_report};
use kumosql_ui::redact::MAP_NAME;

use common::start_with;

fn have_git() -> bool {
    Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The clones of these tests go to one temporary folder, never to the user's own cache.
fn isolate_the_git_cache() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let cache = tempfile::tempdir().expect("a cache folder").keep();
        std::env::set_var("KUMOSQL_GIT_CACHE", cache);
    });
}

const BRANCH: &str = "release-acme-9";

/// A local Dataform repository on a branch with a recognisable name, in a folder with one.
fn repository() -> (tempfile::TempDir, PathBuf) {
    isolate_the_git_cache();
    let parent = tempfile::Builder::new()
        .prefix("kumosql-acme-secret-")
        .tempdir()
        .unwrap();
    let repo = parent.path().join("finance-dataform");
    std::fs::create_dir_all(repo.join("definitions")).unwrap();
    git(&repo, &["init", "-qb", BRANCH]);
    std::fs::write(
        repo.join("workflow_settings.yaml"),
        "defaultProject: acme-proj\n",
    )
    .unwrap();
    std::fs::write(
        repo.join("definitions/orders_daily.sqlx"),
        "config { type: \"table\" }\nSELECT 1 AS id\n",
    )
    .unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "fixture"]);
    (parent, repo)
}

fn log(running: &common::Running) -> String {
    std::fs::read_to_string(running.home.path().join("ui.log")).unwrap_or_default()
}

fn mentions_a_name(text: &str, repo: &Path) -> Option<&'static str> {
    let lower = text.to_lowercase();
    let path = repo.display().to_string().to_lowercase();
    if lower.contains(&path) || lower.contains(&path.replace('\\', "/")) {
        return Some("the repository folder");
    }
    ["finance-dataform", BRANCH, "kumosql-acme-secret"]
        .into_iter()
        .find(|name| lower.contains(name))
}

#[test]
fn the_log_holds_placeholders_by_default_and_the_private_map_knows_the_names() {
    if !have_git() {
        eprintln!("skipped: git is not on PATH");
        return;
    }
    let (_keep, repo) = repository();
    let running = start_with(|o| {
        o.git = Some(repo.display().to_string());
        o.branch = Some(BRANCH.to_string());
    });
    let text = log(&running);
    assert!(text.contains("repo load: repo#1 branch branch#1"), "{text}");
    assert_eq!(mentions_a_name(&text, &repo), None, "{text}");
    running.server.app().redactor.write_map();
    let map = std::fs::read_to_string(running.home.path().join(MAP_NAME)).expect("the private map");
    assert!(
        map.contains(BRANCH) && map.contains("finance-dataform"),
        "{map}"
    );
    let (answer, found) = lookup_report("branch#1", Some(running.home.path()));
    assert!(found && answer.contains(BRANCH), "{answer}");
}

#[test]
fn no_redact_logs_real_names_but_the_diagnostics_report_never_does() {
    if !have_git() {
        eprintln!("skipped: git is not on PATH");
        return;
    }
    let (_keep, repo) = repository();
    let running = start_with(|o| {
        o.git = Some(repo.display().to_string());
        o.branch = Some(BRANCH.to_string());
        o.no_redact = true;
    });
    let text = log(&running);
    assert!(
        text.contains(BRANCH),
        "the local log shows the branch: {text}"
    );
    assert!(
        text.contains("finance-dataform"),
        "the local log shows the repository: {text}"
    );
    assert!(!text.contains("repo#1"), "{text}");
    // the report meant for sharing leaves the log out, and names nothing
    let report = running.get("/api/diagnostics");
    assert_eq!(report["redacted"], true);
    let shared = report["text"].as_str().unwrap();
    assert_eq!(mentions_a_name(shared, &repo), None, "{shared}");
    assert!(shared.contains("--no-redact"), "{shared}");
    // names that were shown are not saved into a map
    running.server.app().redactor.write_map();
    assert!(!running.home.path().join(MAP_NAME).exists());
}

#[test]
fn the_diagnostics_report_scrubs_the_recent_log_even_with_redaction_on() {
    let running = start_with(|_| {});
    let app = running.server.app();
    // a line some code logged without going through a placeholder
    app.console
        .say("loading git@github.com:acme/finance.git for ana@example.com");
    let report = running.get("/api/diagnostics");
    let shared = report["text"].as_str().unwrap();
    assert!(
        !shared.contains("acme") && !shared.contains("ana@example.com"),
        "{shared}"
    );
    assert!(shared.contains("repo#"), "{shared}");
}

#[test]
fn credentials_never_reach_the_log_with_or_without_redaction() {
    for no_redact in [false, true] {
        let running = start_with(|o| o.no_redact = no_redact);
        let app = running.server.app();
        let failure = kumosql_ui::console::Failure::of_message("Error", "boom");
        app.console.log_failure(
            "load failed for https://user:FAKE_PASSWORD@host/x.git with token=FAKE_TOKEN",
            &failure,
        );
        app.console.say(&format!(
            "repo {}",
            app.redactor
                .reference("repo", "https://user:FAKE_PASSWORD@host/x.git")
        ));
        let text = log(&running);
        assert!(!text.contains("FAKE_"), "no_redact {no_redact}: {text}");
        assert!(text.contains("load failed"), "{text}");
    }
}

#[test]
fn no_redact_keeps_folders_in_failure_summaries() {
    let folder = "C:\\Users\\ana\\work\\finance\\a.sqlx";
    for (no_redact, kept) in [(false, false), (true, true)] {
        let running = start_with(|o| o.no_redact = no_redact);
        let failure = kumosql_ui::console::Failure::of_message("Error", "boom");
        running
            .server
            .app()
            .console
            .log_failure(&format!("could not read {folder}"), &failure);
        let text = log(&running);
        assert_eq!(text.contains("finance"), kept, "{text}");
        assert_eq!(text.contains("<path>"), !kept, "{text}");
    }
}

#[test]
fn diagnose_repo_reports_one_bounded_trace_of_git_with_every_name_replaced() {
    if !have_git() {
        eprintln!("skipped: git is not on PATH");
        return;
    }
    let (_keep, repo) = repository();
    let home = tempfile::tempdir().unwrap();
    let report = diagnose_repo(&repo.display().to_string(), Some(BRANCH), Some(home.path()));
    assert!(report.contains("git calls, in order:"), "{report}");
    assert!(report.contains("1. git clone"), "{report}");
    assert!(report.contains("Result: OK: loaded 2 files"), "{report}");
    assert!(
        report.contains("Remote: repo#1   Branch: branch#1"),
        "{report}"
    );
    assert_eq!(mentions_a_name(&report, &repo), None, "{report}");
    assert!(report.contains("stderr: <git output withheld>"), "{report}");
    // no server was started and the way back from the placeholders is private
    let (answer, found) = lookup_report("repo#1", Some(home.path()));
    assert!(found && answer.contains("finance-dataform"), "{answer}");
    let elsewhere = tempfile::tempdir().unwrap();
    assert!(!lookup_report("repo#1", Some(elsewhere.path())).1);
}

#[test]
fn diagnose_repo_refuses_credentials_and_saves_none() {
    let home = tempfile::tempdir().unwrap();
    let report = diagnose_repo(
        "https://user:FAKE_SECRET@example.invalid/acme/finance.git",
        None,
        Some(home.path()),
    );
    assert!(report.contains("FAILED [KS-REMOTE-REFUSED]"), "{report}");
    assert!(report.contains("not contacted"), "{report}");
    assert!(
        !report.contains("FAKE_SECRET") && !report.contains("acme"),
        "{report}"
    );
    let map = std::fs::read_to_string(home.path().join(MAP_NAME)).unwrap_or_default();
    assert!(!map.contains("FAKE_SECRET"), "{map}");
}

#[test]
fn diagnose_repo_keeps_the_failure_but_not_the_message_when_git_cannot_load() {
    if !have_git() {
        eprintln!("skipped: git is not on PATH");
        return;
    }
    isolate_the_git_cache();
    let home = tempfile::tempdir().unwrap();
    let missing = home.path().join("no-such-secret-repo");
    let report = diagnose_repo(&missing.display().to_string(), None, Some(home.path()));
    assert!(report.contains("Result: FAILED ["), "{report}");
    assert!(!report.contains("no-such-secret-repo"), "{report}");
    assert!(report.contains("hint:"), "{report}");
}

#[test]
fn lookup_without_a_saved_name_says_so() {
    let home = tempfile::tempdir().unwrap();
    let (answer, found) = lookup_report("model#999", Some(home.path()));
    assert!(!found);
    assert!(
        answer.starts_with("No saved name for model#999"),
        "{answer}"
    );
}
