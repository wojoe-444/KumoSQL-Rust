//! The abstract values the interpreter computes with.
//!
//! A [`Val`] is what the interpreter knows about one value of one abstract row: the nodes it is
//! computed from (`d`, direct), the nodes that decide whether or which value it gets (`i`,
//! indirect: filters, join keys, `CASE` conditions, control flow), its known shape (struct
//! fields, array element) and a small domain of possible constants used to prune paths that can
//! never run. A [`Node`] is either an [`Origin`] (a leaf: an external column, a file column, a
//! constant) or a [`Write`] made earlier in the script, so the full chain of hops stays
//! available.

use std::collections::BTreeSet;
use std::fmt;

use serde::{Deserialize, Serialize};

/// Where a value ultimately comes from: a leaf of the lineage graph.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Origin {
    /// A column (or struct field path) of a table or view as it was before the script ran:
    /// a table the script did not create, read from outside. Pseudo-columns such as
    /// `_PARTITIONTIME` and `_TABLE_SUFFIX` are columns too.
    Column { table: String, path: Vec<String> },
    /// The set of rows of such a table (`COUNT(*)`, `ROW_NUMBER()`, `WITH OFFSET`).
    Rows { table: String },
    /// A column of the files a `LOAD DATA` or external table reads (`uris` joined by `,`).
    File { uris: String, path: Vec<String> },
    /// The set of rows of those files.
    FileRows { uris: String },
    /// A constant written in SQL: a literal, the implicit `NULL` of a column an `INSERT`
    /// leaves out, the `NULL` an added column has in existing rows. `text` is the SQL.
    Constant { text: String },
    /// A function whose value reads no column (`CURRENT_TIMESTAMP()`, `RAND()`,
    /// `GENERATE_UUID()`, `SESSION_USER()`, a system variable).
    Function { name: String },
    /// A query parameter supplied when the script runs (`@name`, `?`).
    Parameter { name: String },
}

impl Origin {
    pub fn column(table: impl Into<String>, column: impl Into<String>) -> Origin {
        Origin::Column {
            table: table.into(),
            path: vec![column.into()],
        }
    }

    pub fn constant(text: impl Into<String>) -> Origin {
        Origin::Constant { text: text.into() }
    }

    /// The origin with `field` appended to its path, for column-like origins; constants,
    /// functions and row sets stay whole.
    pub(crate) fn field(&self, field: &str) -> Origin {
        match self {
            Origin::Column { table, path } => {
                let mut path = path.clone();
                path.push(field.to_lowercase());
                Origin::Column {
                    table: table.clone(),
                    path,
                }
            }
            Origin::File { uris, path } => {
                let mut path = path.clone();
                path.push(field.to_lowercase());
                Origin::File {
                    uris: uris.clone(),
                    path,
                }
            }
            other => other.clone(),
        }
    }
}

impl fmt::Display for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Origin::Column { table, path } => write!(f, "{table}.{}", path.join(".")),
            Origin::Rows { table } => write!(f, "rows({table})"),
            Origin::File { uris, path } => write!(f, "file({uris}).{}", path.join(".")),
            Origin::FileRows { uris } => write!(f, "rows(file({uris}))"),
            Origin::Constant { text } => write!(f, "constant({text})"),
            Origin::Function { name } => write!(f, "function({name})"),
            Origin::Parameter { name } => write!(f, "parameter({name})"),
        }
    }
}

pub type WriteId = usize;

/// A node of the lineage graph: a leaf, or (a field path of) the value one write stored.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Node {
    Origin(Origin),
    Write { id: WriteId, path: Vec<String> },
}

impl Node {
    pub fn write(id: WriteId) -> Node {
        Node::Write {
            id,
            path: Vec::new(),
        }
    }

    pub fn field(&self, field: &str) -> Node {
        match self {
            Node::Origin(o) => Node::Origin(o.field(field)),
            Node::Write { id, path } => {
                let mut path = path.clone();
                path.push(field.to_lowercase());
                Node::Write { id: *id, path }
            }
        }
    }
}

pub(crate) type Nodes = BTreeSet<Node>;

/// The constants a value can take, as SQL literal text, when there are few enough to list.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) enum Dom {
    /// Nothing known.
    #[default]
    Any,
    /// Never NULL, otherwise unknown.
    NonNull,
    /// One of these constants (each a SQL literal: `1`, `'a'`, `NULL`, `TRUE`, ...).
    Consts(BTreeSet<String>),
    /// An INT64 between the bounds (inclusive, `None` unbounded), or NULL when `null`.
    Int {
        lo: Option<i128>,
        hi: Option<i128>,
        null: bool,
    },
}

pub(crate) const MAX_CONSTS: usize = 16;

impl Dom {
    pub fn constant(text: impl Into<String>) -> Dom {
        Dom::Consts(BTreeSet::from([text.into()]))
    }

