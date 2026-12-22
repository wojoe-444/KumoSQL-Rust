//! Dependency cycles between models: which edges form each one, where each edge comes from, and
//! whether it is a real cycle.
//!
//! The `cycle` diagnostic of the analysis marks the models of a strongly connected component of
//! the dependency graph (and only those: a model that merely reads a cycle, or is read by one, is
//! not on it). This module explains each component.
//!
//! * Every cycle lists its edges in order. An edge says that `model` depends on `depends_on`, and
//!   the next edge starts where this one ends, so the last edge closes the cycle.
//! * Every edge carries its origins: a `ref()` or `resolve()` in the SQL, an entry of the config's
//!   `dependencies`, a statement in `pre_operations` or `post_operations`, an incremental table
//!   reading itself (`${self()}`), or a plain read of the table by name. Each has the file and the
//!   1-based line when the model's source text is known.
//! * Every cycle has a [`CycleClass`]. The benign classes (an incremental table reading itself, an
//!   assertion in the loop, an operation in the loop) are listed apart from the true cycles.
//!
//! Cycles are found with Tarjan's algorithm (no recursion), then listed in a fixed order. A big
//! component can hold a huge number of simple cycles, so at most [`MAX_CYCLES_PER_COMPONENT`] are
//! listed for each, each with at most [`MAX_EDGES_PER_CYCLE`] edges, and the report says so
//! ([`CycleReport::capped`], [`Cycle::edges_truncated`]) when something was left out.
//!
//! Everything here is offline and reads only what the pipeline already holds.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

use regex::Regex;
use serde::Serialize;

use crate::graph::tarjan;
use crate::pipeline::Pipeline;
use crate::types::{Model, ModelKind, Target};

/// Cycles listed for one strongly connected component.
pub const MAX_CYCLES_PER_COMPONENT: usize = 8;
/// Edges listed for one cycle (the rest are counted in [`Cycle::edge_count`]).
pub const MAX_EDGES_PER_CYCLE: usize = 24;
/// Origins listed for one edge.
const MAX_ORIGINS_PER_EDGE: usize = 5;
/// Longest cycle searched for beside the shortest one.
const MAX_SEARCH_DEPTH: usize = 32;
/// Steps of the search for more cycles in one component.
const SEARCH_BUDGET: usize = 20_000;

/// What kind of loop a cycle is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CycleClass {
    /// An incremental table reads its own previous rows (`${self()}`). Not a dependency loop.
    IncrementalSelfReference,
    /// An assertion is part of the loop: a model names an assertion that reads that model.
    AssertionRef,
    /// A loop that exists only through a pre- or post-operation, or an operations action. The
    /// scheduler may still order these, so it is not a build-order loop.
    OperationsDependency,
    /// Models that read each other through their queries or declared dependencies.
    TrueCycle,
}

impl CycleClass {
    /// The stable code (`incremental_self_reference`, ...).
    pub fn code(self) -> &'static str {
        match self {
            CycleClass::IncrementalSelfReference => "incremental_self_reference",
            CycleClass::AssertionRef => "assertion_ref",
            CycleClass::OperationsDependency => "operations_dependency",
            CycleClass::TrueCycle => "true_cycle",
        }
    }

    /// Whether this is a real dependency cycle (anything else is a benign pattern).
    pub fn is_true_cycle(self) -> bool {
        self == CycleClass::TrueCycle
    }
}

/// Where an edge comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OriginKind {
    /// A `ref()` in the SQL.
    Ref,
    /// A `resolve()` in the SQL.
    Resolve,
    /// An entry of the config's `dependencies`.
    ConfigDependency,
    /// A statement of `pre_operations`.
    PreOperation,
    /// A statement of `post_operations`.
    PostOperation,
    /// `${self()}` (or the table's own name) in an incremental table.
    IncrementalSelfReference,
    /// The table is read by name, with no `ref()`.
    SqlRead,
}

/// One place that makes an edge.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct EdgeOrigin {
    pub kind: OriginKind,
    /// The project-relative file, when the model has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// The 1-based line in `file`, when the source text is known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
}

/// `model` depends on `depends_on`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CycleEdge {
    pub model: String,
    pub depends_on: String,
    /// At least one origin; at most five are listed, sorted by line.
    pub origins: Vec<EdgeOrigin>,
}

