import JsGroup

namespace SqlxScan
abbrev Bytes := List Nat
abbrev Groups := List JsGroup.Pieces

inductive Mode where
  | code
  | hash
  | quoted (q : Nat) (triple : Bool)
  deriving DecidableEq

inductive Tag where
  | plain | comment | interpolation | malformed
  deriving DecidableEq

structure Step where
  tag : Tag
  extra : Nat
  mode : Mode

structure Chunk where
  tag : Tag
  data : Bytes

def newline (c : Nat) := c == 10 || c == 13

def lineWidth : Bytes → Nat
  | [] => 0
  | c :: cs => if newline c then 0 else lineWidth cs + 1

def blockWidth : Bytes → Nat
  | [] => 0
  | c :: cs =>
    if c = 42 ∧ cs.head? = some 47 then 2 else blockWidth cs + 1

def begins (c : Nat) (cs : Bytes) := c == 36 && cs.head? == some 123

/-- Additional bytes consumed by a single scanner step. Interpolation
    groups come from the JS lexer in encounter order. A malformed group
    stops comment discovery, so the rest stays untouched. -/
def step (groups : Groups) (mode : Mode) (c : Nat) (cs : Bytes) : Step :=
  if begins c cs then
    match groups.head?.bind (JsGroup.endPos 0) with
    | some n => ⟨.interpolation, n, mode⟩
    | none => ⟨.malformed, cs.length, mode⟩
  else match mode with
  | .hash => ⟨.plain,0,if newline c then .code else .hash⟩
  | .quoted q t =>
    if c = 92 ∧ !cs.isEmpty ∧ ![36,123].isPrefixOf cs then ⟨.plain,1,mode⟩
    else if c = q ∧ (!t || [q,q].isPrefixOf cs) then ⟨.plain,if t then 2 else 0,.code⟩
    else ⟨.plain,0,mode⟩
  | .code =>
    if c = 35 then ⟨.plain,0,.hash⟩
    else if c = 45 ∧ cs.head? = some 45 then ⟨.comment,1 + lineWidth cs.tail,.code⟩
    else if c = 47 ∧ cs.head? = some 42 then ⟨.comment,1 + blockWidth cs.tail,.code⟩
    else if c = 39 ∨ c = 34 ∨ c = 96 then
      let t := c != 96 && [c,c].isPrefixOf cs
      ⟨.plain,if t then 2 else 0,.quoted c t⟩
    else ⟨.plain,0,.code⟩

def walk : Nat → Mode → Groups → Bytes → List Chunk
  | _, _, _, [] => []
  | 0, _, _, c :: cs => [⟨.malformed, c :: cs⟩]
  | fuel+1, mode, groups, c :: cs =>
    let s := step groups mode c cs
    let remaining := if s.tag = .interpolation then groups.tail else groups
    ⟨s.tag,c :: cs.take s.extra⟩ :: walk fuel s.mode remaining (cs.drop s.extra)

def scan (groups : Groups) (xs : Bytes) := walk xs.length .code groups xs

theorem lossless (fuel : Nat) (m : Mode) (g : Groups) (xs : Bytes) :
    (walk fuel m g xs).flatMap Chunk.data = xs := by
  induction fuel generalizing m g xs with
  | zero => cases xs <;> simp [walk]
  | succ n ih => cases xs <;> simp [walk, ih]

theorem nonempty (fuel : Nat) (m : Mode) (g : Groups) (xs : Bytes) :
    ∀ p ∈ walk fuel m g xs, p.data ≠ [] := by
  induction fuel generalizing m g xs with
  | zero => cases xs <;> simp [walk]
  | succ n ih =>
    cases xs with
    | nil => simp [walk]
    | cons c cs =>
      rw [walk]
      intro p h
      rcases List.mem_cons.mp h with rfl | tail
      · simp
      · exact ih _ _ _ _ tail

theorem comment_iff (m : Mode) (g : Groups) (c : Nat) (cs : Bytes) :
    (step g m c cs).tag = .comment ↔ m = .code ∧
      ((c = 45 ∧ cs.head? = some 45) ∨ (c = 47 ∧ cs.head? = some 42)) := by
  cases m <;> unfold step begins <;> split
  all_goals repeat' first | split | (simp_all <;> grind)

