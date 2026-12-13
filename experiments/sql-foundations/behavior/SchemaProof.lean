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

/-- Read the remaining components independently of the mutable output list.
    A dot always separates parts. Backticks affect whitespace retention. -/
def components : List Char → Bool → String → List String
  | [], _, part => if part.isEmpty then [] else [part]
  | c :: cs, quoted, part =>
    if c == '`' then components cs (!quoted) part
    else if c == '.' then
      (if part.isEmpty then [] else [part]) ++ components cs quoted ""
    else if space c && !quoted then components cs quoted part
    else components cs quoted (part.push c)

theorem scan_parts (cs : List Char) (p : Parts) :
    (cs.foldl partStep p).flush.done = p.done ++ components cs p.quoted p.part := by
  induction cs generalizing p with
  | nil => simp only [List.foldl_nil, Parts.flush, components]; split <;> simp
  | cons c cs ih =>
    rw [List.foldl_cons, ih, components, partStep]
    split
    · rfl
    split
    · unfold Parts.flush
      split
      · rename_i h
        have empty : p.part = "" := by
          revert h
          generalize p.part = s
          cases s with
          | mk data =>
            cases data with
            | nil => exact fun _ => rfl
            | cons c cs =>
              intro eq
              have zero := congrArg String.Pos.byteIdx (beq_iff_eq.mp eq)
              change String.utf8ByteSize.go cs + c.utf8Size = 0 at zero
              have := c.utf8Size_pos
              omega
        simp [empty]
      · simp
    split <;> rfl

theorem join_tail (xs ys : List String) (ne : xs ≠ []) :
    joinDots (xs ++ ys) = ys.foldl (fun a b => a ++ "." ++ b) (joinDots xs) := by
  cases xs with
  | nil => contradiction
  | cons => simp [joinDots, List.foldl_append]

theorem dotted_parts (parts : List String) : dotted parts = joinDots parts := by
  unfold dotted
  generalize h : parts.reverse = rev
  have back : parts = rev.reverse := by simp [← h]
  rw [back]
  match rev with
  | [] | [_] | [_,_] => rfl
  | name :: dataset :: p :: ps =>
    change joinDots [joinDots (p :: ps).reverse, dataset, name] = _
    rw [List.reverse_cons (a := name), join_tail _ _ (by simp),
      List.reverse_cons (a := dataset), join_tail _ _ (by simp)]
    rfl

theorem normalize_eq (s : String) :
    normalize s = joinDots (components (trim s.toList) false "") := by
  rw [normalize, dotted_parts, scan_parts]
  rfl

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

def TypeSource (key : String) (ct : String × String) (label : String) : Prop :=
  let b := baseType ct.2
  let name := key ++ "." ++ ct.1
  (b ∈ permitted ∧ name ++ " holds " ++ b ++ " values (declared type)" = label) ∨
  ((b = "NUMERIC" ∨ b = "BIGNUMERIC") ∧
    name ++ " holds exact NUMERIC values (declared type)" = label)

def Declared (t : Table) (label : String) : Prop :=
  (t.columns ≠ [] ∧ t.name ++ " has exactly its declared columns (declared)" = label) ∨
  ∃ ct ∈ t.types, TypeSource t.name ct label

def scopeText (key : String) (s : Scoped) : String :=
  "(" ++ String.intercalate ", " s.columns ++ ") is unique in " ++ key ++
    " among the rows where " ++ (if s.scope.length == 1 then String.intercalate "" s.scope
       else String.intercalate " AND " (s.scope.map (fun term => "(" ++ term ++ ")"))) ++
    (if s.sqlEquality then " (declared scoped key, rows with a NULL key column exempt)"
     else " (declared scoped key)")

def foreignText (db : Catalog) (key : String) (f : Foreign) : String :=
  key ++ "(" ++ String.intercalate ", " f.columns ++ ") references " ++ parent db f ++
    "(" ++ String.intercalate ", " f.parentColumns ++ ") (declared foreign key)"

def Fact (db : Catalog) (t : Table) (label : String) : Prop :=
  (∃ c ∈ t.notNull, t.name ++ "." ++ c ++ " is NOT NULL (declared)" = label) ∨
  (∃ c ∈ t.notNan, t.name ++ "." ++ c ++ " is not NaN (declared)" = label) ∨
  (∃ k ∈ t.keys, "(" ++ String.intercalate ", " k ++ ") is unique in " ++ t.name ++
    " (declared key)" = label) ∨
  (∃ s ∈ t.scopedKeys, scopeText t.name s = label) ∨
  (∃ f ∈ t.foreignKeys, foreignText db t.name f = label)