/// One cycle: a closed path of dependencies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Cycle {
    pub class: CycleClass,
    /// The models in order (the first is not repeated at the end). Cut with the edges.
    pub models: Vec<String>,
    /// The edges in order; the last one ends at `models[0]`.
    pub edges: Vec<CycleEdge>,
    /// How many edges the whole cycle has.
    pub edge_count: usize,
    /// More edges than [`MAX_EDGES_PER_CYCLE`]: `edges` and `models` hold only the first ones.
    pub edges_truncated: bool,
    /// Every model of the strongly connected component the cycle is in, sorted.
    pub component: Vec<String>,
}

/// A component with more cycles than were listed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CappedComponent {
    pub component: Vec<String>,
    pub listed: usize,
    pub note: String,
}

/// The limits the report was built with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct CycleLimits {
    pub max_cycles_per_component: usize,
    pub max_edges_per_cycle: usize,
}

/// Every cycle of a pipeline, true cycles apart from benign ones.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CycleReport {
    /// Real dependency cycles, sorted.
    pub cycles: Vec<Cycle>,
    /// Benign patterns (see [`CycleClass`]), sorted.
    pub benign: Vec<Cycle>,
    /// Components where cycles were left out because of the limits.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub capped: Vec<CappedComponent>,
    pub limits: CycleLimits,
}

impl CycleReport {
    /// No cycle of any class.
    pub fn is_empty(&self) -> bool {
        self.cycles.is_empty() && self.benign.is_empty()
    }
}

/// One strongly connected component of a dependency graph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Component {
    /// Its members, sorted.
    pub members: Vec<String>,
    /// The longest path to it from a component with no parents.
    pub depth: usize,
    /// More than one member, or a member that is its own parent.
    pub cyclic: bool,
}

/// The components of `upstream` (child to parents; a parent need not be a key) in build order:
/// parents before children, ties by first member. No recursion, so any size is safe.
pub fn condensation(upstream: &BTreeMap<String, BTreeSet<String>>) -> Vec<Component> {
    let ids: BTreeSet<&str> = upstream
        .keys()
        .chain(upstream.values().flatten())
        .map(String::as_str)
        .collect();
    let ids: Vec<&str> = ids.into_iter().collect();
    let index: HashMap<&str, usize> = ids.iter().enumerate().map(|(i, k)| (*k, i)).collect();
    let mut adjacency: Vec<Vec<usize>> = vec![Vec::new(); ids.len()];
    let mut selfish = vec![false; ids.len()];
    for (key, parents) in upstream {
        let child = index[key.as_str()];
        for parent in parents {
            let p = index[parent.as_str()];
            adjacency[p].push(child);
            selfish[child] |= p == child;
        }
    }
    let mut components = tarjan(&adjacency);
    let mut component_of = vec![0usize; ids.len()];
    for (c, members) in components.iter_mut().enumerate() {
        // `ids` is sorted, so index order is name order
        members.sort_unstable();
        for &m in members.iter() {
            component_of[m] = c;
        }
    }
    let count = components.len();
    let mut indegree = vec![0usize; count];
    let mut next: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); count];
    for (u, targets) in adjacency.iter().enumerate() {
        for &d in targets {
            let (cu, cd) = (component_of[u], component_of[d]);
            if cu != cd && next[cu].insert(cd) {
                indegree[cd] += 1;
            }
        }
    }
    let mut ready: BTreeSet<(usize, usize)> = (0..count)
        .filter(|&c| indegree[c] == 0)
        .map(|c| (components[c][0], c))
        .collect();
    let mut depth = vec![0usize; count];
    let mut out = Vec::with_capacity(count);
    while let Some((_, c)) = ready.pop_first() {
        let members = &components[c];
        out.push(Component {
            members: members.iter().map(|&m| ids[m].to_string()).collect(),
            depth: depth[c],
            cyclic: members.len() > 1 || selfish[members[0]],
        });
        for &d in &next[c] {
            depth[d] = depth[d].max(depth[c] + 1);
            indegree[d] -= 1;
            if indegree[d] == 0 {
                ready.insert((components[d][0], d));
            }
        }
    }
    out
}

/// The components of `upstream` (child to parents) that are cycles (see [`Component::cyclic`]).
/// Members sorted, components sorted.
pub fn cyclic_components(upstream: &BTreeMap<String, BTreeSet<String>>) -> Vec<Vec<String>> {
    let mut out: Vec<Vec<String>> = condensation(upstream)
        .into_iter()
        .filter(|c| c.cyclic)
        .map(|c| c.members)
        .collect();
    out.sort();
    out
}

