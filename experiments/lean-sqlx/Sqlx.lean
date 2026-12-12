/- SQLX after lexical recognition. No dependencies beyond Lean's Init. -/
namespace Sqlx

abbrev Bytes := List UInt8

inductive Kind where
  | config | js | preOperations | postOperations | input (name : String)

structure Block where
  kind : Kind
  text : Bytes

inductive Atom where
  | literal (text : Bytes)
  | interpolation (original : Bytes)
  deriving DecidableEq

def Atom.bytes : Atom → Bytes
  | .literal t | .interpolation t => t

inductive Part (α : Type) where
  | sql (value : α)
  | block (value : Block)

abbrev Lexeme := Part Atom
abbrev Section := Part (List Atom)

def prependSql (a : Atom) : List Section → List Section
  | .sql run :: rest => .sql (a :: run) :: rest
  | rest => .sql [a] :: rest

def split : List Lexeme → List Section
  | [] => [.sql []]
  | .block b :: tail => .block b :: split tail
  | .sql a :: tail => prependSql a (split tail)

/-- Every nonfinal SQL run is nonempty and ends immediately before a block.
    Adjacent blocks need no intervening SQL. Even the empty file ends in SQL. -/
inductive Canonical : List Section → Prop where
  | last (run) : Canonical [.sql run]
  | block (b) {rest} : Canonical rest → Canonical (.block b :: rest)
  | run (a as' b) {rest} : Canonical rest → Canonical (.sql (a :: as') :: .block b :: rest)

theorem split_canonical (xs : List Lexeme) : Canonical (split xs) := by
  induction xs with
  | nil => exact .last []
  | cons x xs ih =>
    cases x with
    | block b => exact .block b ih
    | sql a =>
      simp only [split]
      generalize split xs = ss at *
      cases ih with
      | last run => exact .last (a :: run)
      | block b h => exact .run a [] b h
      | run x run b h => exact .run a (x :: run) b h

def expand : Section → List Lexeme
  | .sql run => run.map .sql
  | .block b => [.block b]

theorem split_lossless (xs : List Lexeme) : (split xs).flatMap expand = xs := by
  induction xs with
  | nil => rfl
  | cons x xs ih =>
    cases x with
    | block b => simp [split, expand, ih]
    | sql a =>
      simp only [split]
      generalize split xs = ss at *
      cases ss with
      | nil => simp [prependSql, expand, ← ih]
      | cons s ss => cases s <;> simp [prependSql, expand, ← ih]

def render : Lexeme → Bytes
  | .sql a => a.bytes
  | .block b => b.text

theorem split_bytes (xs : List Lexeme) :
    (split xs).flatMap (fun s => (expand s).flatMap render) = xs.flatMap render := by
  rw [← List.flatMap_assoc, split_lossless]

def blocks {α} (xs : List (Part α)) : List Block :=
  xs.filterMap fun p => match p with
    | .block b => some b
    | .sql _ => none

def rewrite (f : List Atom → List Atom) : Section → Section
  | .block b => .block b
  | .sql run => .sql (f run)

theorem blocks_preserved (f : List Atom → List Atom) (xs : List Lexeme) :
    blocks ((split xs).map (rewrite f)) = blocks xs := by
  induction xs with
  | nil => rfl
  | cons x xs ih =>
    cases x with
    | block b => exact congrArg (List.cons b) ih
    | sql a =>
      simp only [split]
      generalize split xs = ss at *
      cases ss with
      | nil => exact ih
      | cons s ss => cases s <;> exact ih

/- The allocator sees the entire original SQL section, including the interiors
   of interpolations. This finite specification favors simple proofs over speed. -/
def substrings (source : Bytes) : List Bytes :=
  (List.range (source.length + 1)).flatMap fun i =>
    (List.range (source.length + 1)).map fun n => (source.drop i).take n

theorem substring_mem (before token after : Bytes) :
    token ∈ substrings (before ++ token ++ after) := by
  apply List.mem_flatMap.mpr
  refine ⟨before.length, List.mem_range.mpr ?_, List.mem_map.mpr ?_⟩
  · simp only [List.length_append]
    omega
  · refine ⟨token.length, List.mem_range.mpr ?_, ?_⟩
    · simp only [List.length_append]
      omega
    · simp [List.append_assoc]

structure Spelling where
  token : Nat → Bytes
  unique : ∀ {i j}, token i = token j → i = j

/- ASCII decimal with a minimum width, least significant digit first. -/
def digits (n width : Nat) : Bytes :=
  let d := UInt8.ofNat (48 + n % 10)
  if n < 10 ∧ width ≤ 1 then [d]
  else d :: digits (n / 10) (width - 1)
termination_by n + width
decreasing_by omega

