import Rows
import GuardedErrors

namespace Foundation.Pushdown

open JoinTrial.GuardedErrors

variable {Child Parent Output Attribute : Type}
variable (block : Child → List (Joined Child Parent))
variable (origin : ∀ child, ∀ row ∈ block child, row.1 = child)
variable (observe : Joined Child Parent → Output) (children : List Child)

def pre (pred : Child → Eval) :=
  (whereBag pred children).map fun rows => (rows.flatMap block).map observe

def post (pred : Child → Eval) :=
  (whereBag (fun row => pred row.1) (children.flatMap block)).map (List.map observe)

include origin in
theorem kept (pred : Child → Eval) :
    (children.flatMap block).filter (fun row => keeps (pred row.1)) =
      (children.filter (fun child => keeps (pred child))).flatMap block := by
  induction children with
  | nil => rfl
  | cons child rest ih =>
    have constant : (block child).filter (fun row => keeps (pred row.1)) =
        (block child).filter (fun _ => keeps (pred child)) := by
      apply List.filter_congr
      intro row member
      rw [origin child row member]
    cases test : keeps (pred child) <;>
      simp [List.filter_append, constant, test, ih]

include origin in
theorem fixed (pred : Child → Eval) :
    SameBag (pre block observe children pred) (post block observe children pred) ↔
      (Fails pred children → ∃ child ∈ children, pred child = none ∧ block child ≠ []) := by
  have errors : Fails (fun row => pred row.1) (children.flatMap block) ↔
      ∃ child ∈ children, pred child = none ∧ block child ≠ [] := by
    rw [fails_iff]
    constructor
    · rintro ⟨row, member, error⟩
      obtain ⟨child, inside, hit⟩ := List.mem_flatMap.mp member
      rw [origin child row hit] at error
      exact ⟨child, inside, error, List.ne_nil_of_mem hit⟩
    · rintro ⟨child, inside, error, nonempty⟩
      obtain ⟨row, hit⟩ := List.exists_mem_of_ne_nil _ nonempty
      exact ⟨row, List.mem_flatMap.mpr ⟨child, inside, hit⟩, by rwa [origin child row hit]⟩
  unfold pre post whereBag
  rw [kept block origin children pred, ← errors]
  by_cases failed : Fails (fun row => pred row.1) (children.flatMap block)
  · obtain ⟨child, inside, error, _⟩ := errors.mp failed
    have abort := (fails_iff pred children).mpr ⟨child, inside, error⟩
    rw [if_pos abort, if_pos failed]
    exact iff_of_true trivial (fun _ => failed)
  · rw [if_neg failed]
    by_cases abort : Fails pred children
    · rw [if_pos abort]
      exact iff_of_false id (fun implies => failed (implies abort))
    · rw [if_neg abort]
      exact iff_of_true (List.Perm.refl _) (fun error => (abort error).elim)

include origin in
theorem universal (readAttr : Child → Attribute) :
    (∀ pred : Attribute → Eval, SameBag (pre block observe children (pred ∘ readAttr))
      (post block observe children (pred ∘ readAttr))) ↔
    ∀ child ∈ children, ∃ other ∈ children,
      readAttr other = readAttr child ∧ block other ≠ [] := by
  classical
  simp only [fixed block origin, fails_iff, Function.comp_apply]
  constructor
  · intro valid child inside
    obtain ⟨other, member, error, hit⟩ := valid
      (fun attr => if attr = readAttr child then none else some .isFalse)
      ⟨child, inside, by simp⟩
    exact ⟨other, member, by simpa using error, hit⟩
  · rintro covered pred ⟨child, inside, error⟩
    obtain ⟨other, member, same, hit⟩ := covered child inside
    exact ⟨other, member, by rwa [same], hit⟩

section Search

variable [DecidableEq Attribute] (readAttr : Child → Attribute)

def represented (child : Child) : Bool :=
  children.any fun other => decide (readAttr other = readAttr child) && !(block other).isEmpty

theorem represented_iff (child : Child) :
    represented block children readAttr child = true ↔
      ∃ other ∈ children, readAttr other = readAttr child ∧ block other ≠ [] := by
  simp [represented, List.any_eq_true]

def missing := children.find? fun child => !(represented block children readAttr child)

