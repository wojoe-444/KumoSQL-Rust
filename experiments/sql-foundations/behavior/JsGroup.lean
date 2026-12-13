/- Delimiter recognition after the JavaScript lexer has skipped trivia and
   reduced each string, template and regular expression to one token. -/
namespace JsGroup

inductive Kind where
  | brace | bracket | paren
  deriving DecidableEq, Repr

inductive Token where
  | beginGroup (k : Kind)
  | finish (k : Kind)
  | atom
  deriving DecidableEq, Repr

open Token
abbrev Stream := List Token

/-- An independent grammar for a balanced sequence. -/
inductive Balanced : Stream → Prop where
  | empty : Balanced []
  | plain {xs} : Balanced xs → Balanced (atom :: xs)
  | pair (k : Kind) {xs ys} : Balanced xs → Balanced ys →
      Balanced (beginGroup k :: (xs ++ finish k :: ys))

/-- The remaining input when all pending closers have been read. -/
def run : List Kind → Stream → Option Stream
  | [], xs => some xs
  | _ :: _, [] => none
  | k :: ks, atom :: xs => run (k :: ks) xs
  | k :: ks, beginGroup j :: xs => run (j :: k :: ks) xs
  | k :: ks, finish j :: xs => if k = j then run ks xs else none

def group : Stream → Option Stream
  | beginGroup k :: xs => run [k] xs
  | _ => none

theorem skip {xs : Stream} (ok : Balanced xs) (k : Kind) (ks : List Kind) (tail : Stream) :
    run (k :: ks) (xs ++ tail) = run (k :: ks) tail := by
  induction ok generalizing k ks tail with
  | empty => rfl
  | plain _ ih => rw [List.cons_append,run,ih]
  | pair j _ _ inner later =>
    rw [List.cons_append,List.append_assoc,run,inner,List.cons_append,run,
      if_pos rfl,later]

theorem decompose (xs : Stream) (k : Kind) (ks : List Kind) (rest : Stream)
    (ok : run (k :: ks) xs = some rest) :
    ∃ body tail, Balanced body ∧ xs = body ++ finish k :: tail ∧ run ks tail = some rest := by
  cases xs with
  | nil => contradiction
  | cons t xs =>
    cases t with
    | atom =>
      obtain ⟨body,tail,good,eq,result⟩ := decompose xs k ks rest ok
      exact ⟨atom :: body,tail,.plain good,by rw [eq]; rfl,result⟩
    | finish j =>
      rw [run] at ok
      split at ok
      · rename_i eq
        exact ⟨[],xs,.empty,by rw [eq]; rfl,ok⟩
      · contradiction
    | beginGroup j =>
      obtain ⟨body,tail,good,eq,result⟩ := decompose xs j (k :: ks) rest ok
      have shorter : tail.length < (beginGroup j :: xs).length := by simp [eq]; omega
      obtain ⟨more,last,balanced,next,done⟩ := decompose tail k ks rest result
      exact ⟨beginGroup j :: (body ++ finish j :: more), last, .pair j good balanced,
        by simp [eq,next], done⟩
termination_by xs.length
decreasing_by all_goals simp_all only [List.length_cons] <;> omega

theorem group_iff (xs rest : Stream) :
    group xs = some rest ↔ ∃ k body, Balanced body ∧
      xs = beginGroup k :: (body ++ finish k :: rest) := by
  constructor
  · intro h
    match xs with
    | [] | .atom :: _ | .finish _ :: _ => contradiction
    | .beginGroup k :: tail =>
      obtain ⟨body,t,good,eq,done⟩ := decompose tail k [] rest h
      have same : t = rest := by simpa [run] using done
      exact ⟨k,body,good,by rw [eq,same]⟩
  · rintro ⟨k,body,good,rfl⟩
    rw [group,skip good,run,if_pos rfl,run]

theorem append {xs ys : Stream} (a : Balanced xs) (b : Balanced ys) : Balanced (xs ++ ys) := by
  induction a with
  | empty => exact b
  | plain _ ih => exact .plain ih
  | pair k inner _ _ ih =>
    rw [List.cons_append,List.append_assoc,List.cons_append]
    exact .pair k inner ih

theorem unique {xs a b : Stream} {i j : Kind} {u v : Stream}
    (first : xs = beginGroup i :: (u ++ finish i :: a)) (good : Balanced u)
    (second : xs = beginGroup j :: (v ++ finish j :: b)) (other : Balanced v) :
    a = b ∧ i = j ∧ u = v := by
  have h := (group_iff xs a).mpr ⟨i,u,good,first⟩
  have h' := (group_iff xs b).mpr ⟨j,v,other,second⟩
  obtain rfl := Option.some.inj (h.symm.trans h')
  have eq := first.symm.trans second
  simp at eq
  obtain ⟨rfl,h⟩ := eq
  exact ⟨rfl,rfl,List.append_cancel_right h⟩

theorem mismatched (i j : Kind) (ne : i ≠ j) {body : Stream} (ok : Balanced body)
    (rest : Stream) : group (beginGroup i :: (body ++ finish j :: rest)) = none := by
  rw [group,skip ok,run,if_neg ne]

theorem missing (i : Kind) {body : Stream} (ok : Balanced body) :
    group (beginGroup i :: body) = none := by
  simpa [group,run] using skip ok i [] []

/-- Width includes the trivia skipped before a token. The opening delimiter
    starts at the supplied byte offset and occupies one byte. -/
abbrev Pieces := List (Token × Nat)

def endPos (start : Nat) (xs : Pieces) : Option Nat := do
  let rest ← group (xs.map Prod.fst)
  return start + ((xs.take (xs.length - rest.length)).map Prod.snd).sum

theorem exact_end (start : Nat) (k : Kind) (body tail : Pieces) (closing : Nat)
    (ok : Balanced (body.map Prod.fst)) :
    endPos start ((beginGroup k,1) :: (body ++ (finish k,closing) :: tail)) =
      some (start + 1 + (body.map Prod.snd).sum + closing) := by
  have groupEnd := (group_iff _ (tail.map Prod.fst)).mpr
    ⟨k,body.map Prod.fst,ok,rfl⟩
  have len : body.length + (tail.length + 1) + 1 - tail.length = (body.length+2) := by omega
  simp only [endPos,List.map_cons,List.map_append,groupEnd,List.length_cons,List.length_append,
    Option.bind_eq_bind,Option.bind_some,List.length_map,len]
  simp [List.take_append, Nat.add_assoc, Nat.add_comm, Nat.add_left_comm]
  rw [List.take_of_length_le (by simp)]

#print axioms group_iff
#print axioms exact_end
end JsGroup
