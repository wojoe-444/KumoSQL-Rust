/- Front end contracts at the scanner, strict parser and formatter boundaries. -/
namespace Front

structure Piece where
  start : Nat
  stop : Nat
  size : Nat
  block : Bool

def covers (endPos : Nat) : Nat → Bool → List Piece → Bool
  | _, _, [] => false
  | cursor, wasSql, p :: ps =>
    p.start == cursor && p.stop == cursor + p.size && (!wasSql || p.block) &&
      if ps.isEmpty then !p.block && p.stop == endPos
      else p.size > 0 && covers endPos p.stop (!p.block) ps

def partition (bytes : Nat) (ps : List Piece) := covers bytes 0 false ps

theorem covers_width (ps : List Piece) (n i : Nat) (prev : Bool)
    (ok : covers n i prev ps = true) :
    i + (ps.map Piece.size).sum = n := by
  induction ps generalizing i prev with
  | nil => contradiction
  | cons p ps ih =>
    simp only [covers, Bool.and_eq_true, beq_iff_eq] at ok
    obtain ⟨⟨⟨_, width⟩, _⟩, tail⟩ := ok
    simp only [List.map_cons, List.sum_cons]
    split at tail
    · rename_i empty
      simp at empty
      subst ps
      simp at tail ⊢
      omega
    · simp only [Bool.and_eq_true] at tail
      have := ih p.stop (!p.block) tail.2
      omega

theorem exact_size {ps : List Piece} {n : Nat} (h : partition n ps = true) :
    (ps.map Piece.size).sum = n := by
  simpa using covers_width ps n 0 false h

/-- When parsing succeeds, each flag classifies one whole statement,
    including nested statements. none records a strict parse failure. -/
def single : Option (List Bool) → Bool
  | some [true] => true
  | _ => false

def allow (chars limit : Nat) (nonblank query : Bool) :=
  nonblank && decide (chars ≤ limit) && query

theorem permit_iff (chars limit : Nat) (nonblank : Bool) (parsed : Option (List Bool)) :
    allow chars limit nonblank (single parsed) = true ↔
      nonblank = true ∧ chars ≤ limit ∧ parsed = some [true] := by
  have one : single parsed = true ↔ parsed = some [true] := by
    unfold single
    split <;> simp_all
  simp [allow, one, and_assoc]

/-- A successful SQLX formatting pass must stabilize when run again.
    Errors are represented by none, and no partial edit is returned. -/
def stabilize {α : Type} [DecidableEq α] (pass : α → Option α) (x : α) : Option α := do
  let y ← pass x
  if y = x then some y else
    let z ← pass y
    if z = y then some y else none

theorem fixed {α : Type} [DecidableEq α] (pass : α → Option α) {x y : α}
    (ok : stabilize pass x = some y) : stabilize pass y = some y := by
  cases hx : pass x with
  | none => simp [stabilize, hx] at ok
  | some a =>
    by_cases he : a = x
    · subst a
      simp [stabilize, hx] at ok
      exact ok ▸ (show stabilize pass x = some x by simp [stabilize, hx])
    · cases ha : pass a with
      | none => simp [stabilize, hx, he, ha] at ok
      | some b =>
        by_cases hb : b = a
        · subst b
          simp [stabilize, hx, he, ha] at ok
          subst y
          simp [stabilize, ha]
        · simp [stabilize, hx, he, ha, hb] at ok

-- Observable text and changed flag of format_with_diagnostics. Whitespace
-- alone is canonicalized to empty without marking the input as changed.
def report {α : Type} [DecidableEq α] (original empty : α) (blank : Bool)
    (result : Option α) : α × Bool :=
  if blank then (empty, false) else
    match result with
    | none => (original, false)
    | some text => (text, decide (text ≠ original))

theorem refusal {α : Type} [DecidableEq α] (original empty : α) :
    report original empty false none = (original, false) := rfl

theorem report_change {α : Type} [DecidableEq α] {original empty : α}
    {blank : Bool} {result : Option α}
    (h : (report original empty blank result).2 = true) :
    blank = false ∧ result = some (report original empty blank result).1 ∧
      (report original empty blank result).1 ≠ original := by
  cases blank <;> cases result <;> simp [report] at *
  exact h

structure Restoration where
  copies : Nat
  matchesFound : Nat
  whole : Bool
  literalTable : Bool

def accepts (rewrite : Bool) (r : Restoration) : Bool :=
  (r.copies == 1 || (rewrite && !r.whole && r.literalTable)) &&
    r.matchesFound == r.copies

theorem restoration_safety (rs : List Restoration) (rewrite : Bool)
    (ok : rs.all (accepts rewrite) = true) (r : Restoration) (member : r ∈ rs) :
    r.matchesFound = r.copies ∧
    (r.copies ≠ 1 → rewrite = true ∧ r.whole = false ∧ r.literalTable = true) := by
  have good := List.all_eq_true.mp ok r member
  simp [accepts] at good
  refine ⟨good.2, fun h => ?_⟩
  exact and_assoc.mp (good.1.resolve_left h)

example : partition 2 [⟨0, 1, 1, true⟩, ⟨0, 2, 2, false⟩] = false := by decide
example : partition 2 [⟨0, 2, 2, true⟩, ⟨2, 2, 0, false⟩] = true := by decide
example : accepts true ⟨2, 2, true, true⟩ = false := by decide
example : accepts true ⟨2, 1, false, true⟩ = false := by decide

#print axioms exact_size
#print axioms permit_iff
#print axioms fixed
#print axioms refusal
#print axioms report_change
#print axioms restoration_safety
end Front
