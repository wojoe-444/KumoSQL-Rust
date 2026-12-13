import Join

/-!
# Active-only customer uniqueness keeps a LEFT JOIN projection (#406)

The business example of #401:

```sql
SELECT o.*
FROM orders AS o
LEFT JOIN customers AS c
  ON o.customer_id = c.customer_id AND c.is_active
```

with the scoped contract
`unique(customers, [customer_id], where is_active, matching sql)`: no two
customers whose `is_active` is TRUE share a non-NULL `customer_id`. Inactive
customers, customers with a NULL `is_active` and customers with a NULL key may
repeat. Then every order produces exactly one output row, so the join can be
removed when the query reads only order columns.

`customer_id` is a nullable natural (`JoinTrial.Key`) and `is_active` a nullable
`Bool`. Bags are lists of arbitrary length, and list equality is proved for every
input order. `ON` admits a pair only when its condition is TRUE: `sqlEq` never
matches NULL, and a NULL `is_active` is not TRUE.

`toParent` connects this model to `JoinTrial`: `on_eq_prefilter` shows that the
`ON` conjunct gives the rows of `JoinTrial.leftJoin` against `activeParents`, so
`preserve` reuses `JoinTrial.removeLeft`. Unlike `JoinTrial.activeBound`, the
premise constrains active rows only. `scopedUnique_iff` shows it is exactly
the condition under which every bag of orders keeps its projection.

These theorems are about this model. They do not show that a warehouse table
satisfies the contract, that Rust recognized the query shape or premise, or
that admission permits the rewrite. Runtime admission is #401.
-/

namespace JoinTrial.ActiveCustomer

open JoinTrial

/-- One `customers` row: a nullable key and a nullable `is_active`. -/
structure Customer where
  id : Key
  isActive : Option Bool
  deriving DecidableEq, Repr

/-- SQL truth of `c.is_active` (also of `c.is_active = TRUE`) in `ON` or `WHERE`:
FALSE and NULL both reject. -/
def activeTrue (c : Customer) : Bool := c.isActive == some true

/-- `ON o.customer_id = c.customer_id AND c.is_active`. Kleene `AND` is TRUE
exactly when both conjuncts are TRUE. -/
def onTrue (order : Key) (c : Customer) : Bool := sqlEq order c.id && activeTrue c

/-- In-scope rows of the contract: `where is_active` keeps TRUE rows only. -/
def scope (customers : List Customer) := customers.filter activeTrue

/-- `unique(customers, [customer_id], where is_active, matching sql)`: at most one
in-scope row per non-NULL key. NULL keys agree with nothing under SQL matching. -/
def ScopedUnique (customers : List Customer) : Prop :=
  ∀ key : Nat, ((scope customers).filter fun c => c.id == some key).length ≤ 1

/-- The same contract with the default `null_safe` matching: NULL agrees with NULL. -/
def ScopedUniqueNullSafe (customers : List Customer) : Prop :=
  ∀ key : Key, ((scope customers).filter fun c => c.id == key).length ≤ 1

/-- Uniqueness over every row, ignoring `is_active`, under SQL matching. -/
def GlobalUnique (customers : List Customer) : Prop :=
  ∀ key : Nat, (customers.filter fun c => c.id == some key).length ≤ 1

/-- Customers whose pair with `order` satisfies the `ON` condition. -/
def onHits (order : Key) (customers : List Customer) := customers.filter (onTrue order)

def onRows (order : Key) (customers : List Customer) : List (Key × Option Customer) :=
  match onHits order customers with
  | [] => [(order, none)]
  | found => found.map fun c => (order, some c)

/-- `orders LEFT JOIN customers ON ...`, one row per pair, NULL-extended orders
without a match. -/
def onLeftJoin (orders : List Key) (customers : List Customer) :=
  orders.flatMap fun order => onRows order customers

/-- `SELECT o.*`: drop the customer side without deduplicating. -/
def ordersOnly (rows : List (Key × Option Customer)) := rows.map Prod.fst

/-- The `JoinTrial` parent of a customer: `active` is the SQL truth of `is_active`. -/
def toParent (c : Customer) : Parent := ⟨c.id, activeTrue c⟩

