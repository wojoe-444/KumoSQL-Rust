//! Read-only browsing of public Dataform projects hosted on GitHub (`/api/github/*`).
//!
//! GitHub is contacted only when a request asks for a repository or one of its files, through a
//! [`GitHubTransport`] the server was given (the real HTTPS one with the `network` feature, a fake
//! in tests). Only `https://github.com/owner/repository` URLs are accepted.

use base64::Engine;
use serde_json::{json, Value};

/// GitHub's REST API.
pub const API: &str = "https://api.github.com";
pub const MAX_RESPONSE_BYTES: usize = 12 * 1024 * 1024;
pub const MAX_FILE_BYTES: usize = 5 * 1024 * 1024;
pub const MAX_PROJECT_FILES: usize = 100;
pub const CONFIG_NAMES: &[&str] = &[
    "workflow_settings.yaml",
    "workflow_settings.yml",
    "dataform.json",
];

/// Fetch one JSON document from the GitHub API. Errors are messages for people.
pub trait GitHubTransport: Send + Sync {
    fn get_json(&self, url: &str) -> Result<Value, String>;
}

/// The real transport: unauthenticated HTTPS requests with a generic client name.
#[cfg(feature = "network")]
pub struct ReqwestGitHub {
    client: reqwest::blocking::Client,
}

#[cfg(feature = "network")]
impl ReqwestGitHub {
    pub fn new() -> Result<Self, String> {
        reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(15))
            .user_agent("KumoSQL")
            .build()
            .map(|client| ReqwestGitHub { client })
            .map_err(|e| e.to_string())
    }
}

#[cfg(feature = "network")]
impl GitHubTransport for ReqwestGitHub {
    fn get_json(&self, url: &str) -> Result<Value, String> {
        let response = self
            .client
            .get(url)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .send()
            .map_err(|_| {
                "Could not reach GitHub; check your connection and try again".to_string()
            })?;
        let status = response.status().as_u16();
        match status {
            200..=299 => {}
            404 => {
                return Err("Repository or file was not found, or the repository is private".into())
            }
            403 | 429 => return Err("GitHub API rate limit reached; try again later".into()),
            other => return Err(format!("GitHub returned HTTP {other}")),
        }
        let bytes = response.bytes().map_err(|_| {
            "Could not reach GitHub; check your connection and try again".to_string()
        })?;
        if bytes.len() > MAX_RESPONSE_BYTES {
            return Err("GitHub response is too large to browse".into());
        }
        serde_json::from_slice(&bytes).map_err(|_| "GitHub returned an invalid response".into())
    }
}

fn valid_segment(text: &str) -> bool {
    !text.is_empty()
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

/// `(owner, repository)` of a GitHub repository root URL; other hosts and URL forms are refused.
pub fn parse_repo_url(value: &Value) -> Result<(String, String), String> {
    let refuse = || "Use a repository URL like https://github.com/owner/repository".to_string();
    let Some(text) = value.as_str() else {
        return Err("Enter a GitHub repository URL".into());
    };
    if text.len() > 2048 {
        return Err("Enter a GitHub repository URL".into());
    }
    let parsed = url::Url::parse(text.trim()).map_err(|_| refuse())?;
    if parsed.scheme() != "https"
        || parsed.host_str() != Some("github.com")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.port().is_some_and(|p| p != 443)
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(refuse());
    }
    let path = parsed.path().trim_end_matches('/');
    let parts: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    let [owner, repo] = parts.as_slice() else {
        return Err(refuse());
    };
    let repo = repo.strip_suffix(".git").unwrap_or(repo);
    if !valid_segment(owner) || !valid_segment(repo) {
        return Err(refuse());
    }
    Ok((owner.to_string(), repo.to_string()))
}