// ------------------------------------------------------------------------ source scan

#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    Config,
    Pre,
    Post,
    Body,
}

/// A model's source text, line by line, with the section each line is in.
struct Scan {
    lines: Vec<(usize, Section, bool, String)>,
}

struct Patterns {
    calls: Regex,
    literal: Regex,
    /// A `key: "value"` entry of an object-form `ref({...})` argument (the value is missing when
    /// it is computed, which makes the call unreadable).
    entry: Regex,
    self_call: Regex,
}

impl Patterns {
    fn get() -> &'static Self {
        static PATTERNS: std::sync::OnceLock<Patterns> = std::sync::OnceLock::new();
        PATTERNS.get_or_init(|| Patterns {
            calls: Regex::new(r"\b(ref|resolve)\s*\(([^)]*)\)").expect("valid regex"),
            literal: Regex::new(r#""([^"]*)"|'([^']*)'"#).expect("valid regex"),
            entry: Regex::new(
                r#"\b(name|schema|dataset|database|project)\s*:\s*(?:"([^"]*)"|'([^']*)')?"#,
            )
            .expect("valid regex"),
            self_call: Regex::new(r"\bself\s*\(\s*\)").expect("valid regex"),
        })
    }
}

fn brace_delta(line: &str) -> i32 {
    let opens = line.matches('{').count() as i32;
    let closes = line.matches('}').count() as i32;
    opens - closes
}

fn strip_line_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut i = 0;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) => {
                if b == b'\\' && q != b'`' {
                    i += 2;
                    continue;
                }
                if b == q {
                    quote = None;
                }
            }
            None => {
                if matches!(b, b'\'' | b'"' | b'`') {
                    quote = Some(b);
                } else if (b == b'-' && bytes.get(i + 1) == Some(&b'-'))
                    || (b == b'/' && bytes.get(i + 1) == Some(&b'/'))
                {
                    return &line[..i];
                }
            }
        }
        i += 1;
    }
    line
}

/// Cut `text` into lines tagged with their section; the bool marks a line inside the config's
/// `dependencies` list.
fn scan(text: &str) -> Scan {
    let mut lines = Vec::new();
    let mut section = Section::Body;
    let mut depth = 0i32;
    let mut deps_depth: Option<i32> = None;
    for (i, line) in text.lines().enumerate() {
        let trimmed = line.trim_start();
        let mut here = section;
        if depth <= 0 {
            let head = |name: &str| {
                trimmed
                    .strip_prefix(name)
                    .is_some_and(|rest| rest.trim_start().starts_with('{'))
            };
            let started = if head("config") {
                Some(Section::Config)
            } else if head("pre_operations") {
                Some(Section::Pre)
            } else if head("post_operations") {
                Some(Section::Post)
            } else {
                None
            };
            if let Some(s) = started {
                section = s;
                here = s;
                depth = 0;
            } else {
                here = Section::Body;
            }
        }
        let mut in_deps = false;
        if here == Section::Config {
            if deps_depth.is_none() && trimmed.contains("dependencies") {
                deps_depth = Some(0);
            }
            if let Some(d) = deps_depth {
                in_deps = true;
                let delta = line.matches('[').count() as i32 - line.matches(']').count() as i32;
                let after = d + delta;
                let opened = line.contains('[') || d > 0;
                deps_depth = if !opened || after <= 0 {
                    None
                } else {
                    Some(after)
                };
            }
        }
        lines.push((i + 1, here, in_deps, line.to_string()));
        if here != Section::Body {
            depth += brace_delta(line);
            if depth <= 0 {
                section = Section::Body;
                depth = 0;
            }
        }
    }
    Scan { lines }
}

/// The table a `ref()` call names, as written.
#[derive(Default)]
struct CallTarget {
    name: String,
    schema: Option<String>,
    database: Option<String>,
}

struct Finder<'a> {
    pipeline: &'a Pipeline,
    patterns: &'static Patterns,
    scans: HashMap<String, Scan>,
    bare_counts: HashMap<String, usize>,
}