def isolate (child : Child) (attr : Attribute) : Eval :=
  if attr = readAttr child then none else some .isFalse

include origin in
theorem missing_none :
    missing block children readAttr = none ↔
      ∀ pred : Attribute → Eval, SameBag (pre block observe children (pred ∘ readAttr))
        (post block observe children (pred ∘ readAttr)) := by
  rw [universal block origin observe children readAttr]
  simp [missing, List.find?_eq_none, represented_iff]

include origin in
theorem missing_some {child : Child} (found : missing block children readAttr = some child) :
    ¬ SameBag (pre block observe children (isolate readAttr child ∘ readAttr))
      (post block observe children (isolate readAttr child ∘ readAttr)) := by
  rw [fixed block origin]
  intro safe
  have inside := List.mem_of_find?_eq_some found
  obtain ⟨other, member, error, hit⟩ := safe
    ((fails_iff _ _).mpr ⟨child, inside, by simp [isolate]⟩)
  have present := (represented_iff block children readAttr child).mpr
    ⟨other, member, by simpa [isolate] using error, hit⟩
  have absent := List.find?_some found
  simp [present] at absent

def firstError (pred : Attribute → Eval) :=
  children.find? fun child => (pred (readAttr child)).isNone

def retainError (pred : Attribute → Eval) (child : Child) (attr : Attribute) : Eval :=
  if attr = readAttr child then pred attr else some ((pred attr).getD .isFalse)

theorem retain_success (pred : Attribute → Eval) (child : Child) (attr : Attribute)
    (success : pred attr ≠ none) : retainError readAttr pred child attr = pred attr := by
  unfold retainError
  split
  · rfl
  · cases result : pred attr with
    | none => exact (success result).elim
    | some value => rfl

theorem retain_failed (pred : Attribute → Eval) (child : Child) (attr : Attribute) :
    retainError readAttr pred child attr = none ↔ attr = readAttr child ∧ pred attr = none := by
  unfold retainError
  split <;> simp_all

include origin in
theorem shrink (pred : Attribute → Eval)
    (different : ¬ SameBag (pre block observe children (pred ∘ readAttr))
      (post block observe children (pred ∘ readAttr))) :
    ∃ child ∈ children, firstError children readAttr pred = some child ∧
      pred (readAttr child) = none ∧
      ¬ SameBag (pre block observe children (retainError readAttr pred child ∘ readAttr))
        (post block observe children (retainError readAttr pred child ∘ readAttr)) := by
  rw [fixed block origin] at different
  cases found : firstError children readAttr pred with
  | none =>
    exfalso
    apply different
    intro failure
    obtain ⟨child, inside, error⟩ := (fails_iff _ _).mp failure
    exact absurd (Option.isNone_iff_eq_none.mpr error) (List.find?_eq_none.mp found child inside)
  | some child =>
    have inside := List.mem_of_find?_eq_some found
    have failed := List.find?_some found
    have error : pred (readAttr child) = none := Option.isNone_iff_eq_none.mp failed
    refine ⟨child, inside, rfl, error, ?_⟩
    rw [fixed block origin]
    intro safe
    obtain ⟨other, member, isolated, hit⟩ := safe
      ((fails_iff _ _).mpr ⟨child, inside, by simp [retainError, error]⟩)
    have original := (retain_failed readAttr pred child (readAttr other)).mp isolated
    exact different (fun _ => ⟨other, member, original.2, hit⟩)

end Search

theorem empty_safe (pred : Child → Eval) :
    SameBag (pre block observe [] pred) (post block observe [] pred) := by
  exact List.Perm.refl []

include origin in
theorem singleton_failure (pred : Child → Eval) (child : Child) :
    ¬ SameBag (pre block observe [child] pred) (post block observe [child] pred) ↔
      pred child = none ∧ block child = [] := by
  rw [fixed block origin]
  simp
  exact Or.inl

include origin in
theorem minimize_input (pred : Child → Eval)
    (different : ¬ SameBag (pre block observe children pred) (post block observe children pred)) :
    ∃ child ∈ children, firstError children id pred = some child ∧
      ¬ SameBag (pre block observe [child] pred) (post block observe [child] pred) := by
  classical
  obtain ⟨child, inside, found, error, _⟩ := shrink block origin observe children id pred different
  refine ⟨child, inside, found, (singleton_failure block origin observe pred child).mpr ⟨error, ?_⟩⟩
  apply Classical.byContradiction
  intro survives
  exact different ((fixed block origin observe children pred).mpr
    (fun _ => ⟨child, inside, error, survives⟩))

