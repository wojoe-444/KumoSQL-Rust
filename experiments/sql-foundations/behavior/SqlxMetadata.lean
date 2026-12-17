/- Restoring SQLX source identity in prover diagnostics and parser tokens.

   `Input::new` (kumosql-prover/src/sqlx.rs) replaces each interpolation by
   a content sentinel and refuses when one sentinel would stand for two
   different originals. `Input::restore` replaces each sentinel, first with
   the backticks a printer may have added and then bare, by its original;
   `restore_smt` and `restore_equivalence` apply it to every premise,
   normalized query, witness and condition and recompute fingerprints, but
   only for interpolated input. `restore_tokens`
   (kumosql-sql/src/parser/sqlx_input.rs) drops zero-width synthetic tokens
   together with their roles and respells every kept token from the source.

   The model works on pieces: printed text is literal text, sentinels and
   backtick-quoted sentinels. That Rust's sequential string replacement acts
   piecewise (sentinels occur only as such pieces, in any `names` order) is a
   premise, which `Input::new` supports by refusing sentinels already present
   in the body. The coordinate map that produces token spans is the separate
   `Offsets` model. -/
namespace SqlxMetadata

abbrev Text := List Char

/-- The SQL body as written: literal text and interpolations. -/
inductive Src where
  | lit (t : Text)
  | interp (original : Text)

/-- Printed analysis text: literal text, a sentinel, or a sentinel a printer
    wrapped in backticks. -/
inductive Out (K : Type) where
  | lit (t : Text)
  | key (k : K)
  | quoted (k : K)

def Src.text : Src → Text
  | .lit t => t
  | .interp o => o

section Model

variable {K : Type} [DecidableEq K]

def lookup (names : List (K × Text)) (k : K) : Option Text :=
  (names.find? fun p => p.1 == k).map Prod.snd

/-- `Input::restore`, piecewise: a quoted or bare sentinel becomes its
    original; other text is kept. `spell` prints an unknown sentinel. -/
def restorePiece (spell : K → Text) (names : List (K × Text)) : Out K → Text
  | .lit t => t
  | .key k => (lookup names k).getD (spell k)
  | .quoted k => (lookup names k).getD ('`' :: spell k ++ ['`'])

def restore (spell : K → Text) (names : List (K × Text)) (xs : List (Out K)) : Text :=
  (xs.map (restorePiece spell names)).flatten

/-- Masking with content sentinels: the printed pieces and the name table. -/
def maskPieces (sentinel : Text → K) (src : List Src) : List (Out K) :=
  src.map fun p => match p with
    | .lit t => .lit t
    | .interp o => .key (sentinel o)

def names (sentinel : Text → K) (src : List Src) : List (K × Text) :=
  src.filterMap fun p => match p with
    | .lit _ => none
    | .interp o => some (sentinel o, o)

/-- The ambiguity refusal of `Input::new`: no sentinel stands for two
    different originals. -/
def Unambiguous (sentinel : Text → K) (src : List Src) : Prop :=
  ∀ a b, Src.interp a ∈ src → Src.interp b ∈ src → sentinel a = sentinel b → a = b

theorem lookup_names (sentinel : Text → K) (src : List Src) (ok : Unambiguous sentinel src)
    (o : Text) (m : Src.interp o ∈ src) : lookup (names sentinel src) (sentinel o) = some o := by
  unfold lookup
  have found : ∃ p, (names sentinel src).find? (fun p => p.1 == sentinel o) = some p := by
    apply List.find?_isSome.mpr |> fun h => Option.isSome_iff_exists.mp (h ?_)
    refine ⟨(sentinel o, o), List.mem_filterMap.mpr ⟨_, m, rfl⟩, by simp⟩
  obtain ⟨p, hp⟩ := found
  have pk : p.1 = sentinel o := by simpa using List.find?_some hp
  have pm := List.mem_of_find?_eq_some hp
  obtain ⟨q, mq, eq⟩ := List.mem_filterMap.mp pm
  cases q with
  | lit _ => cases eq
  | interp a =>
    simp only [Option.some.injEq] at eq
    subst eq
    rw [hp]
    simp only [Option.map_some]
    exact congrArg some (ok a o mq m pk)

/-- Restoration recovers the SQL body exactly when the ambiguity refusal
    passed: every sentinel becomes the very interpolation it replaced. -/
theorem restore_mask (spell : K → Text) (sentinel : Text → K) (src : List Src)
    (ok : Unambiguous sentinel src) :
    restore spell (names sentinel src) (maskPieces sentinel src) = (src.map Src.text).flatten := by
  unfold restore maskPieces
  rw [List.map_map]
  congr 1
  apply List.map_congr_left
  intro p mp
  cases p with
  | lit t => rfl
  | interp o =>
    simp only [Function.comp, restorePiece, Src.text]
    rw [lookup_names sentinel src ok o mp]
    rfl

/-- Quoting by the printer does not survive restoration: a backtick-quoted
    sentinel restores to the bare original, exactly as written. -/
theorem restore_quoted (spell : K → Text) (nm : List (K × Text)) (k : K) (o : Text)
    (h : lookup nm k = some o) :
    restorePiece spell nm (.quoted k) = o ∧ restorePiece spell nm (.key k) = o := by
  simp [restorePiece, h]

def quoteAll : Out K → Out K
  | .key k => .quoted k
  | x => x

/-- Requoting every sentinel of a masked body changes nothing after
    restoration. -/
