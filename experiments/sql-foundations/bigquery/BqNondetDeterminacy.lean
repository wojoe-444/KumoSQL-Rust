/-
  Determinacy of BigQuery evaluation without a source of nondeterminism (namespace `BqNondet`).

  `CleanE`, `CleanQ`, `ExactQ` and `CleanS` say an expression, query or statement contains none
  of the sources NONDET.md lists, relative to the catalog `Builtins` and to the definitions of
  the database it runs in. The determinacy theorems (`expr_determinate`, `query_determinate`,
  `query_exact`, `exec_determinate`) prove that such a term has one outcome: one value, one
  bag of rows, one list of rows in order, or one database up to the order of stored rows. The
  proofs go through every rule of `Eval`, `EvalQ` and `Exec`, so the list of sources is
  complete for the model: no other rule lets a successful run choose.
-/
import BqNondet

namespace BqNondet

variable {V : Type}

/-- Two rows tie on `keys`: neither key comes before the other. -/
def Tied (B : Builtins V) (keys : List Nat) (a b : Row V) : Prop :=
  ¬ B.before (key keys a) (key keys b) ∧ ¬ B.before (key keys b) (key keys a)

/-- No two different rows of `l` tie on `keys`, so every order of `keys` lists `l` one way. -/
def TieFree (B : Builtins V) (keys : List Nat) (l : List (Row V)) : Prop :=
  ∀ a ∈ l, ∀ b ∈ l, Tied B keys a b → a = b

/-- The rows of one stored table agree up to order, or the table is absent from both. -/
def TabRel : Option (List (Row V)) → Option (List (Row V)) → Prop
  | none, none => True
  | some a, some b => a.Perm b
  | _, _ => False

/-- Two databases that hold the same definitions and, in every table, the same bag of rows.
    BigQuery tables are unordered: reading one returns its rows in any order. -/
structure Same (s₁ s₂ : State V) : Prop where
  tables : ∀ n, TabRel (s₁.tables n) (s₂.tables n)
  defs : s₁.defs = s₂.defs

theorem Same.refl (s : State V) : Same s s :=
  ⟨fun n => by
    show TabRel (s.tables n) (s.tables n)
    cases s.tables n with
    | none => trivial
    | some a => exact List.Perm.refl a, rfl⟩

theorem Same.perm {s₁ s₂ : State V} {n : String} {a b : List (Row V)} (h : Same s₁ s₂)
    (h₁ : s₁.tables n = some a) (h₂ : s₂.tables n = some b) : a.Perm b := by
  have := h.tables n
  rw [h₁, h₂] at this
  exact this

theorem Same.some_none {s₁ s₂ : State V} {n : String} {a : List (Row V)} (h : Same s₁ s₂)
    (h₁ : s₁.tables n = some a) (h₂ : s₂.tables n = none) : False := by
  have := h.tables n
  rw [h₁, h₂] at this
  exact this

theorem Same.none_some {s₁ s₂ : State V} {n : String} {b : List (Row V)} (h : Same s₁ s₂)
    (h₁ : s₁.tables n = none) (h₂ : s₂.tables n = some b) : False := by
  have := h.tables n
  rw [h₁, h₂] at this
  exact this

theorem Same.setTable {s₁ s₂ : State V} {t : String} {a b : List (Row V)} (h : Same s₁ s₂)
    (p : a.Perm b) : Same (s₁.setTable t a) (s₂.setTable t b) := by
  refine ⟨fun n => ?_, h.defs⟩
  unfold State.setTable
  dsimp only
  by_cases hn : n = t
  · rw [if_pos hn, if_pos hn]
    exact p
  · rw [if_neg hn, if_neg hn]
    exact h.tables n

/-- Two lists in an order of `keys` that hold the same rows, with no ties, are the same list. -/
theorem sorted_unique {B : Builtins V} {keys : List Nat} :
    ∀ {l₁ l₂ : List (Row V)}, l₁.Perm l₂ → Sorted B keys l₁ → Sorted B keys l₂ →
      TieFree B keys l₁ → l₁ = l₂
  | [], _, p, _, _, _ => (List.Perm.eq_nil p.symm).symm
  | _ :: _, [], p, _, _, _ => absurd p.length_eq (by simp)
  | a :: t₁, b :: t₂, p, s₁, s₂, tf => by
    by_cases hab : a = b
    · subst hab
      have pt := (List.perm_cons a).1 p
      rw [sorted_unique pt (List.pairwise_cons.1 s₁).2 (List.pairwise_cons.1 s₂).2
        (fun x hx y hy => tf x (List.mem_cons_of_mem _ hx) y (List.mem_cons_of_mem _ hy))]
    · exfalso
      have hb : b ∈ t₁ := by
        rcases List.mem_cons.1 (p.mem_iff.2 List.mem_cons_self) with h | h
        · exact absurd h.symm hab
        · exact h
      have ha : a ∈ t₂ := by
        rcases List.mem_cons.1 (p.mem_iff.1 List.mem_cons_self) with h | h
        · exact absurd h hab
        · exact h
      exact hab (tf a List.mem_cons_self b (List.mem_cons_of_mem _ hb)
        ⟨(List.pairwise_cons.1 s₂).1 a ha, (List.pairwise_cons.1 s₁).1 b hb⟩)

