//! Every field of the Malloy model a report column could be: measures, dimensions, the physical
//! columns of each source and, through `join_one`, those of joined sources.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_pipeline::malloy_model::{MalloyJoinRecord, MalloyModel, MalloySourceRecord};
use kumosql_pipeline::Pipeline;
use kumosql_sql::ast::{BinaryOperator, Expr};

use super::canon::{self, Types};
use super::shape::{pair, Pair};
use super::FieldKind;
use crate::metrics::malloy_metrics::resolve_table_name;
use crate::metrics::{lower_malloy_model_measures, MetricDefinition};

/// How many joins a field path goes through.
const MAX_HOPS: usize = 3;
const MAX_DEPTH: usize = 12;

/// One `join_one` on the way to a field.
#[derive(Debug, Clone)]
pub(super) struct Hop {
    pub alias: String,
    /// The column pairs the join equates, the joined side on its primary key.
    pub pairs: BTreeSet<Pair>,
    /// The joined side's key column meaning.
    pub key: String,
}

#[derive(Debug, Clone)]
pub(super) struct Field {
    /// Index of the source the field is queried from.
    pub source: usize,
    /// The path below the source (`order_day`, `buyer.region`).
    pub name: String,
    pub kind: FieldKind,
    pub file: String,
    pub line: Option<u32>,
    /// A dimension's or column's meaning.
    pub meaning: Option<String>,
    /// A measure's definition.
    pub definition: Option<MetricDefinition>,
    pub hops: Vec<Hop>,
}

impl Field {
    pub fn leaf(&self) -> &str {
        self.name.rsplit('.').next().unwrap_or(&self.name)
    }
}

#[derive(Debug, Clone)]
pub(super) struct Source {
    pub name: String,
    pub file: String,
    pub table: Option<String>,
    pub primary_key: Option<String>,
    /// The source's `where:` conditions, as canonical conjuncts.
    pub filters: Vec<BTreeSet<String>>,
    /// Why the source may not be read completely.
    pub unread: Vec<String>,
    /// The names its fields and columns use, lower case.
    pub names: BTreeSet<String>,
    pub joins: Vec<Hop>,
}

pub(super) struct Catalogue {
    pub sources: Vec<Source>,
    pub fields: Vec<Field>,
}

impl Catalogue {
    pub fn read(
        pipeline: &Pipeline,
        malloy: &MalloyModel,
        types: &Types,
        referenced: &BTreeMap<String, BTreeSet<String>>,
    ) -> Catalogue {
        let reader = Reader {
            pipeline,
            malloy,
            types,
            referenced,
        };
        let measures = lower_malloy_model_measures(malloy, Some(pipeline), "malloy");
        let mut out = Catalogue {
            sources: Vec::new(),
            fields: Vec::new(),
        };
        for (index, record) in malloy.sources.iter().enumerate() {
            let table = reader.table(record);
            let mut names: BTreeSet<String> = BTreeSet::new();
            names.extend(
                record
                    .dimensions
                    .iter()
                    .map(|f| f.name.to_ascii_lowercase()),
            );
            names.extend(record.measures.iter().map(|f| f.name.to_ascii_lowercase()));
            names.extend(record.joins.iter().map(|j| j.alias.to_ascii_lowercase()));
            names.extend(reader.columns(record));

            // Filters are lowered as any measure's row scope is.
            let filters = lower_filters(pipeline, record);
            let mut unread = record.unknown.clone();
            unread.extend(
                malloy
                    .unknown
                    .iter()
                    .filter(|u| u.what == record.name && u.file == record.file)
                    .map(|u| u.reason.clone()),
            );
            out.sources.push(Source {
                name: record.name.clone(),
                file: record.file.clone(),
                table: table.clone(),
                primary_key: record.primary_key.clone(),
                filters: canon::clause_sets(filters.iter().map(String::as_str), types),
                unread,
                names,
                joins: reader.hops(record),
            });

            for measure in &record.measures {
                let definition = measures
                    .iter()
                    .find(|m| {
                        m.source_name == record.name
                            && m.name == measure.name
                            && matches!(&m.id, crate::metrics::MetricId::External { asset, .. }
                                if record.file.is_empty() || *asset == record.file)
                    })
                    .map(|m| m.definition.clone());
                out.fields.push(Field {
                    source: index,
                    name: measure.name.clone(),
                    kind: FieldKind::Measure,
                    file: non_empty(&measure.file, &record.file),
                    line: u32::try_from(measure.line).ok().filter(|&n| n > 0),
                    meaning: None,
                    definition,
                    hops: Vec::new(),
                });
            }
            reader.rows(
                record,
                index,
                &mut Vec::new(),
                &mut BTreeSet::new(),
                &mut out.fields,
            );
        }
        out
    }
}

