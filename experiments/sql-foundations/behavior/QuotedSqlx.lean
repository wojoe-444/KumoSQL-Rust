import Quoted

/- SQLX quote state after consuming the opening delimiter. Interior
   characters are inert unless they start an interpolation, protect the
   next character with a backslash, or close the quote. -/
namespace QuotedSqlx
open LiteralCodec Quoted

def starts (x : Nat) (rest : Text) : Prop := x = 36 ∧ rest.head? = some 123

inductive Skip (s : Style) : Text → Text → Prop where
  | close (tail : Text) : Skip s (delimiter s ++ tail) tail
  | plain {x : Nat} {xs tail : Text} (normal : x ≠ 92)
      (inside : closes s (x :: xs) = false) (literal : ¬ starts x xs)
      (rest : Skip s xs tail) : Skip s (x :: xs) tail
  | escaped {y : Nat} {ys tail : Text} (literal : ¬ starts y ys)
      (rest : Skip s ys tail) : Skip s (92 :: y :: ys) tail

private theorem last_safe (s : Style) (x : Nat) (xs tail : Text)
    (h : openers (x :: xs) = 0) : ¬ starts x (xs ++ delimiter s ++ tail) := by
  unfold starts
  cases xs with
  | nil =>
    have := quote_cases s
    simp [delimiter]
    split <;> simp <;> omega
  | cons y ys =>
    simp only [openers, List.head?_cons] at h
    simp
    grind

private theorem zero_tail (x : Nat) (xs : Text) (h : openers (x :: xs) = 0) :
    openers xs = 0 := by rw [openers] at h; omega

private theorem skip_digit {s : Style} {rest tail : Text} {n : Nat} (small : n < 16)
    (ok : Skip s rest tail) : Skip s (hexDigit n :: rest) tail := by
  have h : 48 ≤ hexDigit n ∧ hexDigit n ≤ 57 ∨ 97 ≤ hexDigit n ∧ hexDigit n ≤ 102 := by
    unfold hexDigit; split <;> omega
  have := quote_cases s
  have ne : quote s ≠ hexDigit n := by omega
  apply Skip.plain (by omega) _ _ ok
  · rw [closes, delimiter]
    split <;> simp [List.isPrefixOf, ne]
  · unfold starts; omega

private theorem skip_atom {s : Style} (x : Nat) (xs tail : Text)
    (ok : s = .bytes → x < 256)
    (safe : openers (atom s x ++ xs) = 0)
    (next : Skip s (xs ++ delimiter s ++ tail) tail) :
    Skip s ((atom s x ++ xs) ++ delimiter s ++ tail) tail := by
  have inside := not_close s x (xs ++ delimiter s ++ tail)
  have literal := quote_cases s
  unfold atom at *
  split at safe
  · rename_i special
    rw [if_pos special]
    exact .escaped (by unfold starts; omega) next
  · rename_i normal
    rw [if_neg normal] at inside ⊢
    split
    · exact .escaped (by simp [starts]) next
    · split
      · exact .escaped (by simp [starts]) next
      · split
        · exact .escaped (by simp [starts]) next
        · split
          · have bound : x < 256 := by grind
            exact .escaped (by simp [starts])
              (skip_digit (by omega) (skip_digit (by omega) next))
          · simp_all only [↓reduceIte, List.singleton_append]
            exact .plain (by omega) inside (last_safe s x xs tail safe) next

theorem skip_encoded (s : Style) (xs tail : Text) (ok : domain s xs)
    (literal : openers xs = 0) :
    Skip s (encode s xs ++ delimiter s ++ tail) tail := by
  induction xs with
  | nil => exact .close _
  | cons x xs ih =>
    have count := (opener_count s (x :: xs) ok).trans literal
    exact skip_atom x (encode s xs) tail (fun h => ok h x (.head _)) count
      (ih (fun h y hy => ok h y (.tail _ hy)) (zero_tail x xs literal))

