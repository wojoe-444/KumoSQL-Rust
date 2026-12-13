import SqlxScan
import Quoted

namespace CommentTemplates
open SqlxScan

/-- Insert a space between the dollar and opening brace in comment text. -/
def escape : Bytes → Bytes
  | [] => []
  | c :: cs =>
    if begins c cs then c :: 32 :: escape cs else c :: escape cs

theorem same_head (xs : Bytes) : (escape xs).head? = xs.head? := by
  cases xs with
  | nil => rfl
  | cons x xs => rw [escape]; split <;> rfl

theorem inactive (xs : Bytes) : Quoted.openers (escape xs) = 0 := by
  induction xs with
  | nil => rfl
  | cons c cs ih =>
    rw [escape]
    split
    · simp [Quoted.openers,ih]
    · rename_i h
      simp [begins] at h
      simpa [Quoted.openers,ih,same_head] using h

theorem growth (xs : Bytes) :
    (escape xs).length = xs.length + Quoted.openers xs := by
  induction xs with
  | nil => rfl
  | cons c cs ih =>
    simp only [escape, begins, Bool.and_eq_true, beq_iff_eq, Quoted.openers]
    split <;> simp [ih] <;> omega

theorem unchanged (xs : Bytes) : escape xs = xs ↔ Quoted.openers xs = 0 := by
  constructor
  · intro eq
    have len := growth xs
    rw [eq] at len
    omega
  · induction xs with
    | nil => exact fun _ => rfl
    | cons c cs ih =>
      intro h
      simp only [Quoted.openers, Nat.add_eq_zero] at h
      rw [escape,ih h.2]
      split
      · rename_i hit
        simp [begins] at hit
        simp [hit] at h
      · rfl

theorem idempotent (xs : Bytes) : escape (escape xs) = escape xs :=
  (unchanged _).mpr (inactive xs)

def protect (p : Chunk) : Chunk :=
  if p.tag = .comment then ⟨.comment,escape p.data⟩ else p

def render (parts : List Chunk) := (parts.map protect).flatMap Chunk.data

def added (ps : List Chunk) :=
  ((ps.filter (·.tag == .comment)).map (fun p => Quoted.openers p.data)).sum

theorem exact_growth (parts : List Chunk) :
    (render parts).length = (parts.flatMap Chunk.data).length + added parts := by
  induction parts with
  | nil => rfl
  | cons p ps ih =>
    by_cases h : p.tag = .comment
    · simp [render,protect,added,h,growth] at *
      omega
    · simp [render,protect,added,h] at *
      omega

theorem protected_comments (parts : List Chunk) (p : Chunk) (mem : p ∈ parts.map protect)
    (comment : p.tag = .comment) : Quoted.openers p.data = 0 := by
  obtain ⟨q,_,rfl⟩ := List.mem_map.mp mem
  unfold protect at *
  split at comment <;> simp_all [inactive]

theorem kept (parts : List Chunk) (tag : Tag) (other : tag ≠ .comment) :
    (parts.map protect).filter (·.tag == tag) = parts.filter (·.tag == tag) := by
  induction parts with
  | nil => rfl
  | cons p ps ih =>
    by_cases h : p.tag = .comment
    · simp [ih,protect,h,Ne.symm other]
    · simp [List.filter_cons,ih,protect,h]

theorem twice (parts : List Chunk) : render (parts.map protect) = render parts := by
  have once (p : Chunk) : protect (protect p) = protect p := by
    by_cases h : p.tag = .comment <;> simp [protect,h,idempotent]
  simp only [render,List.map_map,show protect ∘ protect = protect from funext once]

def spans (tag : Tag) : Nat → List Chunk → List (Nat × Nat)
  | _, [] => []
  | atByte, p :: ps =>
    let stop := atByte + p.data.length
    let tail := spans tag stop ps
    if p.tag = tag then (atByte,stop) :: tail else tail