theorem scope_text (key : String) (s : Scoped) :
    row (scopedWrite key s) = (scopeText key s, .DeclaredFact) := by
  cases h : s.sqlEquality <;> simp [scopeText, scopedWrite, row, suffix, h]

theorem foreign_text (db : Catalog) (key : String) (f : Foreign) :
    row (foreignWrite db key f) = (foreignText db key f, .DeclaredFact) := by rfl

theorem type_rows (key : String) (ct : String × String) (label : String) (k : Kind) :
    (label,k) ∈ (typeWrites key ct).map row ↔ TypeSource key ct label ∧ k = .DeclaredType := by
  simp only [typeWrites, TypeSource, List.map_append, List.mem_append, eligible_iff, decimal_iff]
  split <;> split <;> simp_all [row, suffix, eq_comm] <;> grind

theorem column_row (t : Table) (label : String) (k : Kind) :
    (label,k) ∈ (columnWrites t).map row ↔
      (t.columns ≠ [] ∧ t.name ++ " has exactly its declared columns (declared)" = label) ∧
      k = .DeclaredType := by
  cases h : t.columns <;> simp [columnWrites, h, row, suffix, eq_comm]

theorem table_rows (db : Catalog) (t : Table) (label : String) (k : Kind) :
    (label,k) ∈ (tableWrites db t).map row ↔
      (Declared t label ∧ k = .DeclaredType) ∨ (Fact db t label ∧ k = .DeclaredFact) := by
  simp only [tableWrites, List.map_append, List.mem_append, column_row,
    List.map_flatMap, List.mem_flatMap, type_rows, List.map_map]
  simp only [List.mem_map, Function.comp_apply, scope_text, foreign_text, Declared, Fact]
  simp only [row, suffix, Prod.mk.injEq, ← and_assoc, exists_and_right, or_and_right, or_assoc,
    eq_comm (a := k)]

def Origin (db : Catalog) (label : String) (k : Kind) : Prop :=
  ∃ t ∈ db, (Declared t label ∧ k = .DeclaredType) ∨ (Fact db t label ∧ k = .DeclaredFact)

theorem event_iff (db : Catalog) (label : String) (k : Kind) :
    (label,k) ∈ (events db).map row ↔ Origin db label k := by
  simp only [events, List.map_flatMap, List.mem_flatMap, table_rows, Origin]

def Registered (schema : Option Catalog) (label : String) (k : Kind) : Prop :=
  (label,k) ∈ expected ∨ ∃ db, schema = some db ∧
    ((label,k) = (note,Kind.DeclaredFact) ∨ Origin db label k)

theorem lookup_iff (schema : Option Catalog) (label : String) (k : Kind) :
    build (trace schema) label = some k ↔ Registered schema label k := by
  rw [registered]
  cases schema <;> simp [trace, writes, fixed_kinds, Registered, event_iff]

theorem declared_iff (schema : Option Catalog) (label : String) :
    build (trace schema) label = some .DeclaredType ↔
      ∃ db, schema = some db ∧ ∃ t ∈ db, Declared t label := by
  have ne : (label,Kind.DeclaredType) ∉ expected := by
    have h : Kind.DeclaredType ∉ expected.map Prod.snd := by decide
    exact fun m => h (List.mem_map.mpr ⟨_,m,rfl⟩)
  rw [lookup_iff, Registered, or_iff_right ne]
  simp [Origin]

theorem fact_iff (schema : Option Catalog) (label : String) (real : label ≠ note) :
    build (trace schema) label = some .DeclaredFact ↔
      ∃ db, schema = some db ∧ ∃ t ∈ db, Fact db t label := by
  have ne : (label,Kind.DeclaredFact) ∉ expected := by
    have h : Kind.DeclaredFact ∉ expected.map Prod.snd := by decide
    exact fun m => h (List.mem_map.mpr ⟨_,m,rfl⟩)
  rw [lookup_iff, Registered, or_iff_right ne]
  simp [Origin, real]

theorem fact_event {db : Catalog} {t : Table} {label : String}
    (mem : t ∈ db) (h : Fact db t label) :
    ∃ e ∈ events db, (row e).1 = label ∧ intended e.1 = .DeclaredFact := by
  have source := (event_iff db label .DeclaredFact).mpr ⟨t,mem,.inr ⟨h,rfl⟩⟩
  obtain ⟨e,inDb,eq⟩ := List.mem_map.mp source
  have text := congrArg Prod.fst eq
  exact ⟨e,inDb,text,(schema_kinds e.1).symm.trans (congrArg Prod.snd eq)⟩