fn non_empty(a: &str, b: &str) -> String {
    if a.is_empty() {
        b.to_string()
    } else {
        a.to_string()
    }
}

/// The source's `where:` conditions lowered with Malloy's `NULL` handling.
fn lower_filters(pipeline: &Pipeline, record: &MalloySourceRecord) -> Vec<String> {
    if record.filters.is_empty() {
        return Vec::new();
    }
    let mut probe = record.clone();
    probe.measures = vec![kumosql_pipeline::malloy_model::MalloyFieldRecord {
        name: "kumo_probe".into(),
        expression: "count()".into(),
        ..Default::default()
    }];
    let model = MalloyModel {
        sources: vec![probe],
        ..Default::default()
    };
    lower_malloy_model_measures(&model, Some(pipeline), "malloy")
        .into_iter()
        .flat_map(|m| m.definition.row_scope)
        .map(|p| p.predicate)
        .collect()
}

struct Reader<'a> {
    pipeline: &'a Pipeline,
    malloy: &'a MalloyModel,
    types: &'a Types,
    referenced: &'a BTreeMap<String, BTreeSet<String>>,
}

impl Reader<'_> {
    fn table(&self, record: &MalloySourceRecord) -> Option<String> {
        record
            .table
            .as_deref()
            .map(|t| resolve_table_name(t, Some(self.pipeline)))
    }

    /// The columns the source's table is known to have.
    fn columns(&self, record: &MalloySourceRecord) -> BTreeSet<String> {
        let Some(table) = self.table(record) else {
            return BTreeSet::new();
        };
        let mut out: BTreeSet<String> = self.types.columns(&table).into_iter().collect();
        out.extend(self.referenced.get(&table).into_iter().flatten().cloned());
        out
    }

    fn target(
        &self,
        record: &MalloySourceRecord,
        join: &MalloyJoinRecord,
    ) -> Option<&MalloySourceRecord> {
        if join.target_type != "source" {
            return None;
        }
        let file = join.target_file.as_deref().unwrap_or(&record.file);
        self.malloy
            .sources
            .iter()
            .find(|s| s.name == join.target && s.file == file)
            .or_else(|| self.malloy.sources.iter().find(|s| s.name == join.target))
    }

    /// The `join_one`s of `record` that reach a whole, unfiltered source on its primary key.
    fn hops(&self, record: &MalloySourceRecord) -> Vec<Hop> {
        record
            .joins
            .iter()
            .filter_map(|join| self.hop(record, join))
            .collect()
    }

    fn hop(&self, record: &MalloySourceRecord, join: &MalloyJoinRecord) -> Option<Hop> {
        if join.kind != "one" {
            return None;
        }
        let target = self.target(record, join)?;
        if !target.filters.is_empty() || !target.unknown.is_empty() {
            return None;
        }
        let table = self.table(record)?;
        let joined = self.table(target)?;
        let key = target
            .primary_key
            .as_deref()?
            .trim_matches('`')
            .to_ascii_lowercase();
        // A key that is a computed dimension is not a column.
        if target
            .dimensions
            .iter()
            .any(|d| d.name.eq_ignore_ascii_case(&key) && d.expression.trim() != key)
        {
            return None;
        }
        let column =
            |t: &str, c: &str| format!("col:{t}.{}", c.trim_matches('`').to_ascii_lowercase());
        let key_meaning = column(&joined, &key);
        let pairs: BTreeSet<Pair> = if join.condition.with_key {
            let [foreign] = join.on_columns.as_slice() else {
                return None;
            };
            if foreign.contains('.') {
                return None;
            }
            std::iter::once(pair(column(&table, foreign), key_meaning.clone())).collect()
        } else {
            let text = join.condition.tokens.join(" ").replace(" . ", ".");
            let parsed = kumosql_sql::parse_expr(&text).ok()?;
            let mut pairs = BTreeSet::new();
            for conjunct in kumosql_pipeline::sqlutil::split_and(&parsed) {
                let Expr::BinaryOp {
                    left,
                    op: BinaryOperator::Eq,
                    right,
                } = conjunct.unnested()
                else {
                    return None;
                };
                let mut own = None;
                let mut theirs = None;
                for side in [left, right] {
                    let parts = kumosql_pipeline::sqlutil::column_parts(side.unnested())?;
                    match parts.as_slice() {
                        [c] => own = Some(column(&table, c)),
                        [q, c] if q.eq_ignore_ascii_case(&join.alias) => {
                            theirs = Some(column(&joined, c))
                        }
                        [q, c] if q.eq_ignore_ascii_case(&record.name) => {
                            own = Some(column(&table, c))
                        }
                        _ => return None,
                    }
                }
                let theirs = theirs?;
                if theirs != key_meaning {
                    return None;
                }
                pairs.insert(pair(own?, theirs));
            }
            pairs
        };
        (!pairs.is_empty()).then(|| Hop {
            alias: join.alias.clone(),
            pairs,
            key: key_meaning,
        })
    }

    /// The meaning of the dimension or column `written` of `record`.
    fn meaning(&self, record: &MalloySourceRecord, written: &str, depth: usize) -> Option<String> {
        if depth > MAX_DEPTH {
            return None;
        }
        let written = written.trim_matches('`');
        if let Some((alias, rest)) = written.split_once('.') {
            let join = record
                .joins
                .iter()
                .find(|j| j.alias.eq_ignore_ascii_case(alias))?;
            self.hop(record, join)?;
            let target = self.target(record, join)?;
            return self.meaning(target, rest, depth + 1);
        }
        let lower = written.to_ascii_lowercase();
        let dimension = record
            .dimensions
            .iter()
            .find(|d| d.name.eq_ignore_ascii_case(written));
        match dimension {
            Some(d) if d.expression.trim().trim_matches('`').to_ascii_lowercase() != lower => {
                canon::malloy_scalar(
                    &d.expression,
                    &mut |name| self.meaning(record, name, depth + 1),
                    self.types,
                )
            }
            _ => {
                let table = self.table(record)?;
                Some(format!("col:{}.{lower}", table.to_ascii_lowercase()))
            }
        }
    }

    /// The dimensions and columns of `record`, under the joins of `hops` from the source
    /// `index`.
    fn rows(
        &self,
        record: &MalloySourceRecord,
        index: usize,
        hops: &mut Vec<Hop>,
        visited: &mut BTreeSet<String>,
        out: &mut Vec<Field>,
    ) {
        let prefix: String = hops.iter().map(|h| format!("{}.", h.alias)).collect();
        let mut push = |name: &str,
                        kind: FieldKind,
                        file: String,
                        line: Option<u32>,
                        meaning: Option<String>| {
            out.push(Field {
                source: index,
                name: format!("{prefix}{name}"),
                kind,
                file,
                line,
                meaning,
                definition: None,
                hops: hops.clone(),
            });
        };
        let mut declared = BTreeSet::new();
        for d in &record.dimensions {
            declared.insert(d.name.to_ascii_lowercase());
            push(
                &d.name,
                FieldKind::Dimension,
                non_empty(&d.file, &record.file),
                u32::try_from(d.line).ok().filter(|&n| n > 0),
                self.meaning(record, &d.name, 0),
            );
        }
        declared.extend(record.measures.iter().map(|m| m.name.to_ascii_lowercase()));
        declared.extend(record.joins.iter().map(|j| j.alias.to_ascii_lowercase()));
        if let Some(table) = self.table(record) {
            for column in self.columns(record) {
                if !declared.contains(&column) {
                    push(
                        &column,
                        FieldKind::Column,
                        record.file.clone(),
                        None,
                        Some(format!("col:{}.{column}", table.to_ascii_lowercase())),
                    );
                }
            }
        }
        if hops.len() >= MAX_HOPS {
            return;
        }
        for join in &record.joins {
            let (Some(hop), Some(target)) = (self.hop(record, join), self.target(record, join))
            else {
                continue;
            };
            if !visited.insert(format!("{}/{}", target.file, target.name)) {
                continue;
            }
            hops.push(hop);
            self.rows(target, index, hops, visited, out);
            hops.pop();
            visited.remove(&format!("{}/{}", target.file, target.name));
        }
    }
}
