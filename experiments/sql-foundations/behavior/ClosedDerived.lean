import ClosedSourcesProof

namespace ClosedDerived
open ClosedKeys ClosedTypes ClosedUnion ClosedSources

inductive Item where
  | expr (name : String) (e : Term)
  | star

def columns (ss : List Source) : List Item → Option Cols
  | [] => some []
  | .star :: rest => do
    if ss.isEmpty then none else return ss.flatMap Source.columns ++ (← columns ss rest)
  | .expr n e :: rest => do
    return (n, ← infer ss e) :: (← columns ss rest)

def emit (ss : List Source) (r : Row) : List Item → Option Row
  | [] => some []
  | .star :: rest => do return r ++ (← emit ss r rest)
  | .expr _ e :: rest => do return (← evalWith (lookup ss r) e) :: (← emit ss r rest)

theorem emit_typed {ss : List Source} {r out : Row} {es : List Item} {cs : Cols}
    (ok : RowOK r (types ss)) (ht : columns ss es = some cs) (h : emit ss r es = some out) :
    RowOK out (cs.map Prod.snd) := by
  have correct (ps t v) (b : Binds ss ps t) (hv : lookup ss r ps = some v) :
      fits v t = true := by
    obtain ⟨_,w,_,_,_,hw,fit⟩ := lookup_sound ((resolve_iff ..).mpr b) ok
    rw [hv] at hw
    exact Option.some.inj hw ▸ fit
  induction es generalizing cs out with
  | nil =>
    simp [columns] at ht
    simp [emit] at h
    subst cs out
    exact ⟨rfl,rfl⟩
  | cons item es ih =>
    cases item with
    | star =>
      simp [columns,Option.bind_eq_some_iff] at ht
      simp [emit,Option.bind_eq_some_iff] at h
      obtain ⟨_,_,ht,rfl⟩ := ht
      obtain ⟨_,h,rfl⟩ := h
      rw [List.map_append]
      exact append_typed ok (ih ht h)
    | expr n e =>
      simp [columns,Option.bind_eq_some_iff] at ht
      simp [emit,Option.bind_eq_some_iff] at h
      obtain ⟨t,it,_,ht,rfl⟩ := ht
      obtain ⟨v,hv,_,h,rfl⟩ := h
      exact (row_cons ..).mpr
        ⟨eval_with_fits correct e t v ((infer_iff ..).mp it) hv,ih ht h⟩

def filterOK (ss : List Source) : Option Term → Bool
  | none => true
  | some e => (infer ss e).any whereType

def passes (ss : List Source) (w : Option Term) (r : Row) : Option Bool :=
  match w with
  | none => some true
  | some e => (evalWith (lookup ss r) e).bind keep

def scan (ss : List Source) (es : List Item) (w : Option Term) : List Row → Option (List Row)
  | [] => some []
  | r :: rs => do
    if ← passes ss w r then return (← emit ss r es) :: (← scan ss es w rs)
    else scan ss es w rs

/-- Preserve order and duplicates. A discarded row needs no projection
    value, even when evaluating that projection would overflow. -/
inductive Scans (ss : List Source) (es : List Item) (w : Option Term) :
    List Row → List Row → Prop where
  | nil : Scans ss es w [] []
  | drop {r rs ys} : passes ss w r = some false → Scans ss es w rs ys →
      Scans ss es w (r :: rs) ys
  | take {r rs y ys} : passes ss w r = some true → emit ss r es = some y →
      Scans ss es w rs ys → Scans ss es w (r :: rs) (y :: ys)

theorem scan_sound {ss es w rs ys} (h : scan ss es w rs = some ys) : Scans ss es w rs ys := by
  induction rs generalizing ys with
  | nil => simp [scan] at h; subst ys; exact .nil
  | cons r rs ih =>
    cases hp : passes ss w r with
    | none => simp [scan,hp] at h
    | some b =>
      cases b <;> simp [scan,hp,Option.bind_eq_some_iff] at h
      · exact .drop hp (ih h)
      · obtain ⟨y,hy,_,hr,rfl⟩ := h
        exact .take hp hy (ih hr)

theorem scan_typed {ss es w rs ys cs}
    (ok : ∀ r ∈ rs, RowOK r (types ss)) (ht : columns ss es = some cs)
    (h : Scans ss es w rs ys) : ∀ y ∈ ys, RowOK y (cs.map Prod.snd) := by
  induction h with
  | nil => simp
  | drop _ _ ih => exact ih (fun _ m => ok _ (List.mem_cons_of_mem _ m))
  | take _ hv _ ih =>
    intro y m
    rcases List.mem_cons.mp m with rfl | m
    · exact emit_typed (ok _ (by simp)) ht hv
    · exact ih (fun _ k => ok _ (List.mem_cons_of_mem _ k)) _ m

def projectFrame (f : Frame) (m : Modifiers) (es : List Item) (w : Option Term) :
    Option Observation := do
  if simple m && !es.isEmpty && filterOK f.sources w then
    let cs ← columns f.sources es
    return ⟨cs.map Prod.snd,cs.map Prod.fst,← scan f.sources es w f.rows⟩
  else none

