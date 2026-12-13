import RustPages
import BoundedProof

namespace Pages
open Bounded

theorem cell_null (render : Render) :
    cell render none = none ∧ cell render (some .null) = none ∧
    ∀ s, cell render (some (.str s)) = some s := by
  exact ⟨rfl,rfl,fun _ => rfl⟩

theorem row_width (render : Render) (n : Nat) (v : Json) :
    (decode render n v).length = n := by
  simp [decode]

theorem row_index (render : Render) (n k : Nat) (v : Json) (lt : k < n) :
    (decode render n v)[k]? =
      some (cell render ((array (field v "f"))[k]?.bind (field · "v"))) := by
  simp [decode,lt]

theorem schema_choice (r : Reply) (body : Json) :
    columns r body = if names body = [] then names (query r) else names body := by
  simp [columns]

theorem token_iff (f : Frame) (t : String) :
    more f = some t ↔ string (field f.reply.body "pageToken") = some t ∧ t ≠ "" := by
  simp [more,Option.filter_eq_some_iff]

theorem complete_iff (f : Frame) :
    complete f = true ↔ boolean (field f.reply.body "jobComplete") ≠ some false := by
  unfold complete
  cases boolean (field f.reply.body "jobComplete") with
  | none => simp
  | some b => cases b <;> simp

theorem push_eq (limit : Nat) (acc xs : Rows) (h : acc.length ≤ limit) :
    push limit acc xs =
      if (acc ++ xs).length ≤ limit then some (acc ++ xs) else none := by
  induction xs generalizing acc with
  | nil => simp [push,h]
  | cons x xs ih =>
    rw [push]
    split
    · next over =>
      rw [if_neg]
      simp only [List.length_append,List.length_cons,List.length_nil] at *
      omega
    · next le =>
      rw [ih _ (by omega)]
      simp

theorem overflow_stops (render : Render) (j : Job) (limit width : Nat)
    (acc : Data) (f : Frame) (fs : List Frame) (ok : failed f.reply = false)
    (start : acc.rows.length ≤ limit)
    (over : limit < (acc.rows ++ batch render width f).length) :
    pages render j limit width acc (f :: fs) = ⟨[], .overflow⟩ := by
  rw [pages,push_eq _ _ _ start,if_neg (Nat.not_le_of_lt over)]
  simp [ok]

theorem fetch_ok (j : Job) (q : Request) (l : Log α) (gs : Gets) (a : α) :
    fetch j q l = ⟨gs,.ok a⟩ ↔
      j.id ≠ none ∧ ∃ tail, gs = (j,q) :: tail ∧ l = ⟨tail,.ok a⟩ := by
  cases l
  cases h : j.id <;> simp [fetch,h] <;> grind

theorem map_ok (f : α → β) (l : Log α) (gs : Gets) (b : β) :
    l.map f = ⟨gs,.ok b⟩ ↔ ∃ a, l = ⟨gs,.ok a⟩ ∧ b = f a := by
  obtain ⟨_,out⟩ := l
  cases out <;> simp [Log.map] <;> grind

theorem bind_ok (l : Log α) (f : α → Log β) (gs : Gets) (b : β) :
    l.bind f = ⟨gs,.ok b⟩ ↔
      ∃ pre a, l = ⟨pre,.ok a⟩ ∧ ∃ post, f a = ⟨post,.ok b⟩ ∧ gs = pre ++ post := by
  obtain ⟨_,out⟩ := l
  cases out <;> simp [Log.bind]
  next a =>
    constructor
    · rintro ⟨rfl,out⟩
      exact ⟨_,a,⟨rfl,rfl⟩,_,by rw [← out],rfl⟩
    · rintro ⟨_,_,⟨rfl,rfl⟩,_,h,rfl⟩
      simp [h]

#print axioms cell_null
#print axioms row_width
#print axioms row_index
#print axioms schema_choice
#print axioms token_iff
#print axioms complete_iff
#print axioms push_eq
#print axioms overflow_stops
#print axioms fetch_ok
#print axioms map_ok
#print axioms bind_ok

def Good (f : Frame) := f.reply.status < 400 ∧ field f.reply.body "error" = none

/-- Stop on the first answer with no explicit false completion flag.
    A further poll requires an original job id and time remaining. -/
