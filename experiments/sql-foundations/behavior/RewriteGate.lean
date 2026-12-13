import ScriptSkeleton

/- Conditions for accepting SQL and SQLX in verify_sql and verify_sqlx.
   IDs are equivalence classes under the respective Rust equalities.
   Proof search, parsing and masks are explicit inputs. -/
namespace RewriteGate

def paired {α : Type} (check : α → α → Bool) (xs ys : List α) :=
  xs.length == ys.length && (xs.zip ys).all (fun (x,y) => check x y)

theorem paired_iff {α : Type} {check : α → α → Bool} {xs ys : List α} :
    paired check xs ys = true ↔
    xs.length = ys.length ∧ ∀ x y, (x,y) ∈ xs.zip ys → check x y = true := by
  simp [paired,List.all_eq_true]

theorem project {α β : Type} {check : α → α → Bool} {xs ys : List α} (f : α → β)
    (same : ∀ x y, check x y = true → f x = f y)
    (ok : paired check xs ys = true) : xs.map f = ys.map f := by
  obtain ⟨len,pairs⟩ := paired_iff.mp ok
  calc
    _ = ((xs.zip ys).map Prod.fst).map f := by rw [List.map_fst_zip (Nat.le_of_eq len)]
    _ = ((xs.zip ys).map Prod.snd).map f := by
      rw [List.map_map,List.map_map]
      apply List.map_congr_left
      intro p h
      exact same _ _ (pairs p.1 p.2 h)
    _ = _ := by rw [List.map_snd_zip (Nat.le_of_eq len.symm)]

abbrev Proof := Nat → Nat → Bool

structure Query where
  id : Nat
  order : Nat
  known : Bool

structure Statement where
  shell : Nat
  query : Option Query

def queries (prove : Proof) (a b : Query) :=
  a.id == b.id || (a.known && b.known && a.order == b.order && prove a.id b.id)

def statements (prove : Proof) (x y : Statement) :=
  x.shell == y.shell &&
    match x.query, y.query with
    | some a, some b => queries prove a b
    | _, _ => true

structure Parsed where
  body : List Statement
  script : Bool
  skeleton : List (Option Nat)

def sql (layout routines : Bool) (prove : Proof) (left right : Option Parsed) :=
  layout || match left, right with
    | some x, some y =>
      routines && (!(x.script || y.script) || x.skeleton == y.skeleton) &&
        paired (statements prove) x.body y.body
    | _, _ => false

theorem changed_query {prove : Proof} {x y : Query} (diff : x.id ≠ y.id) :
    queries prove x y = true ↔
    x.known = true ∧ y.known = true ∧ x.order = y.order ∧ prove x.id y.id = true := by
  simp [queries,diff,and_assoc]

theorem parsed {routines : Bool} {prove : Proof} {a b : Option Parsed}
    (ok : sql false routines prove a b = true) :
    ∃ x y, a = some x ∧ b = some y ∧ routines = true ∧
      ((x.script || y.script) = true → x.skeleton = y.skeleton) ∧
      paired (statements prove) x.body y.body = true := by
  cases a <;> cases b <;> simp [sql] at ok ⊢
  grind

theorem script_tokens {routines : Bool} {prove : Proof} {a b : Parsed}
    (ok : sql false routines prove (some a) (some b) = true)
    (script : (a.script || b.script) = true)
    {rs ss : List ScriptSkeleton.Span} {ts us : List ScriptSkeleton.Token}
    (left : a.skeleton = ScriptSkeleton.skeleton rs ts)
    (right : b.skeleton = ScriptSkeleton.skeleton ss us) :
    ScriptSkeleton.retained rs ts = ScriptSkeleton.retained ss us := by
  obtain ⟨_,_,e,f,_,same,_⟩ := parsed ok
  cases e
  cases f
  apply ScriptSkeleton.same_outside
  rw [← left,← right,same script]

theorem shells {routines : Bool} {prove : Proof} {a b : Parsed}
    (ok : sql false routines prove (some a) (some b) = true) :
    a.body.map Statement.shell = b.body.map Statement.shell := by
  obtain ⟨_,_,h,k,_,_,pairs⟩ := parsed ok
  cases h
  cases k
  exact project _ (fun x y eq => beq_iff_eq.mp (Bool.and_eq_true_iff.mp eq).1) pairs

theorem ordered {routines : Bool} {prove : Proof} {a b : Parsed}
    (ok : sql false routines prove (some a) (some b) = true)
    {x y : Statement} (pair : (x,y) ∈ a.body.zip b.body)
    {q r : Query} (l : x.query = some q) (h : y.query = some r) (diff : q.id ≠ r.id) :
    q.order = r.order ∧ prove q.id r.id = true := by
  obtain ⟨_,_,e,f,_,_,pairs⟩ := parsed ok
  cases e
  cases f
  have eq := (paired_iff.mp pairs).2 x y pair
  simp only [statements,l,h,Bool.and_eq_true] at eq
  exact ((changed_query diff).mp eq.2).2.2

/-- None for the SQL section kind. Blocks have a kind ID including any
    input name. A mask ID identifies the masked and source texts together
    and exists only for successful, static masking. -/
structure Section where
  kind : Option Nat
  text : Nat
  blank : Bool
  mask : Option Nat

def checkSection (checkSql : Proof) (x y : Section) :=
  x.kind == y.kind &&
    if x.kind.isSome then x.text == y.text
    else x.text == y.text || (x.blank && y.blank) ||
      match x.mask, y.mask with
      | some a, some b => checkSql a b
      | _, _ => false

def sqlx (checkSql : Proof) (left right : Option (List Section)) :=
  match left, right with
  | some xs, some ys => paired (checkSection checkSql) xs ys
  | _, _ => false

def block (s : Section) := s.kind.map (fun k => (k,s.text))

theorem blocks {checkSql : Proof} {xs ys : List Section}
    (ok : sqlx checkSql (some xs) (some ys) = true) :
    xs.map block = ys.map block := by
  apply project block (check := checkSection checkSql) _ ok
  intro x y h
  have k : x.kind = y.kind := beq_iff_eq.mp (Bool.and_eq_true_iff.mp h).1
  cases e : x.kind <;> simp [checkSection,block,← k,e] at h ⊢
  exact h

theorem static_change {checkSql : Proof} {xs ys : List Section}
    (ok : sqlx checkSql (some xs) (some ys) = true)
    {x y : Section} (pair : (x,y) ∈ xs.zip ys)
    (diff : x.text ≠ y.text) (meaningful : ¬ (x.blank = true ∧ y.blank = true)) :
    x.kind = none ∧ y.kind = none ∧
    ∃ a b, x.mask = some a ∧ y.mask = some b ∧ checkSql a b = true := by
  have h := (paired_iff.mp (show paired (checkSection checkSql) xs ys = true from ok)).2 x y pair
  have k : x.kind = y.kind := beq_iff_eq.mp (Bool.and_eq_true_iff.mp h).1
  cases e : x.kind <;> simp [checkSection,← k,e,diff,meaningful] at h ⊢
  cases ex : x.mask <;> cases ey : y.mask <;> simp [ex,ey] at h ⊢
  exact h

#print axioms script_tokens
#print axioms parsed
#print axioms shells
#print axioms ordered
#print axioms blocks
#print axioms static_change
end RewriteGate