impl<'a> Finder<'a> {
    fn new(pipeline: &'a Pipeline) -> Self {
        let mut bare_counts: HashMap<String, usize> = HashMap::new();
        for m in pipeline.models.values() {
            *bare_counts.entry(m.target.name.to_lowercase()).or_insert(0) += 1;
        }
        for t in pipeline.sources.values() {
            *bare_counts.entry(t.name.to_lowercase()).or_insert(0) += 1;
        }
        Finder {
            pipeline,
            patterns: Patterns::get(),
            scans: HashMap::new(),
            bare_counts,
        }
    }

    fn model(&self, key: &str) -> Option<&'a Model> {
        self.pipeline.models.get(key)
    }

    /// The parts of a table's name to look for in text: its bare name.
    fn bare_name(&self, key: &str) -> String {
        self.model(key)
            .map(|m| m.target.name.clone())
            .or_else(|| self.pipeline.sources.get(key).map(|t| t.name.clone()))
            .unwrap_or_else(|| key.rsplit('.').next().unwrap_or(key).to_string())
    }

    /// The table a `ref()` or `resolve()` call names, as written: its bare name and the schema
    /// and database it states, if any. `None` when the arguments name no table by literal.
    fn call_target(&self, args: &str) -> Option<CallTarget> {
        let text = args.trim();
        if text.starts_with('{') {
            let mut call = CallTarget::default();
            for entry in self.patterns.entry.captures_iter(text) {
                let value = entry
                    .get(2)
                    .or_else(|| entry.get(3))
                    .map(|m| m.as_str().to_string())?;
                match &entry[1] {
                    "name" => call.name = value,
                    "schema" | "dataset" => call.schema = Some(value),
                    _ => call.database = Some(value),
                }
            }
            return (!call.name.is_empty()).then_some(call);
        }
        let mut literals = self.patterns.literal.captures_iter(text).map(|c| {
            c.get(1)
                .or_else(|| c.get(2))
                .map(|m| m.as_str().to_string())
                .unwrap_or_default()
        });
        let first = literals.next()?;
        let mut parts = vec![first];
        parts.extend(literals);
        let mut parts = parts.into_iter().rev();
        let name = parts.next()?;
        Some(CallTarget {
            name,
            schema: parts.next(),
            database: parts.next(),
        })
    }

    /// The identity of a model or declared source.
    fn target_of(&self, key: &str) -> Option<&'a Target> {
        self.model(key)
            .map(|m| &m.target)
            .or_else(|| self.pipeline.sources.get(key))
    }

    /// Whether a call with these arguments names `target`. A call that states a schema or a
    /// database names only the table with those parts: its bare name never matches a table
    /// elsewhere. Only an unqualified call matches by bare name, and only when no other table
    /// (model or declaration) has that name.
    fn call_names(&self, args: &str, target: &str, name: &str) -> bool {
        let Some(call) = self.call_target(args) else {
            return false;
        };
        if call.schema.is_some() || call.database.is_some() {
            return self.qualified_names(&call, target);
        }
        if self
            .pipeline
            .resolve(&call.name)
            .is_some_and(|k| k.eq_ignore_ascii_case(target))
        {
            return true;
        }
        call.name.eq_ignore_ascii_case(name) && !self.other_table_named(&call.name, target)
    }

    /// Whether the schema and database a call states are those of `target`.
    fn qualified_names(&self, call: &CallTarget, target: &str) -> bool {
        let mut parts: Vec<&str> = Vec::new();
        parts.extend(call.database.as_deref());
        parts.extend(call.schema.as_deref());
        parts.push(&call.name);
        // An object with a database but no schema has no dotted spelling to resolve.
        let dotted = call.schema.is_some() || call.database.is_none();
        if dotted
            && self
                .pipeline
                .resolve(&parts.join("."))
                .is_some_and(|k| k.eq_ignore_ascii_case(target))
        {
            return true;
        }
        let Some(table) = self.target_of(target) else {
            return false;
        };
        let part = |written: &Option<String>, own: &str, default: &str| {
            written
                .as_deref()
                .is_none_or(|w| w.eq_ignore_ascii_case(if own.is_empty() { default } else { own }))
        };
        table.name.eq_ignore_ascii_case(&call.name)
            && part(&call.schema, &table.schema, &self.pipeline.default_dataset)
            && part(
                &call.database,
                &table.database,
                &self.pipeline.default_project,
            )
    }

    /// Whether the bare name `name` also names a model or a declaration other than `target`, in
    /// which case a bare name alone cannot say which one is meant.
    fn other_table_named(&self, name: &str, target: &str) -> bool {
        let lower = name.to_lowercase();
        let count = self.bare_counts.get(&lower).copied().unwrap_or(0);
        if count == 0 {
            return false;
        }
        if count > 1 {
            return true;
        }
        // Exactly one table has this bare name; check if it is `target`.
        !self
            .target_of(target)
            .is_some_and(|t| t.name.eq_ignore_ascii_case(name))
    }

    /// Every origin of the edge `child` -> `parent` that the source text shows, or what the
    /// model's own fields show when the text shows none.
    fn origins(&mut self, child: &str, parent: &str) -> Vec<EdgeOrigin> {
        self.origins_with(child, parent, true)
    }

    /// Like [`Self::origins`]; without `fallback`, only what the source text shows (possibly
    /// nothing).
    fn origins_with(&mut self, child: &str, parent: &str, fallback: bool) -> Vec<EdgeOrigin> {
        self.origins_inner(child, parent, fallback, false)
    }

    fn origins_inner(
        &mut self,
        child: &str,
        parent: &str,
        fallback: bool,
        only_self_ref_kinds: bool,
    ) -> Vec<EdgeOrigin> {
        let Some(model) = self.model(child) else {
            return vec![EdgeOrigin {
                kind: OriginKind::SqlRead,
                file: None,
                line: None,
            }];
        };
        let file = model.path.clone();
        let name = self.bare_name(parent);
        let own = child.eq_ignore_ascii_case(parent);
        if !self.scans.contains_key(child) {
            let scanned = if model.raw_text.is_empty() {
                Scan { lines: Vec::new() }
            } else {
                scan(&model.raw_text)
            };
            self.scans.insert(child.to_string(), scanned);
        }
        let scanned = &self.scans[child];
        let need_word = !own || fallback;
        let word = need_word
            .then(|| Regex::new(&format!(r"(?i)\b{}\b", regex::escape(&name))).ok())
            .flatten();
        let need_self_read = own && (!only_self_ref_kinds || model.kind == ModelKind::Incremental);
        let self_read_regex = if need_self_read {
            let escaped_name = regex::escape(&name);
            let schema = if model.target.schema.is_empty() {
                &self.pipeline.default_dataset
            } else {
                &model.target.schema
            };
            let pattern = if !schema.is_empty() {
                let escaped_schema = regex::escape(schema);
                format!(
                    r#"(?i)(?:\b{escaped_schema}[`"']?\s*\.\s*[`"']?{escaped_name}\b|\b(?:FROM|JOIN|USING|INTO|UPDATE|TABLE)\s+[`"']?{escaped_name}\b)"#
                )
            } else {
                format!(r#"(?i)\b(?:FROM|JOIN|USING|INTO|UPDATE|TABLE)\s+[`"']?{escaped_name}\b"#)
            };
            Regex::new(&pattern).ok()
        } else {
            None
        };
        let at = |line: usize| file.as_ref().map(|_| line);
        let mut found: BTreeSet<EdgeOrigin> = BTreeSet::new();
        for (number, section, in_deps, text) in &scanned.lines {
            let mut named_by_call = false;
            for call in self.patterns.calls.captures_iter(text) {
                if self.call_names(&call[2], parent, &name) {
                    named_by_call = true;
                    let kind = match (section, &call[1]) {
                        (Section::Pre, _) => OriginKind::PreOperation,
                        (Section::Post, _) => OriginKind::PostOperation,
                        (_, "resolve") => OriginKind::Resolve,
                        _ => OriginKind::Ref,
                    };
                    found.insert(EdgeOrigin {
                        kind,
                        file: file.clone(),
                        line: at(*number),
                    });
                }
            }
            if own && *section != Section::Config && self.patterns.self_call.is_match(text) {
                let kind = if model.kind == ModelKind::Incremental {
                    OriginKind::IncrementalSelfReference
                } else {
                    OriginKind::Ref
                };
                found.insert(EdgeOrigin {
                    kind,
                    file: file.clone(),
                    line: at(*number),
                });
                continue;
            }
            if named_by_call {
                continue;
            }
            match section {
                Section::Config if *in_deps => {
                    let named = self.patterns.literal.captures_iter(text).any(|c| {
                        c.get(1).or_else(|| c.get(2)).is_some_and(|m| {
                            let lit = m.as_str();
                            lit.eq_ignore_ascii_case(&name)
                                || lit.eq_ignore_ascii_case(parent)
                                || self.call_names(&format!("{:?}", lit), parent, &name)
                        })
                    });
                    if named {
                        found.insert(EdgeOrigin {
                            kind: OriginKind::ConfigDependency,
                            file: file.clone(),
                            line: at(*number),
                        });
                    }
                }
                Section::Config => {}
                _ => {
                    let code = strip_line_comment(text);
                    if own {
                        if self_read_regex.as_ref().is_some_and(|r| r.is_match(code)) {
                            let kind = match section {
                                Section::Pre => OriginKind::PreOperation,
                                Section::Post => OriginKind::PostOperation,
                                _ if model.kind == ModelKind::Incremental => {
                                    OriginKind::IncrementalSelfReference
                                }
                                _ => OriginKind::SqlRead,
                            };
                            found.insert(EdgeOrigin {
                                kind,
                                file: file.clone(),
                                line: at(*number),
                            });
                        }
                    } else if word.as_ref().is_some_and(|w| w.is_match(code)) {
                        let kind = match section {
                            Section::Pre => OriginKind::PreOperation,
                            Section::Post => OriginKind::PostOperation,
                            _ => OriginKind::SqlRead,
                        };
                        found.insert(EdgeOrigin {
                            kind,
                            file: file.clone(),
                            line: at(*number),
                        });
                    }
                }
            }
        }
        if found.is_empty() && fallback {
            // No source text to read (a compiled graph, a job statement, inline SQL): say what
            // the model's own fields show, without a line.
            let mentions = |texts: &[String]| {
                texts.iter().any(|t| {
                    word.as_ref().is_some_and(|w| w.is_match(t)) || t.contains(&parent.to_string())
                })
            };
            let declared_dep = model
                .dependencies
                .iter()
                .any(|d| d.key().eq_ignore_ascii_case(parent));
            let kind = if own && model.kind == ModelKind::Incremental {
                OriginKind::IncrementalSelfReference
            } else if own && self.patterns.self_call.is_match(&model.sql) {
                OriginKind::Ref
            } else if mentions(&model.pre_operations) {
                OriginKind::PreOperation
            } else if mentions(&model.post_operations) {
                OriginKind::PostOperation
            } else if declared_dep {
                OriginKind::ConfigDependency
            } else {
                OriginKind::SqlRead
            };
            found.insert(EdgeOrigin {
                kind,
                file,
                line: None,
            });
        }
        let mut out: Vec<EdgeOrigin> = found.into_iter().collect();
        out.sort_by_key(|a| (a.line, a.kind));
        out.truncate(MAX_ORIGINS_PER_EDGE);
        out
    }
}