def toJoined (row : Key × Option Customer) : Joined := (row.1, row.2.map toParent)

variable {orders : List Key} {customers : List Customer}

theorem sqlEq_some (key : Nat) (k : Key) : sqlEq (some key) k = (k == some key) := by
  cases k with
  | none => rfl
  | some other =>
    simp only [sqlEq, Option.some_beq_some]
    exact BEq.comm

theorem onHits_none : onHits none customers = [] :=
  List.filter_eq_nil_iff.mpr fun _ _ => by simp [onTrue, sqlEq]

/-- The `ON` matches of a non-NULL order are its key's group in the contract scope. -/
theorem onHits_some (key : Nat) :
    onHits (some key) customers = (scope customers).filter fun c => c.id == some key := by
  unfold onHits scope
  rw [List.filter_filter]
  congr 1
  funext c
  simp only [onTrue, sqlEq_some]

/-- Evaluating the `ON` conjunct per pair equals joining the pre-filtered parents. -/
theorem onHits_map (order : Key) :
    (onHits order customers).map toParent =
      hits order (activeParents (customers.map toParent)) := by
  induction customers with
  | nil => rfl
  | cons c rest ih =>
    unfold onHits at ih ⊢
    cases active : activeTrue c <;> cases eq : sqlEq order c.id <;>
      simp [onTrue, activeParents, hits, toParent, active, eq] at ih ⊢ <;>
      exact ih

theorem onRows_map (order : Key) :
    (onRows order customers).map toJoined =
      JoinTrial.leftRows order (activeParents (customers.map toParent)) := by
  have same := onHits_map (customers := customers) order
  unfold onRows JoinTrial.leftRows innerRows
  rw [← same]
  cases onHits order customers with
  | nil => rfl
  | cons c rest => simp [toJoined]

/-- The SQL text, with the activity test inside `ON`, is `JoinTrial.leftJoin`
against `activeParents`, up to forgetting customer columns other than the key. -/
theorem on_eq_prefilter :
    (onLeftJoin orders customers).map toJoined =
      JoinTrial.leftJoin orders (activeParents (customers.map toParent)) := by
  unfold onLeftJoin JoinTrial.leftJoin
  rw [List.map_flatMap]
  exact congrArg (fun rows => orders.flatMap rows) (funext onRows_map)

theorem ordersOnly_eq :
    ordersOnly (onLeftJoin orders customers) =
      childOnly (JoinTrial.leftJoin orders (activeParents (customers.map toParent))) := by
  rw [← on_eq_prefilter]
  simp [ordersOnly, childOnly, toJoined]

/-- The bridge: scoped SQL uniqueness gives at most one `ON` match for every
order, including a NULL order, which matches nothing. -/
theorem atMostOne (unique : ScopedUnique customers) (order : Key) :
    (onHits order customers).length ≤ 1 := by
  cases order with
  | none => rw [onHits_none]; decide
  | some key => rw [onHits_some]; exact unique key

theorem atMostOne_parents (unique : ScopedUnique customers) :
    AtMostOne orders (activeParents (customers.map toParent)) := fun order _ => by
  rw [← onHits_map, List.length_map]
  exact atMostOne unique order

/-- Child projection preservation: removing the join keeps every order row,
duplicates included. -/
theorem preserve (unique : ScopedUnique customers) :
    ordersOnly (onLeftJoin orders customers) = orders := by
  rw [ordersOnly_eq]
  exact removeLeft (atMostOne_parents unique)

theorem preserve_one {key : Nat}
    (kept : ordersOnly (onLeftJoin [some key] customers) = [some key]) :
    (onHits (some key) customers).length ≤ 1 := by
  revert kept
  simp only [ordersOnly, onLeftJoin, List.flatMap_cons, List.flatMap_nil, List.append_nil, onRows]
  cases onHits (some key) customers with
  | nil => intro; decide
  | cons c rest =>
    cases rest with
    | nil => intro; simp
    | cons => simp

/-- The scoped premise is exactly what preservation needs for every bag of orders. -/
theorem scopedUnique_iff :
    (∀ orders, ordersOnly (onLeftJoin orders customers) = orders) ↔ ScopedUnique customers := by
  refine ⟨fun kept key => ?_, fun unique _ => preserve unique⟩
  rw [← onHits_some]
  exact preserve_one (kept [some key])

