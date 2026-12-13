import SchemaProof

namespace BoundSchema
open PremiseRegistry RustAdmission

/-- A conservative development check. Even repeated identical declarations
    require review if two writes share a label before SQLX restoration. -/
def separated (db : Catalog) :=
  decide ((events db).map (fun e => (row e).1)).Nodup

def validate (db : Catalog) (l r : RustSqlx.Prepared) (rows : Rows) :=
  separated db && check (trace (some db)) l r rows

def Source (db : Catalog) (t : Table) (label : String) : Prop :=
  Declared t label ∨ Fact db t label

theorem source_write {db : Catalog} {t : Table} {label : String}
    (src : Source db t label) :
    label ∈ (tableWrites db t).map (fun e => (row e).1) := by
  have h : ∃ k, (label,k) ∈ (tableWrites db t).map row := by
    rcases src with ty | fact
    · exact ⟨.DeclaredType,(table_rows ..).mpr (.inl ⟨ty,rfl⟩)⟩
    · exact ⟨.DeclaredFact,(table_rows ..).mpr (.inr ⟨fact,rfl⟩)⟩
  obtain ⟨_,hit⟩ := h
  obtain ⟨e,mem,eq⟩ := List.mem_map.mp hit
  exact List.mem_map.mpr ⟨e,mem,congrArg Prod.fst eq⟩

theorem unique_table {db : Catalog} {t u : Table} {label : String}
    (ok : separated db = true) (ht : t ∈ db) (hu : u ∈ db)
    (a : Source db t label) (b : Source db u label) : t = u := by
  simp only [separated, decide_eq_true_eq, events, List.map_flatMap,
    List.Nodup, List.pairwise_flatMap] at ok
  obtain ⟨i,hi,rfl⟩ := List.mem_iff_getElem.mp ht
  obtain ⟨j,hj,rfl⟩ := List.mem_iff_getElem.mp hu
  have diff := List.pairwise_iff_getElem.mp ok.2
  rcases Nat.lt_trichotomy i j with lt | eq | gt
  · exact False.elim (diff i j hi hj lt _ (source_write a) _ (source_write b) rfl)
  · subst j
    rfl
  · exact False.elim (diff j i hj hi gt _ (source_write b) _ (source_write a) rfl)

theorem represented {db : Catalog} {t : Table} {label : String}
    {rows : Rows} {l r : RustSqlx.Prepared}
    (ok : validate db l r rows = true) (mem : t ∈ db) (src : Source db t label) :
    ∃ e ∈ rows, e.label = label := by
  obtain ⟨_,checked⟩ := Bool.and_eq_true_iff.mp ok
  simp only [check, Bool.and_eq_true] at checked
  have present : ∃ k, Registered (some db) label k := by
    rcases src with ty | fact
    · exact ⟨.DeclaredType,.inr ⟨db,rfl,.inr ⟨t,mem,.inl ⟨ty,rfl⟩⟩⟩⟩
    · exact ⟨.DeclaredFact,.inr ⟨db,rfl,.inr ⟨t,mem,.inr ⟨fact,rfl⟩⟩⟩⟩
  obtain ⟨k,h⟩ := present
  obtain ⟨e,m,eq,_⟩ := (exact_iff checked.1.1.1 _ _).mp ((lookup_iff ..).mpr h)
  exact ⟨e,m,eq⟩

/-- Distinct table declarations cannot be conflated either by rendering
    or by replacement on the checked static pair. -/
theorem unique_restored_table {db : Catalog} {t u : Table} {x y : String}
    {rows : Rows} {l r : RustSqlx.Prepared}
    (ok : validate db l r rows = true) (ht : t ∈ db) (hu : u ∈ db)
    (a : Source db t x) (b : Source db u y)
    (same : RustSqlx.restore l.names x = RustSqlx.restore l.names y) : x = y ∧ t = u := by
  obtain ⟨e,he,rfl⟩ := represented ok ht a
  obtain ⟨f,hf,rfl⟩ := represented ok hu b
  obtain ⟨distinct,checked⟩ := Bool.and_eq_true_iff.mp ok
  by_cases eq : e.label = f.label
  · exact ⟨eq,unique_table distinct ht hu a (eq.symm ▸ b)⟩
  · rw [collision he hf eq same] at checked
    contradiction

/- Executable controls. A single valid SQLX certificate becomes ambiguous
    when a second table renders a different column as the same dotted name.
    Both writes have the same kind, so checking only the final map misses it. -/
private def input : RustSqlx.Prepared :=
  ⟨"SELECT * FROM _ref_", [], false, [("_ref_", "${ref('a')}")], [("_ref_", "a")]⟩

private def short : Table := {name := "_ref_", notNull := ["b.c"]}
private def long : Table := {name := "_ref_.b", notNull := ["c"]}
private def masked : RustSqlx.Row :=
  ⟨"_ref_.b.c is NOT NULL (declared)", .DeclaredFact,
   [.ref "_ref_" "${ref('a')}" false, .literal ".b.c is NOT NULL (declared)"]⟩
private def common : Rows :=
  ((note, Kind.DeclaredFact) :: expected).map fun e => ⟨e.1,e.2,[.literal e.1]⟩

#guard validate [short] input input (masked :: common)
#guard !validate [short] input input common
#guard !validate [short] input input ({ masked with kind := .DeclaredType } :: common)
#guard check (trace (some [short,long])) input input (masked :: common)
#guard !validate [short,long] input input (masked :: common)
#guard !validate [long,short] input input (masked :: common)

private def sample : Table :=
  { name := "t", columns := ["k","amount","x","y"],
    types := [("k"," INTEGER "),("amount","BigDecimal(20, 2)"),("x","double"),("y","opaque")],
    notNan := ["x"], keys := [["k","amount"]],
    scopedKeys := [⟨["k"],["x > 0","y IS NULL"],true⟩],
    foreignKeys := [⟨["k"],"`parent`",["id"]⟩] }

#guard (events [sample, {name := "dataset.parent"}]).map (fun e => (row e).1) ==
  ["t has exactly its declared columns (declared)",
   "t.k holds INT64 values (declared type)",
   "t.amount holds BIGNUMERIC values (declared type)",
   "t.amount holds exact NUMERIC values (declared type)",
   "t.x is not NaN (declared)",
   "(k, amount) is unique in t (declared key)",
   "(k) is unique in t among the rows where (x > 0) AND (y IS NULL) (declared scoped key, rows with a NULL key column exempt)",
   "t(k) references dataset.parent(id) (declared foreign key)"]
#guard parent [{name := "d.parent"}, {name := "e.parent"}] ⟨[],"`parent`",[]⟩ == "`parent`"
#guard parent [{name := "d.parent"}, {name := "parent"}] ⟨[],"`parent`",[]⟩ == "parent"

/-- Inputs shared with the finite private-map replay. -/
def replayCases : List (Option Catalog) :=
  let unique := [sample, {name := "dataset.parent"}]
  let ambiguous := unique ++ [{name := "other.parent"}]
  [none, some [], some unique, some ambiguous, some (ambiguous ++ [{name := "parent"}]),
   some [short,long]]

#print axioms source_write
#print axioms unique_table
#print axioms represented
#print axioms unique_restored_table
end BoundSchema