// ------------------------------------------------------------------------ classification

fn classify(finder: &Finder<'_>, members: &[String], edges: &[CycleEdge]) -> CycleClass {
    let kind_of = |key: &String| finder.model(key).map(|m| m.kind);
    if let [edge] = edges {
        if edge.model == edge.depends_on
            && kind_of(&edge.model) == Some(ModelKind::Incremental)
            && edge
                .origins
                .iter()
                .all(|o| o.kind == OriginKind::IncrementalSelfReference)
        {
            return CycleClass::IncrementalSelfReference;
        }
    }
    if members
        .iter()
        .any(|m| kind_of(m) == Some(ModelKind::Assertion))
    {
        return CycleClass::AssertionRef;
    }
    let only_operations = |e: &CycleEdge| {
        e.origins
            .iter()
            .all(|o| matches!(o.kind, OriginKind::PreOperation | OriginKind::PostOperation))
    };
    if edges.iter().any(only_operations)
        || members
            .iter()
            .any(|m| kind_of(m) == Some(ModelKind::Operations))
    {
        return CycleClass::OperationsDependency;
    }
    CycleClass::TrueCycle
}

// ------------------------------------------------------------------------ enumeration

/// The shortest cycle through `start` inside `adj` (model to parents), starting and ending there.
fn shortest_cycle(start: usize, adj: &[Vec<usize>]) -> Option<Vec<usize>> {
    let mut previous: Vec<Option<usize>> = vec![None; adj.len()];
    let mut seen = vec![false; adj.len()];
    let mut queue = VecDeque::from([start]);
    seen[start] = true;
    while let Some(v) = queue.pop_front() {
        for &w in &adj[v] {
            if w == start {
                let mut path = vec![v];
                let mut at = v;
                while let Some(p) = previous[at] {
                    path.push(p);
                    at = p;
                }
                path.reverse();
                return Some(path);
            }
            if !seen[w] {
                seen[w] = true;
                previous[w] = Some(v);
                queue.push_back(w);
            }
        }
    }
    None
}

