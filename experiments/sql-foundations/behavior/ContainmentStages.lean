import ContainmentFilter

namespace Containment

structure Filters where
  w : Option Int
  h : Option Int
  q : Option Int

-- Narrowing before a whole-input transformation would require a separate
-- proof about that transformation. Identical thresholds suffice here.
def allowed (group window : Bool) (x y : Filters) : Bool :=
  tighter x.w y.w && tighter x.h y.h && tighter x.q y.q &&
  (!(group || window) || x.w == y.w) && (!window || x.h == y.h)

variable {R : Type}

def stage (enabled : Bool) (f : List R → List R) := if enabled then some f else none

def execute (group window : Bool) (g v : List R → List R)
    (w h q : R → Option Int) (rows : List R) (x : Filters) :=
  run (stage group g) (stage window v)
    (threshold w x.w) (threshold h x.h) (threshold q x.q) rows

def Stronger (group window : Bool) (x y : Filters) : Prop :=
  ∀ (R K : Type) [DecidableEq K] (g v : List R → List R)
    (w h q : R → Option Int) (rows : List R) (key : R → K) (d : Bool) (s : Mode),
    Within s (project d key (execute group window g v w h q rows x))
      (project d key (execute group window g v w h q rows y))

theorem stage_enabled (b : Bool) (f : List R → List R) : (stage b f).isSome = b := by
  cases b <;> rfl

theorem stronger {group window : Bool} {x y : Filters} (ok : allowed group window x y = true) :
    Stronger group window x y := by
  intro R K _ g v w h q rows key d s
  simp only [allowed, Bool.and_eq_true, Bool.or_eq_true, beq_iff_eq] at ok
  obtain ⟨⟨⟨⟨hw, hh⟩, hq⟩, before⟩, after⟩ := ok
  apply projected _ key d s
  apply pipeline _ _ (threshold_imp q hq)
  · refine ⟨threshold_imp w hw, fun block => ?_⟩
    rw [stage_enabled, stage_enabled] at block
    rw [before.resolve_left (by simp [block])]
    exact fun _ h => h
  · refine ⟨threshold_imp h hh, fun block => ?_⟩
    rw [stage_enabled] at block
    rw [after.resolve_left (by simp [block])]
    exact fun _ h => h

#print axioms stronger
end Containment
