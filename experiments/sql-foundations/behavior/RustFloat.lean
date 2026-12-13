import FloatInput

/- Generated from admission.rs and schema.rs with --float. -/
namespace FloatGuard

mutual
  def risk : Ty → Bool
    | .floating | .unknown => true
    | .array t | .range t => risk t
    | .record ts => fieldRisk ts
    | .scalar => false
  def fieldRisk : List Ty → Bool
    | [] => false
    | t :: ts => risk t || fieldRisk ts
end

def passes : Event → Bool
  | .table | .derived | .join => true
  | .otherFactor => false
  | .floating | .parameter => false
  | .division => false
  | .otherBinary => true
  | .cast t => !risk t
  | .rangeLiteral t => !risk t
  | .array t => !risk t
  | .record t => !fieldRisk t
  | .call name => (["COUNT", "COUNTIF", "MIN", "MAX", "SUM", "COALESCE", "IFNULL", "IF", "LOGICAL_AND", "LOGICAL_OR", "UPPER", "LOWER", "CONCAT", "LENGTH", "TRIM", "SUBSTR"] : List String).contains name
  | .otherExpr => true

def baseOk (name : String) := (["INT64", "NUMERIC", "BIGNUMERIC", "STRING", "BOOL", "BYTES", "DATE", "DATETIME", "TIME", "TIMESTAMP", "INTERVAL"] : List String).contains name

def tableOk (table : Option (List (Option String))) :=
  table.any fun cols => !cols.isEmpty && cols.all (fun c => c.any baseOk)

def clear (schema : Bool) (q : Trace) :=
  schema && q.tables.all tableOk && q.visits.all passes

def pairClear (schema : Bool) (l r : Trace) := clear schema l && clear schema r

end FloatGuard
