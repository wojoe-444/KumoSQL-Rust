//! Shadow lowering of valid queries. IDs are deterministic within one lowering,
//! never evidence of identity across plans. No verdict path calls this module.
//! Unsupported syntax rejects the entire plan. Extend Op before admitting sets
//! (positional alignment), windows (peers), struct elements, sort or limit
//! (order and choice). Never pass a barrier through as an identity operator.

use kumosql_sql::ast::*;
use std::collections::BTreeMap;

mod bound;
pub mod certificate;
mod lower;
#[cfg(test)]
mod tests;

macro_rules! ids {
    ($($name:ident),*) => {$(
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub(super) struct $name(usize);
    )*};
}
ids!(ScopeId, BindingId, SlotId, NodeId, ExprId);

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Source {
    environment: String,
    table: TableName,
}

/// Names and types only. No fallback to declared keys or suffix lookup.
/// A missing entry is open. An entry with a missing type has known layout.
#[derive(Default)]
pub(super) struct Catalog {
    environment: String,
    tables: BTreeMap<Source, Vec<(String, Option<Domain>)>>,
}

#[derive(Clone, PartialEq, Eq)]
pub(super) enum Domain {
    Array(Box<Domain>),
    Int64,
    Float64,
    Bool,
    // None means unresolved collation. Some("") is binary.
    String(Option<String>),
}

#[derive(Clone, PartialEq, Eq)]
pub(super) enum Type {
    Known(Domain),
    Column(Source, String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Nullability {
    NonNull,
    MaybeNull,
    Extended,
}

#[derive(Clone)]
struct Slot {
    name: Option<String>,
    ty: Type,
    nulls: Nullability,
    origin: Lineage,
}

#[derive(Clone, Copy)]
enum Lineage {
    Base(BindingId),
    Element(BindingId),
    Offset(BindingId),
    PivotCell {
        binding: BindingId,
        bucket: usize,
        aggregate: usize,
    },
    UnpivotValue(BindingId, usize),
    UnpivotLabel(BindingId),
    Copy(SlotId),
    Output(ExprId),
}

struct Binding<'a> {
    scope: ScopeId,
    // An anonymous relation contributes columns, but no range variable.
    alias: Option<String>,
    factor: &'a TableFactor,
}

struct Scope<'a> {
    query: &'a Query,
    // Expression subqueries inherit the enclosing frame; derived tables skip their own
    // FROM level and inherit only the enclosing expression-subquery frames.
    correlated_parent: Option<ScopeId>,
}

struct Node {
    scope: ScopeId,
    op: Op,
    // Ordered known positions only. Never treat an open layout as zero columns.
    slots: Vec<SlotId>,
    open: bool,
    arbitrary_representative: bool,
}

enum Op {
    Unit,
    Scan(BindingId, Source),
    Read {
        binding: BindingId,
        definition: NodeId,
    },
    Filter(NodeId, ExprId),
    // Evaluate the array once per input row, before binding its element and
    // optional zero-based offset. LEFT extends both slots after ON.
    Unnest {
        input: NodeId,
        array: ExprId,
        binding: BindingId,
        element: SlotId,
        offset: Option<SlotId>,
        kind: JoinKind,
        on: Option<ExprId>,
    },
    // Group the entire input, including rows matching no bucket. Empty keys
    // mean one global group, even for empty input. Each bucket independently
    // selects a bag by equality (IS NULL for Null), then evaluates each call.
    Pivot {
        input: NodeId,
        binding: BindingId,
        keys: Vec<SlotId>,
        selector: ExprId,
        buckets: Vec<ReshapeLiteral>,
        aggregates: Vec<PivotCall>,
    },
    // Emit one row per input row and entry, retaining duplicate entries.
    // EXCLUDE drops an entry iff every value in this tuple is NULL.
    Unpivot {
        input: NodeId,
        binding: BindingId,
        entries: Vec<UnpivotEntry>,
        include_nulls: bool,
    },
    Join {
        left: NodeId,
        right: NodeId,
        kind: JoinKind,
        on: ExprId,
    },
    Project(NodeId),
    // Fused aggregate and projection. Keys remain available even if hidden.
    Group(NodeId, Grouping),
    Distinct(NodeId),
}