theorem TieFree.perm {B : Builtins V} {keys : List Nat} {l₁ l₂ : List (Row V)}
    (h : TieFree B keys l₁) (p : l₂.Perm l₁) : TieFree B keys l₂ :=
  fun a ha b hb t => h a (p.mem_iff.1 ha) b (p.mem_iff.1 hb) t

theorem column_perm {i : Nat} {l₁ l₂ : List (Row V)} {a b : List V} (p : l₁.Perm l₂)
    (h₁ : column i l₁ = some a) (h₂ : column i l₂ = some b) : a.Perm b := by
  unfold column at h₁ h₂
  split at h₁
  · split at h₂
    · cases h₁
      cases h₂
      exact p.filterMap _
    · cases h₂
  · cases h₁

theorem column_some {i : Nat} {l₁ l₂ : List (Row V)} {a : List V} (p : l₁.Perm l₂)
    (h₁ : column i l₁ = some a) : ∃ b, column i l₂ = some b := by
  unfold column at h₁ ⊢
  split at h₁
  · rename_i hall
    rw [List.all_eq_true] at hall
    have : l₂.all (fun r => (r[i]?).isSome) = true :=
      List.all_eq_true.2 fun x hx => hall x (p.mem_iff.2 hx)
    exact ⟨_, if_pos this⟩
  · cases h₁

section RelFM
variable {α β : Type}

theorem relFM_total {R : α → Option β → Prop} {l : List α} {m : List β} (h : RelFM R l m) :
    ∀ a ∈ l, ∃ o, R a o := by
  induction h with
  | nil => intro a ha; cases ha
  | cons hR _ ih =>
    intro a ha
    rcases List.mem_cons.1 ha with rfl | ha
    · exact ⟨_, hR⟩
    · exact ih a ha

theorem relFM_eq_filterMap {R : α → Option β → Prop} {l : List α} {m : List β}
    (g : α → Option β) (h : RelFM R l m) (hg : ∀ a ∈ l, ∀ o, R a o → o = g a) :
    m = l.filterMap g := by
  induction h with
  | nil => rfl
  | @cons a l o m hR _ ih =>
    rw [List.filterMap_cons, ← hg a List.mem_cons_self o hR,
      ih fun x hx => hg x (List.mem_cons_of_mem _ hx)]
    cases o <;> rfl

/-- Two element-wise relations that agree on every element give images that agree up to order
    on lists that agree up to order. -/