/// Simple cycles of one component as index paths (each starting at its smallest member), the
/// shortest one through the smallest member first, then others by search. `bool`: more exist
/// than were returned.
fn enumerate(adj: &[Vec<usize>]) -> (Vec<Vec<usize>>, bool) {
    let n = adj.len();
    let mut cycles: Vec<Vec<usize>> = Vec::new();
    let mut capped = false;
    if let Some(first) = shortest_cycle(0, adj) {
        cycles.push(first);
    }
    let mut budget = SEARCH_BUDGET;
    'starts: for start in 0..n {
        let mut path: Vec<usize> = vec![start];
        let mut on_path = vec![false; n];
        on_path[start] = true;
        let mut cursor: Vec<usize> = vec![0];
        while let Some(&v) = path.last() {
            if budget == 0 {
                capped = true;
                break 'starts;
            }
            budget -= 1;
            let next = cursor.last().copied().unwrap_or(0);
            if next >= adj[v].len() {
                path.pop();
                cursor.pop();
                on_path[v] = false;
                continue;
            }
            if let Some(c) = cursor.last_mut() {
                *c += 1;
            }
            let w = adj[v][next];
            if w == start {
                if !cycles.contains(&path) {
                    if cycles.len() >= MAX_CYCLES_PER_COMPONENT {
                        capped = true;
                        break 'starts;
                    }
                    cycles.push(path.clone());
                }
            } else if w > start && !on_path[w] {
                if path.len() >= MAX_SEARCH_DEPTH {
                    capped = true;
                    continue;
                }
                on_path[w] = true;
                path.push(w);
                cursor.push(0);
            }
        }
    }
    cycles.sort_by(|a, b| (a.len(), a).cmp(&(b.len(), b)));
    (cycles, capped)
}

