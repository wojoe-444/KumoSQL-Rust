import SentinelSearch

namespace Sentinel
open Sqlx List

/-- Each gap is the literal text before the next interpolation. -/
structure Edit where
  gap : Bytes
  original : Bytes
  ordinal : Nat

def source (tail : Bytes) : List Edit → Bytes
  | [] => tail
  | e :: es => e.gap ++ (e.original ++ source tail es)

def flat (tail : Bytes) : List Edit → Bytes
  | [] => tail
  | e :: es => e.gap ++ (frame (core e.ordinal) ++ flat tail es)

def keys (es : List Edit) := es.map Edit.ordinal

def allocate (src : Bytes) (start : Nat) : List (Bytes × Bytes) → List Edit
  | [] => []
  | (gap,original) :: xs =>
    let n := fresh src start
    ⟨gap,original,n⟩ :: allocate src (n+1) xs

def input (tail : Bytes) (xs : List (Bytes × Bytes)) :=
  xs.flatMap (fun p => p.1 ++ p.2) ++ tail

theorem allocated_source (tail src : Bytes) (xs : List (Bytes × Bytes)) (start : Nat) :
    source tail (allocate src start xs) = input tail xs := by
  induction xs generalizing start with
  | nil => rfl
  | cons p xs ih =>
    obtain ⟨gap,original⟩ := p
    simp [allocate, source, ih, input]

theorem allocated_keys (src : Bytes) (xs : List (Bytes × Bytes)) (start : Nat) :
    let ks := keys (allocate src start xs)
    ks.Nodup ∧ ∀ n ∈ ks, start ≤ n ∧ ¬ core n <:+: src := by
  induction xs generalizing start with
  | nil => simp [allocate,keys]
  | cons p xs ih =>
    obtain ⟨g,o⟩ := p
    let n := fresh src start
    obtain ⟨ge,free,_⟩ := fresh_spec src start
    obtain ⟨nd,bound⟩ := ih (n+1)
    change (n :: keys (allocate src (n+1) xs)).Nodup ∧
      ∀ i ∈ n :: keys (allocate src (n+1) xs), _
    refine ⟨nodup_cons.mpr ⟨fun h => ?_,nd⟩, ?_⟩
    · have := (bound n h).1
      omega
    · intro i hit
      rcases mem_cons.mp hit with rfl | h
      · exact ⟨ge,free⟩
      · obtain ⟨later,ok⟩ := bound i h
        exact ⟨Nat.le_trans ge (Nat.le_trans (Nat.le_succ _) later),ok⟩

/-- Search for the stem, decimal digits and first closing underscore.
    The second closing underscore will be checked by the full match. -/
def hit (n : Nat) (text a b : Bytes) := a ++ (core n ++ 95 :: b) = text

def located (n : Nat) (text l r : Bytes) :=
  text = l ++ (frame (core n) ++ r) ∧
    ∀ a b, hit n text a b → a = l ++ [95,95] ∧ b = 95 :: r

theorem hits (n : Nat) (es : List Edit) (pre tail : Bytes)
    (nd : (keys es).Nodup) (free : ¬ core n <:+: pre ++ source tail es) :
    (∀ a b, hit n (pre ++ flat tail es) a b → n ∈ keys es) ∧
    (n ∈ keys es → ∃ l r, located n (pre ++ flat tail es) l r) := by
  induction es generalizing pre with
  | nil =>
    refine ⟨fun a b h => False.elim (free ⟨a,95 :: b, ?_⟩), by simp [keys]⟩
    rw [append_assoc]
    exact h
  | cons e es ih =>
    let left := pre ++ e.gap
    have eq : pre ++ flat tail (e :: es) =
        left ++ (frame (core e.ordinal) ++ flat tail es) := by simp [left,flat]
    have raw : pre ++ source tail (e :: es) =
        left ++ (e.original ++ source tail es) := by simp [left,source]
    rw [raw] at free
    rw [eq]
    have noLeft : ¬ core n <:+: left := fun h => free (infix_append_of_infix_left h)
    have noRight : ¬ core n <:+: [] ++ source tail es := by
      simp only [nil_append]
      exact fun h => free (infix_append_of_infix_right (infix_append_of_infix_right h))
    change (e.ordinal :: keys es).Nodup at nd
    obtain ⟨new,rest⟩ := nodup_cons.mp nd
    obtain ⟨belongs,unique⟩ := ih [] rest noRight
    simp only [nil_append] at belongs unique
    constructor
    · intro a b h
      rcases locate h with bad | ⟨eqn,_,_⟩ | ⟨t,_,matchTail⟩
      · exact False.elim (noLeft bad)
      · exact mem_cons.mpr (.inl eqn)
      · exact mem_cons.mpr (.inr (belongs t b matchTail))
    · intro member
      rcases mem_cons.mp member with head | later
      · subst n
        refine ⟨left,flat tail es,rfl,?_⟩
        intro a b h
        rcases locate h with bad | ⟨_,pa,pb⟩ | ⟨t,_,ht⟩
        · exact False.elim (noLeft bad)
        · exact ⟨pa,pb⟩
        · exact False.elim (new (belongs t _ ht))
      · obtain ⟨l,r,u⟩ := unique later
        let p := left ++ frame (core e.ordinal)
        refine ⟨p ++ l,r,by simp [p,u.1],?_⟩
        intro a b h
        rcases locate h with bad | ⟨same,_,_⟩ | ⟨t,pa,ht⟩
        · exact False.elim (noLeft bad)
        · exact False.elim (new (same ▸ later))
        · obtain ⟨pt,pb⟩ := u.2 t b ht
          exact ⟨by simp [pa, pt, p],pb⟩

