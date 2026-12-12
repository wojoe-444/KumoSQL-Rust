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
//! # What a span is
//!
//! A byte range into the string that was parsed, on UTF-8 boundaries, so `&sql[span.start..span.end]`
//! is the node's text. A span starts at the node's first token and ends after its last one, so it
//! excludes surrounding whitespace and comments. A parenthesised expression is an
//! [`Expr::Nested`] and its span includes the parentheses; the inner expression's span does not.
//! `t.a.b` is one [`Expr::CompoundIdentifier`]. A select item spans from its expression to its
//! alias, and an alias has its own span.
//!
//! SQLX offsets are relative to the complete input, including skipped Dataform blocks.
//! An opaque expression stands for its entire interpolation, including any clause keyword
//! supplied by the masker. No source position refers to the temporary masked text.
//!
//! # Binding, and what a bind promises
//!
//! The parser records every expression it builds, in source order, with a structural hash of the
//! node. [`bind_query`](SourceMap::bind_query) and its siblings pair those records with the nodes
//! of the tree you hold, in the order the [`Visitor`] walks them, and a node gets a span only when
//! the pairing is certain:
//!
//! * a node and a record pair only if their hashes are equal, so a node you changed never takes
//!   the span of the text it was parsed from;
//! * where the two sequences differ (a node the parser did not record, a node you removed or
//!   added), the nodes before and after the difference are paired only if every way of lining the
//!   sequences up gives the same pairing. `SELECT x FROM t` bound against the map of
//!   `SELECT x, x FROM t` could mean either `x`, so its `x` has no span; it is not given the first
//!   one;
//! * a node with no certain pairing is [`SpanUnavailable`], never a guess.
//!
//! So bind the tree you parsed, or an equal clone. A tree you rewrote keeps the spans of the parts
//! that are unchanged and unmistakable, and loses the rest.
//!
//! Lookups go by node identity within the borrow `bind_*` took, so repeated identical expressions
//! stay apart. Keep the returned [`ExprKey`] to remember an occurrence across a clone: it is the
//! node's place in the [`Visitor`] pre-order, together with a fingerprint of the tree and map it was
//! made for. [`BoundSourceMap::span_of`] accepts a key only from a bind of an equal tree with an
//! equal map, and answers [`SpanUnavailable::ForeignKey`] for any other. To keep a position across
//! a serialisation, store [`ExprKey::ordinal`] and turn it back with [`BoundSourceMap::key_at`] on
//! the bind of the tree you reloaded; that is you vouching that the tree is the same.
//!
//! # When a span is unavailable
//!
//! * [`SpanUnavailable::NotInTree`]: the node is not part of the bound tree (a clone, or a node you
//!   built);
//! * [`SpanUnavailable::NoSourceRecord`]: the parser built this node without recording it, or the
//!   tree holds a node the parsed text did not;
//! * [`SpanUnavailable::AlignmentLost`]: the tree differs from the parsed one at this node;
//! * [`SpanUnavailable::Ambiguous`]: the tree and the records differ in a way that leaves more
//!   than one equally good pairing for this node (a duplicate was added or removed);
//! * [`SpanUnavailable::ForeignKey`]: the [`ExprKey`] was made for another bind.
//!
//! # Limits
//!
//! * One statement, one query or one expression per parse. `*_with_spans` takes a single
//!   statement (a block or procedure body is one statement); a script of several statements and the
//!   extended (Spark / Calcite) syntax have no entry point.
//! * Every expression the tree holds has a record, including the targets of a script `SET`, lambdas,
//!   named arguments and the `PIVOT` columns. What has no span is what the tree does not hold as an
//!   expression: the keys of an `UNPIVOT` column (`a AS 1`, which [`walk_query`] does not visit),
//!   the targets of `UPDATE ... SET` and `MERGE ... UPDATE SET` (paths, not expressions), the
//!   aliases of `REPLACE (expr AS name)` and the identifiers of `EXCEPT (...)`.
//! * The tree visits a `PIVOT`'s `FOR` column after its `IN` values, so that is the order of its
//!   keys; every other construct is visited in source order.
//! * Select items are mapped for a `SELECT` projection only, not for pipe `|> SELECT` / `EXTEND` /
//!   `WINDOW`.
//! * Two changes to a tree with only repeated nodes between them leave those nodes unavailable
//!   (the pairing between two changes is certain only where a node occurs once on each side).
//!
//! # Cost
//!
//! Recording costs the parser one structural hash per expression it builds; binding costs one per
//! node of the tree, a pass over the records, and a map entry per node. Code that does not ask for
//! spans pays nothing: the plain parse functions make one `Option` check per hook.
//!
//! A chain of binary operators (`a + b + c + ...`, `x OR y OR ...`, `a || b || ...`) is hashed from
//! its operands' hashes, so both costs are linear in its length. Measured in a debug build on one
//! thread, with the plain parse for scale:
//!
//! | `a + a + ...` terms | plain parse | parse with spans | bind |
//! |---|---|---|---|
//! | 1 000 | 4 ms | 6 ms | 5 ms |
//! | 16 000 | 54 ms | 89 ms | 77 ms |
//! | 64 000 | 183 ms | 320 ms | 361 ms |
//!
//! Any other kind of node is hashed over its whole subtree, so a chain of those that nests without
//! parentheses, calls or subqueries (which the parser limits) costs time quadratic in its length, in
//! the parse with spans and again in the bind. `a[1][2][3]...` with 1 000 subscripts parses with
//! spans in 177 ms and binds in 185 ms, with 4 000 in 2.4 s and 2.6 s; `a IS NULL IS NULL ...` with
//! 4 000 links takes 0.8 s for each. Plain parsing of the same text takes under 11 ms. Such
//! chains are not written by hand or generated by anything common; a caller that parses text it
//! does not control should bound its length before asking for spans.
//!
//! (An earlier version of the binary chains paid the quadratic cost too: 16 000 terms took 43 s to
//! parse with spans and 32 s to bind.)