/// Build the report from the dependency graph (`upstream`: model to the models it reads) and the
/// tables each model's statements read (`statement_reads`).
pub(crate) fn build(
    pipeline: &Pipeline,
    upstream: &BTreeMap<String, BTreeSet<String>>,
    statement_reads: &BTreeMap<String, BTreeSet<String>>,
) -> CycleReport {
    let mut finder = Finder::new(pipeline);
    let mut cycles: Vec<Cycle> = Vec::new();
    let mut benign: Vec<Cycle> = Vec::new();
    let mut capped: Vec<CappedComponent> = Vec::new();
    let mut place = |cycle: Cycle| {
        if cycle.class.is_true_cycle() {
            cycles.push(cycle);
        } else {
            benign.push(cycle);
        }
    };
    let make = |finder: &mut Finder<'_>, keys: &[&String], component: &[String]| -> Cycle {
        let total = keys.len();
        let mut edges = Vec::with_capacity(total.min(MAX_EDGES_PER_CYCLE));
        let mut classed = Vec::with_capacity(total);
        for (i, key) in keys.iter().enumerate() {
            let next = keys[(i + 1) % total];
            let edge = CycleEdge {
                model: (*key).clone(),
                depends_on: next.clone(),
                origins: finder.origins(key, next),
            };
            classed.push(edge);
        }
        let members: Vec<String> = keys.iter().map(|k| (*k).clone()).collect();
        let class = classify(finder, &members, &classed);
        let truncated = total > MAX_EDGES_PER_CYCLE;
        classed.truncate(MAX_EDGES_PER_CYCLE);
        edges.extend(classed);
        Cycle {
            class,
            models: members.into_iter().take(MAX_EDGES_PER_CYCLE).collect(),
            edges,
            edge_count: total,
            edges_truncated: truncated,
            component: component.to_vec(),
        }
    };
    for component in cyclic_components(upstream) {
        if let [only] = component.as_slice() {
            if upstream.get(only).is_some_and(|p| p.contains(only)) {
                place(make(&mut finder, &[only], &component));
            }
            continue;
        }
        let position: HashMap<&str, usize> = component
            .iter()
            .enumerate()
            .map(|(i, k)| (k.as_str(), i))
            .collect();
        let adj: Vec<Vec<usize>> = component
            .iter()
            .map(|k| {
                upstream
                    .get(k)
                    .into_iter()
                    .flatten()
                    .filter_map(|p| position.get(p.as_str()).copied())
                    .filter(|&p| p != position[k.as_str()])
                    .collect::<BTreeSet<usize>>()
                    .into_iter()
                    .collect()
            })
            .collect();
        let (paths, more) = enumerate(&adj);
        let listed = paths.len();
        for path in paths {
            let keys: Vec<&String> = path.iter().map(|&i| &component[i]).collect();
            place(make(&mut finder, &keys, &component));
        }
        if more {
            capped.push(CappedComponent {
                component: component.clone(),
                listed,
                note: format!(
                    "more cycles exist than the {MAX_CYCLES_PER_COMPONENT} listed per component"
                ),
            });
        }
    }
    // A model that reads itself is not an edge of `upstream`; find it in the source.
    for (key, model) in &pipeline.models {
        let may_have_call = model.raw_text.contains("self(")
            || model.raw_text.contains("self ")
            || model.raw_text.contains("ref(")
            || model.raw_text.contains("ref ")
            || model.raw_text.contains("resolve(")
            || model.raw_text.contains("resolve ");
        let own_text = (may_have_call
            || (model.kind == ModelKind::Incremental && !model.target.name.is_empty()))
            && (model.raw_text.contains("self(")
                || contains_quoted(&model.raw_text, &model.target.name))
            && {
                let origins = finder.origins_inner(key, key, false, true);
                origins.iter().any(|o| {
                    matches!(
                        o.kind,
                        OriginKind::IncrementalSelfReference
                            | OriginKind::Ref
                            | OriginKind::Resolve
                    )
                })
            };
        let read_itself = statement_reads
            .get(key)
            .is_some_and(|reads| reads.iter().any(|r| r.eq_ignore_ascii_case(key)));
        let in_component = upstream.get(key).is_some_and(|p| p.contains(key));
        if (own_text || read_itself) && !in_component {
            place(make(&mut finder, &[key], std::slice::from_ref(key)));
        }
    }
    let order = |c: &Cycle| (c.component.clone(), c.models.clone());
    cycles.sort_by_key(order);
    benign.sort_by_key(order);
    capped.sort_by(|a, b| a.component.cmp(&b.component));
    CycleReport {
        cycles,
        benign,
        capped,
        limits: CycleLimits {
            max_cycles_per_component: MAX_CYCLES_PER_COMPONENT,
            max_edges_per_cycle: MAX_EDGES_PER_CYCLE,
        },
    }
}

