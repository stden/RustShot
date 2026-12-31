import Std

/-!
Executable control decisions from cli.rs, main.rs, tray.rs, hotkeys.rs,
settings_dialog.rs, child_process.rs, folder.rs and latency.rs. Inputs stand for observed OS results.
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

/-! ## Application startup (main.rs and settings_dialog.rs)
The trace begins after logging and DPI setup. An absent request means clap
would terminate during parsing. Native operations supply the observed results.
-/

inductive Platform where
  | linux | mac | windows
  deriving DecidableEq

structure StartupChecks where
  gtkOK : Bool := true
  loopOK : Bool := true
  managerOK : Bool := true
  keys : Option Keys := none
  registerOK : Change → Bool := fun _ => true

inductive StartupStep where
  | settingsDialog | parse | run (mode : Mode)
  | initGtk | buildLoop | createManager | readStamp | loadSettings | syncAutorun
  | bind | launch (keys : Keys) | failure | panic
  deriving DecidableEq

/-- The manager must exist before loading settings. Stamping before loading
allows the next poll to observe an intervening edit. On Windows the settings
loader synchronizes autorun even when the subsequent hotkey binding fails. -/
def startTray (p : Platform) (s : StartupChecks) : List StartupStep :=
  let bound : StartupStep := match rebind none s.keys s.registerOK with
    | .applied keys => .launch keys
    | _ => .failure
  let load := [StartupStep.readStamp, .loadSettings] ++
    (if p = .windows then [.syncAutorun] else []) ++ [.bind, bound]
  let manager := StartupStep.createManager :: (if s.managerOK then load else [.failure])
  let loop := StartupStep.buildLoop :: (if s.loopOK then manager else [.panic])
  if p = .linux then .initGtk :: (if s.gtkOK then loop else [.failure]) else loop

def startup (p : Platform) (dialogEnv : Option String) (parsed : Option Request)
    (s : StartupChecks) : List StartupStep :=
  if p = .windows ∧ dialogEnv = some "1" then [.settingsDialog] else
    .parse :: match parsed with
      | none => []
      | some r => match mode r with
        | .tray => startTray p s
        | other => [.run other]

theorem dialogBypassesParsing (parsed : Option Request) (s : StartupChecks) :
    startup .windows (some "1") parsed s = [.settingsDialog] := by simp [startup]

private theorem launchIff (p : Platform) (s : StartupChecks) (keys : Keys) :
    .launch keys ∈ startTray p s ↔
      (p = .linux → s.gtkOK = true) ∧ s.loopOK = true ∧ s.managerOK = true ∧
      rebind none s.keys s.registerOK = .applied keys := by
  unfold startTray
  generalize rebind none s.keys s.registerOK = update
  cases p <;> simp
  all_goals repeat' (split <;> simp_all)
  all_goals exact eq_comm

/-- Reaching launch hands the registered keys to the event loop. Failures
inside the running event loop are outside the startup trace. -/
theorem startupLaunchIff (p : Platform) (env : Option String) (r : Request)
    (s : StartupChecks) (keys : Keys) :
    .launch keys ∈ startup p env (some r) s ↔
      ¬ (p = .windows ∧ env = some "1") ∧ mode r = .tray ∧
      (p = .linux → s.gtkOK = true) ∧ s.loopOK = true ∧ s.managerOK = true ∧
      rebind none s.keys s.registerOK = .applied keys := by
  by_cases dialog : p = .windows ∧ env = some "1"
  · simp [startup, dialog]
  · cases h : mode r <;> simp [startup, dialog, h, launchIff]

/-- The resumed callback retries a failed creation and keeps a live icon. The Boolean
records whether the callback requests creation on this resume. -/
def resumeIcon (current created : Option Nat) : Bool × Option Nat :=
  (current.isNone, current.orElse fun _ => created)

theorem liveIconIsStable (id : Nat) (created : Option Nat) :
    resumeIcon (some id) created = (false, some id) := rfl

example : startup .windows (some "1") (some { record := true }) {} =
    [.settingsDialog] := by decide
example : startup .windows (some "1") none {} = [.settingsDialog] := by decide
example : startup .windows (some "0") (some { record := true }) {} =
    [.parse, .run .record] := by decide
example : startup .linux (some "1") (some {}) { gtkOK := false } =
    [.parse, .initGtk, .failure] := by decide
example : startup .mac none (some {}) { loopOK := false } =
    [.parse, .buildLoop, .panic] := by decide
