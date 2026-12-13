import ConditionalEval

namespace TextSearch
open ConditionalEval

-- Zero-based candidate starts. A nonempty needle can overlap itself.
def hits (xs pat : List Nat) (lo : Nat) : List Nat :=
  (List.range xs.length).filter fun i => lo ≤ i && pat.isPrefixOf (xs.drop i)

theorem matches_at (xs pat : List Nat) (lo i : Nat) (hp : pat ≠ []) :
    i ∈ hits xs pat lo ↔ lo ≤ i ∧ i + pat.length ≤ xs.length ∧
      (xs.drop i).take pat.length = pat := by
  have pos : 0 < pat.length := List.length_pos_iff.mpr hp
  simp only [hits, List.mem_filter, List.mem_range, Bool.and_eq_true,
    decide_eq_true_eq, List.isPrefixOf_iff_prefix]
  constructor
  · rintro ⟨_, h, pref⟩
    have bound := pref.length_le
    rw [List.length_drop] at bound
    exact ⟨h, by omega, (List.prefix_iff_eq_take.mp pref).symm⟩
  · rintro ⟨h, b, eq⟩
    exact ⟨by omega, h, List.prefix_iff_eq_take.mpr eq.symm⟩

theorem ascending (xs pat : List Nat) (lo : Nat) :
    (hits xs pat lo).Pairwise (· < ·) :=
  List.pairwise_lt_range.filter _

def nth (is : List Nat) (k : Nat) := (is[k]?.map Nat.succ).getD 0

theorem missing (is : List Nat) (k : Nat) : nth is k = 0 ↔ is.length ≤ k := by
  rw [← List.getElem?_eq_none_iff]
  unfold nth
  cases is[k]? <;> simp

theorem found (is : List Nat) (i k : Nat) :
    nth is k = i+1 ↔ is[k]? = some i := by
  unfold nth
  cases is[k]? <;> simp

theorem first (xs pat : List Nat) (lo i : Nat) :
    nth (hits xs pat lo) 0 = i+1 ↔
      i ∈ hits xs pat lo ∧ ∀ j ∈ hits xs pat lo, i ≤ j := by
  rw [found]
  have ord := ascending xs pat lo
  generalize hits xs pat lo = matchesList at ord ⊢
  cases matchesList with
  | nil => simp
  | cons j js =>
    simp only [List.pairwise_cons] at ord
    rw [List.forall_mem_cons]
    simp only [List.getElem?_cons_zero, Option.some.injEq, List.mem_cons]
    constructor
    · rintro rfl
      exact ⟨Or.inl rfl, Nat.le_refl _, fun k hk => Nat.le_of_lt (ord.1 k hk)⟩
    · rintro ⟨(h|h), le, _⟩
      · exact h.symm
      · have := ord.1 _ h
        omega

-- Scan starts in descending order. The exclusive bound moves by one
-- unit for overlapping matches or by the width for disjoint matches.
def backward (gap bound : Nat) : List Nat → List Nat
  | [] => []
  | i :: is => if i < bound then i :: backward gap (i+1-gap) is
               else backward gap bound is

theorem eligible (gap bound : Nat) (is : List Nat) (i : Nat)
    (h : i ∈ backward gap bound is) : i ∈ is ∧ i < bound := by
  induction is generalizing bound with
  | nil => simp [backward] at h
  | cons j js ih =>
    rw [backward] at h
    split at h
    · rcases List.mem_cons.mp h with rfl | tail
      · exact ⟨List.mem_cons_self, by assumption⟩
      · obtain ⟨mem, lt⟩ := ih _ tail
        exact ⟨List.mem_cons_of_mem _ mem, by omega⟩
    · obtain ⟨mem, lt⟩ := ih _ h
      exact ⟨List.mem_cons_of_mem _ mem, lt⟩