theorem project_typed {f m es w out} (ok : Valid f) (h : projectFrame f m es w = some out) :
    Typed out := by
  simp [projectFrame,Option.bind_eq_some_iff] at h
  obtain ⟨_,_,ht,_,hs,rfl⟩ := h
  exact (valid_rows ..).mpr ⟨by simp,scan_typed ok ht (scan_sound hs)⟩

/- Leaves use the existing FROM-free checker. Inputs contain only
    unsampled derived tables without joins. Identifiers are normalized. -/
mutual
  inductive Plan where
    | leaf (q : Tree)
    | query (h : Header) (body : Plan)
    | union (all mode corresponding : Bool) (l r : Plan)
    | select (m : Modifiers) (es : List Item) (w : Option Term) (inputs : Inputs)
  inductive Inputs where
    | nil
    | cons (a : Option String) (q : Plan) (tail : Inputs)
end

def initial : Frame := ⟨[],[[]]⟩

mutual
  def execute : Plan → Option Observation
    | .leaf q => run q
    | .query h q => if header h then execute q else none
    | .union all mode corr l r => do
      if unionAllowed all mode corr then combine (← execute l) (← execute r) else none
    | .select m es w inputs => do projectFrame (← expand inputs initial) m es w
  def expand : Inputs → Frame → Option Frame
    | .nil, f => some f
    | .cons a q tail, f => do expand tail (extend f a (← execute q))
end

mutual
theorem execute_typed (p : Plan) (out : Observation) (h : execute p = some out) :
      Typed out := by
    cases p with
    | leaf q => exact returns_typed q out ((run_iff ..).mp h)
    | query hd q =>
      simp [execute] at h
      exact execute_typed q out h.2
    | union all mode corr l r =>
      simp [execute,Option.bind_eq_some_iff] at h
      obtain ⟨_,x,hx,y,hy,k⟩ := h
      exact union_typed ((combine_iff ..).mp k) (execute_typed l x hx) (execute_typed r y hy)
    | select m es w inputs =>
      simp [execute,Option.bind_eq_some_iff] at h
      obtain ⟨f,hf,k⟩ := h
      exact project_typed (expand_valid inputs initial f (by simp [Valid,initial,RowOK,types]) hf) k
theorem expand_valid (inputs : Inputs) (f g : Frame) (ok : Valid f)
      (h : expand inputs f = some g) : Valid g := by
    cases inputs with
    | nil => simp [expand] at h; exact h ▸ ok
    | cons a q tail =>
      simp [expand,Option.bind_eq_some_iff] at h
      obtain ⟨x,hx,k⟩ := h
      exact expand_valid tail _ g (extend_valid a ok (execute_typed q x hx)) k
end

def checkPair (names : Bool) (l r : Plan) (n : Nat) : Bool :=
  match execute l, execute r with
  | some a, some b => recheck names a b n
  | _, _ => false

theorem check_iff (names : Bool) (l r : Plan) (n : Nat) :
    checkPair names l r n = true ↔ ∃ a b, execute l = some a ∧ execute r = some b ∧
      Agree names a b ∧ a.rows.length = n ∧ b.rows.length = n := by
  unfold checkPair
  cases hl : execute l <;> cases hr : execute r <;> simp
  next a b => simp [recheck_iff,execute_typed l a hl,execute_typed r b hr]

theorem projected_success (c : Codec) (ok : Faithful c) (names : Bool) (l r : Plan) (n : Nat) :
    prove c names (execute l) (execute r) = some n ↔ checkPair names l r n = true := by
  simp only [prove_iff c ok,check_iff]

theorem verified_pair {names : Bool} {l r : Plan} {n : Nat}
    (h : checkPair names l r n = true) :
    ∃ a b, execute l = some a ∧ execute r = some b ∧ Typed a ∧ Typed b ∧
      a.rows.length = n ∧ b.rows.length = n ∧ ∀ row, a.rows.count row = b.rows.count row := by
  obtain ⟨a,b,ha,hb,agree,la,lb⟩ := (check_iff ..).mp h
  exact ⟨a,b,ha,hb,execute_typed l a ha,execute_typed r b hb,la,lb,agree.2.2.2.count_eq⟩

private def lit (i : Int) := Plan.leaf (.select {} [("x",.lit (.int i))] none)
private def dup := Plan.union true false false (lit 2) (lit 2)
private def pair (a : String) (ps : List String) : Plan :=
  .select {} [.expr "x" (.col ps)] none
    (.cons (some a) (lit 1) (.cons (some "b") dup .nil))

#guard checkPair true (pair "a" ["b","x"]) dup 2
#guard !checkPair true (pair "a" ["a","x"]) dup 2
#guard !checkPair true (pair "a" ["x"]) dup 2
#guard !checkPair true (pair "b" ["b","x"]) dup 2
#guard !checkPair true (pair "a" ["b","x"]) dup 1

#print axioms emit_typed
#print axioms scan_sound
#print axioms scan_typed
#print axioms project_typed
#print axioms execute_typed
#print axioms expand_valid
#print axioms check_iff
#print axioms projected_success
#print axioms verified_pair

end ClosedDerived
