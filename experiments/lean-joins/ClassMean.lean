/-!
# Exact AVG under positive fanout (#182, lane A)

One fixed finite group is a list of (FD class, effective fanout) occurrences.
The payload depends only on the class, including whether it is NULL. A LEFT
join would supply max(1, number of matches) as the effective fanout. We take
these counts as input; we do not verify SQL lowering, rounding or overflow.
Arithmetic is exact, with unbounded integer payloads and no integer division.
-/

namespace JoinTrial.ClassMean

variable {Key : Type}

def original (rows : List (Key × Nat)) : List Key := rows.map Prod.fst

def expanded (rows : List (Key × Nat)) : List Key :=
  rows.flatMap fun row => List.replicate row.2 row.1

def Positive (rows : List (Key × Nat)) : Prop := ∀ row ∈ rows, 0 < row.2

def total (score : Key → Int) : List Key → Int
  | [] => 0
  | key :: rest => score key + total score rest

def numerator (value : Key → Option Int) := total fun key => (value key).getD 0

def denominator (value : Key → Option Int) :=
  total fun key => if (value key).isSome then 1 else 0

/-- Zero non-NULL count means NULL, not the number zero. Otherwise compare
the exact fractions by cross multiplication. -/
def SameAvg (value : Key → Option Int) (before after : List Key) : Prop :=
  (denominator value before = 0 ↔ denominator value after = 0) ∧
  numerator value before * denominator value after =
    numerator value after * denominator value before

def Invariant (rows : List (Key × Nat)) : Prop :=
  ∀ value : Key → Option Int, SameAvg value (original rows) (expanded rows)

theorem empty : Invariant ([] : List (Key × Nat)) := by
  intro value
  exact ⟨Iff.rfl, rfl⟩

theorem allNull (before after : List Key) : SameAvg (fun _ => none) before after := by
  have zero (bag : List Key) : denominator (fun _ => none) bag = 0 := by
    induction bag with
    | nil => rfl
    | cons key rest ih => exact (Int.zero_add _).trans ih
  simp [SameAvg, zero]

variable [DecidableEq Key]

/-- The multiplicity after expansion is the sum of fanouts in the class. -/
theorem expanded_count (rows : List (Key × Nat)) (key : Key) :
    (expanded rows).count key =
      (rows.map fun row => if row.1 = key then row.2 else 0).sum := by
  simp [expanded, List.count_flatMap, Function.comp_def, List.count_replicate]

/-- W(a)/N(a) = W(b)/N(b), only for classes present in this group. -/
def EqualMeans (rows : List (Key × Nat)) : Prop :=
  ∀ first ∈ original rows, ∀ second ∈ original rows,
    (original rows).count first * (expanded rows).count second =
    (expanded rows).count first * (original rows).count second

private theorem cancelScale {left right otherLeft otherRight scale factor : Int}
    (nonzero : scale ≠ 0) (one : left * scale = right * factor)
    (two : otherLeft * scale = otherRight * factor) :
    left * otherRight = right * otherLeft := by
  apply Int.eq_of_mul_eq_mul_right nonzero
  calc
    _ = left * scale * otherRight := by ac_rfl
    _ = right * factor * otherRight := by rw [one]
    _ = right * (otherRight * factor) := by ac_rfl
    _ = _ := by rw [← two, Int.mul_assoc]

def indicator (target key : Key) : Option Int := some (if key = target then 1 else 0)

private theorem indicator_sum (target : Key) (bag : List Key) :
    numerator (indicator target) bag = ↑(bag.count target) := by
  induction bag with
  | nil => rfl
  | cons key rest ih =>
    change (indicator target key).getD 0 + numerator (indicator target) rest = _
    rw [ih, List.count_cons]
    by_cases same : key = target <;> simp [indicator, same, Int.add_comm]

private theorem indicator_count (target : Key) (bag : List Key) :
    denominator (indicator target) bag = ↑bag.length := by
  induction bag with
  | nil => rfl
  | cons key rest ih =>
    change 1 + denominator (indicator target) rest = _
    rw [ih, List.length_cons, Int.natCast_add, Int.add_comm]
    rfl

omit [DecidableEq Key] in
private theorem expanded_mem {rows : List (Key × Nat)} (pos : Positive rows) (key : Key) :
    key ∈ expanded rows ↔ key ∈ original rows := by
  simp only [expanded, List.mem_flatMap, List.mem_replicate, original, List.mem_map]
  constructor
  · rintro ⟨row, mem, _, eq⟩
    exact ⟨row, mem, eq.symm⟩
  · rintro ⟨row, mem, eq⟩
    exact ⟨row, mem, Nat.ne_of_gt (pos row mem), eq.symm⟩

theorem necessary {rows : List (Key × Nat)} (pos : Positive rows) (inv : Invariant rows) :
    EqualMeans rows := by
  have ratio (key : Key) := (inv (indicator key)).2
  simp only [indicator_sum, indicator_count] at ratio
  intro first present second _
  have nonzero := List.length_pos_of_mem ((expanded_mem pos first).mpr present)
  apply Int.ofNat_inj.mp
  rw [Int.natCast_mul, Int.natCast_mul]
  exact cancelScale (by omega) (ratio first) (ratio second)

private def copies (bag : List Key) : Nat → List Key
  | 0 => []
  | count + 1 => bag ++ copies bag count

private theorem count_copies (bag : List Key) (count : Nat) (key : Key) :
    (copies bag count).count key = bag.count key * count := by
  induction count with
  | zero => simp [copies]
  | succ count ih => simp [copies, List.count_append, ih, Nat.mul_succ, Nat.add_comm]

