import BqStatic

/-!
# Dynamic semantics

Evaluation is a relation to the *set* of outcomes BigQuery may produce: a value or an error.
BigQuery does not fix every evaluation order: "The order of evaluation of operands to `AND`
and `OR` can vary, and evaluation can be skipped if unnecessary" [doc: operators#logical_operators],
and "Evaluation order doesn't always match syntax order" [doc: query-syntax, "WHERE clause"].
Where an error versus a value depends on such an order, every possibility is an allowed
outcome. Errors are not distinguished from one another.
-/

namespace BqClosed

inductive Val where
  | null
  | int (i : Int)
  | bool (b : Bool)
  | str (s : String)
  deriving DecidableEq, Repr

inductive Res (α : Type) where
  | ok (a : α)
  | err
  deriving DecidableEq, Repr

def litVal : Lit → Val
  | .int i => .int i
  | .bool b => .bool b
  | .string s => .str s
  | .null => .null

/-- "All operators will throw an error if the computation result overflows"
[doc: operators, introduction]. -/
def checked (i : Int) : Res Val := if inRange i then .ok (.int i) else .err

/-- Lexicographic order of code point sequences. -/
def lexCmp : List Nat → List Nat → Ordering
  | [], [] => .eq
  | [], _ :: _ => .lt
  | _ :: _, [] => .gt
  | a :: as, b :: bs => if a < b then .lt else if b < a then .gt else lexCmp as bs