variable {Key : Type} [DecidableEq Key] (probe : Child → Option Key)
  (parent : Parent → Option Key) (parents : List Parent)

theorem inner_origin (child : Child) :
    ∀ row ∈ innerRows probe parent child parents, row.1 = child := by
  simp [innerRows]

theorem inner_empty_parents (pred : Child → Eval) (child : Child) :
    ¬ SameBag (pre (fun row => innerRows probe parent row []) observe [child] pred)
      (post (fun row => innerRows probe parent row []) observe [child] pred) ↔ pred child = none := by
  rw [singleton_failure _ (inner_origin probe parent [])]
  simp [innerRows, matchesFor, select]

theorem inner_classes (readAttr : Child → Attribute) :
    (∀ pred : Attribute → Eval, SameBag
      (pre (fun child => innerRows probe parent child parents) observe children (pred ∘ readAttr))
      ((whereBag (fun row => pred (readAttr row.1)) (innerJoin probe parent children parents)).map
        (List.map observe))) ↔
    ∀ child ∈ children, ∃ other ∈ children,
      readAttr other = readAttr child ∧ matchesFor parent (probe other) parents ≠ [] := by
  simpa only [post, innerJoin, innerRows, ne_eq, List.map_eq_nil_iff, Function.comp_apply] using
    universal (fun child => innerRows probe parent child parents)
      (inner_origin probe parent parents) observe children readAttr

theorem left_always (pred : Child → Eval) :
    SameBag (pre (fun child => leftRows probe parent child parents) observe children pred)
      ((whereBag (fun row => pred row.1) (leftJoin probe parent children parents)).map
        (List.map observe)) := by
  have preserved (child : Child) : ∀ row ∈ leftRows probe parent child parents, row.1 = child := by
    have source := inner_origin probe parent parents child
    unfold leftRows
    split
    · simp
    · exact source
  apply (fixed _ preserved observe children pred).mpr
  intro failure
  obtain ⟨child, inside, error⟩ := (fails_iff _ _).mp failure
  refine ⟨child, inside, error, ?_⟩
  unfold leftRows
  split <;> simp_all

private def hits (child : Option Nat) := innerRows id id child [some 1, some 1]
private def constant (_ : Joined (Option Nat) (Option Nat)) := 0
private def failNull (child : Option Nat) : Eval := child.map fun _ => .isTrue

#guard pre hits constant [none, some 1] failNull == none
#guard post hits constant [none, some 1] failNull == some [0, 0]
#guard pre hits constant [none, some 1] (fun _ => none) == none
#guard post hits constant [none, some 1] (fun _ => none) == none
#guard post hits constant [none] failNull == some []
#guard post (fun child => leftRows id id child [some 1]) constant [none] failNull == none

#guard missing hits [none, some 1] id == some none
#guard missing hits [none, some 1] (fun _ => ()) == none
#guard missing hits [some 1, some 2] id == some (some 2)
#guard missing hits [] id == none
#guard post hits constant [none, some 1] (isolate id none) == some []
#guard pre hits constant [none, some 1] (isolate id none) == none

#guard firstError [some 1, none, some 2] id failNull == some none
#guard firstError [some 1, some 1] id failNull == none
#guard firstError [some 2, none] id (fun _ => none) == some (some 2)

#guard retainError id failNull none (some 1) == some .isTrue
#guard retainError id (fun _ => none) (some 2) none == some .isFalse
#guard retainError id (fun _ => none) (some 2) (some 2) == none

#print axioms empty_safe
#print axioms singleton_failure
#print axioms minimize_input
#print axioms inner_empty_parents
#print axioms retain_success
#print axioms retain_failed
#print axioms shrink
#print axioms represented_iff
#print axioms missing_none
#print axioms missing_some
#print axioms kept
#print axioms fixed
#print axioms universal
#print axioms inner_origin
#print axioms inner_classes
#print axioms left_always

end Foundation.Pushdown
