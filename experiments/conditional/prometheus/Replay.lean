import Std

namespace Prometheus

abbrev Cell := Option Int

structure Order where
  id : Cell
  customer : Cell
  amount : Cell
  payload : String

structure Database where
  orders : List Order
  customers : List Cell
  tags : List (Cell × Option Bool)

def parents (db : Database) (key : Int) : Nat :=
  db.customers.count (some key)

def active (db : Database) (key : Int) : Nat :=
  db.tags.count (some key, some true)

inductive Fact where
  | present | uniqueId | covered | oneParent | oneActive
  deriving DecidableEq

def referenced (db : Database) (key : Int) : Prop :=
  ∃ row ∈ db.orders, row.customer = some key

def Holds (db : Database) : Fact → Prop
  | .present => ∀ row ∈ db.orders, row.customer.isSome = true
  | .uniqueId => ∀ key, db.orders.countP (fun row => row.id == key) ≤ 1
  | .covered => ∀ key, referenced db key → 0 < parents db key
  | .oneParent => ∀ key, referenced db key → parents db key ≤ 1
  | .oneActive => ∀ key, referenced db key → active db key ≤ 1

inductive Source where
  | scan | joined | tagged | nonnull (input : Source)
  deriving DecidableEq

def expand (db : Database) (withTags : Bool) (row : Order) : List Order :=
  match row.customer with
  | none => []
  | some key => List.replicate
      (parents db key * (if withTags then max 1 (active db key) else 1)) row

def rows (db : Database) : Source → List Order
  | .scan => db.orders
  | .joined => db.orders.flatMap (expand db false)
  | .tagged => db.orders.flatMap (expand db true)
  | .nonnull input => (rows db input).filter (fun row => row.customer.isSome)

inductive Output where
  | orderId | pair | distinctPair | groupKey | distinctKey | countKey | countAll | payload
  deriving DecidableEq

structure Query where
  source : Source
  output : Output
  deriving DecidableEq

inductive Value where
  | single (cell : Cell) | pair (id amount : Cell) | total (count : Nat) | text (payload : String)
  deriving DecidableEq

def project (input : List Order) (output : Output) (value : Value) : Nat :=
  match output, value with
  | .orderId, .single key => input.countP (fun row => row.id == key)
  | .pair, .pair key amount => input.countP (fun row => row.id == key && row.amount == amount)
  | .distinctPair, .pair key amount =>
      min 1 (input.countP (fun row => row.id == key && row.amount == amount))
  | .groupKey, .single key => if input.any (fun row => row.customer == key) then 1 else 0
  | .distinctKey, .single key => min 1 (input.countP (fun row => row.customer == key))
  | .countKey, .total count => if input.countP (fun row => row.customer.isSome) = count then 1 else 0
  | .countAll, .total count => if input.length = count then 1 else 0
  | .payload, .text text => input.countP (fun row => row.payload == text)
  | _, _ => 0

def bag (db : Database) (query : Query) : Value → Nat :=
  project (rows db query.source) query.output

inductive Rule where
  | expose | remove | dedup | group | tags | parent | collapse

def needs : Rule → List Fact
  | .expose | .group | .collapse => []
  | .remove => [.present]
  | .dedup => [.uniqueId]
  | .tags => [.oneActive]
  | .parent => [.present, .covered, .oneParent]

def advance : Rule → Query → Option Query
  | .expose, ⟨input, .countKey⟩ => some ⟨.nonnull input, .countAll⟩
  | .remove, ⟨.nonnull .scan, output⟩ => some ⟨.scan, output⟩
  | .dedup, ⟨.scan, .distinctPair⟩ => some ⟨.scan, .pair⟩
  | .group, ⟨input, .groupKey⟩ => some ⟨input, .distinctKey⟩
  | .tags, ⟨.tagged, output⟩ => some ⟨.joined, output⟩
  | .parent, ⟨.joined, output⟩ => some ⟨.scan, output⟩
  | .collapse, ⟨.nonnull (.nonnull input), output⟩ => some ⟨.nonnull input, output⟩
  | _, _ => none

def sourceRank : Source → Nat
  | .scan => 0
  | .joined => 1
  | .tagged => 2
  | .nonnull input => sourceRank input + 1

def outputRank : Output → Nat
  | .countKey => 2
  | .distinctPair | .groupKey => 1
  | _ => 0

def rank (query : Query) := sourceRank query.source + outputRank query.output

theorem decreases (rule : Rule) (before after : Query) (step : advance rule before = some after) :
    rank after < rank before := by
  unfold advance at step
  split at step <;> cases step <;> simp only [rank, sourceRank, outputRank] <;> omega

