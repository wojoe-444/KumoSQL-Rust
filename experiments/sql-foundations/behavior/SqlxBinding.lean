import RustSqlx

namespace RustSqlx

theorem pair_iff (l r : Prepared) :
    pair l r = true ↔ l.blocks = r.blocks ∧ l.names = r.names ∧
      (l.dynamic = true ∨ r.dynamic = true → l.source = r.source) := by
  simp [pair]
  grind

theorem static_iff (i : Prepared) :
    staticQuery i = true ↔ i.names ≠ [] ∧ i.dynamic = false ∧ i.blocks = [] := by
  simp [staticQuery, interpolated, and_assoc]

/-- Effective lookup after any number of insertions. Targets are read
    from the original catalog, even if they are also sentinel names. -/
theorem binding_lookup {α : Type} (tables : Catalog α) (targets : Entries)
    (unique : (targets.map Prod.fst).Nodup) (k : String) :
    bindings tables targets k =
      (tables k).or ((targets.lookup k).bind tables) := by
  let step := fun (out : Catalog α) (p : String × String) =>
    match tables p.2 with
    | none => out
    | some columns =>
      if !(tables p.1).isSome then
        fun q => if q = p.1 then some columns else out q
      else out
  have aux (xs : Entries) (nd : (xs.map Prod.fst).Nodup) (out : Catalog α)
      (base : k ∈ xs.map Prod.fst → out k = tables k) :
      xs.foldl step out k = (out k).or ((xs.lookup k).bind tables) := by
    induction xs generalizing out with
    | nil => simp
    | cons p xs ih =>
      obtain ⟨key,t⟩ := p
      simp only [List.map_cons, List.nodup_cons] at nd
      rw [List.foldl_cons, ih nd.2 _ (by
        intro mem
        have ne : k ≠ key := fun h => nd.1 (h ▸ mem)
        have e := base (by simp [mem])
        cases h : tables t <;> simp [step, h, e] <;> split <;> simp [ne,e])]
      by_cases eq : k = key
      · subst key
        have e := base (by simp)
        have no : xs.lookup k = none := by
          apply List.lookup_eq_none_iff.mpr
          intro p hp
          exact bne_iff_ne.mpr fun e => nd.1 (List.mem_map.mpr ⟨p,hp,e.symm⟩)
        cases h : tables t <;> cases f : tables k <;>
          simp [step, h, e, f, no]
      · rw [List.lookup_cons, show (k == key) = false from beq_eq_false_iff_ne.mpr eq]
        cases h : tables t <;> simp [step,h] <;> split <;> simp [eq]
  exact aux targets unique tables (fun _ => rfl)

theorem restore_step (names : Entries) (k original text : String) :
    restore ((k,original) :: names) text =
      restore names ((text.replace (quoted k) original).replace k original) := by
  rfl

#print axioms pair_iff
#print axioms static_iff
#print axioms binding_lookup
#print axioms restore_step
end RustSqlx
