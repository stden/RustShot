import Std

/-!
Executable control decisions from cli.rs, main.rs, tray.rs, hotkeys.rs,
child_process.rs, folder.rs and latency.rs. Inputs stand for observed OS results.
Times are nonnegative ticks, with milliseconds for named polling intervals.
Cost comments count fixed-width Rust operations and exclude OS and device waits.
-/
namespace RustShot.Control

/-! ## CLI dispatch
The scanner receives the lossy argument strings, including argv[0]. It takes
O(total argument bytes) time. Rust keeps one skip bit and converts one token at a time.
-/

private inductive Scan where
  | found | skipValue | next

private def shortFlags : List Char → Scan
  | 'w' :: tail | 'l' :: tail => shortFlags tail
  | 'f' :: _ => .found
  | ['o'] | ['s'] => .skipValue
  | _ => .next

private def flag (arg : String) : Scan :=
  if arg == "--format" || arg.startsWith "--format=" then .found
  else if arg == "--output" || arg == "--screen" then .skipValue
  else if arg.startsWith "--" then .next
  else match arg.toList with
    | '-' :: chars => shortFlags chars
    | _ => .next

private def scanFormat (skip : Bool) : List String → Bool
  | [] => false
  | arg :: rest =>
    if skip then scanFormat false rest
    else if arg == "--" then false
    else match flag arg with
      | .found => true
      | .skipValue => scanFormat true rest
      | .next => scanFormat false rest

def explicitFormat (argv : List String) : Bool := scanFormat false argv.tail

inductive Mode where
  | tray | cli | select | record
  deriving DecidableEq, Repr

inductive Format where
  | png | jpg | bmp
  deriving DecidableEq, Repr

structure Request where
  record : Bool := false
  select : Bool := false
  cli : Bool := false
  list : Bool := false
  window : Bool := false
  screen : Option Nat := none
  /-- Outer option indicates a path. Inner option is Rust's UTF-8 extension. -/
  output : Option (Option String) := none
  format : Option Format := none

def mode (r : Request) : Mode :=
  if r.record then .record else if r.select then .select
  else if r.cli || r.list || r.window || r.output.isSome || r.screen.isSome ||
          r.format.isSome then .cli
  else .tray

def savedFormat : String → Format
  | "jpg" => .jpg
  | "bmp" => .bmp
  | _ => .png

/-- Rust appends each screen once, in O(total rendered bytes) time. -/
def screenList (screens : List String) : String :=
  "Available screens:" ++ String.join (screens.map fun screen => "\n  " ++ screen)

def selectionDiagnostic (error : String) : Option String :=
  if error == "Selection cancelled" then none else some error

def extensionFormat (ext : String) : Option Format :=
  match ext.toLower with
  | "png" => some .png
  | "jpg" | "jpeg" => some .jpg
  | "bmp" => some .bmp
  | _ => none

inductive Capture where
  | list | badExtension | window (format : Format) | screen (format : Format) (index : Option Nat)
  deriving DecidableEq, Repr

/-- After path extraction, O(extension bytes) time. Listing bypasses validation. -/
def capture (r : Request) (saved : Format) : Capture :=
  if r.list then .list else
    let selected := r.format.orElse fun _ =>
      match r.output.join with
      | none => some saved
      | some ext => extensionFormat ext
    match selected with
    | none => .badExtension
    | some f => if r.window then .window f else .screen f r.screen

theorem recordingFirst (r : Request) : mode {r with record := true} = .record := by
  simp [mode]

theorem listingFirst (r : Request) (saved : Format) :
    capture {r with list := true} saved = .list := by simp [capture]

#guard !explicitFormat ["app", "-wo", "-f", "--", "--format"]
#guard explicitFormat ["app", "--output", "-f", "-wl", "-wfjpg"]
#guard decide (capture {output := some (some "JPEG")} .bmp = .screen .jpg none)
example : capture {window := true, format := some .png, output := some (some "gif")} .bmp =
    .window .png := by decide