use crate::ast::{
    walk_expr, walk_query, walk_statement, BinaryOperator, Expr, Query, Select, SelectItem,
    Statement, Visitor,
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
#[non_exhaustive]
pub enum SpanUnavailable {
    /// The node is not part of the bound tree.
    NotInTree,
    /// The parser built the node without recording where it came from, or the tree holds a node
    /// that the parsed text did not.
    NoSourceRecord,
    /// The tree differs from the parsed one at this node, so no record is certainly its own.
    AlignmentLost,
    /// More than one pairing fits equally well (a duplicate was added to or removed from the
    /// tree), so the node is not given one of them.
    Ambiguous,
    /// The [`ExprKey`] was made for a different tree or a different map.
    ForeignKey,
}

impl std::fmt::Display for SpanUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            SpanUnavailable::NotInTree => "the node is not part of the bound tree",
            SpanUnavailable::NoSourceRecord => "the parser did not record the node's source",
            SpanUnavailable::AlignmentLost => "the tree differs from the parsed one at this node",
            SpanUnavailable::Ambiguous => "the node pairs with more than one source record",
            SpanUnavailable::ForeignKey => "the key was made for another tree or source map",
        })
    }
}

impl std::error::Error for SpanUnavailable {}

/// The place of an expression in its tree: its index in the [`Visitor`] pre-order
/// (`walk_query`, `walk_statement` or `walk_expr`, the root first), together with a fingerprint of
/// the tree and [`SourceMap`] it was made for. Binds of equal trees with equal maps give equal
/// keys; a key used on any other bind is rejected as [`SpanUnavailable::ForeignKey`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ExprKey {
    ordinal: u32,
    bind: u64,
}

impl ExprKey {
    /// The index in the pre-order. It means something only against the tree it came from: see
    /// [`BoundSourceMap::key_at`].
    pub fn ordinal(&self) -> u32 {
        self.ordinal
    }
}

/// The spans of one select item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ItemSpans {
    /// The whole item: `expr AS alias`, `*`, `t.* EXCEPT (x)`.
    pub item: Span,
    /// The alias name alone (`y` in `a AS y` and in `a y`).
    pub alias: Option<Span>,
}

