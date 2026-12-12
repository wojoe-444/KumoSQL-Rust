import Rows
import Replay

namespace Prometheus.Explicit

open Foundation
open JoinTrial.NullTruth (holds)

abbrev ParentRow := Joined Order Cell

def parentKey (row : ParentRow) : Cell := row.2.join

def eligible (db : Database) := db.tags.filter fun tag => tag.2 == some true

def joined (db : Database) := innerJoin Order.customer id db.orders db.customers

def tagged (db : Database) := leftJoin parentKey Prod.fst (joined db) (eligible db)

theorem parentBlock (db : Database) (order : Order) :
    innerRows Order.customer id order db.customers =
      match order.customer with
      | none => []
      | some key => List.replicate (parents db key) (order, some (some key)) := by
  unfold innerRows matchesFor select
  cases order.customer with
  | none => simp [Foundation.eq3, holds]
  | some key =>
    have pred : (fun cell : Cell => holds (Foundation.eq3 (some key) (id cell))) =
        (fun cell => cell == some key) := by
      funext cell
      rw [Bool.eq_iff_iff]
      simp [eq3_true]
    rw [pred, List.filter_beq, List.map_replicate]
    rfl

theorem tagHits (db : Database) (key : Int) :
    matchesFor Prod.fst (some key) (eligible db) =
      List.replicate (active db key) (some key, some true) := by
  unfold matchesFor select eligible active
  rw [List.filter_filter, ← List.filter_beq]
  apply congrArg (fun predicate => db.tags.filter predicate)
  funext tag
  rw [Bool.eq_iff_iff]
  simp [eq3_true, Prod.ext_iff, and_comm]

theorem tagBlock (db : Database) (key : Int) (order : Order) :
    (leftRows parentKey Prod.fst (order, some (some key)) (eligible db)).map
      (fun row => row.1.1) = List.replicate (max 1 (active db key)) order := by
  unfold leftRows innerRows
  simp only [parentKey, Option.join, Option.bind_some, id_eq, tagHits, List.map_replicate]
  cases active db key with
  | zero => rfl
  | succ count =>
    rw [Nat.max_eq_right (by omega), List.replicate_succ]
    simp
    exact (List.replicate_succ ..).symm

def enumerate (db : Database) : Source → List Order
  | .scan => db.orders
  | .joined => (joined db).map Prod.fst
  | .tagged => (tagged db).map fun row => row.1.1
  | .nonnull input => (enumerate db input).filter fun row => row.customer.isSome

theorem refines (db : Database) (source : Source) : enumerate db source = rows db source := by
  induction source with
  | scan => rfl
  | nonnull input ih => simp only [enumerate, rows, ih]
  | joined =>
    simp only [enumerate, joined, innerJoin, List.map_flatMap, rows]
    apply expand_congr
    intro order _
    rw [parentBlock]
    cases eq : order.customer <;> simp [expand, eq]
  | tagged =>
    simp only [enumerate, tagged, leftJoin, joined, innerJoin, List.flatMap_assoc,
      List.map_flatMap, rows]
    apply expand_congr
    intro order _
    rw [parentBlock]
    cases eq : order.customer <;> simp [expand, eq, List.flatMap_replicate, tagBlock]

def observe (db : Database) (query : Query) := project (enumerate db query.source) query.output

theorem replay (req : Request) (lines : List String) (used : List Fact)
    (ok : check req lines = some used) (db : Database) (valid : ∀ fact ∈ used, Holds db fact) :
    schema req.start.output = schema req.goal.output ∧ observe db req.start = observe db req.goal := by
  simp only [observe, refines]
  exact (checkSound req lines used ok).2.2 db valid

def survivingBound (db : Database) : Prop :=
  ∀ key, referenced db key → 0 < parents db key → active db key ≤ 1

theorem growth (db : Database) (input : List Order) :
    (input.flatMap (expand db false)).length ≤ (input.flatMap (expand db true)).length ∧
    ((input.flatMap (expand db false)).length = (input.flatMap (expand db true)).length →
      ∀ order ∈ input, ∀ key, order.customer = some key → 0 < parents db key → active db key ≤ 1) := by
  induction input with
  | nil => simp
  | cons order rest ih =>
    simp only [List.flatMap_cons, List.length_append, List.forall_mem_cons]
    have tail := ih.1
    cases eq : order.customer with
    | none =>
      have empty (flag : Bool) : expand db flag order = [] := by simp [expand, eq]
      simp only [empty, List.length_nil, Nat.zero_add]
      exact ⟨tail, fun equal => ⟨by simp, ih.2 equal⟩⟩
    | some key =>
      have grows := Nat.mul_le_mul_left (parents db key) (Nat.le_max_left 1 (active db key))
      rw [Nat.mul_one] at grows
      simp only [expand, eq, List.length_replicate, Bool.false_eq_true, ↓reduceIte, Nat.mul_one]
      refine ⟨by omega, fun equal => ⟨?_, ih.2 (by omega)⟩⟩
      intro other same positive
      cases same
      have bound := Nat.le_of_mul_le_mul_left (a := max 1 (active db key)) (b := 1)
        (by rw [Nat.mul_one]; omega) positive
      omega