theorem relFM_perm {R₁ R₂ : α → Option β → Prop} {l₁ l₂ : List α} {m₁ m₂ : List β}
    (h₁ : RelFM R₁ l₁ m₁) (h₂ : RelFM R₂ l₂ m₂) (p : l₁.Perm l₂)
    (self : ∀ a ∈ l₁, ∀ o o', R₁ a o → R₁ a o' → o = o')
    (cross : ∀ a ∈ l₁, ∀ o o', R₁ a o → R₂ a o' → o = o') : m₁.Perm m₂ := by
  classical
  have hg : ∀ a ∈ l₁, ∀ o, R₁ a o →
      o = (fun a => if h : ∃ o, R₁ a o then Classical.choose h else none) a := by
    intro a ha o ho
    have hex : ∃ o, R₁ a o := ⟨o, ho⟩
    simp only [dif_pos hex]
    exact self a ha o _ ho (Classical.choose_spec hex)
  rw [relFM_eq_filterMap _ h₁ hg, relFM_eq_filterMap _ h₂ ?_]
  · exact p.filterMap _
  · intro a ha o' ho'
    have ha₁ : a ∈ l₁ := p.mem_iff.2 ha
    obtain ⟨o, ho⟩ := relFM_total h₁ a ha₁
    rw [← cross a ha₁ o o' ho ho']
    exact hg a ha₁ o ho

end RelFM

variable [DecidableEq V]

/-- One row of a `SELECT`: its items when the condition holds, nothing when it does not. -/
def SelRow (B : Builtins V) (st : State V) (run : Run V) (env : List V) (cond : Expr V)
    (items : List (Expr V)) (r : Row V) (o : Option (Row V)) : Prop :=
  ∃ c, Eval B st run env r cond c ∧
    ((B.truthy c = true ∧ ∃ vs, EvalArgs B st run env r items vs ∧ o = some vs) ∨
     (B.truthy c = false ∧ o = none))

theorem evalRows_relFM {B : Builtins V} {st : State V} {run : Run V} {env : List V}
    {cond : Expr V} {items : List (Expr V)} {rows out : List (Row V)}
    (h : EvalRows B st run env cond items rows out) :
    RelFM (SelRow B st run env cond items) rows out :=
  match h with
  | .nil => .nil
  | .keep hc ht ha hr =>
    RelFM.cons (o := some _) ⟨_, hc, .inl ⟨ht, _, ha, rfl⟩⟩ (evalRows_relFM hr)
  | .drop hc hf hr =>
    RelFM.cons (o := none) ⟨_, hc, .inr ⟨hf, rfl⟩⟩ (evalRows_relFM hr)

theorem selRow_det {B : Builtins V} {st₁ st₂ : State V} {run : Run V} {env : List V}
    {cond : Expr V} {items : List (Expr V)} {r : Row V} {o o' : Option (Row V)}
    (dc : ∀ c c', Eval B st₁ run env r cond c → Eval B st₂ run env r cond c' → c = c')
    (di : ∀ vs ws, EvalArgs B st₁ run env r items vs → EvalArgs B st₂ run env r items ws →
      vs = ws)
    (h : SelRow B st₁ run env cond items r o) (h' : SelRow B st₂ run env cond items r o') :
    o = o' := by
  obtain ⟨c, hc, hk⟩ := h
  obtain ⟨c', hc', hk'⟩ := h'
  have hcc := dc c c' hc hc'
  subst hcc
  rcases hk with ⟨ht, vs, hvs, rfl⟩ | ⟨hf, rfl⟩ <;>
    rcases hk' with ⟨ht', ws, hws, rfl⟩ | ⟨hf', rfl⟩
  · rw [di vs ws hvs hws]
  · rw [ht] at hf'
    cases hf'
  · rw [hf] at ht'
    cases ht'
  · rfl

section Calls
variable {B : Builtins V} {st : State V} {run : Run V} {env : List V} {r : Row V}
  {f : String} {args : List (Expr V)} {v : V}

theorem call_deterministic (hf : B.fnClass f = .deterministic)
    (h : Eval B st run env r (.call f args) v) :
    ∃ vs, EvalArgs B st run env r args vs ∧ B.scalar f vs = some v := by
  cases h with
  | deterministic _ ha hs => exact ⟨_, ha, hs⟩
  | perStatement hf' _ _ => rw [hf] at hf'; cases hf'
  | volatile hf' _ => rw [hf] at hf'; cases hf'
  | routine hf' _ _ _ => rw [hf] at hf'; cases hf'

theorem call_perStatement (hf : B.fnClass f = .perStatement)
    (h : Eval B st run env r (.call f args) v) :
    ∃ vs, EvalArgs B st run env r args vs ∧ run.clock f vs = some v := by
  cases h with
  | deterministic hf' _ _ => rw [hf] at hf'; cases hf'
  | perStatement _ ha hs => exact ⟨_, ha, hs⟩
  | volatile hf' _ => rw [hf] at hf'; cases hf'
  | routine hf' _ _ _ => rw [hf] at hf'; cases hf'

theorem call_routine (hf : B.fnClass f = .routine)
    (h : Eval B st run env r (.call f args) v) :
    ∃ vs body, EvalArgs B st run env r args vs ∧ st.defs.functions f = some body ∧
      Eval B st run vs [] body v := by
  cases h with
  | deterministic hf' _ _ => rw [hf] at hf'; cases hf'
  | perStatement hf' _ _ => rw [hf] at hf'; cases hf'
  | volatile hf' _ => rw [hf] at hf'; cases hf'
  | routine _ ha hb he => exact ⟨_, _, ha, hb, he⟩

end Calls

theorem contains_perm {l₁ l₂ : List (Row V)} (p : l₁.Perm l₂) (x : Row V) :
    l₁.contains x = l₂.contains x := by
  rw [Bool.eq_iff_iff, List.contains_iff_mem, List.contains_iff_mem]
  exact p.mem_iff

mutual
/-- An expression with no source of nondeterminism. A per-statement call is admitted: its
    value is fixed by the statement run, which the determinacy theorems hold fixed. -/
inductive CleanE (B : Builtins V) (st : State V) (run : Run V) : Expr V → Prop
  | lit {v} : CleanE B st run (.lit v)
  | col {i} : CleanE B st run (.col i)
  | var {i} : CleanE B st run (.var i)
  | deterministic {f args} : B.fnClass f = .deterministic → CleanArgs B st run args →
      CleanE B st run (.call f args)
  | perStatement {f args} : B.fnClass f = .perStatement → CleanArgs B st run args →
      CleanE B st run (.call f args)
  /-- A routine call whose body has no source. -/
  | routine {f args} : B.fnClass f = .routine → CleanArgs B st run args →
      (∀ body, st.defs.functions f = some body → CleanE B st run body) →
      CleanE B st run (.call f args)
  | sub {q} : CleanQ B st run q → CleanE B st run (.sub q)
  | mem {e q} : CleanE B st run e → CleanQ B st run q → CleanE B st run (.mem e q)
  /-- An array keeps its rows' order: the subquery must return them in one order. -/
  | arr {q} : ExactQ B st run q → CleanE B st run (.arr q)

inductive CleanArgs (B : Builtins V) (st : State V) (run : Run V) : List (Expr V) → Prop
  | nil : CleanArgs B st run []
  | cons {e es} : CleanE B st run e → CleanArgs B st run es → CleanArgs B st run (e :: es)

/-- A query with no source of nondeterminism: it returns one bag of rows. -/
inductive CleanQ (B : Builtins V) (st : State V) (run : Run V) : Query V → Prop
  /-- A stored table, or a view whose body has no source. -/
  | rel {n} : (∀ q, st.tables n = none → st.defs.views n = some q → CleanQ B st run q) →
      CleanQ B st run (.rel n)
  | select {src cond items} : CleanQ B st run src → CleanE B st run cond →
      CleanArgs B st run items → CleanQ B st run (.select src cond items)
  /-- An aggregate that reads its inputs as a multiset. -/
  | aggBag {src f arg order} : CleanQ B st run src →
      (∀ env rows vs, EvalQ B st run env src rows → column arg rows = some vs →
        B.aggClass f vs = .bag) →
      CleanQ B st run (.agg src f arg order)
  /-- An exact aggregate whose `ORDER BY` has no ties on the rows it reads. -/
  | aggOrdered {src f arg order} : CleanQ B st run src →
      (∀ env rows vs, EvalQ B st run env src rows → column arg rows = some vs →
        B.aggClass f vs ≠ .approximate) →
      (∀ env rows, EvalQ B st run env src rows → TieFree B order rows) →
      CleanQ B st run (.agg src f arg order)
  | orderBy {src keys} : CleanQ B st run src → CleanQ B st run (.orderBy src keys)
  | limit {src n} : ExactQ B st run src → CleanQ B st run (.limit src n)
  /-- A window whose order has no ties on the rows it reads. -/
  | window {src f keys} : CleanQ B st run src →
      (∀ env rows, EvalQ B st run env src rows → TieFree B keys rows) →
      CleanQ B st run (.window src f keys)
  /-- A window function that gives tied rows the same value. -/
  | peers {src f keys} : CleanQ B st run src → B.winClass f = .peers →
      CleanQ B st run (.window src f keys)
  | unionAll {a b} : CleanQ B st run a → CleanQ B st run b → CleanQ B st run (.unionAll a b)

/-- A query with no source of nondeterminism that also returns its rows in one order. -/
inductive ExactQ (B : Builtins V) (st : State V) (run : Run V) : Query V → Prop
  | orderBy {src keys} : CleanQ B st run src →
      (∀ env rows, EvalQ B st run env src rows → TieFree B keys rows) →
      ExactQ B st run (.orderBy src keys)
  | limit {src n} : ExactQ B st run src → ExactQ B st run (.limit src n)
end

mutual
theorem det_e {B : Builtins V} {st₁ st₂ : State V} {run : Run V} {env : List V} {r : Row V}
    {e : Expr V} {a b : V} (hs : Same st₁ st₂) (hc : CleanE B st₁ run e)
    (h₁ : Eval B st₁ run env r e a) (h₂ : Eval B st₂ run env r e b) : a = b :=
  match hc, h₁, h₂ with
  | .lit, .lit, .lit => rfl
  | .col, .col x, .col y => Option.some.inj (x.symm.trans y)
  | .var, .var x, .var y => Option.some.inj (x.symm.trans y)
  | .deterministic hf ha, h₁, h₂ => by
    obtain ⟨vs, a₁, s₁⟩ := call_deterministic hf h₁
    obtain ⟨ws, a₂, s₂⟩ := call_deterministic hf h₂
    rw [det_args hs ha a₁ a₂] at s₁
    exact Option.some.inj (s₁.symm.trans s₂)
  | .perStatement hf ha, h₁, h₂ => by
    obtain ⟨vs, a₁, s₁⟩ := call_perStatement hf h₁
    obtain ⟨ws, a₂, s₂⟩ := call_perStatement hf h₂
    rw [det_args hs ha a₁ a₂] at s₁
    exact Option.some.inj (s₁.symm.trans s₂)
  | .routine hf ha hb, h₁, h₂ => by
    obtain ⟨vs, body, a₁, b₁, e₁⟩ := call_routine hf h₁
    obtain ⟨ws, body', a₂, b₂, e₂⟩ := call_routine hf h₂
    have hvw := det_args hs ha a₁ a₂
    subst hvw
    rw [← hs.defs, b₁] at b₂
    cases b₂
    exact det_e hs (hb body b₁) e₁ e₂
  | .sub hq, .subEmpty _, .subEmpty _ => rfl
  | .sub hq, .subEmpty x, .subOne y => absurd (det_q hs hq x y).length_eq (by simp)
  | .sub hq, .subOne x, .subEmpty y => absurd (det_q hs hq x y).length_eq (by simp)
  | .sub hq, .subOne x, .subOne y => by
    have p := det_q hs hq x y
    rw [List.perm_singleton] at p
    cases p
    rfl
  | .mem he hq, .mem e₁ q₁, .mem e₂ q₂ => by
    rw [det_e hs he e₁ e₂, contains_perm (det_q hs hq q₁ q₂)]
  | .arr hq, .arr q₁ c₁, .arr q₂ c₂ => by
    rw [det_exact hs hq q₁ q₂, c₂] at c₁
    cases c₁
    rfl
termination_by structural hc

theorem det_args {B : Builtins V} {st₁ st₂ : State V} {run : Run V} {env : List V}
    {r : Row V} {es : List (Expr V)} {a b : List V} (hs : Same st₁ st₂)
    (hc : CleanArgs B st₁ run es) (h₁ : EvalArgs B st₁ run env r es a)
    (h₂ : EvalArgs B st₂ run env r es b) : a = b :=
  match hc, h₁, h₂ with
  | .nil, .nil, .nil => rfl
  | .cons he hes, .cons e₁ es₁, .cons e₂ es₂ => by
    rw [det_e hs he e₁ e₂, det_args hs hes es₁ es₂]
termination_by structural hc

theorem det_q {B : Builtins V} {st₁ st₂ : State V} {run : Run V} {env : List V}
    {q : Query V} {x y : List (Row V)} (hs : Same st₁ st₂) (hc : CleanQ B st₁ run q)
    (h₁ : EvalQ B st₁ run env q x) (h₂ : EvalQ B st₂ run env q y) : x.Perm y :=
  match hc, h₁, h₂ with
  | .rel _, .table t₁ p₁, .table t₂ p₂ => p₁.trans ((hs.perm t₁ t₂).trans p₂.symm)
  | .rel _, .table t₁ _, .view n₂ _ _ => (hs.some_none t₁ n₂).elim
  | .rel _, .view n₁ _ _, .table t₂ _ => (hs.none_some n₁ t₂).elim
  | .rel hv, .view n₁ v₁ e₁, .view _ v₂ e₂ => by
    rw [← hs.defs, v₁] at v₂
    cases v₂
    exact det_q hs (hv _ n₁ v₁) e₁ e₂
  | .select hsrc hcond hitems, .select e₁ r₁ p₁, .select e₂ r₂ p₂ => by
    have m := relFM_perm (evalRows_relFM r₁) (evalRows_relFM r₂) (det_q hs hsrc e₁ e₂)
      (fun _ _ _ _ ho ho' => selRow_det
        (fun _ _ x y => det_e (Same.refl _) hcond x y)
        (fun _ _ x y => det_args (Same.refl _) hitems x y) ho ho')
      (fun _ _ _ _ ho ho' => selRow_det
        (fun _ _ x y => det_e hs hcond x y)
        (fun _ _ x y => det_args hs hitems x y) ho ho')
    exact p₁.trans (m.trans p₂.symm)
  | .aggBag hsrc hbag, .agg e₁ o₁ _ c₁ _ g₁, .agg e₂ o₂ _ c₂ _ g₂ => by
    have hp := det_q hs hsrc e₁ e₂
    obtain ⟨w, hw⟩ := column_some o₁ c₁
    have hcls := hbag _ _ _ e₁ hw
    have v₁w := column_perm o₁ c₁ hw
    have hv := B.bag_perm _ _ _ (by rw [B.aggClass_perm _ _ _ v₁w]; exact hcls)
      (column_perm (o₁.trans (hp.trans o₂.symm)) c₁ c₂)
    rw [g₁, g₂] at hv
    cases hv
    exact List.Perm.refl _
  | .aggBag hsrc hbag, .agg e₁ o₁ _ c₁ _ _, .approx e₂ c₂ ap => by
    have hp := det_q hs hsrc e₁ e₂
    obtain ⟨w, hw⟩ := column_some o₁ c₁
    have hcls := hbag _ _ _ e₁ hw
    rw [B.aggClass_perm _ _ _ (column_perm hp hw c₂), ap] at hcls
    cases hcls
  | .aggBag hsrc hbag, .approx e₁ c₁ ap, _ => by
    rw [hbag _ _ _ e₁ c₁] at ap
    cases ap
  | .aggOrdered hsrc _ htf, .agg e₁ o₁ s₁ c₁ _ g₁, .agg e₂ o₂ s₂ c₂ _ g₂ => by
    have hp := det_q hs hsrc e₁ e₂
    have heq := sorted_unique (o₁.trans (hp.trans o₂.symm)) s₁ s₂ ((htf _ _ e₁).perm o₁)
    subst heq
    rw [c₁] at c₂
    cases c₂
    rw [g₁] at g₂
    cases g₂
    exact List.Perm.refl _
  | .aggOrdered hsrc hna _, .agg e₁ o₁ _ c₁ _ _, .approx e₂ c₂ ap => by
    exfalso
    have hp := det_q hs hsrc e₁ e₂
    obtain ⟨w, hw⟩ := column_some o₁ c₁
    have hcls := hna _ _ _ e₁ hw
    rw [B.aggClass_perm _ _ _ (column_perm hp hw c₂)] at hcls
    exact hcls ap
  | .aggOrdered _ hna _, .approx e₁ c₁ ap, _ => (hna _ _ _ e₁ c₁ ap).elim
  | .orderBy hsrc, .orderBy e₁ p₁ _, .orderBy e₂ p₂ _ =>
    p₁.trans ((det_q hs hsrc e₁ e₂).trans p₂.symm)
  | .limit hsrc, .limit e₁, .limit e₂ => by
    rw [det_exact hs hsrc e₁ e₂]
  | .window hsrc htf, .window e₁ o₁ s₁ w₁ z₁, .window e₂ o₂ s₂ w₂ z₂ => by
    have hp := det_q hs hsrc e₁ e₂
    have heq := sorted_unique (o₁.trans (hp.trans o₂.symm)) s₁ s₂ ((htf _ _ e₁).perm o₁)
    subst heq
    rw [w₁] at w₂
    cases w₂
    exact z₁.trans z₂.symm
  | .peers hsrc hpeer, .window e₁ o₁ s₁ w₁ z₁, .window e₂ o₂ s₂ w₂ z₂ => by
    have hp := det_q hs hsrc e₁ e₂
    obtain ⟨vs, hw, hz⟩ := B.peers_perm _ _ _ _ _ hpeer (o₁.trans (hp.trans o₂.symm)) s₁ s₂ w₁
    rw [hw] at w₂
    cases w₂
    exact z₁.trans (hz.trans z₂.symm)
  | .unionAll ha hb, .unionAll a₁ b₁ p₁, .unionAll a₂ b₂ p₂ =>
    p₁.trans (((det_q hs ha a₁ a₂).append (det_q hs hb b₁ b₂)).trans p₂.symm)
termination_by structural hc

theorem det_exact {B : Builtins V} {st₁ st₂ : State V} {run : Run V} {env : List V}
    {q : Query V} {x y : List (Row V)} (hs : Same st₁ st₂) (hc : ExactQ B st₁ run q)
    (h₁ : EvalQ B st₁ run env q x) (h₂ : EvalQ B st₂ run env q y) : x = y :=
  match hc, h₁, h₂ with
  | .orderBy hsrc htf, .orderBy e₁ p₁ s₁, .orderBy e₂ p₂ s₂ =>
    sorted_unique (p₁.trans ((det_q hs hsrc e₁ e₂).trans p₂.symm)) s₁ s₂
      ((htf _ _ e₁).perm p₁)
  | .limit hsrc, .limit e₁, .limit e₂ => by
    rw [det_exact hs hsrc e₁ e₂]
termination_by structural hc
end

/-- **Expression determinacy.** -/
theorem expr_determinate {B : Builtins V} {st : State V} {run : Run V} {env : List V}
    {r : Row V} {e : Expr V} {a b : V} (hc : CleanE B st run e)
    (h₁ : Eval B st run env r e a) (h₂ : Eval B st run env r e b) : a = b :=
  det_e (Same.refl st) hc h₁ h₂

/-- **Query determinacy.** A query with no source returns one bag of rows. -/
theorem query_determinate {B : Builtins V} {st : State V} {run : Run V} {env : List V}
    {q : Query V} {x y : List (Row V)} (hc : CleanQ B st run q)
    (h₁ : EvalQ B st run env q x) (h₂ : EvalQ B st run env q y) : x.Perm y :=
  det_q (Same.refl st) hc h₁ h₂

/-- **Order determinacy.** A query with no source and an order without ties returns one
    list of rows. -/
theorem query_exact {B : Builtins V} {st : State V} {run : Run V} {env : List V}
    {q : Query V} {x y : List (Row V)} (hc : ExactQ B st run q)
    (h₁ : EvalQ B st run env q x) (h₂ : EvalQ B st run env q y) : x = y :=
  det_exact (Same.refl st) hc h₁ h₂

theorem defaultValue_det {B : Builtins V} {st₁ st₂ : State V} {run : Run V} {t : String}
    {a b : V} (hs : Same st₁ st₂)
    (hc : ∀ e, st₁.defs.defaults t = some e → CleanE B st₁ run e)
    (h₁ : DefaultValue B st₁ run t a) (h₂ : DefaultValue B st₂ run t b) : a = b := by
  cases h₁ with
  | none n₁ =>
    cases h₂ with
    | none _ => rfl
    | some s₂ _ => rw [← hs.defs, n₁] at s₂; cases s₂
  | some s₁ e₁ =>
    cases h₂ with
    | none n₂ => rw [← hs.defs, s₁] at n₂; cases n₂
    | some s₂ e₂ =>
      rw [← hs.defs, s₁] at s₂
      cases s₂
      exact det_e hs (hc _ s₁) e₁ e₂

theorem fill_cell_det {B : Builtins V} {st₁ st₂ : State V} {run : Run V} {t : String}
    {d : Bool} {r : Row V} {o o' : Option (Row V)} (hs : Same st₁ st₂)
    (hc : d = true → ∀ e, st₁.defs.defaults t = some e → CleanE B st₁ run e)
    (h₁ : if d then ∃ v, DefaultValue B st₁ run t v ∧ o = some (r ++ [v]) else o = some r)
    (h₂ : if d then ∃ v, DefaultValue B st₂ run t v ∧ o' = some (r ++ [v]) else o' = some r) :
    o = o' := by
  cases d with
  | false => exact h₁.trans h₂.symm
  | true =>
    obtain ⟨v, hv, rfl⟩ := h₁
    obtain ⟨w, hw, rfl⟩ := h₂
    rw [defaultValue_det hs (hc rfl) hv hw]

theorem upd_cell_det {B : Builtins V} {st₁ st₂ : State V} {run : Run V} {env : List V}
    {cond e : Expr V} {i : Nat} {r : Row V} {o o' : Option (Row V)} (hs : Same st₁ st₂)
    (hcond : CleanE B st₁ run cond) (he : CleanE B st₁ run e)
    (h₁ : ∃ c, Eval B st₁ run env r cond c ∧
      ((B.truthy c = true ∧ ∃ v, Eval B st₁ run env r e v ∧ o = some (r.set i v)) ∨
       (B.truthy c = false ∧ o = some r)))
    (h₂ : ∃ c, Eval B st₂ run env r cond c ∧
      ((B.truthy c = true ∧ ∃ v, Eval B st₂ run env r e v ∧ o' = some (r.set i v)) ∨
       (B.truthy c = false ∧ o' = some r))) : o = o' := by
  obtain ⟨c, hc, hk⟩ := h₁
  obtain ⟨c', hc', hk'⟩ := h₂
  have hcc := det_e hs hcond hc hc'
  subst hcc
  rcases hk with ⟨ht, v, hv, rfl⟩ | ⟨hf, rfl⟩ <;>
    rcases hk' with ⟨ht', w, hw, rfl⟩ | ⟨hf', rfl⟩
  · rw [det_e hs he hv hw]
  · rw [ht] at hf'
    cases hf'
  · rw [hf] at ht'
    cases ht'
  · rfl

theorem del_cell_det {B : Builtins V} {st₁ st₂ : State V} {run : Run V} {env : List V}
    {cond : Expr V} {r : Row V} {o o' : Option (Row V)} (hs : Same st₁ st₂)
    (hcond : CleanE B st₁ run cond)
    (h₁ : ∃ c, Eval B st₁ run env r cond c ∧
      ((B.truthy c = true ∧ o = none) ∨ (B.truthy c = false ∧ o = some r)))
    (h₂ : ∃ c, Eval B st₂ run env r cond c ∧
      ((B.truthy c = true ∧ o' = none) ∨ (B.truthy c = false ∧ o' = some r))) : o = o' := by
  obtain ⟨c, hc, hk⟩ := h₁
  obtain ⟨c', hc', hk'⟩ := h₂
  have hcc := det_e hs hcond hc hc'
  subst hcc
  rcases hk with ⟨ht, rfl⟩ | ⟨hf, rfl⟩ <;> rcases hk' with ⟨ht', rfl⟩ | ⟨hf', rfl⟩
  · rfl
  · rw [ht] at hf'
    cases hf'
  · rw [hf] at ht'
    cases ht'
  · rfl

mutual
/-- A statement with no source of nondeterminism, from the database `st`. A statement that
    runs after another is judged in each database the first may leave. -/
inductive CleanS (B : Builtins V) (run : Run V) : List V → State V → Stmt V → Prop
  /-- An insert whose query, and the `DEFAULT` it writes, have no source. -/
  | insert {env st t src d} : CleanQ B st run src →
      (d = true → ∀ e, st.defs.defaults t = some e → CleanE B st run e) →
      CleanS B run env st (.insert t src d)
  | update {env st t cond i e} : CleanE B st run cond → CleanE B st run e →
      CleanS B run env st (.update t cond i e)
  | delete {env st t cond} : CleanE B st run cond → CleanS B run env st (.delete t cond)
  | seq {env st a b} : CleanS B run env st a →
      (∀ st₁, Exec B run env st a st₁ → CleanS B run env st₁ b) →
      CleanS B run env st (.seq a b)
  /-- A loop over rows in one order, each iteration with no source. -/
  | forIn {env st q body} : ExactQ B st run q →
      (∀ rows, EvalQ B st run env q rows → CleanLoop B run env st body rows) →
      CleanS B run env st (.forIn q body)
  /-- A call of a procedure whose body has no source. -/
  | call {env st p} : (∀ body, st.defs.procedures p = some body → CleanS B run env st body) →
      CleanS B run env st (.call p)
  | skip {env st} : CleanS B run env st .skip

inductive CleanLoop (B : Builtins V) (run : Run V) :
    List V → State V → Stmt V → List (Row V) → Prop
  | nil {env st body} : CleanLoop B run env st body []
  | cons {env st body r rs} : CleanS B run (r ++ env) st body →
      (∀ st₁, Exec B run (r ++ env) st body st₁ → CleanLoop B run env st₁ body rs) →
      CleanLoop B run env st body (r :: rs)
end

mutual
theorem det_s {B : Builtins V} {run : Run V} {env : List V} {st₁ st₂ o₁ o₂ : State V}
    {s : Stmt V} (hs : Same st₁ st₂) (hc : CleanS B run env st₁ s)
    (h₁ : Exec B run env st₁ s o₁) (h₂ : Exec B run env st₂ s o₂) : Same o₁ o₂ :=
  match hc, h₁, h₂ with
  | .insert hsrc hdef, .insert t₁ e₁ f₁, .insert t₂ e₂ f₂ =>
    hs.setTable ((hs.perm t₁ t₂).append (relFM_perm f₁ f₂ (det_q hs hsrc e₁ e₂)
      (fun _ _ _ _ x y => fill_cell_det (Same.refl _) hdef x y)
      (fun _ _ _ _ x y => fill_cell_det hs hdef x y)))
  | .update hcond he, .update t₁ u₁, .update t₂ u₂ =>
    hs.setTable (relFM_perm u₁ u₂ (hs.perm t₁ t₂)
      (fun _ _ _ _ x y => upd_cell_det (Same.refl _) hcond he x y)
      (fun _ _ _ _ x y => upd_cell_det hs hcond he x y))
  | .delete hcond, .delete t₁ d₁, .delete t₂ d₂ =>
    hs.setTable (relFM_perm d₁ d₂ (hs.perm t₁ t₂)
      (fun _ _ _ _ x y => del_cell_det (Same.refl _) hcond x y)
      (fun _ _ _ _ x y => del_cell_det hs hcond x y))
  | .seq ha hb, .seq a₁ b₁, .seq a₂ b₂ => det_s (det_s hs ha a₁ a₂) (hb _ a₁) b₁ b₂
  | .forIn hq hl, .forIn e₁ l₁, .forIn e₂ l₂ => by
    have heq := det_exact hs hq e₁ e₂
    subst heq
    exact det_loop hs (hl _ e₁) l₁ l₂
  | .call hp, .call p₁ x₁, .call p₂ x₂ => by
    rw [← hs.defs, p₁] at p₂
    cases p₂
    exact det_s hs (hp _ p₁) x₁ x₂
  | .skip, .skip, .skip => hs
termination_by structural hc

theorem det_loop {B : Builtins V} {run : Run V} {env : List V} {st₁ st₂ o₁ o₂ : State V}
    {body : Stmt V} {rows : List (Row V)} (hs : Same st₁ st₂)
    (hc : CleanLoop B run env st₁ body rows) (h₁ : Loop B run env body st₁ rows o₁)
    (h₂ : Loop B run env body st₂ rows o₂) : Same o₁ o₂ :=
  match hc, h₁, h₂ with
  | .nil, .nil, .nil => hs
  | .cons hb hr, .cons x₁ l₁, .cons x₂ l₂ => det_loop (det_s hs hb x₁ x₂) (hr _ x₁) l₁ l₂
termination_by structural hc
end

/-- **Statement determinacy.** A statement with no source of nondeterminism, run twice in one
    statement run from databases that agree up to the order of stored rows, ends in databases
    that agree up to the order of stored rows. -/
theorem exec_determinate {B : Builtins V} {run : Run V} {env : List V}
    {st₁ st₂ o₁ o₂ : State V} {s : Stmt V} (hs : Same st₁ st₂) (hc : CleanS B run env st₁ s)
    (h₁ : Exec B run env st₁ s o₁) (h₂ : Exec B run env st₂ s o₂) : Same o₁ o₂ :=
  det_s hs hc h₁ h₂

end BqNondet
