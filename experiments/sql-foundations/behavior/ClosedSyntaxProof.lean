import RustClosedSyntax

namespace ClosedSyntax
open ClosedKeys ClosedTypes ClosedUnion ClosedDerived

def label : Expr → Option String
  | .ident n | .field _ n => some n
  | .path ns => ns.reverse.head?
  | .nested e => label e
  | _ => none

theorem implicit_eq (e : Expr) : implicitLabel e = label e := by
  induction e using label.induct <;> simp_all [implicitLabel,label]

theorem output_eq (a : Option String) (e : Expr) :
    outputLabel (.expr a e) = a.or (label e) := by
  cases a <;> simp [outputLabel,implicit_eq]

theorem lower_eq (s : String) : lower s = s.toLower := by rfl

/-- Search at this query level independently of the flattened callback trace.
    A subquery contributes no calls. IN still tests the left operand. -/
def sees (p : FilterRule.Call → Bool) : Expr → Bool
  | .call c args h o lim parts keys =>
    p c || (args.map (sees p)).any id || (h.map (sees p)).any id || (o.map (sees p)).any id ||
      (lim.map (sees p)).any id || (parts.map (sees p)).any id || (keys.map (sees p)).any id
  | .nested e | .minus e | .neg e | .isNull e _ | .field e _ | .inQuery e _ => sees p e
  | .binary l _ r => sees p l || sees p r
  | .lit _ | .ident _ | .path _ | .sub _ => false

theorem trace_exact (p : FilterRule.Call → Bool) (e : Expr) :
    (trace e).any p = sees p e := by
  have children (xs : List Expr) (h : ∀ e ∈ xs, (trace e).any p = sees p e) :
      (xs.flatMap trace).any p = (xs.map (sees p)).any id := by
    rw [Bool.eq_iff_iff]
    simp only [List.any_eq_true,List.mem_flatMap,List.mem_map,id_eq]
    grind
  induction e using sees.induct <;>
    simp only [trace,sees,List.any_nil,List.any_append,List.any_cons,Bool.or_assoc] <;> try assumption
  · rename_i c a h o l parts keys ia ih io il ip ik
    rw [children _ ia,children _ ih,children _ io,children _ il,children _ ip,children _ ik]
  · simp_all

theorem aggregate_eq (e : Expr) : hasAggregate e = sees FilterRule.aggregate e :=
  trace_exact _ _

theorem window_eq (e : Expr) : hasWindow e = sees FilterRule.Call.over e :=
  trace_exact _ _

inductive Column where
  | expr (e : Expr)
  | star (replacements : List Expr)
  | qualified (q : Expr) (replacements : List Expr)

structure Root where
  groupBy : Bool
  items : List Column
  having : Option Expr
  qualify : Option Expr

def collectItem : Column → FilterRule.Item
  | .expr e => .expr (trace e)
  | .star xs => .star (xs.map trace)
  | .qualified e xs => .qualified (trace e) (xs.map trace)

def collectRoot (r : Root) : FilterRule.Root :=
  ⟨r.groupBy,r.items.map collectItem,r.having.map trace,r.qualify.map trace⟩

def itemSees (p : FilterRule.Call → Bool) : Column → Bool
  | .expr e => sees p e
  | .star xs => xs.any (sees p)
  | .qualified e xs => sees p e || xs.any (sees p)

def rootSees (p : FilterRule.Call → Bool) (r : Root) :=
  r.items.any (itemSees p) || r.having.any (sees p) || r.qualify.any (sees p)

theorem item_exact (p : FilterRule.Call → Bool) (i : Column) :
    FilterRule.checksItem p (collectItem i) = itemSees p i := by
  cases i <;> simp [FilterRule.checksItem,collectItem,itemSees,Function.comp_def,trace_exact]

theorem root_exact (p : FilterRule.Call → Bool) (r : Root) :
    FilterRule.checksRoot (collectRoot r) p = rootSees p r := by
  obtain ⟨g,xs,h,q⟩ := r
  cases h <;> cases q <;>
    simp [FilterRule.checksRoot,collectRoot,rootSees,Function.comp_def,item_exact,trace_exact]

/-- Strict filter narrowing excludes row-sensitive stages on both sides.
    The call evidence is computed from expressions, including star replacements. -/
theorem narrowing_safe {l r : Root} {s : FilterRule.Slot} {top : Bool} {out : FilterRule.Result}
    (ok : FilterRule.step (collectRoot l) (collectRoot r) top s = some out)
    (strict : out.narrowed = true) :
    top = true ∧
    (s.kind = .whereSlot →
      l.groupBy = false ∧ r.groupBy = false ∧
      rootSees FilterRule.aggregate l = false ∧ rootSees FilterRule.aggregate r = false) ∧
    (s.kind = .whereSlot ∨ s.kind = .having →
      rootSees FilterRule.Call.over l = false ∧ rootSees FilterRule.Call.over r = false) := by
  obtain ⟨t,b⟩ := FilterRule.step_safe ok strict
  refine ⟨t,?_⟩
  cases k : s.kind <;> simp [FilterRule.blocked,k,FilterRule.groups,FilterRule.windows,root_exact] at b ⊢
  all_goals grind [collectRoot]

