//! An opt-in sidecar from AST nodes back to their exact bytes in the original SQL.
//!
//! The AST carries no spans, and its equality ignores spelling, so `a + 1` written twice in one
//! query gives two equal trees. A plan built from the AST that has to point at "this" occurrence
//! (a diagnostic, a source edit) needs the position from the parser. The `parse_*_with_spans`
//! functions parse exactly as their plain twins do and also return a [`SourceMap`]. The plain
//! parse functions record nothing and cost the same as before.
//!
//! # Using it
//!
//! ```
//! use kumosql_sql::{parse_query_with_spans, Expr, SetExpr};
//!
//! let sql = "SELECT a + 1 AS x, a + 1 AS y FROM t";
//! let parsed = parse_query_with_spans(sql).unwrap();
//! let bound = parsed.spans.bind_query(&parsed.value);
//!
//! let SetExpr::Select(select) = &parsed.value.body else { unreachable!() };
//! let mut found = Vec::new();
//! for item in &select.projection {
//!     let kumosql_sql::SelectItem::Expr { expr, .. } = item else { unreachable!() };
//!     let span = bound.expr_span(expr).unwrap();
//!     found.push((&sql[span.start..span.end], span.start));
//! }
//! // Equal trees, different occurrences.
//! assert_eq!(found, [("a + 1", 7), ("a + 1", 19)]);
//! ```
//!
//! Bind the map to the tree you lower from. `bind_*` takes a borrow, and lookups go by node
//! identity within that borrow, so repeated identical expressions stay apart. Keep the
//! returned [`ExprKey`] to remember an occurrence across a clone or a serialisation: it is the
//! node's place in the [`crate::ast::Visitor`] pre-order, so [`SourceMap::bind_query`] on an equal
//! tree gives the same key for the same node.
//!
//! # What a span is
//!
//! A byte range into the string that was parsed, on UTF-8 boundaries, so `&sql[span.start..span.end]`
//! is the node's text. A span starts at the node's first token and ends after its last one, so it
//! excludes surrounding whitespace and comments. A parenthesised expression is an
//! [`Expr::Nested`] and its span includes the parentheses; the inner expression's span does not.
//! `t.a.b` is one [`Expr::CompoundIdentifier`]. A select item spans from its expression to its
//! alias, and an alias has its own span.
//!
//! # When a span is unavailable
//!
//! The parser records nodes as it builds them, and [`bind_query`](SourceMap::bind_query) pairs
//! the records with the tree you hold, checking every pair by a structural hash. A node it
//! cannot pair is [`SpanUnavailable`], never a guess:
//!
//! * [`SpanUnavailable::NotInTree`]: the node is not part of the bound tree (a clone, or a node you
//!   built);
//! * [`SpanUnavailable::NoSourceRecord`]: the parser built this node without recording it;
//! * [`SpanUnavailable::AlignmentLost`]: an earlier mismatch made later pairs unsafe.
//!
//! The tree must be the one parsed (or an equal clone): bind a tree you rewrote and you get
//! unavailable nodes for the parts that changed. A node is only ever given the span of a record
//! with an equal tree, and the pairing stays in source order, so a changed node cannot take
//! another's place.
//!
//! # Limits
//!
//! * One statement, one query or one expression per parse. Scripts and the extended (Spark /
//!   Calcite) syntax have no `*_with_spans` entry point.
//! * Expressions the parser assembles outside its general expression path have no record: lambda
//!   expressions (`e -> e > 0`), named arguments (`name => value`) and the value keys of `PIVOT` and
//!   `UNPIVOT`. The nodes inside them keep their spans. Statement parts that hold a bare name or
//!   a target rather than an expression (`SET x = ...`) are also unmapped.
//! * Select items are mapped for a `SELECT` projection only, not for pipe `|> SELECT` / `EXTEND` /
//!   `WINDOW`. Aliases of `REPLACE (expr AS name)` and the identifiers of `EXCEPT (...)` are not
//!   expressions and have no span; the item's span covers them.
//! * Binding costs a hash of every node's subtree: quadratic in the depth of a very long operator
//!   chain, with no effect on code that does not bind.

use crate::ast::{
    walk_expr, walk_query, walk_statement, Expr, Query, Select, SelectItem, Statement, Visitor,
};
use crate::error::Result;
use crate::parser::{parse_expr_recorded, parse_statement_recorded};
use crate::token::Span;
use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::marker::PhantomData;