theorem restore_requoted (spell : K → Text) (sentinel : Text → K) (src : List Src)
    (ok : Unambiguous sentinel src) :
    restore spell (names sentinel src) ((maskPieces sentinel src).map quoteAll) =
      (src.map Src.text).flatten := by
  rw [← restore_mask spell sentinel src ok]
  unfold restore maskPieces
  simp only [List.map_map]
  congr 1
  apply List.map_congr_left
  intro p mp
  cases p with
  | lit t => rfl
  | interp o =>
    simp only [Function.comp, quoteAll, restorePiece]
    rw [lookup_names sentinel src ok o mp]
    rfl

/-- Negative control: without the refusal, two different references with one
    sentinel restore to the same original and the source is lost. -/
example : restore (fun (_ : Unit) => []) (names (fun _ => ()) [.interp ['a'], .interp ['b']])
    (maskPieces (fun _ => ()) [.interp ['a'], .interp ['b']]) = ['a', 'a'] := by rfl

/-! ### Diagnostics -/

/-- The text fields `restore_equivalence` rewrites, abstractly: premises,
    conditional premises, both normalized queries, the witness and the
    conditions, each printed as pieces. -/
structure Diagnostics (K : Type) where
  assumptions : List (List (Out K))
  conditional : List (List (Out K))
  left : Option (List (Out K))
  right : Option (List (Out K))
  witness : List (List (Out K))
  conditions : List (List (Out K))

/-- The same fields after restoration, with recomputed fingerprints. -/
structure Restored where
  assumptions : List Text
  conditional : List Text
  left : Option Text
  right : Option Text
  leftPrint : Option Nat
  rightPrint : Option Nat
  witness : List Text
  conditions : List Text

/-- Printing without restoration: every sentinel keeps its spelling. -/
def print (spell : K → Text) (xs : List (Out K)) : Text := restore spell [] xs

def restoreEquivalence (spell : K → Text) (fp : Text → Nat) (nm : List (K × Text))
    (d : Diagnostics K) : Restored :=
  let r := if nm.isEmpty then print spell else restore spell nm
  { assumptions := d.assumptions.map r
    conditional := d.conditional.map r
    left := d.left.map r
    right := d.right.map r
    leftPrint := (d.left.map r).map fp
    rightPrint := (d.right.map r).map fp
    witness := d.witness.map r
    conditions := d.conditions.map r }

/-- Every diagnostic field is restored by the same table, and fingerprints
    describe the restored queries, so a reported premise, witness or
    condition names the same source references as the normalized queries. -/
theorem restore_fields (spell : K → Text) (fp : Text → Nat) (nm : List (K × Text))
    (d : Diagnostics K) :
    let out := restoreEquivalence spell fp nm d
    out.assumptions = d.assumptions.map (restore spell nm) ∧
    out.conditional = d.conditional.map (restore spell nm) ∧
    out.left = d.left.map (restore spell nm) ∧ out.right = d.right.map (restore spell nm) ∧
    out.leftPrint = out.left.map fp ∧ out.rightPrint = out.right.map fp ∧
    out.witness = d.witness.map (restore spell nm) ∧
    out.conditions = d.conditions.map (restore spell nm) := by
  by_cases h : nm.isEmpty = true
  · have e : nm = [] := List.isEmpty_iff.mp h
    subst e
    simp only [restoreEquivalence, List.isEmpty_nil, if_true]
    refine ⟨rfl, rfl, rfl, rfl, ?_, ?_, rfl, rfl⟩ <;> trivial
  · simp [restoreEquivalence, h]

/-! ### Parser tokens -/

structure Token where
  text : Text
  start : Nat
  stop : Nat

def slice (src : Text) (t : Token) : Text := (src.drop t.start).take (t.stop - t.start)

def nonEmpty (t : Token) : Bool := t.start != t.stop

/-- `restore_tokens`: roles are retained by their token's span, then tokens
    are respelled from the source and the zero-width ones dropped. -/
def restoreTokens {R : Type} (src : Text) (toks : List Token) (roles : List R) :
    List Token × List R :=
  ((toks.filter nonEmpty).map fun t => { t with text := slice src t },
   ((roles.zip toks).filter fun p => nonEmpty p.2).map Prod.fst)

/-- Kept tokens and roles stay paired, every kept token spells its source
    span, spans are unchanged, and exactly the zero-width (synthetic) tokens
    are dropped. -/
theorem restore_tokens {R : Type} (src : Text) (toks : List Token) (roles : List R)
    (len : toks.length = roles.length) :
    let out := restoreTokens src toks roles
    out.1.zip out.2 = ((toks.zip roles).filter fun p => nonEmpty p.1).map
      (fun p => ({ p.1 with text := slice src p.1 }, p.2)) ∧
    (∀ t ∈ out.1, t.text = slice src t ∧ t.start ≠ t.stop) ∧
    out.1.map (fun t => (t.start, t.stop)) =
      (toks.filter nonEmpty).map (fun t => (t.start, t.stop)) := by
  refine ⟨?_, ?_, ?_⟩
  · simp only [restoreTokens]
    induction toks generalizing roles with
    | nil => simp
    | cons t ts ih =>
      cases roles with
      | nil => simp at len
      | cons r rs =>
        simp only [List.length_cons, Nat.add_right_cancel_iff] at len
        simp only [List.zip_cons_cons, List.filter_cons]
        by_cases h : nonEmpty t = true
        · simp [h, ih rs len]
        · simp [h, ih rs len]
  · intro t mt
    simp only [restoreTokens, List.mem_map, List.mem_filter] at mt
    obtain ⟨u, ⟨_, ne⟩, rfl⟩ := mt
    refine ⟨rfl, ?_⟩
    simpa [nonEmpty] using ne
  · simp [restoreTokens, List.map_map, Function.comp]

end Model

#print axioms restore_mask
#print axioms restore_requoted
#print axioms restore_fields
#print axioms restore_tokens
end SqlxMetadata