def term : Expr → Term
  | .lit v => .lit v
  | .ident n => .col [lower n]
  | .path ns => .col (ns.map lower)
  | .nested e => .nested (term e)
  | .minus e => .minus (term e)
  | .neg e => .neg (term e)
  | .isNull e b => .isNull (term e) b
  | .binary l op r => .binary (term l) op (term r)
  | .field .. | .call .. | .sub .. | .inQuery .. => .reject

def allowed : Output → Bool
  | .expr _ e => closed (term e)
  | .star => true

def admitted (m : Modifiers) (xs : List Output) (w : Option Expr) :=
  simple m && xs.all allowed && w.all (fun e => closed (term e))

theorem closed_empty (e : Expr) (h : closed (term e) = true) : trace e = [] := by
  induction e using term.induct <;> simp_all [term,closed,trace]
  rename_i l op r il ir
  cases op <;> simp_all [closed]

theorem no_calls (e : Expr) (h : closed (term e) = true) :
    hasAggregate e = false ∧ hasWindow e = false := by
  simp [hasAggregate,hasWindow,closed_empty e h]

theorem plain_select {m xs w} (h : admitted m xs w = true) : grouped m xs = false := by
  simp [admitted,simple_iff,List.all_eq_true] at h
  obtain ⟨⟨rfl,items⟩,_⟩ := h
  simp [grouped]
  intro i hi
  specialize items i hi
  cases i with
  | star => rfl
  | expr a e => exact (no_calls e items).1

def emitItem : Output → Item
  | .expr a e => .expr (((outputLabel (.expr a e)).map lower).getD "") (term e)
  | .star => .star

def specItem : Output → Item
  | .expr a e => .expr (((a.or (label e)).map String.toLower).getD "") (term e)
  | .star => .star

theorem item_eq (i : Output) : emitItem i = specItem i := by
  cases i <;> simp [emitItem,specItem,output_eq,funext lower_eq]

mutual
  def compile : Query → Option Plan
    | .query h q => if header h then (compile q).map (.query h) else none
    | .union all mode corr l r => do
      if unionAllowed all mode corr then return .union all mode corr (← compile l) (← compile r)
      else none
    | .select m xs w ss => do
      if admitted m xs w && !grouped m xs then
        return .select m (xs.map emitItem) (w.map term) (← compileSources ss)
      else none
  def compileSources : Sources → Option Inputs
    | .nil => some .nil
    | .cons a q ss => do return .cons (a.map lower) (← compile q) (← compileSources ss)
end

/- Independent syntax conditions on every branch. No aggregate or
   window oracle is supplied, even for queries without FROM. -/
mutual
  def Denotes : Query → Plan → Prop
    | .query h q, p => h = {} ∧ ∃ b, Denotes q b ∧ p = .query h b
    | .union all mode corr l r, p =>
      all = true ∧ mode = false ∧ corr = false ∧
      ∃ x y, Denotes l x ∧ Denotes r y ∧ p = .union all mode corr x y
    | .select m xs w ss, p =>
      m = {} ∧ (∀ i ∈ xs, allowed i = true) ∧
      (∀ e, w = some e → closed (term e) = true) ∧
      ∃ inputs, BindsSources ss inputs ∧ p = .select m (xs.map specItem) (w.map term) inputs
  def BindsSources : Sources → Inputs → Prop
    | .nil, inputs => inputs = .nil
    | .cons a q ss, inputs => ∃ p rest, Denotes q p ∧ BindsSources ss rest ∧
        inputs = .cons (a.map String.toLower) p rest
end

mutual
theorem compile_iff (q : Query) (p : Plan) : compile q = some p ↔ Denotes q p := by
  cases q with
  | query h q => simp [compile,Denotes,header_iff,compile_iff q]; grind
  | union all mode corr l r =>
    simp [compile,Denotes,allowed_iff,Option.bind_eq_some_iff,compile_iff l,compile_iff r]
    grind
  | select m xs w ss =>
    have k : (admitted m xs w && !grouped m xs) = admitted m xs w := by
      cases h : admitted m xs w
      · rfl
      · simp [plain_select h]
    rw [compile,k,Denotes]
    simp [admitted,simple_iff,Option.all_eq_true,List.all_eq_true,Option.bind_eq_some_iff,
      funext item_eq,sources_iff ss]
    grind
theorem sources_iff (ss : Sources) (xs : Inputs) :
    compileSources ss = some xs ↔ BindsSources ss xs := by
  cases ss with
  | nil => simp [compileSources,BindsSources,eq_comm]
  | cons a q ss =>
    simp [compileSources,BindsSources,Option.bind_eq_some_iff,compile_iff q,sources_iff ss,funext lower_eq]
    grind
