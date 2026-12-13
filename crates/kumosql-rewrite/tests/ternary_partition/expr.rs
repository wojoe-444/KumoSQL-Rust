//! Typed expressions: generation from a seed, SQL rendering (fully parenthesized), totality and
//! volatility flags, guards that make a partial expression total, family tags and shrink candidates.

use std::collections::BTreeSet;

use kumosql_eval::Value;

use super::data::{is_boundary, is_float_special, literal_sql, pool, Ty, T_COLUMNS, U_COLUMNS};
use super::rng::Rng;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl CmpOp {
    pub const ALL: [CmpOp; 6] = [
        CmpOp::Eq,
        CmpOp::Ne,
        CmpOp::Lt,
        CmpOp::Le,
        CmpOp::Gt,
        CmpOp::Ge,
    ];

    pub fn sql(self) -> &'static str {
        match self {
            CmpOp::Eq => "=",
            CmpOp::Ne => "<>",
            CmpOp::Lt => "<",
            CmpOp::Le => "<=",
            CmpOp::Gt => ">",
            CmpOp::Ge => ">=",
        }
    }

    /// The comparison that is TRUE exactly when this one is FALSE, for totally ordered values. Not for
    /// NaN: `NaN < 1` and `NaN >= 1` are both FALSE.
    pub fn complement(self) -> CmpOp {
        match self {
            CmpOp::Eq => CmpOp::Ne,
            CmpOp::Ne => CmpOp::Eq,
            CmpOp::Lt => CmpOp::Ge,
            CmpOp::Le => CmpOp::Gt,
            CmpOp::Gt => CmpOp::Le,
            CmpOp::Ge => CmpOp::Lt,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::enum_variant_names)] // the SQL spellings: IS TRUE, IS NOT TRUE, ...
pub enum BoolTest {
    IsTrue,
    IsNotTrue,
    IsFalse,
    IsNotFalse,
}

