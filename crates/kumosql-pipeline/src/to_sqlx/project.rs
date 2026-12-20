//! The project side of `to-sqlx`: how a generated model is made to follow the project it joins.
//!
//! [`convert_with`](super::convert_with) takes a [`Project`]. The project answers two questions
//! for each generated model: which `ref()` stands for a table the SQL reads (so a declared table is
//! never written raw), and what extra config the model should carry (tags, description, key
//! assertions) with the source of each value. It also reports an existing model that already
//! returns the query. This module holds only the shapes of those answers; the analysis lives in
//! `kumosql_refactor::sqlx_project`.

use serde::Serialize;

/// What a generated model looks like to the project.
#[derive(Debug, Clone, Copy)]
pub struct ModelDraft<'a> {
    /// The 1-based position of the model's file in the result.
    pub index: usize,
    /// The target as written, outermost part first (`[project, dataset, name]`, or fewer).
    pub target: &'a [String],
    /// `table` or `view`.
    pub kind: &'a str,
    /// The query as read from the input, before any `ref()` was written.
    pub sql: &'a str,
    /// The config fields the converter already wrote (`description: "..."` and so on).
    pub config: &'a [String],
}

/// A project the converter can ask about tables and models.
pub trait Project {
    /// The `${ref(...)}` that stands for the table `parts` names (one to three parts as written),
    /// or `None` when the project does not declare it. `own` is the target of the model being
    /// written: a model never refers to itself.
    fn reference(&self, parts: &[String], own: &[String]) -> Option<String>;

    /// Config lines and notes for one generated model.
    fn enrich(&mut self, draft: &ModelDraft<'_>) -> Enrichment;

    /// How the project writes `ref()`: `one_part` or `two_part`, with the evidence.
    fn style(&self) -> (String, Vec<String>);
}

/// What a [`Project`] adds to one model.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Enrichment {
    /// Config lines to append inside `config { ... }`, without trailing commas.
    pub config: Vec<String>,
    pub fields: Vec<ConfigField>,
    pub reuse: Vec<Reuse>,
    pub violations: Vec<Violation>,
    /// Appended to the conversion's warnings.
    pub warnings: Vec<String>,
}

/// One source of a config value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FieldSource {
    /// `docs_page`, `proved_fact`, `convention` or `input_sql`.
    pub kind: String,
    /// The page, the proof's reason or the rule, in words.
    pub detail: String,
}

/// A config field the project filled in, with where each value came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConfigField {
    /// `description`, `tags`, `uniqueKey` or `nonNull`.
    pub field: String,
    pub values: Vec<String>,
    pub sources: Vec<FieldSource>,
}

/// A broken convention rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Violation {
    pub rule: String,
    pub message: String,
}

/// An existing model that holds the query's logic, with the proof.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Reuse {
    /// The existing model's key.
    pub model: String,
    pub path: String,
    /// `equivalent` (the model returns exactly the query's rows) or `containing` (the model
    /// returns every row the query returns, and the query is a filter over it).
    pub relation: String,
    /// The `ref()` to read it by.
    pub reference: String,
    /// The query rewritten to read the model. Proved equivalent to the original.
    pub proposed_query: String,
    /// Always `proven`: only a proof the project's admission policy accepts is reported.
    pub verdict: String,
    pub reason: String,
    pub assumptions: Vec<String>,
}

/// A raw table reference that became a `ref()`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Rewrite {
    pub from: String,
    pub to: String,
}

/// What the project did to one generated model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ModelReport {
    pub path: String,
    pub target: String,
    pub rewritten_references: Vec<Rewrite>,
    /// Tables the model reads that the project does not declare; they stay raw.
    pub undeclared_tables: Vec<String>,
    pub config: Vec<ConfigField>,
    pub reuse: Vec<Reuse>,
    pub convention_violations: Vec<Violation>,
}

/// What the project changed in a conversion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProjectReport {
    /// `one_part` or `two_part`.
    pub reference_style: String,
    pub style_evidence: Vec<String>,
    pub models: Vec<ModelReport>,
    /// Every table left raw, sorted.
    pub undeclared_tables: Vec<String>,
}