theorem span_iff (tag : Tag) (ps : List Chunk) (start i j : Nat) :
    (i,j) ∈ spans tag start ps ↔ ∃ l p r, ps = l ++ p :: r ∧ p.tag = tag ∧
      i = start + (l.flatMap Chunk.data).length ∧ j = i + p.data.length := by
  induction ps generalizing start with
  | nil => simp [spans]
  | cons p ps ih =>
    rw [spans]
    have step : (i,j) ∈ (if p.tag = tag then (start,start+p.data.length) ::
          spans tag (start+p.data.length) ps else spans tag (start+p.data.length) ps) ↔
          (p.tag = tag ∧ i = start ∧ j = start+p.data.length) ∨
          (i,j) ∈ spans tag (start+p.data.length) ps := by
      split <;> simp_all only [List.mem_cons, Prod.mk.injEq] <;> grind
    rw [step,ih]
    constructor
    · rintro (⟨h,rfl,rfl⟩ | ⟨l,q,r,eq,h,a,b⟩)
      · exact ⟨[],p,ps,rfl,h,by simp,rfl⟩
      · exact ⟨p :: l,q,r,by simp [eq],h,by simp [a,Nat.add_assoc],b⟩
    · rintro ⟨l,q,r,eq,h,a,b⟩
      cases l with
      | nil =>
        simp at eq a
        obtain ⟨rfl,rfl⟩ := eq
        exact .inl ⟨h,a,by rw [b,a]⟩
      | cons x xs =>
        simp at eq
        obtain ⟨rfl,rfl⟩ := eq
        exact .inr ⟨xs,q,r,rfl,h,by simpa [Nat.add_assoc] using a,b⟩

theorem exact_slice (groups : Groups) (xs : Bytes) (tag : Tag) (i j : Nat)
    (h : (i,j) ∈ spans tag 0 (scan groups xs)) :
    i < j ∧ j ≤ xs.length ∧
    ∃ p ∈ scan groups xs, p.tag = tag ∧ (xs.drop i).take (j-i) = p.data := by
  obtain ⟨l,p,r,eq,kind,lo,hi⟩ := (span_iff _ _ _ _ _).mp h
  have mem : p ∈ scan groups xs := by rw [eq]; simp
  have pos := List.length_pos_iff.mpr (nonempty _ _ _ _ p mem)
  have bytes : xs = l.flatMap Chunk.data ++ (p.data ++ r.flatMap Chunk.data) := by
    have recover : (scan groups xs).flatMap Chunk.data = xs := lossless _ _ _ _
    rw [eq,List.flatMap_append,List.flatMap_cons] at recover
    exact recover.symm
  simp only [Nat.zero_add] at lo
  have len := congrArg List.length bytes
  simp only [List.length_append] at len
  refine ⟨by omega,by omega,p,mem,kind,?_⟩
  rw [hi,lo]
  conv => lhs; arg 2; arg 2; rw [bytes]
  simp

theorem ordered (ps : List Chunk) (tag : Tag) (start : Nat) :
    (spans tag start ps).Pairwise fun a b => a.2 ≤ b.1 := by
  induction ps generalizing start with
  | nil => simp [spans]
  | cons p ps ih =>
    rw [spans]
    split
    · apply List.pairwise_cons.mpr
      refine ⟨?_,ih _⟩
      rintro ⟨i,j⟩ h
      obtain ⟨l,q,r,_,_,lo,_⟩ := (span_iff _ _ _ _ _).mp h
      simp only
      omega
    · exact ih _

theorem scan_growth (groups : Groups) (xs : Bytes) :
    (render (scan groups xs)).length = xs.length + added (scan groups xs) := by
  rw [exact_growth,show (scan groups xs).flatMap Chunk.data = xs from lossless _ _ _ _]

def observe (groups : Groups) (xs : Bytes) :=
  let ps := scan groups xs
  (spans .comment 0 ps, spans .interpolation 0 ps, render ps, ps.any (·.tag == .malformed))

#print axioms exact_slice
#print axioms ordered
#print axioms scan_growth
#print axioms span_iff
#print axioms kept
#print axioms protected_comments
#print axioms exact_growth
#print axioms twice
end CommentTemplates