theorem expand_congr (input : List Order) (left right : Order → List Order)
    (agree : ∀ row ∈ input, left row = right row) : input.flatMap left = input.flatMap right := by
  induction input with
  | nil => rfl
  | cons row rest ih =>
    rw [List.flatMap_cons, List.flatMap_cons, agree row (by simp), ih]
    exact fun item mem => agree item (List.mem_cons_of_mem _ mem)

theorem eraseTags (db : Database) (unique : Holds db .oneActive) :
    rows db .tagged = rows db .joined := by
  apply expand_congr
  intro row mem
  cases eq : row.customer with
  | none => simp [expand, eq]
  | some key =>
    have bound := unique key ⟨row, mem, eq⟩
    simp [expand, eq, Nat.max_eq_left bound]

theorem eraseParent (db : Database) (present : Holds db .present)
    (covered : Holds db .covered) (unique : Holds db .oneParent) :
    rows db .joined = rows db .scan := by
  refine (expand_congr db.orders (expand db false) (fun row => [row]) ?_).trans
    (List.flatMap_singleton' _)
  intro row mem
  cases eq : row.customer with
  | none => have valid := present row mem; simp [eq] at valid
  | some key =>
    have reach : referenced db key := ⟨row, mem, eq⟩
    have exactly : parents db key = 1 := Nat.le_antisymm (unique key reach) (covered key reach)
    simp [expand, eq, exactly]

theorem groupLaw (input : List Order) (predicate : Order → Bool) :
    (if input.any predicate then 1 else 0) = min 1 (input.countP predicate) := by
  induction input with
  | nil => rfl
  | cons row rest ih =>
    cases eq : predicate row
    · simpa [eq] using ih
    · simp [eq]

theorem localSound (db : Database) (rule : Rule) (before after : Query)
    (step : advance rule before = some after) (facts : ∀ fact ∈ needs rule, Holds db fact) :
    bag db before = bag db after := by
  unfold advance at step
  split at step <;> cases step
  · funext value
    cases value <;> simp [bag, rows, project, List.countP_eq_length_filter]
  · have present : Holds db .present := facts .present (by simp [needs])
    simp only [bag, rows, List.filter_eq_self.mpr present]
  · funext value
    cases value with
    | pair key amount =>
      have unique : Holds db .uniqueId := facts .uniqueId (by simp [needs])
      apply Nat.min_eq_right
      exact Nat.le_trans (List.countP_mono_left (by
        intro row _ both
        exact (Bool.and_eq_true _ _ |>.mp both).1)) (unique key)
    | _ => rfl
  · funext value
    cases value with
    | single key => exact groupLaw _ (fun row => row.customer == key)
    | _ => rfl
  · simp only [bag, eraseTags db (facts .oneActive (by simp [needs]))]
  · simp only [bag, eraseParent db (facts .present (by simp [needs]))
      (facts .covered (by simp [needs])) (facts .oneParent (by simp [needs]))]
  · simp [bag, rows, List.filter_filter]

structure Request where
  name : String
  snapshot : Nat
  start : Query
  goal : Query
  authorized : List Fact

def schema : Output → String
  | .orderId => "order_id:INT64?"
  | .pair | .distinctPair => "order_id:INT64?,amount:INT64?"
  | .groupKey | .distinctKey => "customer_id:INT64?"
  | .countKey | .countAll => "n:INT64!"
  | .payload => "payload:STRING!"

def sourceId : Source → String
  | .scan => "orders"
  | .joined => "orders+customers"
  | .tagged => "orders+customers+activeTags"
  | .nonnull input => "nonnull/" ++ sourceId input

def outputId : Output → String
  | .orderId => "id"
  | .pair => "pair"
  | .distinctPair => "distinctPair"
  | .groupKey => "groupKey"
  | .distinctKey => "distinctKey"
  | .countKey => "countKey"
  | .countAll => "countAll"
  | .payload => "payload"

def queryId (query : Query) := sourceId query.source ++ ":" ++ outputId query.output

def scope (req : Request) := req.name ++ "@" ++ toString req.snapshot ++ "/successful-bags-v1"

def factId : Fact → String
  | .present => "orders.customer_id:NOT_NULL"
  | .uniqueId => "orders.order_id:UNIQUE_NULLS_EQUAL"
  | .covered => "orders.customer_id->customers.id:COVER_NON_NULL"
  | .oneParent => "customers.id:AT_MOST_ONE@orders.customer_id"
  | .oneActive => "tags.customer_id:AT_MOST_ONE_ACTIVE@orders.customer_id"

def factIds (facts : List Fact) := String.intercalate ";" (facts.map factId)

def readRule : String → Option Rule
  | "expose" => some .expose
  | "remove" => some .remove
  | "dedup" => some .dedup
  | "group" => some .group
  | "tags" => some .tags
  | "parent" => some .parent
  | "collapse" => some .collapse
  | _ => none

def edge (req : Request) (before : Query) (line : String) : Option (Rule × Query) :=
  let name := (line.splitOn "|").headD ""
  match readRule name with
  | none => none
  | some rule =>
    match advance rule before with
    | none => none
    | some after =>
      if schema before.output = schema after.output ∧
          line = String.intercalate "|" [name, scope req, queryId before, queryId after,
            schema after.output, factIds (needs rule)] then some (rule, after) else none

def walk (req : Request) (before : Query) : List String → Option (List Fact)
  | [] => if before = req.goal then some [] else none
  | line :: rest =>
    match edge req before line with
    | none => none
    | some (rule, after) =>
      match walk req after rest with
      | none => none
      | some tail => some (needs rule ++ tail)

def header (req : Request) (used : List Fact) :=
  String.intercalate "|" [scope req, if used.isEmpty then "scoped" else "conditional", factIds used]

def check (req : Request) : List String → Option (List Fact)
  | claim :: first :: rest =>
    match walk req req.start (first :: rest) with
    | none => none
    | some used =>
      if claim = header req used ∧ used.all (fun fact => fact ∈ req.authorized) then
        some used
      else none
  | _ => none

def Equivalent (db : Database) (left right : Query) : Prop :=
  schema left.output = schema right.output ∧ bag db left = bag db right

theorem edgeSound (req : Request) (before after : Query) (line : String) (rule : Rule)
    (ok : edge req before line = some (rule, after)) (db : Database)
    (valid : ∀ fact ∈ needs rule, Holds db fact) : Equivalent db before after := by
  simp only [edge] at ok
  split at ok <;> try contradiction
  split at ok <;> try contradiction
  rename_i step
  split at ok <;> try contradiction
  rename_i checked
  cases ok
  exact ⟨checked.1, localSound db _ _ _ step valid⟩

theorem walkSound (req : Request) (before : Query) (lines : List String) (used : List Fact)
    (ok : walk req before lines = some used) (db : Database)
    (valid : ∀ fact ∈ used, Holds db fact) : Equivalent db before req.goal := by
  induction lines generalizing before used with
  | nil =>
    simp only [walk] at ok
    split at ok <;> try contradiction
    subst before
    exact ⟨rfl, rfl⟩
  | cons line rest ih =>
    rw [walk] at ok
    split at ok <;> try contradiction
    rename_i rule after step
    split at ok <;> try contradiction
    rename_i tail suffix
    cases ok
    have first := edgeSound req before after line rule step db
      (fun fact mem => valid fact (List.mem_append_left _ mem))
    have last := ih after tail suffix (fun fact mem => valid fact (List.mem_append_right _ mem))
    exact ⟨first.1.trans last.1, first.2.trans last.2⟩

theorem checkSound (req : Request) (lines : List String) (used : List Fact)
    (ok : check req lines = some used) :
    lines.head? = some (header req used) ∧ (∀ fact ∈ used, fact ∈ req.authorized) ∧
    ∀ db, (∀ fact ∈ used, Holds db fact) → Equivalent db req.start req.goal := by
  unfold check at ok
  split at ok <;> try contradiction
  split at ok <;> try contradiction
  rename_i trace
  split at ok <;> try contradiction
  rename_i checked
  cases ok
  exact ⟨congrArg some checked.1, fun fact mem => of_decide_eq_true
    (List.all_eq_true.mp checked.2 fact mem), walkSound req _ _ _ trace⟩

#print axioms decreases
#print axioms localSound
#print axioms checkSound

def countCase : Request :=
  ⟨"smoke_count_column_vs_count_star", 1, ⟨.scan, .countKey⟩, ⟨.scan, .countAll⟩, [.present]⟩

def filterCase : Request :=
  ⟨"smoke_not_null_filter_is_redundant", 1, ⟨.nonnull .scan, .orderId⟩, ⟨.scan, .orderId⟩,
    [.present]⟩

def distinctCase : Request :=
  ⟨"smoke_distinct_on_unique_key", 1, ⟨.scan, .distinctPair⟩, ⟨.scan, .pair⟩, [.uniqueId]⟩

def groupCase : Request :=
  ⟨"smoke_group_by_equals_distinct", 1, ⟨.scan, .groupKey⟩, ⟨.scan, .distinctKey⟩, []⟩

def joinCase : Request :=
  ⟨"shared_join", 1, ⟨.tagged, .payload⟩, ⟨.scan, .payload⟩,
    [.present, .covered, .oneParent, .oneActive]⟩

def casesByName := [countCase, filterCase, distinctCase, groupCase, joinCase]

def linesOf (text : String) : List String :=
  let lines := (text.replace "\r\n" "\n").splitOn "\n"
  if lines.getLast? == some "" then lines.dropLast else lines

end Prometheus
