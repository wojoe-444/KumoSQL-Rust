import Rows
import GuardedErrors

namespace Foundation
open JoinTrial.NullTruth (Truth holds)
open JoinTrial.GuardedErrors

variable {Key Probe Parent : Type} [DecidableEq Key]
  (probeKey : Probe → Option Key) (parentKey : Parent → Option Key)

def present (row : Joined Probe Parent) : Truth :=
  if row.2.isSome then .isTrue else .isFalse

theorem presence_filter (probes : List Probe) (parents : List Parent) :
    (leftJoin probeKey parentKey probes parents).filter (fun row => holds (present row)) =
      innerJoin probeKey parentKey probes parents := by
  unfold leftJoin innerJoin
  induction probes with
  | nil => rfl
  | cons probe rest ih =>
    simp only [List.flatMap_cons, List.filter_append, ih]
    congr 1
    unfold leftRows innerRows
    cases matchesFor parentKey (probeKey probe) parents with
    | nil => rfl
    | cons parent others =>
      apply List.filter_eq_self.mpr
      intro row member
      change row ∈ (parent :: others).map (fun item => (probe, some item)) at member
      obtain ⟨_, _, rfl⟩ := List.mem_map.mp member
      rfl

theorem guarded_left (probes : List Probe) (parents : List Parent)
    (body : Joined Probe Parent → Eval) :
    whereBag (guarded (fun row => some (present row)) body)
      (leftJoin probeKey parentKey probes parents) =
    whereBag body (innerJoin probeKey parentKey probes parents) := by
  rw [guarded_sequential, whereBag_total, presence_filter]
  rfl

def drops (result : Eval) : Prop := result ≠ none ∧ keeps result ≠ true

theorem restrict_iff {Row Output : Type} (rows : List Row) (gate : Row → Bool)
    (body : Row → Eval) (observe : Row → Output) :
    SameBag ((whereBag body (rows.filter gate)).map (List.map observe))
      ((whereBag body rows).map (List.map observe)) ↔
    Fails body (rows.filter gate) ∨ (∀ row ∈ rows, gate row = false → drops (body row)) := by
  unfold whereBag
  by_cases matched : Fails body (rows.filter gate)
  · obtain ⟨row, member, bad⟩ := (fails_iff _ _).mp matched
    have allBad := (fails_iff body rows).mpr ⟨row, (List.mem_filter.mp member).1, bad⟩
    rw [if_pos matched, if_pos allBad]
    exact iff_of_true trivial (Or.inl matched)
  rw [if_neg matched, or_iff_right matched]
  by_cases failed : Fails body rows
  · rw [if_pos failed]
    obtain ⟨row, member, bad⟩ := (fails_iff _ _).mp failed
    have missing : gate row = false := by
      cases test : gate row with
      | false => rfl
      | true => exact False.elim (matched ((fails_iff _ _).mpr
          ⟨row, List.mem_filter.mpr ⟨member, test⟩, bad⟩))
    exact iff_of_false id (fun safe => (safe row member missing).1 bad)
  rw [if_neg failed]
  let accept := fun row => keeps (body row)
  have commute : (rows.filter gate).filter accept = (rows.filter accept).filter gate := by
    simp only [List.filter_filter, Bool.and_comm]
  change List.Perm (((rows.filter gate).filter accept).map observe)
    ((rows.filter accept).map observe) ↔ _
  rw [commute]
  constructor
  · intro perm row member missing
    have size := perm.length_eq
    simp only [List.length_map] at size
    refine ⟨fun bad => failed ((fails_iff _ _).mpr ⟨row, member, bad⟩), ?_⟩
    intro kept
    have hit := List.length_filter_eq_length_iff.mp size row (List.mem_filter.mpr ⟨member, kept⟩)
    simp [missing] at hit
  · intro safe
    have unchanged : (rows.filter accept).filter gate = rows.filter accept := by
      apply List.filter_eq_self.mpr
      intro row member
      obtain ⟨inside, kept⟩ := List.mem_filter.mp member
      cases test : gate row with
      | true => rfl
      | false => exact False.elim ((safe row inside test).2 kept)
    rw [unchanged]

theorem guard_removal_iff {Output : Type} (probes : List Probe) (parents : List Parent)
    (body : Joined Probe Parent → Eval) (observe : Joined Probe Parent → Output) :
    SameBag ((whereBag body (innerJoin probeKey parentKey probes parents)).map (List.map observe))
      ((whereBag body (leftJoin probeKey parentKey probes parents)).map (List.map observe)) ↔
    Fails body (innerJoin probeKey parentKey probes parents) ∨
      (∀ row ∈ leftJoin probeKey parentKey probes parents, row.2 = none → drops (body row)) := by
  have rule := restrict_iff (leftJoin probeKey parentKey probes parents)
    (fun row => holds (present row)) body observe
  rw [presence_filter] at rule
  have absent (row : Joined Probe Parent) : holds (present row) = false ↔ row.2 = none := by
    cases row with | mk probe parent => cases parent <;> simp [present, holds]
  simpa only [absent] using rule

theorem universal_removal_iff {Output : Type} (body : Joined Probe Parent → Eval)
    (observe : Joined Probe Parent → Output) :
    (∀ probes parents,
      SameBag ((whereBag body (innerJoin probeKey parentKey probes parents)).map (List.map observe))
        ((whereBag body (leftJoin probeKey parentKey probes parents)).map (List.map observe))) ↔
    ∀ probe, drops (body (probe, none)) := by
  simp only [guard_removal_iff]
  constructor
  · intro safe probe
    exact ((safe [probe] []).resolve_left (by simp [Fails, innerJoin, innerRows,
      matchesFor, select])) (probe, none) (by simp [leftJoin, leftRows, innerRows,
        matchesFor, select]) rfl
  · intro safe probes parents
    right
    rintro ⟨probe, parent⟩ _ missing
    change parent = none at missing
    subst parent
    exact safe probe

theorem drops_iff (result : Eval) :
    drops result ↔ result = some .isFalse ∨ result = some .unknown := by
  cases result with
  | none => simp [drops]
  | some truth => cases truth <;> simp [drops, keeps, holds]

#print axioms drops_iff
#print axioms universal_removal_iff
#print axioms restrict_iff
#print axioms guard_removal_iff

private def sample := leftJoin (some : Nat → Option Nat) some

theorem distinct_collision :
    let outer := (sample [0, 1] [1]).map (fun _ => 0)
    let inner := (innerJoin some some [0, 1] [1]).map (fun _ => 0)
    outer.length ≠ inner.length ∧ outer.eraseDups = inner.eraseDups := by decide

#print axioms distinct_collision

theorem padding_error :
    whereBag (guarded (fun row => some (present row)) (fun _ => none))
      (sample [0] []) = some [] ∧
    whereBag (eagerAnd (fun row => some (present row)) (fun _ => none))
      (sample [0] []) = none := by decide

theorem matched_error_masks :
    whereBag (guarded (fun row => some (present row)) (fun _ => none))
      (sample [0, 1] [1]) = none ∧
    whereBag (eagerAnd (fun row => some (present row)) (fun _ => none))
      (sample [0, 1] [1]) = none := by decide

#print axioms presence_filter
#print axioms guarded_left
#print axioms padding_error
#print axioms matched_error_masks
end Foundation
