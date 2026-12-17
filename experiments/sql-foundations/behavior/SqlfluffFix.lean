/- Source-preserving SQLFluff fixes in kumosql-rewrite/src/fix.

   Four pieces of `fix_sql` and its rules: `splice` (sorted source edits,
   refused on overlap, applied back to front), the rule loop (a candidate is
   kept only when it differs and parses; a part's codes are reported only
   when the restored part differs; a computed interpolation or a failed
   restoration leaves the part untouched), the multiplicity argument behind
   ST11 (removing an unused LEFT JOIN on a unique key), and the comparison
   flip of ST09 under three-valued logic. Parsing, scope resolution, the
   rules' candidate texts, SQLX masking and restoration are inputs. The
   catalog's ordered schemas and the caller's unique keys are premises: for
   ST11 the model assumes the ON condition equates every column of a key
   that is unique among the non-NULL rows of the joined relation. -/
namespace SqlfluffFix

abbrev Text := List Char

/-! ### Splicing -/

structure Edit where
  start : Nat
  stop : Nat
  text : Text

def replaceRange (x : Text) (e : Edit) : Text := x.take e.start ++ e.text ++ x.drop e.stop

/-- Edits applied in reverse order of position (`edits.into_iter().rev()`). -/
def applyRev (x : Text) (es : List Edit) : Text := es.foldr (fun e acc => replaceRange acc e) x

/-- The source between edits, in order, with each edit's text in its place. -/
def build (x : Text) (c : Nat) : List Edit → Text
  | [] => x.drop c
  | e :: es => (x.drop c).take (e.start - c) ++ e.text ++ build x e.stop es

/-- Sorted, non-overlapping edits within the source, starting at or after `c`. -/
def Chain (n c : Nat) : List Edit → Prop
  | [] => c ≤ n
  | e :: es => c ≤ e.start ∧ e.start ≤ e.stop ∧ Chain n e.stop es

def overlapping : List Edit → Bool
  | e :: f :: es => decide (f.start < e.stop) || overlapping (f :: es)
  | _ => false

/-- `splice` on edits already in source order: nothing for no edits, refusal
    on overlap, else the edited text if it differs. -/
def splice (x : Text) (es : List Edit) : Option Text :=
  if es.isEmpty then none
  else if overlapping es then none
  else let out := applyRev x es; if out != x then some out else none

theorem chain_le {n c : Nat} {es : List Edit} (h : Chain n c es) : c ≤ n := by
  induction es generalizing c with
  | nil => exact h
  | cons e es ih => exact Nat.le_trans h.1 (Nat.le_trans h.2.1 (ih h.2.2))

theorem applyRev_eq (x : Text) (c : Nat) (es : List Edit) (h : Chain x.length c es) :
    applyRev x es = x.take c ++ build x c es := by
  induction es generalizing c with
  | nil => simp [applyRev, build]
  | cons e es ih =>
    obtain ⟨cs, se, rest⟩ := h
    have en := chain_le rest
    have step := ih e.stop rest
    simp only [applyRev, List.foldr_cons] at step ⊢
    rw [step]
    unfold replaceRange build
    have lt : (x.take e.stop).length = e.stop := by simp; omega
    rw [List.take_append_of_le_length (by omega), List.take_take, Nat.min_eq_left se,
      List.drop_append_of_le_length (by omega), List.drop_eq_nil_of_le (by omega), List.nil_append]
    have split : x.take e.start = x.take c ++ (x.drop c).take (e.start - c) := by
      rw [← List.take_add]; congr 1; omega
    rw [split]
    simp only [List.append_assoc]
    cases es <;> simp only [build, List.append_assoc]

/-- Non-overlapping edits keep every source character outside the edited
    ranges, in order: the result is the gaps interleaved with the edits. -/
theorem splice_spec (x : Text) (es : List Edit) (h : Chain x.length 0 es) (ne : es ≠ []) :
    splice x es = if build x 0 es != x then some (build x 0 es) else none := by
  have noOverlap : overlapping es = false := by
    clear ne
    induction es with
    | nil => rfl
    | cons e es ih =>
      cases es with
      | nil => rfl
      | cons f fs =>
        obtain ⟨_, _, ⟨fs', _, rest⟩⟩ := h
        simp only [overlapping, Bool.or_eq_false_iff, decide_eq_false_iff_not, Nat.not_lt]
        exact ⟨fs', ih ⟨Nat.zero_le _, by omega, rest⟩⟩
  unfold splice
  rw [if_neg (by simpa using ne), if_neg (by simp [noOverlap]), applyRev_eq x 0 es h]
  simp

