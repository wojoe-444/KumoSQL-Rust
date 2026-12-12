import Rows

namespace Foundation

open JoinTrial (Parent)

theorem trial_eq3 (lhs rhs : JoinTrial.Key) : eq3 lhs rhs = JoinTrial.NullTruth.eq3 lhs rhs := by
  cases lhs <;> cases rhs <;> rfl

theorem trial_matches (key : JoinTrial.Key) (parents : List Parent) :
    matchesFor Parent.key key parents = JoinTrial.hits key parents := by
  simp only [matchesFor, select, trial_eq3, JoinTrial.NullTruth.hits_eq_filter]

variable {L : Type} (key : L → JoinTrial.Key) (probes : List L) (parents : List Parent)

def trialView (row : Joined L Parent) : JoinTrial.Joined := (key row.1, row.2)

theorem trial_inner :
    projectRows (trialView key) (innerJoin key Parent.key probes parents) =
      JoinTrial.innerJoin (probes.map key) parents := by
  simp only [projectRows, innerJoin, innerRows, trial_matches, JoinTrial.innerJoin,
    JoinTrial.innerRows, List.map_flatMap, List.flatMap_map, List.map_map,
    Function.comp_def, trialView]

theorem trial_left :
    projectRows (trialView key) (leftJoin key Parent.key probes parents) =
      JoinTrial.leftJoin (probes.map key) parents := by
  simp only [projectRows, leftJoin, JoinTrial.leftJoin, List.map_flatMap, List.flatMap_map]
  congr 1
  funext probe
  unfold leftRows innerRows JoinTrial.leftRows JoinTrial.innerRows
  rw [trial_matches]
  cases JoinTrial.hits (key probe) parents with
  | nil => rfl
  | cons => simp [trialView, Function.comp_def]

end Foundation
