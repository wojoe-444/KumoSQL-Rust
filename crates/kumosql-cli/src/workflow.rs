//! `workflow-configs`: the Dataform workflow configurations (production schedules) of the Dataform
//! repository linked to a git remote.
//!
//! Offline from a saved `workflowConfigs` listing (`--from-json`), or from the Dataform API, which
//! is contacted only when at least one `--project` is given.

use std::path::PathBuf;
use std::sync::Arc;

use clap::Args;
use kumosql_pipeline::workflow_configs::{
    norm_git_url, parse_workflow_configs, short, WorkflowConfig,
};
use serde_json::{json, Value};

use crate::common::{emit, emit_json, fail, read_json, Failure, OrFail, Outcome, ERROR, OK};

const API: &str = "https://dataform.googleapis.com/v1beta1";
const SCOPE: &str = "https://www.googleapis.com/auth/cloud-platform";
const DEFAULT_LOCATION: &str = "us-central1";

/// The columns of the CSV export (and the keys of each JSON row).
pub const COLUMNS: [&str; 12] = [
    "REPO",
    "WORKFLOW_CONFIGURATION",
    "TAGS",
    "SPECIFIC_ACTIONS",
    "INCLUDE_DEPENDENCIES",
    "INCLUDE_DEPENDENTS",
    "CRON_SCHEDULE",
    "TIME_ZONE",
    "DISABLED",
    "RELEASE_CONFIGURATION",
    "ACTIVE_PRODUCTION",
    "UPDATED_TS",
];

#[derive(Args, Debug)]
pub struct WorkflowArgs {
    /// The git remote of the Dataform repository, e.g. https://github.com/org/repo (SSH and https forms are equal).
    pub github_url: String,
    /// Google Cloud project to search for the Dataform repository; repeatable. Giving one is the opt-in to call the Dataform API.
    #[arg(long = "project", value_name = "PROJECT")]
    pub projects: Vec<String>,
    /// Dataform location (default: the saved default, else us-central1).
    #[arg(long)]
    pub location: Option<String>,
    /// Read a saved Dataform `workflowConfigs` listing (the API's JSON) instead of calling the API.
    #[arg(long, value_name = "FILE", conflicts_with = "projects")]
    pub from_json: Option<PathBuf>,
    /// With --from-json: the Dataform repository name the listing belongs to (default: the last part of the git URL).
    #[arg(long, requires = "from_json")]
    pub repo: Option<String>,
    /// The release configuration whose schedules count as production.
    #[arg(long, default_value = "production")]
    pub production_release: String,
    /// Write rows to this CSV file instead of printing JSON.
    #[arg(long, value_name = "FILE")]
    pub csv: Option<PathBuf>,
}

fn valid_project(text: &str) -> bool {
    let b = text.as_bytes();
    (1..=100).contains(&b.len())
        && b[0].is_ascii_alphabetic()
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || b".:_-".contains(c))
}

