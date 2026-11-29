//! Settings of one git operation (`GitOptions`): a blocked or replaced SSH command and a bounded
//! trace. They reach the git processes of that operation only; the process environment is never
//! changed, so another operation running at the same time does not see them.
//!
//! No network is used: the SSH commands under test fail at once, and the repository is a local
//! folder. The tests are skipped when git is not on PATH.

use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Barrier};

use kumosql_pipeline::git_repo::{
    fetch_project_with, git_with, GitOptions, GitTrace, BLOCKED_SSH_MARKER, MAX_TRACED_CALLS,
};

fn have_git() -> bool {
    Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn run(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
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
    assert!(status.status.success(), "git {args:?} failed");
}

const SSH_REMOTE: &str = "ssh://git@example.invalid/octocat/Hello-World.git";

#[test]
fn blocked_ssh_fails_at_once_with_its_marker_and_leaves_the_environment_alone() {
    if !have_git() {
        eprintln!("skipped: git is not on PATH");
        return;
    }
    let before = std::env::var_os("GIT_SSH_COMMAND");
    let dir = tempfile::tempdir().unwrap();
    let blocked = GitOptions::default().with_blocked_ssh();
    let error = git_with(
        &blocked,
        &["ls-remote", "--", SSH_REMOTE],
        Some(dir.path()),
        None,
    )
    .expect_err("SSH is blocked");
    assert!(error.to_string().contains(BLOCKED_SSH_MARKER), "{error}");
    assert_eq!(
        std::env::var_os("GIT_SSH_COMMAND"),
        before,
        "the process environment is untouched"
    );
}

#[test]
fn ssh_settings_belong_to_their_operation_even_when_operations_run_together() {
    if !have_git() {
        eprintln!("skipped: git is not on PATH");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let barrier = Arc::new(Barrier::new(2));
    let attempt = |ssh: &'static str| {
        let (barrier, dir) = (Arc::clone(&barrier), dir.path().to_path_buf());
        std::thread::spawn(move || {
            let options = GitOptions {
                ssh_command: Some(format!("echo {ssh} >&2; false")),
                trace: None,
            };
            barrier.wait();
            let mut seen = Vec::new();
            for _ in 0..3 {
                let error = git_with(&options, &["ls-remote", "--", SSH_REMOTE], Some(&dir), None)
                    .expect_err("the stand-in SSH command fails")
                    .to_string();
                seen.push(error);
            }
            seen
        })
    };
    let (first, second) = (attempt("FIRST_SSH_MARKER"), attempt("SECOND_SSH_MARKER"));
    for error in first.join().unwrap() {
        assert!(
            error.contains("FIRST_SSH_MARKER") && !error.contains("SECOND_SSH_MARKER"),
            "{error}"
        );
    }
    for error in second.join().unwrap() {
        assert!(
            error.contains("SECOND_SSH_MARKER") && !error.contains("FIRST_SSH_MARKER"),
            "{error}"
        );
    }
}

#[test]
fn a_trace_records_each_call_without_what_git_printed_and_is_bounded() {
    if !have_git() {
        eprintln!("skipped: git is not on PATH");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let trace = GitTrace::new();
    let options = GitOptions::default().with_trace(trace.clone());
    git_with(&options, &["--version"], Some(dir.path()), None).unwrap();
    let _ = git_with(
        &options,
        &["rev-parse", "--verify", "HEAD"],
        Some(dir.path()),
        None,
    );
    let calls = trace.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].command, ["git", "--version"]);
    assert_eq!(calls[0].exit_code, Some(0));
    assert!(calls[0].cwd_exists && !calls[0].timed_out);
    assert_ne!(calls[1].exit_code, Some(0));
    assert!(calls[1].had_stderr);
    assert!(
        !format!("{calls:?}").contains("not a git repository"),
        "git's own output is never recorded"
    );
    for _ in 0..MAX_TRACED_CALLS + 5 {
        git_with(&options, &["--version"], Some(dir.path()), None).unwrap();
    }
    assert_eq!(trace.calls().len(), MAX_TRACED_CALLS);
    assert_eq!(trace.dropped(), 7);
}

#[test]
fn fetching_a_local_repository_with_a_trace_lists_its_git_calls_in_order() {
    if !have_git() {
        eprintln!("skipped: git is not on PATH");
        return;
    }
    let repo = tempfile::tempdir().unwrap();
    run(repo.path(), &["init", "-qb", "trunk"]);
    std::fs::write(
        repo.path().join("workflow_settings.yaml"),
        "defaultProject: p\n",
    )
    .unwrap();
    std::fs::create_dir_all(repo.path().join("definitions")).unwrap();
    std::fs::write(repo.path().join("definitions/a.sqlx"), "SELECT 1 AS id\n").unwrap();
    run(repo.path(), &["add", "."]);
    run(repo.path(), &["commit", "-qm", "fixture"]);
    let cache = tempfile::tempdir().unwrap();
    std::env::set_var("KUMOSQL_GIT_CACHE", cache.path());
    let trace = GitTrace::new();
    let options = GitOptions::default()
        .with_blocked_ssh()
        .with_trace(trace.clone());
    let project = fetch_project_with(&options, repo.path().to_str().unwrap(), Some("trunk"), true)
        .expect("a local repository loads with SSH blocked");
    assert_eq!(project.files.len(), 2);
    let verbs: Vec<String> = trace
        .calls()
        .iter()
        .map(|c| {
            c.command
                .iter()
                .skip(1)
                .find(|a| !a.starts_with('-') && *a != "1")
                .cloned()
                .unwrap_or_default()
        })
        .collect();
    assert_eq!(verbs[0], "clone");
    assert!(
        verbs.contains(&"ls-tree".to_string()) && verbs.contains(&"cat-file".to_string()),
        "{verbs:?}"
    );
    assert!(trace.calls().iter().all(|c| c.exit_code == Some(0)));
}
