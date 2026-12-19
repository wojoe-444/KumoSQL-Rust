//! Load a Dataform project from any git remote, straight from git objects.
//!
//! Mirrors `kumosql.git_repo`. The repository is cloned shallow with **no working tree**
//! (`--no-checkout`): files are listed with `git ls-tree` and read with `git cat-file --batch`, so
//! a path longer than Windows' 260 characters, a reserved device name or a symbolic link in the
//! repository can never break a load or write outside the cache. Private repositories work because
//! `git` uses the credentials the user already has; nothing here asks for, stores or sends any.
//! Git never prompts (`GIT_TERMINAL_PROMPT=0`), command-running transports are refused
//! (`GIT_ALLOW_PROTOCOL`), and LFS objects are never downloaded.
//!
//! [`SnapshotStore`] keeps parse-cache and graph-cache JSON snapshots, keyed by file content, in
//! [`kumosql_core::paths::data_dir`] so reopening a commit does not parse it again.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{PipelineError, Result};
use crate::graph::GraphResult;
use crate::loader::{load_from_bytes, LoadOptions, CONFIG_FILES, MAX_FILES, MAX_TOTAL_BYTES};
use crate::pipeline::Pipeline;

/// Seconds a git command may run.
pub const TIMEOUT_SECONDS: u64 = 180;
const ALLOWED_PROTOCOLS: &str = "https:http:ssh:git:file";
const AUTH_FAILURES: &[&str] = &[
    "authentication failed",
    "could not read username",
    "could not read password",
    "terminal prompts disabled",
    "permission denied (publickey",
    "repository not found",
    "http basic: access denied",
    "invalid username or password",
    "host key verification failed",
];
const NETWORK_FAILURES: &[&str] = &[
    "connection timed out",
    "connection refused",
    "network is unreachable",
    "no route to host",
    "could not resolve hostname",
    "kex_exchange_identification",
    "connection reset",
    "operation timed out",
];
const AUTH_HINT: &str = "Git could not sign in to this remote. Sign in to git on this computer first (Git Credential Manager, `gh auth login`, or an SSH key added to your account), then try again.";
const NETWORK_HINT: &str = "Git could not reach the remote over SSH (port 22 is often blocked on work networks). Use the repository's https URL instead.";

/// Accept an https, http, ssh, git or file URL, `user@host:path`, or an absolute local path.
/// URLs carrying credentials, a query string or a fragment are refused.
pub fn parse_remote(value: &str) -> Result<String> {
    let remote = value.trim();
    if remote.is_empty() || remote.len() > 2048 {
        return Err(PipelineError::Git(
            "Enter a git repository URL, such as git@github.com:owner/repository.git".into(),
        ));
    }
    if remote.chars().any(|c| c == '\0' || c == '\n' || c == '\r') || remote.starts_with('-') {
        return Err(PipelineError::Git("Use an https://, ssh:// or git@host:path remote (or an absolute path to a local repository)".into()));
    }
    let scheme = Regex::new(r"(?i)^(https?|ssh|git|file)://").expect("valid regex");
    if scheme.is_match(remote) {
        let parsed = url::Url::parse(remote)
            .map_err(|_| PipelineError::Git("The repository URL could not be read".into()))?;
        if !parsed.username().is_empty() && !parsed.scheme().eq_ignore_ascii_case("ssh")
            || parsed.password().is_some()
        {
            return Err(PipelineError::Git(
                "Repository URLs must not contain credentials or userinfo. Use your Git credential helper or an SSH key with git@host:path.".into(),
            ));
        }
        if parsed.query().is_some()
            || parsed.fragment().is_some()
            || remote.contains('?')
            || remote.contains('#')
        {
            return Err(PipelineError::Git("Repository URLs must not contain a query string or fragment, which can carry tokens.".into()));
        }
        return Ok(remote.to_string());
    }
    let scp = Regex::new(
        r"^[A-Za-z0-9._-]+@[A-Za-z0-9._-]+:[^/\\].*$|^[A-Za-z0-9._-]+@[A-Za-z0-9._-]+:/.*$",
    )
    .expect("valid regex");
    let local = remote.starts_with('/')
        || remote.starts_with(r"\\")
        || Regex::new(r"^[A-Za-z]:[\\/]")
            .expect("valid regex")
            .is_match(remote);
    if scp.is_match(remote) || local {
        return Ok(remote.to_string());
    }
    Err(PipelineError::Git("Use an https://, ssh:// or git@host:path remote (or an absolute path to a local repository)".into()))
}