impl BoolTest {
    pub fn sql(self) -> &'static str {
        match self {
            BoolTest::IsTrue => "IS TRUE",
            BoolTest::IsNotTrue => "IS NOT TRUE",
            BoolTest::IsFalse => "IS FALSE",
            BoolTest::IsNotFalse => "IS NOT FALSE",
        }
    }

    pub fn negate(self) -> BoolTest {
        match self {
            BoolTest::IsTrue => BoolTest::IsNotTrue,
            BoolTest::IsNotTrue => BoolTest::IsTrue,
            BoolTest::IsFalse => BoolTest::IsNotFalse,
            BoolTest::IsNotFalse => BoolTest::IsFalse,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArithOp {
    Add,
    Sub,
    Mul,
}

/// How a function call behaves. `Partial` calls raise run-time errors on some inputs, `Volatile` calls
/// may return different values on every evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallKind {
    Total,
    Partial,
    Volatile,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Col {
        table: &'static str,
        name: &'static str,
        ty: Ty,
    },
    Lit {
        ty: Ty,
        value: Value,
    },
    Cmp {
        op: CmpOp,
        l: Box<Expr>,
        r: Box<Expr>,
    },
    IsNull {
        e: Box<Expr>,
        negated: bool,
    },
    IsBool {
        e: Box<Expr>,
        test: BoolTest,
    },
    Not(Box<Expr>),
    And(Box<Expr>, Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
    Between {
        e: Box<Expr>,
        lo: Box<Expr>,
        hi: Box<Expr>,
        negated: bool,
    },
    InList {
        e: Box<Expr>,
        list: Vec<Expr>,
        negated: bool,
    },
    Distinct {
        l: Box<Expr>,
        r: Box<Expr>,
        negated: bool,
    },
    Like {
        e: Box<Expr>,
        pattern: String,
        negated: bool,
    },
    If {
        c: Box<Expr>,
        a: Box<Expr>,
        b: Box<Expr>,
        ty: Ty,
    },
    Coalesce {
        args: Vec<Expr>,
        ty: Ty,
    },
    /// `name(args)`; `name` is written as is (`SAFE.ABS`, `IEEE_DIVIDE`) except for the forms in [`render_call`].
    Call {
        name: &'static str,
        args: Vec<Expr>,
        ty: Ty,
        kind: CallKind,
    },
    Cast {
        e: Box<Expr>,
        ty: Ty,
        safe: bool,
    },
    Arith {
        op: ArithOp,
        l: Box<Expr>,
        r: Box<Expr>,
        ty: Ty,
    },
}

fn b(e: Expr) -> Box<Expr> {
    Box::new(e)
}

pub fn lit(ty: Ty, value: Value) -> Expr {
    Expr::Lit { ty, value }
}

pub fn col(table: &'static str, name: &'static str) -> Expr {
    let ty = T_COLUMNS
        .iter()
        .chain(U_COLUMNS.iter())
        .find(|(c, _)| *c == name)
        .map(|(_, ty)| *ty)
        .expect("known column");
    Expr::Col { table, name, ty }
}

pub fn cmp(op: CmpOp, l: Expr, r: Expr) -> Expr {
    Expr::Cmp {
        op,
        l: b(l),
        r: b(r),
    }
}

pub fn not(e: Expr) -> Expr {
    Expr::Not(b(e))
}

pub fn and(l: Expr, r: Expr) -> Expr {
    Expr::And(b(l), b(r))
}

pub fn or(l: Expr, r: Expr) -> Expr {
    Expr::Or(b(l), b(r))
}

pub fn is_null(e: Expr) -> Expr {
    Expr::IsNull {
        e: b(e),
        negated: false,
    }
}

pub fn is_bool(e: Expr, test: BoolTest) -> Expr {
    Expr::IsBool { e: b(e), test }
}

/// A CAST that can fail at run time (unparsable text, NaN or an out-of-range float).
pub fn cast_is_partial(from: Ty, to: Ty) -> bool {
    from != to && (from == Ty::Str || (from == Ty::Float && matches!(to, Ty::Int | Ty::Numeric)))
}

impl Expr {
    pub fn ty(&self) -> Ty {
        match self {
            Expr::Col { ty, .. } | Expr::Lit { ty, .. } => *ty,
            Expr::If { ty, .. } | Expr::Coalesce { ty, .. } | Expr::Call { ty, .. } => *ty,
            Expr::Cast { ty, .. } | Expr::Arith { ty, .. } => *ty,
            _ => Ty::Bool,
        }
    }

    pub fn children(&self) -> Vec<&Expr> {
        match self {
            Expr::Col { .. } | Expr::Lit { .. } => vec![],
            Expr::Cmp { l, r, .. } | Expr::Distinct { l, r, .. } | Expr::Arith { l, r, .. } => {
                vec![l, r]
            }
            Expr::And(l, r) | Expr::Or(l, r) => vec![l, r],
            Expr::IsNull { e, .. }
            | Expr::IsBool { e, .. }
            | Expr::Like { e, .. }
            | Expr::Cast { e, .. } => vec![e],
            Expr::Not(e) => vec![e],
            Expr::Between { e, lo, hi, .. } => vec![e, lo, hi],
            Expr::InList { e, list, .. } => std::iter::once(&**e).chain(list.iter()).collect(),
            Expr::If { c, a, b, .. } => vec![c, a, b],
            Expr::Coalesce { args, .. } | Expr::Call { args, .. } => args.iter().collect(),
        }
    }

    /// This node with child `k` (in [`Expr::children`] order) replaced.
    pub fn with_child(&self, k: usize, new: Expr) -> Expr {
        let mut out = self.clone();
        {
            let slot: &mut Expr = match &mut out {
                Expr::Cmp { l, r, .. } | Expr::Distinct { l, r, .. } | Expr::Arith { l, r, .. } => {
                    if k == 0 {
                        l
                    } else {
                        r
                    }
                }
                Expr::And(l, r) | Expr::Or(l, r) => {
                    if k == 0 {
                        l
                    } else {
                        r
                    }
                }
                Expr::IsNull { e, .. }
                | Expr::IsBool { e, .. }
                | Expr::Like { e, .. }
                | Expr::Cast { e, .. } => e,
                Expr::Not(e) => e,
                Expr::Between { e, lo, hi, .. } => match k {
                    0 => e,
                    1 => lo,
                    _ => hi,
                },
                Expr::InList { e, list, .. } => {
                    if k == 0 {
                        e
                    } else {
                        &mut list[k - 1]
                    }
                }
                Expr::If { c, a, b, .. } => match k {
                    0 => c,
                    1 => a,
                    _ => b,
                },
                Expr::Coalesce { args, .. } | Expr::Call { args, .. } => &mut args[k],
                Expr::Col { .. } | Expr::Lit { .. } => unreachable!("leaf has no child"),
            };
            *slot = new;
        }
        out
    }

    pub fn walk<'a>(&'a self, f: &mut dyn FnMut(&'a Expr)) {
        f(self);
        for c in self.children() {
            c.walk(f);
        }
    }

    pub fn size(&self) -> usize {
        let mut n = 0;
        self.walk(&mut |_| n += 1);
        n
    }

    /// Some input makes this expression raise a run-time error (overflow, failed CAST, DATE out of range,
    /// division by zero).
    pub fn partial(&self) -> bool {
        let mut partial = false;
        self.walk(&mut |e| {
            partial |= match e {
                Expr::Arith { .. } => true,
                Expr::Cast { e, ty, safe } => !safe && cast_is_partial(e.ty(), *ty),
                Expr::Call { kind, .. } => *kind == CallKind::Partial,
                _ => false,
            }
        });
        partial
    }

    pub fn volatile(&self) -> bool {
        let mut volatile = false;
        self.walk(&mut |e| {
            volatile |= matches!(
                e,
                Expr::Call {
                    kind: CallKind::Volatile,
                    ..
                }
            )
        });
        volatile
    }

    pub fn reads_u(&self) -> bool {
        let mut reads = false;
        self.walk(&mut |e| reads |= matches!(e, Expr::Col { table: "u", .. }));
        reads
    }

    /// The total twin of a partial expression: `SAFE_` functions, `SAFE.` prefixes and `SAFE_CAST`, and a
    /// short-circuit `IF` guard for casts from STRING (`IF(SAFE_CAST(x AS T) IS NULL, NULL, CAST(x AS T))`).
    /// Where the original evaluates without error the guarded form returns the same value.
    pub fn guarded(&self) -> Expr {
        let mut out = self.clone();
        let kids: Vec<Expr> = self.children().into_iter().map(Expr::guarded).collect();
        for (k, kid) in kids.into_iter().enumerate() {
            out = out.with_child(k, kid);
        }
        match out {
            Expr::Arith { op, l, r, ty } => Expr::Call {
                name: match op {
                    ArithOp::Add => "SAFE_ADD",
                    ArithOp::Sub => "SAFE_SUBTRACT",
                    ArithOp::Mul => "SAFE_MULTIPLY",
                },
                args: vec![*l, *r],
                ty,
                kind: CallKind::Total,
            },
            Expr::Cast { e, ty, safe: false }
                if e.ty() == Ty::Str && cast_is_partial(Ty::Str, ty) =>
            {
                Expr::If {
                    c: b(is_null(Expr::Cast {
                        e: e.clone(),
                        ty,
                        safe: true,
                    })),
                    a: b(lit(ty, Value::Null)),
                    b: b(Expr::Cast { e, ty, safe: false }),
                    ty,
                }
            }
            Expr::Cast { e, ty, safe: false } if cast_is_partial(e.ty(), ty) => {
                Expr::Cast { e, ty, safe: true }
            }
            Expr::Call {
                name,
                args,
                ty,
                kind: CallKind::Partial,
            } => Expr::Call {
                name: match name {
                    "ABS" => "SAFE.ABS",
                    "DIV" => "SAFE.DIV",
                    "DATE_ADD_DAY" => "SAFE.DATE_ADD_DAY",
                    other => panic!("no guard for {other}"),
                },
                args,
                ty,
                kind: CallKind::Total,
            },
            other => other,
        }
    }

    pub fn sql(&self) -> String {
        match self {
            Expr::Col { table, name, .. } => format!("{table}.{name}"),
            Expr::Lit { ty, value } => literal_sql(*ty, value),
            Expr::Cmp { op, l, r } => format!("({} {} {})", l.sql(), op.sql(), r.sql()),
            Expr::IsNull { e, negated } => {
                format!(
                    "({} IS {}NULL)",
                    e.sql(),
                    if *negated { "NOT " } else { "" }
                )
            }
            Expr::IsBool { e, test } => format!("({} {})", e.sql(), test.sql()),
            Expr::Not(e) => format!("(NOT {})", e.sql()),
            Expr::And(l, r) => format!("({} AND {})", l.sql(), r.sql()),
            Expr::Or(l, r) => format!("({} OR {})", l.sql(), r.sql()),
            Expr::Between { e, lo, hi, negated } => format!(
                "({} {}BETWEEN {} AND {})",
                e.sql(),
                if *negated { "NOT " } else { "" },
                lo.sql(),
                hi.sql()
            ),
            Expr::InList { e, list, negated } => format!(
                "({} {}IN ({}))",
                e.sql(),
                if *negated { "NOT " } else { "" },
                list.iter().map(Expr::sql).collect::<Vec<_>>().join(", ")
            ),
            Expr::Distinct { l, r, negated } => format!(
                "({} IS {}DISTINCT FROM {})",
                l.sql(),
                if *negated { "NOT " } else { "" },
                r.sql()
            ),
            Expr::Like {
                e,
                pattern,
                negated,
            } => {
                format!(
                    "({} {}LIKE '{}')",
                    e.sql(),
                    if *negated { "NOT " } else { "" },
                    pattern
                )
            }
            Expr::If { c, a, b, .. } => format!("IF({}, {}, {})", c.sql(), a.sql(), b.sql()),
            Expr::Coalesce { args, .. } => {
                format!(
                    "COALESCE({})",
                    args.iter().map(Expr::sql).collect::<Vec<_>>().join(", ")
                )
            }
            Expr::Call { name, args, .. } => render_call(name, args),
            Expr::Cast { e, ty, safe } => {
                format!(
                    "{}({} AS {})",
                    if *safe { "SAFE_CAST" } else { "CAST" },
                    e.sql(),
                    ty.sql()
                )
            }
            Expr::Arith { op, l, r, .. } => format!(
                "({} {} {})",
                l.sql(),
                match op {
                    ArithOp::Add => "+",
                    ArithOp::Sub => "-",
                    ArithOp::Mul => "*",
                },
                r.sql()
            ),
        }
    }

    /// Feature families present, for coverage by family.
    pub fn tags(&self) -> BTreeSet<&'static str> {
        let mut tags = BTreeSet::new();
        fn connective_depth(e: &Expr) -> usize {
            let own = matches!(
                e,
                Expr::And(..)
                    | Expr::Or(..)
                    | Expr::Not(_)
                    | Expr::IsBool { .. }
                    | Expr::If { ty: Ty::Bool, .. }
                    | Expr::Coalesce { ty: Ty::Bool, .. }
            ) as usize;
            own + e
                .children()
                .into_iter()
                .map(connective_depth)
                .max()
                .unwrap_or(0)
        }

        if connective_depth(self) >= 2 {
            tags.insert("nested_boolean");
        }
        self.walk(&mut |e| {
            match e {
                Expr::Cmp { l, r, .. } => {
                    tags.insert("comparison");
                    if l.ty() != r.ty() {
                        tags.insert("mixed_coercion");
                    }
                }
                Expr::IsNull { .. } => {
                    tags.insert("null_test");
                }
                Expr::IsBool { .. } => {
                    tags.insert("truth_test");
                }
                Expr::Between { .. } => {
                    tags.insert("between");
                }
                Expr::InList { .. } => {
                    tags.insert("in_list");
                }
                Expr::Distinct { .. } => {
                    tags.insert("distinct_from");
                }
                Expr::Like { .. } => {
                    tags.insert("like");
                }
                Expr::If { .. } => {
                    tags.insert("if");
                }
                Expr::Coalesce { .. } => {
                    tags.insert("coalesce");
                }
                Expr::Cast { safe: true, .. } => {
                    tags.insert("safe_cast");
                }
                Expr::Cast { safe: false, .. } => {
                    tags.insert("cast");
                }
                Expr::Arith { .. } => {
                    tags.insert("arithmetic");
                }
                Expr::Call { name, kind, .. } => {
                    if name.starts_with("SAFE") {
                        tags.insert("safe_function");
                    }
                    if *name == "IS_NAN" || *name == "IS_INF" || *name == "IEEE_DIVIDE" {
                        tags.insert("float_special");
                    }
                    if *kind == CallKind::Volatile {
                        tags.insert("volatile");
                    }
                }
                Expr::Lit { value, .. } => {
                    if value.is_null() {
                        tags.insert("null_literal");
                    }
                    if is_float_special(value) {
                        tags.insert("float_special");
                    }
                    if is_boundary(value) {
                        tags.insert("numeric_boundary");
                    }
                }
                Expr::Col { table: "u", .. } => {
                    tags.insert("join_column");
                }
                _ => {}
            }
            match e.ty() {
                Ty::Date => {
                    tags.insert("date");
                }
                Ty::Float => {
                    tags.insert("float");
                }
                Ty::Numeric => {
                    tags.insert("numeric");
                }
                Ty::Str => {
                    tags.insert("string");
                }
                _ => {}
            }
        });
        if self.partial() {
            tags.insert("partial");
        }
        tags
    }

    /// Smaller expressions of the same type: a same-typed child or the simplest literal in place of this
    /// node, a shorter `IN` list, or the same done to one descendant. Every candidate is well typed.
    pub fn shrink_candidates(&self) -> Vec<Expr> {
        let mut out = Vec::new();
        let ty = self.ty();
        for c in self.children() {
            if c.ty() == ty {
                out.push(c.clone());
            }
        }
        let simplest = lit(ty, pool(ty)[0].clone());
        if !matches!(self, Expr::Lit { .. }) && *self != simplest {
            out.push(simplest);
            if ty == Ty::Bool {
                out.push(lit(Ty::Bool, Value::Bool(true)));
                out.push(lit(Ty::Bool, Value::Null));
            }
        }
        if let Expr::Lit { value, .. } = self {
            if let Some(index) = super::data::pool_index(ty, value) {
                for simpler in pool(ty).into_iter().take(index) {
                    out.push(lit(ty, simpler));
                }
            }
        }
        if let Expr::InList { e, list, negated } = self {
            if list.len() > 1 {
                for k in 0..list.len() {
                    let mut shorter = list.clone();
                    shorter.remove(k);
                    out.push(Expr::InList {
                        e: e.clone(),
                        list: shorter,
                        negated: *negated,
                    });
                }
            }
        }
        for (k, child) in self.children().into_iter().enumerate() {
            for c in child.shrink_candidates() {
                out.push(self.with_child(k, c));
            }
        }
        out
    }
}

fn render_call(name: &str, args: &[Expr]) -> String {
    let a: Vec<String> = args.iter().map(Expr::sql).collect();
    match name {
        "EXTRACT_YEAR" => format!("EXTRACT(YEAR FROM {})", a[0]),
        "DATE_DIFF_DAYS" => format!("DATE_DIFF({}, DATE '2000-01-01', DAY)", a[0]),
        "DATE_TRUNC_MONTH" => format!("DATE_TRUNC({}, MONTH)", a[0]),
        "DATE_ADD_DAY" => format!("DATE_ADD({}, INTERVAL 1 DAY)", a[0]),
        "SAFE.DATE_ADD_DAY" => format!("SAFE.DATE_ADD({}, INTERVAL 1 DAY)", a[0]),
        "RAND_LT_HALF" => "(RAND() < 0.5)".into(),
        _ => format!("{name}({})", a.join(", ")),
    }
}

/// What a generated predicate may contain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GenConfig {
    pub depth: u32,
    pub partial: bool,
    pub volatile: bool,
    pub join: bool,
}

