import RustClosedSources

namespace ClosedSources
open ClosedKeys ClosedTypes ClosedUnion

def types (ss : List Source) := (ss.flatMap Source.columns).map Prod.snd

theorem absent (c : String) (cols : Cols) (n : Nat) :
    positions c n cols = [] ↔ named c cols = [] := by
  induction cols generalizing n with
  | nil => simp [positions,named]
  | cons p ps ih =>
    by_cases h : p.1 = c <;> simp [positions,h,ih,named] at *

theorem singleton (c : String) (cols : Cols) (n : Nat) (t : Ty)
    (h : named c cols = [t]) :
    ∃ i, positions c n cols = [n+i] ∧ cols[i]? = some (c,t) := by
  induction cols generalizing n with
  | nil => contradiction
  | cons p ps ih =>
    by_cases e : p.1 = c
    · simp [named,e] at h
      refine ⟨0,?_,?_⟩
      · simp [positions,e,absent,named]; exact h.2
      · simp [← e,← h.1]
    · have k : named c ps = [t] := by simpa [named,e] using h
      obtain ⟨i,hi,ht⟩ := ih (n+1) k
      exact ⟨i+1,by simp [positions,e,hi]; omega,by simpa using ht⟩

/-- The evaluator takes the first alias. Inference has already required
    exactly one. Track the entire prefix, including other tables of width zero. -/
theorem qualified_position (a c : String) (ss : List Source) (s : Source) (t : Ty)
    (only : ss.filter (fun x => x.qualifier == some a) = [s])
    (hit : named c s.columns = [t]) (n : Nat) :
    ∃ pre post i, ss = pre ++ s :: post ∧ s.qualifier = some a ∧ s.columns[i]? = some (c,t) ∧
      qualified a c n ss = some (n + ((pre.flatMap Source.columns).length + i)) := by
  induction ss generalizing n with
  | nil => contradiction
  | cons x xs ih =>
    by_cases ha : x.qualifier = some a
    · simp [ha] at only
      obtain ⟨rfl,_⟩ := only
      obtain ⟨i,hi,ht⟩ := singleton c x.columns 0 t hit
      exact ⟨[],xs,i,rfl,ha,ht,by simp [qualified,ha,hi,unique]⟩
    · simp [ha] at only
      obtain ⟨pre,post,i,rfl,alias,ht,k⟩ := ih only (n+x.columns.length)
      exact ⟨x :: pre,post,i,rfl,alias,ht,by simp [qualified,ha,k,Nat.add_assoc]⟩

/-- Preserve the actual label and source position even if every column has the same type. -/
def Origin (ss : List Source) (ps : List String) (t : Ty) (i : Nat) : Prop :=
  (∃ c, ps = [c] ∧ (ss.flatMap Source.columns)[i]? = some (c,t)) ∨
  (∃ a c pre s post j, ps = [a,c] ∧ ss = pre ++ s :: post ∧ s.qualifier = some a ∧
    s.columns[j]? = some (c,t) ∧ i = (pre.flatMap Source.columns).length + j)

theorem index_sound {ss : List Source} {ps : List String} {t : Ty} (h : Binds ss ps t) :
    ∃ i, index ss ps = some i ∧ Origin ss ps t i ∧ (types ss)[i]? = some t := by
  rcases h with ⟨c,rfl,k⟩ | ⟨a,c,s,rfl,only,k⟩
  · obtain ⟨i,hi,ht⟩ := singleton _ _ 0 _ k
    exact ⟨i,by simp [index,hi,unique],.inl ⟨c,rfl,ht⟩,by simp [types,ht]⟩
  · obtain ⟨pre,post,j,rfl,alias,ht,hq⟩ := qualified_position a c ss s t only k 0
    refine ⟨(pre.flatMap Source.columns).length+j,by simpa [index] using hq,
      .inr ⟨a,c,pre,s,post,j,rfl,rfl,alias,ht,rfl⟩,?_⟩
    have lt := (List.getElem?_eq_some_iff.mp ht).choose
    simp only [types,List.getElem?_map,List.flatMap_append,List.flatMap_cons]
    rw [List.getElem?_append_right (by simp),Nat.add_sub_cancel_left,
        List.getElem?_append_left lt,ht]
    rfl

theorem lookup_sound {ss : List Source} {ps : List String} {t : Ty} {r : Row}
    (h : resolve ss ps = some t) (ok : RowOK r (types ss)) :
    ∃ i v, index ss ps = some i ∧ Origin ss ps t i ∧ r[i]? = some v ∧ lookup ss r ps = some v ∧ fits v t = true := by
  obtain ⟨i,hi,origin,ht⟩ := index_sound ((resolve_iff ..).mp h)
  obtain ⟨lt,eq⟩ := List.getElem?_eq_some_iff.mp ht
  have hr : i < r.length := ok.1.symm ▸ lt
  refine ⟨i,r[i],hi,origin,List.getElem?_eq_getElem hr,by simp [lookup,hi,hr],?_⟩
  have mem := List.getElem_mem (l := r.zip (types ss)) (n := i) (by simp; omega)
  rw [List.getElem_zip,eq] at mem
  exact List.all_eq_true.mp ok.2 _ mem

theorem cross_spec (xs ys : List Row) :
    cross xs ys = xs.foldr (fun a rest => (ys.map (a ++ ·)) ++ rest) [] := by
  induction xs with
  | nil => rfl
  | cons x xs ih => simp [cross] at ih ⊢; exact ih

theorem cross_count (xs ys : List Row) :
    (cross xs ys).length = xs.length * ys.length := by
  induction xs with
  | nil => simp [cross]
  | cons x xs ih => simp [cross,Nat.succ_mul,Nat.add_comm] at ih ⊢; exact ih

theorem append_typed {r s : Row} {ts us : List Ty}
    (h : RowOK r ts) (k : RowOK s us) : RowOK (r ++ s) (ts ++ us) := by
  induction r generalizing ts with
  | nil => cases ts <;> simp_all [RowOK]
  | cons v vs ih =>
    cases ts with
    | nil => simp [RowOK] at h
    | cons t ts =>
      rw [row_cons] at h
      exact (row_cons ..).mpr ⟨h.1,ih h.2⟩

structure Frame where
  sources : List Source
  rows : List Row

def Valid (f : Frame) := ∀ r ∈ f.rows, RowOK r (types f.sources)

def extend (f : Frame) (a : Option String) (q : Observation) : Frame :=
  ⟨f.sources ++ [⟨a,q.names.zip q.inferred⟩],cross f.rows q.rows⟩

theorem extend_valid {f : Frame} {q : Observation} (a : Option String)
    (ok : Valid f) (typed : Typed q) : Valid (extend f a q) := by
  obtain ⟨len,rows⟩ := (valid_rows ..).mp typed
  have zip (ns : List String) (ts : List Ty) (h : ns.length = ts.length) :
      (ns.zip ts).map Prod.snd = ts := by
    induction ns generalizing ts with
    | nil => cases ts <;> simp_all
    | cons n ns ih =>
      cases ts with
      | nil => contradiction
      | cons t ts => simp [ih ts (by simpa using h)]
  intro r hr
  simp [extend,cross] at hr
  obtain ⟨x,hx,y,hy,rfl⟩ := hr
  simpa [extend,types,zip _ _ len] using append_typed (ok x hx) (rows y hy)

#print axioms absent
#print axioms singleton
#print axioms qualified_position
#print axioms index_sound
#print axioms lookup_sound
#print axioms cross_spec
#print axioms cross_count
#print axioms append_typed
#print axioms extend_valid

end ClosedSources
