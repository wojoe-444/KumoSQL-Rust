import LiteralCodec

namespace ScriptString
open LiteralCodec

/-- After the opener, accept only if the first unprotected close
    consumes the rest of the token. Short script strings stop at LF. -/
def inner (s : Style) : Text → Option Text
  | [] => none
  | x :: xs =>
    if closes s (x :: xs) then
      if x :: xs = delimiter s then some [] else none
    else if x = 92 then
      match xs with
      | [] => none
      | y :: ys => (inner s ys).map fun tail => x :: y :: tail
    else if triple s = false ∧ x = 10 then none
    else (inner s xs).map (x :: ·)

theorem matched (s : Style) (xs body : Text) (h : inner s xs = some body) :
    xs = body ++ delimiter s := by
  induction xs using inner.induct s generalizing body with
  | case1 => contradiction
  | case2 x xs hc eq =>
    rw [inner.eq_def] at h
    simp only [if_pos hc,if_pos eq,Option.some.injEq] at h
    exact h ▸ eq
  | case3 x xs hc ne =>
    rw [inner.eq_def] at h
    simp [hc,ne] at h
  | case4 hc => simp [inner,hc] at h
  | case5 y ys hc ih =>
    simp only [inner,if_neg hc,if_true] at h
    obtain ⟨t,ht,rfl⟩ := Option.map_eq_some_iff.mp h
    rw [List.cons_append,List.cons_append,ih _ ht]
  | case6 x xs hc ne lf =>
    rw [inner.eq_def] at h
    simp only [if_neg hc,if_neg ne,if_pos lf] at h
    contradiction
  | case7 x xs hc ne ok ih =>
    rw [inner.eq_def] at h
    simp only [if_neg hc,if_neg ne,if_neg ok] at h
    obtain ⟨t,ht,rfl⟩ := Option.map_eq_some_iff.mp h
    rw [List.cons_append,ih _ ht]

theorem exact_close (s : Style) : inner s (delimiter s) = some [] := by
  cases s <;> decide

theorem trailing (s : Style) (x : Nat) (xs : Text) :
    inner s (delimiter s ++ x :: xs) = none := by
  have h := close_here s (x :: xs)
  have diff : delimiter s ++ x :: xs ≠ delimiter s := by
    intro eq
    have := congrArg List.length eq
    simp at this
  generalize delimiter s ++ x :: xs = input at *
  cases input with
  | nil => rfl
  | cons y ys => rw [inner.eq_def]; simp [h,diff]

theorem protected_quote (s : Style) (xs : Text) :
    inner s (92 :: quote s :: xs) =
    (inner s xs).map (fun tail => 92 :: quote s :: tail) := by
  have h : closes s (92 :: quote s :: xs) = false := by
    cases s <;> rfl
  rw [inner,h]
  simp

def unescape : Text → Option Text
  | [] => some []
  | x :: xs =>
    if x = 92 then
      match xs with
      | [] => none
      | y :: ys => do
        let c ← if y = 63 then some y else short y
        return c :: (← unescape ys)
    else (unescape xs).map (x :: ·)

def value (s : Style) (raw bytes : Bool) (xs : Text) : Option Text := do
  if bytes then none else
    let body ← inner s xs
    if raw then some body else unescape body

theorem complete_token {s : Style} {raw bytes : Bool} {xs result : Text}
    (h : value s raw bytes xs = some result) :
    bytes = false ∧ ∃ body, xs = body ++ delimiter s ∧
      (if raw then some body else unescape body) = some result := by
  cases bytes with
  | true => simp [value] at h
  | false =>
    cases e : inner s xs with
    | none => simp [value,e] at h
    | some body => exact ⟨rfl,body,matched s xs body e,by simpa [value,e] using h⟩

theorem no_close (s : Style) (raw bytes : Bool) (xs : Text)
    (missing : ¬ ∃ body, xs = body ++ delimiter s) :
    value s raw bytes xs = none := by
  cases h : value s raw bytes xs with
  | none => rfl
  | some result =>
    obtain ⟨_,body,eq,_⟩ := complete_token h
    exact False.elim (missing ⟨body,eq⟩)

/-- A spelling using only the escapes understood by the script reader.
    This is a witness for representability, independent of the SQL printer. -/
def spell (s : Style) : Text → Text
  | [] => []
  | x :: xs =>
    if x = 92 ∨ x = quote s then 92 :: x :: spell s xs
    else if x = 10 then 92 :: 110 :: spell s xs
    else x :: spell s xs

theorem spelling_closed (s : Style) (xs : Text) :
    inner s (spell s xs ++ delimiter s) = some (spell s xs) := by
  have escape : ∀ tail, closes s (92 :: tail) = false := by
    intro tail
    cases s <;> rfl
  induction xs with
  | nil => exact exact_close s
  | cons x xs ih =>
    rw [spell]
    split
    · simp [inner,escape,ih]
    rename_i other
    split
    · simp [inner,escape,ih]
    rename_i notLF
    have nc : ∀ tail, closes s (x :: tail) = false := by
      intro tail
      unfold closes delimiter
      split <;> simp [List.isPrefixOf,Ne.symm (not_or.mp other).2]
    rw [List.cons_append,inner.eq_def]
    simp [nc,(not_or.mp other).1,notLF,ih]

theorem unspell (s : Style) (xs : Text) : unescape (spell s xs) = some xs := by
  induction xs with
  | nil => rfl
  | cons x xs ih =>
    rw [spell]
    split
    · rename_i special
      rcases special with rfl|rfl
      · simp [unescape,short,ih]
      · rcases quote_cases s with h|h|h <;> simp [unescape,short,ih,h]
    · rename_i other
      split
      · rename_i h
        simp [unescape,short,ih,h]
      · rw [unescape.eq_def]
        simp [(not_or.mp other).1,ih]

theorem read_spelling (s : Style) (xs : Text) :
    value s false false (spell s xs ++ delimiter s) = some xs := by
  simp [value,spelling_closed,unspell]

#print axioms read_spelling
#print axioms matched
#print axioms complete_token
#print axioms no_close
end ScriptString