pub struct Gen<'a> {
    pub rng: &'a mut Rng,
    pub cfg: GenConfig,
}

const CMP_TYPES: [Ty; 8] = [
    Ty::Int,
    Ty::Int,
    Ty::Float,
    Ty::Float,
    Ty::Numeric,
    Ty::Str,
    Ty::Date,
    Ty::Bool,
];

impl Gen<'_> {
    fn column(&mut self, ty: Ty) -> Option<Expr> {
        let mut options: Vec<Expr> = T_COLUMNS
            .iter()
            .filter(|(_, t)| *t == ty)
            .map(|(c, _)| col("t", c))
            .collect();
        if self.cfg.join {
            options.extend(
                U_COLUMNS
                    .iter()
                    .filter(|(_, t)| *t == ty)
                    .map(|(c, _)| col("u", c)),
            );
        }
        (!options.is_empty()).then(|| self.rng.pick(&options).clone())
    }

    fn literal(&mut self, ty: Ty) -> Expr {
        let p = pool(ty);
        let index = if self.rng.percent(50) {
            self.rng.below(2)
        } else {
            self.rng.below(p.len())
        };
        lit(ty, p[index].clone())
    }

    fn leaf(&mut self, ty: Ty) -> Expr {
        if self.rng.percent(65) {
            if let Some(c) = self.column(ty) {
                return c;
            }
        }
        self.literal(ty)
    }

    pub fn value(&mut self, ty: Ty, depth: u32) -> Expr {
        if ty == Ty::Bool {
            return self.predicate(depth);
        }
        if depth == 0 || self.rng.percent(45) {
            return self.leaf(ty);
        }
        let d = depth - 1;
        let partial = self.cfg.partial && self.rng.percent(35);
        let call = |name: &'static str, args: Vec<Expr>, kind: CallKind| Expr::Call {
            name,
            args,
            ty,
            kind,
        };
        match ty {
            Ty::Int => match (partial, self.rng.below(7)) {
                (true, 0..=2) => {
                    let op = *self.rng.pick(&[ArithOp::Add, ArithOp::Sub, ArithOp::Mul]);
                    Expr::Arith {
                        op,
                        l: b(self.value(Ty::Int, d)),
                        r: b(self.value(Ty::Int, d)),
                        ty,
                    }
                }
                (true, 3) => Expr::Cast {
                    e: b(self.value(Ty::Str, d)),
                    ty,
                    safe: false,
                },
                (true, 4) => call("ABS", vec![self.value(Ty::Int, d)], CallKind::Partial),
                (true, _) => call(
                    "DIV",
                    vec![self.value(Ty::Int, d), self.value(Ty::Int, d)],
                    CallKind::Partial,
                ),
                (false, 0) => call(
                    "SAFE_ADD",
                    vec![self.value(Ty::Int, d), self.value(Ty::Int, d)],
                    CallKind::Total,
                ),
                (false, 1) => Expr::Cast {
                    e: b(self.value(Ty::Str, d)),
                    ty,
                    safe: true,
                },
                (false, 2) => Expr::Cast {
                    e: b(self.value(Ty::Float, d)),
                    ty,
                    safe: true,
                },
                (false, 3) => call(
                    "EXTRACT_YEAR",
                    vec![self.value(Ty::Date, d)],
                    CallKind::Total,
                ),
                (false, 4) => call(
                    "DATE_DIFF_DAYS",
                    vec![self.value(Ty::Date, d)],
                    CallKind::Total,
                ),
                (false, 5) => self.conditional(ty, d),
                (false, _) => Expr::Coalesce {
                    args: vec![self.value(ty, d), self.value(ty, d)],
                    ty,
                },
            },
            Ty::Float => match (partial, self.rng.below(6)) {
                (true, 0..=3) => {
                    let op = *self.rng.pick(&[ArithOp::Add, ArithOp::Mul]);
                    Expr::Arith {
                        op,
                        l: b(self.value(Ty::Float, d)),
                        r: b(self.value(Ty::Float, d)),
                        ty,
                    }
                }
                (true, _) => Expr::Cast {
                    e: b(self.value(Ty::Str, d)),
                    ty,
                    safe: false,
                },
                (false, 0) => Expr::Cast {
                    e: b(self.value(Ty::Int, d)),
                    ty,
                    safe: false,
                },
                (false, 1) => call(
                    "IEEE_DIVIDE",
                    vec![self.value(Ty::Float, d), self.value(Ty::Float, d)],
                    CallKind::Total,
                ),
                (false, 2) => Expr::Cast {
                    e: b(self.value(Ty::Str, d)),
                    ty,
                    safe: true,
                },
                (false, 3) => call("ABS", vec![self.value(Ty::Float, d)], CallKind::Total),
                (false, 4) => self.conditional(ty, d),
                (false, _) => Expr::Coalesce {
                    args: vec![self.value(ty, d), self.value(ty, d)],
                    ty,
                },
            },
            Ty::Numeric => match (partial, self.rng.below(5)) {
                (true, 0..=2) => Expr::Arith {
                    op: ArithOp::Add,
                    l: b(self.value(ty, d)),
                    r: b(self.value(ty, d)),
                    ty,
                },
                (true, _) => Expr::Cast {
                    e: b(self.value(Ty::Float, d)),
                    ty,
                    safe: false,
                },
                (false, 0) => Expr::Cast {
                    e: b(self.value(Ty::Int, d)),
                    ty,
                    safe: false,
                },
                (false, 1) => Expr::Cast {
                    e: b(self.value(Ty::Float, d)),
                    ty,
                    safe: true,
                },
                (false, 2) => Expr::Cast {
                    e: b(self.value(Ty::Str, d)),
                    ty,
                    safe: true,
                },
                (false, 3) => self.conditional(ty, d),
                (false, _) => Expr::Coalesce {
                    args: vec![self.value(ty, d), self.value(ty, d)],
                    ty,
                },
            },
            Ty::Str => match self.rng.below(5) {
                0 => call("LOWER", vec![self.value(ty, d)], CallKind::Total),
                1 => call(
                    "CONCAT",
                    vec![self.value(ty, d), self.literal(ty)],
                    CallKind::Total,
                ),
                2 => {
                    let from = *self.rng.pick(&[Ty::Int, Ty::Date]);
                    Expr::Cast {
                        e: b(self.value(from, d)),
                        ty,
                        safe: false,
                    }
                }
                3 => self.conditional(ty, d),
                _ => Expr::Coalesce {
                    args: vec![self.value(ty, d), self.value(ty, d)],
                    ty,
                },
            },
            Ty::Date => match (partial, self.rng.below(5)) {
                (true, 0..=2) => call("DATE_ADD_DAY", vec![self.value(ty, d)], CallKind::Partial),
                (true, _) => Expr::Cast {
                    e: b(self.value(Ty::Str, d)),
                    ty,
                    safe: false,
                },
                (false, 0) => Expr::Cast {
                    e: b(self.value(Ty::Str, d)),
                    ty,
                    safe: true,
                },
                (false, 1) => call(
                    "SAFE.DATE_ADD_DAY",
                    vec![self.value(ty, d)],
                    CallKind::Total,
                ),
                (false, 2) => call("DATE_TRUNC_MONTH", vec![self.value(ty, d)], CallKind::Total),
                (false, 3) => self.conditional(ty, d),
                (false, _) => Expr::Coalesce {
                    args: vec![self.value(ty, d), self.value(ty, d)],
                    ty,
                },
            },
            Ty::Bool => unreachable!(),
        }
    }

    fn conditional(&mut self, ty: Ty, d: u32) -> Expr {
        Expr::If {
            c: b(self.predicate(d)),
            a: b(self.value(ty, d)),
            b: b(self.value(ty, d)),
            ty,
        }
    }

    fn comparison(&mut self, depth: u32) -> Expr {
        let ty = *self.rng.pick(&CMP_TYPES);
        let l = self.value(ty, depth);
        // Mixed INT64 / FLOAT64 / NUMERIC comparisons exercise coercion.
        let rty = match ty {
            Ty::Int if self.rng.percent(15) => *self.rng.pick(&[Ty::Float, Ty::Numeric]),
            _ => ty,
        };
        let r = self.value(rty, depth);
        cmp(*self.rng.pick(&CmpOp::ALL), l, r)
    }

    pub fn predicate(&mut self, depth: u32) -> Expr {
        if self.cfg.volatile && self.rng.percent(30) {
            let rand = Expr::Call {
                name: "RAND_LT_HALF",
                args: vec![],
                ty: Ty::Bool,
                kind: CallKind::Volatile,
            };
            let other = self.predicate(depth.saturating_sub(1));
            return if self.rng.percent(50) {
                and(rand, other)
            } else {
                or(other, rand)
            };
        }
        if depth == 0 {
            return match self.rng.below(6) {
                0..=2 => {
                    let ty = *self.rng.pick(&CMP_TYPES);
                    let l = self.leaf(ty);
                    let r = self.leaf(ty);
                    cmp(*self.rng.pick(&CmpOp::ALL), l, r)
                }
                3 => {
                    let ty = *self.rng.pick(&CMP_TYPES);
                    let e = self.leaf(ty);
                    Expr::IsNull {
                        e: b(e),
                        negated: self.rng.percent(30),
                    }
                }
                4 => col("t", "b"),
                _ => {
                    let e = self.leaf(Ty::Float);
                    Expr::Call {
                        name: if self.rng.percent(70) {
                            "IS_NAN"
                        } else {
                            "IS_INF"
                        },
                        args: vec![e],
                        ty: Ty::Bool,
                        kind: CallKind::Total,
                    }
                }
            };
        }
        let d = depth - 1;
        match self.rng.below(17) {
            0..=3 => self.comparison(d),
            4 => not(self.predicate(d)),
            5 | 6 => and(self.predicate(d), self.predicate(d)),
            7 | 8 => or(self.predicate(d), self.predicate(d)),
            9 => {
                let tests = [
                    BoolTest::IsTrue,
                    BoolTest::IsNotTrue,
                    BoolTest::IsFalse,
                    BoolTest::IsNotFalse,
                ];
                let test = *self.rng.pick(&tests);
                is_bool(self.predicate(d), test)
            }
            10 => {
                let ty = *self.rng.pick(&CMP_TYPES);
                let e = self.value(ty, d);
                Expr::IsNull {
                    e: b(e),
                    negated: self.rng.percent(30),
                }
            }
            11 => {
                let ty = *self
                    .rng
                    .pick(&[Ty::Int, Ty::Float, Ty::Numeric, Ty::Date, Ty::Str]);
                Expr::Between {
                    e: b(self.value(ty, d)),
                    lo: b(self.literal(ty)),
                    hi: b(self.literal(ty)),
                    negated: self.rng.percent(30),
                }
            }
            12 => {
                let ty = *self.rng.pick(&[Ty::Int, Ty::Float, Ty::Str, Ty::Date]);
                let n = 1 + self.rng.below(3);
                let list = (0..n).map(|_| self.literal(ty)).collect();
                Expr::InList {
                    e: b(self.value(ty, d)),
                    list,
                    negated: self.rng.percent(40),
                }
            }
            13 => {
                let ty = *self.rng.pick(&CMP_TYPES);
                Expr::Distinct {
                    l: b(self.value(ty, d)),
                    r: b(self.value(ty, d)),
                    negated: self.rng.percent(50),
                }
            }
            14 => {
                let pattern = *self.rng.pick(&["a%", "%a", "_", "a_", "%"]);
                Expr::Like {
                    e: b(self.value(Ty::Str, d)),
                    pattern: pattern.into(),
                    negated: self.rng.percent(30),
                }
            }
            15 => {
                if self.rng.percent(50) {
                    Expr::If {
                        c: b(self.predicate(d)),
                        a: b(self.predicate(d)),
                        b: b(self.predicate(d)),
                        ty: Ty::Bool,
                    }
                } else {
                    Expr::Coalesce {
                        args: vec![self.predicate(d), self.predicate(d)],
                        ty: Ty::Bool,
                    }
                }
            }
            _ => {
                let name = *self.rng.pick(&["IS_NAN", "IS_INF", "STARTS_WITH"]);
                if name == "STARTS_WITH" {
                    Expr::Call {
                        name,
                        args: vec![self.value(Ty::Str, d), self.literal(Ty::Str)],
                        ty: Ty::Bool,
                        kind: CallKind::Total,
                    }
                } else {
                    Expr::Call {
                        name,
                        args: vec![self.value(Ty::Float, d)],
                        ty: Ty::Bool,
                        kind: CallKind::Total,
                    }
                }
            }
        }
    }
}