type Found<T> = std::result::Result<T, SpanUnavailable>;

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

        let tree_hashes: Vec<u64> = collector.exprs.iter().map(|(_, h)| *h).collect();
        let record_hashes: Vec<u64> = records.exprs.iter().map(|r| r.hash).collect();
        let expr_slots = align(&tree_hashes, &record_hashes);

        let record_items: Vec<&ItemRec> = records.selects.iter().flat_map(|s| &s.items).collect();
        let tree_item_hashes: Vec<u64> = collector.items.iter().map(|(_, h)| *h).collect();
        let record_item_hashes: Vec<u64> = record_items.iter().map(|r| r.hash).collect();
        let item_slots = align(&tree_item_hashes, &record_item_hashes);

        // What a key must have been made for: this tree's shape and these records.
        let mut fingerprint = DefaultHasher::new();
        tree_hashes.hash(&mut fingerprint);
        tree_item_hashes.hash(&mut fingerprint);
        for record in &records.exprs {
            (record.span.start, record.span.end, record.hash).hash(&mut fingerprint);
        }
        for record in &record_items {
            (record.span.start, record.span.end, record.hash).hash(&mut fingerprint);
        }
        let id = fingerprint.finish();

        let mut exprs = HashMap::with_capacity(collector.exprs.len());
        let mut spans = Vec::with_capacity(collector.exprs.len());
        for (ordinal, ((address, _), slot)) in collector.exprs.iter().zip(&expr_slots).enumerate() {
            exprs.insert(*address, ordinal as u32);
            spans.push(slot.found(|record| records.exprs[record].span));
        }

        let mut items = HashMap::with_capacity(collector.items.len());
        for ((address, _), slot) in collector.items.iter().zip(&item_slots) {
            items.insert(
                *address,
                slot.found(|record| ItemSpans {
                    item: record_items[record].span,
                    alias: record_items[record].alias,
                }),
            );
        }

        BoundSourceMap {
            id,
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
    id: u64,
    exprs: HashMap<usize, u32>,
    spans: Vec<Found<Span>>,
    items: HashMap<usize, Found<ItemSpans>>,
    _tree: PhantomData<&'a ()>,
}