/-- Two overlapping edits are refused, whatever their texts. -/
theorem splice_overlap (x : Text) (e f : Edit) (es : List Edit) (h : f.start < e.stop) :
    splice x (e :: f :: es) = none := by
  simp [splice, overlapping, h]

/-! ### The rule loop and SQLX parts -/

/-- One pass over the selected rules in the fixed order: a candidate replaces
    the text only when it differs and parses. -/
def loop (parses : Text → Bool) (candidate : String → Text → Option Text) :
    Text → List String → Text × List String
  | sql, [] => (sql, [])
  | sql, r :: rs =>
    match candidate r sql with
    | some next =>
      if next != sql && parses next then
        let out := loop parses candidate next rs
        (out.1, r :: out.2)
      else loop parses candidate sql rs
    | none => loop parses candidate sql rs

/-- Every kept rewrite parses and the reported codes keep the rule order. -/
theorem loop_spec (parses : Text → Bool) (candidate : String → Text → Option Text)
    (sql : Text) (rules : List String) (ok : parses sql = true) :
    let out := loop parses candidate sql rules
    parses out.1 = true ∧ out.2.Sublist rules ∧ (out.2 = [] → out.1 = sql) := by
  induction rules generalizing sql with
  | nil => simp [loop, ok]
  | cons r rs ih =>
    simp only [loop]
    cases hc : candidate r sql with
    | none =>
      obtain ⟨p, s, u⟩ := ih sql ok
      exact ⟨p, s.cons r, u⟩
    | some next =>
      simp only
      split
      · rename_i h
        simp only [Bool.and_eq_true, bne_iff_ne, ne_eq] at h
        obtain ⟨p, s, _⟩ := ih next h.2
        exact ⟨p, s.cons₂ r, by simp⟩
      · obtain ⟨p, s, u⟩ := ih sql ok
        exact ⟨p, s.cons r, u⟩

/-- The handling of one SQL part: literal refs only, otherwise untouched; a
    restoration failure also leaves it untouched; codes are reported only
    when the restored part differs. -/
def fixPart (literal : Bool) (parses : Text → Bool) (candidate : String → Text → Option Text)
    (restore : Text → Option Text) (part masked : Text) (rules : List String) :
    Text × List String :=
  if !literal then (part, [])
  else
    let (sql, changed) := loop parses candidate masked rules
    if changed.isEmpty then (part, [])
    else match restore sql with
      | none => (part, [])
      | some r => (r, if r != part then changed else [])

theorem fixPart_spec (literal : Bool) (parses : Text → Bool)
    (candidate : String → Text → Option Text) (restore : Text → Option Text)
    (part masked : Text) (rules : List String) :
    let out := fixPart literal parses candidate restore part masked rules
    (literal = false → out = (part, [])) ∧
    (out.2 ≠ [] → out.1 ≠ part ∧ literal = true ∧
      restore (loop parses candidate masked rules).1 = some out.1) ∧
    out.2.Sublist rules := by
  unfold fixPart
  cases literal with
  | false => simp
  | true =>
    simp only [Bool.not_true, Bool.false_eq_true, if_false]
    have sub := (loop parses candidate masked rules)
    cases hl : loop parses candidate masked rules with
    | mk sql changed =>
      simp only
      have hs : changed.Sublist rules := by
        have := (List.Sublist.refl rules)
        clear this sub
        induction rules generalizing masked changed sql with
        | nil => simp [loop] at hl; exact hl.2 ▸ List.Sublist.slnil
        | cons r rs ih =>
          simp only [loop] at hl
          split at hl
          · split at hl
            · cases hl
              exact (ih _ _ _ rfl).cons₂ r
            · exact (ih _ _ _ hl).cons r
          · exact (ih _ _ _ hl).cons r
      by_cases he : changed.isEmpty = true
      · simp [he]
      · rw [if_neg he]
        cases hr : restore sql with
        | none => simp
        | some r =>
          by_cases d : r = part
          · simp [d]
          · simp only [bne_iff_ne, ne_eq, d, not_false_eq_true, if_true]
            refine ⟨(fun h => by cases h), fun _ => ⟨trivial, trivial, trivial⟩, hs⟩

