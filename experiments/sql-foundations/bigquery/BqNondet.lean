/-
  BigQuery nondeterminism: an independent specification (namespace `BqNondet`).

  Evaluation is a relation from a statement, query or expression to every outcome BigQuery may
  produce. Each step where BigQuery may choose between outcomes is a rule of these relations, and
  NONDET.md lists them with the documentation each one follows. The model refers to no
  implementation. Errors are not outcomes: a failing step has no rule, so determinacy
  (BqNondetDeterminacy.lean) is about the outcomes of successful runs.
-/
namespace BqNondet

/-- A row: its values by position. -/
abbrev Row (V : Type) := List V

/-- How a scalar function call behaves across evaluations with the same arguments. -/
inductive FnClass where
  /-- A function of its arguments. -/
  | deterministic
  /-- One value per statement run, such as the current time or the user running the job. -/
  | perStatement
  /-- Any value on each evaluation, such as a random number or a model's output. -/
  | volatile
  /-- A user-defined function: its SQL body, with the arguments as its variables. -/
  | routine
  deriving DecidableEq, Repr

/-- How an aggregate's result depends on its input values. -/
inductive AggClass where
  /-- A function of the multiset of input values. -/
  | bag
  /-- A function of the input values in the order the aggregate receives them. -/
  | ordered
  /-- Any value: an approximation. -/
  | approximate
  deriving DecidableEq, Repr

/-- How a window function's values depend on the order of the rows it reads. -/
inductive WinClass where
  /-- A function of each row's position in the window order (`ROW_NUMBER`, `LAG`, ...). -/
  | positional
  /-- The same value for rows that tie in the window order (`RANK`, ...). -/
  | peers
  deriving DecidableEq, Repr