example : startup .windows none (some {}) { managerOK := false } =
    [.parse, .buildLoop, .createManager, .failure] := by decide
example : startup .windows none (some {}) { keys := some ⟨1,1,3⟩ } =
    [.parse, .buildLoop, .createManager, .readStamp, .loadSettings, .syncAutorun,
      .bind, .failure] := by decide
example : startup .linux none (some {}) { keys := some ⟨1,2,3⟩ } =
    [.parse, .initGtk, .buildLoop, .createManager, .readStamp, .loadSettings,
      .bind, .launch ⟨1,2,3⟩] := by decide
example : startup .windows none (some {}) {
    keys := some ⟨1,2,3⟩, registerOK := fun op => decide (op ≠ .add 2) } =
    [.parse, .buildLoop, .createManager, .readStamp, .loadSettings, .syncAutorun,
      .bind, .failure] := by decide
example : resumeIcon (resumeIcon none none).2 (some 7) = (true, some 7) := by decide
example : resumeIcon (some 7) (some 8) = (false, some 7) := by decide

/-! ## Tray command processing -/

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

/-- process_commands consumes the first Exit and leaves the iterator's suffix unread. -/
def dispatchBatch : List Command → List Command × List Command
  | [] => ([], [])
  | cmd :: rest =>
    if cmd = .exit then ([cmd], rest) else
      let (sent, pending) := dispatchBatch rest
      (cmd :: sent, pending)

theorem dispatchThroughExit (before after : List Command) (h : .exit ∉ before) :
    dispatchBatch (before ++ .exit :: after) = (before ++ [.exit], after) := by
  induction before with
  | nil => simp [dispatchBatch]
  | cons cmd rest ih =>
    simp only [List.mem_cons, not_or] at h
    simp [dispatchBatch, Ne.symm h.1, ih h.2]

theorem dispatchWithoutExit (commands : List Command) (h : .exit ∉ commands) :
    dispatchBatch commands = (commands, []) := by
  induction commands with
  | nil => rfl
  | cons cmd rest ih =>
    simp only [List.mem_cons, not_or] at h
    simp [dispatchBatch, Ne.symm h.1, ih h.2]

/-- Linux drains pending GTK events and selection results first. O(events) time.
Rust streams commands. This model materializes the trace for inspection. -/
def tray (keys : Keys) (events : List (Nat × Bool)) (clicks : List String) : List Command :=
  (dispatchBatch (events.filterMap (shortcut keys) ++ clicks.filterMap menu)).1

/-- Linux services GTK every 40 ms. Other platforms sleep until the settings
deadline, keeping a future deadline and advancing a due one by a poll interval. -/
def nextWakeMs (linux : Bool) (now nextCheck : Nat) :=
  if linux then now + 40 else (pollSettings ⟨nextCheck, none⟩ now none).1.due

theorem wake_after_tick (linux : Bool) (now nextCheck : Nat) :
    now < nextWakeMs linux now nextCheck := by
  cases linux <;> simp [nextWakeMs, pollSettings]
  split <;> simp_all

inductive TrayStep where
  | pollSettings (nextCheckMs : Nat) | serviceGtk | drainSelections
  | dispatch (cmd : Command) | wakeAt (timeMs : Nat)
  deriving DecidableEq

def beforeDispatch (linux : Bool) (now nextCheck : Nat) : List TrayStep :=
  let settings := if now ≥ nextCheck then [TrayStep.pollSettings (now + 500)] else []
  let desktop := if linux then [TrayStep.serviceGtk, .drainSelections] else []
  settings ++ desktop

/-- Accept the complete command stream, including any commands after Exit. -/
def tick (linux : Bool) (now nextCheck : Nat) (commands : List Command) : List TrayStep :=
  let sent := (dispatchBatch commands).1
  let wake := if sent.getLast? = some .exit then []
              else [TrayStep.wakeAt (nextWakeMs linux now nextCheck)]
  beforeDispatch linux now nextCheck ++ sent.map TrayStep.dispatch ++ wake

theorem tickStopsAtExit (linux : Bool) (now nextCheck : Nat)
    (before after : List Command) (h : .exit ∉ before) :
    tick linux now nextCheck (before ++ .exit :: after) =
      beforeDispatch linux now nextCheck ++ before.map TrayStep.dispatch ++ [.dispatch .exit] := by
  simp [tick, dispatchThroughExit before after h, List.append_assoc]