/// A branch name, or `None` for the remote's default.
pub fn parse_branch(value: Option<&str>) -> Result<Option<String>> {
    let Some(value) = value.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    let ok = Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._/-]*$").expect("valid regex");
    if value.len() > 255
        || !ok.is_match(value)
        || value.contains("..")
        || value.ends_with(".lock")
        || value.ends_with('/')
    {
        return Err(PipelineError::Git("Invalid branch name".into()));
    }
    Ok(Some(value.to_string()))
}

/// The https URL of an SSH remote (`git@host:owner/repo` -> `https://host/owner/repo`); never the reverse.
pub fn https_equivalent(remote: &str) -> Option<String> {
    let scp = Regex::new(r"^(?:[A-Za-z0-9._-]+@)?(?P<host>[A-Za-z0-9._-]+):(?P<path>[^/].+)$")
        .expect("valid regex");
    if let Some(caps) = scp.captures(remote) {
        return Some(format!(
            "https://{}/{}",
            &caps["host"],
            caps["path"].trim_start_matches('/')
        ));
    }
    let parsed = url::Url::parse(remote).ok()?;
    if parsed.scheme() != "ssh" {
        return None;
    }
    Some(format!("https://{}{}", parsed.host_str()?, parsed.path()))
}

/// Remove `user:password@` from any URL in a message.
pub fn sanitize_credentials(text: &str) -> String {
    let re = Regex::new(r"(?i)\b((?:https?|ssh|git)://)[^/@\s]+@").expect("valid regex");
    re.replace_all(text, "$1").into_owned()
}

/// Where clones are cached (`KUMOSQL_GIT_CACHE`, else the data directory).
pub fn cache_dir() -> PathBuf {
    match std::env::var("KUMOSQL_GIT_CACHE") {
        Ok(dir) if !dir.trim().is_empty() => PathBuf::from(dir),
        _ => kumosql_core::paths::data_dir().join("git-cache"),
    }
}

/// The cached clone of a remote and branch.
pub fn cache_path(remote: &str, branch: Option<&str>) -> PathBuf {
    let digest = hex::encode(Sha256::digest(
        format!("{remote}\0{}", branch.unwrap_or("")).as_bytes(),
    ));
    cache_dir().join(&digest[..20])
}

/// Most calls a [`GitTrace`] keeps; later ones are only counted.
pub const MAX_TRACED_CALLS: usize = 200;

/// What a blocked SSH command prints (see [`GitOptions::with_blocked_ssh`]).
pub const BLOCKED_SSH_MARKER: &str = "KUMO_SSH_BLOCKED";

/// One recorded git call. The command line is kept as run (a remote's URL is in it), but never
/// what git printed: a message can name a repository, a user or a host.
#[derive(Debug, Clone, PartialEq)]
pub struct GitCall {
    pub command: Vec<String>,
    pub cwd: PathBuf,
    pub cwd_exists: bool,
    /// `None` when git was not started or was stopped after the time limit.
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub seconds: f64,
    /// Git wrote to standard error (the text itself is never recorded).
    pub had_stderr: bool,
}

/// A bounded record of the git calls of one operation.
#[derive(Debug, Clone, Default)]
pub struct GitTrace(Arc<Mutex<(Vec<GitCall>, usize)>>);

impl GitTrace {
    pub fn new() -> Self {
        GitTrace::default()
    }

    fn record(&self, call: GitCall) {
        let mut inner = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if inner.0.len() < MAX_TRACED_CALLS {
            inner.0.push(call);
        } else {
            inner.1 += 1;
        }
    }

    /// The calls kept, in the order they ran.
    pub fn calls(&self) -> Vec<GitCall> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).0.clone()
    }

    /// Calls made after the trace was full.
    pub fn dropped(&self) -> usize {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).1
    }
}

/// Settings of one git operation. They go to the git processes that operation starts and nowhere
/// else: the program's own environment is never changed, so another thread (a request, a second
/// load) is not affected by them.
#[derive(Debug, Clone, Default)]
pub struct GitOptions {
    /// Run git with this `GIT_SSH_COMMAND` instead of the inherited one (the default is
    /// `ssh -o BatchMode=yes` when none is set). Used to block or replace SSH for one operation.
    pub ssh_command: Option<String>,
    /// Record every call.
    pub trace: Option<GitTrace>,
}

