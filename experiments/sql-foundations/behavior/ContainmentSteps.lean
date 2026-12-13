import ContainmentAdmission
import ContainmentReplay

/- Set-operation steps from prove_contained and branches on plain,
   positionally aligned bodies. Direct leaves use the independent fragment
   checker instead of trusting an equality verdict or filter implication. -/
namespace Directional
open Containment RustAdmission

theorem plain_iff (q : Wrappers) :
    plain q = true ↔
    q.hasWith = false ∧ q.ordered = false ∧ q.limited = false ∧ q.piped = false := by
  simp [plain, and_assoc]

def fromNarrow (more : Test) (s : Mode) (x y : Query) :=
  match x with
  | .select .. => false
  | .combine op a b =>
    (choices s op).any fun (side,mode) =>
      more mode (match side with | .left => a | .right => b) y

theorem alternatives (more : Test) (s : Mode) (x y : Query) :
    fromNarrow more s x y = below more s x y := by
  cases x with
  | select => rfl
  | combine op a b =>
    cases op <;> simp [fromNarrow, choices, below, narrowRule]

theorem expansion (s : Mode) (op : Op) : expand s op = broadRule s op := by
  cases s <;> cases op <;> decide

/-- Flattening any number of compatible union levels preserves inclusion
    from a single accepted branch into the entire broad result. -/
theorem branch_sound {s : Mode} {x y part : Query} (member : part ∈ branches s y)
    (sub : Included s x part) : Included s x y := by
  induction y with
  | select =>
    simp [branches] at member
    subst part
    exact sub
  | combine op a b ha hb =>
    rw [branches] at member
    split at member
    · next expanded =>
      rw [expansion] at expanded
      intro R K _ db value key k
      apply broad_step expanded
      rcases List.mem_append.mp member with left | right
      · exact Or.inl (ha left R K db value key k)
      · exact Or.inr (hb right R K db value key k)
    · simp at member
      subst part
      exact sub

def fromBroad (more : Test) (s : Mode) (x y : Query) : Bool :=
  let parts := branches s y
  decide (parts.length > 1) && parts.any (more s x)

theorem fromBroad_sound {more : Test} (ih : Sound more) : Sound (fromBroad more) := by
  intro s x y h
  obtain ⟨part,member,ok⟩ := List.any_eq_true.mp (Bool.and_eq_true_iff.mp h).2
  exact branch_sound member (ih s x part ok)

def recheck : Nat → Test
  | 0 => direct
  | n + 1 => fun s x y =>
    direct s x y || fromNarrow (recheck n) s x y || fromBroad (recheck n) s x y

theorem recheck_sound (fuel : Nat) : Sound (recheck fuel) := by
  induction fuel with
  | zero => exact fun _ _ _ h => direct_sound h
  | succ n ih =>
    intro s x y h
    simp only [recheck, Bool.or_eq_true, alternatives] at h
    rcases h with (hd | hl) | hr
    · exact direct_sound hd
    · exact below_sound ih s x y hl
    · exact fromBroad_sound ih s x y hr

/-- A verified multiplicity counterexample rules out every fuel bound
    for any mode to which this witness transfers. -/
theorem exclude {s : Mode} {x y : Query} {rows a b : Rows}
    (bad : Separated s x y rows a b) (needed : Mode) (transfer : witnessApplies s needed = true)
    (fuel : Nat) : recheck fuel needed x y = false := by
  apply Bool.eq_false_iff.mpr
  intro h
  apply bad.2.2.2
  intro R K _ db value key k
  have yes := recheck_sound fuel needed x y h R K db value key k
  exact Nat.le_of_not_lt fun lt => Nat.not_lt_of_ge yes ((witness_iff ..).mp transfer _ _ lt)

def Refuted (s : Mode) (x y : Query) (rows a b : Rows) : Prop :=
  Separated s x y rows a b ∧ ∀ needed, witnessApplies s needed = true →
    ∀ fuel, recheck fuel needed x y = false

theorem separate_checked {s : Mode} {x y : Query} {rows a b : Rows}
    (w : witness s x y rows a b = true) : Refuted s x y rows a b :=
  ⟨separate w, exclude (separate w)⟩

/-- Independent development-only evidence for a particular direction and
    use. A missing lowering or a stronger multiplicity request fails closed. -/
def checkedUse (p : Request) (reg : Registry) (note : String) (pair : Option Shape)
    (r : Report) (fuel : Nat) (narrow broad : Option Query) :=
  usable p reg note pair r &&
  match narrow, broad with
  | some x, some y => recheck fuel r.mode x y
  | _, _ => false

theorem checked_use_sound {p : Request} {reg : Registry} {note : String}
    {pair : Option Shape} {r : Report} {fuel : Nat} {narrow broad : Option Query}
    (ok : checkedUse p reg note pair r fuel narrow broad = true) :
    r.status = .contained ∧ p.position = true ∧
    (∀ t ∈ r.assumptions, acceptsText p.admission (signals pair) reg note r.assumptions t = true) ∧
    ∃ x y, narrow = some x ∧ broad = some y ∧ Included p.mode x y := by
  obtain ⟨approved,checked⟩ := Bool.and_eq_true_iff.mp ok
  obtain ⟨status,valid,position,_,premises⟩ := (usable_iff ..).mp approved
  refine ⟨status, position, premises, ?_⟩
  cases narrow with
  | none => contradiction
  | some x =>
    cases broad with
    | none => contradiction
    | some y =>
      refine ⟨x,y,rfl,rfl,?_⟩
      intro R K _ db value key k
      exact (covers_iff ..).mp valid _ _ (recheck_sound fuel r.mode x y checked R K db value key k)

-- Membership survives a broad UNION DISTINCT. A bag proof cannot take
-- that shortcut, even under several UNION ALL nodes.
example :
    let a := Query.select 0 false none
    let b := Query.select 1 false none
    let c := Query.combine .unionAll b (.combine .union a b)
    recheck 1 .set a c = true ∧ recheck 1 .bag a c = false := by decide

-- The right side can justify intersection, never subtraction.
example :
    let a := Query.select 0 false none
    let b := Query.select 1 false none
    recheck 1 .bag (.combine .interAll a b) b = true ∧
      recheck 1 .bag (.combine .exceptAll a b) b = false := by decide

#print axioms plain_iff
#print axioms alternatives
#print axioms expansion
#print axioms branch_sound
#print axioms recheck_sound
#print axioms separate_checked
#print axioms checked_use_sound
end Directional