theorem skip_raw (s : Style) (xs tail : Text) (ok : rawOk s xs = true)
    (literal : openers xs = 0) : Skip s (xs ++ delimiter s ++ tail) tail := by
  rcases xs with _ | ⟨x, _ | ⟨y,ys⟩⟩
  · exact .close _
  · obtain ⟨edge, pass⟩ := Bool.and_eq_true_iff.mp ok
    simp [clear] at pass
    apply Skip.plain _ _ (last_safe s x [] tail literal) (.close tail)
    · grind
    · exact (stable s x [] (delimiter s ++ tail) edge).trans pass.1
  · obtain ⟨edge, pass⟩ := Bool.and_eq_true_iff.mp ok
    rw [clear, Bool.and_eq_true, Bool.not_eq_true'] at pass
    have tl := boundary_tail _ _ _ edge
    have sub := zero_tail x _ literal
    by_cases back : x = 92
    · subst x
      apply Skip.escaped (last_safe s y ys tail sub)
      apply skip_raw s ys tail
      · exact Bool.and_eq_true_iff.mpr ⟨boundary_tail _ _ _ tl, by simpa using pass.2⟩
      · exact zero_tail _ _ sub
    · refine Skip.plain back ?_ (last_safe s x (y :: ys) tail literal) ?_
      · change closes s (x :: ((y :: ys) ++ delimiter s ++ tail)) = false
        rw [List.append_assoc]
        exact (stable _ _ _ _ edge).trans pass.1
      · apply skip_raw s (y :: ys) tail
        · exact Bool.and_eq_true_iff.mpr ⟨tl, by simpa [back] using pass.2⟩
        · exact sub

theorem printed (s : Style) (raw : Bool) (xs tail : Text) (ok : domain s xs)
    (literal : openers xs = 0) :
    let (_, style, body) := rendered s raw xs
    Skip style (body ++ delimiter style ++ tail) tail := by
  unfold rendered
  by_cases h : (raw && rawOk s xs) = true
  · rw [if_pos h]
    exact skip_raw s xs tail (Bool.and_eq_true_iff.mp h).2 literal
  · rw [if_neg h]
    cases raw
    · exact skip_encoded s xs tail ok literal
    · exact skip_encoded .single xs tail (by simp [domain]) literal

/-- There is only one possible remainder at a closing delimiter. -/
private theorem close_unique {s : Style} {xs tail : Text} (run : Skip s xs tail)
    (atEnd : closes s xs = true) : tail = xs.drop (delimiter s).length := by
  cases run with
  | close => simp
  | plain _ inside => simp [inside] at atEnd
  | escaped =>
    have q := quote_cases s
    have ne : quote s ≠ 92 := by omega
    unfold closes delimiter at atEnd
    split at atEnd <;> simp [List.isPrefixOf, ne] at atEnd

theorem deterministic {s : Style} {xs a b : Text} (one : Skip s xs a)
    (two : Skip s xs b) : a = b := by
  induction one generalizing b with
  | close tail => simpa using (close_unique two (close_here s tail)).symm
  | plain normal inside _ _ ih =>
    generalize eq : _ :: _ = input at two
    cases two with
    | close =>
      rw [eq, close_here] at inside
      contradiction
    | plain =>
      simp only [List.cons.injEq] at eq
      obtain ⟨rfl,rfl⟩ := eq
      exact ih (by assumption)
    | escaped => simp at eq; exact absurd eq.1 normal
  | escaped _ _ ih =>
    generalize eq : 92 :: _ :: _ = input at two
    cases two with
    | close =>
      have h := close_here s b
      rw [← eq] at h
      have q := quote_cases s
      have ne : quote s ≠ 92 := by omega
      unfold closes delimiter at h
      split at h <;> simp [List.isPrefixOf, ne] at h
    | plain => simp at eq; grind
    | escaped =>
      simp only [List.cons.injEq] at eq
      obtain ⟨_,rfl,rfl⟩ := eq
      exact ih (by assumption)

#print axioms deterministic
#print axioms skip_encoded
#print axioms skip_raw
#print axioms printed
end QuotedSqlx
