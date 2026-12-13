import CommentTemplates
namespace Rescan
open SqlxScan CommentTemplates

/-- Keep the first two bytes visible to the preceding scanner step. -/
def Same (a b : Bytes) := a.take 2 = b.take 2

theorem head {a b : Bytes} (h : Same a b) : a.head? = b.head? := by
  cases a <;> cases b <;> simp [Same] at * <;> grind

theorem prepend (pre : Bytes) {a b : Bytes} (h : Same a b) :
    Same (pre ++ a) (pre ++ b) := by
  unfold Same at *
  have eq := congrArg (List.take (2-pre.length)) h
  simp only [List.take_take,Nat.min_eq_left (show 2 - pre.length ≤ 2 by omega)] at eq
  simp [List.take_append,eq]

theorem join (xs rest : Bytes) (n : Nat) (h : Same (xs.drop n) rest) :
    Same xs (xs.take n ++ rest) := by
  simpa using prepend (xs.take n) h

theorem line (xs rest : Bytes) (h : Same (xs.drop (lineWidth xs)) rest) :
    lineWidth (escape (xs.take (lineWidth xs)) ++ rest) =
      (escape (xs.take (lineWidth xs))).length := by
  induction xs with
  | nil =>
    have : rest = [] := by cases rest <;> simp_all [Same]
    simp [this, escape,lineWidth]
  | cons c cs ih =>
    rw [lineWidth] at *
    split at h <;> rename_i stop
    · have he := head h
      cases rest with
      | nil => simp at he
      | cons d ds =>
        simp at he
        subst d
        simp [stop,lineWidth,escape]
    · have recursed := ih (by simpa using h)
      simp only [stop, Bool.false_eq_true, ↓reduceIte, List.take_succ_cons]
      rw [escape]
      split <;> simp [lineWidth,stop,show newline 32 = false from rfl,recursed]

theorem block (xs rest : Bytes) (h : Same (xs.drop (blockWidth xs)) rest) :
    blockWidth (escape (xs.take (blockWidth xs)) ++ rest) =
      (escape (xs.take (blockWidth xs))).length := by
  induction xs with
  | nil =>
    have : rest = [] := by cases rest <;> simp_all [Same]
    simp [this,escape,blockWidth]
  | cons c cs ih =>
    rw [blockWidth] at h ⊢
    split at h <;> rename_i stop
    · obtain ⟨rfl,hit⟩ := stop
      cases cs with
      | nil => contradiction
      | cons d ds =>
        simp at hit
        subst d
        simp [blockWidth,escape,begins]
    · have recursed := ih (by simpa using h)
      have he : (escape (cs.take (blockWidth cs)) ++ rest).head? = cs.head? := by
        cases cs with
        | nil =>
          have : rest = [] := by cases rest <;> simp_all [Same]
          simp [this,escape]
        | cons x xs =>
          rw [blockWidth]
          split <;> simp only [List.take_succ_cons, escape.eq_2] <;>
            split <;> rfl
      simp only [stop,↓reduceIte,List.take_succ_cons]
      rw [escape]
      split
      · rename_i yes
        have ce : c = 36 := by simp [begins] at yes; exact yes.1
        subst c
        simp [blockWidth,recursed]
      · rw [List.cons_append,blockWidth,he,if_neg stop,recursed,List.length_cons]