theorem interpolation (m : Mode) (body tail : JsGroup.Pieces) (closing : Nat)
    (ok : JsGroup.Balanced (body.map Prod.fst)) (gs : Groups) (cs : Bytes) :
    let group := (JsGroup.Token.beginGroup .brace,1) :: (body ++ (.finish .brace,closing) :: tail)
    step (group :: gs) m 36 (123 :: cs) =
      ⟨.interpolation, 1 + (body.map Prod.snd).sum + closing, m⟩ := by
  simp [step, begins, JsGroup.exact_end _ _ _ _ _ ok]

theorem protected_opener (q : Nat) (ne : q ≠ 92) (t : Bool) (gs : Groups) (cs : Bytes) :
    step gs (.quoted q t) 92 (36 :: 123 :: cs) =
      ⟨.plain,0,.quoted q t⟩ := by
  simp [step, begins, List.isPrefixOf, Ne.symm ne]

theorem line_spec (xs : Bytes) :
    lineWidth xs ≤ xs.length ∧
    (∀ i, i < lineWidth xs → ∀ c, xs[i]? = some c → newline c = false) ∧
    (lineWidth xs = xs.length ∨ ∃ c, xs[lineWidth xs]? = some c ∧ newline c = true) := by
  induction xs with
  | nil => simp [lineWidth]
  | cons x xs ih =>
    rw [lineWidth]
    split
    · rename_i stop
      simp [stop]
    · rename_i more
      obtain ⟨bound,pre,post⟩ := ih
      refine ⟨by simp; omega,?_,?_⟩
      · intro i lt
        cases i with
        | zero => simp [more]
        | succ j => simpa using pre j (by omega)
      · simpa using post

def closer (xs : Bytes) (i : Nat) : Prop :=
  xs[i]? = some 42 ∧ xs[i+1]? = some 47

theorem block_spec (xs : Bytes) :
    blockWidth xs ≤ xs.length ∧
    (∀ i, closer xs i → blockWidth xs ≤ i+2) ∧
    (blockWidth xs = xs.length ∨ ∃ i, closer xs i ∧ blockWidth xs = i+2) := by
  induction xs with
  | nil => simp [blockWidth,closer]
  | cons c cs ih =>
    have first : closer (c :: cs) 0 ↔ c = 42 ∧ cs.head? = some 47 := by
      cases cs <;> simp [closer]
    rw [blockWidth]
    split
    · rename_i stop
      refine ⟨?_,fun _ _ => by omega,Or.inr ⟨0,first.mpr stop,rfl⟩⟩
      cases cs <;> simp_all
    · rename_i no
      obtain ⟨bound,pre,post⟩ := ih
      refine ⟨by simp; omega,?_,?_⟩
      · intro i h
        cases i with
        | zero => exact False.elim (no (first.mp h))
        | succ j =>
          have := pre j (by simpa [closer] using h)
          omega
      · rcases post with eof | ⟨i,found,eq⟩
        · exact .inl (by simp [eof])
        · exact .inr ⟨i+1,by simpa [closer] using found,by omega⟩

/-- At most one scanner step per input byte. No larger fuel
    allowance changes the output, even for a malformed group. -/
theorem sufficient (xs : Bytes) (m : Mode) (g : Groups) (a b : Nat)
    (ha : xs.length ≤ a) (hb : xs.length ≤ b) : walk a m g xs = walk b m g xs := by
  induction a generalizing m g xs b with
  | zero =>
    have := List.eq_nil_of_length_eq_zero (show xs.length = 0 by omega)
    simp [this, walk]
  | succ a ih =>
    cases xs with
    | nil => simp [walk]
    | cons c cs =>
      simp only [List.length_cons] at ha hb
      cases b with
      | zero => omega
      | succ b =>
        rw [walk,walk]
        congr 1
        exact ih _ _ _ _ (by simp; omega) (by simp; omega)

#print axioms line_spec
#print axioms block_spec
#print axioms sufficient
#print axioms lossless
#print axioms comment_iff
#print axioms interpolation
end SqlxScan
