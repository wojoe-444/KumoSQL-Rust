import DarwinBridge
import TrialBridge

namespace Foundation.Controls

def row : Table Nat := [(some (-7), 5)]
def empty : Table Nat := []

theorem null_comparison :
    innerJoin Prod.fst Prod.fst ([(none, 5)] : Table Nat) ([(none, 9)] : Table Nat) = [] := by
  decide

theorem padding :
    leftJoin Prod.fst Prod.fst (row ++ [(none, 5)]) ([(some (-7), none)] : Table (Option Nat)) =
      [((some (-7), 5), some (some (-7), none)), ((none, 5), none)] := by
  decide

theorem fanout :
    productRows (row ++ row) ([(some (-7), 8), (some (-7), 9)] : Table Nat) =
      [(some (-7), 5, some (some (-7), 8)), (some (-7), 5, some (some (-7), 9)),
       (some (-7), 5, some (some (-7), 8)), (some (-7), 5, some (some (-7), 9))] := by
  decide

theorem order_matters :
    let probes := row ++ [(some (-7), 0)]
    branches probes row (row ++ row) ≠ branches probes (row ++ row) row := by
  decide

theorem empty_support : Supports empty row := by
  simp [Supports, supported, empty]

theorem drop_seed_forward :
    Supports empty row ∧ ¬ (branches row row empty).Perm (branches row empty row) := by
  exact ⟨empty_support, by decide⟩

theorem drop_seed_backward :
    Supports empty row ∧ ¬ (branches row empty row).Perm (branches row row empty) := by
  exact ⟨empty_support, by decide⟩

theorem drop_child_firstThird :
    Supports empty row ∧ ¬ (branches row (sumRows row empty) (productRows row empty)).Perm
      (branches row (productRows row empty) (sumRows row empty)) := by
  exact ⟨empty_support, by decide⟩

theorem drop_child_secondFirst :
    Supports empty row ∧ ¬ (branches row (sumRows empty row) (productRows empty row)).Perm
      (branches row (productRows empty row) (sumRows empty row)) := by
  exact ⟨empty_support, by decide⟩

end Foundation.Controls
