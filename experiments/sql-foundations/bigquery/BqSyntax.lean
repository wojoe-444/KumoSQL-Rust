/-!
# Closed GoogleSQL queries: abstract syntax

An independent model of the part of BigQuery GoogleSQL in which a query reads no table,
parameter or function: literals, column references into derived tables, `+ - *`, unary `-`,
comparisons, `AND`/`OR`/`NOT`, `IS [NOT] NULL`, parentheses, `SELECT` lists (with `*`),
`FROM` lists of derived tables (comma cross joins), `WHERE` and `UNION ALL`.

The spec starts at abstract syntax. Lexing and parsing (keywords, operator precedence,
escapes in string literals, whether `-1` is a signed literal or a negation) are outside it:
a literal carries the value it denotes. Every constructor is a plain inductive so that a
syntax tree from another source maps onto it constructor by constructor.

Documentation is cited as `[doc: page#anchor]` relative to
https://cloud.google.com/bigquery/docs/reference/standard-sql/ (read 2026-12-18).
-/

namespace BqClosed

/-- The column types of the fragment. [doc: data-types#integer_types], `#boolean_type`,
`#string_type`. -/
inductive Ty where
  | int64
  | bool
  | string
  deriving DecidableEq, Repr

/-- A literal, by the value it denotes. An integer literal "is interpreted as an `INT64`"
[doc: lexical#integer_literals]; one outside the `INT64` range is rejected by the static
semantics (`BqStatic.litTy`). A string literal is the Unicode text after escape processing. -/
inductive Lit where
  | int (i : Int)
  | bool (b : Bool)
  | string (s : String)
  | null
  deriving DecidableEq, Repr

/-- A column reference: `name` or `alias.name`. -/
inductive Ref where
  | col (name : String)
  | qual (alias name : String)
  deriving DecidableEq, Repr

inductive UnOp where
  /-- unary `-` -/
  | neg
  /-- `NOT` -/
  | not
  deriving DecidableEq, Repr

inductive BinOp where
  | add | sub | mul
  | eq | ne | lt | le | gt | ge
  | and | or
  deriving DecidableEq, Repr

inductive Expr where
  | lit (l : Lit)
  | ref (r : Ref)
  /-- `( e )`: grouping only. -/
  | paren (e : Expr)
  | unary (op : UnOp) (e : Expr)
  /-- `e IS NULL` (`negated = false`) or `e IS NOT NULL` (`negated = true`). -/
  | isNull (e : Expr) (negated : Bool)
  | binary (op : BinOp) (l r : Expr)
  deriving DecidableEq, Repr

/-- A select-list item: `e [AS alias]`, or a plain `*` (no `EXCEPT`/`REPLACE`). -/
inductive Item where
  | expr (e : Expr) (alias : Option String)
  | star
  deriving DecidableEq, Repr

mutual
/-- A query expression. `select items from where`; an empty `from` is a `SELECT` without a
`FROM` clause. -/
inductive Query where
  | select (items : List Item) (from_ : From) (where_ : Option Expr)
  /-- `( q )` -/
  | paren (q : Query)
  /-- `l UNION ALL r`. A chain `a UNION ALL b UNION ALL c` is `unionAll (unionAll a b) c`:
  "the output is the same as if the input queries were combined incrementally from left to
  right" [doc: query-syntax#set_operators]. -/
  | unionAll (l r : Query)

/-- A comma-separated `FROM` list of derived tables `( q ) [AS alias]`, left to right. -/
inductive From where
  | nil
  | cons (q : Query) (alias : Option String) (rest : From)
end

/-! Constructor-level helpers used by the semantics. -/

def BinOp.isArith : BinOp → Bool
  | .add | .sub | .mul => true
  | _ => false

def BinOp.isCmp : BinOp → Bool
  | .eq | .ne | .lt | .le | .gt | .ge => true
  | _ => false

def BinOp.isLogic : BinOp → Bool
  | .and | .or => true
  | _ => false

/-- The expressions a `SELECT` evaluates per row: its `WHERE` condition and its items. -/
def selectExprs (items : List Item) (where_ : Option Expr) : List Expr :=
  where_.toList ++ items.filterMap fun
    | .expr e _ => some e
    | .star => none

/-- Every subexpression, the expression itself included. -/
def Expr.subterms : Expr → List Expr
  | .lit l => [.lit l]
  | .ref r => [.ref r]
  | .paren e => .paren e :: e.subterms
  | .unary op e => .unary op e :: e.subterms
  | .isNull e n => .isNull e n :: e.subterms
  | .binary op l r => .binary op l r :: (l.subterms ++ r.subterms)

/-- No column reference occurs: the value cannot depend on a row. -/
def Expr.colFree : Expr → Bool
  | .lit _ => true
  | .ref _ => false
  | .paren e | .unary _ e | .isNull e _ => e.colFree
  | .binary _ l r => l.colFree && r.colFree

/-- No `AND`/`OR` occurs: the only operators whose operand evaluation order and skipping
BigQuery leaves open [doc: operators#logical_operators]. -/
def Expr.orderFree : Expr → Bool
  | .lit _ | .ref _ => true
  | .paren e | .unary _ e | .isNull e _ => e.orderFree
  | .binary op l r => !op.isLogic && l.orderFree && r.orderFree

end BqClosed
