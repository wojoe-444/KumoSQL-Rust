import Sqlx

/- A positional token can overlap an adjacent fragment at either pair of
   underscores. Reserve the interior in the original bytes. -/
namespace Sentinel
open Sqlx List

/-- ASCII for `sqlx_token_`. Byte 115 is s and 95 is underscore. -/
def stem : Bytes := [115,113,108,120,95,116,111,107,101,110,95]

/-- Structural recursion lets the kernel evaluate the decimal spelling. -/
def decimal (n width : Nat) : Nat → Bytes
  | 0 => []
  | f+1 =>
    let d := UInt8.ofNat (48 + n % 10)
    if n < 10 ∧ width ≤ 1 then [d]
    else d :: decimal (n / 10) (width - 1) f

theorem decimal_eq (n width fuel : Nat) (bound : n + width < fuel) :
    decimal n width fuel = digits n width := by
  induction fuel generalizing n width with
  | zero => omega
  | succ f ih =>
    rw [decimal, digits]
    split
    · rfl
    · rw [ih _ _ (by omega)]

def core (n : Nat) : Bytes := stem ++ (decimal n 3 (n+4)).reverse

theorem core_eq (n : Nat) : core n = stem ++ (digits n 3).reverse := by
  rw [core,decimal_eq _ _ _ (by omega)]

def frame (k : Bytes) : Bytes := [95,95] ++ k ++ [95,95]

def names : Spelling where
  token := core
  unique := by
    intro i j eq
    rw [core_eq,core_eq] at eq
    have same := congrArg List.reverse (List.append_cancel_left (show
      stem ++ (digits i 3).reverse = stem ++ (digits j 3).reverse from eq))
    simpa only [reverse_reverse, value_digits] using congrArg value same

theorem spelling (n : Nat) : frame (core n) = sqlx.token n := by
  rw [frame, core_eq]
  rw [← append_assoc]
  rfl

theorem digit_safe (n width : Nat) (d : UInt8) (hit : d ∈ digits n width) :
    d ≠ 95 ∧ d ≠ 115 := by
  have good : (UInt8.ofNat (48 + n % 10)) ≠ 95 ∧
      (UInt8.ofNat (48 + n % 10)) ≠ 115 := by
    have eq : (UInt8.ofNat (48 + n % 10)).toNat = (48 + n % 10) % 256 := rfl
    constructor <;> intro h <;> rw [h] at eq
    · change 95 = _ at eq
      omega
    · change 115 = _ at eq
      omega
  rw [digits] at hit
  split at hit
  · simp only [List.mem_singleton] at hit
    exact hit.symm ▸ good
  · rcases mem_cons.mp hit with rfl | mem
    · exact good
    · exact digit_safe _ _ _ mem
termination_by n + width
decreasing_by omega

private theorem first_only (n : Nat) :
    ∃ t, core n = 115 :: t ∧ (115 : UInt8) ∉ t := by
  rw [core_eq]
  refine ⟨stem.tail ++ (digits n 3).reverse, rfl, ?_⟩
  intro mem
  rcases mem_append.mp mem with bad | hit
  · exact (by decide : (115 : UInt8) ∉ stem.tail) bad
  · exact (digit_safe n 3 _ (mem_reverse.mp hit)).2 rfl

private theorem last_digit (n : Nat) : ∃ t d, core n = t ++ [d] ∧ d ≠ 95 := by
  have nonempty : digits n 3 ≠ [] := by rw [digits]; split <;> simp
  cases h : digits n 3 with
  | nil => contradiction
  | cons d ds =>
    refine ⟨stem ++ ds.reverse, d, by simp [core_eq, h], ?_⟩
    exact (digit_safe n 3 _ (by rw [h]; simp)).1

private theorem strip (n : Nat) (l : Bytes) (hit : core n <:+: l ++ [95]) :
    core n <:+: l := by
  obtain ⟨a,b,eq⟩ := hit
  rcases eq_nil_or_concat b with rfl | ⟨u,c,rfl⟩
  · obtain ⟨t,d,h,ne⟩ := last_digit n
    rw [append_nil, h, ← append_assoc] at eq
    have hrev := congrArg List.reverse eq
    simp at hrev
    exact False.elim (ne hrev.1)
  · rw [concat_eq_append, ← append_assoc] at eq
    have hrev := congrArg List.reverse eq
    simp at hrev
    exact ⟨a,u,reverse_inj.mp (by simpa using hrev.2)⟩