/-! ### ST11: removing an unused LEFT JOIN -/

def and3 : Option Bool → Option Bool → Option Bool
  | some false, _ => some false
  | _, some false => some false
  | some true, some true => some true
  | _, _ => none

/-- A LEFT JOIN: each left row with its matches, or once with NULLs. -/
def leftJoin {α β : Type} (on : α → β → Bool) (ls : List α) (rs : List β) : List (α × Option β) :=
  ls.flatMap fun l =>
    match rs.filter (on l) with
    | [] => [(l, none)]
    | ms => ms.map fun r => (l, some r)

/-- The key is unique among the non-NULL rows of the joined relation. -/
def UniqueKey {β V : Type} (key : β → Option V) (rs : List β) : Prop :=
  rs.Pairwise fun a b => ∀ v, key a = some v → key b ≠ some v

theorem at_most_one {α β V : Type} (on : α → β → Bool) (key : β → Option V)
    (expr : α → Option V) (rs : List β) (u : UniqueKey key rs)
    (keyed : ∀ l r, on l r = true → key r = expr l ∧ (expr l).isSome) (l : α) :
    (rs.filter (on l)).length ≤ 1 := by
  induction rs with
  | nil => simp
  | cons r rs ih =>
    unfold UniqueKey at u ih
    rw [List.pairwise_cons] at u
    simp only [List.filter_cons]
    split
    · rename_i h
      have none : rs.filter (on l) = [] := by
        apply List.filter_eq_nil_iff.mpr
        intro b mb hb
        obtain ⟨kr, sr⟩ := keyed l r h
        obtain ⟨kb, _⟩ := keyed l b hb
        obtain ⟨v, hv⟩ := Option.isSome_iff_exists.mp sr
        exact u.1 b mb v (kr.trans hv) (kb.trans hv)
      simp [none]
    · exact ih u.2

/-- When the ON condition equates a unique key with an expression of the left
    row, every left row appears exactly once and the projection to the left
    columns is the left input: dropping the join (whose columns nothing else
    reads) preserves order and multiplicity. -/
theorem unused_join {α β V : Type} (on : α → β → Bool) (key : β → Option V)
    (expr : α → Option V) (ls : List α) (rs : List β) (u : UniqueKey key rs)
    (keyed : ∀ l r, on l r = true → key r = expr l ∧ (expr l).isSome) :
    (leftJoin on ls rs).map Prod.fst = ls := by
  induction ls with
  | nil => rfl
  | cons l ls ih =>
    simp only [leftJoin, List.flatMap_cons, List.map_append] at ih ⊢
    rw [ih]
    have one := at_most_one on key expr rs u keyed l
    cases h : rs.filter (on l) with
    | nil => rfl
    | cons m ms =>
      rw [h] at one
      cases ms with
      | nil => rfl
      | cons _ _ => simp at one

/-- Negative control: a duplicated key fans a left row out. -/
example : (leftJoin (fun (l r : Nat) => l == r) [1] [1, 1]).map Prod.fst = [1, 1] := by rfl

/-! ### ST09: flipping a comparison -/

inductive Op where
  | eq | ne | lt | le | gt | ge
  deriving DecidableEq

def Op.flip : Op → Op
  | .eq => .eq | .ne => .ne | .lt => .gt | .le => .ge | .gt => .lt | .ge => .le

def cmp (op : Op) : Option Int → Option Int → Option Bool
  | some a, some b => some (match op with
    | .eq => decide (a = b) | .ne => decide (a ≠ b) | .lt => decide (a < b)
    | .le => decide (a ≤ b) | .gt => decide (b < a) | .ge => decide (b ≤ a))
  | _, _ => none

/-- Writing the earlier source on the left keeps every comparison's
    three-valued result, NULL included. -/
theorem flip_cmp (op : Op) (a b : Option Int) : cmp op a b = cmp op.flip b a := by
  cases a <;> cases b <;> cases op <;> simp [cmp, Op.flip, eq_comm]

#print axioms splice_spec
#print axioms loop_spec
#print axioms fixPart_spec
#print axioms unused_join
#print axioms flip_cmp
end SqlfluffFix