impl BoundSourceMap<'_> {
    /// The key of an expression of the bound tree.
    pub fn expr_key(&self, expr: &Expr) -> Option<ExprKey> {
        self.exprs
            .get(&(expr as *const Expr as usize))
            .map(|ordinal| ExprKey {
                ordinal: *ordinal,
                bind: self.id,
            })
    }

    /// The source span of an expression of the bound tree.
    pub fn expr_span(&self, expr: &Expr) -> Found<Span> {
        match self.expr_key(expr) {
            Some(key) => self.span_of(key),
            None => Err(SpanUnavailable::NotInTree),
        }
    }

    /// The source span for a key kept from an earlier bind of an equal tree with an equal map.
    /// A key from any other bind is [`SpanUnavailable::ForeignKey`], not another node's span.
    pub fn span_of(&self, key: ExprKey) -> Found<Span> {
        if key.bind != self.id {
            return Err(SpanUnavailable::ForeignKey);
        }
        match self.spans.get(key.ordinal as usize) {
            Some(span) => *span,
            None => Err(SpanUnavailable::NotInTree),
        }
    }

    /// The key for the node at `ordinal` of this bind's pre-order, for a position you stored with
    /// [`ExprKey::ordinal`] and reload against a tree you know is the one it was taken from. `None`
    /// past the end of the tree. This checks nothing about where the ordinal came from.
    pub fn key_at(&self, ordinal: u32) -> Option<ExprKey> {
        ((ordinal as usize) < self.spans.len()).then_some(ExprKey {
            ordinal,
            bind: self.id,
        })
    }

    /// The spans of a select item (and its alias) of a `SELECT` projection in the bound tree.
    pub fn select_item(&self, item: &SelectItem) -> Found<ItemSpans> {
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

// ----------------------------------------------------------------------- hashing

fn hash_of<T: Hash>(value: &T) -> u64 {
    // `DefaultHasher::new()` has fixed keys: the same input hashes the same within a build.
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

fn binary_hash(op: &BinaryOperator, left: u64, right: u64) -> u64 {
    hash_of(&("binary", op, left, right))
}

/// The structural hash both sides use for an expression. A binary operation is hashed from its
/// operands' hashes, so a chain `a + b + c + ...` costs one step per link, not one pass over the
/// whole chain per link; any other node is hashed over its whole subtree. `memo` holds the hashes
/// of binary operations already done, by address.
fn expr_hash(expr: &Expr, memo: &mut HashMap<usize, u64>) -> u64 {
    // walk down the left spine, then fold back up it
    let mut spine = Vec::new();
    let mut node = expr;
    let mut hash = loop {
        match node {
            Expr::BinaryOp { left, .. } => {
                if let Some(known) = memo.get(&(node as *const Expr as usize)) {
                    break *known;
                }
                spine.push(node);
                node = left;
            }
            other => break hash_of(other),
        }
    };
    for node in spine.into_iter().rev() {
        let Expr::BinaryOp { op, right, .. } = node else {
            unreachable!("the spine holds binary operations")
        };
        hash = binary_hash(op, hash, expr_hash(right, memo));
        memo.insert(node as *const Expr as usize, hash);
    }
    hash
}

// ----------------------------------------------------------------------- parser side

/// A record the parser had already made, kept so the node built from it can use its hash.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Hint {
    span: Span,
    hash: u64,
    kind: std::mem::Discriminant<Expr>,
}

/// Where a record sorts: by start, then the wider first, then the later one (a parent is recorded
/// after its children). It is the record's span except where the tree visits a node out of source
/// order (see [`Recorder::visit_later`]).
#[derive(Debug, Clone, Copy)]
struct Order {
    start: (usize, usize),
    end: (usize, usize),
}

impl Order {
    fn of(span: Span) -> Self {
        Order {
            start: (span.start, 0),
            end: (span.end, 0),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct ExprRec {
    span: Span,
    hash: u64,
    seq: usize,
    kind: std::mem::Discriminant<Expr>,
    order: Order,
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
    /// The record made last, if any: what the expression just built from it can reuse.
    pub(crate) fn last_hint(&self) -> Option<Hint> {
        self.exprs.last().map(|r| Hint {
            span: r.span,
            hash: r.hash,
            kind: r.kind,
        })
    }

    /// Record `expr`. `left` is [`last_hint`](Recorder::last_hint) from before `expr` was built
    /// from the expression that starts at the same place; a binary operation uses it, and the
    /// record made last since, as its operands' hashes instead of hashing them again.
    pub(crate) fn push_expr(&mut self, span: Span, expr: &Expr, left: Option<Hint>) {
        let hash = match expr {
            Expr::BinaryOp {
                left: l,
                op,
                right: r,
            } => {
                let known_left = left
                    .filter(|h| {
                        h.span.start == span.start && h.kind == std::mem::discriminant(&**l)
                    })
                    .map(|h| h.hash);
                let known_right = self
                    .exprs
                    .last()
                    .filter(|rec| {
                        rec.span.end == span.end
                            && left.is_none_or(|h| rec.span.start >= h.span.end)
                            && rec.kind == std::mem::discriminant(&**r)
                    })
                    .map(|rec| rec.hash);
                let mut memo = HashMap::new();
                binary_hash(
                    op,
                    known_left.unwrap_or_else(|| expr_hash(l, &mut memo)),
                    known_right.unwrap_or_else(|| expr_hash(r, &mut memo)),
                )
            }
            other => hash_of(other),
        };
        let seq = self.exprs.len();
        self.exprs.push(ExprRec {
            span,
            hash,
            seq,
            kind: std::mem::discriminant(expr),
            order: Order::of(span),
        });
    }

    pub(crate) fn pop_expr(&mut self) {
        self.exprs.pop();
    }

    pub(crate) fn push_select(&mut self, span: Span, items: Vec<ItemRec>) {
        let seq = self.selects.len();
        self.selects.push(SelectRec { span, seq, items });
    }

    pub(crate) fn mark(&self) -> (usize, usize) {
        (self.exprs.len(), self.selects.len())
    }

    /// Drop what a failed parse attempt recorded.
    pub(crate) fn rewind(&mut self, mark: (usize, usize)) {
        self.exprs.truncate(mark.0);
        self.selects.truncate(mark.1);
    }

    /// Make the expression records `range` sort as if they sat at `anchor`, in their own order,
    /// because the tree visits them after what the source has next to them
    /// (`PIVOT (agg FOR col IN (...))` is visited as `agg`, the `IN` values, then `col`). `first`
    /// is the byte offset where they start in the source, `anchor` a byte offset after everything
    /// they must follow and before everything after them.
    pub(crate) fn visit_later(
        &mut self,
        range: std::ops::Range<usize>,
        first: usize,
        anchor: usize,
    ) {
        let end = range.end.min(self.exprs.len());
        for rec in &mut self.exprs[range.start.min(end)..end] {
            rec.order = Order {
                start: (anchor, 1 + rec.span.start - first),
                end: (anchor, 1 + rec.span.end - first),
            };
        }
    }

    /// The records in tree pre-order.
    fn sorted(&self) -> Sorted {
        let mut exprs = self.exprs.clone();
        exprs.sort_by(|a, b| {
            (
                a.order.start,
                std::cmp::Reverse(a.order.end),
                std::cmp::Reverse(a.seq),
            )
                .cmp(&(
                    b.order.start,
                    std::cmp::Reverse(b.order.end),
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
        selects.dedup_by(|b, a| {
            a.span == b.span
                && a.items.len() == b.items.len()
                && a.items.iter().zip(&b.items).all(|(x, y)| x.hash == y.hash)
        });
        Sorted { exprs, selects }
    }
}

struct Sorted {
    exprs: Vec<ExprRec>,
    selects: Vec<SelectRec>,
}

// ------------------------------------------------------------------------ tree side

#[derive(Default)]
struct Collector {
    /// Address and structural hash of every expression, in pre-order.
    exprs: Vec<(usize, u64)>,
    /// Address and hash of every `SELECT` item, in the pre-order of their selects.
    items: Vec<(usize, u64)>,
    memo: HashMap<usize, u64>,
}

impl Visitor for Collector {
    fn visit_expr(&mut self, expr: &Expr) {
        let hash = expr_hash(expr, &mut self.memo);
        self.exprs.push((expr as *const Expr as usize, hash));
    }

    fn visit_select(&mut self, select: &Select) {
        self.items.extend(
            select
                .projection
                .iter()
                .map(|item| (item as *const SelectItem as usize, hash_of(item))),
        );
    }
}

// ------------------------------------------------------------------------ alignment

/// What the alignment decided for one tree node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slot {
    /// Paired with the record at this index.
    Matched(usize),
    /// No record, and no record is left for it.
    NoRecord,
    /// The tree differs from the records here.
    Changed,
    /// More than one pairing fits.
    Ambiguous,
}

impl Slot {
    fn found<T>(self, record: impl FnOnce(usize) -> T) -> Found<T> {
        match self {
            Slot::Matched(index) => Ok(record(index)),
            Slot::NoRecord => Err(SpanUnavailable::NoSourceRecord),
            Slot::Changed => Err(SpanUnavailable::AlignmentLost),
            Slot::Ambiguous => Err(SpanUnavailable::Ambiguous),
        }
    }
}

/// How many times `solve` splits at anchors inside a stretch before it gives up on it.
const ANCHOR_DEPTH: usize = 24;

/// Pair the tree's nodes with the parser's records (both in pre-order, as hashes) so that a node
/// is paired only when no other pairing of the same quality exists. Everything else is reported
/// as unpaired, and why, rather than given the nearest fit.
///
/// The model is that the records are the nodes of the parsed tree: the tree may hold extra nodes
/// (ones the parser built without recording), and, if it was rewritten, lack some or differ in
/// some.
fn align(tree: &[u64], records: &[u64]) -> Vec<Slot> {
    let mut slots = vec![Slot::Changed; tree.len()];
    solve(
        tree,
        records,
        (0, tree.len()),
        (0, records.len()),
        0,
        &mut slots,
    );
    slots
}

fn common_prefix(a: &[u64], b: &[u64]) -> usize {
    a.iter().zip(b).take_while(|(x, y)| x == y).count()
}

fn common_suffix(a: &[u64], b: &[u64]) -> usize {
    a.iter()
        .rev()
        .zip(b.iter().rev())
        .take_while(|(x, y)| x == y)
        .count()
}

/// Pair `tree[t.0..t.1]` with `records[r.0..r.1]`.
///
/// Trim what both ends share. The two ends can be trimmed in either order, and when the two orders
/// leave different middles, the difference could sit anywhere between them (a duplicate added to
/// or removed from a run of equal nodes): that whole stretch of tree nodes is ambiguous. Nodes in
/// the part both orders trim stay paired. What is left in the middle is split at the hashes that
/// occur once on each side, which can only belong together, and the pieces between are solved the
/// same way.
fn solve(
    tree: &[u64],
    records: &[u64],
    t: (usize, usize),
    r: (usize, usize),
    depth: usize,
    slots: &mut [Slot],
) {
    let (tl, rl) = (t.1 - t.0, r.1 - r.0);
    if tl == 0 {
        return;
    }
    if rl == 0 {
        slots[t.0..t.1].fill(Slot::NoRecord);
        return;
    }
    let (ts, rs) = (&tree[t.0..t.1], &records[r.0..r.1]);

    let prefix = common_prefix(ts, rs);
    if prefix == tl && prefix == rl {
        for k in 0..tl {
            slots[t.0 + k] = Slot::Matched(r.0 + k);
        }
        return;
    }
    // prefix first, then the suffix of what is left ...
    let suffix = common_suffix(&ts[prefix..], &rs[prefix..]);
    // ... and suffix first, then the prefix of what is left
    let suffix_first = common_suffix(ts, rs);
    let prefix_last = common_prefix(&ts[..tl - suffix_first], &rs[..rl - suffix_first]);

    // the shorter prefix and the shorter suffix are common to both orders
    let (keep_front, keep_back) = (prefix_last, suffix);
    for k in 0..keep_front {
        slots[t.0 + k] = Slot::Matched(r.0 + k);
    }
    for k in 0..keep_back {
        slots[t.1 - 1 - k] = Slot::Matched(r.1 - 1 - k);
    }
    let middle_t = (t.0 + keep_front, t.1 - keep_back);
    if prefix != prefix_last {
        slots[middle_t.0..middle_t.1].fill(Slot::Ambiguous);
        return;
    }
    let middle_r = (r.0 + keep_front, r.1 - keep_back);
    if middle_t.0 == middle_t.1 {
        return;
    }
    if middle_r.0 == middle_r.1 {
        slots[middle_t.0..middle_t.1].fill(Slot::NoRecord);
        return;
    }
    // both sides have something the other lacks
    let anchors = if depth < ANCHOR_DEPTH {
        anchors(tree, records, middle_t, middle_r)
    } else {
        Vec::new()
    };
    if anchors.is_empty() {
        slots[middle_t.0..middle_t.1].fill(Slot::Changed);
        return;
    }
    let (mut next_t, mut next_r) = (middle_t.0, middle_r.0);
    for (ti, ri) in anchors {
        solve(tree, records, (next_t, ti), (next_r, ri), depth + 1, slots);
        slots[ti] = Slot::Matched(ri);
        next_t = ti + 1;
        next_r = ri + 1;
    }
    solve(
        tree,
        records,
        (next_t, middle_t.1),
        (next_r, middle_r.1),
        depth + 1,
        slots,
    );
}

/// The (tree, record) index pairs of hashes that occur exactly once in each range and sit in the
/// same order on both sides, leaving out any pair that is crossed by another.
fn anchors(
    tree: &[u64],
    records: &[u64],
    t: (usize, usize),
    r: (usize, usize),
) -> Vec<(usize, usize)> {
    // hash -> how many times it occurs in the range, and where it first does
    fn census(hashes: &[u64], range: (usize, usize)) -> HashMap<u64, (usize, usize)> {
        let mut seen: HashMap<u64, (usize, usize)> = HashMap::new();
        for (index, hash) in hashes.iter().enumerate().take(range.1).skip(range.0) {
            seen.entry(*hash).or_insert((0, index)).0 += 1;
        }
        seen
    }
    let in_tree = census(tree, t);
    let in_records = census(records, r);
    let pairs: Vec<(usize, usize)> = (t.0..t.1)
        .filter_map(|i| match (in_tree[&tree[i]], in_records.get(&tree[i])) {
            ((1, _), Some(&(1, j))) => Some((i, j)),
            _ => None,
        })
        .collect();
    // a pair stays only if no pair before it has a larger record index and none after it a smaller
    let mut keep = vec![true; pairs.len()];
    let mut highest = None;
    for (k, (_, j)) in pairs.iter().enumerate() {
        if highest.is_some_and(|h| h > *j) {
            keep[k] = false;
        }
        highest = highest.max(Some(*j));
    }
    let mut lowest = None;
    for (k, (_, j)) in pairs.iter().enumerate().rev() {
        if lowest.is_some_and(|l| l < *j) {
            keep[k] = false;
        }
        lowest = Some(lowest.map_or(*j, |l: usize| l.min(*j)));
    }
    pairs
        .into_iter()
        .zip(keep)
        .filter_map(|(pair, keep)| keep.then_some(pair))
        .collect()
}