impl GitOptions {
    /// Block SSH for this operation: git's SSH command fails at once, printing
    /// [`BLOCKED_SSH_MARKER`] (git runs it through its own shell, on Windows too).
    pub fn with_blocked_ssh(mut self) -> Self {
        self.ssh_command = Some(format!("echo {BLOCKED_SSH_MARKER} >&2; false"));
        self
    }

    pub fn with_trace(mut self, trace: GitTrace) -> Self {
        self.trace = Some(trace);
        self
    }
}

fn drain(mut stream: impl Read + Send + 'static) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut out = Vec::new();
        let _ = stream.read_to_end(&mut out);
        out
    })
}

/// Run git with no prompts, no command-running transports and long paths on.
pub fn git(args: &[&str], cwd: Option<&Path>, stdin: Option<&[u8]>) -> Result<Vec<u8>> {
    git_with(&GitOptions::default(), args, cwd, stdin)
}

/// [`git`] with the settings of one operation.
pub fn git_with(
    options: &GitOptions,
    args: &[&str],
    cwd: Option<&Path>,
    stdin: Option<&[u8]>,
) -> Result<Vec<u8>> {
    let started = Instant::now();
    let mut command = Command::new("git");
    command
        .args([
            "-c",
            "core.longpaths=true",
            "-c",
            "filter.lfs.required=false",
        ])
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ALLOW_PROTOCOL", ALLOWED_PROTOCOLS)
        .env("LC_ALL", "C")
        .env("GCM_INTERACTIVE", "never")
        .env("GIT_ASKPASS", "")
        .env("SSH_ASKPASS", "")
        .env_remove("SSH_ASKPASS_REQUIRE")
        .env("GIT_LFS_SKIP_SMUDGE", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        });
    if let Some(ssh) = &options.ssh_command {
        command.env("GIT_SSH_COMMAND", ssh);
    } else if std::env::var_os("GIT_SSH_COMMAND").is_none() {
        command.env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes");
    }
    let directory = match cwd {
        Some(d) => d.to_path_buf(),
        None => {
            let d = cache_dir();
            let _ = kumosql_core::fs_paths::create_dir_all(&d);
            d
        }
    };
    command.current_dir(&directory);
    let record = |exit_code: Option<i32>, timed_out: bool, had_stderr: bool| {
        if let Some(trace) = &options.trace {
            trace.record(GitCall {
                command: std::iter::once("git".to_string())
                    .chain(args.iter().map(|a| a.to_string()))
                    .collect(),
                cwd_exists: directory.is_dir(),
                cwd: directory.clone(),
                exit_code,
                timed_out,
                seconds: (started.elapsed().as_secs_f64() * 100.0).round() / 100.0,
                had_stderr,
            });
        }
    };
    let mut child = command.spawn().map_err(|_| {
        record(None, false, false);
        PipelineError::Git("git was not found on PATH; install git to load a repository".into())
    })?;
    let out = drain(child.stdout.take().expect("piped"));
    let err = drain(child.stderr.take().expect("piped"));
    if let (Some(input), Some(mut pipe)) = (stdin, child.stdin.take()) {
        let input = input.to_vec();
        std::thread::spawn(move || {
            let _ = pipe.write_all(&input);
        });
    }
    let deadline = Instant::now() + Duration::from_secs(TIMEOUT_SECONDS);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() > deadline => {
                let _ = child.kill();
                record(None, true, false);
                return Err(PipelineError::Git(format!(
                    "git {} timed out after {TIMEOUT_SECONDS} seconds",
                    args[0]
                )));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => return Err(PipelineError::Git(format!("git {} failed: {e}", args[0]))),
        }
    };
    let stdout = out.join().unwrap_or_default();
    let stderr = err.join().unwrap_or_default();
    record(status.code(), false, !stderr.is_empty());
    if !status.success() {
        let message = String::from_utf8_lossy(if stderr.is_empty() { &stdout } else { &stderr })
            .trim()
            .to_string();
        let message = if message.is_empty() {
            format!("exit status {status}")
        } else {
            message
        };
        let lowered = message.to_lowercase();
        let hint = if NETWORK_FAILURES.iter().any(|t| lowered.contains(t))
            && (lowered.contains("ssh") || lowered.contains("port 22"))
        {
            format!("\n{NETWORK_HINT}")
        } else if AUTH_FAILURES.iter().any(|t| lowered.contains(t)) {
            format!("\n{AUTH_HINT}")
        } else {
            String::new()
        };
        return Err(PipelineError::Git(sanitize_credentials(&format!(
            "git {} failed: {message}{hint}",
            args[0]
        ))));
    }
    Ok(stdout)
}

