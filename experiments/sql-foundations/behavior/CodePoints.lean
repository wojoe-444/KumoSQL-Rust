import ConditionalEval

namespace CodePoints
open ConditionalEval
abbrev Points := List Int

def valid (bytes : Bool) (n : Int) : Bool :=
  if bytes then 0 ≤ n && n < 256
  else 0 < n && (n < 0xd800 || 0xdfff < n) && n ≤ 0x10ffff

-- For STRING, zero is deliberately unsupported. For BYTES it is valid.
def issue (bytes : Bool) (n : Int) : Failure :=
  if !bytes && n == 0 then .unsupported else .runtime

def convert (bytes : Bool) : Points → Result Points
  | [] => .val []
  | n :: ns =>
    if valid bytes n then
      match convert bytes ns with
      | .val ys => .val (n :: ys)
      | .null => .null
      | .fail e => .fail e
    else .fail (issue bytes n)

theorem success (b : Bool) (xs ys : Points) :
    convert b xs = .val ys ↔ xs = ys ∧ ∀ x ∈ xs, valid b x = true := by
  induction xs generalizing ys with
  | nil => simp [convert]
  | cons n ns ih =>
    rw [convert, List.forall_mem_cons]
    cases h : valid b n with
    | false => simp
    | true =>
      cases eq : convert b ns with
      | val zs =>
        obtain ⟨rfl, ok⟩ := (ih zs).mp eq
        simp
        exact fun _ => ok
      | null | fail =>
        have bad : ¬ ∀ x ∈ ns, valid b x = true := by
          intro ok
          have := (ih ns).mpr ⟨rfl, ok⟩
          simp_all
        simp [bad]

theorem first_error (b : Bool) (pre post : Points) (n : Int)
    (ok : ∀ x ∈ pre, valid b x = true) (bad : valid b n = false) :
    convert b (pre ++ n :: post) = .fail (issue b n) := by
  induction pre with
  | nil => simp [convert, bad]
  | cons x xs ih =>
    rw [List.forall_mem_cons] at ok
    simp [convert, ok.1, ih ok.2]

theorem never_null (b : Bool) (xs : Points) : convert b xs ≠ .null := by
  induction xs with
  | nil => simp [convert]
  | cons x xs ih =>
    rw [convert]
    cases h : convert b xs <;> simp_all <;> split <;> simp

def fromArray (b : Bool) : Option (List (Option Int)) → Result Points
  | none => .null
  | some xs => if xs.any Option.isNone then .null else convert b (xs.filterMap id)

theorem null_first (b : Bool) (xs : List (Option Int)) :
    fromArray b (some xs) = .null ↔ none ∈ xs := by
  simp [fromArray, List.any_eq_true, never_null]

theorem round_trip (b : Bool) (xs : Points) :
    fromArray b (some (xs.map some)) = .val xs ↔ ∀ x ∈ xs, valid b x = true := by
  simp [fromArray, List.any_eq_true, List.filterMap_map, Function.comp_def, success]

def firstCode (xs : Points) := xs.head?.getD 0

def ascii (xs : Points) : Result Int :=
  if 127 < firstCode xs then .fail .runtime else .val (firstCode xs)

theorem ascii_success (xs : Points) :
    ascii xs = .val (firstCode xs) ↔ firstCode xs ≤ 127 := by
  simp [ascii]

def chr (n : Int) := convert false [n]

theorem chr_unicode (n : Int) (xs : Points) (h : chr n = .val xs) :
    firstCode xs = n ∧ valid false n = true := by
  obtain ⟨rfl, ok⟩ := (success false [n] xs).mp h
  exact ⟨rfl, ok _ (by simp)⟩

theorem chr_valid (n : Int) :
    chr n = .val [n] ↔ (0 < n ∧ n < 55296) ∨ (57344 ≤ n ∧ n ≤ 1114111) := by
  simp [chr, success, valid]
  omega

def observe (xs : Option (List (Option Int))) : List (Result Points) :=
  let s := fromArray false xs
  let b := fromArray true xs
  [s, ifError s .null, b, ifError b .null]

def single (n : Int) : List (Result Points) :=
  [chr n, ifError (chr n) .null]

#print axioms success
#print axioms first_error
#print axioms never_null
#print axioms null_first
#print axioms round_trip
#print axioms ascii_success
#print axioms chr_unicode
#print axioms chr_valid
end CodePoints
