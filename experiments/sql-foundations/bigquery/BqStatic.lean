import BqSyntax

/-!
# Static semantics

Types, name resolution and output column names. A query outside the static semantics
(`typeQuery q = none`) is either rejected by BigQuery or outside what this spec claims to
describe; the spec makes no equivalence claim about it. Where the documentation is silent the
rule is marked **inferred** and chosen strictly: it rejects rather than guesses a type.
-/

namespace BqClosed

/-- "-9,223,372,036,854,775,808 to 9,223,372,036,854,775,807" [doc: data-types#integer_types]. -/
def inRange (i : Int) : Bool := decide (-(2 ^ 63) ≤ i) && decide (i < 2 ^ 63)

/-- The static type of an expression. `null` is the type of an untyped `NULL` literal: it is
"related to `NULL` literals" in the sense of [doc: conversion_rules#supertypes] (section
"Supertypes and literals") and takes the type its context requires. -/
inductive STy where
  | null
  | typed (t : Ty)
  deriving DecidableEq, Repr

/-- An untyped `NULL` that reaches an output column is `INT64`. Documented for supertypes:
"If all input types are related to `NULL` literals, then the resulting supertype is `INT64`"
[doc: conversion_rules, "Supertypes and literals"]. **Inferred** for a single input
(`SELECT NULL`): no page states the type of a bare `NULL` column. -/
def STy.finalize : STy → Ty
  | .null => .int64
  | .typed t => t

/-- An integer literal outside the range: **inferred** to be rejected (the documentation does
not say what happens; rejecting is the strict choice). -/
def litTy : Lit → Option STy
  | .int i => if inRange i then some (.typed .int64) else none
  | .bool _ => some (.typed .bool)
  | .string _ => some (.typed .string)
  | .null => some .null

/-- Whether an operand of static type `s` is accepted where `t` is required: the same type, or
an untyped `NULL`. "String literals don't coerce to numeric types" [doc: conversion_rules#literal_coercion];
among `INT64`, `BOOL` and `STRING` the only supertype of each is itself
[doc: conversion_rules#supertypes]. -/
def STy.accepts (t : Ty) : STy → Bool
  | .null => true
  | .typed u => u == t

/-- Comparison operands "must be comparable" and a comparison "generally requires both operands
to be of the same type" [doc: operators#comparison_operators]. `INT64`, `BOOL` and `STRING` are
comparable and orderable [doc: data-types#comparable_data_types, #orderable_data_types]. -/
def STy.comparable : STy → STy → Bool
  | .null, _ => true
  | _, .null => true
  | .typed a, .typed b => a == b

/-- `UNION ALL` column type: "the supertypes of input types in corresponding columns"
[doc: query-syntax#set_operators]; two untyped `NULL`s give `INT64`. The result of a set
operation is always a typed column (it is not a literal). -/
def sup : STy → STy → Option Ty
  | .null, .null => some .int64
  | .null, .typed t => some t
  | .typed t, .null => some t
  | .typed a, .typed b => if a = b then some a else none

/-- Unary operator typing. Unary minus on `INT64` returns `INT64` [doc: operators#arithmetic_operators];
"Logical operators allow only `BOOL` or `NULL` input" [doc: operators#logical_operators].
`-NULL` is `INT64`: **inferred** (first signature). -/
def unTy : UnOp → STy → Option STy
  | .neg, s => if s.accepts .int64 then some (.typed .int64) else none
  | .not, s => if s.accepts .bool then some (.typed .bool) else none

/-- Binary operator typing. `INT64 op INT64` is `INT64` for `+ - *`
[doc: operators#arithmetic_operators]; comparisons return `BOOL`; `AND`/`OR` take `BOOL` or
`NULL`. An arithmetic operator applied to two untyped `NULL`s is `INT64`: **inferred**. -/
def binTy (op : BinOp) (a b : STy) : Option STy :=
  match op with
  | .add | .sub | .mul =>
    if a.accepts .int64 && b.accepts .int64 then some (.typed .int64) else none
  | .eq | .ne | .lt | .le | .gt | .ge =>
    if a.comparable b then some (.typed .bool) else none
  | .and | .or =>
    if a.accepts .bool && b.accepts .bool then some (.typed .bool) else none

/-! ### Names

"Column names | No" and "Aliases within a query | No" are case sensitive
[doc: lexical#case_sensitivity]. Case folding is modelled for ASCII only, and every identifier
in the fragment must be ASCII (`asciiName`): for other letters the folding BigQuery uses is not
documented, and a too-fine folding could resolve a reference BigQuery finds ambiguous. -/

def nameKey (s : String) : List Char := s.data.map Char.toLower

def asciiName (s : String) : Bool := s.data.all fun c => c.toNat < 128

def sameName (a b : String) : Bool := nameKey a == nameKey b

/-- One `FROM` item as seen by name resolution: its range variable (explicit alias; "Table
subqueries don't have implicit aliases" [doc: query-syntax#implicit_aliases]) and its columns,
anonymous columns having no name. -/
structure Src (α : Type) where
  alias : Option String
  cols : List (Option String × α)

def Src.map (f : α → β) (s : Src α) : Src β := ⟨s.alias, s.cols.map fun c => (c.1, f c.2)⟩

def Src.hits (n : String) (s : Src α) : List α :=
  s.cols.filterMap fun c => if c.1.any (sameName n) then some c.2 else none

def Src.isAlias (n : String) (s : Src α) : Bool := s.alias.any (sameName n)

def Src.hasCol (n : String) (s : Src α) : Bool := s.cols.any fun c => c.1.any (sameName n)

def single? : List α → Option α
  | [v] => some v
  | _ => none

/-- Name resolution. "GoogleSQL provides an error if accessing a name is ambiguous"
[doc: query-syntax#ambiguous_aliases]; a range variable "can be used to qualify a column
reference" [doc: query-syntax#range_variables]. When a bare name is also a range variable, or
the qualifier of `a.n` is also a column name, the documentation does not say which wins: such
references are **excluded** (unresolved). -/
def resolve (scope : List (Src α)) : Ref → Option α
  | .col n => if scope.any (Src.isAlias n) then none else single? (scope.flatMap (Src.hits n))
  | .qual a n =>
    if scope.any (Src.hasCol a) then none
    else (single? (scope.filter (Src.isAlias a))).bind fun s => single? (s.hits n)

def Ref.ascii : Ref → Bool
  | .col n => asciiName n
  | .qual a n => asciiName a && asciiName n

/-- The implicit alias: "For identifiers, the alias is the identifier", "For path expressions,
the alias is the last identifier in the path", otherwise "the column is anonymous"
[doc: query-syntax#implicit_aliases]. That parentheses keep the implicit alias is **inferred**
(they only group). -/
def implicitName : Expr → Option String
  | .ref (.col n) => some n
  | .ref (.qual _ n) => some n
  | .paren e => implicitName e
  | _ => none

mutual
/-- Output column names, `none` for an anonymous column. `*` "produces one output column for
each column that's visible" [doc: query-syntax, "SELECT *"]: the `FROM` items' columns, left to
right (**inferred** order for comma joins, as documented for `ON`: "all of the columns from
the left input in order, and then all of the columns from the right input"). A set operation
uses "the column names from the first input query" [doc: query-syntax#set_operators]. -/
def Query.names : Query → List (Option String)
  | .select items f _ => items.flatMap fun
    | .expr e a => [a.or (implicitName e)]
    | .star => f.names
  | .paren q => q.names
  | .unionAll l _ => l.names

def From.names : From → List (Option String)
  | .nil => []
  | .cons q _ rest => q.names ++ rest.names
end

def From.aliases : From → List String
  | .nil => []
  | .cons _ a rest => a.toList ++ rest.aliases

def From.isNil : From → Bool
  | .nil => true
  | .cons .. => false

/-! ### Typing -/

def typeExpr (scope : List (Src Ty)) : Expr → Option STy
  | .lit l => litTy l
  | .ref r => if r.ascii then (resolve scope r).map .typed else none
  | .paren e => typeExpr scope e
  | .unary op e => (typeExpr scope e).bind (unTy op)
  | .isNull e _ => (typeExpr scope e).map fun _ => .typed .bool
  | .binary op l r => (typeExpr scope l).bind fun a => (typeExpr scope r).bind (binTy op a)

/-- Item types; `*` contributes every column of every `FROM` item. -/
def typeItems (scope : List (Src Ty)) : List Item → Option (List STy)
  | [] => some []
  | .expr e a :: rest =>
    if a.all asciiName then
      (typeExpr scope e).bind fun t => (typeItems scope rest).map (t :: ·)
    else none
  | .star :: rest =>
    (typeItems scope rest).map (scope.flatMap (fun s => s.cols.map fun c => .typed c.2) ++ ·)

/-- `WHERE` takes a `BOOL` condition (or an untyped `NULL`) and "only references columns
available via the `FROM` clause; it can't reference `SELECT` list aliases"
[doc: query-syntax, "WHERE clause"]. -/
def whereOk (scope : List (Src Ty)) : Option Expr → Bool
  | none => true
  | some w => (typeExpr scope w).any (STy.accepts .bool)

/-- Pairwise column supertypes, failing on different column counts: "The input queries on each
side of the operator must return the same number of columns" [doc: query-syntax#set_operators]. -/
def supCols : List STy → List STy → Option (List STy)
  | [], [] => some []
  | a :: as, b :: bs => (sup a b).bind fun t => (supCols as bs).map (.typed t :: ·)
  | _, _ => none

/-- Static checks of a `SELECT` that do not depend on types.
* a nonempty select list;
* **inferred**: without `FROM` there is no `*` and no `WHERE` (the documentation does not say;
  rejecting is strict);
* **inferred**: no two `FROM` items share a range variable (not documented; strict);
* every explicit alias is ASCII (see `asciiName`). -/
def selectShape (items : List Item) (f : From) (w : Option Expr) : Bool :=
  !items.isEmpty &&
  (!f.isNil || (w.isNone && !items.contains .star)) &&
  (f.aliases.map nameKey).Nodup &&
  f.aliases.all asciiName

mutual
/-- Column types of a query before a final untyped `NULL` becomes `INT64`. A `FROM` subquery is
typed in an empty scope: "`FROM` clause aliases are **not** visible to subqueries in the same
`FROM` clause" and they "can't contain correlated references to other tables in the same `FROM`
clause" [doc: query-syntax, "Visibility in the FROM clause"]; its columns are typed (finalized).
A parenthesized query is likewise finalized (**inferred**, strict: `(SELECT NULL) UNION ALL
SELECT 'x'` is rejected). -/
def Query.typeSet : Query → Option (List STy)
  | .select items f w =>
    if selectShape items f w then
      f.scope.bind fun scope => if whereOk scope w then typeItems scope items else none
    else none
  | .paren q => q.typeSet.map (·.map fun s => .typed s.finalize)
  | .unionAll l r => l.typeSet.bind fun a => r.typeSet.bind (supCols a)

def From.scope : From → Option (List (Src Ty))
  | .nil => some []
  | .cons q a rest =>
    q.typeSet.bind fun ts => rest.scope.map
      (⟨a, q.names.zip (ts.map STy.finalize)⟩ :: ·)
end

/-- Output column types of a query. -/
def typeQuery (q : Query) : Option (List Ty) := q.typeSet.map (·.map STy.finalize)

end BqClosed
