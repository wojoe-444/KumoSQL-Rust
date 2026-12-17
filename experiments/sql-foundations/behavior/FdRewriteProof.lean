import TieProof
import CanonicalProof
import HiddenKeys

/- The rewrites of fd_rewrite::simplify_query on list models (VP-03.O12).

   Each rewrite rests on dependencies that hold on the rows it groups,
   partitions or deduplicates. Those premises are what Rust lists. Grouping
   equality is value equality here (NULL equals NULL), as GROUP BY and
   PARTITION BY read it. HiddenKeys.exactLaw covers GROUP BY k, h against
   DISTINCT k. Scoped dependencies, joins of several sources, SQL types and
   the AST rewriting itself stay trusted. -/
namespace FdRewrite
open TieGate

/-- Dropping a determined PARTITION BY (or GROUP BY) column keeps the same
    classes: on rows satisfying the dependencies, rows agree on the shorter
    cover exactly when they agree on the original one, provided the closure
    of the shorter cover contains the dropped columns. -/
theorem same_classes {fds : List Fd} {rows : List Row} (hold : ∀ f ∈ fds, f.Holds rows)
    {kept dropped : List Nat} {n : Nat} (determined : ∀ c ∈ dropped, c ∈ closure fds kept n)
    {a b : Row} (ha : a ∈ rows) (hb : b ∈ rows) :
    Agree (kept ++ dropped) a b ↔ Agree kept a b := by
  constructor
  · exact fun h c hc => h c (List.mem_append_left _ hc)
  · intro h c hc
    rcases List.mem_append.mp hc with k | d
    · exact h c k
    · exact closure_sound hold ha hb n h c (determined c d)

/-- One output row per group of `k`, reading `h` from a row of the group (as
    MAX or ANY_VALUE would, when every row of the group has the same `h`). -/
def readAt {K H : Type} [DecidableEq K] (rows : List (K × H)) (k : K) (default : H) : H :=
  ((rows.find? fun r => decide (r.1 = k)).map Prod.snd).getD default

/-- GROUP BY k, h and GROUP BY k reading h from the group return the same
    rows when k determines h. -/
theorem drop_determined {K H : Type} [DecidableEq K] [DecidableEq H]
    (rows : List (K × H)) (valid : HiddenKeys.Determines rows) (default : H) :
    HiddenKeys.dedup rows =
      (HiddenKeys.dedup (rows.map Prod.fst)).map fun k => (k, readAt rows k default) := by
  rw [← HiddenKeys.commute valid, List.map_map]
  conv => lhs; rw [← List.map_id (HiddenKeys.dedup rows)]
  apply List.map_congr_left
  intro p hp
  have mem : p ∈ rows := by
    have sub : ∀ {l : List (K × H)} {x}, x ∈ HiddenKeys.dedup l → x ∈ l := by
      intro l x h
      induction l with
      | nil => cases h
      | cons y ys ih =>
        unfold HiddenKeys.dedup at h
        split at h
        · exact List.mem_cons_of_mem _ (ih h)
        · rcases List.mem_cons.mp h with rfl | h
          · exact List.mem_cons_self ..
          · exact List.mem_cons_of_mem _ (ih h)
    exact sub hp
  simp only [Function.comp, readAt, id]
  cases f : rows.find? (fun r => decide (r.1 = p.1)) with
  | none => exact absurd (List.find?_eq_none.mp f p mem) (by simp)
  | some q =>
    have hq := List.mem_of_find?_eq_some f
    have e : q.1 = p.1 := by simpa using List.find?_some f
    simp [valid q hq p mem e]

/-- Negative control: without the dependency, reading h from the group loses
    a row. -/
theorem drop_counterexample :
    HiddenKeys.dedup [(1, 2), (1, 3)] ≠
      (HiddenKeys.dedup ([(1, 2), (1, 3)].map Prod.fst)).map
        fun k => (k, readAt [(1, 2), (1, 3)] k 0) := by decide

theorem map_agree : ∀ {out : List Nat} {a b : Row}, out.map a = out.map b → Agree out a b
  | [], _, _, _ => fun _ h => by cases h
  | _ :: _, _, _, e => by
    simp only [List.map_cons, List.cons.injEq] at e
    intro d hd
    rcases List.mem_cons.mp hd with rfl | hd
    · exact e.1
    · exact map_agree e.2 d hd

/-- DISTINCT is dropped when the closure of the output columns contains a
    unique key of the source: the output rows are already distinct. -/
theorem distinct_by_closure {fds : List Fd} {rows : List Row} {key out : List Nat} {n : Nat}
    (hold : ∀ f ∈ fds, f.Holds rows) (unique : Unique key rows)
    (covered : ∀ c ∈ key, c ∈ closure fds out n) :
    CanonicalForm.distinct (rows.map fun r => out.map r) = rows.map fun r => out.map r := by
  apply CanonicalForm.distinct_nodup
  rw [List.nodup_iff_pairwise_ne, List.pairwise_map]
  exact (covered_no_tie hold unique covered).imp fun apart e => apart (map_agree e)

#print axioms same_classes
#print axioms drop_determined
#print axioms drop_counterexample
#print axioms map_agree
#print axioms distinct_by_closure

end FdRewrite