fn quote(text: &str, keep_slash: bool) -> String {
    let mut out = String::new();
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) || (keep_slash && b == b'/') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `POST /api/github/connect`: the SQLX files of a public repository's default branch.
pub fn connect(github: &dyn GitHubTransport, url: &Value) -> Result<Value, String> {
    let (owner, repo) = parse_repo_url(url)?;
    let root = format!(
        "{API}/repos/{}/{}",
        quote(&owner, false),
        quote(&repo, false)
    );
    let details = github.get_json(&root)?;
    let Some(branch) = details["default_branch"].as_str().filter(|b| !b.is_empty()) else {
        return Err("GitHub repository has no default branch".into());
    };
    let tree = github.get_json(&format!(
        "{root}/git/trees/{}?recursive=1",
        quote(branch, false)
    ))?;
    if tree["truncated"] == true {
        return Err("Repository is too large to browse in one pass".into());
    }
    let Some(entries) = tree["tree"].as_array() else {
        return Err("GitHub returned an invalid repository tree".into());
    };
    let paths_of = |kind: &str| -> Vec<String> {
        entries
            .iter()
            .filter(|e| kind.is_empty() || e["type"] == kind)
            .filter_map(|e| e["path"].as_str().map(str::to_string))
            .collect()
    };
    let all = paths_of("");
    let mut files: Vec<String> = paths_of("blob")
        .into_iter()
        .filter(|p| p.to_lowercase().ends_with(".sqlx"))
        .collect();
    files.sort_by_key(|p| p.to_lowercase());
    if !all.iter().any(|p| CONFIG_NAMES.contains(&p.as_str())) {
        return Err("This repository does not appear to be a Dataform project (no workflow_settings.yaml or dataform.json at its root)".into());
    }
    if files.is_empty() {
        return Err("Dataform project found, but it contains no .sqlx files".into());
    }
    let config: Vec<&str> = CONFIG_NAMES
        .iter()
        .copied()
        .filter(|name| all.iter().any(|p| p == name))
        .collect();
    Ok(json!({
        "repository": details["full_name"].as_str().map(str::to_string).unwrap_or(format!("{owner}/{repo}")),
        "branch": branch,
        "files": files,
        "config": config,
    }))
}

fn read_any(
    github: &dyn GitHubTransport,
    url: &Value,
    branch: &Value,
    path: &Value,
) -> Result<Value, String> {
    let (owner, repo) = parse_repo_url(url)?;
    let Some(branch) = branch.as_str().filter(|b| !b.is_empty() && b.len() <= 255) else {
        return Err("Invalid branch".into());
    };
    let Some(path) = path.as_str().filter(|p| p.len() <= 2048) else {
        return Err("Choose a .sqlx file from the repository".into());
    };
    if path.starts_with('/') || path.split('/').any(|p| p == "..") || path.contains('\\') {
        return Err("Invalid repository file path".into());
    }
    let address = format!(
        "{API}/repos/{}/{}/contents/{}?ref={}",
        quote(&owner, false),
        quote(&repo, false),
        quote(path, true),
        quote(branch, false)
    );
    let payload = github.get_json(&address)?;
    if payload["type"] != "file" {
        return Err("GitHub did not return a file".into());
    }
    let Some(content) = payload["content"].as_str() else {
        return Err("GitHub only returns file contents up to 1 MB through this endpoint".into());
    };
    let compact: String = content.chars().filter(|c| !c.is_whitespace()).collect();
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(compact)
        .map_err(|_| "The selected file is not valid UTF-8 text".to_string())?;
    let text = String::from_utf8(bytes)
        .map_err(|_| "The selected file is not valid UTF-8 text".to_string())?;
    if text.len() > MAX_FILE_BYTES {
        return Err("The selected file is larger than 5 MB".into());
    }
    Ok(json!({"path": path, "content": text}))
}

/// `POST /api/github/file`: one tracked SQLX file of a connected public repository.
pub fn read_file(
    github: &dyn GitHubTransport,
    url: &Value,
    branch: &Value,
    path: &Value,
) -> Result<Value, String> {
    if !path
        .as_str()
        .is_some_and(|p| p.to_lowercase().ends_with(".sqlx"))
    {
        return Err("Choose a .sqlx file from the repository".into());
    }
    read_any(github, url, branch, path)
}