fn git_text(options: &GitOptions, args: &[&str], cwd: &Path) -> Result<String> {
    Ok(
        String::from_utf8_lossy(&git_with(options, args, Some(cwd), None)?)
            .trim()
            .to_string(),
    )
}

/// Clone (shallow, objects only) or update the cached clone; return its path.
pub fn sync(remote: &str, branch: Option<&str>, refresh: bool) -> Result<PathBuf> {
    sync_with(&GitOptions::default(), remote, branch, refresh)
}

/// [`sync`] with the settings of one operation.
pub fn sync_with(
    options: &GitOptions,
    remote: &str,
    branch: Option<&str>,
    refresh: bool,
) -> Result<PathBuf> {
    let remote = parse_remote(remote)?;
    let branch = parse_branch(branch)?;
    let path = cache_path(&remote, branch.as_deref());
    let cloned = path.join("HEAD").is_file() || path.join(".git").is_dir();
    if cloned && !refresh {
        return Ok(path);
    }
    if cloned {
        let reference = branch.clone().unwrap_or_else(|| "HEAD".into());
        let updated = git_with(
            options,
            &["fetch", "--depth", "1", "--", "origin", &reference],
            Some(&path),
            None,
        )
        .and_then(|_| {
            git_with(
                options,
                &["update-ref", "HEAD", "FETCH_HEAD"],
                Some(&path),
                None,
            )
        });
        if updated.is_ok() {
            return Ok(path);
        }
    }
    clone(options, &remote, branch.as_deref(), &path)?;
    Ok(path)
}

fn clone(options: &GitOptions, remote: &str, branch: Option<&str>, path: &Path) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| PipelineError::Git("bad cache path".into()))?;
    kumosql_core::fs_paths::create_dir_all(parent)?;
    let partial = parent.join(format!(
        "{}.partial-{}",
        path.file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default(),
        std::process::id()
    ));
    let _ = kumosql_core::fs_paths::remove_dir_all(&partial);
    let partial_text = partial.to_string_lossy().to_string();
    let mut args = vec![
        "clone",
        "--depth",
        "1",
        "--no-tags",
        "--no-checkout",
        "--quiet",
    ];
    if let Some(b) = branch {
        args.extend(["--branch", b]);
    }
    args.extend(["--", remote, &partial_text]);
    if let Err(e) = git_with(options, &args, Some(parent), None) {
        let _ = kumosql_core::fs_paths::remove_dir_all(&partial);
        return Err(e);
    }
    let _ = kumosql_core::fs_paths::remove_dir_all(path);
    kumosql_core::fs_paths::rename(&partial, path).map_err(|e| {
        let _ = kumosql_core::fs_paths::remove_dir_all(&partial);
        PipelineError::Git(format!(
            "Could not replace the cached clone at {}: {e}. Close anything using that folder and delete it, or set KUMOSQL_GIT_CACHE to another folder.",
            kumosql_core::fs_paths::display_path(path)
        ))
    })
}

/// A path that cannot be written safely into a checkout on any supported system.
pub fn unsafe_checkout_path(path: &str) -> bool {
    path.is_empty()
        || path.contains('\\')
        || kumosql_core::paths::validate_relative_project_path(path).is_err()
}

/// `{path: blob id}` of the SQL, JS and settings files of a tree-ish (symbolic links skipped),
/// and the paths skipped as unsafe.
pub fn tree_blobs(
    repository: &Path,
    treeish: &str,
) -> Result<(BTreeMap<String, String>, Vec<String>)> {
    tree_blobs_with(&GitOptions::default(), repository, treeish)
}