theorem tickSchedulesWake (linux : Bool) (now nextCheck : Nat)
    (commands : List Command) (h : .exit ∉ commands) :
    tick linux now nextCheck commands =
      beforeDispatch linux now nextCheck ++ commands.map TrayStep.dispatch ++
        [.wakeAt (nextWakeMs linux now nextCheck)] := by
  have last : commands.getLast? ≠ some .exit := fun eq => h (List.mem_of_getLast? eq)
  simp [tick, dispatchWithoutExit commands h, last]

example : tray ⟨1,2,3⟩ [(2,false), (9,true), (3,true)] ["capture","exit","settings"] =
    [.toggle,.capture,.exit] := by decide

example : tick true 20 100 [.exit] = [.serviceGtk, .drainSelections, .dispatch .exit] := by decide
example : tick false 20 100 [.exit, .folder] = [.dispatch .exit] := by decide
example : tick true 500 500 [.settings, .exit, .window, .exit] =
    [.pollSettings 1000, .serviceGtk, .drainSelections, .dispatch .settings, .dispatch .exit] :=
  by decide
example : tick false 20 100 [] = [.wakeAt 100] := by decide
example : tick false 100 100 [] = [.pollSettings 600, .wakeAt 600] := by decide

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

/-! ## Active window capture and SaveWorker (main.rs)
The hotkey thread attempts the clipboard write before submitting a disk job.
Admission only means that the worker accepted the job. -/

inductive WindowStep where
  | capture | logCaptureError | copy | logCopyError | tryEnqueue
  deriving DecidableEq

def windowCapture (captured copied : Bool) : List WindowStep :=
  if !captured then [.capture, .logCaptureError]
  else if copied then [.capture, .copy, .tryEnqueue]
  else [.capture, .copy, .logCopyError, .tryEnqueue]

inductive Admission where
  | notAttempted | unavailable | full | accepted
  deriving DecidableEq

/-- SAVE_WORKER_QUEUE_CAPACITY counts waiting jobs, excluding the running job. -/
def saveCapacity : Nat := 8

/-- Snapshot at try_send. An unavailable worker failed to start or disconnected.
Job identifiers stand for captured images in receive order. -/
def enqueueWindow (captured available : Bool) (pending : List Nat) (job : Nat) :
    Admission × List Nat :=
  if !captured then (.notAttempted, pending)
  else if !available then (.unavailable, pending)
  else if pending.length < saveCapacity then (.accepted, pending ++ [job])
  else (.full, pending)

theorem admissionIff (captured copied available : Bool) (pending : List Nat) (job : Nat) :
    (enqueueWindow captured available pending job).1 = .accepted ↔
      (windowCapture captured copied).getLast? = some .tryEnqueue ∧
      available = true ∧ pending.length < saveCapacity := by
  by_cases room : pending.length < saveCapacity <;>
    cases captured <;> cases copied <;> cases available <;> simp [windowCapture, enqueueWindow, room]

theorem queueAfterAttempt (captured available : Bool) (pending : List Nat) (job : Nat) :
    (enqueueWindow captured available pending job).2 =
      if (enqueueWindow captured available pending job).1 = .accepted then pending ++ [job]
      else pending := by
  by_cases room : pending.length < saveCapacity <;>
    cases captured <;> cases available <;> simp [enqueueWindow, room]

theorem saveQueueBound (captured available : Bool) (pending : List Nat) (job : Nat)
    (bound : pending.length ≤ saveCapacity) :
    (enqueueWindow captured available pending job).2.length ≤ saveCapacity := by
  rw [queueAfterAttempt]
  split
  · rename_i accepted
    have room := ((admissionIff captured true available pending job).mp accepted).2.2
    simpa using Nat.succ_le_of_lt room
  · exact bound

/-- On normal shutdown the sender closes and the worker runs each pending job.
A disk error is recorded as false and leaves subsequent jobs runnable. -/
def drainWindow (writeOK : Nat → Bool) (pending : List Nat) : List (Nat × Bool) :=
  pending.map fun job => (job, writeOK job)

theorem drainPreservesOrder (writeOK : Nat → Bool) (pending : List Nat) :
    (drainWindow writeOK pending).map Prod.fst = pending := by
  simp [drainWindow, Function.comp_def]