/// Whether `haystack` contains `"{name}"` without allocating a formatted string.
fn contains_quoted(haystack: &str, name: &str) -> bool {
    let mut start = 0;
    while let Some(pos) = haystack[start..].find(name) {
        let at = start + pos;
        let end = at + name.len();
        if at > 0
            && haystack.as_bytes()[at - 1] == b'"'
            && haystack.as_bytes().get(end) == Some(&b'"')
        {
            return true;
        }
        start = at + 1;
    }
    false
}

/// A short statement of one cycle: `a -> b -> a` (cut when long).
pub(crate) fn path_text(cycle: &Cycle) -> String {
    let mut parts: Vec<&str> = cycle.models.iter().map(String::as_str).collect();
    if let Some(first) = cycle.models.first() {
        if !cycle.edges_truncated {
            parts.push(first);
        } else {
            parts.push("...");
        }
    }
    parts.join(" -> ")
}

impl CycleReport {
    /// The cycles of the component that holds `model` (true cycles first), or none.
    pub(crate) fn for_model<'a>(&'a self, model: &str) -> Vec<&'a Cycle> {
        self.cycles
            .iter()
            .chain(&self.benign)
            .filter(|c| c.component.iter().any(|m| m == model))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_chain_with_a_loop_and_a_self_read() {
        let n = 100_000;
        let name = |i: usize| format!("m{i:06}");
        // m000000 is read but is not a key
        let mut upstream: BTreeMap<String, BTreeSet<String>> = (1..n)
            .map(|i| (name(i), BTreeSet::from([name(i - 1)])))
            .collect();
        upstream.entry(name(1)).or_default().insert(name(1));
        upstream.entry(name(n - 3)).or_default().insert(name(n - 1));
        assert_eq!(
            cyclic_components(&upstream),
            [vec![name(1)], vec![name(n - 3), name(n - 2), name(n - 1)]]
        );
        let components = condensation(&upstream);
        assert_eq!(components.len(), n - 2);
        assert_eq!(components.last().unwrap().depth, n - 3);
    }
}
