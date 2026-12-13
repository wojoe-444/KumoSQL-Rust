import RustReadonly

namespace RustReadonly

def StartsQuery (stmt : Tokens) : Prop :=
  ∃ opens t rest, stmt = opens ++ t :: rest ∧
    (∀ x ∈ opens, symbol x "(" = true) ∧
    t.kind = .word ∧ (t.text.toUpper = "SELECT" ∨ t.text.toUpper = "WITH")

def One (ts stmt : Tokens) : Prop :=
  (∀ t ∈ stmt, symbol t ";" = false) ∧
  (∃ tail, ts = stmt ++ tail ∧ ∀ t ∈ tail, symbol t ";" = true) ∧
  StartsQuery stmt

theorem single_iff (ts stmt : Tokens) :
    singleQuery ts = some stmt ↔ One ts stmt := by
  have splitAt (xs : Tokens) :
      ∀ t ∈ xs.takeWhile beforeEnd, symbol t ";" = false := by
    induction xs with
    | nil => simp
    | cons t xs ih =>
      by_cases h : beforeEnd t = true
      · simpa [List.takeWhile_cons_of_pos h, show symbol t ";" = false by simpa [beforeEnd] using h] using ih
      · simp [List.takeWhile_cons_of_neg h]
  have parts : singleQuery ts = some stmt ↔
      (∀ t ∈ ts.dropWhile beforeEnd, symbol t ";" = true) ∧
      ts.takeWhile beforeEnd = stmt ∧ StartsQuery stmt := by
    simp only [singleQuery]
    split
    · next h =>
      obtain ⟨x,mem,bad⟩ := List.any_eq_true.mp h
      simp only [reduceCtorEq, false_iff]
      intro both
      simp [both.1 x mem] at bad
    · next h =>
      have ok : ∀ t ∈ ts.dropWhile beforeEnd, symbol t ";" = true := by
        simpa [List.any_eq_true] using h
      rw [and_iff_right ok]
      simp only [Option.bind_eq_bind, Option.bind_eq_some_iff]
      constructor
      · rintro ⟨first,found,eq⟩
        obtain ⟨_,pre,post,shape,opening⟩ := List.find?_eq_some_iff_append.mp found
        split at eq
        · next head =>
          obtain rfl := Option.some.inj eq
          refine ⟨rfl,pre,first,post,shape,by simpa using opening,?_⟩
          simp [word] at head
          grind
        · contradiction
      · rintro ⟨rfl,pre,t,post,eq,parens,kind,kw⟩
        refine ⟨t,List.find?_eq_some_iff_append.mpr ⟨by simp [symbol,kind],
          pre,post,eq,by simpa using parens⟩,?_⟩
        simp [word,kind,kw]
  rw [parts]
  constructor
  · rintro ⟨ok,rfl,head⟩
    exact ⟨splitAt _,⟨_,List.takeWhile_append_dropWhile.symm,ok⟩,head⟩
  · rintro ⟨no,⟨tail,rfl,all⟩,head⟩
    have keep : ∀ t ∈ stmt, beforeEnd t = true := by simpa [beforeEnd] using no
    rw [List.takeWhile_append_of_pos keep,List.dropWhile_append_of_pos keep]
    cases tail with
    | nil => simp [head]
    | cons x xs =>
      have stop : ¬ beforeEnd x = true := by simp [beforeEnd,all x (by simp)]
      rw [List.takeWhile_cons_of_neg stop,List.dropWhile_cons_of_neg stop,List.append_nil]
      exact ⟨all,rfl,head⟩

/-- Independent policy for an unquoted word outside a dotted path. -/
def Legal (prev : Option Token) (t : Token) (next : Option Token) : Prop :=
  t.kind = .word → prev.any (fun p => symbol p ".") = false →
    t.text.toUpper ∉ ["INTO","CREATE","MERGE","SET","ASSERT_ROWS_MODIFIED"] ∧
    (t.text.toUpper = "FOR" → ∀ n, next = some n → n.kind = .word →
      n.text.toUpper ≠ "UPDATE" ∧ n.text.toUpper ≠ "SHARE")

theorem token_iff (prev : Option Token) (t : Token) (next : Option Token) :
    permitsToken prev t next = true ↔ Legal prev t next := by
  by_cases k : t.kind = .word
  · cases dot : prev.any (fun p => symbol p ".") <;>
      simp [Legal,permitsToken,k,dot,forbidden,Option.any_eq_true,word] <;> grind
  · simp [Legal,permitsToken,k]

theorem scan_iff (ts : Tokens) (prev : Option Token) :
    scan prev ts = true ↔ ∀ pre t post, ts = pre ++ t :: post →
      Legal (pre.getLast?.or prev) t post.head? := by
  induction ts generalizing prev with
  | nil => simp [scan]
  | cons x xs ih =>
    rw [scan,Bool.and_eq_true,token_iff,ih]
    have last (pre : Tokens) :
        (x :: pre).getLast?.or prev = pre.getLast?.or (some x) := by
      rw [List.getLast?_cons]
      cases pre.getLast? <;> rfl
    constructor
    · rintro ⟨head,tail⟩ (_ | ⟨y,ys⟩) t post eq
      · cases eq
        exact head
      · obtain ⟨rfl,rest⟩ := List.cons.inj eq
        rw [last]
        exact tail ys t post rest
    · intro h
      refine ⟨h [] x xs rfl,fun pre t post eq => ?_⟩
      rw [← last]
      exact h (x :: pre) t post (by simp [eq])

theorem warehouse_iff (chars limit : Nat) (nonblank : Bool) (lexed : Option Tokens) :
    warehouse chars limit nonblank lexed = true ↔
      nonblank = true ∧ chars ≤ limit ∧ ∃ ts stmt, lexed = some ts ∧ One ts stmt ∧
        ∀ pre t post, stmt = pre ++ t :: post → Legal pre.getLast? t post.head? := by
  simp [warehouse,Option.any_eq_true,Option.bind_eq_some_iff,single_iff,scan_iff]
  grind

#print axioms single_iff
#print axioms token_iff
#print axioms scan_iff
#print axioms warehouse_iff
end RustReadonly