private theorem stable {a b : Bytes} (h : Same a b) (m : Mode) (g : Groups) (c : Nat)
    (normal : (step g m c a).tag ≠ .comment)
    (bad : (step g m c a).tag = .malformed → a = b) :
    step g m c a = step g m c b := by
  have he := head h
  have empty : a.isEmpty = b.isEmpty := by cases a <;> cases b <;> simp_all
  have pre (x y : Nat) : [x,y].isPrefixOf a = [x,y].isPrefixOf b := by
    have cut (xs : Bytes) : [x,y].isPrefixOf (xs.take 2) = [x,y].isPrefixOf xs := by
      rcases xs with _ | ⟨k,_ | ⟨j,js⟩⟩ <;> simp [List.isPrefixOf]
    exact (cut a).symm.trans ((congrArg ([x,y].isPrefixOf ·) h).trans (cut b))
  by_cases opener : begins c a = true
  · have opener' : begins c b = true := by simpa [begins,← he] using opener
    cases check : g.head?.bind (JsGroup.endPos 0) with
    | some n => simp only [step,opener,opener',if_true,check]
    | none =>
      have eq := bad (by simp only [step,opener,if_true,check])
      rw [eq]
  · have no : begins c b ≠ true := by simpa [begins,← he] using opener
    simp only [step,if_neg opener,if_neg no]
    cases m with
    | hash => rfl
    | quoted => simp only [empty,pre]
    | code =>
      have noComment := mt (comment_iff .code g c a).mpr normal
      have nh : ¬(c = 45 ∧ a.head? = some 45) := fun h => noComment ⟨rfl,.inl h⟩
      have nb : ¬(c = 47 ∧ a.head? = some 42) := fun h => noComment ⟨rfl,.inr h⟩
      simp only [← he, nh, nb, ↓reduceIte,pre]

private theorem nil_right {xs : Bytes} (h : Same [] xs) : xs = [] := by
  cases xs <;> simp [Same] at *

def emit (s : Step) (c : Nat) (xs : Bytes) := protect ⟨s.tag,c :: xs.take s.extra⟩

/-- Re-read one chunk with the same two bytes of lookahead from the
    transformed remainder. Its byte length can grow inside a comment. -/
theorem step_again (c : Nat) (cs rest : Bytes) (m : Mode) (g : Groups)
    (h : Same (cs.drop (step g m c cs).extra) rest) :
    let s := step g m c cs
    let p := emit s c cs
    Same (c :: cs) (p.data ++ rest) ∧
    ∀ fuel, walk (fuel+1) m g (p.data ++ rest) =
      p :: walk fuel s.mode (if s.tag = .interpolation then g.tail else g) rest := by
  by_cases normal : (step g m c cs).tag ≠ .comment
  · have eq := join cs rest _ h
    have same := stable eq m g c normal (by
      intro bad
      have size : (step g m c cs).extra = cs.length := by
        cases m <;> unfold step at * <;> repeat' first | split at bad | (simp_all <;> grind)
      rw [size,List.take_length]
      rw [size,List.drop_length] at h
      simp [nil_right h])
    simp only [emit,protect,normal,↓reduceIte,List.cons_append]
    refine ⟨prepend [c] eq,?_⟩
    intro fuel
    rw [walk,← same]
    by_cases le : (step g m c cs).extra ≤ cs.length
    · simp [le]
    · have ge := Nat.le_of_not_ge le
      rw [List.drop_eq_nil_of_le ge] at h
      simp [nil_right h,List.take_of_length_le ge,List.drop_eq_nil_of_le ge]
  · have introComment := (comment_iff m g c cs).mp (by exact Classical.byContradiction normal)
    obtain ⟨rfl,⟨rfl,hc⟩ | ⟨rfl,hc⟩⟩ := introComment
    all_goals
      obtain _ | ⟨d,ds⟩ := cs
      · contradiction
      simp at hc
      subst d
    · simp [step,begins,Nat.add_comm 1] at h
      have width := line ds rest h
      simp [emit,protect,step,begins,escape,Same,walk,Nat.add_comm 1,width]
    · simp [step,begins,Nat.add_comm 1] at h
      have width := block ds rest h
      simp [emit,protect,step,begins,escape,Same,walk,Nat.add_comm 1,width]

theorem walk_again (xs : Bytes) (m : Mode) (g : Groups) (a b : Nat) (more : a ≤ b) (budget : xs.length ≤ a) :
    let ps := walk a m g xs
    Same xs (render ps) ∧ walk b m g (render ps) = ps.map protect := by
  induction a generalizing xs m g b with
  | zero =>
    cases xs with
    | nil => simp [walk,render,Same]
    | cons c cs => simp at budget
  | succ a ih =>
    cases b with
    | zero => omega
    | succ b =>
      cases xs with
      | nil => simp [walk,render,Same]
      | cons c cs =>
        let s := step g m c cs
        let next := if s.tag = .interpolation then g.tail else g
        let tail := walk a s.mode next (cs.drop s.extra)
        obtain ⟨front,recursed⟩ := ih (cs.drop s.extra) s.mode next b (by omega)
          (by simp at budget; simp; omega)
        obtain ⟨same,again⟩ := step_again c cs (render tail) m g front
        have first : walk (a+1) m g (c :: cs) = ⟨s.tag,c :: cs.take s.extra⟩ :: tail := by
          rw [walk]
        rw [first]
        exact ⟨same, (again b).trans (congrArg (emit s c cs :: ·) recursed)⟩

theorem scan_again (xs : Bytes) (g : Groups) :
    scan g (render (scan g xs)) = (scan g xs).map protect := by
  have le : xs.length ≤ (render (scan g xs)).length := by rw [scan_growth]; omega
  exact (walk_again xs .code g _ _ le (by omega)).2

theorem defuse_twice (xs : Bytes) (g : Groups) :
    render (scan g (render (scan g xs))) = render (scan g xs) := by
  rw [scan_again,twice]

theorem active_unchanged (xs : Bytes) (g : Groups) :
    (scan g (render (scan g xs))).filter (·.tag == .interpolation) =
      (scan g xs).filter (·.tag == .interpolation) := by
  rw [scan_again,kept _ _ (by decide)]

#print axioms scan_again
#print axioms defuse_twice
#print axioms active_unchanged
end Rescan
