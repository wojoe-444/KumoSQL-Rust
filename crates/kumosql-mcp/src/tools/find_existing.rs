//! `find_existing`: does a table for this already exist, or one I can roll up?
//!
//! With `table` or `sql` it compares what the table (or a proposed query) means, at which grain
//! and over which rows, with every other table (`found`, `rollup_possible`, `none_found` or
//! `cannot_tell`, naming what blocks the comparison). With `expression` it finds every model that
//! computes one SQL expression or CASE ladder, grouped into variants with what differs.

use std::collections::BTreeMap;

use kumosql_analysis::expression_search::{self, Group};
use kumosql_analysis::overlap::{find_overlaps, OverlapOptions, OverlapTarget};
use kumosql_analysis::rollups::{find_rollups, RollupOptions, RollupTarget};
use kumosql_analysis::TableProfile;

use crate::answer::{clip, group_unknown, plural, Answer, Listing, ToolError};
use crate::json::J;
use crate::project::Project;
use crate::reasons::{bare, explain};
use crate::registry::{string, Args, Tool};
use crate::tools::PAGE;

const MAX_SQL: usize = 50_000;
const MAX_EXPRESSION: usize = 5000;
const MODELS_SHOWN: usize = 8;
const OTHER_GROUPS: usize = 3;

pub fn tool() -> Tool {
    Tool {
        name: "find_existing",
        title: "Find an existing table",
        description: "Does a table for this already exist, or one I can roll up? Compares what a table of the project (or a proposed query) \
means, at which grain and over which rows, with every other table. When nothing can be compared it says so in a few lines and names \
what blocks the comparison. With expression=... it instead finds every model that computes a SQL expression or CASE ladder, as copies \
grouped into variants with what differs. With term=... it lists every definition of one column name (a business term such as revenue) \
across models and Malloy fields, and how they differ.",
        properties: vec![
            ("table", string("A table of the project to look for duplicates and roll-up sources of.")),
            ("sql", string("Or a proposed SELECT query, written against the project's tables.")),
            (
                "expression",
                string("Or one SQL expression or CASE ladder: which models compute it, grouped into variants with what differs (alias, qualifier, spacing and, where order cannot matter, branch order are ignored)."),
            ),
            (
                "term",
                string("Or one column name, such as revenue: each distinct definition of it (meaning, row filters, grain, tables) and what differs between them, for example only a WHERE filter or a constant."),
            ),
        ],
        required: &[],
        open_world: false,
        run,
        assets: None,
    }
}

