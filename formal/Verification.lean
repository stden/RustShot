import Std

/-!
RustShot's normal merge policy for main. The input statuses are the results
of the jobs in ci.yml's `needs`, including the reusable mutations workflow.
ci/test_merge_gate.py checks that this list covers the workflow. GitHub supplies
the revisions and results. The model does not query GitHub or run the tests.
-/
namespace RustShot.Verification

inductive Event where
  | pullRequest | pushMain | manual

inductive Scope where
  | changedRust | full
  deriving DecidableEq

structure MutationPlan where
  scope : Scope
  requiredForMerge : Bool
  deriving DecidableEq

def mutationPlan : Event → MutationPlan
  | .pullRequest => ⟨.changedRust, true⟩
  | .pushMain | .manual => ⟨.full, false⟩

/-- `changed` models the cargo-mutants filter for the Rust diff from the PR
base to the tested merge. Sharding distributes the selected candidates. -/
def candidates {α : Type} (event : Event) (changed : α → Bool) (all : List α) : List α :=
  match (mutationPlan event).scope with
  | .changedRust => all.filter changed
  | .full => all

theorem pr_candidates {α : Type} (changed : α → Bool) (all : List α) (m : α) :
    m ∈ candidates .pullRequest changed all ↔ m ∈ all ∧ changed m = true := by
  exact List.mem_filter

theorem separate_run_is_full {α : Type} (event : Event) (changed : α → Bool)
    (all : List α) (h : (mutationPlan event).requiredForMerge = false) :
    candidates event changed all = all := by
  cases event <;> first | rfl | contradiction

inductive Result where
  | success | failure | skipped | cancelled
  deriving DecidableEq

/-- The nonempty, all-success predicate used by the All checks passed job. -/
def gate (results : List Result) : Bool :=
  !results.isEmpty && results.all (· == .success)

theorem gate_iff (results : List Result) :
    gate results = true ↔ results ≠ [] ∧ ∀ r ∈ results, r = .success := by
  simp [gate, List.all_eq_true]

structure Revision where
  base : String
  head : String
  deriving DecidableEq

/-- A missing run cannot authorize a merge. Both the PR head and the base
must still match the revisions tested under the strict main ruleset. -/
def permits (current : Revision) (tested : Option Revision) (event : Event)
    (results : List Result) : Bool :=
  (mutationPlan event).requiredForMerge && tested == some current && gate results

theorem permits_iff (current : Revision) (tested : Option Revision) (event : Event)
    (results : List Result) :
    permits current tested event results = true ↔
      event = .pullRequest ∧ tested = some current ∧ results ≠ [] ∧
      ∀ r ∈ results, r = .success := by
  cases event <;> simp [permits, mutationPlan, gate_iff]

theorem unsuccessful_job_blocks (current : Revision) (tested : Option Revision)
    (event : Event) (results : List Result) (r : Result) (h : r ∈ results)
    (bad : r ≠ .success) : permits current tested event results = false := by
  apply Bool.eq_false_iff.mpr
  intro passed
  exact bad (((permits_iff ..).mp passed).2.2.2 r h)

example : gate [] = false := by decide
example : gate [.success, .success] = true := by decide
example : gate [.success, .skipped] = false := by decide
example : gate [.cancelled, .success] = false := by decide
example : gate [.success, .failure] = false := by decide

example : mutationPlan .pullRequest = ⟨.changedRust, true⟩ := by decide
example : mutationPlan .pushMain = ⟨.full, false⟩ := by decide
example : mutationPlan .manual = ⟨.full, false⟩ := by decide

example : permits ⟨"base", "head"⟩ (some ⟨"base", "head"⟩) .pullRequest [.success] = true :=
  by decide
example : permits ⟨"new", "head"⟩ (some ⟨"old", "head"⟩) .pullRequest [.success] = false :=
  by decide
example : permits ⟨"base", "head"⟩ none .pullRequest [.success] = false := by decide
example : permits ⟨"base", "head"⟩ (some ⟨"base", "head"⟩) .pushMain [.success] = false :=
  by decide

end RustShot.Verification
