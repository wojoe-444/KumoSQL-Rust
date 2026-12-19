import ClosedLower
import BqSyntax

/-!
# What a parsed closed query means in BigQuery (trusted)

`ClosedLower` mirrors the parsed AST of `kumosql_sql::ast` that the closed route reads. This
file states, one AST constructor at a time, which construct of the independent BigQuery
specification `BqClosed` (`experiments/sql-foundations/bigquery`) that constructor denotes.
It is a trust point: nothing here is proved, and a wrong line would let the refinement theorems
in `ClosedRefinement` speak about a different query than the one BigQuery runs. Every line is a
direct reading of the AST documentation in `crates/kumosql-sql/src/ast.rs` against the
GoogleSQL syntax the spec models. A constructor that is not listed denotes nothing (`none`), so
the theorems make no claim about it.

| AST | `BqClosed` |
|---|---|
| `Literal::Null`, `Bool(b)`, `String(s)` | `Lit.null`, `Lit.bool b`, `Lit.string s.value` (`value` is the text after escapes) |
| `Literal::Int(text)` | `Lit.int v`, `v` the value of `text` as a GoogleSQL integer literal (`intLitValue`) |
| `Expr::Identifier(id)` | `Ref.col id.value` (`value` is the name without quotes) |
| `Expr::CompoundIdentifier([t, x])` (and `[x]`) | `Ref.qual t.value x.value` (`Ref.col x.value`) |
| `Expr::Nested(e)` | `Expr.paren e` |
| `UnaryOp { Minus, e }`, `UnaryOp { Not, e }` | `UnOp.neg`, `UnOp.not` |
| `IsNull { e, negated }` | `Expr.isNull e negated` |
| `BinaryOp { l, op, r }` for `+ - * = != < <= > >= AND OR` | `Expr.binary` |
| `SelectItem::Expr { expr, alias }` | `Item.expr expr (alias.value)` |
| `SelectItem::Wildcard` without `EXCEPT`/`REPLACE` | `Item.star` |
| `Select` with no `DISTINCT`, `SELECT AS`, `GROUP BY`, `HAVING`, `QUALIFY`, `WINDOW` | `Query.select projection from where` |
| `from`: a list of `TableWithJoins` without joins, each `Derived { subquery, alias }` without sample | the comma join `From.cons subquery alias ...`; an empty list is no `FROM` clause |
| `SetExpr::Select(s)`, `SetExpr::Query(q)` | `s`, `Query.paren q` (a parenthesized query) |
| `SetExpr::SetOperation { Union, All, no BY NAME, no CORRESPONDING, l, r }` | `Query.unionAll l r` |
| `Query` with no `WITH`, `ORDER BY`, `LIMIT` or pipe | its body |
-/

namespace ClosedDenote

open ClosedLower.KumosqlSql.Ast

/-! ### Integer literals

"Integer literals are either a sequence of decimal digits (0–9) or a hexadecimal value that is
prefixed with `0x` or `0X`" [doc: lexical#integer_literals]. The AST keeps the literal as
written (`Literal::Int` "As written (decimal or hexadecimal)"); a sign is a separate unary
operator. -/

def decDigit (c : Char) : Option Nat :=
  if '0' ≤ c ∧ c ≤ '9' then some (c.toNat - '0'.toNat) else none

def hexDigit (c : Char) : Option Nat :=
  if '0' ≤ c ∧ c ≤ '9' then some (c.toNat - '0'.toNat)
  else if 'a' ≤ c ∧ c ≤ 'f' then some (c.toNat - 'a'.toNat + 10)
  else if 'A' ≤ c ∧ c ≤ 'F' then some (c.toNat - 'A'.toNat + 10)
  else none

/-- The value of a nonempty digit sequence in `base`, most significant digit first. -/
def digitsValue (digit : Char → Option Nat) (base : Nat) : Nat → List Char → Option Nat
  | acc, [] => some acc
  | acc, c :: cs => (digit c).bind fun d => digitsValue digit base (acc * base + d) cs

def intLitValue (text : String) : Option Int :=
  match text.data with
  | '0' :: 'x' :: ds | '0' :: 'X' :: ds =>
    if ds.isEmpty then none else (digitsValue hexDigit 16 0 ds).map Int.ofNat
  | ds => if ds.isEmpty then none else (digitsValue decDigit 10 0 ds).map Int.ofNat

/-! ### Expressions -/

def denLit : Literal → Option BqClosed.Lit
  | .Null => some .null
  | .Bool b => some (.bool b)
  | .Int text => (intLitValue text).map .int
  | .String s => some (.string s.value)
  | _ => none

def denOp : BinaryOperator → Option BqClosed.BinOp
  | .Plus => some .add
  | .Minus => some .sub
  | .Multiply => some .mul
  | .Eq => some .eq
  | .NotEq => some .ne
  | .Lt => some .lt
  | .LtEq => some .le
  | .Gt => some .gt
  | .GtEq => some .ge
  | .And => some .and
  | .Or => some .or
  | _ => none

def denExpr : Expr → Option BqClosed.Expr
  | .Nested e => (denExpr e).map .paren
  | .Literal l => (denLit l).map .lit
  | .Identifier id => some (.ref (.col id.value))
  | .CompoundIdentifier [x] => some (.ref (.col x.value))
  | .CompoundIdentifier [t, x] => some (.ref (.qual t.value x.value))
  | .UnaryOp .Minus e => (denExpr e).map (.unary .neg)
  | .UnaryOp .Not e => (denExpr e).map (.unary .not)
  | .IsNull e negated => (denExpr e).map (.isNull · negated)
  | .BinaryOp l op r =>
    (denOp op).bind fun o => (denExpr l).bind fun x => (denExpr r).map (.binary o x)
  | _ => none

def denItem : SelectItem → Option BqClosed.Item
  | .Expr e alias => (denExpr e).map fun x => .expr x (alias.map (·.value))
  | .Wildcard o => if o.except.isEmpty && o.replace.isEmpty then some .star else none
  | .QualifiedWildcard _ _ => none

def denItems : List SelectItem → Option (List BqClosed.Item)
  | [] => some []
  | i :: is => (denItem i).bind fun x => (denItems is).map (x :: ·)

def denWhere : Option Expr → Option (Option BqClosed.Expr)
  | none => some none
  | some e => (denExpr e).map some

/-! ### Queries -/

mutual
def denQuery : Query → Option BqClosed.Query
  | .mk w body orderBy limit pipes =>
    if w.isSome || !orderBy.isEmpty || limit.isSome || !pipes.isEmpty then none
    else denSet body
termination_by structural q => q

def denSet : SetExpr → Option BqClosed.Query
  | .Select s => denSelect s
  | .Query q => (denQuery q).map .paren
  | .SetOperation .Union .All none none l r =>
    (denSet l).bind fun x => (denSet r).map (.unionAll x)
  | _ => none
termination_by structural b => b

def denSelect : Select → Option BqClosed.Query
  | .mk distinct selectAs projection from_ where_ groupBy having qualify window =>
    if distinct || selectAs.isSome || groupBy.isSome || having.isSome || qualify.isSome ||
        !window.isEmpty then none
    else
      (denFrom from_).bind fun f => (denWhere where_).bind fun w =>
        (denItems projection).map fun items => .select items f w
termination_by structural s => s

def denFrom : List TableWithJoins → Option BqClosed.From
  | [] => some .nil
  | .mk (.Derived sub alias none) [] :: rest =>
    (denQuery sub).bind fun q => (denFrom rest).map (.cons q (alias.map (·.value)))
  | _ :: _ => none
termination_by structural ts => ts
end

end ClosedDenote