fn run(p: &Project, args: &Args) -> Result<Answer, ToolError> {
    let (table, sql, expression) = (args.str("table"), args.str("sql"), args.str("expression"));
    if let Some(term) = args.str("term") {
        if table.is_some() || sql.is_some() || expression.is_some() {
            return Err(
                ToolError::new("give exactly one of table, sql, expression and term")
                    .with_next("term: one column name to compare the definitions of."),
            );
        }
        return term_answer(p, term, args);
    }
    let given = [table.is_some(), sql.is_some(), expression.is_some()]
        .iter()
        .filter(|b| **b)
        .count();
    if given != 1 {
        return Err(ToolError::new("give exactly one of table, sql, expression and term")
            .with_next("table: a table of the project; sql: a proposed query; expression: a SQL expression or CASE ladder; term: a column name."));
    }
    if let Some(text) = expression {
        return find_expression(p, text, args);
    }
    if sql.is_some_and(|s| s.len() > MAX_SQL) {
        return Err(ToolError::new(
            "the query is too long (50,000 characters at most)",
        ));
    }
    let roles = p.roles();
    let declared = p.declared_grain();
    let (overlaps, rollups, subject) = match table {
        Some(text) => {
            let key = p.need_table(text)?;
            if !p.is_model(&key) {
                return Err(ToolError::new(format!(
                    "{key} is a source the project does not build"
                ))
                .with_next("Pass a model of the project, or a proposed query with sql."));
            }
            let overlaps = find_overlaps(
                &p.pipeline,
                OverlapTarget::Model(&key),
                &OverlapOptions {
                    roles: Some(roles),
                    declared_grain: Some(declared),
                    ..OverlapOptions::default()
                },
            )
            .map_err(|e| ToolError::new(e.to_string()))?;
            let rollups = find_rollups(
                &p.pipeline,
                RollupTarget::Model(&key),
                &RollupOptions {
                    roles: Some(roles),
                    declared_grain: Some(declared),
                    ..RollupOptions::default()
                },
            )
            .map_err(|e| ToolError::new(e.to_string()))?;
            (overlaps, rollups, bare(&key))
        }
        None => {
            let text = sql.unwrap_or_default();
            let (text, _) = crate::sqltext::expand_refs(p, text, None)?;
            let overlaps = find_overlaps(
                &p.pipeline,
                OverlapTarget::Sql(&text),
                &OverlapOptions {
                    roles: Some(roles),
                    declared_grain: Some(declared),
                    ..OverlapOptions::default()
                },
            )
            .map_err(|e| ToolError::new(e.to_string()))?;
            let rollups = find_rollups(
                &p.pipeline,
                RollupTarget::Sql(&text),
                &RollupOptions {
                    roles: Some(roles),
                    declared_grain: Some(declared),
                    ..RollupOptions::default()
                },
            )
            .map_err(|e| ToolError::new(e.to_string()))?;
            (overlaps, rollups, "the proposed query".to_string())
        }
    };
    let offset = args.offset();
    let mut skipped: Vec<(String, usize)> = overlaps
        .skipped
        .iter()
        .map(|(k, v)| (k.clone(), *v))
        .collect();
    skipped.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let skipped_total: usize = skipped.iter().map(|(_, n)| n).sum();
    let considered = overlaps.compared + skipped_total;
    let found: Vec<_> = overlaps
        .matches
        .iter()
        .filter(|m| m.kind != "unknown")
        .collect();
    let derivable: Vec<_> = rollups
        .rollups
        .iter()
        .filter(|r| r.derivability != "unknown")
        .collect();
    let blockers = target_blockers(&overlaps.target);

    let mut answer = Answer::new("");
    answer.count("tables_considered", considered);
    answer.count("compared", overlaps.compared);
    answer.count("skipped", skipped_total);
    if !skipped.is_empty() {
        let mut by_reason = J::map();
        for (reason, n) in &skipped {
            by_reason.insert(reason, *n);
        }
        answer.count("skipped_by_reason", by_reason);
    }
    if found.is_empty() && derivable.is_empty() && overlaps.compared == 0 {
        answer.summary = format!(
            "Cannot tell whether a table like {subject} exists: compared 0 of {considered} tables."
        );
        answer.field("verdict", "cannot_tell");
        if !blockers.is_empty() {
            answer.field("blocked_by", format!("{subject} itself: its grain or column meanings are unknown, so nothing can be compared with it"));
            for (what, reason) in blockers {
                answer.unknown(what, explain(&reason));
            }
            answer.next(match table {
                Some(t) => format!("describe_table table={t} lists which columns are unknown."),
                None => "Write the query over tables whose columns are known, or name a model with find_existing table=.".into(),
            });
        } else {
            answer.field(
                "blocked_by",
                "the other tables: their grain or column meanings are unknown",
            );
            for (reason, n) in &skipped {
                answer.unknown(format!("{n} tables"), explain(reason));
            }
            answer.next(
                "describe_table on a candidate table shows which of its columns are unknown.",
            );
        }
        return Ok(answer);
    }
    if !found.is_empty() {
        answer.summary = format!(
            "{} existing table{} may provide {subject}; {} compared, {skipped_total} could not be.",
            found.len(),
            plural(found.len()),
            overlaps.compared
        );
        answer.field("verdict", "found");
    } else if !derivable.is_empty() {
        let tables: std::collections::BTreeSet<&String> =
            derivable.iter().map(|r| &r.table).collect();
        answer.summary = format!(
            "No table matches {subject} as it is, but {} finer-grain table(s) could be rolled up; {} compared.",
            tables.len(),
            overlaps.compared
        );
        answer.field("verdict", "rollup_possible");
    } else {
        answer.summary = format!(
            "No match among the {} tables compared; {skipped_total} could not be compared.",
            overlaps.compared
        );
        answer.field("verdict", "none_found");
    }
    for kind in ["same_meaning", "contains", "known_columns_match", "partial"] {
        let n = found.iter().filter(|m| m.kind == kind).count();
        if n > 0 {
            answer.count(kind, n);
        }
    }
    let items: Vec<J> = found
        .iter()
        .map(|m| {
            crate::obj! {
                "table" => m.table.as_str(),
                "kind" => m.kind.as_str(),
                "confidence" => m.confidence.as_str(),
                "columns" => format!("{} of {}", m.attributes.len(), overlaps.target.attributes.len()),
                "why" => clip(&m.reason, 100),
            }
        })
        .collect();
    for m in &found {
        answer.reference(&m.table, p.file_of(&m.table));
    }
    answer.list("matches", Listing::page(&items, offset, PAGE).primary());
    let mut grouped: BTreeMap<(String, String), Vec<&kumosql_analysis::rollups::Rollup>> =
        BTreeMap::new();
    for r in &derivable {
        grouped
            .entry((r.table.clone(), r.derivability.clone()))
            .or_default()
            .push(r);
    }
    let rank = |d: &str| match d {
        "derivable_exact" => 0,
        "derivable_with_conditions" => 1,
        "not_derivable" => 2,
        _ => 3,
    };
    let mut roll: Vec<(u8, String, J)> = grouped
        .into_iter()
        .map(|((table, derivability), group)| {
            let attributes: Vec<String> = group.iter().filter_map(|r| r.attribute.clone()).take(4).collect();
            let mut entry = crate::obj! {"table" => table.as_str(), "derivability" => derivability.as_str(), "attributes" => attributes};
            let mut conditions: Vec<String> = group.iter().flat_map(|r| r.conditions.iter().cloned()).collect();
            conditions.sort();
            conditions.dedup();
            if !conditions.is_empty() {
                entry.insert("conditions", conditions.iter().take(2).map(|c| clip(c, 100)).collect::<Vec<_>>());
            }
            (rank(&derivability), table, entry)
        })
        .collect();
    roll.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
    answer.count("rollup_tables", roll.len());
    let first_roll = roll.first().map(|(_, t, _)| t.clone());
    let roll_items: Vec<J> = roll.into_iter().map(|(_, _, e)| e).collect();
    answer.list("rollups", Listing::page(&roll_items, 0, PAGE));
    if skipped_total > 0 {
        let reasons: Vec<String> = skipped
            .iter()
            .take(2)
            .map(|(r, n)| format!("{} ({n})", explain(r)))
            .collect();
        answer.unknown(
            format!("{skipped_total} of {considered} tables"),
            reasons.join(", "),
        );
    }
    if let Some(first) = found.first() {
        answer.next(format!(
            "describe_table table={} to compare it with {subject}.",
            first.table
        ));
    } else if let Some(table) = first_roll {
        answer.next(format!(
            "describe_table table={table} to see its grain and columns."
        ));
    } else {
        answer.next("No existing table found among those compared; build it.");
    }
    Ok(answer)
}