theorem requires_authority {db : Catalog} {t : Table} {label : String}
    {p : Policy} {a : Input} {s : Signals} {labels : List String}
    (mem : t ∈ db) (h : Fact db t label) (used : label ∈ labels) (distinct : s.sameQuery = false)
    (pass : admitUse p {a with
      premises := classify s (build (trace (some db))) note labels} = true) :
    p.facts = true := by
  obtain ⟨e,_,rfl,kind⟩ := fact_event mem h
  exact (fact_policy used kind distinct pass).1

theorem fact_not_note {db : Catalog} {t : Table} {label : String}
    (mem : t ∈ db) (h : Fact db t label) : label ≠ note := by
  obtain ⟨e,_,rfl,_⟩ := fact_event mem h
  intro eq
  have clash := independent e
  rw [eq, distinct_labels.2.2] at clash
  contradiction

theorem containment_authority {db : Catalog} {t : Table} {label : String}
    {p : Directional.Request} {pair : Option Directional.Shape} {r : Directional.Report}
    (mem : t ∈ db) (h : Fact db t label) (used : label ∈ r.assumptions)
    (pass : Directional.usable p (build (trace (some db))) note pair r = true) :
    p.admission.facts = true := by
  have real := fact_not_note mem h
  exact Directional.facts_required pass used
    ((fact_iff _ _ real).mpr ⟨db,rfl,t,mem,h⟩) real

/-- Both directions matter. Each restored entry has an origin, and every
    required label survives restoration under its original kind. -/
theorem sqlx_iff {schema : Option Catalog} {l r : RustSqlx.Prepared} {rows : Rows}
    (ok : check (trace schema) l r rows = true) (raw : String) (k : Kind) :
    RustSqlx.registry l.names rows raw = some k ↔
      ∃ label, Registered schema label k ∧ RustSqlx.restore r.names label = raw := by
  constructor
  · intro hit
    simp only [check, Bool.and_eq_true] at ok
    have names := (RustSqlx.same_inputs ok.2).2.2.2.2.2.1
    unfold RustSqlx.registry at hit
    obtain ⟨before,after,split,_⟩ := List.lookup_eq_some_iff.mp hit
    have mem : (raw,k) ∈ rows.reverse.map (fun e => (RustSqlx.restore l.names e.label,e.kind)) :=
      by simp [split]
    obtain ⟨e,h,eq⟩ := List.mem_map.mp mem
    obtain ⟨text,kind⟩ := Prod.mk.inj eq
    rw [names] at text
    exact ⟨e.label,(lookup_iff ..).mp ((exact_iff ok.1.1.1 ..).mpr
      ⟨e,List.mem_reverse.mp h,rfl,kind⟩),text⟩
  · rintro ⟨label,known,rfl⟩
    exact (transfer ok ((lookup_iff ..).mpr known)).1

theorem sqlx_authority {db : Catalog} {t : Table} {label : String}
    {l r : RustSqlx.Prepared} {rows : Rows} {p : Policy} {a : Input} {s : Signals}
    {labels : List String} (ok : check (trace (some db)) l r rows = true)
    (mem : t ∈ db) (h : Fact db t label) (used : RustSqlx.restore r.names label ∈ labels)
    (distinct : s.sameQuery = false)
    (pass : admitUse p {a with
      premises := classify s (RustSqlx.registry l.names rows) note labels} = true) :
    p.facts = true := by
  obtain ⟨e,occurs,rfl,kind⟩ := fact_event mem h
  exact restored_fact (es := events db) ok occurs kind used distinct pass

#print axioms alias_table
#print axioms canonical
#print axioms floating_alias
#print axioms eligible_iff
#print axioms decimal_iff
#print axioms scan_parts
#print axioms join_tail
#print axioms dotted_parts
#print axioms normalize_eq
#print axioms resolution
#print axioms parent_source
#print axioms scope_text
#print axioms foreign_text
#print axioms type_rows
#print axioms column_row
#print axioms table_rows
#print axioms event_iff
#print axioms lookup_iff
#print axioms declared_iff
#print axioms fact_iff
#print axioms fact_event
#print axioms requires_authority
#print axioms fact_not_note
#print axioms containment_authority
#print axioms sqlx_iff
#print axioms sqlx_authority
end BoundSchema
