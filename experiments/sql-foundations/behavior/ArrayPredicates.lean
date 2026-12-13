import SearchPredicates
import ConditionalEval

/- ARRAY_IS_DISTINCT counts grouping keys. ARRAY_INCLUDES instead
   requires a TRUE equality comparison, including for nullable inputs. -/
namespace ArrayPredicates
open OrderedSQL JoinTrial.NullTruth ConditionalEval

def uniqueKeys {α : Type} [DecidableEq α] : List α → List α
  | [] => []
  | x :: xs =>
    let keys := uniqueKeys xs
    if x ∈ keys then keys else x :: keys

variable {α : Type} [DecidableEq α]

theorem same_keys (x : α) (xs : List α) : x ∈ uniqueKeys xs ↔ x ∈ xs := by
  induction xs with
  | nil => simp [uniqueKeys]
  | cons y ys ih =>
    simp only [uniqueKeys]
    split <;> simp_all <;> grind

theorem once (xs : List α) : (uniqueKeys xs).Nodup := by
  induction xs with
  | nil => simp [uniqueKeys]
  | cons x xs ih =>
    simp only [uniqueKeys]
    split <;> simp_all

theorem key_count (xs : List α) :
    (uniqueKeys xs).length ≤ xs.length ∧
    ((uniqueKeys xs).length = xs.length ↔ xs.Nodup) := by
  induction xs with
  | nil => simp [uniqueKeys]
  | cons x xs ih =>
    simp only [uniqueKeys, List.length_cons, List.nodup_cons, same_keys]
    split <;> simp_all <;> omega

def distinct (xs : List Cell) : Bool := (uniqueKeys xs).length == xs.length

def hit (x : Cell) (ys : List Cell) : Bool :=
  x != .null && (ys.filter (· != .null)).any (fun y => holds (SearchPredicates.eq x y))

theorem match_iff (x y : Cell) :
    holds (SearchPredicates.eq x y) = true ↔
      x ≠ .null ∧ y ≠ .null ∧ SearchPredicates.eq x y = .isTrue := by
  have h (v : Truth) : holds v = true ↔ v = .isTrue := by cases v <;> decide
  rw [h]
  cases x <;> cases y <;> simp [SearchPredicates.eq, classify, sql, missing, truth]

theorem hit_iff (x : Cell) (ys : List Cell) :
    hit x ys = true ↔ ∃ y ∈ ys, SearchPredicates.eq x y = .isTrue := by
  simp only [hit, Bool.and_eq_true, bne_iff_ne, List.any_eq_true, List.mem_filter, match_iff]
  constructor
  · rintro ⟨_, y, ⟨hy, _⟩, _, _, eq⟩
    exact ⟨y, hy, eq⟩
  · rintro ⟨y, hy, eq⟩
    have h := (match_iff x y).mp (by rw [eq]; rfl)
    exact ⟨h.1, y, ⟨hy, h.2.1⟩, h⟩

theorem in_filter (x : Cell) (ys : List Cell) :
    hit x ys = holds (SearchPredicates.memberOf x ys) := by
  rw [Bool.eq_iff_iff, hit_iff, SearchPredicates.keep_in]

theorem includes_all (xs ys : List Cell) :
    ys.all (fun y => hit y xs) = true ↔
      ∀ y ∈ ys, ∃ x ∈ xs, SearchPredicates.eq y x = .isTrue := by
  simp [List.all_eq_true, hit_iff]

theorem includes_any (xs ys : List Cell) :
    ys.any (fun y => hit y xs) = true ↔
      ∃ y ∈ ys, ∃ x ∈ xs, SearchPredicates.eq y x = .isTrue := by
  simp [List.any_eq_true, hit_iff]

-- Lambda evaluation can fail. A TRUE before the failure skips the suffix.
def lambda (tests : List (Result Bool)) :=
  searched (tests.map fun test => (test, .val true)) (.val false)

theorem lambda_any (tests : List Truth) :
    lambda (tests.map boolean) = .val (tests.any holds) := by
  induction tests with
  | nil => rfl
  | cons x xs ih =>
    cases x <;> first | rfl | exact ih

theorem lambda_match (pre post : List (Result Bool))
    (h : ∀ x ∈ pre, x = .null ∨ x = .val false) :
    lambda (pre ++ .val true :: post) = .val true ∧
    ∀ e, lambda (pre ++ .fail e :: post) = .fail e := by
  induction pre with
  | nil => exact ⟨rfl, fun _ => rfl⟩
  | cons x xs ih =>
    rw [List.forall_mem_cons] at h
    rcases h.1 with rfl | rfl <;> exact ih h.2

-- A NULL target is NULL for a value probe but a miss for ANY and ALL.
def includes (xs : List Cell) (x : Cell) : Result Bool :=
  if x == .null then .null else .val (hit x xs)

def observe (xs ys : Option (List Cell)) (x : Cell) : List Nat :=
  let single : List (Result Bool) := match xs with
    | none => [.null, .null, .null]
    | some a => [.val (distinct a), includes a x,
        lambda (a.map fun v => boolean (SearchPredicates.eq v x))]
  let pair : List (Result Bool) := match xs, ys with
    | some a, some b => [.val (b.any (fun y => hit y a)), .val (b.all (fun y => hit y a))]
    | _, _ => [.null, .null]
  (single ++ pair).map code

#print axioms same_keys
#print axioms once
#print axioms key_count
#print axioms hit_iff
#print axioms in_filter
#print axioms includes_all
#print axioms includes_any
#print axioms lambda_any
#print axioms lambda_match
end ArrayPredicates