/// [`tree_blobs`] with the settings of one operation.
pub fn tree_blobs_with(
    options: &GitOptions,
    repository: &Path,
    treeish: &str,
) -> Result<(BTreeMap<String, String>, Vec<String>)> {
    let listing = git_with(
        options,
        &["ls-tree", "-r", "-z", treeish],
        Some(repository),
        None,
    )?;
    let mut blobs = BTreeMap::new();
    let mut skipped = Vec::new();
    for entry in listing.split(|b| *b == 0) {
        let entry = String::from_utf8_lossy(entry);
        let Some((meta, path)) = entry.split_once('\t') else {
            continue;
        };
        let parts: Vec<&str> = meta.split_whitespace().collect();
        if parts.len() != 3 || parts[1] != "blob" || parts[0] == "120000" {
            continue;
        }
        let lower = path.to_lowercase();
        let wanted = [".sqlx", ".sql", ".js"].iter().any(|s| lower.ends_with(s))
            || CONFIG_FILES.contains(&path);
        if !wanted || format!("/{path}").contains("/node_modules/") {
            continue;
        }
        if unsafe_checkout_path(path) {
            skipped.push(path.to_string());
            continue;
        }
        blobs.insert(path.to_string(), parts[2].to_string());
    }
    Ok((blobs, skipped))
}

