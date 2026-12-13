import ConditionalEval

/- One list element per Unicode scalar for STRING, per octet for BYTES.
   Positions are INT64 values after argument evaluation. -/
namespace TextSlice
open ConditionalEval
variable {α : Type}

def start (n : Nat) (p : Int) : Nat :=
  if p > 0 then min (p-1).toNat n else if p = 0 then 0 else (n+p).toNat

theorem start_bound (n : Nat) (p : Int) : start n p ≤ n := by
  unfold start
  split <;> first | omega | split <;> omega

theorem negative (n k : Nat) (hk : 0 < k) : start n (-(k : Int)) = n-k := by
  unfold start
  split <;> first | omega | split <;> omega

theorem positive (n k : Nat) : start n ((k : Int)+1) = min k n := by
  simp [start, show 0 < (k : Int)+1 by omega]

-- The evaluator saturates start + length before clamping to the text.
theorem end_bound (n a k : Nat) (fits : n < 2^63) (ha : a ≤ n) :
    min (min (a+k) (2^63-1)) n - a = min k (n-a) := by omega

def cut (xs : List α) (p : Int) (k : Nat) := (xs.drop (start xs.length p)).take k

theorem cut_length (xs : List α) (p : Int) (k : Nat) :
    (cut xs p k).length = min k (xs.length - start xs.length p) := by
  simp [cut]

theorem cut_index (xs : List α) (p : Int) (k i : Nat) :
    (cut xs p k)[i]? =
      if i < k then xs[start xs.length p + i]? else none := by
  simp [cut, List.getElem?_take, List.getElem?_drop]

theorem zero_one (xs : List α) (k : Nat) :
    cut xs 0 k = xs.take k ∧ cut xs 1 k = xs.take k := by
  simp [cut, start]

theorem suffix (xs : List α) (k : Nat) (h : 0 < k) :
    cut xs (-(k : Int)) k = (xs.reverse.take k).reverse := by
  rw [cut, negative _ _ h, List.take_reverse, List.reverse_reverse,
      List.take_of_length_le (by simp; omega)]

theorem partition (xs : List α) (k : Nat) :
    xs.take k ++ xs.drop (xs.length - (xs.length-k)) = xs := by
  by_cases h : k ≤ xs.length
  · rw [show xs.length - (xs.length-k) = k by omega, List.take_append_drop]
  · simp [List.take_of_length_le (by omega : xs.length ≤ k), Nat.sub_eq_zero_of_le (by omega : xs.length ≤ k)]

def slice (xs : List α) (p k : Int) : Result (List α) :=
  if k < 0 then .fail .runtime else .val (cut xs p k.toNat)

def side (xs : List α) (k : Int) (left : Bool) : Result (List α) :=
  if k < 0 then .fail .runtime
  else .val (if left then xs.take k.toNat else xs.drop (xs.length-k.toNat))

theorem left_slice (xs : List α) (k : Int) : side xs k true = slice xs 1 k := by
  simp [side, slice, (zero_one xs k.toNat).2]

theorem right_reverse (xs : List α) (k : Nat) :
    side xs k false = .val (xs.reverse.take k).reverse := by
  simp [side, List.take_reverse]

def observe (xs : Option (List Nat)) (p k : Option Int) : List (Result (List Nat)) :=
  let sub := match xs, p, k with
    | some x, some i, some n => slice x i n
    | _, _, _ => .null
  let rest := match xs, p with
    | some x, some i => Result.val (x.drop (start x.length i))
    | _, _ => .null
  let edge := fun left => match xs, k with
    | some x, some n => side x n left
    | _, _ => .null
  [sub, sub, ifError sub .null, rest, edge true, edge false]

#print axioms start_bound
#print axioms negative
#print axioms positive
#print axioms end_bound
#print axioms cut_length
#print axioms cut_index
#print axioms zero_one
#print axioms suffix
#print axioms partition
#print axioms left_slice
#print axioms right_reverse
end TextSlice
