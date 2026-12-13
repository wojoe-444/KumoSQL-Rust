import RewriteEvidence
namespace RewriteChain
open RewriteEvidence

/-- IDs stand for exact input and output texts. The last two flags are
    the presence of failed independent and planner records, respectively. -/
structure Step where
  source : Nat
  target : Nat
  success : Bool
  status : Status
  guarded : Bool
  refused : Bool
  rejected : Bool

def finish (start : Nat) (steps : List Step) :=
  steps.foldl (fun _ s => s.target) start

def follows (start : Nat) : List Step → Bool
  | [] => true
  | s :: ss => start == s.source && follows s.target ss

def linked (start : Nat) (steps : List Step) :=
  ((start :: steps.map Step.target).zip steps).all (fun (x,s) => x == s.source)

theorem links (start : Nat) (steps : List Step) :
    linked start steps = follows start steps := by
  induction steps generalizing start with
  | nil => rfl
  | cons s ss ih =>
    change (start == s.source && linked s.target ss) = _
    rw [ih,follows]

theorem finish_append (x : Nat) (a b : List Step) :
    finish x (a ++ b) = finish (finish x a) b := by simp [finish]

theorem follows_append (x : Nat) (a b : List Step) :
    follows x (a ++ b) = (follows x a && follows (finish x a) b) := by
  induction a generalizing x with
  | nil => rfl
  | cons s ss ih => simp [follows,ih,finish,Bool.and_assoc]

theorem no_gap (x : Nat) (ss : List Step) :
    linked x ss = true ↔ ∀ a s b, ss = a ++ s :: b → finish x a = s.source := by
  rw [links]
  constructor
  · rintro ok a s b rfl
    simp [follows_append,follows] at ok
    exact ok.2.1
  · induction ss generalizing x with
    | nil => intro; rfl
    | cons s ss ih =>
      intro h
      have first : x = s.source := h [] s ss rfl
      have rest := ih s.target (fun a t b eq => h (s :: a) t b (by simp [eq]))
      simp [follows,first,rest]

def refusal (s : Step) :=
  s.refused || (s.guarded && s.success && !trusted s.status)

def combine (x : Nat) (ss : List Step) (direct : Bool) : Status :=
  if !(ss.all Step.success) then .failed
  else if !linked x ss || ss.any refusal then .unproven
  else if finish x ss == x then
    if ss.any Step.rejected then .unproven else .unchanged
  else if !(ss.any Step.rejected) && ss.all (fun s => trusted s.status) then .proven
  else if ss.any Step.rejected then .unproven
  else if direct then .proven else .unproven

theorem accepted (x : Nat) (ss : List Step) (direct : Bool) :
    trusted (combine x ss direct) = true ↔
    ss.all Step.success = true ∧ linked x ss = true ∧ ss.any refusal = false ∧
    ss.any Step.rejected = false ∧
    (finish x ss = x ∨ ss.all (fun s => trusted s.status) = true ∨ direct = true) := by
  unfold combine
  simp only [Bool.or_eq_true,Bool.not_eq_true',Bool.and_eq_true,beq_iff_eq]
  generalize ss.all Step.success = success
  generalize linked x ss = linkedOK
  generalize ss.any refusal = rejected
  generalize ss.any Step.rejected = plannerFailed
  generalize ss.all (fun s => trusted s.status) = allTrusted
  grind [trusted]

theorem gap_refused (x : Nat) (a b : List Step) (s : Step) (direct : Bool)
    (gap : finish x a ≠ s.source) : trusted (combine x (a ++ s :: b) direct) = false := by
  cases h : trusted (combine x (a ++ s :: b) direct) with
  | false => rfl
  | true => exact False.elim (gap ((no_gap ..).mp ((accepted ..).mp h).2.1 a s b rfl))

theorem all_safe {x : Nat} {ss : List Step} {direct : Bool}
    (ok : trusted (combine x ss direct) = true) {s : Step} (mem : s ∈ ss) :
    s.success = true ∧ s.refused = false ∧ s.rejected = false ∧
    (s.guarded = true → trusted s.status = true) := by
  obtain ⟨suc,_,safe,plan,_⟩ := (accepted ..).mp ok
  have yes := List.all_eq_true.mp suc s mem
  have hs := List.any_eq_false.mp safe s mem
  have hp := List.any_eq_false.mp plan s mem
  simp [refusal,yes] at hs
  exact ⟨yes,hs.1,by simpa using hp,hs.2⟩

/-- Local soundness is an explicit premise. The text on which each proof
    was established must be the result of the preceding step. -/
theorem compose (R : Nat → Nat → Prop) (refl : ∀ x, R x x)
    (trans : ∀ x y z, R x y → R y z → R x z)
    (x : Nat) (ss : List Step) (connected : follows x ss = true)
    (sound : ∀ s ∈ ss, R s.source s.target) : R x (finish x ss) := by
  induction ss generalizing x with
  | nil => exact refl x
  | cons s ss ih =>
    simp only [follows,Bool.and_eq_true,beq_iff_eq] at connected
    rw [connected.1]
    exact trans _ s.target _ (sound s (by simp))
      (ih _ connected.2 (fun t h => sound t (List.mem_cons_of_mem s h)))

theorem trusted_sound (R : Nat → Nat → Prop) (refl : ∀ x, R x x)
    (trans : ∀ x y z, R x y → R y z → R x z)
    (x : Nat) (ss : List Step) (direct : Bool)
    (steps : ∀ s ∈ ss, trusted s.status = true → R s.source s.target)
    (whole : direct = true → R x (finish x ss))
    (ok : trusted (combine x ss direct) = true) : R x (finish x ss) := by
  obtain ⟨_,link,_,_,same|all|proof⟩ := (accepted ..).mp ok
  · rw [same]; exact refl x
  · rw [links] at link
    exact compose R refl trans x ss link (fun s h => steps s h (List.all_eq_true.mp all s h))
  · exact whole proof

#print axioms no_gap
#print axioms gap_refused
#print axioms all_safe
#print axioms trusted_sound
end RewriteChain
