import ContainmentFilter

/- Directional containment for aligned set operations. The rules use
   multiplicities after projection. No LIMIT, pipe or other wrapper may
   be silently stripped from a query when applying one of these rules. -/
namespace Containment

inductive Op where
  | unionAll | union | interAll | inter | exceptAll | except
  deriving DecidableEq

def merge : Op → Nat → Nat → Nat
  | .unionAll => Bags.multiplicity .append
  | .union => Bags.multiplicity .union
  | .inter => Bags.multiplicity .inter
  | .except => Bags.multiplicity .diff
  | .interAll => min
  | .exceptAll => Nat.sub

-- For DISTINCT, an inclusion proof about membership suffices even
-- when the requested final observation counts duplicates.
def narrowRule (s : Mode) : Op → Option (Mode × Bool)
  | .inter => some (.set, true)
  | .interAll => some (s, true)
  | .except => some (.set, false)
  | .exceptAll => some (s, false)
  | _ => none

def broadRule (s : Mode) : Op → Bool
  | .unionAll => true
  | .union => decide (s = .set)
  | _ => false

theorem narrow_step {s t : Mode} {op : Op} {either : Bool} {a b c : Nat}
    (rule : narrowRule s op = some (t, either))
    (h : seen t a ≤ seen t c ∨ (either = true ∧ seen t b ≤ seen t c)) :
    seen s (merge op a b) ≤ seen s c := by
  cases op <;> cases s <;> simp [narrowRule] at rule
  all_goals
    obtain ⟨rfl, rfl⟩ := rule
    simp [merge, Bags.multiplicity, seen, Nat.sub_eq] at *
    first | omega | split <;> omega

theorem broad_step {s : Mode} {op : Op} {a b c : Nat}
    (rule : broadRule s op = true)
    (h : seen s c ≤ seen s a ∨ seen s c ≤ seen s b) :
    seen s c ≤ seen s (merge op a b) := by
  cases op <;> cases s <;> simp [broadRule] at rule
  all_goals
    simp only [merge, Bags.multiplicity, seen] at *
    first | omega | split <;> omega

inductive Query where
  | select (source : Nat) (distinct : Bool) (bound : Option Int)
  | combine (op : Op) (a b : Query)
  deriving DecidableEq

variable {R K : Type} [DecidableEq K]

def count (db : Nat → List R) (value : R → Option Int) (key : R → K) (k : K) :
    Query → Nat
  | .select i d p =>
    (project d key ((db i).filter (passes (threshold value p)))).count k
  | .combine op x y => merge op (count db value key k x) (count db value key k y)

def Included (s : Mode) (x y : Query) : Prop :=
  ∀ (R K : Type) [DecidableEq K] (db : Nat → List R) (value : R → Option Int)
    (key : R → K) (k : K),
    seen s (count db value key k x) ≤ seen s (count db value key k y)

def direct (s : Mode) (x y : Query) : Bool :=
  if x = y then true else
  match x, y with
  | .select i d p, .select j e q =>
    i == j && tighter p q && (decide (s = .set) || d || !e)
  | _, _ => false

theorem direct_sound {s : Mode} {x y : Query} (h : direct s x y = true) :
    Included s x y := by
  intro R K _ db value key k
  unfold direct at h
  split at h
  · subst y; exact Nat.le_refl _
  cases x with
  | combine => cases y <;> contradiction
  | select i d p =>
    cases y with
    | combine => contradiction
    | select j e q =>
      simp only [Bool.and_eq_true, beq_iff_eq] at h
      obtain ⟨⟨rfl, hp⟩, hd⟩ := h
      have le := ((narrowed (threshold_imp value hp) (List.Sublist.refl (db i))).map key).count_le k
      cases s <;> cases d <;> cases e <;> simp [count, project, distinct_count, seen] at hd ⊢ <;> omega

abbrev Test := Mode → Query → Query → Bool

def below (more : Test) (s : Mode) (x y : Query) : Bool :=
  match x with
  | .select .. => false
  | .combine op a b =>
    match narrowRule s op with
    | none => false
    | some (t, either) => more t a y || (either && more t b y)

def above (more : Test) (s : Mode) (x y : Query) : Bool :=
  match y with
  | .select .. => false
  | .combine op a b => broadRule s op && (more s x a || more s x b)

def check : Nat → Test
  | 0 => direct
  | n + 1 => fun s x y =>
    direct s x y || below (check n) s x y || above (check n) s x y

def Sound (test : Test) := ∀ s x y, test s x y = true → Included s x y

theorem below_sound {more : Test} (ih : Sound more) : Sound (below more) := by
  intro s x y h R K _ db value key k
  cases x with
  | select => contradiction
  | combine op a b =>
    cases rule : narrowRule s op with
    | none => simp [below, rule] at h
    | some pair =>
      obtain ⟨t, either⟩ := pair
      simp [below, rule] at h
      apply narrow_step rule
      rcases h with ha | ⟨he, hb⟩
      · exact .inl (ih _ _ _ ha R K db value key k)
      · exact .inr ⟨he, ih _ _ _ hb R K db value key k⟩

theorem above_sound {more : Test} (ih : Sound more) : Sound (above more) := by
  intro s x y h R K _ db value key k
  cases y with
  | select => contradiction
  | combine op a b =>
    simp [above] at h
    apply broad_step h.1
    exact h.2.imp (fun ha => ih _ _ _ ha R K db value key k)
      (fun hb => ih _ _ _ hb R K db value key k)

theorem sound (fuel : Nat) : Sound (check fuel) := by
  induction fuel with
  | zero => exact fun _ _ _ h => direct_sound h
  | succ n ih =>
    intro s x y h
    simp only [check, Bool.or_eq_true] at h
    rcases h with (hd | hl) | hr
    · exact direct_sound hd
    · exact below_sound ih s x y hl
    · exact above_sound ih s x y hr

-- A UNION DISTINCT on the broad side cannot carry a bag proof.
example : ¬ seen .bag 2 ≤ seen .bag (merge .union 2 0) := by decide
example : ¬ seen .set (merge .except 1 0) ≤ seen .set 0 := by decide

#print axioms narrow_step
#print axioms broad_step
#print axioms sound
end Containment