def value : Bytes → Nat
  | [] => 0
  | d :: ds => (d.toNat - 48) + 10 * value ds

theorem value_digits (n width : Nat) : value (digits n width) = n := by
  have digit : (UInt8.ofNat (48 + n % 10)).toNat - 48 = n % 10 := by
    change (48 + n % 10) % 256 - 48 = n % 10
    omega
  rw [digits]
  split
  · rw [value, digit, value]
    omega
  · rw [value, digit, value_digits]
    omega
termination_by n + width
decreasing_by omega

def sqlx : Spelling where
  token n := "__sqlx_token_".toUTF8.data.toList ++ (digits n 3).reverse ++ [95, 95]
  unique := by
    intro i j eq
    have h := List.append_cancel_left (List.append_cancel_right eq)
    have same := congrArg List.reverse h
    simp only [List.reverse_reverse] at same
    simpa only [value_digits] using congrArg value same

variable (fmt : Spelling)

/-- Skip occupied ordinals. Each skip rules out one more distinct substring. -/
def seek (occupied : List Bytes) (start : Nat) : Nat → Nat
  | 0 => start
  | fuel + 1 =>
    if fmt.token start ∈ occupied then
      seek (occupied.erase (fmt.token start)) (start + 1) fuel
    else start

theorem seek_spec (occupied : List Bytes) (start fuel : Nat) (h : occupied.length ≤ fuel) :
    start ≤ seek fmt occupied start fuel ∧
    fmt.token (seek fmt occupied start fuel) ∉ occupied := by
  induction fuel generalizing occupied start with
  | zero =>
    have : occupied = [] := List.eq_nil_of_length_eq_zero (by omega)
    simp [this, seek]
  | succ fuel ih =>
    rw [seek]
    split
    · rename_i used
      have shorter : (occupied.erase (fmt.token start)).length ≤ fuel := by
        rw [List.length_erase_of_mem used]
        omega
      obtain ⟨ge, free⟩ := ih _ (start + 1) shorter
      refine ⟨by omega, fun hit => free ?_⟩
      apply List.mem_erase_of_ne _ |>.mpr hit
      intro eq
      have := fmt.unique eq
      omega
    · exact ⟨Nat.le_refl _, by assumption⟩

abbrev Table := List (Bytes × Bytes)

structure Masked where
  chunks : List Bytes
  table : Table

def Masked.keys (m : Masked) := m.table.map Prod.fst

def encode (occupied : List Bytes) (start : Nat) : List Atom → Masked
  | [] => ⟨[], []⟩
  | .literal text :: tail =>
    let m := encode occupied start tail
    ⟨text :: m.chunks, m.table⟩
  | .interpolation original :: tail =>
    let i := seek fmt occupied start occupied.length
    let m := encode occupied (i + 1) tail
    ⟨fmt.token i :: m.chunks, (fmt.token i, original) :: m.table⟩

def mask (xs : List Atom) := encode fmt (substrings (xs.flatMap Atom.bytes)) 0 xs

theorem keys_spec (occupied : List Bytes) (start : Nat) (xs : List Atom) :
    let keys := (encode fmt occupied start xs).keys
    keys.Nodup ∧ ∀ k ∈ keys, k ∉ occupied ∧ ∃ i ≥ start, k = fmt.token i := by
  induction xs generalizing start with
  | nil => simp [encode, Masked.keys]
  | cons x xs ih =>
    cases x with
    | literal text => exact ih start
    | interpolation original =>
      let i := seek fmt occupied start occupied.length
      have spec : start ≤ i ∧ fmt.token i ∉ occupied :=
        seek_spec fmt occupied start _ (Nat.le_refl _)
      obtain ⟨distinct, valid⟩ := ih (i + 1)
      change (fmt.token i :: (encode fmt occupied (i + 1) xs).keys).Nodup ∧
        ∀ k ∈ fmt.token i :: (encode fmt occupied (i + 1) xs).keys, _
      constructor
      · refine List.nodup_cons.mpr ⟨fun hit => ?_, distinct⟩
        obtain ⟨j, later, eq⟩ := (valid _ hit).2
        have := fmt.unique eq
        omega
      · intro k hit
        rcases List.mem_cons.mp hit with rfl | rest
        · exact ⟨spec.2, i, spec.1, rfl⟩
        · obtain ⟨free, j, later, eq⟩ := valid _ rest
          exact ⟨free, j, by omega, eq⟩

theorem sentinel_noncollision (xs : List Atom) :
    (mask fmt xs).keys.Nodup ∧
    ∀ k ∈ (mask fmt xs).keys, ¬ List.IsInfix k (xs.flatMap Atom.bytes) := by
  obtain ⟨distinct, valid⟩ := keys_spec fmt (substrings (xs.flatMap Atom.bytes)) 0 xs
  refine ⟨distinct, fun k hit occurrence => (valid k hit).1 ?_⟩
  obtain ⟨before, after, eq⟩ := occurrence
  rw [← eq]
  exact substring_mem before k after