theorem acceptedDrainsLast (captured available : Bool) (pending : List Nat) (job : Nat)
    (writeOK : Nat → Bool) (accepted : (enqueueWindow captured available pending job).1 = .accepted) :
    drainWindow writeOK (enqueueWindow captured available pending job).2 =
      drainWindow writeOK pending ++ [(job, writeOK job)] := by
  rw [queueAfterAttempt, if_pos accepted]
  simp [drainWindow]

example : windowCapture false true = [.capture, .logCaptureError] := by decide
example : windowCapture true true = [.capture, .copy, .tryEnqueue] := by decide
example : windowCapture true false = [.capture, .copy, .logCopyError, .tryEnqueue] := by decide
example : enqueueWindow false true [1] 2 = (.notAttempted, [1]) := by decide
example : enqueueWindow true true (List.range 8) 8 = (.full, List.range 8) := by decide
example : enqueueWindow true false [1] 2 = (.unavailable, [1]) := by decide
example : enqueueWindow true true (List.range 7) 7 = (.accepted, List.range 8) := by decide
example : drainWindow (· != 2) [2, 1] = [(2, false), (1, true)] := by decide

/-! ## Child processes and recording -/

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

/-! ## Tray shutdown (main.rs and child_process.rs) -/

inductive OwnedChild where
  | selection | recording
  deriving DecidableEq

structure TrayResources where
  selection : Bool := false
  recording : Bool := false
  /-- None means no worker. An idle worker still has a sender and a join handle. -/
  waiting : Option (List Nat) := none
  deriving DecidableEq

inductive Cleanup where
  | stop (child : OwnedChild) | report (child : OwnedChild)
  | closeSender | joinWorker (results : List (Nat × Bool))
  deriving DecidableEq

/-- Both child stops run before Rust combines their results with Result::and.
The join records the outcomes of the waiting jobs under normal worker completion.
Disk writes can overlap child shutdown. The trace orders the cleanup calls. -/
def closeTray (r : TrayResources) (stopOK : OwnedChild → Bool) (writeOK : Nat → Bool) :
    List Cleanup × TrayResources :=
  let children : List OwnedChild := (if r.selection then [.selection] else []) ++
    (if r.recording then [.recording] else [])
  let firstError := children.find? fun child => !stopOK child
  let worker : List Cleanup := match r.waiting with
    | none => []
    | some jobs => [.closeSender, .joinWorker (drainWindow writeOK jobs)]
  (children.map Cleanup.stop ++ firstError.toList.map Cleanup.report ++ worker, {})

theorem firstFailureStillStopsRecorder (jobs : Option (List Nat)) (stopOK : OwnedChild → Bool)
    (writeOK : Nat → Bool) (failed : stopOK .selection = false) :
    (closeTray ⟨true, true, jobs⟩ stopOK writeOK).1.take 3 =
      [.stop .selection, .stop .recording, .report .selection] := by
  simp [closeTray, failed]

theorem joinPreservesWaitingJobs (r : TrayResources) (jobs : List Nat)
    (stopOK : OwnedChild → Bool) (writeOK : Nat → Bool) :
    ∃ results, (closeTray {r with waiting := some jobs} stopOK writeOK).1.getLast? =
      some (.joinWorker results) ∧ results.map Prod.fst = jobs := by
  exact ⟨drainWindow writeOK jobs, by simp [closeTray], drainPreservesOrder writeOK jobs⟩

/-- Drop after explicit shutdown has no remaining handles or jobs to process. -/
theorem secondCloseIsEmpty (r : TrayResources) (stopOK : OwnedChild → Bool)
    (writeOK : Nat → Bool) :
    closeTray (closeTray r stopOK writeOK).2 stopOK writeOK = ([], {}) := by
  rfl

example : (closeTray ⟨true, true, some [3,5]⟩ (fun _ => false) (· != 3)).1 =
    [.stop .selection, .stop .recording, .report .selection, .closeSender,
     .joinWorker [(3, false), (5, true)]] := by decide
example : (closeTray ⟨false, true, none⟩ (fun _ => false) (fun _ => true)).1 =
    [.stop .recording, .report .recording] := by decide
example : (closeTray ⟨false, false, some []⟩ (fun _ => true) (fun _ => true)).1 =
    [.closeSender, .joinWorker []] := by decide

/-! ## Opening the screenshots folder
A failed directory creation suppresses launch. Windows checks UTF-16 code units
in O(path length) time and space and treats only status values above 32 as success.
-/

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
