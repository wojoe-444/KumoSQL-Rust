//! `find_tables`: which table should I use?
//!
//! A search over what the loaded project knows about each table: its name, the names and meanings
//! of its columns, its tags, its kind and role, and its saved data profile. The ranking is plain
//! word matching with fixed weights (a word in the table name 4, in a column name or tag 2, in the
//! dataset, a tracked column meaning or a saved profile 1, counted once at its best place; an exact
//! `column` adds 6; a shared start of four letters counts half; ties go to the table more models
//! read, then to the name), so the same question always gives the same answer. No language model
//! runs and nothing reaches BigQuery.
//!
//! With `has_columns` it answers "is there a link table, or a view over one, that carries both
//! keys?", saying for each key whether it matched by name and meaning, by meaning only (a renamed
//! column) or by name only.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use regex::Regex;

use crate::answer::{clip, plural, Answer, Listing, ToolError};
use crate::json::J;
use crate::project::Project;
use crate::registry::{choice, string, strings, Args, Tool};

/// The words found per place.
type Hits = Vec<(&'static str, Vec<String>)>;

const CANDIDATES: usize = 5;
const KINDS: &[&str] = &[
    "table",
    "view",
    "incremental",
    "source",
    "fact",
    "dimension",
    "bridge",
];
const STOP: &str = "a an and any are as at be by can data do find for from get give has have how i in into is it its me my need needs of \
on one or per show some table tables that the their this to use want what when where which who with";
const STRUCTURE: &str = "col agg expr const window union case when then else end null and or not sum count min max avg cast if coalesce";
const PLACES: &[(&str, f64, &str)] = &[
    ("name", 4.0, "name"),
    ("column", 2.0, "columns"),
    ("tag", 2.0, "tag"),
    ("dataset", 1.0, "dataset"),
    ("meaning", 1.0, "meaning of"),
    ("saved", 1.0, "saved profile columns"),
];
const PREFIX: f64 = 0.5;
const MAX_KEYS: usize = 4;
const MEANINGS_BEFORE_AMBIGUOUS: usize = 3;

pub fn tool() -> Tool {
    Tool {
        name: "find_tables",
        title: "Find the table to use",
        description: "Which table should I use? Describe what you need in a few words (and a column name or a kind of table if you know one). \
Returns a handful of candidate tables of the project, why each one matched (its name, columns, meanings, tags, saved profile), its \
grain and readers, and what is unknown about it. A fixed word-matching rule, no language model, no BigQuery. With has_columns=[A, B] \
it lists the tables and views that carry every key.",
        properties: vec![
            ("need", string("What you are looking for, in plain words, such as 'daily revenue by customer'.")),
            ("column", string("A column the table should have (optional); an exact name counts most.")),
            ("kind", choice(KINDS, "Only tables of this kind or role (optional).")),
            (
                "has_columns",
                strings("Instead of need: two to four keys the table must carry together (a link table), such as [\"customer_id\", \"order_id\"]. Matches column names and column meanings, so a renamed key counts; table.column pins a key."),
            ),
        ],
        required: &[],
        open_world: false,
        run,
        assets: None,
    }
}

fn singular(word: &str) -> String {
    let n = word.chars().count();
    if n > 4 && word.ends_with("ies") {
        return format!("{}y", &word[..word.len() - 3]);
    }
    if n > 4
        && ["sses", "shes", "ches", "xes"]
            .iter()
            .any(|s| word.ends_with(s))
    {
        return word[..word.len() - 2].to_string();
    }
    if n > 3 && word.ends_with('s') && !["ss", "us", "is"].iter().any(|s| word.ends_with(s)) {
        return word[..word.len() - 1].to_string();
    }
    word.to_string()
}

/// The lower-case, singular content words of `text`; underscores, dots and camelCase split words.
pub fn words(text: &str) -> Vec<String> {
    static WORD: OnceLock<Regex> = OnceLock::new();
    static CAMEL: OnceLock<Regex> = OnceLock::new();
    let word = WORD.get_or_init(|| Regex::new(r"[A-Za-z0-9]+").expect("regex"));
    let camel = CAMEL.get_or_init(|| Regex::new(r"([a-z0-9])([A-Z])").expect("regex"));
    let split = camel.replace_all(text, "$1 $2");
    let stop: BTreeSet<&str> = STOP.split_whitespace().collect();
    word.find_iter(&split)
        .map(|m| singular(&m.as_str().to_lowercase()))
        .filter(|w| !w.is_empty() && !stop.contains(w.as_str()))
        .collect()
}

struct Entry {
    key: String,
    kind: String,
    role: Option<String>,
    /// `Some(keys)` (empty: a single row) when the grain is known.
    grain: Option<Vec<String>>,
    readers: usize,
    unknown_meanings: usize,
    columns: Vec<String>,
    found: BTreeMap<&'static str, BTreeMap<String, String>>,
}

impl Entry {
    fn add(&mut self, place: &'static str, text: &str) {
        for w in words(text) {
            let shown = if matches!(place, "name" | "column" | "tag") {
                text.to_string()
            } else {
                w.clone()
            };
            self.found
                .entry(place)
                .or_default()
                .entry(w)
                .or_insert(shown);
        }
    }
}

fn build_index(p: &Project) -> Vec<Entry> {
    let profiles = p.profiles();
    let roles = p.roles();
    let structure: BTreeSet<&str> = STRUCTURE.split_whitespace().collect();
    let mut out = Vec::new();
    for key in p.pipeline.models.keys().chain(p.pipeline.sources.keys()) {
        let model = p.pipeline.models.get(key);
        if let Some(m) = model {
            if m.kind == kumosql_pipeline::ModelKind::Assertion
                || (m.kind == kumosql_pipeline::ModelKind::Operations && !m.has_output)
            {
                continue;
            }
        }
        let profile = profiles.get(key);
        let grain = match profile {
            Some(pr) if pr.grain.known() => Some(pr.grain.keys.clone()),
            Some(_) => None,
            None => p.grain_claim(key).map(|c| c.keys.clone()),
        };
        let mut entry = Entry {
            key: key.clone(),
            kind: model
                .map(|m| m.kind.as_str().to_string())
                .unwrap_or_else(|| "source".into()),
            role: roles
                .get(key)
                .filter(|r| r.role != "unknown")
                .map(|r| r.role.clone()),
            grain,
            readers: p.readers(key).len(),
            unknown_meanings: profile
                .map(|pr| pr.attributes.iter().filter(|a| a.status != "known").count())
                .unwrap_or(0),
            columns: p.columns_of(key),
            found: BTreeMap::new(),
        };
        let parts: Vec<&str> = key.split('.').collect();
        entry.add("name", parts[parts.len() - 1]);
        entry.add("dataset", &parts[..parts.len() - 1].join("."));
        for c in entry.columns.clone() {
            entry.add("column", &c);
        }
        if let Some(m) = model {
            for t in &m.tags {
                entry.add("tag", t);
            }
        }
        if let Some(pr) = profile {
            for a in pr.attributes.iter().filter(|a| a.is_known()) {
                let meaning = crate::reasons::short_meaning(a.meaning.as_deref().unwrap_or(""))
                    .replace("col:", " ")
                    .replace("agg:", " ")
                    .replace("expr:", " ");
                let text: Vec<String> = words(&meaning)
                    .into_iter()
                    .filter(|w| !structure.contains(w.as_str()))
                    .collect();
                entry.add("meaning", &text.join(" "));
            }
        }
        if let Some(saved) = p.saved_profile(key) {
            if let Some(name) = saved["name"].as_str() {
                if let Ok(profile) =
                    kumosql_analysis::data_profile::load_profile(name, &p.settings.profiles_dir)
                {
                    for c in &profile.columns {
                        entry.add("saved", &c.name);
                    }
                }
            }
        }
        out.push(entry);
    }
    out
}

fn best_match(word: &str, available: Option<&BTreeMap<String, String>>) -> (f64, Option<String>) {
    let Some(available) = available else {
        return (0.0, None);
    };
    if let Some(text) = available.get(word) {
        return (1.0, Some(text.clone()));
    }
    if word.len() >= 4 {
        for (other, text) in available {
            if other.len() >= 4 && (other.starts_with(word) || word.starts_with(other.as_str())) {
                return (PREFIX, Some(text.clone()));
            }
        }
    }
    (0.0, None)
}

fn score(entry: &Entry, need: &[String], column: Option<&str>) -> (f64, Hits, usize) {
    let mut points = 0.0;
    let mut hits: Hits = Vec::new();
    let mut matched = 0;
    let hit = |hits: &mut Hits, place: &'static str, text: String| match hits
        .iter_mut()
        .find(|(p, _)| *p == place)
    {
        Some((_, list)) => {
            if !list.contains(&text) {
                list.push(text);
            }
        }
        None => hits.push((place, vec![text])),
    };
    for word in need {
        let mut best: (f64, &'static str, String) = (0.0, "", String::new());
        for (place, weight, _) in PLACES {
            let (strength, text) = best_match(word, entry.found.get(place));
            if strength > 0.0 && strength * weight > best.0 {
                best = (strength * weight, place, text.unwrap_or_default());
            }
        }
        if best.0 > 0.0 {
            points += best.0;
            matched += 1;
            hit(&mut hits, best.1, best.2);
        }
    }
    if let Some(column) = column {
        let wanted = column.trim().trim_matches('`').to_lowercase();
        match entry.columns.iter().find(|c| c.to_lowercase() == wanted) {
            Some(exact) => {
                points += 6.0;
                hit(&mut hits, "column", exact.clone());
            }
            None => {
                let mut close: Vec<&String> = entry
                    .columns
                    .iter()
                    .filter(|c| {
                        wanted.len() >= 3
                            && (c.to_lowercase().contains(&wanted)
                                || wanted.contains(&c.to_lowercase()))
                    })
                    .collect();
                close.sort();
                if !close.is_empty() {
                    points += 2.0;
                    for c in close.into_iter().take(2) {
                        hit(&mut hits, "column", c.clone());
                    }
                }
            }
        }
    }
    (points, hits, matched)
}

fn why(hits: &[(&'static str, Vec<String>)]) -> String {
    let mut parts = Vec::new();
    for (place, _, label) in PLACES {
        if let Some((_, texts)) = hits.iter().find(|(p, _)| p == place) {
            let names: Vec<String> = texts.iter().take(3).map(|t| clip(t, 40)).collect();
            parts.push(format!("{label} {}", names.join(", ")));
        }
    }
    clip(&parts.join("; "), 150)
}

fn grain_text(grain: &Option<Vec<String>>) -> String {
    match grain {
        Some(keys) if !keys.is_empty() => format!("one row per {}", keys.join(", ")),
        Some(_) => "a single row".into(),
        None => "grain unknown".into(),
    }
}

fn run(p: &Project, args: &Args) -> Result<Answer, ToolError> {
    if args.has("has_columns") {
        return link_tables(p, args);
    }
    let Some(need_text) = args.str("need") else {
        return Err(ToolError::new("missing argument 'need'").with_next(
            "Pass need: what you are looking for, in plain words; or has_columns=[A, B] for a table that carries both keys.",
        ));
    };
    if need_text.len() > 500 {
        return Err(
            ToolError::new("the need is too long (500 characters at most)")
                .with_next("Name the main things you need in a few words."),
        );
    }
    let column = args.str("column");
    let mut need: Vec<String> = Vec::new();
    for w in words(need_text) {
        if !need.contains(&w) {
            need.push(w);
        }
    }
    if need.is_empty() && column.is_none() {
        return Err(
            ToolError::new("the need has no searchable words").with_next(
                "Describe it with names of things, such as 'orders by customer', or pass column.",
            ),
        );
    }
    let kind = args.str("kind");
    let entries = p.memo("find_tables_index", || build_index(p));
    let mut ranked: Vec<(f64, &Entry, Hits, usize)> = Vec::new();
    for entry in entries.iter() {
        if let Some(k) = kind {
            if entry.kind != k && entry.role.as_deref() != Some(k) {
                continue;
            }
        }
        let (points, hits, matched) = score(entry, &need, column);
        if points > 0.0 {
            ranked.push((points, entry, hits, matched));
        }
    }
    ranked.sort_by(|a, b| {
        let bonus = |e: &Entry| if e.grain.is_some() { 0.1 } else { 0.0 };
        let (sa, sb) = (a.0 + bonus(a.1), b.0 + bonus(b.1));
        sb.partial_cmp(&sa)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.1.readers.cmp(&a.1.readers))
            .then_with(|| a.1.key.cmp(&b.1.key))
    });
    let offset = args.offset();
    let items: Vec<J> = ranked
        .iter()
        .skip(offset)
        .take(CANDIDATES)
        .map(|(points, entry, hits, matched)| {
            let mut item = crate::obj! {
                "table" => entry.key.as_str(),
                "kind" => entry.kind.as_str(),
                "score" => (points * 10.0).round() / 10.0,
                "why" => why(hits),
                "grain" => grain_text(&entry.grain),
                "readers" => entry.readers,
            };
            if need.len() > 1 {
                item.insert("words", format!("{matched} of {}", need.len()));
            }
            if let Some(role) = &entry.role {
                item.insert("role", role.as_str());
            }
            let mut gaps = Vec::new();
            if entry.grain.is_none() {
                gaps.push("grain unknown".to_string());
            }
            if entry.unknown_meanings > 0 {
                gaps.push(format!(
                    "{} column meaning{} unknown",
                    entry.unknown_meanings,
                    plural(entry.unknown_meanings)
                ));
            }
            if !gaps.is_empty() {
                item.insert("unknown", gaps.join("; "));
            }
            item
        })
        .collect();
    let searched = entries.len();
    let label = clip(need_text, 60);
    let mut answer = Answer::new("");
    answer.count("matches", ranked.len());
    answer.count("tables_searched", searched);
    let mut searched_for = need.join(" ");
    if let Some(c) = column {
        searched_for.push_str(&format!(" + column {}", clip(c, 40)));
    }
    answer.field("searched_for", searched_for);
    answer.list(
        "candidates",
        Listing::new(items)
            .total(ranked.len())
            .offset(offset)
            .primary(),
    );
    if ranked.is_empty() {
        let kind_note = kind.map(|k| format!(", kind {k}")).unwrap_or_default();
        answer.summary =
            format!("No table of the project matches {label:?} (searched {searched}{kind_note}).");
        answer.unknown(
            "whether a table exists for this",
            "only names, columns, tags and tracked meanings are searched; the words may be spelled differently in the project",
        );
        answer.next("Try other words, or a column name with column=...; find_existing sql=... compares a proposed query with every table.");
        return Ok(answer);
    }
    let top = &ranked[0];
    let reason = why(&top.2);
    answer.summary = format!(
        "{} table{} match {label:?}; best: {} ({}).",
        ranked.len(),
        if ranked.len() == 1 { "" } else { "s" },
        crate::reasons::bare(&top.1.key),
        if reason.is_empty() {
            "matched".to_string()
        } else {
            reason
        }
    );
    let blind = entries
        .iter()
        .filter(|e| e.unknown_meanings > 0 || e.grain.is_none())
        .count();
    if blind > 0 {
        answer.unknown(
            format!("{blind} of {searched} tables"),
            "their grain or some column meanings are not tracked, so they can only be matched by name; a better table may be among them",
        );
    }
    if !ranked
        .iter()
        .skip(offset)
        .take(CANDIDATES)
        .any(|r| r.1.grain.is_some())
    {
        answer.unknown(
            "which columns identify a row in these candidates",
            "their grain is unknown",
        );
    }
    answer.next(format!(
        "describe_table table={} shows its grain, columns and who reads it.",
        top.1.key
    ));
    if ranked.len() > 1 {
        answer.next("Compare candidates with describe_table before joining them; ranking is by word match, not by quality or freshness.");
    }
    Ok(answer)
}

// ------------------------------------------------------------------ has_columns

/// How one key matched one column of a candidate.
fn key_match(name: bool, meaning: bool) -> &'static str {
    match (name, meaning) {
        (true, true) => "name and meaning",
        (false, true) => "meaning only: the column is renamed",
        _ => "name only",
    }
}

fn link_tables(p: &Project, args: &Args) -> Result<Answer, ToolError> {
    if args.has("need") || args.has("column") {
        return Err(
            ToolError::new("has_columns is not combined with need or column")
                .with_next("Pass has_columns alone (kind may still filter)."),
        );
    }
    let keys: Vec<String> = args
        .strings("has_columns")
        .unwrap_or_default()
        .into_iter()
        .map(|k| k.trim().to_string())
        .filter(|k| !k.is_empty())
        .collect();
    if keys.len() < 2 || keys.len() > MAX_KEYS {
        return Err(
            ToolError::new(format!("has_columns takes two to {MAX_KEYS} column names"))
                .with_next("Example: has_columns=[\"customer_id\", \"order_id\"]."),
        );
    }
    let kind = args.str("kind");
    let profiles = p.profiles();
    // the meanings each key stands for elsewhere in the project
    let mut meanings: Vec<(String, BTreeSet<String>, bool)> = Vec::new();
    for key in &keys {
        let (pin_table, column) = match key.rsplit_once('.') {
            Some((table, column)) => (p.resolve(table).0, column.to_string()),
            None => (None, key.clone()),
        };
        let mut found = BTreeSet::new();
        for (table, profile) in profiles {
            if pin_table.as_ref().is_some_and(|t| t != table) {
                continue;
            }
            for a in &profile.attributes {
                if a.column.eq_ignore_ascii_case(&column) && a.is_known() {
                    found.insert(a.meaning.clone().unwrap_or_default());
                }
            }
        }
        if let Some(t) = &pin_table {
            if !p.is_model(t) {
                found.insert(format!("col:{t}.{column}"));
            }
        } else {
            for source in p.pipeline.sources.keys() {
                if p.columns_of(source)
                    .iter()
                    .any(|c| c.eq_ignore_ascii_case(&column))
                {
                    found.insert(format!("col:{source}.{column}"));
                }
            }
        }
        let ambiguous = found.len() > MEANINGS_BEFORE_AMBIGUOUS;
        meanings.push((column, found, ambiguous));
    }
    let mut candidates: Vec<(usize, usize, usize, String, J)> = Vec::new();
    for table in p.tables() {
        let model = p.pipeline.models.get(table);
        if let Some(m) = model {
            if m.kind == kumosql_pipeline::ModelKind::Assertion {
                continue;
            }
        }
        let kind_name = model.map(|m| m.kind.as_str()).unwrap_or("source");
        if kind.is_some_and(|k| {
            k != kind_name && p.roles().get(table).map(|r| r.role.as_str()) != Some(k)
        }) {
            continue;
        }
        let columns = p.columns_of(table);
        let profile = profiles.get(table);
        let mut matched = Vec::new();
        let mut both = 0;
        for (column, wanted, ambiguous) in &meanings {
            let mut best: Option<(String, &'static str)> = None;
            for c in &columns {
                let by_name = c.eq_ignore_ascii_case(column);
                let own = profile
                    .and_then(|pr| pr.attribute(c))
                    .and_then(|a| a.meaning.clone());
                let own = own.or_else(|| (!p.is_model(table)).then(|| format!("col:{table}.{c}")));
                let by_meaning = !*ambiguous && own.as_ref().is_some_and(|m| wanted.contains(m));
                if by_name || by_meaning {
                    let how = key_match(by_name, by_meaning);
                    let better = match &best {
                        None => true,
                        Some((_, h)) => *h != "name and meaning" && how == "name and meaning",
                    };
                    if better {
                        best = Some((c.clone(), how));
                    }
                }
            }
            match best {
                Some((c, how)) => {
                    if how == "name and meaning" {
                        both += 1;
                    }
                    matched.push(format!("{column}: {c} ({how})"));
                }
                None => break,
            }
        }
        if matched.len() == meanings.len() {
            let item = crate::obj! {
                "table" => table.as_str(),
                "kind" => kind_name,
                "keys" => matched,
                "columns" => columns.len(),
                "readers" => p.readers(table).len(),
            };
            candidates.push((
                meanings.len() - both,
                columns.len(),
                usize::MAX - p.readers(table).len(),
                table.clone(),
                item,
            ));
        }
    }
    candidates.sort_by(|a, b| (a.0, a.1, a.2, &a.3).cmp(&(b.0, b.1, b.2, &b.3)));
    let offset = args.offset();
    let total = candidates.len();
    let items: Vec<J> = candidates
        .iter()
        .skip(offset)
        .take(CANDIDATES)
        .map(|c| c.4.clone())
        .collect();
    let mut answer = Answer::new(if total == 0 {
        format!(
            "No table of the project carries all of {}.",
            keys.join(", ")
        )
    } else {
        format!(
            "{total} table{} carr{} all of {}; best: {}.",
            plural(total),
            if total == 1 { "ies" } else { "y" },
            keys.join(", "),
            crate::reasons::bare(&candidates[0].3)
        )
    });
    answer.count("matches", total);
    answer.count("tables_searched", p.tables().len());
    answer.list(
        "candidates",
        Listing::new(items).total(total).offset(offset).primary(),
    );
    for (column, _, ambiguous) in &meanings {
        if *ambiguous {
            answer.unknown(
                format!("what {column} means"),
                format!("it stands for more than {MEANINGS_BEFORE_AMBIGUOUS} different things in the project, so it is matched by name only; write table.column to pin it"),
            );
        }
    }
    let untracked = profiles
        .values()
        .filter(|pr| pr.attributes.iter().any(|a| !a.is_known()))
        .count();
    if untracked > 0 {
        answer.unknown(
            format!("{untracked} tables with untracked column meanings"),
            "a key that is not traced to a source column can only be matched by name",
        );
    }
    match candidates.first() {
        Some(first) => answer.next(format!(
            "describe_table table={} shows its grain and what each key means.",
            first.3
        )),
        None => answer.next("Try fewer keys, or find_tables need=... to look by words."),
    }
    Ok(answer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_are_singular_split_and_without_stop_words() {
        assert_eq!(
            words("daily revenue by customer"),
            vec!["daily", "revenue", "customer"]
        );
        assert_eq!(words("orderItems"), vec!["order", "item"]);
        assert_eq!(words("categories_status"), vec!["category", "status"]);
    }
}
