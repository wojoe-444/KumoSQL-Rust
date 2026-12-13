import RegistryInput

/- Generated with --registry. -/
namespace PremiseRegistry
open RustAdmission

def ERRORS_ASSUMPTION := "runtime errors (division by zero, overflow, failed casts) are not modeled"
def CLOSED_EVALUATION_NOTE := "queries that read no data are evaluated exactly by the bounded evaluator"
def NAN_ASSUMPTION := "FLOAT64 values are never NaN"
def FLOAT_AGGREGATION_ASSUMPTION := "matching FLOAT64 SUM/AVG over the same multiset per group use the same floating-point aggregation order and rounding on both sides (BigQuery does not guarantee this across executions)"
def SAME_TIE_BREAKING_ASSUMPTION := "rows that tie on an ordering are broken the same way in both queries (the result is the same up to the tie-breaking BigQuery leaves unspecified)"
def ROUTINE_ASSUMPTION := "user-defined functions are deterministic"
def EXACT_ARITHMETIC_ASSUMPTION := "+, - and * are exact (no FLOAT64 rounding or INT64 overflow)"
def OPERAND_ASSUMPTION := "operands of + - * whose type is not declared are INT64, NUMERIC or BIGNUMERIC values (not FLOAT64, DATE, TIMESTAMP, INTERVAL or STRING)"
def ORDER_ASSUMPTION := "sums and products the queries compute in a different order have the same value (an overflow of an intermediate result in only one order is not modeled)"
def USING_ASSUMPTION := "columns joined with USING have the same type on both sides"
def QUALIFIED_ASSUMPTION := "a qualified name x.c reads the table aliased x, not a struct column x of a nearer table"
def FIXED_POINT_ASSUMPTION := "NUMERIC and BIGNUMERIC operations are assumed to have no rounding or overflow"
def note := "declared keys and NOT NULL columns hold in the data (BigQuery does not enforce primary or foreign keys; Dataform assertions are checked when they run)"

def fixed : List Row :=
  [(ERRORS_ASSUMPTION, .SuccessfulResultsScope),
   (CLOSED_EVALUATION_NOTE, .ClosedEvaluation),
   (NAN_ASSUMPTION, .NoNan),
   (FLOAT_AGGREGATION_ASSUMPTION, .FloatAggregationOrder),
   (SAME_TIE_BREAKING_ASSUMPTION, .SameTieBreaking),
   (ROUTINE_ASSUMPTION, .Routine),
   (EXACT_ARITHMETIC_ASSUMPTION, .ExactArithmetic),
   (OPERAND_ASSUMPTION, .ExactArithmetic),
   (ORDER_ASSUMPTION, .ExactArithmetic),
   (USING_ASSUMPTION, .NameResolution),
   (QUALIFIED_ASSUMPTION, .NameResolution),
   (FIXED_POINT_ASSUMPTION, .ExactArithmetic)]

def suffix : Tag → Row
  | .columns => (" has exactly its declared columns (declared)", .DeclaredType)
  | .typed => (" values (declared type)", .DeclaredType)
  | .decimal => (" holds exact NUMERIC values (declared type)", .DeclaredType)
  | .nonnull => (" is NOT NULL (declared)", .DeclaredFact)
  | .nonnan => (" is not NaN (declared)", .DeclaredFact)
  | .key => (" (declared key)", .DeclaredFact)
  | .scoped => (" (declared scoped key)", .DeclaredFact)
  | .exempt => (" (declared scoped key, rows with a NULL key column exempt)", .DeclaredFact)
  | .foreignKey => (") (declared foreign key)", .DeclaredFact)

def row (e : Event) : Row := (e.2 ++ (suffix e.1).1, (suffix e.1).2)

def writes : Schema → List Row
  | none => fixed
  | some events => fixed ++ (note, .DeclaredFact) :: events.map row

def build (schema : Schema) : Registry := (writes schema).foldl put (fun _ => none)

end PremiseRegistry
