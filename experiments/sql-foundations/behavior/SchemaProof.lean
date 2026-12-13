import RustSchema
import RegistrySqlx

namespace BoundSchema
open PremiseRegistry RustAdmission ProofAdmission

/-- The supported type aliases, grouped independently of the match arms. -/
def families : List (String × List String) :=
  [("INT64", ["INT64","INT","INTEGER","BIGINT","SMALLINT","TINYINT","BYTEINT"]),
   ("FLOAT64", ["FLOAT64","FLOAT","DOUBLE"]),
   ("NUMERIC", ["NUMERIC","DECIMAL"]),
   ("BIGNUMERIC", ["BIGNUMERIC","BIGDECIMAL"]),
   ("STRING", ["STRING","VARCHAR","CHAR","TEXT"]),
   ("BOOL", ["BOOL","BOOLEAN"])]

theorem alias_table :
    aliases = families.flatMap (fun f => f.2.map (fun a => (a,f.1))) ∧
    (aliases.map Prod.fst).Nodup := by decide

theorem canonical (raw : String) :
    baseType raw = ((families.flatMap (fun f => f.2.map (fun a => (a,f.1)))).lookup
      (headName (upper raw))).getD (upper raw) := by
  rw [baseType,alias_table.1]

/-- No FLOAT64 alias is eligible, even with a parameter suffix. -/
theorem floating_alias (raw : String)
    (h : headName (upper raw) ∈ ["FLOAT64","FLOAT","DOUBLE"]) :
    baseType raw = "FLOAT64" ∧ eligible (baseType raw) = false ∧
      decimal (baseType raw) = false := by
  have b : baseType raw = "FLOAT64" := by
    simp only [List.mem_cons, List.not_mem_nil, or_false] at h
    rcases h with h|h|h <;> simp only [baseType,h] <;> rfl
  rw [b]
  decide

def permitted := ["INT64","NUMERIC","BIGNUMERIC","BOOL","DATE","DATETIME","TIME","TIMESTAMP"]

theorem eligible_iff (b : String) : eligible b = true ↔ b ∈ permitted := by
  constructor
  · intro h
    cases eq : domains.lookup b with
    | none => simp [eligible, eq] at h
    | some d =>
      obtain ⟨l,r,split,_⟩ := List.lookup_eq_some_iff.mp eq
      have mem : (b,d) ∈ domains := by simp [split]
      have checked : domains.all (fun p => !eligible p.1 || permitted.contains p.1) = true :=
        by decide
      simpa [h] using List.all_eq_true.mp checked _ mem
  · intro h
    have checked : permitted.all eligible = true := by decide
    exact List.all_eq_true.mp checked _ h

theorem decimal_iff (b : String) :
    decimal b = true ↔ b = "NUMERIC" ∨ b = "BIGNUMERIC" := by
  simp [decimal]

theorem resolution (keys : List String) (wanted found : String) :
    resolve keys wanted = some found ↔
      (wanted ∈ keys ∧ wanted = found) ∨
      (wanted ∉ keys ∧ keys.filter (fun k => k.endsWith ("." ++ wanted)) = [found]) := by
  unfold resolve
  by_cases h : wanted ∈ keys
  · simp [h]
  simp only [h, if_false, false_and, not_false_eq_true, true_and, false_or]
  cases keys.filter (fun k => k.endsWith ("." ++ wanted)) with
  | nil => simp
  | cons k ks => cases ks <;> simp

theorem parent_source (db : Catalog) (f : Foreign) :
    let keys := db.map Table.name
    let wanted := normalize f.parent
    let candidates := keys.filter (fun k => k.endsWith ("." ++ wanted))
    (wanted ∈ keys ∧ parent db f = wanted) ∨
    (wanted ∉ keys ∧ candidates = [parent db f]) ∨
    (wanted ∉ keys ∧ candidates.length ≠ 1 ∧ parent db f = f.parent) := by
  dsimp only [parent]
  cases eq : resolve (db.map Table.name) (normalize f.parent) with
  | some v =>
    rcases (resolution ..).mp eq with ⟨h,rfl⟩ | ⟨h,k⟩
    · exact .inl ⟨h,rfl⟩
    · exact .inr (.inl ⟨h,k⟩)
  | none =>
    have miss (k : String) := mt (resolution (db.map Table.name) (normalize f.parent) k).mpr
      (show resolve (db.map Table.name) (normalize f.parent) ≠ some k by simp [eq])
    have absent : normalize f.parent ∉ db.map Table.name :=
      fun h => miss _ (.inl ⟨h,rfl⟩)
    refine .inr (.inr ⟨absent,?_,rfl⟩)
    intro one
    obtain ⟨v,h⟩ := List.length_eq_one_iff.mp one
    exact miss v (.inr ⟨absent,h⟩)

end BoundSchema
