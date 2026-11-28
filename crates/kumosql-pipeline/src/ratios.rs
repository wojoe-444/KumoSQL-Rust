//! The loaded project as the ratio check sees it ([`kumosql_types::ratio_check::RatioContext`]).
//!
//! Table resolution, the parsed query of each model, output columns and the column lineage come
//! from the [`Pipeline`]; a declared source's grain from its declaration's unique keys. Column
//! meanings and derived grains are the table profiles, which live above this crate: a caller that
//! has them passes [`ProfileHooks`]; without them the parts of a ratio stay `unknown` (never a
//! wrong finding).

use kumosql_sql::ast::{Query, TableName};
use kumosql_types::ratio_check::{HopSource, HopTransform, LineageHop, RatioContext, TableRead};

use crate::pipeline::Pipeline;
use crate::types::{ColumnRef, LineageStatus, Transform};

type ProfileHook<'a> = Box<dyn Fn(&str) -> Option<TableRead> + 'a>;
type QueryHook<'a> = Box<dyn Fn(&Query) -> Option<TableRead> + 'a>;
type GrainHook<'a> = Box<dyn Fn(&str) -> Option<Vec<String>> + 'a>;

/// Optional column meanings and grains (table profiles), for callers that have them.
#[derive(Default)]
pub struct ProfileHooks<'a> {
    /// The meanings and grain of a model.
    pub profile: Option<ProfileHook<'a>>,
    /// The meanings and grain of a query (a CTE or subquery as a query of its own).
    pub profile_query: Option<QueryHook<'a>>,
    /// The stated grain of a source table (overrides the declaration's unique keys).
    pub source_grain: Option<GrainHook<'a>>,
}

/// A [`Pipeline`] as a [`RatioContext`].
pub struct PipelineRatios<'p> {
    pub pipeline: &'p Pipeline,
    pub hooks: ProfileHooks<'p>,
}

impl<'p> PipelineRatios<'p> {
    pub fn new(pipeline: &'p Pipeline) -> Self {
        PipelineRatios {
            pipeline,
            hooks: ProfileHooks::default(),
        }
    }

    pub fn with_hooks(pipeline: &'p Pipeline, hooks: ProfileHooks<'p>) -> Self {
        PipelineRatios { pipeline, hooks }
    }
}

impl RatioContext for PipelineRatios<'_> {
    fn resolve(&self, table: &TableName) -> Option<String> {
        if table.name.starts_with("__sqlx_token_") {
            return None;
        }
        let key = self.pipeline.resolve(&table.dotted())?;
        (self.pipeline.models.contains_key(&key) || self.pipeline.sources.contains_key(&key))
            .then_some(key)
    }

    fn is_model(&self, key: &str) -> bool {
        self.pipeline.models.contains_key(key)
    }

    fn parsed(&self, key: &str) -> Option<&Query> {
        self.pipeline.parsed_queries().get(key)
    }

    fn columns(&self, key: &str) -> Option<Vec<String>> {
        if self.pipeline.models.contains_key(key) {
            let outputs = self.pipeline.output_columns(key);
            return (!outputs.is_empty()).then_some(outputs);
        }
        let declared = self.pipeline.source_schema.get(key).or_else(|| {
            self.pipeline
                .source_schema
                .iter()
                .find(|(name, _)| self.pipeline.resolve(name).as_deref() == Some(key))
                .map(|(_, c)| c)
        })?;
        Some(declared.keys().cloned().collect())
    }

    fn hop(&self, key: &str, column: &str) -> Option<LineageHop> {
        let records = self.pipeline.explain_lineage();
        let record = records.get(&ColumnRef::new(key, column)).or_else(|| {
            records
                .iter()
                .find(|(r, _)| {
                    r.table == key && r.path.is_empty() && r.column.eq_ignore_ascii_case(column)
                })
                .map(|(_, rec)| rec)
        })?;
        let transform = match (record.status, record.transform) {
            (LineageStatus::Constant, _) | (_, Transform::Literal) => HopTransform::Constant,
            (_, Transform::Passthrough) => HopTransform::Passthrough,
            (_, Transform::Rename) => HopTransform::Renamed,
            _ => HopTransform::Other,
        };
        Some(LineageHop {
            transform,
            sources: record
                .sources
                .iter()
                .map(|s| HopSource {
                    table: s.table.clone(),
                    column: s.column.clone(),
                    has_path: !s.path.is_empty(),
                })
                .collect(),
        })
    }

    fn profile(&self, key: &str) -> Option<TableRead> {
        self.hooks.profile.as_ref().and_then(|f| f(key))
    }

    fn source_grain(&self, key: &str) -> Option<Vec<String>> {
        if let Some(hook) = &self.hooks.source_grain {
            return hook(key);
        }
        self.pipeline
            .source_unique_keys
            .get(key)
            .and_then(|keys| keys.first().cloned())
    }

    fn profile_query(&self, query: &Query) -> Option<TableRead> {
        self.hooks.profile_query.as_ref().and_then(|f| f(query))
    }
}