/// What about the thing looked for makes every comparison impossible.
fn target_blockers(target: &TableProfile) -> Vec<(String, String)> {
    let mut problems = Vec::new();
    if !target.grain.known() {
        problems.push((
            "grain".into(),
            target
                .grain
                .reason
                .clone()
                .unwrap_or_else(|| "grain_unknown".into()),
        ));
    }
    if target.attributes.is_empty() {
        problems.push((
            "column meanings".into(),
            "none could be determined; check that the query reads the project's tables by their full names".into(),
        ));
    }
    let unknown: Vec<_> = target
        .attributes
        .iter()
        .filter(|a| a.status != "known")
        .collect();
    if !unknown.is_empty() {
        let mut reasons: BTreeMap<String, usize> = BTreeMap::new();
        for a in &unknown {
            *reasons
                .entry(a.reason.clone().unwrap_or_else(|| "unknown".into()))
                .or_default() += 1;
        }
        let mut ranked: Vec<(String, usize)> = reasons.into_iter().collect();
        ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let mut text = explain(&ranked[0].0);
        if ranked.len() > 1 {
            let all: Vec<String> = ranked
                .iter()
                .take(2)
                .map(|(r, n)| format!("{r} {n}"))
                .collect();
            text.push_str(&format!("; all causes: {}", all.join(", ")));
        }
        problems.push((
            format!(
                "{} of {} column meanings",
                unknown.len(),
                target.attributes.len()
            ),
            text,
        ));
    }
    if !target.row_scope.comparable {
        problems.push((
            "rows kept".into(),
            target
                .row_scope
                .reason
                .clone()
                .unwrap_or_else(|| "not comparable".into()),
        ));
    }
    problems
}