theorem eliminateTags {Result : Type} (db : Database) (projectRow : Order → Result) :
    ((enumerate db .joined).map projectRow).Perm ((enumerate db .tagged).map projectRow) ↔
      survivingBound db := by
  rw [refines, refines]
  constructor
  · intro perm key witness positive
    obtain ⟨order, mem, same⟩ := witness
    have lengths := perm.length_eq
    simp only [List.length_map] at lengths
    exact (growth db db.orders).2 lengths order mem key same positive
  · intro bound
    have equal : rows db .joined = rows db .tagged := by
      apply expand_congr
      intro order mem
      cases eq : order.customer with
      | none => simp [expand, eq]
      | some key =>
        by_cases zero : parents db key = 0
        · simp [expand, eq, zero]
        have unique := bound key ⟨order, mem, eq⟩ (by omega)
        simp [expand, eq, Nat.max_eq_left unique]
    rw [equal]

def offending (db : Database) (order : Order) : Bool :=
  match order.customer with
  | none => false
  | some key => decide (0 < parents db key ∧ 1 < active db key)

def findOrder (db : Database) := db.orders.find? (offending db)

theorem searchExact {Result : Type} (db : Database) (projectRow : Order → Result) :
    findOrder db = none ↔
      ((enumerate db .joined).map projectRow).Perm ((enumerate db .tagged).map projectRow) := by
  rw [eliminateTags, findOrder, List.find?_eq_none]
  constructor
  · intro clean key witness positive
    obtain ⟨order, mem, same⟩ := witness
    have safe := clean order mem
    simp [offending, same, positive] at safe
    exact safe
  · intro bound order mem
    cases same : order.customer with
    | none => simp [offending, same]
    | some key =>
      simp only [offending, same, decide_eq_true_eq]
      exact fun bad => Nat.not_lt_of_ge (bound key ⟨order, mem, same⟩ bad.1) bad.2

def shrink (order : Order) : Database :=
  ⟨[order], [order.customer], List.replicate 2 (order.customer, some true)⟩

def size (db : Database) := db.orders.length + db.customers.length + db.tags.length

theorem minimal (db : Database) (order : Order) (found : findOrder db = some order) :
    (shrink order).orders.Sublist db.orders ∧ (shrink order).customers.Sublist db.customers ∧
    (shrink order).tags.Sublist db.tags ∧ size (shrink order) = 4 ∧ 4 ≤ size db ∧
    enumerate (shrink order) .joined = [order] ∧ enumerate (shrink order) .tagged = [order, order] := by
  unfold findOrder at found
  have mem := List.mem_of_find?_eq_some found
  have bad := List.find?_some found
  cases same : order.customer with
  | none => simp [offending, same] at bad
  | some key =>
    simp only [offending, same, decide_eq_true_eq, parents, active] at bad
    have parent : (List.replicate 1 (some key)).Sublist db.customers :=
      List.replicate_sublist_iff.mpr bad.1
    have tags : (List.replicate 2 (some key, some true)).Sublist db.tags :=
      List.replicate_sublist_iff.mpr bad.2
    have orders : [order].Sublist db.orders := List.singleton_sublist.mpr mem
    refine ⟨orders, ?_, ?_, rfl, ?_, ?_, ?_⟩
    · simp only [shrink, same]; exact parent
    · simp only [shrink, same]; exact tags
    · have first := orders.length_le
      have second := parent.length_le
      have third := tags.length_le
      simp only [List.length_replicate, List.length_cons, List.length_nil] at first second third
      unfold size
      omega
    · rw [refines]; simp [rows, expand, shrink, parents, same]
    · rw [refines]; simp [rows, expand, shrink, parents, active, same, List.replicate_succ]

theorem sameSupport (db : Database) (predicate : Order → Bool) :
    (enumerate db .joined).any predicate = (enumerate db .tagged).any predicate := by
  have blocks (order item : Order) : item ∈ expand db false order ↔ item ∈ expand db true order := by
    cases same : order.customer with
    | none => simp [expand, same]
    | some key =>
      have positive : max 1 (active db key) ≠ 0 := by omega
      simp [expand, same, List.mem_replicate, Nat.mul_eq_zero, positive]
  rw [refines, refines, Bool.eq_iff_iff]
  simp only [rows, List.any_eq_true, List.mem_flatMap, blocks]

