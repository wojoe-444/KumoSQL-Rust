import RustWarehouse
import ReadonlyLex

namespace WarehouseText
open RustReadonly

/-- The first unescaped closing delimiter. A terminal escape or an
    unfinished delimiter has no derivation. Blocks disable escaping. -/
inductive First (mark : Text) (esc : Option Char) : Text → Nat → Prop where
  | close {c cs} : esc ≠ some c → mark <+: (c :: cs) → First mark esc (c :: cs) mark.length
  | pair {c d cs n} : esc = some c → First mark esc cs n → First mark esc (c :: d :: cs) (2+n)
  | next {c cs n} : esc ≠ some c → ¬ mark <+: (c :: cs) →
      First mark esc cs n → First mark esc (c :: cs) (1+n)

theorem seek_sound (mark : Text) (esc : Option Char) (xs : Text) (n : Nat)
    (h : seek mark esc xs = some n) : First mark esc xs n := by
  cases xs with
  | nil => simp [seek] at h
  | cons c cs =>
    rw [seek.eq_def] at h
    dsimp only at h
    split at h
    · rename_i yes
      cases cs with
      | nil => contradiction
      | cons d ds =>
        obtain ⟨k,hk,rfl⟩ := Option.map_eq_some_iff.mp h
        exact .pair (beq_iff_eq.mp yes) (seek_sound mark esc ds k hk)
    · rename_i no
      have ne := mt beq_iff_eq.mpr no
      split at h
      · rename_i found
        cases h
        exact .close ne (List.isPrefixOf_iff_prefix.mp found)
      · rename_i miss
        obtain ⟨k,hk,rfl⟩ := Option.map_eq_some_iff.mp h
        exact .next ne (mt List.isPrefixOf_iff_prefix.mpr miss) (seek_sound mark esc cs k hk)
termination_by xs.length

theorem seek_iff (mark : Text) (esc : Option Char) (xs : Text) (n : Nat) :
    seek mark esc xs = some n ↔ First mark esc xs n := by
  refine ⟨seek_sound mark esc xs n,fun h => ?_⟩
  induction h with
  | close ne found => rw [seek.eq_def]; dsimp only; rw [if_neg (mt beq_iff_eq.mp ne), if_pos (List.isPrefixOf_iff_prefix.mpr found)]
  | pair eq _ ih => rw [seek,if_pos (beq_iff_eq.mpr eq)]; simp [ih]
  | next ne miss _ ih =>
    rw [seek.eq_def]; dsimp only; rw [if_neg (mt beq_iff_eq.mp ne),if_neg (mt List.isPrefixOf_iff_prefix.mp miss)]
    simp [ih]

theorem First.fits {mark xs : Text} {esc : Option Char} {n : Nat}
    (h : First mark esc xs n) : n ≤ xs.length := by
  induction h with
  | close _ found => exact found.length_le
  | pair _ _ ih | next _ _ _ ih => simp only [List.length_cons]; omega

/-- A maximal run is a prefix entirely in the class followed by the
    first outside character or the end of input. -/
def Maximal (p : Char → Bool) (xs left right : Text) : Prop :=
  xs = left ++ right ∧ (∀ c ∈ left, p c = true) ∧
    (∀ c cs, right = c :: cs → p c = false)

theorem maximal_iff (p : Char → Bool) (xs left right : Text) :
    Maximal p xs left right ↔ left = xs.takeWhile p ∧ right = xs.dropWhile p := by
  constructor
  · rintro ⟨rfl,all,stop⟩
    rw [List.takeWhile_append_of_pos all,List.dropWhile_append_of_pos all]
    cases right with
    | nil => simp
    | cons c cs => simp [List.takeWhile,List.dropWhile,stop c cs rfl]
  · rintro ⟨rfl,rfl⟩
    refine ⟨List.takeWhile_append_dropWhile.symm,?_,?_⟩
    · induction xs with
      | nil => simp
      | cons c cs ih => cases h : p c <;> simp [List.takeWhile,h] <;> exact ih
    · induction xs with
      | nil => simp
      | cons c cs ih => cases h : p c <;> simp [List.dropWhile,h] <;> exact ih

