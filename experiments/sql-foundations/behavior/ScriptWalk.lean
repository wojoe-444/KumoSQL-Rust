import ScriptLines

/- Branches of a ScriptNode are visited in sequence. An edge carries the
   control kind and zero-based branch index. Name zero is the empty name. -/
namespace ScriptWalk
open ScriptLines

inductive Kind where
  | beginBlock | procedure (name : Nat)
  | ifBlock | whileLoop | loop | forLoop | repeatLoop | caseBlock
  deriving DecidableEq

abbrev Span := Nat × Nat
abbrev Edge := Kind × Nat
abbrev Path := List Edge

inductive Script where
  | empty
  | stmt (start stop : Nat)
  | seq (left right : Script)
  | branch (k : Kind) (i : Nat) (body : Script)

structure Row where
  span : Span
  line : Nat
  conditional : Bool
  owner : Nat
  deriving DecidableEq

def gated : Kind → Nat → Bool
  | .beginBlock, i | .procedure _, i => decide (0 < i)
  | _, _ => true

def nameOf : Kind → Nat
  | .procedure name => name
  | _ => 0

def inheritName (outer inner : Nat) := if outer = 0 then inner else outer

/-- The traversal passes context down the tree and restores the parent's
    parameters for the next sibling. -/
def walk (breaks : List Nat) (conditional : Bool) (owner : Nat) : Script → List Row
  | .empty => []
  | .stmt a b => [⟨(a,b),lineAt breaks a,conditional,owner⟩]
  | .seq x y => walk breaks conditional owner x ++ walk breaks conditional owner y
  | .branch k i body =>
    walk breaks (conditional || gated k i) (inheritName owner (nameOf k)) body

def split (breaks : List Nat) := walk breaks false 0

/-- Enumerate leaves with their complete outermost-first ancestor paths. -/
def paths : Script → List (Path × Span)
  | .empty => []
  | .stmt a b => [([],(a,b))]
  | .seq x y => paths x ++ paths y
  | .branch k i body => (paths body).map fun (p,s) => ((k,i) :: p,s)

def ownerOn (p : Path) : Nat :=
  ((p.map (fun e => nameOf e.1)).find? (· != 0)).getD 0

def conditionalOn (p : Path) := p.any fun e => gated e.1 e.2

def describe (breaks : List Nat) (c : Bool) (n : Nat) (leaf : Path × Span) : Row :=
  ⟨leaf.2,lineAt breaks leaf.2.1,c || conditionalOn leaf.1,inheritName n (ownerOn leaf.1)⟩

theorem owner_cons (k : Kind) (i : Nat) (p : Path) :
    ownerOn ((k,i) :: p) = inheritName (nameOf k) (ownerOn p) := by
  by_cases h : nameOf k = 0 <;> simp [ownerOn,inheritName,h]

theorem descend (bs : List Nat) (c : Bool) (n : Nat) (k : Kind) (i : Nat)
    (p : Path) (s : Span) :
    describe bs c n ((k,i) :: p,s) =
      describe bs (c || gated k i) (inheritName n (nameOf k)) (p,s) := by
  by_cases h : n = 0 <;> simp [describe,owner_cons,conditionalOn,Bool.or_assoc,inheritName,h]

theorem context (t : Script) (bs : List Nat) (c : Bool) (n : Nat) :
    walk bs c n t = (paths t).map (describe bs c n) := by
  induction t generalizing c n with
  | empty => rfl
  | stmt a b =>
    by_cases h : n = 0 <;> simp [walk,paths,describe,conditionalOn,inheritName,h,ownerOn]
  | seq x y ih jh => simp [walk,paths,ih,jh]
  | branch k i b ih =>
    rw [walk,ih,paths,List.map_map]
    apply List.map_congr_left
    intro leaf _
    exact (descend bs c n k i leaf.1 leaf.2).symm

theorem output (bs : List Nat) (t : Script) :
    split bs t = (paths t).map (fun (p,s) => Row.mk s (lineAt bs s.1) (conditionalOn p) (ownerOn p)) := by
  simp [split,context,describe,inheritName]

theorem path_flags (p : Path) :
    conditionalOn p = true ↔ ∃ k i, (k,i) ∈ p ∧ gated k i = true := by
  simp [conditionalOn,List.any_eq_true]

theorem first_owner (p q : Path) (name i : Nat)
    (noneBefore : ∀ e ∈ p, nameOf e.1 = 0) (named : name ≠ 0) :
    ownerOn (p ++ (.procedure name,i) :: q) = name := by
  induction p with
  | nil => simp [owner_cons,nameOf,inheritName,named]
  | cons e p ih =>
    rcases e with ⟨k,j⟩
    have h : nameOf k = 0 := noneBefore (k,j) (by simp)
    rw [List.cons_append,owner_cons,h]
    exact ih (fun x hx => noneBefore x (List.mem_cons_of_mem _ hx))

def leaves : Script → List Span
  | .empty => []
  | .stmt a b => [(a,b)]
  | .seq x y => leaves x ++ leaves y
  | .branch _ _ b => leaves b

theorem order (t : Script) (bs : List Nat) (c : Bool) (n : Nat) :
    (walk bs c n t).map Row.span = leaves t := by
  induction t generalizing c n with
  | empty | stmt => rfl
  | seq x y ih jh => rw [walk,List.map_append,ih,jh,leaves]
  | branch k i b ih => exact ih _ _

theorem count (t : Script) (bs : List Nat) :
    (split bs t).length = (leaves t).length := by
  rw [← order t bs false 0,List.length_map]
  rfl

theorem at_row (bs : List Nat) (t : Script) (r : Row) (mem : r ∈ split bs t) :
    r.line = lineAt bs r.span.1 ∧ 1 ≤ r.line ∧ r.line ≤ bs.length + 1 := by
  rw [output,List.mem_map] at mem
  obtain ⟨⟨p,s⟩,_,rfl⟩ := mem
  exact ⟨rfl,bounds _ _⟩

theorem line_order (bs : List Nat) (t : Script)
    (h : (leaves t).Pairwise (fun x y => x.1 ≤ y.1)) :
    (split bs t).Pairwise (fun x y => x.line ≤ y.line) := by
  rw [← order t bs false 0,List.pairwise_map] at h
  apply List.Pairwise.imp_of_mem _ h
  intro x y hx hy le
  rw [(at_row bs t x hx).1,(at_row bs t y hy).1]
  exact monotone _ le

#print axioms output
#print axioms first_owner
#print axioms order
#print axioms line_order
end ScriptWalk