    /// An INT64 range, listed as constants when it is small.
    pub fn int(lo: Option<i128>, hi: Option<i128>, null: bool) -> Dom {
        if let (Some(l), Some(h)) = (lo, hi) {
            if h < l {
                return if null {
                    Dom::constant("NULL")
                } else {
                    Dom::Consts(BTreeSet::new())
                };
            }
            if h - l < 8 {
                let mut c: BTreeSet<String> = (l..=h).map(|v| v.to_string()).collect();
                if null {
                    c.insert("NULL".to_string());
                }
                return Dom::Consts(c);
            }
        }
        Dom::Int { lo, hi, null }
    }

    /// As an INT64 range, when it is one (integer constants count).
    pub fn as_int(&self) -> Option<(Option<i128>, Option<i128>, bool)> {
        match self {
            Dom::Int { lo, hi, null } => Some((*lo, *hi, *null)),
            Dom::Consts(c) if !c.is_empty() => {
                let mut lo: Option<i128> = None;
                let mut hi: Option<i128> = None;
                let mut null = false;
                for x in c {
                    if x == "NULL" {
                        null = true;
                        continue;
                    }
                    let v: i128 = x.parse().ok()?;
                    lo = Some(lo.map_or(v, |l| l.min(v)));
                    hi = Some(hi.map_or(v, |h| h.max(v)));
                }
                lo?;
                Some((lo, hi, null))
            }
            _ => None,
        }
    }

    /// The same, without NULL.
    pub fn non_null(&self) -> Dom {
        match self {
            Dom::Consts(c) => {
                let nn: BTreeSet<String> = c.iter().filter(|x| *x != "NULL").cloned().collect();
                if nn.is_empty() {
                    Dom::NonNull
                } else {
                    Dom::Consts(nn)
                }
            }
            Dom::Int { lo, hi, .. } => Dom::int(*lo, *hi, false),
            _ => Dom::NonNull,
        }
    }

    pub fn join(&self, other: &Dom) -> Dom {
        let int_side = matches!(self, Dom::Int { .. }) || matches!(other, Dom::Int { .. });
        if int_side {
            if let (Some((l1, h1, n1)), Some((l2, h2, n2))) = (self.as_int(), other.as_int()) {
                let lo = match (l1, l2) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    _ => None,
                };
                let hi = match (h1, h2) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    _ => None,
                };
                return Dom::int(lo, hi, n1 || n2);
            }
            // an all-NULL side keeps the range
            match (self, other) {
                (Dom::Int { lo, hi, .. }, d) | (d, Dom::Int { lo, hi, .. }) if d.always_null() => {
                    return Dom::int(*lo, *hi, true);
                }
                _ => {}
            }
            return if self.may_be_null() || other.may_be_null() {
                Dom::Any
            } else {
                Dom::NonNull
            };
        }
        match (self, other) {
            (Dom::Consts(a), Dom::Consts(b)) => {
                let all: BTreeSet<String> = a.union(b).cloned().collect();
                if all.len() > MAX_CONSTS {
                    if all.contains("NULL") {
                        Dom::Any
                    } else {
                        Dom::NonNull
                    }
                } else {
                    Dom::Consts(all)
                }
            }
            (Dom::NonNull, Dom::NonNull) => Dom::NonNull,
            (Dom::NonNull, Dom::Consts(c)) | (Dom::Consts(c), Dom::NonNull) => {
                if c.contains("NULL") {
                    Dom::Any
                } else {
                    Dom::NonNull
                }
            }
            _ => Dom::Any,
        }
    }

    /// Whether the value can be NULL.
    pub fn may_be_null(&self) -> bool {
        match self {
            Dom::Any => true,
            Dom::NonNull => false,
            Dom::Consts(c) => c.contains("NULL"),
            Dom::Int { null, .. } => *null,
        }
    }

    /// Whether the value is always NULL.
    pub fn always_null(&self) -> bool {
        matches!(self, Dom::Consts(c) if c.len() == 1 && c.contains("NULL"))
    }

    pub fn consts(&self) -> Option<&BTreeSet<String>> {
        match self {
            Dom::Consts(c) => Some(c),
            _ => None,
        }
    }
}

/// The known structure of a value.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) enum Shape {
    #[default]
    Opaque,
    /// A struct built in SQL, with each field's own value.
    Struct(Vec<(String, Val)>),
    /// An array built in SQL, with what its elements are made of.
    Array(Box<Val>),
}

/// What the interpreter knows about a value. `d` and `i` always describe the whole value.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Val {
    pub d: Nodes,
    pub i: Nodes,
    pub shape: Shape,
    pub dom: Dom,
}

impl Val {
    pub fn origin(origin: Origin) -> Val {
        Val {
            d: BTreeSet::from([Node::Origin(origin)]),
            ..Val::default()
        }
    }

