//! `kumosql ui --diagnose-repo URL` and `kumosql ui --lookup PLACEHOLDER`: a report of one git
//! load that is safe to paste into a bug report, and the way back from its placeholders to the
//! real names. Mirrors `kumosql.git_repo.diagnose` and `kumosql.ui --lookup`.
//!
//! The report is built from one load with a bounded [`GitTrace`]: no server is started, nothing is
//! sent anywhere, git's own output is never recorded, and every name (repository, branch, folder,
//! user) is replaced by a placeholder whatever `--no-redact` says. The placeholders are saved in the
//! private `redaction-map.json` of the local data folder, which `--lookup` reads.

use std::path::{Path, PathBuf};

use kumosql_pipeline::git_repo::{self, GitOptions, GitTrace};

use crate::app::resolve_data_folder;
use crate::redact::{self, Redactor, KEEP_SESSIONS};

/// The home folder a server started with `home` uses (default: the KumoSQL data folder).
fn home_folder(home: Option<&Path>) -> PathBuf {
    home.map(Path::to_path_buf)
        .unwrap_or_else(kumosql_core::paths::data_dir)
}

/// The local data folder a server started with `home` uses: the folder chosen in Settings, else
/// the home folder. The private name map lives there.
pub fn data_folder(home: Option<&Path>) -> PathBuf {
    resolve_data_folder(&home_folder(home))
}

/// What `--lookup` prints, and whether anything was found. One line per saved session that knows
/// the placeholder: `model#417  =  orders_daily   (session 3f9a)`.
pub fn lookup_report(placeholder: &str, home: Option<&Path>) -> (String, bool) {
    let found = redact::lookup(placeholder, &data_folder(home));
    if found.is_empty() {
        return (
            format!(
                "No saved name for {placeholder}. Placeholders are only saved while redaction is on (or by --diagnose-repo), for the last {KEEP_SESSIONS} sessions."
            ),
            false,
        );
    }
    let lines: Vec<String> = found
        .iter()
        .map(|(session, token, value)| format!("{token}  =  {value}   (session {session})"))
        .collect();
    (lines.join("\n"), true)
}

fn yes(value: bool) -> &'static str {
    if value {
        "yes"
    } else {
        "no"
    }
}

fn git_text(args: &[&str], cwd: Option<&Path>) -> Result<String, String> {
    git_repo::git_with(&GitOptions::default(), args, cwd, None)
        .map(|out| String::from_utf8_lossy(&out).trim().to_string())
        .map_err(|e| e.to_string())
}