fn refs(group: &Group, limit: usize) -> Vec<String> {
    let mut all: Vec<String> = Vec::new();
    for o in &group.copies {
        let text = format!("{} ({})", o.model, o.place);
        if !all.contains(&text) {
            all.push(text);
        }
    }
    let mut shown: Vec<String> = all.iter().take(limit).cloned().collect();
    if all.len() > limit {
        shown.push(format!("+{} more", all.len() - limit));
    }
    shown
}

fn differs(parts: &[String], limit: usize) -> String {
    let (lead, rest) = match parts.first() {
        Some(first) if first.starts_with("vs variant") => (format!("{first}: "), &parts[1..]),
        _ => (String::new(), parts),
    };
    let mut shown: Vec<String> = rest.iter().take(limit).cloned().collect();
    if rest.len() > limit {
        shown.push(format!("+{} more differences", rest.len() - limit));
    }
    clip(&format!("{lead}{}", shown.join("; ")), 300)
}

fn copies(n: usize) -> String {
    if n == 1 {
        "1 copy".into()
    } else {
        format!("{n} copies")
    }
}

fn find_expression(p: &Project, text: &str, args: &Args) -> Result<Answer, ToolError> {
    if text.len() > MAX_EXPRESSION {
        return Err(ToolError::new(format!(
            "the expression is too long ({MAX_EXPRESSION} characters at most)"
        ))
        .with_next("Search one CASE or one function call at a time."));
    }
    let index = p.expression_index();
    let query = expression_search::prepare(index, text).map_err(|e| {
        ToolError::new(e.0.clone()).with_next(
            "Pass one SQL expression, such as a CASE ... END ladder or a function call, written with the column names of the project.",
        )
    })?;
    let result = expression_search::search(index, &query);
    let wanted = args.max_bytes();
    let limit = if wanted <= 2000 {
        MODELS_SHOWN
    } else {
        MODELS_SHOWN + (wanted - 2000) / 60
    };
    let offset = args.offset();
    let variants = &result.variants;
    let total_copies: usize = variants.iter().map(|g| g.copies.len()).sum();
    let models: std::collections::BTreeSet<&String> = variants
        .iter()
        .flat_map(|g| g.copies.iter().map(|o| &o.model))
        .collect();
    let mut answer = Answer::new("");
    answer.count("copies", total_copies);
    answer.count("models", models.len());
    answer.count("variants", variants.len());
    answer.count("models_searched", index.models_searched);
    if !result.others.is_empty() {
        answer.count(
            "partial_or_related_copies",
            result.others.iter().map(|g| g.copies.len()).sum::<usize>(),
        );
    }
    if !index.unread.is_empty() {
        answer.count("unreadable_models", index.unread.len());
    }
    let items: Vec<J> = variants
        .iter()
        .enumerate()
        .map(|(i, g)| {
            let mut item = crate::obj! {"variant" => i + 1, "copies" => g.copies.len()};
            if g.same_as_yours {
                item.insert("same_as_yours", true);
            }
            item.insert("models", refs(g, limit));
            if !g.differs.is_empty() {
                item.insert("differs", differs(&g.differs, 4));
            }
            item
        })
        .collect();
    answer.list("variants", Listing::page(&items, offset, PAGE).primary());
    let extra: Vec<J> = result
        .others
        .iter()
        .take(OTHER_GROUPS)
        .map(|g| {
            crate::obj! {
                "kind" => g.relation.as_str(),
                "copies" => g.copies.len(),
                "models" => refs(g, limit.min(4)),
                "differs" => differs(&g.differs, 4),
            }
        })
        .collect();
    answer.list("partial", Listing::new(extra).total(result.others.len()));
    if !variants.is_empty() {
        answer.summary = format!(
            "{}, {} variant{} in {} model{}",
            copies(total_copies),
            variants.len(),
            plural(variants.len()),
            models.len(),
            plural(models.len())
        );
        if variants.len() > 1 {
            let first = variants[1..]
                .iter()
                .find(|g| !g.differs.is_empty())
                .unwrap_or(&variants[variants.len() - 1]);
            let parts = if first.differs.len() > 1 {
                &first.differs[1..]
            } else {
                &first.differs[..]
            };
            answer
                .summary
                .push_str(&format!(": {}", clip(&differs(parts, 2), 160)));
        } else if variants[0].same_as_yours {
            answer
                .summary
                .push_str(": all identical to yours after normalization");
        }
        answer.summary.push('.');
        if !variants.iter().any(|g| g.same_as_yours) {
            answer.field("yours", "no copy is identical to the expression you gave");
        }
    } else if !result.others.is_empty() {
        answer.summary = format!(
            "No model computes this expression in full; {} found (partial, extended or overlapping).",
            copies(result.others.iter().map(|g| g.copies.len()).sum()).replace("cop", "related cop")
        );
    } else {
        answer.summary = format!(
            "No model computes this expression (searched {} model{}).",
            index.models_searched,
            plural(index.models_searched)
        );
    }
    if !index.unread.is_empty() {
        let pairs: Vec<(String, String)> = index
            .unread
            .iter()
            .map(|(k, r)| (k.clone(), r.clone()))
            .collect();
        group_unknown(&mut answer, &pairs, "model");
    }
    if !index.scripts.is_empty() {
        answer.unknown(
            format!("{} model{}", index.scripts.len(), plural(index.scripts.len())),
            "their pre or post operations or incremental branch are not searched; only the main query of each model is",
        );
    }
    if index.not_normalized > 0 {
        answer.unknown(
            format!(
                "{} expression{}",
                index.not_normalized,
                plural(index.not_normalized)
            ),
            "the normalizer could not follow them, so they match only when written the same",
        );
    }
    if let Some(first) = variants.first().and_then(|g| g.copies.first()) {
        match p.file_of(&first.model) {
            Some(file) => answer.next(format!(
                "Open {file} ({}) to see the first copy.",
                first.place
            )),
            None => answer.next(format!(
                "describe_table table={} shows the model with the first copy.",
                first.model
            )),
        }
        if variants.len() > 1 {
            answer.next("Variants differ in meaning: pick one definition before sharing it (a shared model or a UDF).");
        }
    } else {
        answer.next(
            "Nothing computes it yet; find_tables need=... looks for a table by what it holds.",
        );
    }
    Ok(answer)
}

