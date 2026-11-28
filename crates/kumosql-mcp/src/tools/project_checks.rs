//! `project_checks`: what is wrong with the repository itself, before any warehouse is asked?
//!
//! The checks of `kumosql-pipeline` that need only the loaded project, each a group with its
//! count, examples, what it means and its fix: `declared_and_built`, `disabled_read_by_enabled`,
//! `declared_in_several_datasets` and `defined_twice`, plus the loader's own diagnostics. The answer
//! always says that the deployed state is not read.

use std::collections::BTreeMap;

use kumosql_pipeline::project_checks::{summarize_checks, CHECKS};

use crate::answer::{clip, Answer, Listing, ToolError};
use crate::json::J;
use crate::project::Project;
use crate::registry::{choice, Args, Tool};

pub fn tool() -> Tool {
    let mut names: Vec<&'static str> = CHECKS.iter().map(|(code, _, _)| *code).collect();
    names.push("loader_diagnostics");
    Tool {
        name: "project_checks",
        title: "Check the repository",
        description: "What is wrong with the repository itself, before any warehouse is asked? From the loaded project only: a name declared \
as a source and also built, a disabled model an enabled one reads, one table name declared in several datasets, two files publishing \
the same table, and what the loader could not read. Each group has its count, examples and fix. The deployed state is not read.",
        properties: vec![(
            "check",
            choice(&names, "Only this check, with up to 20 examples (default: every check that found something)."),
        )],
        required: &[],
        open_world: false,
        run,
    }
}

fn run(p: &Project, args: &Args) -> Result<Answer, ToolError> {
    let wanted = args.str("check");
    let mut groups: Vec<J> = Vec::new();
    let mut total = 0;
    if wanted != Some("loader_diagnostics") {
        for summary in summarize_checks(&p.pipeline, wanted) {
            total += summary.count;
            groups.push(crate::obj! {
                "check" => summary.check.as_str(),
                "count" => summary.count,
                "what" => summary.what.as_str(),
                "examples" => summary.examples.iter().map(|e| clip(e, 150)).collect::<Vec<_>>(),
                "fix" => clip(&summary.fix, 200),
            });
        }
    }
    // the loader's own diagnostics: what it could not read
    let mut diagnostics: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for d in p.pipeline.all_diagnostics() {
        diagnostics
            .entry(d.code.clone())
            .or_default()
            .push(if d.model.is_empty() {
                clip(&d.message, 140)
            } else {
                clip(&format!("{}: {}", d.model, d.message), 140)
            });
    }
    let limit = if wanted.is_some() { 20 } else { 3 };
    if wanted.is_none() || wanted == Some("loader_diagnostics") {
        let mut ordered: Vec<(String, Vec<String>)> = diagnostics.into_iter().collect();
        ordered.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.cmp(&b.0)));
        for (code, items) in ordered {
            total += items.len();
            groups.push(crate::obj! {
                "check" => "loader_diagnostics",
                "code" => code.as_str(),
                "count" => items.len(),
                "what" => crate::reasons::explain(&code),
                "examples" => items.into_iter().take(limit).collect::<Vec<_>>(),
                "fix" => "Open the file named in the example; what the loader cannot read is left out of every answer that needs it.",
            });
        }
    }
    let mut answer = Answer::new(if groups.is_empty() {
        match wanted {
            Some(check) => format!("No finding for {check}: the repository is consistent as far as this check sees."),
            None => "No problem found in the repository itself (declarations, disabled models, duplicate definitions).".into(),
        }
    } else {
        format!(
            "{total} finding{} in {} group{}; each group names its fix.",
            crate::answer::plural(total),
            groups.len(),
            crate::answer::plural(groups.len())
        )
    });
    answer.count("findings", total);
    answer.count("groups", groups.len());
    answer.count("models", p.pipeline.models.len());
    answer.count("sources", p.pipeline.sources.len());
    answer.list("groups", Listing::new(groups).primary().keep(1));
    answer.unknown(
        "the deployed state",
        "not read: a table that was never built, is older than its model or has another partitioning is not visible without a warehouse or a schema snapshot (deployed_status compares one table with the snapshot)",
    );
    answer.next("describe_table table=... shows the project_check line of a table concerned; check_query lists them for a draft that reads such tables.");
    Ok(answer)
}
