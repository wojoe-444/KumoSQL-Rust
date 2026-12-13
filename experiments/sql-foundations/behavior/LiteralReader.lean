import Quoted

namespace LiteralReader
open LiteralCodec Quoted

/-- Canonical spellings of bytes and quoted identifiers never use raw mode. -/
def allowed (s : Style) (raw : Bool) : Prop :=
  raw = true → s ≠ .bytes ∧ s ≠ .ident

def stringHead (raw : Bool) : Text → Option (Bool × Style × Text)
  | 39 :: rest => if [39,39].isPrefixOf rest then some (raw,.tripleSingle,rest.drop 2)
                   else some (raw,.single,rest)
  | 34 :: rest => if [34,34].isPrefixOf rest then some (raw,.tripleDouble,rest.drop 2)
                   else some (raw,.double,rest)
  | _ => none

/-- Read the prefix and opening delimiter of a standalone printer output.
    Other valid SQL spellings are outside this recognizer. -/
def header : Text → Option (Bool × Style × Text)
  | 96 :: rest => some (false,.ident,rest)
  | 98 :: 39 :: rest => if [39,39].isPrefixOf rest then none else some (false,.bytes,rest)
  | 114 :: rest => stringHead true rest
  | xs => stringHead false xs

def tag (s : Style) (raw : Bool) : Text :=
  if s = .bytes then [98] else if raw then [114] else []

private theorem recognize (s : Style) (raw : Bool) (body : Text) (valid : allowed s raw)
    (short : triple s = false →
      [quote s, quote s].isPrefixOf (body ++ delimiter s) = false) :
    header (tag s raw ++ delimiter s ++ body ++ delimiter s) =
      some (raw, s, body ++ delimiter s) := by
  cases s <;> cases raw <;>
    simp [allowed, tag, delimiter, triple, quote] at valid short ⊢ <;>
    simp [header, stringHead, short, List.isPrefixOf] at *

private theorem short_raw (s : Style) (xs : Text) (ok : rawOk s xs = true)
    (small : triple s = false) :
    [quote s, quote s].isPrefixOf (xs ++ delimiter s) = false := by
  cases xs with
  | nil => simp [delimiter, small, List.isPrefixOf]
  | cons x xs =>
    have h := (Bool.and_eq_true_iff.mp ok).2
    rw [clear.eq_def] at h
    simp [closes, delimiter, small, List.isPrefixOf] at h
    simp [delimiter, small, List.isPrefixOf, h.1]

private theorem short_encoded (s : Style) (xs : Text) (small : triple s = false) :
    [quote s, quote s].isPrefixOf (encode s xs ++ delimiter s) = false := by
  have h := short_start s xs small
  simp [delimiter, small] at h ⊢
  exact h

theorem header_spelling (s : Style) (raw : Bool) (xs : Text) (valid : allowed s raw) :
    let (flag, style, body) := rendered s raw xs
    header (spelling s raw xs) = some (flag,style,body ++ delimiter style) := by
  unfold spelling rendered
  cases raw with
  | false =>
    simp only [Bool.false_and, Bool.false_eq_true, ↓reduceIte]
    exact recognize s false _ valid (short_encoded s xs)
  | true =>
    obtain ⟨nb, ni⟩ := valid rfl
    simp only [Bool.true_and, nb, ↓reduceIte]
    split
    · rename_i ok
      simpa [tag, nb] using recognize s true xs (fun _ => ⟨nb,ni⟩) (short_raw s xs ok)
    · exact recognize .single false _ (by simp [allowed]) (short_encoded .single xs)

/-- Use the length of the actual input as the fuel bound. -/
def read (input : Text) : Option (Text × Text) := do
  let (raw, s, body) ← header input
  if raw then rawScan s input.length body else scan s input.length body

private theorem encoded_size (s : Style) (xs : Text) : xs.length ≤ (encode s xs).length := by
  induction xs with
  | nil => simp
  | cons c cs ih =>
    have pos : 0 < (atom s c).length := by
      have := first_ne s c []
      obtain ⟨x,tl,heq,_⟩ := this
      simp at heq
      simp [heq]
    rw [show encode s (c :: cs) = atom s c ++ encode s cs by rfl, List.length_append,
      List.length_cons]
    omega

private theorem enough (s : Style) (raw : Bool) (xs : Text) :
    xs.length < (spelling s raw xs).length := by
  have h (style : Style) : 0 < (delimiter style).length := by
    unfold delimiter
    split <;> simp
  by_cases safe : (raw && rawOk s xs) = true <;>
    simp only [spelling, rendered, safe, Bool.false_eq_true, ↓reduceIte]
  · simp only [List.length_append]
    have := h s
    omega
  · let style := if raw then Style.single else s
    have enc := encoded_size style xs
    have := h style
    dsimp [style] at enc this
    simp only [List.length_append]
    omega

theorem round_trip (s : Style) (raw : Bool) (xs : Text) (valid : allowed s raw)
    (ok : domain s xs) : read (spelling s raw xs) = some (xs, []) := by
  have bound := enough s raw xs
  by_cases safe : (raw && rawOk s xs) = true <;>
    simp only [read, header_spelling s raw xs valid, rendered, safe, ↓reduceIte,
      Option.bind_eq_bind, Option.bind_some]
  · simpa using scan_raw s xs [] _ (Bool.and_eq_true_iff.mp safe).2 bound
  · have good : domain (if raw then Style.single else s) xs := by
      cases raw <;> simp_all [domain]
    simpa using scan_encode _ xs [] _ good bound

/-- Even when the raw flag or quoting style changes, one standalone
    spelling determines one value. -/
theorem same_value {s t : Style} {r p : Bool} {xs ys : Text}
    (a : allowed s r) (b : allowed t p) (x : domain s xs) (y : domain t ys)
    (equal : spelling s r xs = spelling t p ys) : xs = ys := by
  have decoded := round_trip _ _ _ a x
  rw [equal, round_trip _ _ _ b y] at decoded
  exact congrArg Prod.fst (Option.some.inj decoded).symm

private theorem append_delim (s : Style) (xs : Text) :
    openers (xs ++ delimiter s) = openers xs := by
  induction xs with
  | nil => cases s <;> rfl
  | cons c cs ih =>
    rw [List.cons_append, openers.eq_2, openers.eq_2 c cs, ih]
    cases cs with
    | nil => cases s <;> simp [delimiter, triple, quote]
    | cons => rfl

theorem spelling_openers (s : Style) (raw : Bool) (xs : Text) (ok : domain s xs) :
    openers (spelling s raw xs) = openers xs := by
  have count := printed_openers s raw xs ok
  unfold spelling
  generalize rendered s raw xs = out at count ⊢
  obtain ⟨flag, style, body⟩ := out
  change openers body = openers xs at count
  dsimp only
  rw [append_delim, ← count, List.append_assoc]
  split <;> try split
  all_goals cases style <;> simp [delimiter, triple, quote, openers]

#print axioms spelling_openers
#print axioms same_value
#print axioms header_spelling
#print axioms round_trip
end LiteralReader