theorem run_parts (p : Char → Bool) (xs : Text) :
    (xs.takeWhile p).length ≤ xs.length ∧
    xs.take (xs.takeWhile p).length = xs.takeWhile p ∧
    xs.drop (xs.takeWhile p).length = xs.dropWhile p := by
  generalize h : xs.takeWhile p = ys
  generalize g : xs.dropWhile p = zs
  have eq : ys ++ zs = xs := by rw [← h,← g,List.takeWhile_append_dropWhile]
  rw [← eq]
  simp

#print axioms seek_sound
#print axioms seek_iff
#print axioms First.fits
#print axioms maximal_iff
#print axioms run_parts

/-- Declarative spelling rules, independent of the extracted delimiters. -/
def stringSpan (q : Char) (xs : Text) (offset : Nat) : Action :=
  if [q,q] <+: xs then .seek (some .str) (offset + 2) [q,q,q] (some '\\')
  else .seek (some .str) offset [q] (some '\\')

def wordSpan (c : Char) (cs : Text) : Action :=
  let stem := cs.takeWhile ident
  match cs.dropWhile ident with
  | q :: xs =>
    let p := (String.mk (c :: stem)).toLower
    if (q = '\'' ∨ q = '"') ∧ p ∈ ["r","b","rb","br"] then
      stringSpan q xs (stem.length + 1)
    else .take (some .word) stem.length
  | [] => .take (some .word) stem.length

def grammar (c : Char) (cs : Text) : Action :=
  if c.toNat ∈ [9,10,12,13,32] then .take none 0
  else if c = '#' ∨ (c = '-' ∧ cs.head? = some '-') then
    .take none (min cs.length ((cs.takeWhile (fun x => x != '\n')).length + 1))
  else if c = '/' ∧ cs.head? = some '*' then .seek none 1 ['*','/'] none
  else if c = '\'' ∨ c = '"' then stringSpan c cs 0
  else if c = '`' then .seek (some .quoted) 0 ['`'] (some '\\')
  else if c.isAlpha = true ∨ c = '_' then wordSpan c cs
  else if c.isDigit then .take (some .number) (cs.takeWhile (fun x => ident x || x == '.')).length
  else .take (some .symbol) 0

theorem literal_eq (q : Char) (xs : Text) (offset : Nat) :
    literal q xs offset = stringSpan q xs offset := by
  simp only [literal,stringSpan,List.isPrefixOf_iff_prefix]

theorem word_eq (c : Char) (cs : Text) : wordAction c cs = wordSpan c cs := by
  obtain ⟨_,left,right⟩ := run_parts ident cs
  simp only [wordAction,wordSpan,left,right,literal_eq,quoted,Bool.and_eq_true,
    Bool.or_eq_true,beq_iff_eq,List.contains_iff_mem]
  cases cs.dropWhile ident <;> rfl

theorem action_eq (c : Char) (cs : Text) : action c cs = grammar c cs := by
  simp only [action,grammar,asciiSpace,quoted,Bool.and_eq_true,Bool.or_eq_true,beq_iff_eq,
    List.contains_iff_mem,literal_eq,word_eq]

def Fits (size : Nat) : Action → Prop
  | .take _ n => n ≤ size
  | .seek _ n _ _ => n ≤ size

theorem literal_fits (q : Char) (xs : Text) (off : Nat) :
    Fits (off + xs.length) (stringSpan q xs off) := by
  unfold stringSpan
  split
  · next h =>
      have size := h.length_le
      simpa [Fits] using size
  · simp [Fits]

theorem word_fits (c : Char) (cs : Text) :
    Fits cs.length (wordSpan c cs) := by
  have len := congrArg List.length (List.takeWhile_append_dropWhile (p := ident) (l := cs))
  rw [List.length_append] at len
  unfold wordSpan
  split
  · next q xs eq =>
      rw [eq,List.length_cons] at len
      dsimp only
      split
      · rw [show cs.length = (cs.takeWhile ident).length + 1 + xs.length by omega]
        exact literal_fits ..
      · simp only [Fits]; omega
  · simp only [Fits]; omega