/-! ## Hotkeys and tray
Parsed IDs represent normalized shortcuts. A failed parse gives none. For k keys
the list comparisons cost O(k²), with O(k) native calls and temporary storage.
Rust fixes k at three. Parsing also reads the binding text.
-/

structure Keys where
  capture : Nat
  window : Nat
  record : Nat
  deriving DecidableEq, Repr

def Keys.ids (k : Keys) := [k.capture, k.window, k.record]

inductive Change where
  | add (key : Nat) | release (key : Nat)
  deriving DecidableEq, Repr

inductive Update where
  | unchanged | invalid | applied (keys : Keys)
  | rejected (failed : Change) (rollback failures : List Change)
  deriving DecidableEq, Repr

/-- Restore removals in their original order, then release additions in reverse. -/
def undo (completed : List Change) : List Change :=
  (completed.filterMap fun | .release k => some (.add k) | _ => none) ++
  (completed.reverse.filterMap fun | .add k => some (.release k) | _ => none)

theorem rollbackOrder (added removed : List Nat) :
    undo (added.map Change.add ++ removed.map Change.release) =
    removed.map Change.add ++ added.reverse.map Change.release := by
  have empty (xs : List Nat) : xs.filterMap (fun _ => (none : Option Change)) = [] := by
    induction xs <;> simp_all
  simp [undo, List.filterMap_map, List.reverse_append, List.map_reverse, Function.comp_def, empty]

/-- The oracle gives each native call's success, including failed compensation. -/
def rebind (old next : Option Keys) (ok : Change → Bool) : Update :=
  match next with
  | none => .invalid
  | some keys =>
    if !decide keys.ids.Nodup then .invalid else
      let previous := (old.map Keys.ids).getD []
      let adds := keys.ids.filter (fun k => !previous.contains k)
      let drops := previous.filter (fun k => !keys.ids.contains k)
      let plan := adds.map Change.add ++ drops.map Change.release
      let done := plan.takeWhile ok
      match plan[done.length]? with
      | none => .applied keys
      | some failed =>
        let rollback := undo done
        .rejected failed rollback (rollback.filter fun op => !ok op)

/-- The controller commits only a complete update. The OS may still report rollback failures. -/
def commit (active : Keys) : Update → Keys
  | .applied keys => keys
  | _ => active

theorem changeRequiresSuccess (active : Keys) (u : Update) (h : commit active u ≠ active) :
    ∃ keys, u = .applied keys := by
  cases u <;> simp_all [commit]

/-- Each 500 ms poll remembers the last file contents. On rejection, `restored`
is the prior binding text if the tray wrote it back successfully. A failed
write leaves the rejected text observed to avoid repeated error messages. -/
def refresh (active : Keys) (observed desired : String) (parsed : Option Keys)
    (ok : Change → Bool) (restored : Option String := none) : Keys × String × Update :=
  let u := if observed == desired then Update.unchanged else rebind (some active) parsed ok
  let latest := match u with
    | .invalid | .rejected .. => restored.getD desired
    | _ => desired
  (commit active u, latest, u)

example : rebind (some ⟨1,2,3⟩) (some ⟨4,5,3⟩)
    (fun op => decide (op ≠ .release 2 ∧ op ≠ .add 1)) =
    .rejected (.release 2) [.add 1, .release 5, .release 4] [.add 1] := by decide

-- The conflict clears and the same shortcut is saved before the next poll.
example :
    let desired : Keys := ⟨4,2,3⟩
    let blocked := refresh ⟨1,2,3⟩ "PrintScreen" "Ctrl+Shift+S" (some desired)
      (fun op => decide (op ≠ .add 4)) (some "PrintScreen")
    let retry := refresh blocked.1 blocked.2.1 "Ctrl+Shift+S" (some desired) (fun _ => true)
    blocked.2.2 = .rejected (.add 4) [] [] ∧ retry.2.2 = .applied desired := by decide

