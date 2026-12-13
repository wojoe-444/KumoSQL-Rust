import RustReads
import SchemaBinding
import TextSplit

namespace PhysicalRead

def InScope (f : Frame) (n : String) : Prop :=
  ∃ i, ∃ h : i < f.names.length, f.names[i].toLower = n.toLower ∧
    (f.recursive = true ∨ ∀ j, f.index = some j → i < j)

theorem visible_iff (f : Frame) (n : String) :
    ((visible f).any fun m => m.toLower == n.toLower) = true ↔ InScope f n := by
  simp only [List.any_eq_true, beq_iff_eq, List.mem_iff_getElem, InScope]
  cases f with
  | mk names recursive index =>
    cases index <;> cases recursive <;> simp [visible, List.getElem_take]
    all_goals grind

theorem local_iff (parts : List String) (frames : List Frame) :
    localName parts frames = true ↔ parts.length ≤ 1 ∧
      ∃ f ∈ frames, InScope f (parts.getLast?.getD "") := by
  simp only [localName, Bool.and_eq_true, decide_eq_true_eq, List.any_eq_true (l := frames),
    visible_iff]

def kept (v : Visit) : Option String :=
  v.table.bind fun parts =>
    if localName parts v.frames then none else some (BoundSchema.joinDots parts)