theorem grammar_fits (c : Char) (cs : Text) : Fits cs.length (grammar c cs) := by
  unfold grammar
  split
  · simp [Fits]
  split
  · exact Nat.min_le_left ..
  split
  · next h =>
      cases cs <;> simp_all [Fits]
  split
  · simpa using literal_fits c cs 0
  split
  · simp [Fits]
  split
  · exact word_fits c cs
  split
  · exact (run_parts _ _).1
  · simp [Fits]

#print axioms literal_eq
#print axioms word_eq
#print axioms action_eq
#print axioms literal_fits
#print axioms word_fits
#print axioms grammar_fits

/-- A complete span either has a known extent or ends exactly at the
    first admissible delimiter after the opener. -/
def Span (cs : Text) (k : Option Kind) (n : Nat) : Action → Prop
  | .take tag count => k = tag ∧ n = count
  | .seek tag start marker escape =>
      k = tag ∧ ∃ m, First marker escape (cs.drop start) m ∧ n = start + m

theorem width_iff (c : Char) (cs : Text) (k : Option Kind) (n : Nat) :
    width cs (action c cs) = some (k,n) ↔ Span cs k n (grammar c cs) := by
  rw [action_eq]
  cases grammar c cs <;> simp [width, Span, Option.map_eq_some_iff, seek_iff] <;> grind

theorem span_fits {c : Char} {cs : Text} {k : Option Kind} {n : Nat}
    (h : Span cs k n (grammar c cs)) : n ≤ cs.length := by
  have fit := grammar_fits c cs
  cases eq : grammar c cs <;> rw [eq] at h fit <;> simp only [Span,Fits] at h fit
  · exact h.2.symm ▸ fit
  · obtain ⟨_,m,closed,rfl⟩ := h
    have len := closed.fits
    rw [List.length_drop] at len
    omega

abbrev Part := Option Kind × Text

inductive Partition : Text → List Part → Prop where
  | empty : Partition [] []
  | step {c cs k n parts} :
      Span cs k n (grammar c cs) → Partition (cs.drop n) parts →
      Partition (c :: cs) ((k,c :: cs.take n) :: parts)

def tokens (parts : List Part) : Tokens :=
  parts.foldr (fun p ts => emit p.1 p.2 ts) []

theorem partition_text {xs : Text} {parts : List Part} (h : Partition xs parts) :
    parts.flatMap Prod.snd = xs ∧ ∀ p ∈ parts, p.2 ≠ [] := by
  induction h with
  | empty => simp
  | step _ _ ih => simp [ih.1]; exact fun a b => ih.2 (a,b)

theorem tokens_step (k : Option Kind) (xs : Text) (parts : List Part) :
    tokens ((k,xs) :: parts) = emit k xs (tokens parts) := rfl

theorem loop_iff (fuel : Nat) (xs : Text) (ts : Tokens) (enough : xs.length ≤ fuel) :
    loop fuel xs = some ts ↔ ∃ parts, Partition xs parts ∧ tokens parts = ts := by
  induction fuel generalizing xs ts with
  | zero =>
    have : xs = [] := List.length_eq_zero_iff.mp (by omega)
    subst xs
    constructor
    · intro h
      exact ⟨[],.empty,Option.some.inj (by simpa [loop,tokens] using h : some [] = some ts)⟩
    · rintro ⟨_,parts,rfl⟩
      cases parts
      rfl
  | succ fuel ih =>
    cases xs with
    | nil =>
      constructor
      · intro h
        exact ⟨[],.empty,Option.some.inj (by simpa [loop,tokens] using h : some [] = some ts)⟩
      · rintro ⟨_,parts,rfl⟩
        cases parts
        rfl
    | cons c cs =>
      have bound (n : Nat) : (cs.drop n).length ≤ fuel := by
        simp only [List.length_cons] at enough
        rw [List.length_drop]
        omega
      simp only [loop,Option.bind_eq_bind,Option.bind_eq_some_iff,Prod.exists,
        width_iff,Option.pure_def,Option.some.injEq]
      constructor
      · rintro ⟨k,n,span,rest,hr,rfl⟩
        obtain ⟨parts,hp,rfl⟩ := (ih _ _ (bound n)).mp hr
        exact ⟨_,.step span hp,rfl⟩
      · rintro ⟨_,h,rfl⟩
        cases h with
        | @step _ _ k n parts span tail =>
          exact ⟨k,n,span,tokens parts,(ih _ _ (bound n)).mpr ⟨parts,tail,rfl⟩,rfl⟩

