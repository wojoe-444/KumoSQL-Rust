import Numbering
import WindowFrames

namespace WindowReplay
open WindowFrames

def frameSize (n : Nat) (start stop : Int) : Nat :=
  let p := bounds n start stop
  p.2 - p.1

theorem tail_size (n i d : Nat) :
    frameSize n (target i d true) n = n - (i + d) := by
  unfold frameSize bounds target
  simp only [↓reduceIte]
  split <;> simp only <;> omega

theorem around_size (n i d : Nat) (row : i < n) :
    frameSize n (target i d false) (target i d true + 1) =
      1 + min i d + min (n - (i+1)) d := by
  unfold frameSize bounds target
  simp only [Bool.false_eq_true, ↓reduceIte]
  split <;> simp only <;> omega

/-- One ordered partition, matching the columns of navigation_and_frames. -/
def observed (xs : List (Option Int)) (d b : Nat) :
    List (Option Int × Option Int × Nat × Nat × Nat) :=
  let n := xs.length
  (List.range n).map fun i =>
    (navigate xs i d true (some (-1)), navigate xs i d false (some (-2)),
     frameSize n (target i d true) n,
     frameSize n (target i d false) (target i d true + 1),
     Numbering.ntile n b i)

/-- Ascending keys in scaled units. For DESC negate the keys first.
    On the current-row side, include the entire peer group. -/
def rangeCounts (keys : List Int) (lo key hi : Int) : Nat × Nat :=
  (cut true key keys - cut false lo keys, cut true hi keys - cut false key keys)

def ranges (keys : List Int) (d : Int) : List (Nat × Nat) :=
  keys.map fun key => rangeCounts keys (key - d) key (key + d)

theorem saturated_ranges (keys : List Int) (d : Int)
    (valid : ∀ k ∈ keys, -decimalLimit < k ∧ k < decimalLimit) :
    (keys.map fun key => rangeCounts keys (saturate (key - d)) key (saturate (key + d))) =
      ranges keys d := by
  unfold ranges rangeCounts
  simp only [cut_exact keys _ _ valid]

#print axioms saturated_ranges
#print axioms tail_size
#print axioms around_size
end WindowReplay