def decode (table : Table) (chunk : Bytes) : Atom :=
  match table.lookup chunk with
  | some original => .interpolation original
  | none => .literal chunk

def restore (m : Masked) := m.chunks.map (decode m.table)

private theorem lookup_entry (table : Table) (distinct : (table.map Prod.fst).Nodup)
    (k v : Bytes) (hit : (k, v) ∈ table) : table.lookup k = some v := by
  induction table with
  | nil => contradiction
  | cons pair rest ih =>
    obtain ⟨key, val⟩ := pair
    obtain ⟨fresh, tail⟩ := List.nodup_cons.mp distinct
    rcases List.mem_cons.mp hit with eq | later
    · cases eq
      exact List.lookup_cons_self
    · have ne : k ≠ key := by
        intro eq
        exact fresh (List.mem_map.mpr ⟨(k, v), later, eq⟩)
      rw [List.lookup_cons, beq_eq_false_iff_ne.mpr ne]
      exact ih tail later

/-- A decoder needs only the original literal fragments and the table entries.
    It gets no source positions or tags on the masked chunks. -/
private theorem decode_chunks (occupied : List Bytes) (start : Nat) (xs : List Atom)
    (d : Bytes → Atom)
    (lit : ∀ t, Atom.literal t ∈ xs → d t = .literal t)
    (entry : ∀ k v, (k, v) ∈ (encode fmt occupied start xs).table →
      d k = .interpolation v) :
    (encode fmt occupied start xs).chunks.map d = xs := by
  induction xs generalizing start with
  | nil => rfl
  | cons x xs ih =>
    have rest : ∀ t, Atom.literal t ∈ xs → d t = .literal t :=
      fun t hit => lit t (List.mem_cons_of_mem _ hit)
    cases x with
    | literal text =>
      rw [encode, List.map_cons, lit text (by simp), ih start rest entry]
    | interpolation original =>
      let i := seek fmt occupied start occupied.length
      have head := entry (fmt.token i) original List.mem_cons_self
      have tail := ih (i + 1) rest fun k v hit => entry k v (List.mem_cons_of_mem _ hit)
      change d (fmt.token i) :: (encode fmt occupied (i + 1) xs).chunks.map d = _
      rw [head, tail]

theorem restore_mask (xs : List Atom) : restore (mask fmt xs) = xs := by
  obtain ⟨distinct, free⟩ := sentinel_noncollision fmt xs
  apply decode_chunks fmt (substrings (xs.flatMap Atom.bytes)) 0 xs (decode (mask fmt xs).table)
  · intro t hit
    have occurrence : List.IsInfix t (xs.flatMap Atom.bytes) :=
      List.infix_of_mem_flatten (List.mem_map.mpr ⟨.literal t, hit, rfl⟩)
    have absent : (mask fmt xs).table.lookup t = none := by
      apply List.lookup_eq_none_iff.mpr
      intro pair mem
      apply bne_iff_ne.mpr
      intro eq
      exact free t (List.mem_map.mpr ⟨pair, mem, eq.symm⟩) occurrence
    simp [decode, absent]
  · intro k v hit
    rw [decode, lookup_entry _ distinct k v hit]

theorem mask_injective {xs ys : List Atom} (h : mask fmt xs = mask fmt ys) : xs = ys := by
  simpa only [restore_mask] using congrArg restore h

theorem file_roundtrip (xs : List Lexeme) :
    ((split xs).map (rewrite (fun run => restore (mask fmt run)))).flatMap expand = xs := by
  have identity : rewrite (fun run => restore (mask fmt run)) = id := by
    funext s
    cases s <;> simp [rewrite, restore_mask]
  simpa [identity] using split_lossless xs

theorem sqlx_roundtrip_bytes (xs : List Lexeme) :
    (((split xs).map (rewrite (fun run => restore (mask sqlx run)))).flatMap expand).flatMap
      render = xs.flatMap render := by
  rw [file_roundtrip]

private def ascii (s : String) := s.toUTF8.data.toList

-- Existing sentinel text crosses a fragment boundary. Equal interpolations
-- still receive distinct keys. Width three is a minimum, not a truncation.
#guard (mask sqlx [.literal (ascii "__sqlx_"), .literal (ascii "token_000__"),
    .interpolation (ascii "${x}"), .interpolation (ascii "${x}")]).keys ==
  [ascii "__sqlx_token_001__", ascii "__sqlx_token_002__"]
#guard sqlx.token 1000 == ascii "__sqlx_token_1000__"

end Sqlx
