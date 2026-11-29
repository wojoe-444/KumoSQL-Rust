//! The smoke test's options: no browser unless asked (the offline fixture stays the default), a
//! real browser when one is installed and asked for, SSH blocked for the run only, and a missing
//! browser reported as a failed step rather than skipped silently.
//!
//! The browser tests drive the Microsoft Edge, Google Chrome or Chromium on this computer and are
//! skipped (with a note) when there is none. Nothing is downloaded and nothing leaves the machine:
//! the browser only opens pages of the server these tests start.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Once;
use std::time::Duration;

use kumosql_ui::browser::{find_browser, Browser, BrowserMode};
use kumosql_ui::smoke::{self, SmokeOptions, SmokeReport};
use kumosql_ui::{UiOptions, UiServer};

fn have_git() -> bool {
    Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn isolate_the_git_cache() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let cache = tempfile::tempdir().expect("a cache folder").keep();
        std::env::set_var("KUMOSQL_GIT_CACHE", cache);
    });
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
    assert!(out.status.success(), "git {args:?}");
}

/// The smoke fixture as a local git repository.
fn fixture_repository() -> (tempfile::TempDir, PathBuf) {
    isolate_the_git_cache();
    let parent = tempfile::tempdir().unwrap();
    let repo = parent.path().join("fixture");
    smoke::write_fixture(&repo).unwrap();
    git(&repo, &["init", "-qb", "main"]);
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "fixture"]);
    (parent, repo)
}

fn options(work: &Path) -> SmokeOptions {
    SmokeOptions {
        work_dir: Some(work.to_path_buf()),
        second_start: false,
        print: false,
        timeout: Duration::from_secs(300),
        page_timeout: Duration::from_secs(60),
        ..SmokeOptions::default()
    }
}

fn step<'a>(report: &'a SmokeReport, name: &str) -> Option<&'a smoke::SmokeStep> {
    report.steps.iter().find(|s| s.name == name)
}

fn a_browser() -> Option<(PathBuf, String)> {
    if std::env::var("KUMOSQL_TEST_BROWSER").as_deref() != Ok("1") {
        return None;
    }
    Some(find_browser(&BrowserMode::Auto).expect("KUMOSQL_TEST_BROWSER=1 needs Chromium"))
}

#[test]
fn no_browser_is_started_unless_asked_for() {
    let work = tempfile::tempdir().unwrap();
    let report = smoke::run(&options(work.path()));
    assert!(report.ok(), "{:?}", report.failures());
    assert!(step(&report, "browser available").is_none());
    assert!(!report.steps.iter().any(|s| s.name.starts_with("page ")));
    assert!(!work.path().join("screens").exists());
}

#[test]
fn a_browser_that_was_asked_for_but_is_missing_fails_the_run_after_the_offline_steps() {
    let work = tempfile::tempdir().unwrap();
    let report = smoke::run(&SmokeOptions {
        browser: BrowserMode::Path(work.path().join("no-such-browser.exe")),
        ..options(work.path())
    });
    assert!(!report.ok());
    let missing = step(&report, "browser available").expect("the step is reported");
    assert!(
        !missing.ok && missing.detail.contains("no browser at"),
        "{missing:?}"
    );
    // everything that needs no browser still ran and passed
    assert!(step(&report, "background analysis finishes").is_some_and(|s| s.ok));
    assert_eq!(report.failures().len(), 1, "{:?}", report.failures());
}