theorem lex_iff (s : String) (ts : Tokens) :
    lex s = some ts ↔ ∃ parts, Partition s.toList parts ∧ tokens parts = ts :=
  loop_iff s.length s.toList ts (by exact Nat.le_refl _)

#print axioms width_iff
#print axioms span_fits
#print axioms partition_text
#print axioms tokens_step
#print axioms loop_iff
#print axioms lex_iff

theorem partition_unique {xs : Text} {ps qs : List Part}
    (p : Partition xs ps) (q : Partition xs qs) : ps = qs := by
  induction p generalizing qs with
  | empty => cases q; rfl
  | @step c cs k n parts span tail ih =>
    cases q with
    | @step _ _ j m rest other more =>
      have eq := Option.some.inj (((width_iff ..).mpr span).symm.trans ((width_iff ..).mpr other))
      obtain ⟨rfl,rfl⟩ := Prod.mk.inj eq
      rw [ih more]

def Allowed (s : String) (limit : Nat) : Prop :=
  (∃ c ∈ s.toList, trimSpace c = false) ∧ s.toList.length ≤ limit ∧
  ∃ parts stmt, Partition s.toList parts ∧ One (tokens parts) stmt ∧
    ∀ pre t post, stmt = pre ++ t :: post → Legal pre.getLast? t post.head?

theorem text_iff (s : String) (limit : Nat) :
    validateText s limit = true ↔ Allowed s limit := by
  have blank : (!s.toList.all trimSpace) = true ↔ ∃ c ∈ s.toList, trimSpace c = false := by
    simp
  rw [validateText,warehouse_iff,blank]
  simp only [lex_iff,Allowed]
  constructor
  · rintro ⟨nz,size,_,stmt,⟨ps,p,rfl⟩,one,ok⟩
    exact ⟨nz,size,ps,stmt,p,one,ok⟩
  · rintro ⟨nz,size,ps,stmt,p,one,ok⟩
    exact ⟨nz,size,_,stmt,⟨ps,p,rfl⟩,one,ok⟩

theorem default_iff (s : String) : validateDefault s = true ↔ Allowed s 20000 :=
  text_iff s 20000

#print axioms partition_unique
#print axioms text_iff
#print axioms default_iff

theorem tokens_append (ps qs : List Part) :
    tokens (ps ++ qs) = tokens ps ++ tokens qs := by
  induction ps with
  | nil => rfl
  | cons p ps ih =>
    obtain ⟨_ | k,cs⟩ := p <;> simp [tokens_step,ih,emit]

theorem after_separator {stmt pre post : Tokens} {sep : Token}
    (one : One (pre ++ sep :: post) stmt) (semi : symbol sep ";" = true) :
    ∀ t ∈ post, symbol t ";" = true := by
  obtain ⟨none,⟨tail,eq,all⟩,head⟩ := one
  clear head
  induction stmt generalizing pre with
  | nil =>
    intro t mem
    apply all
    rw [← List.nil_append tail,← eq]
    simp [mem]
  | cons t stmt ih =>
    cases pre with
    | nil =>
      obtain ⟨rfl,_⟩ := List.cons.inj eq
      simp [semi] at none
    | cons x xs =>
      obtain ⟨rfl,rest⟩ := List.cons.inj eq
      exact ih (fun y h => none y (by simp [h])) rest

/-- An exposed semicolon in any valid segmentation of accepted text
    cannot be followed by a second statement, even across comments. -/
theorem suffix_only {s : String} {limit : Nat} {before after : List Part}
    (accepted : validateText s limit = true)
    (split : Partition s.toList (before ++ (some .symbol,[';']) :: after)) :
    ∀ t ∈ tokens after, symbol t ";" = true := by
  obtain ⟨_,_,ps,_,p,one,_⟩ := (text_iff ..).mp accepted
  rw [partition_unique p split,tokens_append,tokens_step] at one
  exact after_separator (pre := tokens before) (sep := ⟨.symbol,";"⟩) one rfl

#print axioms tokens_append
#print axioms after_separator
#print axioms suffix_only
end WarehouseText