/// A parsed value and the [`SourceMap`] to read its spans with.
#[derive(Debug, Clone)]
pub struct Spanned<T> {
    pub value: T,
    pub spans: SourceMap,
}

/// [`parse_statement`](crate::parse_statement) that also records source spans.
pub fn parse_statement_with_spans(sql: &str) -> Result<Spanned<Statement>> {
    let (value, recorder) = parse_statement_recorded(sql)?;
    Ok(Spanned {
        value,
        spans: SourceMap { recorder },
    })
}

/// [`parse_query`](crate::parse_query) that also records source spans.
pub fn parse_query_with_spans(sql: &str) -> Result<Spanned<Query>> {
    let Spanned { value, spans } = parse_statement_with_spans(sql)?;
    match value {
        Statement::Query(query) => Ok(Spanned {
            value: *query,
            spans,
        }),
        _ => Err(crate::error::SqlError::parse(
            sql,
            Span::new(0, sql.len()),
            "expected a query",
        )),
    }
}

/// [`parse_expr`](crate::parse_expr) that also records source spans.
pub fn parse_expr_with_spans(sql: &str) -> Result<Spanned<Expr>> {
    let (value, recorder) = parse_expr_recorded(sql)?;
    Ok(Spanned {
        value,
        spans: SourceMap { recorder },
    })
}

/// Why a node has no span.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SpanUnavailable {
    /// The node is not part of the bound tree.
    NotInTree,
    /// The parser built the node without recording where it came from.
    NoSourceRecord,
    /// An earlier node could not be paired, so this one is not guessed.
    AlignmentLost,
}

impl std::fmt::Display for SpanUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            SpanUnavailable::NotInTree => "the node is not part of the bound tree",
            SpanUnavailable::NoSourceRecord => "the parser did not record the node's source",
            SpanUnavailable::AlignmentLost => "an earlier mismatch made the pairing unsafe",
        })
    }
}

impl std::error::Error for SpanUnavailable {}

/// The place of an expression in its tree: its index in the [`Visitor`] pre-order
/// (`walk_query`, `walk_statement` or `walk_expr`, the root first). Equal trees give equal keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ExprKey(pub u32);

/// The spans of one select item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ItemSpans {
    /// The whole item: `expr AS alias`, `*`, `t.* EXCEPT (x)`.
    pub item: Span,
    /// The alias name alone (`y` in `a AS y` and in `a y`).
    pub alias: Option<Span>,
}

/// What the parser saw. Bind it to a tree with [`bind_query`](SourceMap::bind_query),
/// [`bind_statement`](SourceMap::bind_statement) or [`bind_expr`](SourceMap::bind_expr).
#[derive(Debug, Clone, Default)]
pub struct SourceMap {
    recorder: Recorder,
}

impl SourceMap {
    pub fn bind_query<'a>(&self, query: &'a Query) -> BoundSourceMap<'a> {
        self.bind(|collector| walk_query(query, collector))
    }

    pub fn bind_statement<'a>(&self, statement: &'a Statement) -> BoundSourceMap<'a> {
        self.bind(|collector| walk_statement(statement, collector))
    }

    pub fn bind_expr<'a>(&self, expr: &'a Expr) -> BoundSourceMap<'a> {
        self.bind(|collector| walk_expr(expr, collector))
    }

    fn bind<'a>(&self, walk: impl FnOnce(&mut Collector)) -> BoundSourceMap<'a> {
        let mut collector = Collector::default();
        walk(&mut collector);
        let records = self.recorder.sorted();

        let expr_hashes: Vec<u64> = collector.exprs.iter().map(|(_, h)| *h).collect();
        let record_hashes: Vec<u64> = records.exprs.iter().map(|r| r.hash).collect();
        let expr_slots = align(&expr_hashes, &record_hashes);

        let select_hashes: Vec<u64> = collector.selects.iter().map(|s| s.hash).collect();
        let record_hashes: Vec<u64> = records.selects.iter().map(|r| r.hash).collect();
        let select_slots = align(&select_hashes, &record_hashes);

        let mut exprs = HashMap::with_capacity(collector.exprs.len());
        let mut spans = Vec::with_capacity(collector.exprs.len());
        for (ordinal, ((address, _), slot)) in collector.exprs.iter().zip(&expr_slots).enumerate() {
            exprs.insert(*address, ordinal as u32);
            spans.push(match slot {
                Slot::Matched(record) => Ok(records.exprs[*record].span),
                Slot::NoRecord => Err(SpanUnavailable::NoSourceRecord),
                Slot::Lost => Err(SpanUnavailable::AlignmentLost),
            });
        }

        let mut items = HashMap::new();
        for (select, slot) in collector.selects.iter().zip(&select_slots) {
            let record = match slot {
                Slot::Matched(record) => Some(&records.selects[*record]),
                _ => None,
            };
            let fits = record.is_some_and(|r| {
                r.items.len() == select.items.len()
                    && r.items
                        .iter()
                        .zip(&select.items)
                        .all(|(r, (_, h))| r.hash == *h)
            });
            for (index, (address, _)) in select.items.iter().enumerate() {
                let entry = match (record, fits) {
                    (Some(record), true) => {
                        let item = &record.items[index];
                        Ok(ItemSpans {
                            item: item.span,
                            alias: item.alias,
                        })
                    }
                    (_, _) if matches!(slot, Slot::Lost) => Err(SpanUnavailable::AlignmentLost),
                    _ => Err(SpanUnavailable::NoSourceRecord),
                };
                items.insert(*address, entry);
            }
        }

        BoundSourceMap {
            exprs,
            spans,
            items,
            _tree: PhantomData,
        }
    }
}

