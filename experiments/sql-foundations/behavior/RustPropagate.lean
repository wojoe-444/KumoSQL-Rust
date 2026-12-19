/- Generated with --propagate from crates/kumosql-prover/src/canonical.rs and
   crates/kumosql-prover/src/util.rs. Do not edit. -/
namespace RustPropagate

/-- `BinaryOperator`. -/
inductive Op where
  | or | and | eq | notEq | lt | ltEq | gt | gtEq | bitOr | bitXor | bitAnd
  | shiftLeft | shiftRight | plus | minus | multiply | divide | concat
  deriving DecidableEq

/-- What the conjunct match reads of `c.unnested()`: a binary operation with
    its operator and operands, `IS [NOT] NULL` with its operand and `negated`,
    or another expression. -/
inductive View (E : Type) where
  | binop (op : Op) (left right : E)
  | isNull (expr : E) (negated : Bool)
  | other

/-- What `propagate_constants` reads of a `Select`: its GROUP BY, HAVING,
    QUALIFY, WINDOW and SELECT AS clauses, its WHERE clause, and each item of
    its select list, the expression of a `SelectItem::Expr` or none for a
    wildcard. -/
structure Sel (E : Type) where
  groupBySome : Bool
  havingSome : Bool
  qualifySome : Bool
  windowEmpty : Bool
  selectAsSome : Bool
  where_ : Option E
  items : List (Option E)

set_option linter.unusedVariables false in
/-- The column a conjunct fixes, the value it reads and the fact of its
    declared type, as one pass of the loop over `split_conjuncts(&w)` pushes
    it to `fixed`. `view` reads `c.unnested()`, `unnested` is
    `Expr::unnested`, `intValue` is `int_value`, `intExpr` is `int_expr`,
    `nullE` is `Expr::null()`, and `exact col` is `exact_column(&col)`: the
    fact text and the declared type `t` it names. -/
def fixedOf {E F : Type} (view : E → View E) (unnested : E → E) (intValue : E → Option Int)
    (intExpr : Int → E) (nullE : E) (exact : E → Option (F × String)) (c : E) :
    Option (E × E × F) :=
  let found : Option (E × E) :=
    match view (unnested c) with
    | .binop .eq left right =>
      match intValue left, intValue right with
      | none, some v => some (left, intExpr v)
      | some v, none => some (right, intExpr v)
      | _, _ => none
    | .isNull expr false => some (expr, nullE)
    | _ => none
  match found with
  | none => none
  | some (col, value) =>
    match exact col with
    | none => none
    | some (fact, ty) => if (!(ty == "INT64")) then none else some (unnested col, value, fact)

/-- The closure the walk applies to each expression `x`: the value and fact
    of the first fixed column equal to `x` under Rust's `==`. -/
def replace {E F : Type} [BEq E] (fixed : List (E × E × F)) (x : E) : Option (E × F) :=
  (fixed.find? fun p => p.1 == x).map fun p => (p.2.1, p.2.2)

set_option linter.unusedVariables false in
/-- `propagate_constants`: the new select list and the facts it assumes
    (`used`), or none when it leaves the select alone. `conjuncts` is
    `split_conjuncts`, `agg` and `win` are `contains_aggregate` and
    `contains_window`, and `walk f e` is `walk_expr_mut(e, false, ..)` with
    the closure that replaces `x` by `v` and pushes `fact` when
    `f x = some (v, fact)`: the new expression and the facts pushed. -/
def propagate {E F : Type} [BEq E] (view : E → View E) (unnested : E → E)
    (intValue : E → Option Int) (intExpr : Int → E) (nullE : E) (exact : E → Option (F × String))
    (conjuncts : E → List E) (agg win : E → Bool) (walk : (E → Option (E × F)) → E → E × List F)
    (s : Sel E) : Option (List (Option E) × List F) :=
  if ((((s.groupBySome || s.havingSome) || s.qualifySome) || (!s.windowEmpty)) || s.selectAsSome) then none else
  match s.where_ with
  | none => none
  | some w =>
    if s.items.any (fun i => match i with | some e => (agg e || win e) | none => true) then none else
    let fixed := (conjuncts w).filterMap (fixedOf view unnested intValue intExpr nullE exact)
    if fixed.isEmpty then none else
    let walked := s.items.map fun i => i.map (walk (replace fixed))
    some (walked.map (·.map (·.1)), walked.flatMap fun x => (x.map (·.2)).getD [])

end RustPropagate