    pub fn constant(text: &str) -> Val {
        Val {
            d: BTreeSet::from([Node::Origin(Origin::constant(text))]),
            dom: Dom::constant(text),
            ..Val::default()
        }
    }

    /// A value with no sources (a NULL a join pads, an empty aggregate).
    pub fn empty_null() -> Val {
        Val {
            dom: Dom::constant("NULL"),
            ..Val::default()
        }
    }

    /// Everything the value depends on.
    pub fn all(&self) -> Nodes {
        self.d.union(&self.i).cloned().collect()
    }

    /// Add indirect nodes to the value and every part of it.
    pub fn add_i(&mut self, nodes: &Nodes) {
        if nodes.is_empty() {
            return;
        }
        self.i.extend(nodes.iter().cloned());
        match &mut self.shape {
            Shape::Opaque => {}
            Shape::Struct(fields) => fields.iter_mut().for_each(|(_, v)| v.add_i(nodes)),
            Shape::Array(e) => e.add_i(nodes),
        }
    }

    /// The union of two values (a value that is one or the other).
    pub fn join(&self, other: &Val) -> Val {
        let shape = match (&self.shape, &other.shape) {
            (Shape::Struct(a), Shape::Struct(b))
                if a.len() == b.len()
                    && a.iter()
                        .zip(b)
                        .all(|((x, _), (y, _))| x.eq_ignore_ascii_case(y)) =>
            {
                Shape::Struct(
                    a.iter()
                        .zip(b)
                        .map(|((n, x), (_, y))| (n.clone(), x.join(y)))
                        .collect(),
                )
            }
            (Shape::Array(a), Shape::Array(b)) => Shape::Array(Box::new(a.join(b))),
            _ => Shape::Opaque,
        };
        Val {
            d: self.d.union(&other.d).cloned().collect(),
            i: self.i.union(&other.i).cloned().collect(),
            shape,
            dom: self.dom.join(&other.dom),
        }
    }

    /// Join in place; whether anything changed.
    pub fn absorb(&mut self, other: &Val) -> bool {
        let joined = self.join(other);
        if joined != *self {
            *self = joined;
            true
        } else {
            false
        }
    }

    /// A value computed from all of `parts` (every part direct).
    pub fn combine<'a>(parts: impl IntoIterator<Item = &'a Val>) -> Val {
        let mut out = Val::default();
        for p in parts {
            out.d.extend(p.d.iter().cloned());
            out.i.extend(p.i.iter().cloned());
        }
        out
    }

    /// The field `name` of this value.
    pub fn field(&self, name: &str) -> Val {
        if let Shape::Struct(fields) = &self.shape {
            if let Some((_, v)) = fields.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)) {
                return v.clone();
            }
        }
        if let Shape::Array(elem) = &self.shape {
            // a field of an array of structs (`arr.f` in a path): the field of each element
            return elem.field(name);
        }
        Val {
            d: self.d.iter().map(|n| n.field(name)).collect(),
            i: self.i.clone(),
            shape: Shape::Opaque,
            dom: Dom::Any,
        }
    }

    /// The element of this array value.
    pub fn element(&self) -> Val {
        if let Shape::Array(elem) = &self.shape {
            return (**elem).clone();
        }
        Val {
            d: self.d.clone(),
            i: self.i.clone(),
            shape: Shape::Opaque,
            dom: Dom::Any,
        }
    }
}

/// A step of the control path a write is made on.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PathStep {
    /// `if`, `case`, `loop`, `while`, `repeat`, `for`, `exception`, `call`, `execute_immediate`,
    /// `transaction`.
    pub kind: String,
    /// The branch taken: `then`, `elseif 1`, `else`, `when 2`, `body`, `handler`, or the
    /// procedure called.
    pub branch: String,
    /// Where the statement that branches is: see [`StatementRef::location`].
    pub at: String,
}

impl PathStep {
    /// The step without its location, for comparing scripts laid out differently.
    pub fn label(&self) -> String {
        format!("{}:{}", self.kind, self.branch)
    }
}

/// Which statement a write was made by.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct StatementRef {
    /// `script`, `job <id>`, `procedure <name>`, `dynamic sql`, `view <name>`.
    pub source: String,
    /// 1-based line of the top-level statement in its source (0 when not known).
    pub line: usize,
    /// The statement's position: top-level index then nested positions (`3`, `3.then.2`).
    pub location: String,
    /// The statement kind (`insert`, `update`, `merge`, `create_table_as`, ...).
    pub kind: String,
}

/// One write: a statement storing values into one column of a table.
#[derive(Debug, Clone)]
pub(crate) struct Write {
    pub table: String,
    pub column: String,
    pub statement: StatementRef,
    /// What part of the statement wrote it (`set`, `when matched 1`, `insert`, `values`, ...).
    pub part: String,
    pub path: Vec<PathStep>,
    pub val: Val,
}