private theorem no_marker {t u v w : Bytes} (safe : (115 : UInt8) ∉ t)
    (eq : t ++ u = v ++ 115 :: w) : ∃ x, v = t ++ x ∧ u = x ++ 115 :: w := by
  rcases append_eq_append_iff.mp eq with good | ⟨x,ht,h⟩
  · exact good
  · cases x with
    | nil => exact ⟨[], by simpa using ht.symm, by simpa using h.symm⟩
    | cons c cs =>
      simp at h
      exact False.elim (safe (by simp [ht, h.1]))

private theorem align_digits {xs ys a b : Bytes}
    (x : (95 : UInt8) ∉ xs) (y : (95 : UInt8) ∉ ys)
    (eq : xs ++ 95 :: a = ys ++ 95 :: b) : xs = ys ∧ a = b := by
  rcases append_eq_append_iff.mp eq with ⟨t,h,e⟩ | ⟨t,h,e⟩
  · cases t with
    | nil => simp_all
    | cons c cs => simp at e; exact False.elim (y (by simp [h, e.1]))
  · cases t with
    | nil => simp_all
    | cons c cs => simp at e; exact False.elim (x (by simp [h, e.1]))

private theorem align {i j : Nat} {a b : Bytes}
    (eq : core i ++ 95 :: a = core j ++ 95 :: b) : i = j ∧ a = b := by
  simp only [core_eq, append_assoc, append_cancel_left_eq] at eq
  have clean (n : Nat) : (95 : UInt8) ∉ (digits n 3).reverse :=
    fun h => (digit_safe n 3 _ (mem_reverse.mp h)).1 rfl
  obtain ⟨h,rest⟩ := align_digits (clean i) (clean j) eq
  refine ⟨names.unique ?_, rest⟩
  change core i = core j
  rw [core_eq, core_eq, h]

/-- A match of the interior followed by an underscore either starts
    inside literal text or coincides with the inserted ordinal. -/
theorem locate {i j : Nat} {a b l r : Bytes}
    (eq : a ++ (core i ++ 95 :: b) = l ++ (frame (core j) ++ r)) :
    core i <:+: l ∨
      (i = j ∧ a = l ++ [95,95] ∧ b = 95 :: r) ∨
      ∃ t, a = l ++ frame (core j) ++ t ∧ t ++ (core i ++ 95 :: b) = r := by
  have e : a ++ (core i ++ 95 :: b) = (l ++ [95,95]) ++ (core j ++ 95 :: 95 :: r) := by
    simpa [frame, append_assoc] using eq
  rcases append_eq_append_iff.mp e with ⟨t,pre,post⟩ | ⟨t,pre,post⟩
  · cases t with
    | nil =>
      simp only [append_nil] at pre
      obtain ⟨h,hb⟩ := align post
      exact .inr (.inl ⟨h,pre.symm,hb⟩)
    | cons c t =>
      obtain ⟨xs,hi,free⟩ := first_only i
      obtain ⟨ys,hj,_⟩ := first_only j
      rw [hi, hj, cons_append, cons_append, cons_append] at post
      obtain ⟨_,rest⟩ := List.cons.inj post
      obtain ⟨u,tail,_⟩ := no_marker free rest
      have hit : core i <:+: l ++ [95,95] := by
        rw [pre, hi, tail]
        exact ⟨a,u, by simp [append_assoc, (List.cons.inj post).1]⟩
      exact .inl (strip i l (strip i (l ++ [95]) (by simpa using hit)))
  · cases t with
    | nil =>
      simp only [append_nil] at pre
      obtain ⟨h,hb⟩ := align post.symm
      exact .inr (.inl ⟨h,pre,hb⟩)
    | cons c t =>
      obtain ⟨xs,hi,_⟩ := first_only i
      obtain ⟨ys,hj,free⟩ := first_only j
      rw [hi, hj, cons_append, cons_append, cons_append] at post
      obtain ⟨head,rest⟩ := List.cons.inj post
      have clean : (115 : UInt8) ∉ ys ++ [95,95] := by simp [free]
      obtain ⟨u,tail,h⟩ := no_marker (u := r) (v := t) (w := xs ++ 95 :: b) clean
        (by simpa using rest)
      right; right
      refine ⟨u, ?_, by simpa [hi] using h.symm⟩
      simp [pre, tail, frame, hj, head]

#print axioms spelling
#print axioms locate
end Sentinel