inductive Settled (j : Job) (limit : Nat) :
    List Frame → Gets → Frame × List Frame → Prop where
  | done {f fs} : Good f → boolean (field f.reply.body "jobComplete") ≠ some false →
      Settled j limit (f :: fs) [] (f,fs)
  | wait {f fs gs p} : Good f → boolean (field f.reply.body "jobComplete") = some false →
      f.elapsed < limit → j.id ≠ none → Settled j limit fs gs p →
      Settled j limit (f :: fs) ((j,.poll "30000") :: gs) p

theorem poll_iff (j : Job) (limit : Nat) (fs : List Frame) (gs : Gets)
    (p : Frame × List Frame) :
    poll j limit fs = ⟨gs,.ok p⟩ ↔ Settled j limit fs gs p := by
  constructor
  · induction fs generalizing gs with
    | nil => simp [poll]
    | cons f fs ih =>
      rw [poll]
      cases ok : failed f.reply
      · have good := (success_iff _).mp ok
        simp only [Bool.false_eq_true, ↓reduceIte]
        split
        · next done =>
          intro eq
          cases eq
          exact .done good ((complete_iff _).mp done)
        · next wait =>
          split
          · intro h; cases h
          · next time =>
            intro h
            obtain ⟨id,tail,rfl,rest⟩ := (fetch_ok ..).mp h
            exact .wait good (by simpa [complete_iff] using wait) (by omega) id (ih tail rest)
      · simp
  · intro h
    induction h with
    | done ok done =>
      rw [poll, (success_iff _).mpr ok, (complete_iff _).mpr done]
      rfl
    | wait ok waiting time id _ ih =>
      rw [poll, (success_iff _).mpr ok]
      simp only [Bool.false_eq_true, ↓reduceIte, complete_iff,waiting,ne_eq,not_true_eq_false,
        if_neg (Nat.not_le.mpr time)]
      exact (fetch_ok ..).mpr ⟨id,_,rfl,ih⟩

/-- All data pages up to the first missing or empty token. A suffix of
    the environment may be unused. No repeated-token termination premise. -/
inductive Chain (j : Job) (limit : Nat) : List Frame → Gets → List Frame → Prop where
  | last {f fs} : Good f → more f = none → Chain j limit (f :: fs) [] [f]
  | next {f fs t gs used} : Good f → more f = some t → j.id ≠ none →
      Chain j limit fs gs used → Chain j limit (f :: fs)
        ((j,.page t (toString (min (limit + 1) 10000))) :: gs) (f :: used)

def collect (render : Render) (width : Nat) (acc : Data) (used : List Frame) : Data :=
  ⟨acc.rows ++ used.flatMap (batch render width),acc.billed.or (used.findSome? billed)⟩

def advance (render : Render) (width : Nat) (acc : Data) (f : Frame) : Data :=
  ⟨acc.rows ++ batch render width f,acc.billed.or (billed f)⟩

theorem collect_cons (render : Render) (width : Nat) (acc : Data) (f : Frame)
    (fs : List Frame) :
    collect render width acc (f :: fs) =
    collect render width (advance render width acc f) fs := by
  unfold collect advance
  cases acc.billed <;> cases h : billed f <;> simp [List.findSome?,h]

theorem collect_one (render : Render) (width : Nat) (acc : Data) (f : Frame) :
    collect render width acc [f] = advance render width acc f := by
  rw [collect_cons]
  simp [collect]

#print axioms poll_iff
#print axioms collect_cons
#print axioms collect_one

theorem pages_step (render : Render) (j : Job) (limit w : Nat) (acc : Data)
    (f : Frame) (fs : List Frame) (ok : Good f) (h : acc.rows.length ≤ limit)
    (fits : (advance render w acc f).rows.length ≤ limit) :
    pages render j limit w acc (f :: fs) =
      match more f with
      | none => ⟨[],.ok (advance render w acc f)⟩
      | some t => fetch j (.page t (toString (min (limit + 1) 10000)))
          (pages render j limit w (advance render w acc f) fs) := by
  change (acc.rows ++ batch render w f).length ≤ limit at fits
  rw [pages,(success_iff _).mpr ok,push_eq _ _ _ h,if_pos fits]
  rfl