/// A [`SourceMap`] paired with one tree. Lookups take nodes of that tree.
#[derive(Debug, Clone)]
pub struct BoundSourceMap<'a> {
    exprs: HashMap<usize, u32>,
    spans: Vec<std::result::Result<Span, SpanUnavailable>>,
    items: HashMap<usize, std::result::Result<ItemSpans, SpanUnavailable>>,
    _tree: PhantomData<&'a ()>,
}

impl BoundSourceMap<'_> {
    /// The key of an expression of the bound tree.
    pub fn expr_key(&self, expr: &Expr) -> Option<ExprKey> {
        self.exprs
            .get(&(expr as *const Expr as usize))
            .map(|k| ExprKey(*k))
    }

    /// The source span of an expression of the bound tree.
    pub fn expr_span(&self, expr: &Expr) -> std::result::Result<Span, SpanUnavailable> {
        match self.expr_key(expr) {
            Some(key) => self.span_of(key),
            None => Err(SpanUnavailable::NotInTree),
        }
    }

    /// The source span for a key kept from an earlier bind of an equal tree.
    pub fn span_of(&self, key: ExprKey) -> std::result::Result<Span, SpanUnavailable> {
        match self.spans.get(key.0 as usize) {
            Some(span) => *span,
            None => Err(SpanUnavailable::NotInTree),
        }
    }

    /// The spans of a select item (and its alias) of a `SELECT` projection in the bound tree.
    pub fn select_item(
        &self,
        item: &SelectItem,
    ) -> std::result::Result<ItemSpans, SpanUnavailable> {
        self.items
            .get(&(item as *const SelectItem as usize))
            .copied()
            .unwrap_or(Err(SpanUnavailable::NotInTree))
    }

    /// How many expressions the bound tree holds, and how many of them have a span.
    pub fn coverage(&self) -> (usize, usize) {
        (
            self.spans.len(),
            self.spans.iter().filter(|s| s.is_ok()).count(),
        )
    }
}

// ----------------------------------------------------------------------- parser side

#[derive(Debug, Clone, Copy)]
struct ExprRec {
    span: Span,
    hash: u64,
    seq: usize,
}

#[derive(Debug, Clone)]
pub(crate) struct ItemRec {
    span: Span,
    alias: Option<Span>,
    hash: u64,
}

impl ItemRec {
    pub(crate) fn new(span: Span, alias: Option<Span>, item: &SelectItem) -> Self {
        ItemRec {
            span,
            alias,
            hash: hash_of(item),
        }
    }
}

#[derive(Debug, Clone)]
struct SelectRec {
    span: Span,
    hash: u64,
    seq: usize,
    items: Vec<ItemRec>,
}

/// What the parser records while it runs in recording mode.
#[derive(Debug, Clone, Default)]
pub(crate) struct Recorder {
    exprs: Vec<ExprRec>,
    selects: Vec<SelectRec>,
    /// The items of the most recent `parse_select_items`, taken by its `SELECT`.
    pub(crate) pending_items: Vec<ItemRec>,
}

