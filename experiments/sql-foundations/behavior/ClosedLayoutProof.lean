import RustClosedLayout

namespace ClosedLayout
open ClosedKeys ClosedTypes ClosedUnion ClosedSources ClosedDerived

def span (ss : List Source) := (ss.flatMap Source.columns).length

/-- Reference layout by prefix sums, independent of maximum endpoint computation. -/
def pack : Nat → List Source → List Slot
  | _, [] => []
  | n, s :: ss =>
    ⟨s.qualifier,s.columns.map Prod.fst,n⟩ :: pack (n + s.columns.length) ss

theorem width_pack (n : Nat) (ss : List Source) :
    max n (width (pack n ss)) = n + span ss := by
  induction ss generalizing n with
  | nil => simp [pack,width,span]
  | cons s ss ih =>
    simp only [pack,width,List.length_map]
    rw [ih]
    simp [span,Nat.add_assoc]

theorem pack_append (n : Nat) (ss ts : List Source) :
    pack n (ss ++ ts) = pack n ss ++ pack (n + span ss) ts := by
  induction ss generalizing n with
  | nil => simp [span,pack]
  | cons s ss ih => simp [pack,ih,span,Nat.add_assoc]

theorem attach_pack (ss : List Source) (s : Source) :
    attach (pack 0 ss) s.qualifier (s.columns.map Prod.fst) = pack 0 (ss ++ [s]) := by
  have w := width_pack 0 ss
  simp at w
  simp [attach,w,pack_append,pack]

/-- The physical source takes names from the evaluated relation. The
    reference frame zips these with inferred types. Typing excludes truncation. -/
theorem attach_extend (f : Frame) (a : Option String) (q : Observation) (h : Typed q) :
    attach (pack 0 f.sources) a q.names = pack 0 (extend f a q).sources := by
  simp only [extend,← attach_pack,List.map_fst_zip (Nat.le_of_eq h.1)]