// ------------------------------------------------------------------ term=...

/// `find_existing term=revenue`: every definition of one column name across the models and the
/// `--malloy` fields, how they differ, and the saved equivalences that concern them
/// ([`kumosql_pipeline::definition_conflicts`]).
fn term_answer(p: &Project, text: &str, args: &Args) -> Result<Answer, ToolError> {
    use kumosql_pipeline::definition_conflicts::{self as dc, entry_line, short, show};
    let raw = text.trim().trim_matches('`').trim();
    let valid = !raw.is_empty()
        && raw.len() <= 200
        && raw
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && raw.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !valid {
        return Err(
            ToolError::new("term must be one column name, such as revenue")
                .with_next("find_tables query=... searches table and column names by words."),
        );
    }
    let found = crate::context::definitions(p);
    let options = dc::Options {
        equivalences: crate::context::saved_equivalences(p).to_vec(),
        only: Some(vec![raw.to_string()]),
        ..Default::default()
    };
    let report = dc::find_conflicts(found.0.clone(), &options, found.1.clone());
    let mut answer = Answer::new("");
    answer.field("term", raw);
    let term = report
        .terms
        .get(&dc::term_of(raw, false))
        .filter(|t| !t.definitions.is_empty() || !t.unknown.is_empty());
    let Some(term) = term else {
        answer.field("verdict", "not_found");
        let malloy = if p.settings.malloy.is_empty() {
            ""
        } else {
            " or Malloy field"
        };
        answer.summary = format!("No model{malloy} outputs a column named {raw}.");
        answer.next(format!(
            "find_tables query={raw} searches names and descriptions for close words."
        ));
        return Ok(answer);
    };
    let offset = args.offset();
    let lines: Vec<String> = term
        .definitions
        .iter()
        .map(|entry| clip(&entry_line(entry, dc::TABLES_SHOWN, 120), 300))
        .collect();
    answer.field(
        "verdict",
        if term.conflict() {
            "conflict"
        } else if !term.definitions.is_empty() {
            "one_definition"
        } else {
            "unknown"
        },
    );
    if let Some(tier) = term.tier() {
        answer.field("tier", tier);
    }
    answer.count("definitions", term.definitions.len());
    answer.count("tables", term.tables());
    if !term.unknown.is_empty() {
        answer.count("meaning_unknown", term.unknown.len());
    }
    answer.list("definitions", Listing::page(&lines, offset, PAGE).primary());
    let differences: Vec<String> = term
        .differences
        .iter()
        .map(|d| {
            clip(
                &format!(
                    "{} vs {}: {}",
                    d["between"][0],
                    d["between"][1],
                    d["text"].as_str().unwrap_or("")
                ),
                220,
            )
        })
        .collect();
    answer.list("differences", Listing::new(differences));
    let declared: Vec<String> = term
        .declared
        .iter()
        .map(|d| clip(d["text"].as_str().unwrap_or(""), 220))
        .collect();
    answer.list("saved_equivalences", Listing::new(declared));
    let mut by_reason: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for member in &term.unknown {
        by_reason
            .entry(member.reason.clone().unwrap_or_else(|| "unknown".into()))
            .or_default()
            .push(short(&member.table));
    }
    let mut reasons: Vec<(String, Vec<String>)> = by_reason.into_iter().collect();
    reasons.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.cmp(&b.0)));
    for (reason, tables) in reasons.iter().take(3) {
        let mut names = tables
            .iter()
            .take(3)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        if tables.len() > 3 {
            names.push_str(", ...");
        }
        answer.unknown(
            format!(
                "{} definition{}: {names}",
                tables.len(),
                plural(tables.len())
            ),
            clip(reason, 160),
        );
    }
    if term.conflict() {
        answer.summary = format!(
            "{raw} has {} different definitions in {} tables ({}): the same name does not mean the same number.",
            term.definitions.len(),
            term.tables(),
            term.tier().unwrap_or("computed")
        );
        if let Some(second) = term
            .definitions
            .get(1)
            .and_then(|e| e.members().first().copied())
        {
            if second.origin == "model" {
                answer.next(format!(
                    "describe_table table={} shows the table behind definition 2.",
                    second.table
                ));
            } else {
                answer.next(format!(
                    "Open {} for the Malloy definition.",
                    second.table.split(':').next().unwrap_or(&second.table)
                ));
            }
        }
        answer.next("Rename the columns that mean something else (revenue_paid, revenue_gross), or have the models share one definition.");
    } else if let Some(first) = term.definitions.first() {
        let lead = first.lead();
        let place = if term.tables() == 1 {
            "the one table".to_string()
        } else {
            format!("all {} tables", term.tables())
        };
        answer.summary = format!(
            "{raw} means the same in {place} whose meaning is known: {}.",
            clip(&show(Some(&lead.meaning)), 120)
        );
        if let Some(member) = first.members().first() {
            answer.next(format!(
                "impact table={} column={} lists who reads it.",
                member.table, member.column
            ));
        }
    } else {
        answer.summary = format!(
            "{raw} is output by {} table{}, but no definition's meaning is known, so they cannot be compared.",
            term.tables(),
            plural(term.tables())
        );
        match term.unknown.iter().find(|m| m.origin == "model") {
            Some(model) => answer.next(format!(
                "trace_column table={} column={} shows how far its source can be followed.",
                model.table, model.column
            )),
            None => {
                if let Some(first) = term.unknown.first() {
                    answer.next(format!(
                        "Open {} for the Malloy definition.",
                        first.table.split(':').next().unwrap_or(&first.table)
                    ));
                }
            }
        }
    }
    Ok(answer)
}