#[derive(Debug, PartialEq, Eq)]
enum ReshapeLiteral {
    Null,
    Int(i64),
    Bool(bool),
    String(String),
}

struct UnpivotEntry {
    values: Vec<SlotId>,
    label: ReshapeLiteral,
}

struct PivotCall {
    function: PivotFunction,
    distinct: bool,
    hazards: Hazards,
}

enum PivotFunction {
    CountStar,
    Count(ExprId),
    CountIf(ExprId),
    Sum(ExprId),
    Min(ExprId),
    Max(ExprId),
}

enum Grouping {
    Global,
    Keys(Vec<ExprId>),
}

enum Origin<'a> {
    Syntax(&'a Expr),
    Star(&'a SelectItem, usize),
}

/// Local obligations, not a summary. Consumers must also walk operands,
/// input nodes and subqueries, including each separate read of a definition.
#[derive(Clone, Copy, Default)]
struct Hazards {
    may_error: bool,
    volatile: bool,
    unresolved: bool,
}

struct Expression<'a> {
    origin: Origin<'a>,
    // Parser occurrence map pending. Never synthesize offsets from printed SQL.
    span: Option<std::ops::Range<usize>>,
    scope: ScopeId,
    kind: Scalar,
    ty: Type,
    nulls: Nullability,
    hazards: Hazards,
}

enum Scalar {
    Ref {
        binding: BindingId,
        slot: SlotId,
        depth: usize,
    },
    Literal,
    Array(Vec<ExprId>),
    InUnnest {
        probe: ExprId,
        array: ExprId,
        negated: bool,
    },
    Cast(ExprId, bool),
    Binary(ExprId, BinaryOperator, ExprId, Coercion),
    CountStar,
    Rand,
    Exists(NodeId),
    Nested(ExprId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Coercion {
    Identity,
    LeftToFloat,
    RightToFloat,
    Unknown,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Barrier {
    Recursive,
    Duplicate,
    SetOrPipe,
    SortOrLimit,
    Window,
    SelectShape,
    Factor,
    Join,
    Grouping,
    OpenStar,
    StarModifier,
    Ambiguous,
    Unresolved,
    Expression,
    Collation,
}

type Result<T> = std::result::Result<T, Barrier>;

#[derive(Default)]
pub(super) struct Plan<'a> {
    scopes: Vec<Scope<'a>>,
    bindings: Vec<Binding<'a>>,
    slots: Vec<Slot>,
    nodes: Vec<Node>,
    expressions: Vec<Expression<'a>>,
}

impl<'a> Plan<'a> {
    fn slot(&mut self, slot: Slot) -> SlotId {
        let id = SlotId(self.slots.len());
        self.slots.push(slot);
        id
    }

    fn node(&mut self, scope: ScopeId, op: Op, slots: Vec<SlotId>, open: bool) -> NodeId {
        let id = NodeId(self.nodes.len());
        // Groups can pick different representatives for collated or floating values.
        let arbitrary = |ty: &Type| !matches!(ty, Type::Known(Domain::Int64 | Domain::Bool));
        let arbitrary_slot = |s: &SlotId| arbitrary(&self.slots[s.0].ty);
        let arbitrary_representative = match &op {
            Op::Pivot { keys, .. } => keys.iter().any(arbitrary_slot),
            Op::Distinct(_) => slots.iter().any(arbitrary_slot),
            Op::Group(_, Grouping::Keys(keys)) => {
                keys.iter().any(|e| arbitrary(&self.expressions[e.0].ty))
            }
            _ => false,
        };
        self.nodes.push(Node {
            scope,
            op,
            slots,
            open,
            arbitrary_representative,
        });
        id
    }
}