/-! File metadata polling in main.rs. A missing file has no stamp. A file
without a modification time still has a length. Equal stamps skip parsing,
so same-length edits with an unchanged timestamp are indistinguishable. -/
structure FileStamp where
  modified : Option Nat
  bytes : Nat
  deriving DecidableEq, Repr

structure Watch where
  due : Nat
  stamp : Option FileStamp
  deriving DecidableEq, Repr

/-- The Boolean requests a settings reload. Time is in milliseconds. -/
def pollSettings (w : Watch) (now : Nat) (stamp : Option FileStamp) : Watch × Bool :=
  if now < w.due then (w, false) else (⟨now + 500, stamp⟩, stamp != w.stamp)

theorem reloadExactly (w : Watch) (now : Nat) (stamp : Option FileStamp) :
    (pollSettings w now stamp).2 = true ↔ w.due ≤ now ∧ stamp ≠ w.stamp := by
  unfold pollSettings
  split <;> simp_all <;> omega

/-- After a rejected edit a successful restore can produce a new stamp.
If the write fails, retain the stamp of the rejected file. -/
def afterRestore (w : Watch) (u : Update) (saved : Bool) (stamp : Option FileStamp) : Watch :=
  match u with
  | .invalid | .rejected .. => if saved then { w with stamp } else w
  | _ => w

#guard pollSettings ⟨500, none⟩ 499 (some ⟨none, 3⟩) == (⟨500, none⟩, false)
#guard pollSettings ⟨500, some ⟨none, 3⟩⟩ 500 none == (⟨1000, none⟩, true)
#guard (pollSettings (afterRestore ⟨500, none⟩ .invalid true (some ⟨none, 3⟩))
  500 (some ⟨none, 3⟩)).2 == false

inductive Command where
  | capture | window | folder | toggle | settings | exit
  deriving DecidableEq, Repr

def menu : String → Option Command
  | "capture" => some .capture
  | "capture_window" => some .window
  | "open_folder" => some .folder
  | "start_record" | "stop_record" => some .toggle
  | "settings" => some .settings
  | "exit" => some .exit
  | _ => none

def shortcut (keys : Keys) (event : Nat × Bool) : Option Command :=
  if !event.2 then none
  else if event.1 == keys.capture then some .capture
  else if event.1 == keys.window then some .window
  else if event.1 == keys.record then some .toggle
  else none

private def untilExit : List Command → List Command
  | [] => []
  | .exit :: _ => [.exit]
  | cmd :: rest => cmd :: untilExit rest

/-- Linux drains pending GTK events and selection results first. O(events) time.
Rust streams commands. This model materializes the trace for inspection. -/
def tray (keys : Keys) (events : List (Nat × Bool)) (clicks : List String) : List Command :=
  events.filterMap (shortcut keys) ++ untilExit (clicks.filterMap menu)

def nextWakeMs (linux : Bool) (now : Nat) := now + if linux then 40 else 250

inductive TrayStep where
  | pollSettings (nextCheckMs : Nat) | serviceGtk | drainSelections
  | dispatch (cmd : Command) | wakeAt (timeMs : Nat)
  deriving DecidableEq

/-- A tray tick consumes the ordered commands from tray. The exit command
ends dispatch before winit schedules another wakeup. -/
def tick (linux : Bool) (now nextCheck : Nat) (commands : List Command) : List TrayStep :=
  let settings := if now ≥ nextCheck then [TrayStep.pollSettings (now + 500)] else []
  let desktop := if linux then [TrayStep.serviceGtk, .drainSelections] else []
  let wake := if commands.getLast? = some .exit then [] else [TrayStep.wakeAt (nextWakeMs linux now)]
  settings ++ desktop ++ commands.map TrayStep.dispatch ++ wake

example : tray ⟨1,2,3⟩ [(2,false), (9,true), (3,true)] ["capture","exit","settings"] =
    [.toggle,.capture,.exit] := by decide

