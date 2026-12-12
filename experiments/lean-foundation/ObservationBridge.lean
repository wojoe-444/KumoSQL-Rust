import TrialBridge
import BagObservation

namespace Foundation
open JoinTrial (Parent)
open JoinTrial.BagObservation (innerJoin_perm leftJoin_perm perm_iff_countP)

variable {Probe : Type} (key : Probe → JoinTrial.Key) (first second : List Probe)

def visible (outer : Bool) (probes : List Probe) (parents : List Parent) :=
  projectRows (trialView key)
    (if outer then leftJoin key Parent.key probes parents
     else innerJoin key Parent.key probes parents)

theorem visible_perm (outer : Bool) (same : (first.map key).Perm (second.map key))
    {parents others : List Parent} (right : parents.Perm others) :
    (visible key outer first parents).Perm (visible key outer second others) := by
  cases outer
  · simp only [visible, Bool.false_eq_true, ↓reduceIte, trial_inner]
    exact innerJoin_perm same right
  · simp only [visible, ↓reduceIte, trial_left]
    exact leftJoin_perm same right

theorem empty_parent_keys (probes : List Probe) :
    (visible key true probes []).map Prod.fst = probes.map key := by
  induction probes with
  | nil => rfl
  | cons probe rest ih => exact congrArg (List.cons (key probe)) ih

theorem left_observation_iff :
    (∀ (parents : List Parent) (test : JoinTrial.Joined → Bool),
      (visible key true first parents).countP test =
      (visible key true second parents).countP test) ↔
    (first.map key).Perm (second.map key) := by
  constructor
  · intro observed
    have same := (perm_iff_countP.mpr (observed [])).map Prod.fst
    simpa only [empty_parent_keys] using same
  · intro same parents test
    exact (visible_perm key first second true same (List.Perm.refl parents)).countP_eq test

theorem inner_hides_null (parents : List Parent) :
    visible (id : JoinTrial.Key → JoinTrial.Key) false [none, none] parents = [] := by
  simp [visible, projectRows, innerJoin, innerRows, matchesFor, select, eq3,
    JoinTrial.NullTruth.holds]

theorem left_keeps_null (parents : List Parent) :
    visible (id : JoinTrial.Key → JoinTrial.Key) true [none, none] parents =
      [(none, none), (none, none)] := by
  have empty : parents.filter (fun _ => false) = [] := by
    induction parents with
    | nil => rfl
    | cons parent rest ih => exact ih
  simp [visible, projectRows, leftJoin, leftRows, innerRows, matchesFor, select, eq3,
    JoinTrial.NullTruth.holds, empty, trialView]

#print axioms inner_hides_null
#print axioms left_keeps_null
#print axioms visible_perm
#print axioms empty_parent_keys
#print axioms left_observation_iff
end Foundation