/-- "Strings are compared codepoint-by-codepoint" [doc: operators#comparison_operators], under
the default (empty) collation; canonically equivalent but differently encoded strings differ. -/
def strCmp (s t : String) : Ordering := lexCmp (s.data.map Char.toNat) (t.data.map Char.toNat)

def intCmp (x y : Int) : Ordering := if x < y then .lt else if y < x then .gt else .eq

/-- "`FALSE` is less than `TRUE`" [doc: operators#comparison_operators]. -/
def boolCmp : Bool → Bool → Ordering
  | false, true => .lt
  | true, false => .gt
  | _, _ => .eq

def cmpVal : Val → Val → Option Ordering
  | .int x, .int y => some (intCmp x y)
  | .bool x, .bool y => some (boolCmp x y)
  | .str x, .str y => some (strCmp x y)
  | _, _ => none

def cmpHolds (op : BinOp) (o : Ordering) : Bool :=
  match op with
  | .eq => o == .eq
  | .ne => o != .eq
  | .lt => o == .lt
  | .le => o != .gt
  | .gt => o == .gt
  | .ge => o != .lt
  | _ => false

/-- A truth value: `some b` for `BOOL`, `none` for `NULL`. -/
def truth : Val → Option (Option Bool)
  | .bool b => some (some b)
  | .null => some none
  | _ => none

def ofTruth : Option Bool → Val
  | some b => .bool b
  | none => .null

/-- The `AND` truth table [doc: operators#logical_operators]. -/
def and3 : Option Bool → Option Bool → Option Bool
  | some false, _ => some false
  | _, some false => some false
  | some true, some true => some true
  | _, _ => none

/-- The `OR` truth table [doc: operators#logical_operators]. -/
def or3 : Option Bool → Option Bool → Option Bool
  | some true, _ => some true
  | _, some true => some true
  | some false, some false => some false
  | _, _ => none

def arithInt (op : BinOp) (x y : Int) : Int :=
  match op with
  | .add => x + y
  | .sub => x - y
  | _ => x * y

/-- Unary operators on a value; `none` when the operand has the wrong kind (excluded by typing).
`NOT NULL` is `NULL` [doc: operators#logical_operators]; "all operators return `NULL` when one of
the operands is `NULL`" [doc: operators, introduction]. -/
def unV : UnOp → Val → Option (Res Val)
  | .neg, .null => some (.ok .null)
  | .neg, .int i => some (checked (-i))
  | .not, .null => some (.ok .null)
  | .not, .bool b => some (.ok (.bool !b))
  | _, _ => none

/-- Binary operators on values, once both operands are known. -/
def binV (op : BinOp) (x y : Val) : Option (Res Val) :=
  match op with
  | .add | .sub | .mul =>
    match x, y with
    | .int a, .int b => some (checked (arithInt op a b))
    | .null, .null | .null, .int _ | .int _, .null => some (.ok .null)
    | _, _ => none
  | .eq | .ne | .lt | .le | .gt | .ge =>
    match x, y with
    | .null, _ | _, .null => some (.ok .null)
    | _, _ => (cmpVal x y).map fun o => .ok (.bool (cmpHolds op o))
  | .and => (truth x).bind fun a => (truth y).map fun b => .ok (ofTruth (and3 a b))
  | .or => (truth x).bind fun a => (truth y).map fun b => .ok (ofTruth (or3 a b))

/-- The value that decides `AND` (`FALSE`) or `OR` (`TRUE`) on its own. -/
def absorb : BinOp → Option Val
  | .and => some (.bool false)
  | .or => some (.bool true)
  | _ => none

/-- Expression outcomes in a scope of `FROM` values.
* Regular operators: "all inputs are evaluated before calling" [doc: conditional_expressions,
  "Evaluation order and short-circuiting"], so an error in either operand is an outcome, and a
  value needs both operands.
* `AND`/`OR`: operands in either order, "evaluation can be skipped if unnecessary": an operand
  equal to the absorbing value decides the result whatever the other operand does, and an error
  in either operand remains possible. -/
inductive Eval (env : List (Src Val)) : Expr → Res Val → Prop
  | lit (l : Lit) : Eval env (.lit l) (.ok (litVal l))
  | ref {r : Ref} {v : Val} : resolve env r = some v → Eval env (.ref r) (.ok v)
  | paren {e : Expr} {o : Res Val} : Eval env e o → Eval env (.paren e) o
  | unary {op : UnOp} {e : Expr} {v : Val} {o : Res Val} :
      Eval env e (.ok v) → unV op v = some o → Eval env (.unary op e) o
  | unaryErr {op : UnOp} {e : Expr} : Eval env e .err → Eval env (.unary op e) .err
  /-- "IS operators ... never return `NULL`, even for `NULL` inputs" [doc: operators#is_operators]. -/
  | isNull {e : Expr} {v : Val} (n : Bool) :
      Eval env e (.ok v) → Eval env (.isNull e n) (.ok (.bool ((v == .null) != n)))
  | isNullErr {e : Expr} (n : Bool) : Eval env e .err → Eval env (.isNull e n) .err
  | binary {op : BinOp} {l r : Expr} {x y : Val} {o : Res Val} :
      Eval env l (.ok x) → Eval env r (.ok y) → binV op x y = some o → Eval env (.binary op l r) o
  | errL {op : BinOp} {l : Expr} (r : Expr) : Eval env l .err → Eval env (.binary op l r) .err
  | errR {op : BinOp} (l : Expr) {r : Expr} : Eval env r .err → Eval env (.binary op l r) .err
  | skipL {op : BinOp} {l : Expr} (r : Expr) {z : Val} :
      absorb op = some z → Eval env l (.ok z) → Eval env (.binary op l r) (.ok z)
  | skipR {op : BinOp} (l : Expr) {r : Expr} {z : Val} :
      absorb op = some z → Eval env r (.ok z) → Eval env (.binary op l r) (.ok z)

abbrev Row := List Val
abbrev Env := List (Src Val)

/-- The scope entry for one row of a `FROM` subquery. -/
def srcOf (q : Query) (a : Option String) (row : Row) : Src Val := ⟨a, q.names.zip row⟩

/-- The values `*` selects: every column of every `FROM` item, left to right. -/
def starVals (env : Env) : Row := env.flatMap fun s => s.cols.map Prod.snd

/-- `WHERE`: "Only rows whose `bool_expression` evaluates to `TRUE` are included. Rows whose
`bool_expression` evaluates to `NULL` or `FALSE` are discarded" [doc: query-syntax, "WHERE clause"]. -/
inductive Keep : Option Expr → List Env → List Env → Prop
  | all (envs : List Env) : Keep none envs envs
  | nil (w : Expr) : Keep (some w) [] []
  | keep {w : Expr} {env : Env} {envs kept : List Env} :
      Eval env w (.ok (.bool true)) → Keep (some w) envs kept → Keep (some w) (env :: envs) (env :: kept)
  | drop {w : Expr} {env : Env} {envs kept : List Env} {v : Val} :
      Eval env w (.ok v) → v ≠ .bool true → Keep (some w) envs kept → Keep (some w) (env :: envs) kept

/-- The values of one output row. -/
inductive ItemsOk (env : Env) : List Item → Row → Prop
  | nil : ItemsOk env [] []
  | expr {e : Expr} {a : Option String} {v : Val} {items : List Item} {row : Row} :
      Eval env e (.ok v) → ItemsOk env items row → ItemsOk env (.expr e a :: items) (v :: row)
  | star {items : List Item} {row : Row} :
      ItemsOk env items row → ItemsOk env (.star :: items) (starVals env ++ row)

inductive Proj (items : List Item) : List Env → List Row → Prop
  | nil : Proj items [] []
  | cons {env : Env} {envs : List Env} {row : Row} {rows : List Row} :
      ItemsOk env items row → Proj items envs rows → Proj items (env :: envs) (row :: rows)

mutual
/-- Query outcomes. Rows are listed in one order, but no order is observed: "If an `ORDER BY`
clause isn't present, the order of the results of a query isn't defined"
[doc: query-syntax, "ORDER BY clause"].

Errors (all allowed, none required):
* an error in a `FROM` item;
* an error in the `WHERE` condition or a select item on *any* row of the `FROM` product, kept
  or not, since evaluation order "doesn't always match syntax order" (**conservative**: the
  documentation neither promises nor excludes evaluating items on discarded rows);
* an error in a column-free subexpression of the condition or an item, even when there is no
  row (**conservative**: constant folding is neither promised nor excluded). -/
inductive EvalQ : Query → Res (List Row) → Prop
  | select {items : List Item} {f : From} {w : Option Expr} {envs kept : List Env}
      {rows : List Row} :
      EvalFrom f (.ok envs) → Keep w envs kept → Proj items kept rows →
      EvalQ (.select items f w) (.ok rows)
  | fromErr {items : List Item} {f : From} {w : Option Expr} :
      EvalFrom f .err → EvalQ (.select items f w) .err
  | rowErr {items : List Item} {f : From} {w : Option Expr} {envs : List Env} {env : Env}
      {e : Expr} :
      EvalFrom f (.ok envs) → env ∈ envs → e ∈ selectExprs items w → Eval env e .err →
      EvalQ (.select items f w) .err
  | constErr {items : List Item} {f : From} {w : Option Expr} {e s : Expr} :
      e ∈ selectExprs items w → s ∈ e.subterms → s.colFree = true → Eval [] s .err →
      EvalQ (.select items f w) .err
  | paren {q : Query} {o : Res (List Row)} : EvalQ q o → EvalQ (.paren q) o
  /-- "For `UNION ALL`, row `R` appears exactly `m + n` times in the result"
  [doc: query-syntax#set_operators]. Coercion to the supertype changes no value here: the only
  coerced value is `NULL`. -/
  | union {l r : Query} {a b : List Row} :
      EvalQ l (.ok a) → EvalQ r (.ok b) → EvalQ (.unionAll l r) (.ok (a ++ b))
  | unionErrL {l : Query} (r : Query) : EvalQ l .err → EvalQ (.unionAll l r) .err
  | unionErrR (l : Query) {r : Query} : EvalQ r .err → EvalQ (.unionAll l r) .err

/-- The rows of the `FROM` product, each as a scope. Without `FROM` there is one empty row
(**inferred**: standard SQL; not stated in the documentation). A comma cross join "returns the
Cartesian product", "M * N rows", which "still holds for the case when either `from_item` has
zero rows" [doc: query-syntax#cross_join]; an input need not be evaluated once another is empty
(**conservative**). -/
inductive EvalFrom : From → Res (List Env) → Prop
  | nil : EvalFrom .nil (.ok [[]])
  | cons {q : Query} {a : Option String} {rest : From} {rows : List Row} {envs : List Env} :
      EvalQ q (.ok rows) → EvalFrom rest (.ok envs) →
      EvalFrom (.cons q a rest) (.ok (rows.flatMap fun row => envs.map (srcOf q a row :: ·)))
  | emptyHead {q : Query} {a : Option String} {rest : From} :
      EvalQ q (.ok []) → EvalFrom (.cons q a rest) (.ok [])
  | emptyTail {q : Query} {a : Option String} {rest : From} :
      EvalFrom rest (.ok []) → EvalFrom (.cons q a rest) (.ok [])
  | errHead {q : Query} {a : Option String} {rest : From} :
      EvalQ q .err → EvalFrom (.cons q a rest) .err
  | errTail {q : Query} {a : Option String} {rest : From} :
      EvalFrom rest .err → EvalFrom (.cons q a rest) .err
end

end BqClosed