theorem pages_iff (render : Render) (j : Job) (limit w : Nat)
    (acc : Data) (fs : List Frame) (gs : Gets) (out : Data) (start : acc.rows.length ≤ limit) :
    pages render j limit w acc fs = ⟨gs,.ok out⟩ ↔
      ∃ used, Chain j limit fs gs used ∧ out = collect render w acc used ∧
        out.rows.length ≤ limit := by
  constructor
  · induction fs generalizing gs acc with
    | nil => simp [pages]
    | cons f fs ih =>
      cases ok : failed f.reply with
      | true => simp [pages,ok]
      | false =>
        have good : Good f := (success_iff _).mp ok
        by_cases fits : (advance render w acc f).rows.length ≤ limit
        · rw [pages_step _ _ _ _ _ _ _ good start fits]
          cases token : more f with
          | none =>
            intro h
            cases h
            exact ⟨[f],.last good token,(collect_one ..).symm,fits⟩
          | some t =>
            intro h
            obtain ⟨id,tail,rfl,rest⟩ := (fetch_ok ..).mp h
            obtain ⟨used,chain,eq,bound⟩ := ih _ tail fits rest
            exact ⟨_,.next good token id chain,eq.trans (collect_cons ..).symm,bound⟩
        · rw [overflow_stops _ _ _ _ _ _ _ ok start (Nat.lt_of_not_ge fits)]
          intro h
          cases h
  · rintro ⟨used,chain,rfl,bound⟩
    induction chain generalizing acc with
    | last good stop =>
      rw [collect_one] at bound ⊢
      rw [pages_step _ _ _ _ _ _ _ good start bound,stop]
    | @next f fs t gs used good token id _ ih =>
      rw [collect_cons] at bound ⊢
      have fits : (advance render w acc f).rows.length ≤ limit := by
        simp only [collect,List.length_append] at bound
        exact Nat.le_trans (Nat.le_add_right ..) bound
      rw [pages_step _ _ _ _ _ _ _ good start fits,token]
      exact (fetch_ok ..).mpr ⟨id,_,rfl,ih _ fits bound⟩

#print axioms pages_step
#print axioms pages_iff

def result (render : Render) (r : Reply) (j : Job) (f : Frame) (used : List Frame) : Run :=
  let cols := if names f.reply.body = [] then names (query r) else names f.reply.body
  ⟨j,cols,⟨used.flatMap (batch render cols.length),used.findSome? billed⟩,
    estimate r,(boolean (field f.reply.body "cacheHit")).getD false⟩

theorem finish_iff (render : Render) (i : Input) (r : Reply) (j : Job)
    (p : Frame × List Frame) (gs : Gets) (out : Run) :
    finish render i r j p = ⟨gs,.ok out⟩ ↔
      ∃ used, Chain j i.rows (p.1 :: p.2) gs used ∧ out = result render r j p.1 used ∧
        out.data.rows.length ≤ i.rows := by
  unfold finish
  simp only [map_ok,pages_iff render j i.rows _ ⟨[],none⟩ _ _ _ (by simp)]
  constructor
  · rintro ⟨_,⟨used,chain,rfl,bound⟩,rfl⟩
    exact ⟨used,chain,by simp [collect,result,schema_choice],bound⟩
  · rintro ⟨used,chain,rfl,bound⟩
    refine ⟨_,⟨used,chain,rfl,?_⟩,?_⟩
    · simpa [collect,result,schema_choice] using bound
    · simp [collect,result,schema_choice]

/-- One condition for the entire successful result, from raw SQL and
    dry-run JSON through ordered polling and the terminal data page. -/
def Successful (render : Render) (i : Input) (e : Env) (limit : Nat)
    (frames : List Frame) (gs : Gets) (out : Run) : Prop :=
  Authorized i e ∧ ∃ r first rest, e.reply = some r ∧ frames = first :: rest ∧
    let j := job i first.reply.body
    ∃ pre p post used, Settled j limit frames pre p ∧
      Chain j i.rows (p.1 :: p.2) post used ∧ gs = pre ++ post ∧
      out = result render r j p.1 used ∧ out.data.rows.length ≤ i.rows

theorem run_iff (render : Render) (i : Input) (e : Env) (limit : Nat)
    (frames : List Frame) (gs : Gets) (out : Run) :
    run render i e limit frames = ⟨gs,.ok out⟩ ↔
      Successful render i e limit frames gs out := by
  unfold run Successful
  have auth : (trace i e == [plan i,execute i]) = true ↔ Authorized i e := by
    rw [beq_iff_eq,plan_eq,execute_eq,posts_iff]
  split
  · next yes =>
    rw [and_iff_right (auth.mp yes)]
    cases e.reply <;> cases frames <;> simp only [reduceCtorEq,false_and,exists_false,
      List.cons.injEq, Option.some.injEq,Log.mk.injEq]
    all_goals try simp
    simp only [bind_ok,poll_iff,finish_iff]
    constructor
    · rintro ⟨pre,p,polls,post,⟨used,chain,eq,bound⟩,split⟩
      exact ⟨pre,p.1,p.2,polls,post,used,chain,split,eq,bound⟩
    · rintro ⟨pre,f,fs,polls,post,used,chain,split,eq,bound⟩
      exact ⟨pre,(f,fs),polls,post,⟨used,chain,eq,bound⟩,split⟩
  · next no => simp [mt auth.mpr no]