/// Push a `NOT` through connectives with the three-valued identities (`NOT (a AND b)` = `NOT a OR NOT b`,
/// `NOT NOT a` = `a`, `NOT (x IS NULL)` = `x IS NOT NULL`, ...). With `invert_order`, `NOT (a < b)` also
/// becomes `a >= b`: right for INT64, STRING, DATE and NUMERIC, wrong for a FLOAT64 NaN. `NOT (a = b)`
/// becomes `a <> b` either way (`NaN <> NaN` is TRUE).
pub fn push_not(e: &Expr, invert_order: bool) -> Expr {
    match e {
        Expr::Not(inner) => (**inner).clone(),
        Expr::And(l, r) => or(push_not(l, invert_order), push_not(r, invert_order)),
        Expr::Or(l, r) => and(push_not(l, invert_order), push_not(r, invert_order)),
        Expr::IsNull { e, negated } => Expr::IsNull {
            e: e.clone(),
            negated: !negated,
        },
        Expr::IsBool { e, test } => Expr::IsBool {
            e: e.clone(),
            test: test.negate(),
        },
        Expr::Between { e, lo, hi, negated } => Expr::Between {
            e: e.clone(),
            lo: lo.clone(),
            hi: hi.clone(),
            negated: !negated,
        },
        Expr::InList { e, list, negated } => Expr::InList {
            e: e.clone(),
            list: list.clone(),
            negated: !negated,
        },
        Expr::Distinct { l, r, negated } => Expr::Distinct {
            l: l.clone(),
            r: r.clone(),
            negated: !negated,
        },
        Expr::Like {
            e,
            pattern,
            negated,
        } => Expr::Like {
            e: e.clone(),
            pattern: pattern.clone(),
            negated: !negated,
        },
        Expr::Cmp {
            op: op @ (CmpOp::Eq | CmpOp::Ne),
            l,
            r,
        } => Expr::Cmp {
            op: op.complement(),
            l: l.clone(),
            r: r.clone(),
        },
        Expr::Cmp { op, l, r } if invert_order => Expr::Cmp {
            op: op.complement(),
            l: l.clone(),
            r: r.clone(),
        },
        other => not(other.clone()),
    }
}