theorem stars_pack (n : Nat) (ss : List Source) :
    stars (pack n ss) = List.range' n (span ss) := by
  induction ss generalizing n with
  | nil => simp [stars,pack,span]
  | cons s ss ih =>
    simp only [pack,stars,List.flatMap_cons,List.length_map]
    unfold stars at ih
    rw [ih,List.range'_append_1]
    simp [span]

theorem name_pack (n : Nat) (ss : List Source) (i : Nat) :
    nameAt (pack n ss) (n+i) =
      ((ss.flatMap Source.columns).map Prod.fst)[i]?.getD "" := by
  induction ss generalizing n i with
  | nil => simp [pack,nameAt]
  | cons s ss ih =>
    simp only [pack,nameAt,List.flatMap_cons,List.map_append,List.length_map]
    by_cases h : i < s.columns.length
    · rw [if_pos (by omega),List.getElem?_append_left (by simpa using h)]
      simp
    · rw [if_neg (by omega),List.getElem?_append_right (by simp; omega),List.length_map]
      have k := ih (n+s.columns.length) (i-s.columns.length)
      rwa [show n+s.columns.length + (i-s.columns.length) = n+i by omega] at k

theorem star_names (ss : List Source) :
    (stars (pack 0 ss)).map (nameAt (pack 0 ss)) = (ss.flatMap Source.columns).map Prod.fst := by
  rw [stars_pack]
  apply List.ext_getElem (by simp [span])
  intro i hi hj
  rw [List.getElem_map,List.getElem_range',Nat.one_mul,name_pack,List.getElem?_eq_getElem hj]
  rfl

theorem star_read (r : Row) :
    (List.range' 0 r.length).mapM (fun i => r[i]?) = some r := by
  induction r with
  | nil => rfl
  | cons v vs ih =>
    simp only [List.length_cons,List.range'_succ,List.mapM_cons,List.getElem?_cons_zero]
    have shift : List.range' 1 vs.length = (List.range' 0 vs.length).map Nat.succ := by
      simp [List.range'_eq_map_range,Nat.add_comm]
    simp [shift,List.mapM_map,Function.comp_def,ih]

theorem star_values {ss : List Source} {r : Row} (h : RowOK r (types ss)) :
    (stars (pack 0 ss)).mapM (fun i => r[i]?) = some r := by
  have len : r.length = span ss := by simpa [types,span] using h.1
  rw [stars_pack,← len,star_read]

theorem matching_append (c : String) (xs ys : Cols) (n : Nat) :
    positions c n (xs ++ ys) =
      matching c n (xs.map Prod.fst) ++ positions c (n+xs.length) ys := by
  induction xs generalizing n with
  | nil => simp [matching]
  | cons x xs ih =>
    simp only [List.cons_append,List.map_cons,positions,matching,ih,List.length_cons]
    split <;> simp [Nat.add_comm,Nat.add_left_comm]

theorem matching_eq (c : String) (xs : Cols) (n : Nat) :
    matching c n (xs.map Prod.fst) = positions c n xs := by
  simpa [positions] using (matching_append c xs [] n).symm

theorem field_pack (a c : String) (n : Nat) (ss : List Source) :
    field a c (pack n ss) = qualified a c n ss := by
  induction ss generalizing n with
  | nil => rfl
  | cons s ss ih => simp [pack,field,qualified,matching_eq,ih]

theorem matching_pack (c : String) (n : Nat) (ss : List Source) :
    (pack n ss).flatMap (fun s => matching c s.offset s.names) =
      positions c n (ss.flatMap Source.columns) := by
  induction ss generalizing n with
  | nil => rfl
  | cons s ss ih => simp [pack,ih,matching_append]

theorem index_pack (ss : List Source) (ps : List String) :
    slotIndex (pack 0 ss) ps = index ss ps := by
  match ps with
  | [c] => simp [slotIndex,index,matching_pack]
  | [a,c] => simp [slotIndex,index,field_pack]
  | [] | _ :: _ :: _ :: _ => rfl

theorem read_pack (ss : List Source) (r : Row) :
    readCell (pack 0 ss) r = lookup ss r := by
  funext ps
  simp [readCell,ClosedSources.lookup,index_pack]

theorem resolved_read {ss : List Source} {r : Row} {ps : List String} {t : Ty}
    (h : resolve ss ps = some t) (ok : RowOK r (types ss)) :
    ∃ i v, slotIndex (pack 0 ss) ps = some i ∧ Origin ss ps t i ∧ r[i]? = some v ∧
      readCell (pack 0 ss) r ps = some v ∧ fits v t = true := by
  rw [read_pack]
  simpa only [index_pack] using lookup_sound h ok

theorem output_names {ss es cs} (h : columns ss es = some cs) :
    outputNames (pack 0 ss) es = cs.map Prod.fst := by
  induction es generalizing cs with
  | nil => simp [columns] at h; subst cs; rfl
  | cons item es ih =>
    cases item with
    | star =>
      simp [columns,Option.bind_eq_some_iff] at h
      obtain ⟨_,xs,k,rfl⟩ := h
      specialize ih k
      simp [outputNames,star_names] at ih ⊢
      exact ih
    | expr n e =>
      simp [columns,Option.bind_eq_some_iff] at h
      obtain ⟨_,_,xs,k,rfl⟩ := h
      specialize ih k
      simp [outputNames] at ih ⊢
      exact ih

def renderRow (slots : List Slot) (r : Row) : List Item → Option Row
  | [] => some []
  | .expr _ e :: es => do
    return (← evalWith (readCell slots r) e) :: (← renderRow slots r es)
  | .star :: es => do
    let cells ← (stars slots).mapM (fun i => r[i]?)
    return cells ++ (← renderRow slots r es)

theorem render_eq {r ss} (ok : RowOK r (types ss)) (es : List Item) :
    renderRow (pack 0 ss) r es = emit ss r es := by
  induction es with
  | nil => rfl
  | cons item es ih =>
    cases item with
    | star => simp [renderRow,emit,star_values ok,ih]
    | expr => simp [renderRow,emit,read_pack,ih]

def renderScan (slots : List Slot) (es : List Item) (w : Option Term) :
    List Row → Option (List Row)
  | [] => some []
  | r :: rs => do
    let take ← match w with
      | none => some true
      | some e => (evalWith (readCell slots r) e).bind keep
    if take then return (← renderRow slots r es) :: (← renderScan slots es w rs)
    else renderScan slots es w rs

theorem scan_eq (ss : List Source) (es : List Item) (w : Option Term) (rs : List Row)
    (ok : ∀ r ∈ rs, RowOK r (types ss)) :
    renderScan (pack 0 ss) es w rs = scan ss es w rs := by
  induction rs with
  | nil => rfl
  | cons r rs ih =>
    specialize ih (fun x m => ok x (List.mem_cons_of_mem _ m))
    cases w <;> simp [renderScan,scan,passes,ih,render_eq (ok r (by simp)),read_pack]

def render (f : Frame) (slots : List Slot) (m : Modifiers) (es : List Item)
    (w : Option Term) : Option Observation := do
  if simple m && !es.isEmpty && filterOK f.sources w then
    let cs ← columns f.sources es
    return ⟨cs.map Prod.snd,outputNames slots es,← renderScan slots es w f.rows⟩
  else none

theorem render_frame {f : Frame} (ok : Valid f) (m es w) :
    render f (pack 0 f.sources) m es w = projectFrame f m es w := by
  unfold render projectFrame
  rw [scan_eq _ _ _ _ ok]
  cases h : columns f.sources es with
  | none => simp
  | some cs => simp [output_names h]

/- Build offsets directly from previous evaluated relations. The parallel
    type environment is used for inference only. -/
mutual
  def evaluate : Plan → Option Observation
    | .leaf q => run q
    | .query h q => if header h then evaluate q else none
    | .union all mode corr l r => do
      if unionAllowed all mode corr then combine (← evaluate l) (← evaluate r) else none
    | .select m es w inputs => do
      let (f,slots) ← build inputs initial []
      render f slots m es w
  def build : Inputs → Frame → List Slot → Option (Frame × List Slot)
    | .nil, f, slots => some (f,slots)
    | .cons a q tail, f, slots => do
      let child ← evaluate q
      build tail (extend f a child) (attach slots a child.names)
end

def paired (f : Frame) := (f,pack 0 f.sources)

mutual
theorem evaluate_eq (p : Plan) : evaluate p = execute p := by
  cases p with
  | leaf => rfl
  | query hd q => simp [evaluate,execute,evaluate_eq q]
  | union all mode corr l r => simp [evaluate,execute,evaluate_eq l,evaluate_eq r]
  | select m es w inputs =>
    rw [evaluate,execute,show build inputs initial [] = _ from build_eq inputs initial]
    cases h : expand inputs initial with
    | none => simp
    | some f =>
      have ok := expand_valid inputs initial f (by simp [Valid,initial,types,RowOK]) h
      simp [paired,render_frame ok]
theorem build_eq (inputs : Inputs) (f : Frame) :
    build inputs f (pack 0 f.sources) = (expand inputs f).map paired := by
  cases inputs with
  | nil => rfl
  | cons a q tail =>
    rw [build,expand,evaluate_eq q]
    cases h : execute q with
    | none => simp
    | some x => simp [attach_extend f a x (execute_typed q x h),build_eq tail]
end

def verifyLayout (names : Bool) (l r : Plan) (n : Nat) :=
  match evaluate l, evaluate r with
  | some a, some b => recheck names a b n
  | _, _ => false

theorem verify_eq (names : Bool) (l r : Plan) (n : Nat) :
    verifyLayout names l r n = checkPair names l r n := by
  cases hl : execute l <;> cases hr : execute r <;> simp [verifyLayout,checkPair,evaluate_eq,hl,hr]

theorem verdict_iff (names : Bool) (l r : Plan) (n : Nat) :
    verifyLayout names l r n = true ↔ ∃ a b, evaluate l = some a ∧ evaluate r = some b ∧
      Agree names a b ∧ a.rows.length = n ∧ b.rows.length = n := by
  simp only [verify_eq,evaluate_eq,check_iff]

theorem formatted_verdict (c : Codec) (ok : Faithful c) (names : Bool) (l r : Plan) (n : Nat) :
    prove c names (evaluate l) (evaluate r) = some n ↔ verifyLayout names l r n = true := by
  rw [verify_eq,evaluate_eq,evaluate_eq,projected_success c ok]

theorem endpoint_bound (n : Nat) (ss : List Source) (s : Slot) (hs : s ∈ pack n ss) :
    n ≤ s.offset ∧ s.offset + s.names.length ≤ n + span ss := by
  induction ss generalizing n with
  | nil => contradiction
  | cons x xs ih =>
    rw [pack,List.mem_cons] at hs
    rcases hs with rfl | h
    · simp [span]
    · have k := ih (n+x.columns.length) h
      simp [span] at k ⊢
      omega

/-- On any completed FROM, even an empty product has an exact layout.
    A representable total bounds every intermediate source endpoint.
    For each existing row, plain star visits each position exactly once. -/
theorem built_layout {inputs : Inputs} {f : Frame} {slots : List Slot}
    (h : build inputs initial [] = some (f,slots)) :
    width slots = span f.sources ∧
    (∀ s ∈ slots, s.offset + s.names.length ≤ width slots) ∧
    (stars slots).map (nameAt slots) = (f.sources.flatMap Source.columns).map Prod.fst ∧
    ∀ r ∈ f.rows, stars slots = List.range r.length ∧
      ∀ ps t, resolve f.sources ps = some t →
        ∃ i v, slotIndex slots ps = some i ∧ Origin f.sources ps t i ∧
          r[i]? = some v ∧ readCell slots r ps = some v ∧ fits v t = true := by
  rw [show build inputs initial [] = _ from build_eq inputs initial] at h
  obtain ⟨g,hg,eq⟩ := Option.map_eq_some_iff.mp h
  simp [paired] at eq
  obtain ⟨rfl,rfl⟩ := eq
  have w : width (pack 0 g.sources) = span g.sources := by simpa using width_pack 0 g.sources
  refine ⟨w,?_,star_names _,?_⟩
  · intro s hs
    rw [w]
    simpa using (endpoint_bound 0 g.sources s hs).2
  · intro r hr
    have ok := expand_valid inputs initial g (by simp [Valid,initial,types,RowOK]) hg r hr
    have len : r.length = span g.sources := by simpa [span,types] using ok.1
    exact ⟨by rw [stars_pack,len,List.range_eq_range'],fun _ _ k => resolved_read k ok⟩

#print axioms width_pack
#print axioms pack_append
#print axioms attach_pack
#print axioms attach_extend
#print axioms stars_pack
#print axioms name_pack
#print axioms star_names
#print axioms star_read
#print axioms star_values
#print axioms matching_append
#print axioms matching_eq
#print axioms field_pack
#print axioms matching_pack
#print axioms index_pack
#print axioms read_pack
#print axioms resolved_read
#print axioms output_names
#print axioms render_eq
#print axioms scan_eq
#print axioms render_frame
#print axioms evaluate_eq
#print axioms build_eq
#print axioms verify_eq
#print axioms verdict_iff
#print axioms formatted_verdict
#print axioms endpoint_bound
#print axioms built_layout

end ClosedLayout