end

def runQuery (q : Query) := (compile q).bind ClosedLayout.evaluate

def verifySyntax (names : Bool) (l r : Query) (n : Nat) :=
  match runQuery l, runQuery r with
  | some a, some b => recheck names a b n
  | _, _ => false

theorem syntax_iff (names : Bool) (l r : Query) (n : Nat) :
    verifySyntax names l r n = true ↔ ∃ x y a b, Denotes l x ∧ Denotes r y ∧
      execute x = some a ∧ execute y = some b ∧ Agree names a b ∧
      a.rows.length = n ∧ b.rows.length = n := by
  simp only [← compile_iff]
  unfold verifySyntax runQuery
  cases hl : compile l <;> cases hr : compile r <;> simp
  next x y =>
    have k := ClosedLayout.verdict_iff names x y n
    unfold ClosedLayout.verifyLayout at k
    rw [ClosedLayout.evaluate_eq,ClosedLayout.evaluate_eq] at k ⊢
    cases hx : execute x <;> cases hy : execute y <;> simp [hx,hy] at k ⊢
    exact k

/-- Successful collection requires a genuinely narrowed root slot.
    The prefix contains inner comparisons and cannot supply this witness. -/
theorem narrowed_slot {l r : FilterRule.Root} {prior : Nat}
    {slots : List FilterRule.Slot} {result : FilterRule.Result}
    (ok : FilterRule.loop l r prior slots = some result) (strict : result.narrowed = true) :
    ∃ s ∈ slots.drop prior, ∃ out, FilterRule.step l r true s = some out ∧ out.narrowed = true := by
  induction slots generalizing prior result with
  | nil => simp [FilterRule.loop] at ok; subst result; contradiction
  | cons s ss ih =>
    simp only [FilterRule.loop,Option.bind_eq_bind,Option.bind_eq_some_iff,pure,Option.some.injEq] at ok
    obtain ⟨a,ha,b,hb,rfl⟩ := ok
    rcases Bool.or_eq_true_iff.mp strict with first | later
    · have zero := (FilterRule.step_safe ha first).1
      simp only [beq_iff_eq] at zero
      subst prior
      exact ⟨s,by simp,a,ha,first⟩
    · obtain ⟨t,ht,k⟩ := ih hb later
      exact ⟨t,by cases prior <;> simp_all only [Nat.zero_sub,List.drop_zero,List.mem_cons,
        Nat.add_one_sub_one,List.drop_succ_cons,or_true],k⟩

theorem collect_safe {l r : Root} {slots : List FilterRule.Slot} {used : List String}
    (ok : FilterRule.collect (collectRoot l) (collectRoot r) slots = some used) :
    ∃ s ∈ slots,
      (s.kind = .whereSlot ∧ l.groupBy = false ∧ r.groupBy = false ∧
        rootSees FilterRule.aggregate l = false ∧ rootSees FilterRule.aggregate r = false ∧
        rootSees FilterRule.Call.over l = false ∧ rootSees FilterRule.Call.over r = false) ∨
      (s.kind = .having ∧ rootSees FilterRule.Call.over l = false ∧
        rootSees FilterRule.Call.over r = false) ∨ s.kind = .qualify := by
  obtain ⟨_,loop⟩ := FilterRule.collected ok
  obtain ⟨s,mem,out,step,strict⟩ := narrowed_slot loop rfl
  obtain ⟨_,g,w⟩ := narrowing_safe step strict
  have block := (FilterRule.step_safe step strict).2
  refine ⟨s,List.mem_of_mem_drop mem,?_⟩
  cases k : s.kind <;> simp [FilterRule.blocked,k] at block ⊢ <;> grind

theorem formatted_syntax (c : Codec) (faithful : Faithful c) (names : Bool)
    (l r : Query) (n : Nat) :
    prove c names (runQuery l) (runQuery r) = some n ↔ verifySyntax names l r n = true := by
  unfold verifySyntax runQuery
  cases hl : compile l <;> cases hr : compile r <;> simp [prove_iff c faithful]
  next x y =>
    have tx := execute_typed x
    have ty := execute_typed y
    rw [ClosedLayout.evaluate_eq,ClosedLayout.evaluate_eq]
    cases hx : execute x <;> cases hy : execute y <;> simp
    next a b => simp [recheck_iff,tx a hx,ty b hy]

#print axioms implicit_eq
#print axioms output_eq
#print axioms lower_eq
#print axioms trace_exact
#print axioms aggregate_eq
#print axioms window_eq
#print axioms item_exact
#print axioms root_exact
#print axioms narrowing_safe
#print axioms closed_empty
#print axioms no_calls
#print axioms plain_select
#print axioms item_eq
#print axioms compile_iff
#print axioms sources_iff
#print axioms syntax_iff
#print axioms narrowed_slot
#print axioms collect_safe
#print axioms formatted_syntax

end ClosedSyntax
