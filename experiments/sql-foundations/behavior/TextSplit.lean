import ConditionalEval

namespace TextSplit
abbrev Units := List Nat
abbrev Fields := Units × List Units

-- Keep the first field explicit. Even an empty input yields a field.
def fields (d : Units) : Nat → Units → Fields
  | 0, xs => (xs, [])
  | _+1, [] => ([], [])
  | fuel+1, x :: xs =>
    if d.isPrefixOf (x :: xs) then
      let rest := fields d fuel ((x :: xs).drop d.length)
      ([], rest.1 :: rest.2)
    else
      let rest := fields d fuel xs
      (x :: rest.1, rest.2)

def join (sep : Units) (fs : Fields) : Units :=
  fs.1 ++ (fs.2.map fun f => sep ++ f).flatten

def replaceAux (d r : Units) : Nat → Units → Units
  | 0, xs => xs
  | _+1, [] => []
  | fuel+1, x :: xs =>
    if d.isPrefixOf (x :: xs) then
      r ++ replaceAux d r fuel ((x :: xs).drop d.length)
    else x :: replaceAux d r fuel xs

theorem rejoin (xs d r : Units) (fuel : Nat) :
    join r (fields d fuel xs) = replaceAux d r fuel xs := by
  induction fuel generalizing xs with
  | zero => simp [join, fields, replaceAux]
  | succ f ih =>
    cases xs with
    | nil => rfl
    | cons x xs =>
      rw [fields, replaceAux]
      split
      · rw [← ih]
        simp [join, List.append_assoc]
      · rw [← ih]
        simp [join]

theorem restore (xs d : Units) (fuel : Nat) : replaceAux d d fuel xs = xs := by
  induction fuel generalizing xs with
  | zero => rfl
  | succ f ih =>
    cases xs with
    | nil => rfl
    | cons x xs =>
      rw [replaceAux]
      split
      · next h =>
        rw [ih]
        have eq := List.prefix_iff_eq_take.mp (List.isPrefixOf_iff_prefix.mp h)
        exact (congrArg (· ++ (x :: xs).drop d.length) eq).trans (List.take_append_drop _ _)
      · rw [ih]

-- Every nonempty match consumes its whole width. A miss consumes
-- one unit, so the input length suffices as a recursion bound.
theorem enough (xs d : Units) (hd : d ≠ []) (fuel : Nat) (h : xs.length ≤ fuel) :
    fields d (fuel+1) xs = fields d fuel xs := by
  induction fuel generalizing xs with
  | zero =>
    have : xs = [] := by simpa using h
    subst xs
    rfl
  | succ f ih =>
    cases xs with
    | nil => rfl
    | cons x xs =>
      have pos := List.length_pos_iff.mpr hd
      simp only [List.length_cons] at h
      conv => lhs; rw [fields]
      conv => rhs; rw [fields]
      split
      · rw [ih _ (by simp only [List.length_drop, List.length_cons]; omega)]
      · rw [ih _ (by omega)]

def split (xs d : Units) : Fields :=
  if d.isEmpty then
    match xs with
    | [] => ([], [])
    | x :: rest => ([x], rest.map (fun y => [y]))
  else fields d xs.length xs

def replace (xs d r : Units) :=
  if d.isEmpty then xs else replaceAux d r xs.length xs

theorem replacement (xs d r : Units) (hd : d ≠ []) :
    join r (split xs d) = replace xs d r := by
  simp [split, replace, hd, rejoin]

theorem round_trip (xs d : Units) : join d (split xs d) = xs := by
  by_cases hd : d = []
  · subst d
    have units (ys : Units) : (ys.map (fun y => [y])).flatten = ys := by
      induction ys with
      | nil => rfl
      | cons x xs ih => rw [List.map_cons, List.flatten_cons, ih]; rfl
    cases xs <;> simp [split, join, Function.comp_def, units]
  · rw [replacement _ _ _ hd]
    simp [replace, restore]

theorem field_count (xs d r : Units) (hd : d ≠ []) :
    (replace xs d r).length + (split xs d).2.length * d.length =
      xs.length + (split xs d).2.length * r.length := by
  have len (p : Units) (fs : List Units) :
      (fs.map (fun f => p ++ f)).flatten.length =
        (fs.map List.length).sum + fs.length * p.length := by
    induction fs with
    | nil => simp
    | cons x xs ih =>
      rw [List.map_cons, List.flatten_cons, List.length_append, ih]
      simp [Nat.add_mul]
      omega
  have orig := congrArg List.length (round_trip xs d)
  rw [← replacement _ _ _ hd]
  unfold join at *
  rw [List.length_append, len] at orig ⊢
  omega

def observe (xs d r : Units) : List Units × Units × Bool × Bool :=
  let fs := split xs d
  (fs.1 :: fs.2, replace xs d r, d.isPrefixOf xs, d.isSuffixOf xs)

theorem starts (xs d : Units) : d.isPrefixOf xs = true ↔ xs.take d.length = d := by
  rw [List.isPrefixOf_iff_prefix, List.prefix_iff_eq_take, eq_comm]

theorem ends (xs d : Units) :
    d.isSuffixOf xs = d.reverse.isPrefixOf xs.reverse := by
  rw [Bool.eq_iff_iff, List.isSuffixOf_iff_suffix, List.isPrefixOf_iff_prefix, List.reverse_prefix]

#print axioms rejoin
#print axioms restore
#print axioms enough
#print axioms round_trip
#print axioms replacement
#print axioms field_count
#print axioms starts
#print axioms ends
end TextSplit