theorem read_count (trace : Trace) (k : String) :
    reads trace k = (((trace.getD []).flatten).filterMap kept).count k := by
  have loop (vs : List Visit) (acc : String → Nat) :
      vs.foldl bump acc k = acc k + (vs.filterMap kept).count k := by
    induction vs generalizing acc with
    | nil => simp
    | cons v vs ih =>
      rw [List.foldl_cons, ih]
      cases h : v.table with
      | none => simp [bump,kept,h]
      | some parts =>
        cases h' : localName parts v.frames <;>
          simp [bump,kept,h,h',List.count_cons,beq_iff_eq] <;> grind
  simpa [reads] using loop (trace.getD []).flatten (fun _ => 0)

#print axioms visible_iff
#print axioms local_iff
#print axioms read_count
open RustSqlx

theorem dynamic_iff (p : Prepared) (ts : Trace) (count : String → Nat)
    (literalTable : String → Bool) :
    assessDynamic p ts count literalTable = false ↔
      p.dynamic = false ∧ ∀ pair ∈ p.names,
        ((p.targets.lookup pair.1).isSome = true ∨ literalTable pair.2 = true) ∧
        (((ts.getD []).flatten).filterMap kept).count pair.1 = count pair.1 := by
  cases dyn : p.dynamic
  · cases names : p.names with
    | nil => simp [assessDynamic,interpolated,dyn,names]
    | cons x xs =>
      simp only [assessDynamic,interpolated,dyn,names,List.isEmpty_cons,Bool.not_false,
        Bool.and_self, if_true, true_and, List.any_eq_false, Bool.not_eq_true, Bool.or_eq_false_iff,
        Bool.and_eq_false_iff, Bool.not_eq_false', bne_eq_false_iff_eq, read_count]
  · simp [assessDynamic,dyn]

theorem witnessed {p : Prepared} {ts : Trace} {count : String → Nat}
    {literalTable : String → Bool} {k raw : String}
    (ok : assessDynamic p ts count literalTable = false)
    (member : (k,raw) ∈ p.names) (positive : 0 < count k) :
    ∃ statements, ts = some statements ∧ ∃ v ∈ statements.flatten,
      ∃ parts, v.table = some parts ∧ BoundSchema.joinDots parts = k ∧
        (1 < parts.length ∨ ∀ f ∈ v.frames, ¬InScope f (parts.getLast?.getD "")) := by
  have eq := (((dynamic_iff ..).mp ok).2 _ member).2
  change (((ts.getD []).flatten).filterMap kept).count k = count k at eq
  rw [← eq] at positive
  cases ts with
  | none => simp at positive
  | some statements =>
    obtain ⟨v,m,h⟩ := List.mem_filterMap.mp (List.count_pos_iff.mp positive)
    refine ⟨statements,rfl,v,m,?_⟩
    obtain ⟨parts,ht,he⟩ := Option.bind_eq_some_iff.mp h
    split at he
    · contradiction
    next unbound =>
      rw [local_iff] at unbound
      exact ⟨parts,ht,Option.some.inj he,by grind⟩

#print axioms dynamic_iff
#print axioms witnessed

def occurrences (sql k : String) : Nat :=
  (TextSplit.split (sql.toList.map Char.toNat) (k.toList.map Char.toNat)).2.length

structure Before where
  input : Prepared
  sql : String
  trace : Trace
  literalTable : String → Bool

def finish (b : Before) : Prepared :=
  {b.input with dynamic := assessDynamic b.input b.trace (occurrences b.sql) b.literalTable}

def allTables (v : Visit) := v.table.map BoundSchema.joinDots

def hidden (v : Visit) : Option String :=
  v.table.bind fun parts =>
    if localName parts v.frames then some (BoundSchema.joinDots parts) else none

theorem partition (vs : List Visit) (k : String) :
    (vs.filterMap allTables).count k =
      (vs.filterMap kept).count k + (vs.filterMap hidden).count k := by
  induction vs with
  | nil => rfl
  | cons v vs ih =>
    cases h : v.table with
    | none => simpa [allTables,kept,hidden,h] using ih
    | some parts =>
      cases ht : localName parts v.frames <;>
        simp [allTables,kept,hidden,h,ht,List.count_cons,ih] <;> omega

theorem single {parts : List String} {k : String} (ne : k ≠ "")
    (plain : '.' ∉ k.toList) (eq : BoundSchema.joinDots parts = k) : parts = [k] := by
  have dot (xs : List String) (a : String) (h : '.' ∈ a.toList) :
      '.' ∈ (xs.foldl (fun p q => p ++ "." ++ q) a).toList := by
    induction xs generalizing a with
    | nil => exact h
    | cons _ _ ih => exact ih _ (by simp)
  cases parts with
  | nil => exact absurd eq.symm ne
  | cons x xs =>
    cases xs with
    | nil => exact congrArg (fun a => [a]) eq
    | cons y ys =>
      subst k
      exact absurd (dot ys (x ++ "." ++ y) (by simp)) plain

/-- Require the total table multiplicity as well as the physical count.
    A trace with an extra captured visit must not pass either. -/
def present (b : Before) :=
  b.input.names.all fun (k,_) =>
    decide (k ≠ "") && decide ('.' ∉ k.toList) &&
    0 < occurrences b.sql k &&
    (((b.trace.getD []).flatten).filterMap allTables).count k == occurrences b.sql k

def Uncaptured (b : Before) (k : String) : Prop :=
  0 < occurrences b.sql k ∧ reads b.trace k = occurrences b.sql k ∧
  ∃ statements, b.trace = some statements ∧
    (∃ v ∈ statements.flatten, v.table = some [k]) ∧
    ∀ v ∈ statements.flatten, allTables v = some k →
      v.table = some [k] ∧ ∀ f ∈ v.frames, ¬InScope f k

theorem uncaptured {b : Before} {k : String}
    (ok : present b = true) (static : (finish b).dynamic = false)
    (hit : k ∈ b.input.names.map Prod.fst) : Uncaptured b k := by
  obtain ⟨⟨j,raw⟩,mem,key⟩ := List.mem_map.mp hit
  change j = k at key
  subst j
  have row := List.all_eq_true.mp ok _ mem
  simp only [Bool.and_eq_true, decide_eq_true_eq, beq_iff_eq] at row
  obtain ⟨⟨⟨ne,plain⟩,positive⟩,total⟩ := row
  have dyn := (dynamic_iff b.input b.trace (occurrences b.sql) b.literalTable).mp static
  have count := (dyn.2 _ mem).2
  obtain ⟨statements,found,v,m,parts,hv,eq,_⟩ := witnessed (p := b.input) (ts := b.trace)
    (count := occurrences b.sql) (literalTable := b.literalTable) static mem positive
  refine ⟨positive,(read_count ..).trans count,statements,found,
    ⟨v,m,by rw [hv,single ne plain eq]⟩,?_⟩
  intro u hu same
  obtain ⟨ps,table,path⟩ := Option.map_eq_some_iff.mp same
  rw [single ne plain path] at table
  refine ⟨table,?_⟩
  intro frame visibleFrame shadow
  have inside : localName [k] u.frames = true :=
    (local_iff ..).mpr ⟨by simp,frame,visibleFrame,shadow⟩
  have bad : 0 < (statements.flatten.filterMap hidden).count k :=
    List.count_pos_iff.mpr (List.mem_filterMap.mpr
      ⟨u,hu,by simp [hidden,table,inside,BoundSchema.joinDots]⟩)
  rw [partition, count, found] at total
  exact absurd bad (Nat.not_lt.mpr (Nat.le_of_eq (Nat.add_left_cancel
    (total.trans (Nat.add_zero _).symm))))

def validate (db : BoundSchema.Catalog) (l r : Before) (rows : PremiseRegistry.Rows) :=
  present l && present r && BoundSchema.checked db (finish l) (finish r) rows

/-- The two queries may use the same reference different numbers of
    times. Both counts must agree with their own masked SQL. -/
theorem checked_read {db : BoundSchema.Catalog} {l r : Before} {rows : PremiseRegistry.Rows}
    {k : String} (ok : validate db l r rows = true) (hit : k ∈ r.input.names.map Prod.fst) :
    Uncaptured l k ∧ Uncaptured r k ∧
    ∃ target t, r.input.targets.lookup k = some target ∧
      BoundSchema.view db target = some t ∧
      {t with name := k} ∈ BoundSchema.extend db l.input.targets := by
  obtain ⟨presentBoth,checked⟩ := Bool.and_eq_true_iff.mp ok
  obtain ⟨left,right⟩ := Bool.and_eq_true_iff.mp presentBoth
  obtain ⟨target,t,_,lookup,_,known,_,copied⟩ := BoundSchema.caller_binding checked hit
  have cert := ((BoundSchema.checked_iff ..).mp checked).2
  have verified := (Bool.and_eq_true_iff.mp (Bool.and_eq_true_iff.mp cert).2).2
  obtain ⟨_,_,ls,rs,_,names,_⟩ := same_inputs verified
  change l.input.names = r.input.names at names
  exact ⟨uncaptured left ls (names.symm ▸ hit),uncaptured right rs hit,target,t,lookup,known,copied⟩

open PremiseRegistry RustAdmission ProofAdmission

/-- Only the alias alternative forces a read. The registry also contains
    every original table, even if the query never references it. -/
theorem admitted_read {db : BoundSchema.Catalog} {l r : Before} {rows : Rows}
    {p : Policy} {a : Input} {s : Signals} {labels : List String} {raw : String}
    (ok : validate db l r rows = true) (used : raw ∈ labels)
    (schemaLabel : raw ∉ note :: expected.map Prod.fst)
    (pass : admitUse p {a with
      premises := classify s (RustSqlx.registry l.input.names rows) note labels} = true) :
    ∃ t ∈ BoundSchema.extend db l.input.targets, BoundSchema.original r.input t ∈ db ∧
      (t ∈ db ∨ (Uncaptured l t.name ∧ Uncaptured r t.name ∧
        r.input.names.lookup t.name = some (literal (BoundSchema.original r.input t).name))) ∧
      ∃ x, BoundSchema.Source (BoundSchema.extend db l.input.targets) t x ∧
        restore r.input.names x = raw ∧
        (BoundSchema.Fact (BoundSchema.extend db l.input.targets) t x →
          s.sameQuery = false → p.facts = true) ∧
        ∀ u ∈ BoundSchema.extend db l.input.targets, ∀ y,
          BoundSchema.Source (BoundSchema.extend db l.input.targets) u y →
          restore r.input.names y = raw → y = x ∧ u = t := by
  have checked := (Bool.and_eq_true_iff.mp ok).2
  obtain ⟨t,mem,caller,source⟩ :=
    BoundSchema.admitted_source (a := a) (s := s) checked used schemaLabel pass
  refine ⟨t,mem,caller,?_,source⟩
  rcases List.mem_append.mp mem with direct | alias
  · exact .inl direct
  obtain ⟨⟨key,target⟩,m,hit⟩ := List.mem_filterMap.mp alias
  split at hit
  · contradiction
  obtain ⟨_,_,rfl⟩ := Option.map_eq_some_iff.mp hit
  obtain ⟨targets,valid⟩ := (BoundSchema.checked_iff ..).mp checked
  have verified := (Bool.and_eq_true_iff.mp (Bool.and_eq_true_iff.mp valid).2).2
  have names := (same_inputs verified).2.2.2.2.2.1
  simp only [checkTargets, Bool.and_eq_true, beq_iff_eq] at targets
  have ref : key ∈ (finish r).names.map Prod.fst := by
    rw [← names,← targets.1.2]
    exact List.mem_map.mpr ⟨_,m,rfl⟩
  obtain ⟨left,right,_⟩ := checked_read ok ref
  obtain ⟨dest,_,name,lookup,_⟩ := BoundSchema.caller_binding checked ref
  refine .inr ⟨left,right,?_⟩
  change r.input.targets.lookup key = some dest at lookup
  simpa only [BoundSchema.original,lookup,Option.getD_some] using name

#print axioms partition
#print axioms single
#print axioms uncaptured
#print axioms checked_read
#print axioms admitted_read

private def p : Prepared :=
  ⟨"SELECT * FROM ${ref('orders')}", [], false,
    [("_ref_",literal "orders")],[("_ref_","orders")]⟩

private def sample : Before :=
  ⟨p,"SELECT * FROM _ref_",some [[⟨some ["_ref_"],[]⟩]],fun _ => false⟩

private def certificates : PremiseRegistry.Rows :=
  ((PremiseRegistry.note, RustAdmission.Kind.DeclaredFact) :: PremiseRegistry.expected).map
    fun e => ⟨e.1,e.2,[.literal e.1]⟩

private def trial (b : Before) := validate [{name := "orders"}] sample b certificates

#guard trial sample
#guard !trial {sample with trace := none}
#guard !trial {sample with sql := "SELECT * FROM _ref_, _ref_"}
#guard !trial {sample with trace := some [[⟨some ["_ref_"],[⟨["_REF_"],true,some 0⟩]⟩]]}
#guard trial {sample with trace := some [[⟨some ["_ref_"],[⟨["_REF_"],false,some 0⟩]⟩]]}

-- Synthetic inconsistent input. Equality alone permits zero matching zero.
private def missing := {sample with sql := "SELECT 1", trace := none}
#guard !(finish missing).dynamic
#guard !trial missing

-- A duplicate captured callback leaves the physical count unchanged.
private def extra := {sample with trace := some [[⟨some ["_ref_"],[]⟩,
  ⟨some ["_ref_"],[⟨["_REF_"],false,none⟩]⟩]]}
#guard !(finish extra).dynamic
#guard !trial extra
#guard trial {sample with
  sql := "SELECT * FROM _ref_ UNION ALL SELECT * FROM _ref_",
  trace := some [[⟨some ["_ref_"],[]⟩,⟨some ["_ref_"],[]⟩]]}

private def declaration : BoundSchema.Table := {name := "orders", notNull := ["id"]}
private def evidence : Rows :=
  ⟨"_ref_.id is NOT NULL (declared)", .DeclaredFact,
    [.ref "_ref_" (literal "orders") false, .literal ".id is NOT NULL (declared)"]⟩ ::
  ⟨"orders.id is NOT NULL (declared)", .DeclaredFact,
    [.literal "orders.id is NOT NULL (declared)"]⟩ :: certificates

private def useFact (allow : Bool) :=
  let registry := RustSqlx.registry p.names evidence
  let premises := classify ⟨false,false,false⟩ registry note ["${ref('orders')}.id is NOT NULL (declared)"]
  validate [declaration] sample sample evidence &&
    admitUse ⟨allow,false⟩ ⟨.scoped,true,false,true,false,0,premises⟩

#guard useFact true
#guard !useFact false

end PhysicalRead
