import AdmissionInput

namespace PremiseRegistry
open RustAdmission

/-- Each event records one actual write inside the schema loops. The caller
    supplies everything before the last literal part of the formatted label.
    This includes arbitrary identifiers, types, composite keys and scopes. -/
inductive Tag where
  | columns | typed | decimal | nonnull | nonnan | key | scoped | exempt | foreignKey
  deriving DecidableEq

abbrev Event := Tag × String
abbrev Schema := Option (List Event)
abbrev Row := String × Kind

/-- A later insert at the same key replaces its value. -/
def put (r : Registry) (e : Row) : Registry :=
  fun t => if t = e.1 then some e.2 else r t

end PremiseRegistry
