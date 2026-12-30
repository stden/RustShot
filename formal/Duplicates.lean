import Std

/-! Exact statement clones in tools/check_duplicates/src/main.rs.
The input is already parsed. Each block ends at a Rust item boundary.
Equal token strings share an ID, and paths are ranked in their sort order. -/
namespace RustShot.Duplicates

/-- Count distinct code lines, ignoring further tokens once the threshold
is reached. Attributes and punctuation are removed by the token visitor. -/
def collect (seen : List Nat) : List Nat → List Nat
  | [] => seen
  | line :: rest =>
    if seen.length ≥ 5 then seen
    else collect (if line ∈ seen then seen else line :: seen) rest

theorem bounded (seen lines : List Nat) (h : seen.length ≤ 5) :
    (collect seen lines).length ≤ 5 := by
  induction lines generalizing seen with
  | nil => exact h
  | cons line rest ih =>
    rw [collect]
    split
    · exact h
    · apply ih
      split
      · exact h
      · rw [List.length_cons]; omega

/-- Below the threshold the accumulator still describes the full union. -/
theorem exact_below (seen lines : List Nat) (h : (collect seen lines).length < 5)
    (x : Nat) : x ∈ collect seen lines ↔ x ∈ seen ∨ x ∈ lines := by
  induction lines generalizing seen with
  | nil => simp [collect]
  | cons line rest ih =>
    rw [collect] at h ⊢
    split at h <;> rename_i cond
    · omega
    · rw [if_neg cond, ih _ h]
      split
      · rename_i mem
        simp only [List.mem_cons]
        grind
      · simp [or_comm, or_left_comm, or_assoc]

structure Statement where
  id : Nat
  lines : List Nat

/-- The first whole-statement prefix with five distinct code lines.
The Rust hash table groups equal keys from every block suffix. -/
def seed (block : List Statement) : Option (List Nat) := Id.run do
  let mut seen := []
  let mut ids := #[]
  for s in block do
    seen := collect seen (collect [] s.lines)
    ids := ids.push s.id
    if seen.length ≥ 5 then return some ids.toList
  return none

/-- Extend a group of matching seeds while all following statements match. -/
def extension (tails : List (Array Nat)) : List Nat := Id.run do
  let first := tails.headD #[]
  let mut common := #[]
  for id in first do
    if !tails.all (fun xs => xs[common.size]? == some id) then break
    common := common.push id
  return common.toList

#guard seed [⟨1, [1,2,2,3]⟩, ⟨2, [3,4]⟩] == none
#guard seed [⟨1, [1,2]⟩, ⟨2, [2,3,4,5,6]⟩, ⟨3,[7]⟩] == some [1,2]
#guard extension [#[4,5,6], #[4,5], #[4,5,7]] == [4,5]

structure Span where
  path : Nat
  first : Nat
  last : Nat

def ordered (a b : Span) : Prop :=
  a.path < b.path ∨ (a.path = b.path ∧ a.first ≤ b.first)

def covers (a b : Span) : Prop :=
  a.path = b.path ∧ a.first ≤ b.first ∧ b.last ≤ a.last

instance (a b : Span) : Decidable (covers a b) := by unfold covers; infer_instance

/-- Original nested search. -/
def contained (outer inner : List Span) : Prop :=
  ∀ b ∈ inner, ∃ a ∈ outer, covers a b