/// Read blobs with one `git cat-file --batch`.
pub fn read_blobs(
    repository: &Path,
    blobs: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, Vec<u8>>> {
    read_blobs_with(&GitOptions::default(), repository, blobs)
}

/// [`read_blobs`] with the settings of one operation.
pub fn read_blobs_with(
    options: &GitOptions,
    repository: &Path,
    blobs: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, Vec<u8>>> {
    let input: String = blobs.values().map(|id| format!("{id}\n")).collect();
    let out = git_with(
        options,
        &["cat-file", "--batch"],
        Some(repository),
        Some(input.as_bytes()),
    )?;
    let mut result = BTreeMap::new();
    let mut position = 0usize;
    for name in blobs.keys() {
        let end = out[position..]
            .iter()
            .position(|b| *b == b'\n')
            .map(|i| position + i)
            .ok_or_else(|| {
                PipelineError::Git(format!("Could not read {name} from the repository"))
            })?;
        let header = String::from_utf8_lossy(&out[position..end]).to_string();
        let fields: Vec<&str> = header.split_whitespace().collect();
        if fields.len() != 3 || fields[1] != "blob" {
            return Err(PipelineError::Git(format!(
                "Could not read {name} from the repository"
            )));
        }
        let size: usize = fields[2].parse().map_err(|_| {
            PipelineError::Git(format!("Could not read {name} from the repository"))
        })?;
        let start = end + 1;
        let stop = (start + size).min(out.len());
        result.insert(name.clone(), out[start..stop].to_vec());
        position = stop + 1;
    }
    Ok(result)
}

/// What a git load read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FetchedProject {
    pub repository: String,
    pub branch: String,
    pub commit: String,
    pub files: BTreeMap<String, Vec<u8>>,
    /// Paths skipped because they cannot be written safely.
    pub skipped: Vec<String>,
    pub note: Option<String>,
}

/// Read a tree-ish of a local repository (no working tree needed).
pub fn read_repository(repository: &Path, treeish: &str) -> Result<FetchedProject> {
    read_repository_with(&GitOptions::default(), repository, treeish)
}

/// [`read_repository`] with the settings of one operation.
pub fn read_repository_with(
    options: &GitOptions,
    repository: &Path,
    treeish: &str,
) -> Result<FetchedProject> {
    let (blobs, skipped) = tree_blobs_with(options, repository, treeish)?;
    if !blobs.keys().any(|p| {
        let lower = p.to_lowercase();
        let name = p.rsplit('/').next().unwrap_or(p);
        CONFIG_FILES.contains(&name)
            || lower.ends_with(".sqlx")
            || lower.ends_with(".sql")
            || lower.ends_with(".js")
    }) {
        return Err(PipelineError::Git(
            "This repository does not appear to contain any SQL or Dataform project files (.sql, .sqlx, .js, or workflow_settings.yaml)".into(),
        ));
    }
    if blobs.len() > MAX_FILES {
        return Err(PipelineError::Git(format!(
            "Project has {} SQL files; loading is limited to {MAX_FILES}",
            blobs.len()
        )));
    }
    let files = read_blobs_with(options, repository, &blobs)?;
    if files.values().map(Vec::len).sum::<usize>() > MAX_TOTAL_BYTES {
        return Err(PipelineError::Git("Project is too large to load".into()));
    }
    let branch =
        git_text(options, &["rev-parse", "--abbrev-ref", "HEAD"], repository).unwrap_or_default();
    let commit = git_text(options, &["rev-parse", "--short", treeish], repository)
        .unwrap_or_else(|_| treeish.to_string());
    Ok(FetchedProject {
        repository: repository
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default(),
        branch,
        commit,
        files,
        skipped,
        note: None,
    })
}

/// Fetch a remote (cached) and read its HEAD. An SSH remote that fails is retried over https.
pub fn fetch_project(remote: &str, branch: Option<&str>, refresh: bool) -> Result<FetchedProject> {
    fetch_project_with(&GitOptions::default(), remote, branch, refresh)
}

/// [`fetch_project`] with the settings of one operation (a blocked SSH command, a trace).
pub fn fetch_project_with(
    options: &GitOptions,
    remote: &str,
    branch: Option<&str>,
    refresh: bool,
) -> Result<FetchedProject> {
    let remote = parse_remote(remote)?;
    let attempt = |remote: &str| -> Result<FetchedProject> {
        let checkout = sync_with(options, remote, branch, refresh)?;
        let mut project = read_repository_with(options, &checkout, "HEAD")?;
        let name = Regex::new(r"(?:\.git)?[/\\]?$")
            .expect("valid regex")
            .replace(remote, "")
            .to_string();
        project.repository = name
            .rsplit(['/', '\\', ':'])
            .next()
            .unwrap_or(remote)
            .to_string();
        Ok(project)
    };
    match attempt(&remote) {
        Ok(p) => Ok(p),
        Err(error) => {
            let ssh_failed = error.to_string().to_lowercase().contains("ssh")
                || error.to_string().contains("port 22");
            match https_equivalent(&remote).filter(|_| ssh_failed) {
                Some(https) => {
                    let mut p = attempt(&https).map_err(|second| {
                        PipelineError::Git(format!(
                            "{error}\n\nAlso tried over https ({https}): {second}"
                        ))
                    })?;
                    p.note = Some(format!(
                        "Loaded over https ({https}) because SSH did not work for {remote}."
                    ));
                    Ok(p)
                }
                None => Err(error),
            }
        }
    }
}

/// Load a pipeline from a fetched project's files.
pub fn pipeline_from_fetched(project: &FetchedProject, options: &LoadOptions) -> Pipeline {
    let mut pipeline = load_from_bytes(project.files.clone(), options);
    for path in &project.skipped {
        pipeline
            .diagnostics
            .push(crate::types::PipelineDiagnostic::new(
                path.clone(),
                "path_rejected",
                "a path that cannot be written safely; asset was skipped",
            ));
    }
    pipeline
}

/// Fetch a remote and load it.
pub fn load_from_git(
    remote: &str,
    branch: Option<&str>,
    refresh: bool,
    options: &LoadOptions,
) -> Result<(Pipeline, FetchedProject)> {
    let project = fetch_project(remote, branch, refresh)?;
    Ok((pipeline_from_fetched(&project, options), project))
}

// ------------------------------------------------------------------------ snapshots

/// Bumped when a saved snapshot can no longer be read the same way.
pub const CACHE_VERSION: &str = "1";

/// The content key of a set of files: the same files always give the same key.
pub fn content_key<T: AsRef<[u8]>>(files: &BTreeMap<String, T>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(CACHE_VERSION.as_bytes());
    hasher.update(kumosql_core::VERSION.as_bytes());
    for (path, data) in files {
        hasher.update(path.as_bytes());
        hasher.update([0]);
        hasher.update(Sha256::digest(data.as_ref()));
    }
    hex::encode(hasher.finalize())[..32].to_string()
}

#[derive(Serialize, Deserialize)]
struct Snapshot<T> {
    version: String,
    kumosql: String,
    value: T,
}

/// Parse-cache and graph-cache JSON snapshots in one folder.
#[derive(Debug, Clone)]
pub struct SnapshotStore {
    pub dir: PathBuf,
    /// Snapshots kept per kind; older ones are deleted.
    pub keep: usize,
}

impl Default for SnapshotStore {
    fn default() -> Self {
        SnapshotStore {
            dir: kumosql_core::paths::data_dir().join("snapshots"),
            keep: 12,
        }
    }
}

impl SnapshotStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        SnapshotStore {
            dir: dir.into(),
            keep: 12,
        }
    }

    fn file(&self, kind: &str, key: &str) -> Result<PathBuf> {
        if !key.chars().all(|c| c.is_ascii_hexdigit()) || key.is_empty() || key.len() > 64 {
            return Err(PipelineError::Invalid(
                "a snapshot key must be hexadecimal".into(),
            ));
        }
        Ok(self.dir.join(format!("{kind}-{key}.json")))
    }

    fn save<T: Serialize>(&self, kind: &str, key: &str, value: &T) -> Result<PathBuf> {
        let path = self.file(kind, key)?;
        kumosql_core::fs_paths::create_dir_all(&self.dir)?;
        let snapshot = Snapshot {
            version: CACHE_VERSION.into(),
            kumosql: kumosql_core::VERSION.into(),
            value,
        };
        let tmp = path.with_extension("json.tmp");
        kumosql_core::fs_paths::write(&tmp, serde_json::to_vec(&snapshot)?)?;
        kumosql_core::fs_paths::rename(&tmp, &path)?;
        self.prune(kind);
        Ok(path)
    }

    fn load<T: for<'de> Deserialize<'de>>(&self, kind: &str, key: &str) -> Option<T> {
        let bytes = kumosql_core::fs_paths::read(self.file(kind, key).ok()?).ok()?;
        let snapshot: Snapshot<T> = serde_json::from_slice(&bytes).ok()?;
        (snapshot.version == CACHE_VERSION && snapshot.kumosql == kumosql_core::VERSION)
            .then_some(snapshot.value)
    }

    fn prune(&self, kind: &str) {
        let Ok(entries) = kumosql_core::fs_paths::read_dir(&self.dir) else {
            return;
        };
        let mut found: Vec<(std::time::SystemTime, PathBuf)> = entries
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(&format!("{kind}-"))
            })
            .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
            .collect();
        found.sort();
        while found.len() > self.keep {
            let (_, path) = found.remove(0);
            let _ = kumosql_core::fs_paths::remove_file(path);
        }
    }

    /// Save a parsed project (its analysis is recomputed on load).
    pub fn save_pipeline(&self, key: &str, pipeline: &Pipeline) -> Result<PathBuf> {
        self.save("parse", key, pipeline)
    }

    /// A saved project, when its snapshot exists and matches this version.
    pub fn load_pipeline(&self, key: &str) -> Option<Pipeline> {
        self.load("parse", key)
    }

    pub fn save_graph(&self, key: &str, graph: &GraphResult) -> Result<PathBuf> {
        self.save("graph", key, graph)
    }

    pub fn load_graph(&self, key: &str) -> Option<GraphResult> {
        self.load("graph", key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remotes_and_branches_are_validated() {
        assert!(parse_remote("https://github.com/o/r.git").is_ok());
        assert!(parse_remote("git@github.com:o/r.git").is_ok());
        assert!(parse_remote("ssh://git@github.com/o/r.git").is_ok());
        assert!(parse_remote("https://user:token@github.com/o/r.git").is_err());
        assert!(parse_remote("https://token@github.com/o/r.git").is_err());
        assert!(parse_remote("https://github.com/o/r.git?x=1").is_err());
        assert!(parse_remote("--upload-pack=evil").is_err());
        assert!(parse_remote("ext::sh -c evil").is_err());
        assert!(parse_remote("").is_err());
        assert_eq!(parse_branch(Some("main")).unwrap().as_deref(), Some("main"));
        assert_eq!(parse_branch(None).unwrap(), None);
        assert!(parse_branch(Some("../x")).is_err());
        assert!(parse_branch(Some("-x")).is_err());
    }

    #[test]
    fn https_fallback_and_sanitizing() {
        assert_eq!(
            https_equivalent("git@github.com:o/r.git").as_deref(),
            Some("https://github.com/o/r.git")
        );
        assert_eq!(
            https_equivalent("ssh://git@github.com/o/r.git").as_deref(),
            Some("https://github.com/o/r.git")
        );
        assert_eq!(https_equivalent("https://github.com/o/r.git"), None);
        assert_eq!(
            sanitize_credentials("fatal: https://u:p@host/x"),
            "fatal: https://host/x"
        );
        assert!(unsafe_checkout_path("a/CON.sqlx"));
        assert!(unsafe_checkout_path("a\\b.sqlx"));
        assert!(!unsafe_checkout_path("definitions/a.sqlx"));
    }

    #[test]
    fn content_keys_are_stable() {
        let mut a = BTreeMap::new();
        a.insert("x.sql".to_string(), b"SELECT 1".to_vec());
        let k1 = content_key(&a);
        assert_eq!(k1, content_key(&a));
        a.insert("y.sql".to_string(), b"SELECT 2".to_vec());
        assert_ne!(k1, content_key(&a));
    }
}