impl Recorder {
    pub(crate) fn push_expr(&mut self, span: Span, expr: &Expr) {
        let seq = self.exprs.len();
        self.exprs.push(ExprRec {
            span,
            hash: hash_of(expr),
            seq,
        });
    }

    pub(crate) fn pop_expr(&mut self) {
        self.exprs.pop();
    }

    pub(crate) fn push_select(&mut self, span: Span, select: &Select, items: Vec<ItemRec>) {
        let seq = self.selects.len();
        self.selects.push(SelectRec {
            span,
            hash: hash_of(select),
            seq,
            items,
        });
    }

    pub(crate) fn mark(&self) -> (usize, usize) {
        (self.exprs.len(), self.selects.len())
    }

    /// Drop what a failed parse attempt recorded.
    pub(crate) fn rewind(&mut self, mark: (usize, usize)) {
        self.exprs.truncate(mark.0);
        self.selects.truncate(mark.1);
    }

    /// The records in tree pre-order: by start, then the wider one first, then the later one
    /// (the parent is recorded after its children).
    fn sorted(&self) -> Sorted {
        let mut exprs = self.exprs.clone();
        exprs.sort_by(|a, b| {
            (
                a.span.start,
                std::cmp::Reverse(a.span.end),
                std::cmp::Reverse(a.seq),
            )
                .cmp(&(
                    b.span.start,
                    std::cmp::Reverse(b.span.end),
                    std::cmp::Reverse(b.seq),
                ))
        });
        // the same node read twice (a retried parse) is one occurrence
        exprs.dedup_by(|b, a| a.span == b.span && a.hash == b.hash);
        let mut selects = self.selects.clone();
        selects.sort_by(|a, b| {
            (
                a.span.start,
                std::cmp::Reverse(a.span.end),
                std::cmp::Reverse(a.seq),
            )
                .cmp(&(
                    b.span.start,
                    std::cmp::Reverse(b.span.end),
                    std::cmp::Reverse(b.seq),
                ))
        });
        selects.dedup_by(|b, a| a.span == b.span && a.hash == b.hash);
        Sorted { exprs, selects }
    }
}

struct Sorted {
    exprs: Vec<ExprRec>,
    selects: Vec<SelectRec>,
}

fn hash_of<T: Hash>(value: &T) -> u64 {
    // `DefaultHasher::new()` has fixed keys: the same input hashes the same within a build.
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

// ------------------------------------------------------------------------ tree side

#[derive(Default)]
struct Collector {
    /// Address and structural hash, in pre-order.
    exprs: Vec<(usize, u64)>,
    selects: Vec<CollectedSelect>,
}

struct CollectedSelect {
    hash: u64,
    items: Vec<(usize, u64)>,
}

impl Visitor for Collector {
    fn visit_expr(&mut self, expr: &Expr) {
        self.exprs
            .push((expr as *const Expr as usize, hash_of(expr)));
    }

    fn visit_select(&mut self, select: &Select) {
        self.selects.push(CollectedSelect {
            hash: hash_of(select),
            items: select
                .projection
                .iter()
                .map(|item| (item as *const SelectItem as usize, hash_of(item)))
                .collect(),
        });
    }
}

enum Slot {
    Matched(usize),
    NoRecord,
    Lost,
}

/// Pair the tree's nodes with the parser's records, both in pre-order, by hash. A node the parser
/// did not record is skipped when the next node fits the current record; a record without a
/// node (the parser read something the tree does not hold) is skipped when the next record
/// fits the current node. Anything else loses the pairing for the rest.
fn align(tree: &[u64], records: &[u64]) -> Vec<Slot> {
    let mut slots = Vec::with_capacity(tree.len());
    let mut j = 0;
    let mut i = 0;
    while i < tree.len() {
        match records.get(j) {
            Some(record) if tree[i] == *record => {
                slots.push(Slot::Matched(j));
                i += 1;
                j += 1;
            }
            Some(record) if tree.get(i + 1) == Some(record) => {
                slots.push(Slot::NoRecord);
                i += 1;
            }
            Some(_) if records.get(j + 1) == Some(&tree[i]) => j += 1,
            _ => {
                slots.extend((i..tree.len()).map(|_| Slot::Lost));
                break;
            }
        }
    }
    slots
}