example : tick true 20 100 [.exit] = [.serviceGtk, .drainSelections, .dispatch .exit] := by decide

/-! ## Selection, recording and process ownership
These transitions cost O(1) per event. Image transfer and saving are external.
-/

inductive Selection where
  | cancelled | error | ready
  deriving DecidableEq

inductive Delivery where
  | silent | reportError | sendToTray | ownAndWait | copy
  deriving DecidableEq

def deliver (linux piped : Bool) : Selection → Delivery
  | .cancelled => .silent
  | .error => .reportError
  | .ready => if linux then (if piped then .sendToTray else .ownAndWait) else .copy

inductive WindowStep where
  | capture | copy | logCopyError | saveInBackground
  deriving DecidableEq

def windowCapture (captured copied : Bool) : List WindowStep :=
  if !captured then [.capture]
  else if copied then [.capture, .copy, .saveInBackground]
  else [.capture, .copy, .logCopyError, .saveInBackground]

theorem copyFailureStillSaves : (windowCapture true false).getLast? = some .saveInBackground :=
  by decide

inductive Child where
  | absent | running | exited | probeError
  deriving DecidableEq

inductive ChildAction where
  | keep | reportError | spawn | stopInBackground
  deriving DecidableEq

/-- A failed launch preserves the previous slot. Stopping takes the owned handle. -/
def childAction (recording : Bool) : Child → ChildAction
  | .probeError => .reportError
  | .running => if recording then .stopInBackground else .keep
  | .absent | .exited => .spawn

def childAfter (recording launched : Bool) (old : Child) : Child :=
  match childAction recording old with
  | .spawn => if launched then .running else old
  | .stopInBackground => .absent
  | _ => old

inductive Recording where
  | listenError | invalid | cancelled | selectionError | startError | running | finalize
  deriving DecidableEq

def beginRecording (listening valid : Bool) (selection : Selection)
    (stopped started : Bool) : Recording :=
  if !listening then .listenError else if !valid then .invalid else
    match selection with
    | .error => .selectionError
    | .cancelled => .cancelled
    | .ready => if stopped then .cancelled else if started then .running else .startError

inductive PipeRead where
  | interrupted | byte | eof | error
  deriving DecidableEq

/-- An interrupted read retries. A terminal result closes the signal channel permanently. -/
def stopRequested (stopped : Bool) (read : PipeRead) : Bool :=
  stopped || decide (read ≠ .interrupted)

/-- The recorder also checks for early worker completion every 50 ms. -/
def recordingPoll (stopped workerFinished : Bool) : Recording :=
  if stopped || workerFinished then .finalize else .running

inductive Shutdown where
  | done | pollInTwoMs | killAndReap
  deriving DecidableEq

/-- Shutdown terminates the selection child first, then closes the recorder's stdin.
The grace period counts elapsed time. Each iteration performs one status probe. -/
def afterClose (elapsedMs : Nat) : Child → Shutdown
  | .absent | .exited => .done
  | .running => if elapsedMs < 5000 then .pollInTwoMs else .killAndReap
  | .probeError => .killAndReap

def terminated (killed alreadyExited reaped : Bool) : Bool :=
  if killed then reaped else alreadyExited

theorem noRecordingAfterStop (started : Bool) :
    beginRecording true true .ready true started = .cancelled := by simp [beginRecording]

example : childAfter true false .running = .absent := by decide
example : afterClose 5000 .running = .killAndReap := by decide

/-! ## Opening the screenshots folder
A failed directory creation suppresses launch. Windows checks UTF-16 code units
in O(path length) time and space and treats only status values above 32 as success.
-/

inductive Platform where
  | linux | mac | windows

inductive FolderAction where
  | abort | launch (program : String) | shellExecute (path : List UInt16)
  deriving DecidableEq