omit [DecidableEq Key] in
private theorem total_copies (score : Key → Int) (bag : List Key) (count : Nat) :
    total score (copies bag count) = total score bag * count := by
  have append (left right : List Key) :
      total score (left ++ right) = total score left + total score right := by
    induction left with
    | nil => simp [total]
    | cons key rest ih => simp [total, ih, Int.add_assoc]
  induction count with
  | zero => simp [copies, total]
  | succ count ih => simp [copies, append, ih, Int.mul_add, Int.add_comm]

omit [DecidableEq Key] in
private theorem total_perm (score : Key → Int) {left right : List Key}
    (perm : left.Perm right) : total score left = total score right := by
  induction perm with
  | nil => rfl
  | cons key _ ih => simp [total, ih]
  | swap => simp only [total]; ac_rfl
  | trans _ _ first second => exact first.trans second

/-- Use the first class as a reference. W(first) copies of the original bag
are a permutation of N(first) copies of the expanded bag, so the payload sum
and non-NULL count scale together, even for a non-integral mean fanout. -/
theorem sufficient {rows : List (Key × Nat)} (pos : Positive rows) (means : EqualMeans rows) :
    Invariant rows := by
  cases rows with
  | nil => exact empty
  | cons row rest =>
    let rows := row :: rest
    have here : row.1 ∈ original rows := List.mem_cons_self
    have beforePos := List.count_pos_iff.mpr here
    have support := expanded_mem (rows := rows) pos
    have afterPos := List.count_pos_iff.mpr ((support row.1).mpr here)
    have perm : (copies (original rows) ((expanded rows).count row.1)).Perm
        (copies (expanded rows) ((original rows).count row.1)) := by
      apply List.perm_iff_count.mpr
      intro key
      rw [count_copies, count_copies]
      by_cases mem : key ∈ original rows
      · exact means key mem row.1 here
      · have absent := mt (support key).mp mem
        simp [List.count_eq_zero_of_not_mem mem, List.count_eq_zero_of_not_mem absent]
    have ratio (score : Key → Int) := total_perm score perm
    simp only [total_copies] at ratio
    intro value
    have sums := ratio (fun key => (value key).getD 0)
    have counts := ratio (fun key => if (value key).isSome then 1 else 0)
    have nonzero : (↑((expanded rows).count row.1) : Int) ≠ 0 := by omega
    have originalNonzero : (↑((original rows).count row.1) : Int) ≠ 0 := by omega
    refine ⟨?_, cancelScale nonzero sums counts⟩
    unfold denominator
    simpa only [Int.mul_eq_zero, nonzero, originalNonzero, or_false] using
      iff_of_eq (congrArg (· = 0) counts)

/-- For each fixed group, quantify over all FD-respecting nullable payloads.
No assumption about the order, number of classes or size of any class. -/
theorem invariant_iff {rows : List (Key × Nat)} (pos : Positive rows) :
    Invariant rows ↔ EqualMeans rows := ⟨necessary pos, sufficient pos⟩

def Uniform (rows : List (Key × Nat)) : Prop := ∃ copies : Nat, ∀ row ∈ rows, row.2 = copies

theorem uniform_implies_equalMeans {rows : List (Key × Nat)} (uniform : Uniform rows) :
    EqualMeans rows := by
  obtain ⟨factor, same⟩ := uniform
  have ratio (key : Key) : (expanded rows).count key = (original rows).count key * factor := by
    induction rows with
    | nil => simp [expanded, original]
    | cons row rest ih =>
      have tail := ih (fun other mem => same other (List.mem_cons_of_mem _ mem))
      change (List.replicate row.2 row.1 ++ expanded rest).count key =
        (row.1 :: original rest).count key * factor
      rw [List.count_append, tail, List.count_replicate, List.count_cons,
        same row List.mem_cons_self, Nat.add_mul]
      split <;> simp [Nat.add_comm]
  intro first _ second _
  rw [ratio first, ratio second]
  ac_rfl

/-- A, B, A with fanouts 1, 2, 3 gives means 4/2 and 2/1. -/
def balanced := [(false, 1), (true, 2), (false, 3)]

theorem strict_separation : Positive balanced ∧ Invariant balanced ∧ ¬ Uniform balanced := by
  have pos : Positive balanced := by simp [Positive, balanced]
  refine ⟨pos, sufficient pos ?_, ?_⟩
  · intro first _ second _
    cases first <;> cases second <;> rfl
  · rintro ⟨factor, same⟩
    have one : 1 = factor := same (false, 1) (by simp [balanced])
    have two : 2 = factor := same (true, 2) (by simp [balanced])
    omega

/-- Changing only the final fanout to 2 breaks the class balance. The
indicator of B has exact AVG 1/3 before expansion but 2/5 afterwards. -/
def unbalanced := [(false, 1), (true, 2), (false, 2)]

theorem failing_witness : Positive unbalanced ∧
    ¬ SameAvg (indicator true) (original unbalanced) (expanded unbalanced) ∧
    ¬ EqualMeans unbalanced := by
  have pos : Positive unbalanced := by simp [Positive, unbalanced]
  have fails : ¬ SameAvg (indicator true) (original unbalanced) (expanded unbalanced) := by
    intro equal
    exact absurd (show (1 : Int) * 5 = 2 * 3 from equal.2) (by decide)
  exact ⟨pos, fails, fun means => fails (sufficient pos means (indicator true))⟩

example : numerator (fun key : Bool => if key then some 7 else none) [false, true, false] = 7 ∧
    denominator (fun key : Bool => if key then some 7 else none) [false, true, false] = 1 := by
  decide

end JoinTrial.ClassMean
