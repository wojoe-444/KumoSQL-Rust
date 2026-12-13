/- A small checker for the propositional part of logic.rs.
   Atoms are uninterpreted. No theory pruning or solver verdict is trusted. -/
namespace BoolCertificate

inductive Formula where
  | const (value : Bool)
  | lit (id : Nat) (sign : Bool)
  | both (left right : Formula)
  | either (left right : Formula)

abbrev Assignment := Nat → Option Bool
abbrev Model := Nat → Bool

def Formula.value (m : Model) : Formula → Bool
  | .const b => b
  | .lit i s => m i == s
  | .both p q => value m p && value m q
  | .either p q => value m p || value m q

/-- Searching a partial assignment can already decide a conjunction
    with a false child or a disjunction with a true child. -/
def combine (decisive : Bool) (x y : Option Bool) : Option Bool :=
  if x == some decisive || y == some decisive then some decisive
  else if x.isSome && y.isSome then some (!decisive) else none

def Formula.reduce (a : Assignment) : Formula → Option Bool
  | .const b => some b
  | .lit i s => (a i).map (· == s)
  | .both p q => combine false (reduce a p) (reduce a q)
  | .either p q => combine true (reduce a p) (reduce a q)

def Compatible (m : Model) (a : Assignment) :=
  ∀ i v, a i = some v → m i = v

private theorem decisive_correct (d : Bool) (x y : Option Bool) (p q : Bool)
    (l : ∀ b, x = some b → p = b) (r : ∀ b, y = some b → q = b) :
    ∀ b, combine d x y = some b → (if d then p || q else p && q) = b := by
  cases d <;> rcases x with _ | (_ | _) <;> rcases y with _ | (_ | _) <;>
    simp_all [combine]

theorem partial_sound (f : Formula) (a : Assignment) (m : Model) (h : Compatible m a) :
    ∀ b, f.reduce a = some b → f.value m = b := by
  induction f with
  | const b => simp [Formula.reduce, Formula.value]
  | lit i s =>
    cases hi : a i with
    | none => simp [Formula.reduce, hi]
    | some v => simp [Formula.reduce, hi, Formula.value, h i v hi]
  | both p q l r => exact decisive_correct false _ _ _ _ l r
  | either p q l r => exact decisive_correct true _ _ _ _ l r

/-- A split proves both branches impossible. The variable order comes
    from the producer and may differ between paths. -/
inductive Tree where
  | closed
  | split (id : Nat) (yes no : Tree)

def bind (a : Assignment) (i : Nat) (b : Bool) : Assignment :=
  fun j => if j = i then some b else a j

def verify (f : Formula) (a : Assignment) : Tree → Bool
  | .closed => f.reduce a == some false
  | .split i yes no =>
    verify f (bind a i true) yes && verify f (bind a i false) no

theorem verify_sound (f : Formula) (tree : Tree) (a : Assignment) (ok : verify f a tree = true)
    (m : Model) (h : Compatible m a) : f.value m = false := by
  induction tree generalizing a with
  | closed =>
    exact partial_sound f a m h false (by simpa [verify] using ok)
  | split i yes no ly ln =>
    have extend : Compatible m (bind a i (m i)) := by
      intro j v hj
      by_cases e : j = i
      · subst j; simpa [bind] using hj
      · exact h j v (by simpa [bind, e] using hj)
    simp only [verify, Bool.and_eq_true] at ok
    cases hi : m i with
    | true => exact ly _ ok.1 (by simpa [hi] using extend)
    | false => exact ln _ ok.2 (by simpa [hi] using extend)

theorem unsatisfiable (f : Formula) (tree : Tree)
    (ok : verify f (fun _ => none) tree = true) (m : Model) : f.value m = false :=
  verify_sound f tree _ ok m (by simp [Compatible])

-- A live branch or an unresolved leaf cannot certify a proof.
example : verify (.lit 0 true) (fun _ => none) .closed = false := by decide
example : verify (.lit 0 true) (fun _ => none) (.split 0 .closed .closed) = false := by decide

#print axioms partial_sound
#print axioms verify_sound
#print axioms unsatisfiable
end BoolCertificate