/-- A nonmatching head can be dropped. If it covers a later target, the
witness for the current target also covers that later one. This handles
overlapping intervals without any monotonicity assumption on end lines. -/
theorem discard (a b : Span) (xs ys : List Span)
    (ho : (a :: xs).Pairwise ordered) (hi : (b :: ys).Pairwise ordered)
    (miss : ¬ covers a b) :
    contained (a :: xs) (b :: ys) ↔ contained xs (b :: ys) := by
  constructor
  · intro h d hd
    obtain ⟨c, hc, cb⟩ := h b (by simp)
    have inRest : c ∈ xs := by
      rcases List.mem_cons.mp hc with rfl | mem
      · contradiction
      · exact mem
    obtain ⟨e, he, ed⟩ := h d hd
    rcases List.mem_cons.mp he with rfl | mem
    · refine ⟨c, inRest, ?_⟩
      have ac := (List.pairwise_cons.mp ho).1 c inRest
      rcases List.mem_cons.mp hd with rfl | mem
      · exact cb
      · have bd := (List.pairwise_cons.mp hi).1 d mem
        unfold ordered at ac bd
        unfold covers at miss cb ed ⊢
        omega
    · exact ⟨e, mem, ed⟩
  · intro h d hd
    obtain ⟨c, hc, ok⟩ := h d hd
    exact ⟨c, List.mem_cons_of_mem _ hc, ok⟩

/-- Retain a match for subsequent targets. On a miss, advance the outer
cursor. The second component counts interval comparisons. -/
def sweep : List Span → List Span → Bool × Nat
  | _, [] => (true, 0)
  | [], _ :: _ => (false, 0)
  | a :: xs, b :: ys =>
    let r := if covers a b then sweep (a :: xs) ys else sweep xs (b :: ys)
    (r.1, r.2 + 1)
termination_by xs ys => xs.length + ys.length
decreasing_by all_goals simp <;> omega

theorem sweep_bound (xs ys : List Span) :
    (sweep xs ys).2 ≤ xs.length + ys.length := by
  induction xs, ys using sweep.induct with
  | case1 | case2 => simp [sweep]
  | case3 a xs b ys hit miss =>
    rw [sweep]
    split <;> simp only [List.length_cons] at * <;> omega

theorem sweep_correct (xs ys : List Span) (ho : xs.Pairwise ordered) (hi : ys.Pairwise ordered) :
    (sweep xs ys).1 ↔ contained xs ys := by
  induction xs, ys using sweep.induct with
  | case1 => simp [sweep, contained]
  | case2 b ys =>
    have no : ¬ contained [] (b :: ys) := by
      intro h
      obtain ⟨_, impossible, _⟩ := h b (by simp)
      contradiction
    simp [sweep, no]
  | case3 a xs b ys hit miss =>
    rw [sweep]
    by_cases h : covers a b
    · simp only [if_pos h]
      rw [hit ho (List.pairwise_cons.mp hi).2]
      simp [contained, h]
    · simp only [if_neg h]
      rw [miss (List.pairwise_cons.mp ho).2 hi, discard a b xs ys ho hi h]

#guard (sweep [⟨1,1,20⟩, ⟨1,3,4⟩] [⟨1,3,3⟩, ⟨1,5,19⟩]).1
#guard !(sweep [⟨1,1,20⟩] [⟨2,1,2⟩]).1

/-- Rust indexes accepted reports by path. Looking up the first occurrence
of a proposed report cannot exclude any report covering it. -/
theorem firstPath (outer : List Span) (first : Span) (rest : List Span)
    (h : contained outer (first :: rest)) : first.path ∈ outer.map Span.path := by
  obtain ⟨w, hw, coversFirst⟩ := h first (by simp)
  exact List.mem_map.mpr ⟨w, hw, coversFirst.1⟩

/-- Input groups have sorted, distinct locations and are ordered by decreasing
total line count, with location order breaking ties. The list specifies the
path lookup logically. Rust uses a hash table and sorts the final display. -/
def maximal (groups : List (List Span)) : List (List Span) := Id.run do
  let mut accepted : List (List Span) := []
  for group in groups do
    let first :: _ :: _ := group | continue
    let candidates := accepted.filter fun xs => xs.any (·.path == first.path)
    if !candidates.any (fun xs => (sweep xs group).1) then
      accepted := group :: accepted
  return accepted.reverse

#guard (maximal [[⟨1,1,20⟩, ⟨2,1,20⟩], [⟨1,2,9⟩, ⟨2,2,9⟩],
                 [⟨1,3,7⟩, ⟨3,3,7⟩], [⟨4,1,8⟩]]).length == 2

end RustShot.Duplicates
