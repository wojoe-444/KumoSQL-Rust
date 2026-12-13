import SchemaInput

/- Generated from the schema, comparison, SQL AST and admission modules with --schema. -/
namespace BoundSchema
open PremiseRegistry

def aliases : List (String × String) :=
  [("INT64", "INT64"),
   ("INT", "INT64"),
   ("INTEGER", "INT64"),
   ("BIGINT", "INT64"),
   ("SMALLINT", "INT64"),
   ("TINYINT", "INT64"),
   ("BYTEINT", "INT64"),
   ("FLOAT64", "FLOAT64"),
   ("FLOAT", "FLOAT64"),
   ("DOUBLE", "FLOAT64"),
   ("NUMERIC", "NUMERIC"),
   ("DECIMAL", "NUMERIC"),
   ("BIGNUMERIC", "BIGNUMERIC"),
   ("BIGDECIMAL", "BIGNUMERIC"),
   ("STRING", "STRING"),
   ("VARCHAR", "STRING"),
   ("CHAR", "STRING"),
   ("TEXT", "STRING"),
   ("BOOL", "BOOL"),
   ("BOOLEAN", "BOOL")]

def domains : List (String × String) :=
  [("INT64", "Int64"),
   ("NUMERIC", "Numeric"),
   ("BIGNUMERIC", "BigNumeric"),
   ("BOOL", "Bool"),
   ("DATE", "Date"),
   ("DATETIME", "DateTime"),
   ("TIME", "Time"),
   ("TIMESTAMP", "Timestamp"),
   ("FLOAT64", "Float64")]

def baseType (s : String) :=
  let u := upper s
  (aliases.lookup (headName u)).getD u

def eligible (b : String) :=
  let d := (domains.lookup b).getD "Unknown"
  d != "Unknown" && d != "Float64"

def decimal (b : String) := b == "NUMERIC" || b == "BIGNUMERIC"

def partStep (p : Parts) (c : Char) : Parts :=
  if c == '`' then { p with quoted := !p.quoted }
  else if c == '.' then p.flush
  else if space c && !p.quoted then p
  else { p with part := p.part.push c }

def joinDots : List String → String
  | [] => ""
  | x :: xs => xs.foldl (fun a b => a ++ "." ++ b) x

/-- Pop the name, then the dataset. Combine any remaining project parts. -/
def dotted (parts : List String) :=
  match parts.reverse with
  | [] => joinDots [""]
  | [name] => joinDots [name]
  | [name, dataset] => joinDots [dataset, name]
  | name :: dataset :: p :: ps => joinDots [joinDots (p :: ps).reverse, dataset, name]

def normalize (s : String) :=
  dotted (((trim s.toList).foldl partStep {}).flush.done)

def resolve (keys : List String) (wanted : String) :=
  if wanted ∈ keys then some wanted
  else match keys.filter (fun k => k.endsWith ("." ++ wanted)) with
    | [first] => some first
    | _ => none

def parent (db : Catalog) (f : Foreign) :=
  (resolve (db.map Table.name) (normalize f.parent)).getD f.parent

def typeWrites (key : String) (ct : String × String) : List Event :=
  let b := baseType ct.2
  let col := key ++ "." ++ ct.1
  (if eligible b then [(.typed, col ++ " holds " ++ b)] else []) ++
  (if decimal b then [(.decimal, col)] else [])

def scopedWrite (key : String) (s : Scoped) : Event :=
  (if s.sqlEquality then .exempt else .scoped,
   "(" ++ String.intercalate ", " s.columns ++ ") is unique in " ++ key ++
     " among the rows where " ++ (if s.scope.length == 1 then String.intercalate "" s.scope
       else String.intercalate " AND " (s.scope.map (fun term => "(" ++ term ++ ")"))))

def foreignWrite (db : Catalog) (key : String) (f : Foreign) : Event :=
  (.foreignKey, key ++ "(" ++ String.intercalate ", " f.columns ++ ") references " ++
    parent db f ++ "(" ++ String.intercalate ", " f.parentColumns)

def columnWrites (t : Table) : List Event :=
  if !t.columns.isEmpty then [(.columns, t.name)] else []

def tableWrites (db : Catalog) (t : Table) : List Event :=
  columnWrites t ++
  t.types.flatMap (typeWrites t.name) ++
  t.notNull.map (fun c => (.nonnull, t.name ++ "." ++ c)) ++
  t.notNan.map (fun c => (.nonnan, t.name ++ "." ++ c)) ++
  t.keys.map (fun k => (.key, "(" ++ String.intercalate ", " k ++ ") is unique in " ++ t.name)) ++
  t.scopedKeys.map (scopedWrite t.name) ++
  t.foreignKeys.map (foreignWrite db t.name)

def events (db : Catalog) := db.flatMap (tableWrites db)

def trace (db : Option Catalog) : Schema := db.map events

end BoundSchema
