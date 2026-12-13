/- Masked SQLX byte coordinates. Each edit consumes an unchanged gap, then
   replaces one interpolation. The last literal tail is implicit. -/
namespace SqlxOffsets

structure Edit where
  gap : Nat
  source : Nat
  replacement : Nat
  cut : Nat
  positive : 0 < cut
  fits : cut ≤ replacement

/-- cut = replacement for SqlxSourceMap. For the analysis parser cut is
    the end of the sentinel, before any synthetic trailing keyword. -/
def original : List Edit → Nat → Nat
  | [], i => i
  | e :: es, i =>
    if i < e.gap then i
    else if i < e.gap + e.cut then e.gap
    else if i < e.gap + e.replacement then e.gap + e.source
    else e.gap + e.source + original es (i - (e.gap + e.replacement))

def width (size : Edit → Nat) (es : List Edit) : Nat :=
  (es.map (fun e => e.gap + size e)).sum

theorem origin (es : List Edit) : original es 0 = 0 := by
  cases es with
  | nil => rfl
  | cons e es =>
    have := e.positive
    simp only [original]
    repeat' first | omega | split

theorem monotone (es : List Edit) {i j : Nat} (h : i ≤ j) :
    original es i ≤ original es j := by
  induction es generalizing i j with
  | nil => exact h
  | cons e es ih =>
    have step := ih (Nat.sub_le_sub_right h (e.gap + e.replacement))
    simp only [original]
    repeat' first | omega | split

/-- Exact transport past an arbitrary prefix, including adjacent edits. -/
theorem after (es rest : List Edit) (i : Nat) :
    original (es ++ rest) (width Edit.replacement es + i) =
    width Edit.source es + original rest i := by
  induction es with
  | nil => simp [width]
  | cons e es ih =>
    have := e.fits
    simp only [List.cons_append, original, width, List.map_cons, List.sum_cons,
      Nat.add_assoc] at *
    rw [if_neg (by omega), if_neg (by omega), if_neg (by omega)]
    rw [show e.gap + (e.replacement + ((es.map (fun e => e.gap + e.replacement)).sum + i))
        - (e.gap + e.replacement) = (es.map (fun e => e.gap + e.replacement)).sum + i by omega,
        ih]

theorem tail_exact (es : List Edit) (tail : Nat) :
    original es (width Edit.replacement es + tail) = width Edit.source es + tail := by
  simpa [original] using after es [] tail

theorem span_bounded (es : List Edit) {i j tail : Nat} (ordered : i ≤ j)
    (bound : j ≤ width Edit.replacement es + tail) :
    original es i ≤ original es j ∧ original es j ≤ width Edit.source es + tail := by
  exact ⟨monotone es ordered, by rw [← tail_exact]; exact monotone es bound⟩

theorem gap_exact (es rest : List Edit) (e : Edit) (i : Nat) (h : i < e.gap) :
    original (es ++ e :: rest) (width Edit.replacement es + i) =
      width Edit.source es + i := by
  rw [after, original, if_pos h]

theorem inside (es rest : List Edit) (e : Edit) (k : Nat) (h : k ≤ e.replacement) :
    original (es ++ e :: rest) (width Edit.replacement es + (e.gap + k)) =
      width Edit.source es + (if k < e.cut then e.gap else e.gap + e.source) := by
  rw [after, original]
  have := e.fits
  by_cases endPos : k = e.replacement
  · subst k
    rw [Nat.sub_self, origin]
    repeat' first | omega | split
  · repeat' first | omega | split

/-- The opaque token alone spans the original interpolation. Any
    generated prefix and suffix have zero source width. -/
theorem sentinel (es rest : List Edit) (e : Edit) (start : Nat) (h : start < e.cut) :
    let f := fun k => original (es ++ e :: rest) (width Edit.replacement es + (e.gap + k))
    f 0 = f start ∧ f start = width Edit.source es + e.gap ∧
    f e.cut = width Edit.source es + (e.gap + e.source) ∧ f e.cut = f e.replacement := by
  dsimp only
  have hc := e.fits
  have hp := e.positive
  rw [inside es rest e 0 (by omega), inside es rest e start (by omega),
      inside es rest e e.cut hc, inside es rest e e.replacement (by omega)]
  simp [hp, h, Nat.not_lt.mpr hc]

#print axioms span_bounded
#print axioms sentinel
end SqlxOffsets