#[test]
fn ssh_is_blocked_for_the_run_with_a_repository_and_not_when_allowed() {
    if !have_git() {
        eprintln!("skipped: git is not on PATH");
        return;
    }
    let (_keep, repo) = fixture_repository();
    let before = std::env::var_os("GIT_SSH_COMMAND");
    let work = tempfile::tempdir().unwrap();
    let blocked = smoke::run(&SmokeOptions {
        repo: Some(repo.display().to_string()),
        branch: Some("main".into()),
        ..options(&work.path().join("blocked"))
    });
    assert!(blocked.ok(), "{:?}", blocked.failures());
    let ssh = step(&blocked, "SSH is blocked for the test").expect("the block is checked");
    assert!(ssh.ok, "{ssh:?}");
    // the block was given to this run's git processes: the environment of this process is untouched
    assert_eq!(std::env::var_os("GIT_SSH_COMMAND"), before);

    let allowed = smoke::run(&SmokeOptions {
        repo: Some(repo.display().to_string()),
        branch: Some("main".into()),
        allow_ssh: true,
        ..options(&work.path().join("allowed"))
    });
    assert!(allowed.ok(), "{:?}", allowed.failures());
    assert!(step(&allowed, "SSH is blocked for the test").is_none());
    assert_eq!(std::env::var_os("GIT_SSH_COMMAND"), before);
}

#[test]
fn the_fixture_passes_in_a_real_browser_with_a_screenshot_of_every_page() {
    if a_browser().is_none() {
        return;
    }
    let work = tempfile::tempdir().unwrap();
    let report = smoke::run(&SmokeOptions {
        browser: BrowserMode::Auto,
        ..options(work.path())
    });
    let available = step(&report, "browser available").expect("a browser was started");
    assert!(
        report.ok(),
        "{:?}\nBrowser: {}",
        report.failures(),
        available.detail
    );
    assert!(available.ok && !available.detail.is_empty());
    for name in [
        "page Workspace (/)",
        "page Query graph (/graph)",
        "page Cost (/cost)",
        "page Change reports (/changes)",
        "page BigQuery (/browse)",
        "page Query graph views and modes",
        "page Settings sections",
    ] {
        assert!(
            step(&report, name).is_some_and(|s| s.ok),
            "{name}: {:?}",
            report.steps
        );
    }
    for shot in ["workspace", "query-graph-graph", "settings-sections"] {
        let file = work.path().join("screens").join(format!("{shot}.png"));
        let bytes = std::fs::read(&file).unwrap_or_default();
        assert!(bytes.starts_with(b"\x89PNG"), "{}", file.display());
    }
}

#[test]
fn a_browser_run_reports_console_errors_page_errors_and_failed_requests() {
    let Some((path, name)) = a_browser() else {
        return;
    };
    let home = tempfile::tempdir().unwrap();
    let server = UiServer::start(UiOptions::isolated(home.path())).unwrap();
    let mut browser =
        Browser::launch(&path, &name, Duration::from_secs(3)).expect("the browser starts");
    assert!(!browser.product.is_empty());

    browser.set_step("a page that misbehaves");
    browser
        .goto("data:text/html,<script>console.error('FAKE console message');setTimeout(()=>{throw new Error('FAKE page failure')},0)</script>")
        .unwrap();
    browser.sleep(Duration::from_millis(500)).unwrap();
    let url = format!("http://127.0.0.1:{}/assets/missing-file.js", server.port());
    browser.set_step("a missing file");
    browser.goto(&url).unwrap();
    browser.sleep(Duration::from_millis(300)).unwrap();
    let problems = browser.problems.join("\n");
    assert!(
        problems.contains("[a page that misbehaves] console error: FAKE console message"),
        "{problems}"
    );
    assert!(
        problems.contains("page error: Error: FAKE page failure"),
        "{problems}"
    );
    assert!(
        problems.contains("[a missing file] http 404: GET"),
        "{problems}"
    );
    assert!(problems.contains("missing-file.js"), "{problems}");

    // a script can be evaluated and the page waited for
    browser.goto("data:text/html,<p id=a>one</p>").unwrap();
    assert_eq!(browser.count("#a").unwrap(), 1);
    assert_eq!(browser.text("#a").unwrap(), "one");
    assert!(browser
        .wait_for(
            "document.getElementById('nothing')",
            "an element that never comes"
        )
        .is_err_and(|e| e.contains("timed out") || e.contains("waiting")));
    browser.close();
    server.shutdown();
}