theorem separation (gap bound : Nat) (is : List Nat) :
    (backward gap bound is).Pairwise (fun i j => j + gap ≤ i) := by
  induction is generalizing bound with
  | nil => simp [backward]
  | cons i is ih =>
    rw [backward]
    split
    · refine List.pairwise_cons.mpr ⟨?_, ih _⟩
      intro j hj
      have := (eligible _ _ _ _ hj).2
      omega
    · exact ih _

theorem overlap (is : List Nat) (bound : Nat) (desc : is.Pairwise (· > ·)) :
    backward 1 bound is = is.filter (· < bound) := by
  induction is generalizing bound with
  | nil => rfl
  | cons i is ih =>
    rw [List.pairwise_cons] at desc
    simp only [backward, List.filter_cons, decide_eq_true_eq]
    split
    · rw [ih _ desc.2, Nat.add_sub_cancel, List.filter_eq_self.mpr (by
        intro j hj
        exact decide_eq_true (desc.1 j hj)), List.filter_eq_self.mpr (by
        intro j hj
        have := desc.1 j hj
        exact decide_eq_true (by omega))]
    · exact ih _ desc.2

def agree (a b c d : Nat) : Result Nat :=
  if a = b ∧ a = c ∧ a = d then .val a else .fail .unsupported

theorem agreement (a b c d x : Nat) :
    agree a b c d = .val x ↔ a = x ∧ b = x ∧ c = x ∧ d = x := by
  unfold agree
  split <;> simp <;> omega

def reverseSearch (xs pat : List Nat) (limit k : Nat) :=
  let answer := fun bound gap => nth (backward gap bound (hits xs pat 0).reverse) k
  let short := limit+1-pat.length
  agree (answer limit 1) (answer limit pat.length)
    (answer short 1) (answer short pat.length)

theorem single_unit (xs pat : List Nat) (limit k : Nat) (h : pat.length = 1) :
    reverseSearch xs pat limit k =
      .val (nth ((hits xs pat 0).reverse.filter (· < limit)) k) := by
  have desc : (hits xs pat 0).reverse.Pairwise (· > ·) :=
    List.pairwise_reverse.mpr (ascending xs pat 0)
  simp [reverseSearch, agree, h, overlap _ _ desc]

def instr (xs pat : List Nat) (p k : Int) : Result Nat :=
  if p = 0 ∨ k ≤ 0 then .fail .runtime
  else if pat = [] then .fail .unsupported
  else if 0 < p then .val (nth (hits xs pat (p-1).toNat) (k-1).toNat)
  else if (xs.length : Int) + p < 0 then .fail .unsupported
  else reverseSearch xs pat (xs.length+p+1 : Int).toNat (k-1).toNat

theorem beyond (xs pat : List Nat) (p k : Int) (hp : (xs.length : Int) < p)
    (hk : 0 < k) (nonempty : pat ≠ []) : instr xs pat p k = .val 0 := by
  have empty : hits xs pat (p.toNat-1) = [] := by
    apply List.eq_nil_iff_forall_not_mem.mpr
    intro i hi
    have h := (matches_at _ _ _ _ nonempty).mp hi
    have := List.length_pos_iff.mpr nonempty
    omega
  simp [instr, show p ≠ 0 by omega, show ¬ k ≤ 0 by omega, nonempty,
    show 0 < p by omega, empty, missing]

-- rfind_before checks the last start whose entire match fits in
-- the clipped search window. Saturation cannot drop a valid start.
theorem clipped_end (i width last size limit : Nat) (fits : size ≤ limit) :
    i + width ≤ min (min (last + width) limit) size ↔
      i ≤ last ∧ i + width ≤ size := by omega

def observe (xs pat : List Nat) (p k : Int) : List (Result Nat) :=
  let value := instr xs pat p k
  [value, ifError value .null, instr xs pat p 1, instr xs pat 1 1, instr xs pat 1 1]

#print axioms matches_at
#print axioms ascending
#print axioms missing
#print axioms found
#print axioms first
#print axioms eligible
#print axioms separation
#print axioms overlap
#print axioms agreement
#print axioms single_unit
#print axioms beyond
#print axioms clipped_end
end TextSearch