def openFolder (created : Bool) (platform : Platform) (path : List UInt16) : FolderAction :=
  if !created then .abort else
    match platform with
    | .linux => .launch "xdg-open"
    | .mac => .launch "open"
    | .windows => if path.contains 0 then .abort else .shellExecute (path ++ [0])

def shellSucceeded (status : Int) : Bool := decide (status > 32)

example : openFolder true .windows [65, 0, 66] = .abort := by decide

/-! ## Request timing
Each timer operation is O(1). Disabled requests bypass clock reads. Durations
accumulate per phase even on errors. The caller picks successful requests
for percentile reporting. Total time also includes overhead between phases.
-/

inductive Phase where
  | dispatch | capture | prepare | clipboard

structure Times where
  dispatch : Nat := 0
  capture : Nat := 0
  prepare : Nat := 0
  clipboard : Nat := 0
  total : Nat := 0
  deriving DecidableEq

structure Timer where
  start : Option Nat
  paused : Option Nat := none
  excluded : Nat := 0
  times : Times := {}

def measure (t : Timer) (phase : Phase) (elapsed : Nat) : Timer :=
  if t.start.isNone then t else
    let m := t.times
    let updated := match phase with
      | .dispatch => {m with dispatch := m.dispatch + elapsed}
      | .capture => {m with capture := m.capture + elapsed}
      | .prepare => {m with prepare := m.prepare + elapsed}
      | .clipboard => {m with clipboard := m.clipboard + elapsed}
    {t with times := updated}

def pause (t : Timer) (now : Nat) : Timer :=
  if t.start.isSome && t.paused.isNone then {t with paused := some now} else t

def resume (t : Timer) (now : Nat) : Timer :=
  match t.paused with
  | none => t
  | some since => {t with paused := none, excluded := t.excluded + (now - since)}

def finish (t : Timer) (now : Nat) : Option Times :=
  t.start.map fun start => {t.times with total := now - start - (resume t now).excluded}

example : finish (pause (pause {start := some 10} 15) 20) 50 =
    some {total := 5} := by decide

/-- A deterministic witness to the select_nth_unstable contract. Sorting here
costs O(n log n) in Lean. Rust uses a linear-time partition with unordered sides. -/
private def partitionAt (samples : List Nat) (index : Nat) :
    Option (List Nat × Nat × List Nat) := do
  let sorted := samples.mergeSort
  let pivot ← sorted[index]?
  return (sorted.take index, pivot, sorted.drop (index + 1))

/-- Rust selects p95, takes the maximum of the upper tail and selects the
median strictly below the pivot index unless the input is a singleton. -/
def summarize (samples : List Nat) : Option (Nat × Nat × Nat × Nat) := do
  let n := samples.length
  let (below, p95, above) ← partitionAt samples (n - n / 20 - 1)
  let p50 ← if below.isEmpty then some p95
    else (partitionAt below ((n - 1) / 2)).map (·.2.1)
  return (n, p50, p95, above.max?.getD p95)

theorem nearestRanks (n : Nat) (nonempty : 0 < n) :
    (n - 1) / 2 + 1 = (50 * n + 99) / 100 ∧
    n - n / 20 - 1 + 1 = (95 * n + 99) / 100 ∧
    (n = 1 ∨ (n - 1) / 2 < n - n / 20 - 1) ∧ n - n / 20 - 1 < n := by omega

/-- Input lengths for the two selections and maximum scan, excluding the copy.
This counts elements presented to the primitives, not individual comparisons. -/
theorem partitionBudget (n : Nat) (nonempty : 0 < n) :
    let rank95 := n - n / 20 - 1
    n + rank95 + (n - rank95 - 1) = 2 * n - 1 := by
  dsimp
  omega

#guard summarize [] == none
#guard summarize [7] == some (1, 7, 7, 7)
#guard summarize [2, 1] == some (2, 1, 2, 2)
#guard summarize (List.replicate 21 3) == some (21, 3, 3, 3)
#guard summarize (List.range 20).reverse == some (20, 9, 18, 19)

end RustShot.Control