private def sample (key : Cell) : Order := ⟨none, key, none, "x"⟩

private def separator := shrink (sample (some 1))

def probes : List Value := [.single none, .pair none none, .total 1, .text "x"]

def supportOnly (output : Output) : Bool :=
  probes.all fun value =>
    observe separator ⟨.joined, output⟩ value == observe separator ⟨.tagged, output⟩ value

theorem separates (output : Output)
    (equal : observe separator ⟨.joined, output⟩ = observe separator ⟨.tagged, output⟩) :
    supportOnly output = true := by
  simp [supportOnly, equal]

theorem unconditional (output : Output) :
    (∀ db, observe db ⟨.joined, output⟩ = observe db ⟨.tagged, output⟩) ↔
      supportOnly output = true := by
  constructor
  · exact fun universal => separates output (universal separator)
  · intro accepted db
    funext value
    cases output <;> try exact absurd accepted (by decide)
    all_goals cases value <;> simp only [observe, project, ← groupLaw, sameSupport]

theorem otherFacts (fact : Fact) (different : fact ≠ .oneActive) : Holds separator fact := by
  cases fact with
  | oneActive => contradiction
  | present => simp [Holds, separator, shrink, sample]
  | uniqueId =>
    intro key
    exact Nat.le_trans List.countP_le_length (by decide)
  | covered | oneParent =>
    simp [Holds, referenced, separator, shrink, sample, parents]

def discover (output : Output) : List Fact :=
  if supportOnly output then [] else [.oneActive]

theorem weakest (output : Output) (facts : List Fact) :
    (∀ db, (∀ fact ∈ facts, Holds db fact) →
      observe db ⟨.joined, output⟩ = observe db ⟨.tagged, output⟩) ↔
      discover output ⊆ facts := by
  by_cases insensitive : supportOnly output = true
  · exact iff_of_true (fun db _ => (unconditional output).mpr insensitive db)
      (by simp [discover, insensitive])
  rw [discover, if_neg insensitive]
  simp only [List.subset_def, List.mem_singleton, forall_eq]
  constructor
  · intro sound
    apply Classical.byContradiction
    intro missing
    apply insensitive
    apply separates
    apply sound
    intro fact mem
    exact otherFacts fact (fun same => missing (same ▸ mem))
  · intro mem db valid
    simp only [observe, refines, eraseTags db (valid .oneActive mem)]

#guard (joined ⟨[sample none], [none], []⟩).isEmpty
#guard (tagged ⟨[sample (some 1)], [], []⟩).isEmpty
#guard (tagged ⟨[sample (some 1)], [some 1], [(some 1, none), (some 1, some false),
  (some 2, some true)]⟩).map Prod.snd == [none]
#guard (tagged ⟨[sample (some 1)], [some 1, some 1],
  List.replicate 3 (some 1, some true)⟩).length == 6
#guard observe ⟨[sample (some 1), sample (some 2)], [some 1, some 1], []⟩
  ⟨.tagged, .payload⟩ (.text "x") == 2
#guard (enumerate ⟨[sample none, sample (some 1)], [], []⟩
  (.nonnull (.nonnull .scan))).map Order.customer == [some 1]

private def orphan : Database :=
  ⟨[sample (some 1)], [], List.replicate 2 (some 1, some true)⟩

#guard active orphan 1 == 2 && (tagged orphan).isEmpty && (joined orphan).isEmpty
#guard (tagged { orphan with customers := [some 1] }).length == 2

private def collision : Database :=
  ⟨[sample (some 1), sample (some 2)], [some 1, some 1], []⟩

#guard (enumerate collision .tagged).map Order.payload == collision.orders.map Order.payload &&
  (enumerate collision .tagged).map Order.customer != collision.orders.map Order.customer

private def mixed : Database :=
  ⟨[sample none, sample (some 1), sample (some 2), sample (some 3)],
    [none, some 2, some 3, some 3],
    [(none, some true), (none, some true), (some 1, some true), (some 1, some true),
     (some 2, none), (some 2, some true), (some 3, some true), (some 3, some true)]⟩

#guard (findOrder orphan).isNone
#guard (findOrder { mixed with customers := [none, some 2] }).isNone
#guard (findOrder mixed).map Order.customer == some (some 3)
#guard (findOrder mixed).map (fun order => (tagged (shrink order)).length) == some 2

#print axioms separates
#print axioms otherFacts
#print axioms weakest
#print axioms sameSupport
#print axioms unconditional
#print axioms searchExact
#print axioms minimal
#print axioms growth
#print axioms eliminateTags
#print axioms parentBlock
#print axioms tagHits
#print axioms tagBlock
#print axioms refines
#print axioms replay

end Prometheus.Explicit