/// Every SQLX file (and the root Dataform config) of a public repository, for loading as a
/// project; projects over [`MAX_PROJECT_FILES`] files are refused rather than loaded partially.
pub fn fetch_project(
    github: &dyn GitHubTransport,
    url: &Value,
) -> Result<(String, String, serde_json::Map<String, Value>), String> {
    let listing = connect(github, url)?;
    let files: Vec<String> = listing["files"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    if files.len() > MAX_PROJECT_FILES {
        return Err(format!(
            "Project has {} SQLX files; loading is limited to {MAX_PROJECT_FILES}",
            files.len()
        ));
    }
    let branch = listing["branch"].clone();
    let mut out = serde_json::Map::new();
    for path in listing["config"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .chain(files)
    {
        let file = read_any(github, url, &branch, &json!(path))?;
        out.insert(path, file["content"].clone());
    }
    Ok((
        listing["repository"].as_str().unwrap_or("").to_string(),
        branch.as_str().unwrap_or("").to_string(),
        out,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    struct Fake(BTreeMap<String, Value>);

    impl GitHubTransport for Fake {
        fn get_json(&self, url: &str) -> Result<Value, String> {
            self.0
                .get(url)
                .cloned()
                .ok_or_else(|| format!("unexpected request {url}"))
        }
    }

    fn fake() -> Fake {
        let mut map = BTreeMap::new();
        map.insert(
            format!("{API}/repos/o/r"),
            json!({"default_branch": "main", "full_name": "o/r"}),
        );
        map.insert(
            format!("{API}/repos/o/r/git/trees/main?recursive=1"),
            json!({"tree": [
                {"path": "workflow_settings.yaml", "type": "blob"},
                {"path": "definitions/b.sqlx", "type": "blob"},
                {"path": "definitions/A.sqlx", "type": "blob"},
                {"path": "definitions", "type": "tree"},
            ]}),
        );
        let encode = |t: &str| base64::engine::general_purpose::STANDARD.encode(t);
        map.insert(
            format!("{API}/repos/o/r/contents/definitions/A.sqlx?ref=main"),
            json!({"type": "file", "content": encode("SELECT 1 AS a")}),
        );
        map.insert(
            format!("{API}/repos/o/r/contents/definitions/b.sqlx?ref=main"),
            json!({"type": "file", "content": encode("SELECT 2 AS b")}),
        );
        map.insert(
            format!("{API}/repos/o/r/contents/workflow_settings.yaml?ref=main"),
            json!({"type": "file", "content": encode("defaultProject: p\ndefaultDataset: d\n")}),
        );
        Fake(map)
    }

    #[test]
    fn urls_must_be_github_repository_roots() {
        assert_eq!(
            parse_repo_url(&json!("https://github.com/o/r.git")).unwrap(),
            ("o".into(), "r".into())
        );
        for bad in [
            "http://github.com/o/r",
            "https://gitlab.com/o/r",
            "https://user@github.com/o/r",
            "https://github.com/o/r/tree/main",
            "https://github.com/o/r?x=1",
            "https://github.com:8443/o/r",
        ] {
            assert!(parse_repo_url(&json!(bad)).is_err(), "{bad}");
        }
        assert!(parse_repo_url(&json!(5)).is_err());
    }

    #[test]
    fn connect_lists_sqlx_files_and_reads_them() {
        let github = fake();
        let listing = connect(&github, &json!("https://github.com/o/r")).unwrap();
        assert_eq!(
            listing["files"],
            json!(["definitions/A.sqlx", "definitions/b.sqlx"])
        );
        assert_eq!(listing["config"], json!(["workflow_settings.yaml"]));
        let file = read_file(
            &github,
            &json!("https://github.com/o/r"),
            &json!("main"),
            &json!("definitions/A.sqlx"),
        )
        .unwrap();
        assert_eq!(file["content"], "SELECT 1 AS a");
        assert!(read_file(
            &github,
            &json!("https://github.com/o/r"),
            &json!("main"),
            &json!("x.txt")
        )
        .is_err());
        assert!(read_file(
            &github,
            &json!("https://github.com/o/r"),
            &json!("main"),
            &json!("../x.sqlx")
        )
        .is_err());
        let (repository, branch, files) =
            fetch_project(&github, &json!("https://github.com/o/r")).unwrap();
        assert_eq!(
            (repository.as_str(), branch.as_str(), files.len()),
            ("o/r", "main", 3)
        );
    }
}