/-- `key keys r`: the values of the columns `keys` in `r` (`none` past the row's end). -/
def key {V : Type} (keys : List Nat) (r : Row V) : List (Option V) := keys.map (r[·]?)

/-- The documented behavior of built-in functions and orderings that the model uses. Its
    classification fields are the catalog (BqNondetCatalog.lean): their faithfulness to the
    BigQuery documentation is the trust point. -/
structure Builtins (V : Type) where
  fnClass : String → FnClass
  aggClass : String → List V → AggClass
  winClass : String → WinClass
  /-- The value of a deterministic built-in call, or `none` when it raises an error. -/
  scalar : String → List V → Option V
  /-- The value of a bag or ordered aggregate over its inputs in the order received. -/
  aggregate : String → List V → Option V
  /-- The values a window function gives the rows of a window order, one per row. -/
  window : String → List (Row V) → Option (List V)
  /-- `ORDER BY`: whether a key comes strictly before another. -/
  before : List (Option V) → List (Option V) → Prop
  truthy : V → Bool
  null : V
  ofBool : Bool → V
  /-- The `ARRAY` holding these elements in this order. -/
  array : List V → V
  /-- An aggregate's class depends on the multiset of its inputs, not their order. -/
  aggClass_perm : ∀ f l₁ l₂, l₁.Perm l₂ → aggClass f l₁ = aggClass f l₂
  /-- A bag aggregate does not depend on the order of its inputs. -/
  bag_perm : ∀ f l₁ l₂, aggClass f l₁ = .bag → l₁.Perm l₂ → aggregate f l₁ = aggregate f l₂
  /-- A peers window function gives each row the same value whichever way ties are ordered. -/
  peers_perm : ∀ f keys l₁ l₂ vs₁, winClass f = .peers → l₁.Perm l₂ →
    l₁.Pairwise (fun a b => ¬ before (key keys b) (key keys a)) →
    l₂.Pairwise (fun a b => ¬ before (key keys b) (key keys a)) →
    window f l₁ = some vs₁ →
    ∃ vs₂, window f l₂ = some vs₂ ∧
      (List.zipWith (fun r v => r ++ [v]) l₁ vs₁).Perm (List.zipWith (fun r v => r ++ [v]) l₂ vs₂)

section Syntax
variable (V : Type)

mutual
/-- Scalar expressions. A column `col i` reads the row in scope; `var i` reads a script
    variable, a routine argument, a loop row or a column of the row a subquery is correlated
    with. -/
inductive Expr where
  | lit (v : V)
  | col (i : Nat)
  | var (i : Nat)
  /-- A function call, classified by `Builtins.fnClass`. -/
  | call (f : String) (args : List Expr)
  /-- A system variable `@@name`. -/
  | sys (name : String)
  /-- A scalar subquery `(SELECT ...)`. -/
  | sub (q : Query)
  /-- `e IN (SELECT ...)`. -/
  | mem (e : Expr) (q : Query)
  /-- `ARRAY(SELECT ...)`: the subquery's rows, in the order it returns them. -/
  | arr (q : Query)

/-- Queries. Each returns a list of rows; where BigQuery defines no order, every order is an
    outcome. -/
inductive Query where
  /-- A stored table, or a view, by name. -/
  | rel (name : String)
  /-- A table-valued function call (`ML.GENERATE_TEXT`, `VECTOR_SEARCH`, a user table
      function, ...). -/
  | tvf (name : String) (args : List Expr)
  /-- `SELECT items FROM src WHERE cond`. -/
  | select (src : Query) (cond : Expr) (items : List Expr)
  /-- `src TABLESAMPLE SYSTEM (...)`. -/
  | sample (src : Query)
  /-- `SELECT f(c ORDER BY order) FROM src`: one aggregate over column `arg`, the inputs in the
      order of the columns `order` (empty: no `ORDER BY`). -/
  | agg (src : Query) (f : String) (arg : Nat) (order : List Nat)
  /-- `src ORDER BY keys`. -/
  | orderBy (src : Query) (keys : List Nat)
  /-- `src LIMIT n`: the first `n` rows in the order `src` returns them. -/
  | limit (src : Query) (n : Nat)
  /-- `SELECT *, f() OVER (ORDER BY keys) FROM src`. `PARTITION BY p` is ordering by `p`
      first, with `f` restarting at each partition. -/
  | window (src : Query) (f : String) (keys : List Nat)
  | unionAll (a b : Query)
end

/-- Statements. -/
inductive Stmt where
  /-- `INSERT INTO table SELECT ...`. With `defaulted`, the rows lack the table's last
      column, which takes its `DEFAULT` value. -/
  | insert (table : String) (src : Query V) (defaulted : Bool)
  /-- `UPDATE table SET col = value WHERE cond`. -/
  | update (table : String) (cond : Expr V) (col : Nat) (value : Expr V)
  /-- `DELETE FROM table WHERE cond`. -/
  | delete (table : String) (cond : Expr V)
  /-- Two statements in sequence (a script or a `BEGIN ... END` block). -/
  | seq (a b : Stmt)
  /-- `FOR row IN (q) DO body END FOR`: the body runs once per row, in the order `q` returns
      them, with the row's columns before the other variables. -/
  | forIn (q : Query V) (body : Stmt)
  /-- `CALL proc()`: the procedure's body. -/
  | call (proc : String)
  | skip

end Syntax

/-- The definitions a database holds: the body of each view, user-defined function and
    procedure, and the `DEFAULT` expression of each table's defaulted column. -/
structure Defs (V : Type) where
  views : String → Option (Query V)
  functions : String → Option (Expr V)
  procedures : String → Option (Stmt V)
  defaults : String → Option (Expr V)

/-- A database: the rows of each stored table, and its definitions. -/
structure State (V : Type) where
  tables : String → Option (List (Row V))
  defs : Defs V

/-- The values a statement run fixes when it starts: those of the per-statement functions. -/
structure Run (V : Type) where
  clock : String → List V → Option V

/-- Replace the rows of one table. -/
def State.setTable {V : Type} (st : State V) (t : String) (rows : List (Row V)) : State V :=
  { st with tables := fun n => if n = t then some rows else st.tables n }

/-- `l` is in the order of the columns `keys`: no row comes after one whose key it precedes.
    Rows whose keys tie may come in any order. -/
def Sorted {V : Type} (B : Builtins V) (keys : List Nat) (l : List (Row V)) : Prop :=
  l.Pairwise (fun a b => ¬ B.before (key keys b) (key keys a))

/-- The column `i` of every row, when every row has one. -/
def column {V : Type} (i : Nat) (rows : List (Row V)) : Option (List V) :=
  if rows.all (fun r => (r[i]?).isSome) then some (rows.filterMap (·[i]?)) else none

variable {V : Type} [DecidableEq V]

mutual
/-- `Eval B st run env r e v`: evaluating `e` on the row `r`, with variables `env`, in the
    database `st` and the statement run `run`, may give `v`. -/
inductive Eval (B : Builtins V) (st : State V) (run : Run V) :
    List V → Row V → Expr V → V → Prop
  | lit {env r v} : Eval B st run env r (.lit v) v
  | col {env r i v} : r[i]? = some v → Eval B st run env r (.col i) v
  | var {env r i v} : env[i]? = some v → Eval B st run env r (.var i) v
  | deterministic {env r f args vs v} : B.fnClass f = .deterministic →
      EvalArgs B st run env r args vs → B.scalar f vs = some v →
      Eval B st run env r (.call f args) v
  | perStatement {env r f args vs v} : B.fnClass f = .perStatement →
      EvalArgs B st run env r args vs → run.clock f vs = some v →
      Eval B st run env r (.call f args) v
  /-- A volatile call may give any value. -/
  | volatile {env r f args vs v} : B.fnClass f = .volatile →
      EvalArgs B st run env r args vs → Eval B st run env r (.call f args) v
  | routine {env r f args vs body v} : B.fnClass f = .routine →
      EvalArgs B st run env r args vs → st.defs.functions f = some body →
      Eval B st run vs [] body v → Eval B st run env r (.call f args) v
  /-- A system variable may hold any value. -/
  | sys {env r n v} : Eval B st run env r (.sys n) v
  | subEmpty {env r q} : EvalQ B st run (r ++ env) q [] → Eval B st run env r (.sub q) B.null
  | subOne {env r q v} : EvalQ B st run (r ++ env) q [[v]] → Eval B st run env r (.sub q) v
  | mem {env r e q v rows} : Eval B st run env r e v → EvalQ B st run (r ++ env) q rows →
      Eval B st run env r (.mem e q) (B.ofBool (rows.contains [v]))
  | arr {env r q rows vs} : EvalQ B st run (r ++ env) q rows → column 0 rows = some vs →
      Eval B st run env r (.arr q) (B.array vs)

inductive EvalArgs (B : Builtins V) (st : State V) (run : Run V) :
    List V → Row V → List (Expr V) → List V → Prop
  | nil {env r} : EvalArgs B st run env r [] []
  | cons {env r e es v vs} : Eval B st run env r e v → EvalArgs B st run env r es vs →
      EvalArgs B st run env r (e :: es) (v :: vs)

/-- `EvalQ B st run env q rows`: `q` may return `rows`, in this order. -/
inductive EvalQ (B : Builtins V) (st : State V) (run : Run V) :
    List V → Query V → List (Row V) → Prop
  /-- A stored table returns its rows in any order. -/
  | table {env n rows out} : st.tables n = some rows → out.Perm rows →
      EvalQ B st run env (.rel n) out
  /-- A view runs its body. -/
  | view {env n q out} : st.tables n = none → st.defs.views n = some q →
      EvalQ B st run [] q out → EvalQ B st run env (.rel n) out
  /-- A table function may return any rows. -/
  | tvf {env n args vs out} : EvalArgs B st run env [] args vs →
      EvalQ B st run env (.tvf n args) out
  | select {env src cond items rows out out'} : EvalQ B st run env src rows →
      EvalRows B st run env cond items rows out → out'.Perm out →
      EvalQ B st run env (.select src cond items) out'
  /-- A sample is any subset of the rows. -/
  | sample {env src rows out} : EvalQ B st run env src rows → out.Sublist rows →
      EvalQ B st run env (.sample src) out
  /-- A bag or ordered aggregate reads its inputs in an order of its `ORDER BY`; ties, and all
      rows without one, come in any order. -/
  | agg {env src f arg order rows ordered vs v} : EvalQ B st run env src rows →
      ordered.Perm rows → Sorted B order ordered → column arg ordered = some vs →
      B.aggClass f vs ≠ .approximate → B.aggregate f vs = some v →
      EvalQ B st run env (.agg src f arg order) [[v]]
  /-- An approximate aggregate may give any value. -/
  | approx {env src f arg order rows vs v} : EvalQ B st run env src rows →
      column arg rows = some vs → B.aggClass f vs = .approximate →
      EvalQ B st run env (.agg src f arg order) [[v]]
  /-- Rows that tie on the keys come in any order. -/
  | orderBy {env src keys rows out} : EvalQ B st run env src rows → out.Perm rows →
      Sorted B keys out → EvalQ B st run env (.orderBy src keys) out
  | limit {env src n rows} : EvalQ B st run env src rows →
      EvalQ B st run env (.limit src n) (rows.take n)
  /-- The window function reads the rows in an order of its keys (ties in any order); the
      result is in any order. -/
  | window {env src f keys rows ordered vs out} : EvalQ B st run env src rows →
      ordered.Perm rows → Sorted B keys ordered → B.window f ordered = some vs →
      out.Perm (List.zipWith (fun r v => r ++ [v]) ordered vs) →
      EvalQ B st run env (.window src f keys) out
  | unionAll {env a b ra rb out} : EvalQ B st run env a ra → EvalQ B st run env b rb →
      out.Perm (ra ++ rb) → EvalQ B st run env (.unionAll a b) out

/-- The rows of a `SELECT`: each row whose condition holds gives its items. -/
inductive EvalRows (B : Builtins V) (st : State V) (run : Run V) :
    List V → Expr V → List (Expr V) → List (Row V) → List (Row V) → Prop
  | nil {env cond items} : EvalRows B st run env cond items [] []
  | keep {env cond items r rs c vs out} : Eval B st run env r cond c → B.truthy c = true →
      EvalArgs B st run env r items vs → EvalRows B st run env cond items rs out →
      EvalRows B st run env cond items (r :: rs) (vs :: out)
  | drop {env cond items r rs c out} : Eval B st run env r cond c → B.truthy c = false →
      EvalRows B st run env cond items rs out →
      EvalRows B st run env cond items (r :: rs) out
end

/-- A list relation that maps each element to at most one image: `RelFM R l m` when `m` is the
    images of the elements of `l`, in order, each related to its element by `R`. -/
inductive RelFM {α β : Type} (R : α → Option β → Prop) : List α → List β → Prop
  | nil : RelFM R [] []
  | cons {a l o m} : R a o → RelFM R l m → RelFM R (a :: l) (o.toList ++ m)

/-- The value of a table's defaulted column in one inserted row: its `DEFAULT` expression,
    evaluated for that row, or `NULL` without one. -/
inductive DefaultValue (B : Builtins V) (st : State V) (run : Run V) (t : String) : V → Prop
  | none : st.defs.defaults t = none → DefaultValue B st run t B.null
  | some {e v} : st.defs.defaults t = some e → Eval B st run [] [] e v →
      DefaultValue B st run t v

/-- The rows an `INSERT` adds, with the defaulted column when there is one. -/
def Fill (B : Builtins V) (st : State V) (run : Run V) (t : String) (defaulted : Bool) :
    List (Row V) → List (Row V) → Prop :=
  RelFM fun r o => if defaulted then ∃ v, DefaultValue B st run t v ∧ o = some (r ++ [v])
    else o = some r

/-- The rows of a table after `UPDATE ... SET col = e WHERE cond`. -/
def Upd (B : Builtins V) (st : State V) (run : Run V) (env : List V) (cond : Expr V) (i : Nat)
    (e : Expr V) : List (Row V) → List (Row V) → Prop :=
  RelFM fun r o => ∃ c, Eval B st run env r cond c ∧
    ((B.truthy c = true ∧ ∃ v, Eval B st run env r e v ∧ o = some (r.set i v)) ∨
     (B.truthy c = false ∧ o = some r))

/-- The rows of a table after `DELETE ... WHERE cond`. -/
def Del (B : Builtins V) (st : State V) (run : Run V) (env : List V) (cond : Expr V) :
    List (Row V) → List (Row V) → Prop :=
  RelFM fun r o => ∃ c, Eval B st run env r cond c ∧
    ((B.truthy c = true ∧ o = none) ∨ (B.truthy c = false ∧ o = some r))

mutual
/-- `Exec B run env st s st'`: running `s` from `st` may end in `st'`. A statement's queries
    and expressions read the state it starts from. -/
inductive Exec (B : Builtins V) (run : Run V) : List V → State V → Stmt V → State V → Prop
  | insert {env st t src d old rows new} : st.tables t = some old →
      EvalQ B st run env src rows → Fill B st run t d rows new →
      Exec B run env st (.insert t src d) (st.setTable t (old ++ new))
  | update {env st t cond i e old new} : st.tables t = some old →
      Upd B st run env cond i e old new →
      Exec B run env st (.update t cond i e) (st.setTable t new)
  | delete {env st t cond old new} : st.tables t = some old → Del B st run env cond old new →
      Exec B run env st (.delete t cond) (st.setTable t new)
  | seq {env st a b st₁ st₂} : Exec B run env st a st₁ → Exec B run env st₁ b st₂ →
      Exec B run env st (.seq a b) st₂
  /-- The body runs over the rows in the order the query returns them. -/
  | forIn {env st q body rows st'} : EvalQ B st run env q rows →
      Loop B run env body st rows st' → Exec B run env st (.forIn q body) st'
  | call {env st p body st'} : st.defs.procedures p = some body →
      Exec B run env st body st' → Exec B run env st (.call p) st'
  | skip {env st} : Exec B run env st .skip st

inductive Loop (B : Builtins V) (run : Run V) :
    List V → Stmt V → State V → List (Row V) → State V → Prop
  | nil {env body st} : Loop B run env body st [] st
  | cons {env body st r rs st₁ st₂} : Exec B run (r ++ env) st body st₁ →
      Loop B run env body st₁ rs st₂ → Loop B run env body st (r :: rs) st₂
end

end BqNondet