theorem exact_match {n : Nat} {text l r : Bytes} (whereAt : located n text l r) :
    uniqueAt (frame (core n)) text l r := by
  refine ⟨whereAt.1,fun a b eq => ?_⟩
  have h : hit n text (a ++ [95,95]) (95 :: b) := by
    simp [hit,eq,frame]
  obtain ⟨ha,hb⟩ := whereAt.2 _ _ h
  exact ⟨append_cancel_right ha,(cons.inj hb).2⟩

def table (es : List Edit) : Table := es.map fun e => (frame (core e.ordinal), e.original)

/-- Check the count on the input and replace on the evolving string. -/
def undo (masked text : Bytes) : Table → Option Bytes
  | [] => some text
  | (k,orig) :: rest => do
    let _ ← once k masked
    let (l,r) ← once k text
    undo masked (l ++ (orig ++ r)) rest

theorem restore_step (es : List Edit) (pre tail initial : Bytes)
    (nd : (keys es).Nodup)
    (freshness : ∀ n ∈ keys es, ¬ core n <:+: pre ++ source tail es)
    (counts : ∀ n ∈ keys es, ∃ a b, located n initial a b) :
    undo initial (pre ++ flat tail es) (table es) = some (pre ++ source tail es) := by
  induction es generalizing pre with
  | nil => rfl
  | cons e es ih =>
    have mem : e.ordinal ∈ keys (e :: es) := .head _
    have existsHere := (hits e.ordinal _ pre tail nd (freshness _ mem)).2 mem
    obtain ⟨a,b,here⟩ := existsHere
    obtain ⟨l,r,cnt⟩ := counts _ mem
    have eq : pre ++ flat tail (e :: es) =
        (pre ++ e.gap) ++ (frame (core e.ordinal) ++ flat tail es) := by simp [flat]
    have nonempty : frame (core e.ordinal) ≠ [] := by simp [frame]
    have prior := once_unique _ _ _ _ nonempty (exact_match cnt)
    have current := once_unique _ _ _ _ nonempty (exact_match here)
    obtain ⟨ha,hb⟩ := (exact_match here).2 _ _ eq
    subst a b
    have smaller := ih (pre ++ (e.gap ++ e.original)) (nodup_cons.mp nd).2
      (by
        intro n later
        simpa [source] using freshness n (.tail _ later))
      (fun n later => counts n (.tail _ later))
    change undo initial _ ((frame (core e.ordinal), e.original) :: table es) = _
    rw [undo, prior, current]
    simpa [source] using smaller

theorem round_trip (xs : List (Bytes × Bytes)) (tail : Bytes) :
    let src := input tail xs
    let es := allocate src 0 xs
    undo (flat tail es) (flat tail es) (table es) = some src := by
  let src := input tail xs
  let es := allocate src 0 xs
  have eq : source tail es = src := allocated_source _ _ _ _
  obtain ⟨nd,bounds⟩ := allocated_keys src xs 0
  have free (n : Nat) (mem : n ∈ keys es) : ¬ core n <:+: [] ++ source tail es := by
    rw [nil_append,eq]
    exact (bounds n mem).2
  have count (n : Nat) (mem : n ∈ keys es) : ∃ a b, located n (flat tail es) a b :=
    (hits n es [] tail nd (free n mem)).2 mem
  exact (restore_step es [] tail _ nd free count).trans (congrArg some eq)

#print axioms hits
#print axioms round_trip
end Sentinel
