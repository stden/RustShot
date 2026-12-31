import Lean.Data.Json

/-!
Exact line coverage for one native cargo-llvm-cov JSON export.
The instrumented files are inputs. Separate builds can have different sets
of executable lines, so adding their counters cannot certify a single build.
-/
namespace RustShot.Coverage

structure Lines where
  count : Nat
  covered : Nat
  deriving DecidableEq

def tally : List Lines → Lines
  | [] => ⟨0, 0⟩
  | f :: fs =>
    let rest := tally fs
    ⟨f.count + rest.count, f.covered + rest.covered⟩

/-- Reject impossible file counts before comparing totals. An overcount
in one file must never compensate for a miss in another. -/
def complete (files : List Lines) (total : Lines) : Bool :=
  total.count > 0 && tally files == total &&
    files.all (fun f => f.covered ≤ f.count) && total.covered == total.count

theorem tally_bound (files : List Lines) (h : ∀ f ∈ files, f.covered ≤ f.count) :
    (tally files).covered ≤ (tally files).count := by
  induction files with
  | nil => exact Nat.le_refl _
  | cons f fs step =>
    simp only [List.forall_mem_cons] at h
    exact Nat.add_le_add h.1 (step h.2)

theorem tally_spec (files : List Lines) :
    ((∀ f ∈ files, f.covered ≤ f.count) ∧ (tally files).covered = (tally files).count) ↔
      ∀ f ∈ files, f.covered = f.count := by
  induction files with
  | nil => simp [tally]
  | cons f fs ih =>
    simp only [List.forall_mem_cons, tally, ← ih]
    constructor
    · rintro ⟨⟨hf, hs⟩, heq⟩
      have := tally_bound fs hs
      exact ⟨by omega, hs, by omega⟩
    · rintro ⟨hf, hs, heq⟩
      exact ⟨⟨Nat.le_of_eq hf, hs⟩, by rw [hf, heq]⟩

theorem complete_iff (files : List Lines) (total : Lines) :
    complete files total = true ↔
      total.count > 0 ∧ tally files = total ∧ ∀ f ∈ files, f.covered = f.count := by
  simp only [complete, Bool.and_eq_true, decide_eq_true_eq, beq_iff_eq,
    List.all_eq_true, and_assoc, ← tally_spec]
  constructor <;> rintro ⟨nonempty, rfl, rest⟩ <;> exact ⟨nonempty, rfl, rest⟩

example : complete [⟨3, 3⟩, ⟨7, 7⟩] ⟨10, 10⟩ = true := by decide
example : complete [] ⟨0, 0⟩ = false := by decide
example : complete [⟨0, 0⟩] ⟨0, 0⟩ = false := by decide
example : complete [⟨100000, 99999⟩] ⟨100000, 99999⟩ = false := by decide
example : complete [⟨3, 3⟩] ⟨4, 4⟩ = false := by decide
example : complete [⟨2, 1⟩, ⟨2, 3⟩] ⟨4, 4⟩ = false := by decide

open Lean

private def readLines (summary : Json) : Except String Lines := do
  let lines ← summary.getObjVal? "lines"
  return ⟨← (← lines.getObjVal? "count").getNat?, ← (← lines.getObjVal? "covered").getNat?⟩

def readReport (text : String) : Except String (List Lines × Lines) := do
  let report ← Json.parse text
  unless (← (← report.getObjVal? "type").getStr?) = "llvm.coverage.json.export" do
    throw "Expected an LLVM coverage export"
  let #[data] ← (← report.getObjVal? "data").getArr?
    | throw "Expected exactly one coverage dataset"
  let files ← (← data.getObjVal? "files").getArr?
  let counts ← files.toList.mapM fun file => do readLines (← file.getObjVal? "summary")
  return (counts, ← readLines (← data.getObjVal? "totals"))

end RustShot.Coverage

open RustShot.Coverage

def main (args : List String) : IO UInt32 := do
  let [path] := args | throw (IO.userError "Expected one LLVM coverage JSON path")
  let (files, total) ← IO.ofExcept (readReport (← IO.FS.readFile path))
  IO.println s!"{total.covered}/{total.count} executable lines covered"
  if complete files total then return 0
  IO.eprintln "Coverage is incomplete or inconsistent."
  return 1