theorem nullSafe_sql (unique : ScopedUniqueNullSafe customers) : ScopedUnique customers :=
  fun key => unique (some key)

theorem global_scoped (unique : GlobalUnique customers) : ScopedUnique customers :=
  fun key => Nat.le_trans
    ((List.filter_sublist (p := activeTrue)).filter (fun c => c.id == some key)).length_le
    (unique key)

/-! ## Examples -/

def active (key : Nat) : Customer := ⟨some key, some true⟩
def inactive (key : Nat) : Customer := ⟨some key, some false⟩
def unknown (key : Nat) : Customer := ⟨some key, none⟩
def keyless : Customer := ⟨none, some true⟩

/-- Customer 1 is active once and repeated as inactive and unknown; customer 2
is never active; two active customers have NULL keys. -/
def repeated : List Customer :=
  [inactive 1, active 1, inactive 1, unknown 1, unknown 2, unknown 2, keyless, keyless]

/-- Duplicate orders, an order with no active customer, an unknown customer and
a NULL `customer_id`. -/
def sampleOrders : List Key := [some 1, some 1, some 2, some 3, none]

theorem repeated_scoped : ScopedUnique repeated := by
  intro key
  by_cases h : key = 1
  · simp [repeated, scope, activeTrue, active, inactive, unknown, keyless, h]
  · have other : (some 1 == some key) = false := by simp [Ne.symm h]
    simp [repeated, scope, activeTrue, active, inactive, unknown, keyless, other]

theorem repeated_not_global : ¬ GlobalUnique repeated := fun unique =>
  absurd (unique 1) (by decide)

theorem repeated_not_nullSafe : ¬ ScopedUniqueNullSafe repeated := fun unique =>
  absurd (unique none) (by decide)

/-- Positive: the theorem applies although global and null-safe uniqueness fail. -/
theorem repeated_preserved : ordersOnly (onLeftJoin sampleOrders repeated) = sampleOrders :=
  preserve repeated_scoped

/-- The same result by evaluation: each order 1 meets the active customer once,
every other order is NULL-extended. -/
example : onLeftJoin sampleOrders repeated =
    [(some 1, some (active 1)), (some 1, some (active 1)),
     (some 2, none), (some 3, none), (none, none)] := by decide

/-- Adversarial: without `AND c.is_active` the same orders and customers, which
satisfy the scoped contract, fan out on the inactive and unknown duplicates. -/
theorem unfiltered_counterexample :
    ScopedUnique repeated ∧
    childOnly (JoinTrial.leftJoin sampleOrders (repeated.map toParent)) ≠ sampleOrders ∧
    (childOnly (JoinTrial.leftJoin sampleOrders (repeated.map toParent))).length = 12 :=
  ⟨repeated_scoped, by decide, by decide⟩

/-- Adversarial: treating a NULL `is_active` as active (`IS NOT FALSE`) duplicates
order 2 although the scoped contract holds. -/
def notFalse (c : Customer) : Bool := c.isActive != some false

theorem unknown_counterexample :
    ScopedUnique repeated ∧
    childOnly (JoinTrial.leftJoin [some 2]
      ((repeated.filter notFalse).map toParent)) = [some 2, some 2] :=
  ⟨repeated_scoped, by decide⟩

/-- Adversarial: two active rows with one key violate the contract and fan out. -/
theorem duplicate_active_counterexample :
    ¬ ScopedUnique [active 1, active 1] ∧
    ordersOnly (onLeftJoin [some 1] [active 1, active 1]) = [some 1, some 1] :=
  ⟨fun unique => absurd (unique 1) (by decide), by decide⟩

#print axioms onHits_some
#print axioms on_eq_prefilter
#print axioms atMostOne
#print axioms preserve
#print axioms scopedUnique_iff
#print axioms nullSafe_sql
#print axioms global_scoped
#print axioms repeated_preserved
#print axioms unfiltered_counterexample
#print axioms unknown_counterexample
#print axioms duplicate_active_counterexample

end JoinTrial.ActiveCustomer