#print axioms finish_iff
#print axioms run_iff

theorem returned_rows {render : Render} {i : Input} {e : Env} {limit : Nat}
    {frames : List Frame} {gs : Gets} {out : Run}
    (h : run render i e limit frames = ⟨gs,.ok out⟩) :
    Authorized i e ∧ out.data.rows.length ≤ i.rows ∧
      (∀ row ∈ out.data.rows, row.length = out.columns.length) ∧
      ∃ first rest pre p post used,
        frames = first :: rest ∧ out.job = job i first.reply.body ∧
        Settled out.job limit frames pre p ∧ Chain out.job i.rows (p.1 :: p.2) post used ∧
        gs = pre ++ post ∧ out.data.rows = used.flatMap (batch render out.columns.length) ∧
        out.data.billed = used.findSome? billed := by
  obtain ⟨auth,r,first,rest,_,eq,pre,p,post,used,polls,chain,split,rfl,bound⟩ :=
    (run_iff ..).mp h
  refine ⟨auth,bound,?_,first,rest,pre,p,post,used,eq,rfl,polls,chain,split,rfl,rfl⟩
  intro row mem
  obtain ⟨f,_,inside⟩ := List.mem_flatMap.mp mem
  obtain ⟨v,_,rfl⟩ := List.mem_map.mp inside
  exact row_width ..

#print axioms returned_rows

/-- No data page can be skipped or re-ordered. The unread suffix may
    contain arbitrary further transport answers. -/
theorem chain_prefix {j : Job} {lim : Nat} {fs used : List Frame} {gs : Gets}
    (chain : Chain j lim fs gs used) :
    used <+: fs ∧ used.length = gs.length + 1 ∧ ∀ f ∈ used, Good f := by
  induction chain with
  | last ok _ => exact ⟨⟨_,rfl⟩,rfl,by simpa⟩
  | next ok _ _ _ ih =>
    obtain ⟨⟨suffix,rfl⟩,len,good⟩ := ih
    exact ⟨⟨suffix,rfl⟩,by simp [len],by simp [ok]; exact good⟩

theorem settled_suffix {j : Job} {lim : Nat} {fs : List Frame}
    {gs : Gets} {p : Frame × List Frame} (s : Settled j lim fs gs p) :
    fs.drop gs.length = p.1 :: p.2 := by
  induction s with
  | done => rfl
  | wait _ _ _ _ _ ih => simpa

def rawRows (used : List Frame) : List Json :=
  used.flatMap fun f => array (field f.reply.body "rows")

theorem batch_concat (render : Render) (width : Nat) (used : List Frame) :
    used.flatMap (batch render width) = (rawRows used).map (decode render width) := by
  induction used with
  | nil => rfl
  | cons f fs ih =>
    simp only [rawRows,List.flatMap_cons,List.map_append] at *
    rw [ih]
    rfl

/-- At every output position the row comes from the corresponding raw
    position across *all* consumed pages. The bound also holds on the raw
    count, including malformed or empty rows. -/
theorem raw_correspondence {render : Render} {i : Input} {e : Env} {limit : Nat}
    {frames : List Frame} {gs : Gets} {out : Run}
    (h : run render i e limit frames = ⟨gs,.ok out⟩) :
    ∃ polls used, used <+: frames.drop polls ∧ polls + used.length = gs.length + 1 ∧
      (rawRows used).length = out.data.rows.length ∧ (rawRows used).length ≤ i.rows ∧
      ∀ k : Nat, out.data.rows[k]? =
        (rawRows used)[k]?.map (decode render out.columns.length) := by
  obtain ⟨_,bound,_,_,_,pre,_,post,used,_,_,s,c,rfl,rows,_⟩ := returned_rows h
  obtain ⟨pref,len,_⟩ := chain_prefix c
  rw [batch_concat] at rows
  refine ⟨pre.length,used,by rw [settled_suffix s]; exact pref,
    by simp [len,Nat.add_assoc],?_,?_,?_⟩
  · simp [rows]
  · simpa [rows] using bound
  · intro k
    simp [rows]

#print axioms chain_prefix
#print axioms settled_suffix
#print axioms batch_concat
#print axioms raw_correspondence
end Pages