/// Load `url` once (refreshing it) with every git call recorded, and return the report. The load
/// failing is part of the report, not an error of this function.
pub fn diagnose_repo(url: &str, branch: Option<&str>, home: Option<&Path>) -> String {
    let home = home_folder(home);
    let folder = resolve_data_folder(&home);
    let redactor = Redactor::new(true); // the report is always redacted
    redactor.set_data_folder(&folder);
    let cache = git_repo::cache_dir();
    redactor.add_safe_prefix(&cache, "git-cache");
    let mut lines = vec![
        format!(
            "KumoSQL: {}{}",
            kumosql_core::VERSION,
            kumosql_core::VERSION_COMMIT
                .map(|c| format!(" ({c})"))
                .unwrap_or_default()
        ),
        format!(
            "Program: {}",
            std::env::current_exe()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| "unknown".into())
        ),
        format!("OS: {} ({})", std::env::consts::OS, std::env::consts::ARCH),
    ];
    match git_text(&["--version"], None) {
        Ok(version) => {
            lines.push(format!("git: {version}"));
            // exit status 1 only means that no `url.<base>.insteadOf` setting exists
            let rewrites =
                git_text(&["config", "--get-regexp", r"^url\."], None).unwrap_or_default();
            lines.push(format!(
                "Git URL rewrites configured: {}",
                rewrites.lines().count()
            ));
        }
        Err(error) => lines.push(format!("git: {error}")),
    }
    match std::env::current_dir() {
        Ok(dir) => lines.push(format!(
            "Working directory: {} (exists: {})",
            dir.display(),
            yes(dir.is_dir())
        )),
        Err(error) => lines.push(format!("Working directory: unreadable ({error})")),
    }
    lines.push(format!(
        "Local data folder setting: {}",
        if folder == home {
            "not set".to_string()
        } else {
            folder.display().to_string()
        }
    ));
    lines.push(format!(
        "Cache directory: {} (exists: {})",
        cache.display(),
        yes(cache.is_dir())
    ));
    let temp = std::env::temp_dir();
    lines.push(format!(
        "Temp directory: {} (exists: {})",
        temp.display(),
        yes(temp.is_dir())
    ));
    lines.push(format!(
        "State directory: {} (exists: {})",
        folder.display(),
        yes(folder.is_dir())
    ));
    let remote = git_repo::parse_remote(url);
    let wanted = git_repo::parse_branch(branch);
    lines.push(format!(
        "Remote: {}   Branch: {}",
        if remote.is_ok() {
            redactor.placeholder("repo", url)
        } else {
            "refused".to_string()
        },
        match &wanted {
            Ok(Some(b)) => redactor.placeholder("branch", b),
            Ok(None) => "default".to_string(),
            Err(_) => "refused".to_string(),
        }
    ));

    let trace = GitTrace::new();
    let traced = GitOptions::default().with_trace(trace.clone());
    // a remote or branch git would never see (credentials, a query string, a bad name): these
    // messages are fixed texts that name nothing, so they can say what was wrong
    let refused = remote.as_ref().err().or_else(|| wanted.as_ref().err());
    let outcome = match refused {
        Some(error) => format!(
            "FAILED [KS-REMOTE-REFUSED]: the repository was not contacted: {}",
            error.to_string().trim_start_matches("git error: ")
        ),
        None => match git_repo::fetch_project_with(&traced, url, branch, true) {
            Ok(project) => format!(
                "OK: loaded {} files (commit {})",
                project.files.len(),
                project.commit
            ),
            Err(error) => {
                // the kind and the code only: git's message can name a repository, a user or a host
                let code = crate::console::classify(None, &error.to_string());
                format!(
                    "FAILED [{code}]: {}\nhint: {}",
                    failure_kind(&error),
                    crate::console::hint(code)
                )
            }
        },
    };
    if let (Ok(remote), Ok(wanted)) = (remote, wanted) {
        let clone = git_repo::cache_path(&remote, wanted.as_deref());
        if clone.is_dir() {
            if let Ok(sizes) = git_text(&["count-objects", "-vH"], Some(&clone)) {
                let kept: Vec<&str> = sizes
                    .lines()
                    .map(str::trim)
                    .filter(|l| {
                        l.starts_with("size-pack")
                            || l.starts_with("count")
                            || l.starts_with("in-pack")
                    })
                    .collect();
                if !kept.is_empty() {
                    lines.push(format!("Clone size: {}", kept.join(", ")));
                }
            }
        }
    }
    lines.push(String::new());
    lines.push("git calls, in order:".into());
    for (step, call) in trace.calls().iter().enumerate() {
        lines.push(format!("{}. {}", step + 1, call.command.join(" ")));
        lines.push(format!(
            "   cwd: {} (exists: {})  exit: {}  took: {}s",
            call.cwd.display(),
            yes(call.cwd_exists),
            match (call.exit_code, call.timed_out) {
                (_, true) => "timed out".to_string(),
                (Some(code), _) => code.to_string(),
                (None, _) => "not started".to_string(),
            },
            call.seconds
        ));
        if call.had_stderr {
            lines.push("   stderr: <git output withheld>".into());
        }
    }
    if trace.dropped() > 0 {
        lines.push(format!("({} more git calls not shown)", trace.dropped()));
    }
    lines.push(String::new());
    lines.push(format!("Result: {outcome}"));
    redactor.write_map();
    // line by line, so one line that looks like a data dump does not hide the rest of the report
    lines
        .iter()
        .flat_map(|block| block.split('\n'))
        .map(|line| redactor.scrub_always(line))
        .collect::<Vec<_>>()
        .join("\n")
}

fn failure_kind(error: &kumosql_pipeline::PipelineError) -> &'static str {
    match error {
        kumosql_pipeline::PipelineError::Git(_) => "GitError",
        kumosql_pipeline::PipelineError::Io(_) => "IoError",
        _ => "PipelineError",
    }
}