fn valid_location(text: &str) -> bool {
    let b = text.as_bytes();
    (2..=41).contains(&b.len())
        && b[0].is_ascii_lowercase()
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

/// A query-string value with everything but RFC 3986 unreserved characters percent-encoded.
fn percent_encode(text: &str) -> String {
    let mut out = String::new();
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn row(config: &WorkflowConfig) -> Value {
    let joined = |items: &[String]| {
        if items.is_empty() {
            Value::Null
        } else {
            json!(items.join(", "))
        }
    };
    json!({
        "REPO": config.repo,
        "WORKFLOW_CONFIGURATION": config.name,
        "TAGS": joined(&config.tags),
        "SPECIFIC_ACTIONS": joined(&config.targets),
        "INCLUDE_DEPENDENCIES": config.include_dependencies,
        "INCLUDE_DEPENDENTS": config.include_dependents,
        "CRON_SCHEDULE": config.cron,
        "TIME_ZONE": config.time_zone,
        "DISABLED": config.disabled,
        "RELEASE_CONFIGURATION": config.release_config,
        "ACTIVE_PRODUCTION": config.active_production,
        "UPDATED_TS": config.updated,
    })
}

fn to_csv(rows: &[Value]) -> Result<String, Failure> {
    let mut writer = csv::WriterBuilder::new()
        .terminator(csv::Terminator::Any(b'\n'))
        .from_writer(Vec::new());
    writer.write_record(COLUMNS).or_fail("csv")?;
    for r in rows {
        let cells: Vec<String> = COLUMNS
            .iter()
            .map(|c| match &r[*c] {
                Value::Null => String::new(),
                Value::String(s) => s.clone(),
                Value::Bool(b) => if *b { "True" } else { "False" }.to_string(),
                other => other.to_string(),
            })
            .collect();
        writer.write_record(&cells).or_fail("csv")?;
    }
    let bytes = writer.into_inner().map_err(|e| fail(e.to_string()))?;
    String::from_utf8(bytes).or_fail("csv")
}

struct Dataform {
    transport: Arc<dyn kumosql_bq::BqTransport>,
    auth: kumosql_bq::Authenticator,
}

impl Dataform {
    fn open() -> Result<Self, Failure> {
        let transport: Arc<dyn kumosql_bq::BqTransport> = Arc::new(
            kumosql_bq::ReqwestTransport::new()
                .map_err(|e| fail(format!("the HTTPS transport is unavailable: {e}")))?,
        );
        let auth = kumosql_bq::Authenticator::new(transport.clone()).with_scope(SCOPE);
        Ok(Dataform { transport, auth })
    }

    fn get(&self, url: &str) -> Result<Value, String> {
        use kumosql_bq::TokenProvider;
        let token = self.auth.token().map_err(|e| e.to_string())?;
        let headers = vec![("Authorization".to_string(), format!("Bearer {token}"))];
        let response = self
            .transport
            .get_json(url, &headers)
            .map_err(|e| e.to_string().replace("BigQuery", "Dataform"))?;
        if response.is_error() {
            return Err(match response.error_message() {
                Some(m) => format!("Dataform returned HTTP {}: {m}", response.status),
                None => format!("Dataform returned HTTP {}", response.status),
            });
        }
        Ok(response.body)
    }

    /// Follow `nextPageToken` until the listing is exhausted.
    fn list_all(&self, url: &str, key: &str) -> Result<Vec<Value>, String> {
        let mut items = Vec::new();
        let mut token = String::new();
        loop {
            let page = if token.is_empty() {
                format!("{url}?pageSize=1000")
            } else {
                format!("{url}?pageSize=1000&pageToken={}", percent_encode(&token))
            };
            let body = self.get(&page)?;
            items.extend(body[key].as_array().cloned().unwrap_or_default());
            token = body["nextPageToken"].as_str().unwrap_or("").to_string();
            if token.is_empty() {
                return Ok(items);
            }
        }
    }
}

pub fn workflow_configs(args: &WorkflowArgs) -> Outcome {
    let mut rows: Vec<Value> = Vec::new();
    let repositories: Vec<String>;
    if let Some(path) = &args.from_json {
        let listing = read_json(path, "--from-json")?;
        let repo = args
            .repo
            .clone()
            .unwrap_or_else(|| short(&norm_git_url(&args.github_url)));
        rows.extend(
            parse_workflow_configs(&listing, &repo, &args.production_release)
                .iter()
                .map(row),
        );
        repositories = vec![repo];
    } else {
        if args.projects.is_empty() {
            return Err(fail(
                "no projects to search: pass --project PROJECT (the opt-in to call the Dataform API), or --from-json FILE for a saved listing",
            ));
        }
        if let Some(p) = args.projects.iter().find(|p| !valid_project(p)) {
            return Err(fail(format!(
                "--project {p:?} is not a Google Cloud project id"
            )));
        }
        let location = match &args.location {
            Some(l) => l.clone(),
            None => {
                let state = kumosql_bq::StateStore::default_location();
                let saved = kumosql_ui::settings::default_location(&state);
                if saved.is_empty() {
                    DEFAULT_LOCATION.to_string()
                } else {
                    saved
                }
            }
        };
        if !valid_location(&location) {
            return Err(fail(format!(
                "--location {location:?} is not a Dataform location"
            )));
        }
        let dataform = Dataform::open()?;
        let want = norm_git_url(&args.github_url);
        let mut matches = Vec::new();
        let mut warnings = Vec::new();
        for project in &args.projects {
            let parent = format!("{API}/projects/{project}/locations/{location}/repositories");
            match dataform.list_all(&parent, "repositories") {
                Ok(repos) => {
                    for repo in repos {
                        let remote = repo["gitRemoteSettings"]["url"].as_str().unwrap_or("");
                        if let Some(name) = repo["name"].as_str() {
                            if !remote.is_empty() && norm_git_url(remote) == want {
                                matches.push(name.to_string());
                            }
                        }
                    }
                }
                Err(e) => warnings.push(format!("{project}: {e}")),
            }
        }
        if matches.is_empty() && warnings.len() == args.projects.len() {
            return Err(fail(warnings.join("; ")));
        }
        for repo in &matches {
            match dataform.list_all(&format!("{API}/{repo}/workflowConfigs"), "workflowConfigs") {
                Ok(items) => rows.extend(
                    parse_workflow_configs(
                        &json!({"workflowConfigs": items}),
                        repo,
                        &args.production_release,
                    )
                    .iter()
                    .map(row),
                ),
                Err(e) => warnings.push(format!("{}: {e}", short(repo))),
            }
        }
        for w in &warnings {
            eprintln!("warning: {w}");
        }
        repositories = matches.iter().map(|m| short(m)).collect();
    }
    if repositories.is_empty() {
        eprintln!(
            "No Dataform repository found with git remote {}",
            args.github_url
        );
        return Ok(ERROR);
    }
    eprintln!("Matched Dataform repositories: {}", repositories.join(", "));
    match &args.csv {
        Some(path) => {
            emit(&to_csv(&rows)?, Some(path))?;
            eprintln!("Wrote {} rows to {}", rows.len(), path.display());
        }
        None => emit_json(&Value::Array(rows), None)?,
    }
    Ok(OK)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_checked_before_they_reach_a_url() {
        assert!(valid_project("my-project-123"));
        assert!(!valid_project("bad/project"));
        assert!(valid_location("europe-west1"));
        assert!(!valid_location("EU?x=1"));
        assert_eq!(percent_encode("a+b/c=="), "a%2Bb%2Fc%3D%3D");
    }

    #[test]
    fn rows_export_as_csv_in_column_order() {
        let config = WorkflowConfig {
            repo: "repo".into(),
            name: "nightly".into(),
            cron: Some("0 3 * * *".into()),
            active_production: true,
            ..WorkflowConfig::default()
        };
        let text = to_csv(&[row(&config)]).unwrap();
        let mut lines = text.lines();
        assert_eq!(lines.next().unwrap(), COLUMNS.join(","));
        assert_eq!(
            lines.next().unwrap(),
            "repo,nightly,,,False,False,0 3 * * *,,False,,True,"
        );
    }
}
