import Std

/- Pure reference models. Integers denote representable inputs and results.
   OS calls, allocation, SIMD dispatch and codecs are outside these contracts. -/
namespace RustShot

-- latency.rs. Indices are zero based. Selection uses the order statistic
-- contract of select_nth_unstable, including ties.
def medianIndex (n : Nat) := (n - 1) / 2
def highIndex (n : Nat) := n - 1 - n / 20

theorem nearestRanks (n : Nat) (h : 0 < n) :
    medianIndex n + 1 = (n + 1) / 2 ∧
    highIndex n + 1 = (95 * n + 99) / 100 ∧
    highIndex n < n ∧ n - (highIndex n + 1) = n / 20 := by
  unfold medianIndex highIndex
  omega

theorem medianInLowerPartition (n : Nat) (h : 1 < n) :
    medianIndex n < highIndex n := by
  unfold medianIndex highIndex
  omega

-- One copy, two selections costing at most c per element, one tail scan.
theorem summaryWork (n c : Nat) :
    n + c * n + c * highIndex n + n / 20 ≤ (2 + 2 * c) * n := by
  have bound := Nat.mul_le_mul_left c (show highIndex n ≤ n by unfold highIndex; omega)
  rw [Nat.add_mul, Nat.mul_assoc]
  omega

-- selection.rs. A list models presentation order and a predicate models flags.
structure Pending where
  queue : List Nat
  marked : Nat → Bool

def empty : Pending := ⟨[], fun _ => false⟩
def mark (p : Pending) (i : Nat) : Pending :=
  if p.marked i then p else ⟨p.queue ++ [i], fun j => j == i || p.marked j⟩

def consistent (p : Pending) := ∀ j, p.marked j = true ↔ j ∈ p.queue

theorem markConsistent (p : Pending) (h : consistent p) (i : Nat) :
    consistent (mark p i) := by
  unfold mark
  split
  · exact h
  · intro j
    simp [h j, or_comm]

theorem markTwice (p : Pending) (i : Nat) : mark (mark p i) i = mark p i := by
  cases h : p.marked i <;> simp [mark, h]

def present (p : Pending) (due : Bool) : List Nat × Pending :=
  if due && !p.queue.isEmpty then (p.queue, empty) else ([], p)

theorem earlyFrame (p : Pending) : present p false = ([], p) := by simp [present]
theorem cleared : consistent empty := by simp [consistent, empty]

def intervalNs (mHz : Nat) := 1000000000000 / (if mHz = 0 then 60000 else mHz)
def overlaps (a b : Int) (w v : Nat) : Prop := a < b + v ∧ b < a + w
theorem overlapSymmetric (a b : Int) (w v : Nat) :
    overlaps a b w v ↔ overlaps b a v w := and_comm

def drag (a b c d : Int) : Option (Int × Int × Nat × Nat) :=
  let w := (a - c).natAbs
  let h := (b - d).natAbs
  if w > 5 ∧ h > 5 then some (min a c, min b d, w, h) else none

theorem reverseDrag (a b c d : Int) : drag a b c d = drag c d a b := by
  have x : (a - c).natAbs = (c - a).natAbs := by omega
  have y : (b - d).natAbs = (d - b).natAbs := by omega
  simp only [drag, x, y, Int.min_comm a c, Int.min_comm b d]

-- capture.rs, selection_clipboard.rs, gdi.rs and simd.rs.
def screen (count : Nat) (request : Option Nat) : Option Nat :=
  let i := request.getD 0
  if i < count then some i else none

def primary (flags : List Bool) : Option Nat :=
  if flags.isEmpty then none else some ((flags.findIdx? id).getD 0)

def bufferBytes (w h limit : Nat) : Option Nat :=
  if w * h * 4 ≤ limit then some (w * h * 4) else none

def pixelIndex (stride x y : Nat) := y * stride + x
theorem pixelInBounds (w h x y : Nat) (hx : x < w) (hy : y < h) :
    pixelIndex w x y < h * w := by
  have bound := Nat.mul_le_mul_right w hy
  rw [Nat.succ_mul] at bound
  unfold pixelIndex
  omega

structure Pixel where
  r : UInt8
  g : UInt8
  b : UInt8
  a : UInt8

def swapRB (p : Pixel) : Pixel := ⟨p.b, p.g, p.r, p.a⟩
def forceOpaque (p : Pixel) : Pixel := {p with a := 255}
theorem swapTwice (p : Pixel) : swapRB (swapRB p) = p := rfl
theorem convertedSize (xs : List Pixel) : (xs.map swapRB).length = xs.length := by simp

-- record.rs. Nonnegative frame indices and dimensions below u32::MAX.
def evenSize (n : Nat) := (n + 1) / 2 * 2
def encoded (n : Nat) := if n = 0 then 0 else max 64 (evenSize n)
theorem padding (n : Nat) (h : n > 0) :
    encoded n % 2 = 0 ∧ n ≤ encoded n ∧ encoded n ≤ max 64 (n + 1) := by
  simp only [encoded, if_neg (Nat.ne_of_gt h), evenSize]
  omega

def bottomRow (height y : Nat) := height - 1 - y
theorem flipTwice (height y : Nat) (h : y < height) :
    bottomRow height (bottomRow height y) = y := by unfold bottomRow; omega

def timestamp (frame fps : Nat) := frame * 10000000 / fps
theorem timestampMonotone (i j fps : Nat) (h : i ≤ j) :
    timestamp i fps ≤ timestamp j fps := by
  unfold timestamp
  by_cases zero : fps = 0
  · simp [zero]
  apply (Nat.le_div_iff_mul_le (Nat.pos_of_ne_zero zero)).mpr
  exact Nat.le_trans (Nat.div_mul_le_self _ _) (Nat.mul_le_mul_right _ h)

-- cli.rs, portal.rs, settings.rs and hotkeys.rs.
inductive Mode where | selectRecord | selection | cli | tray

def route (record select cli list window output target format : Bool) : Mode :=
  if record then .selectRecord else if select then .selection
  else if cli || list || window || output || target || format then .cli else .tray

def wayland (session : Option String) (displayPresent : Bool) :=
  match session with
  | some "wayland" => true
  | some "x11" => false
  | _ => displayPresent

def normalizeFps (n : Nat) := if n = 0 then 30 else n
theorem fpsPositive (n : Nat) : 0 < normalizeFps n := by
  unfold normalizeFps
  split <;> omega

def additions (old next : List Nat) := next.filter fun k => !old.contains k
def removals (old next : List Nat) := additions next old
theorem retained (old next : List Nat) (k : Nat) (h : k ∈ next) :
    k ∉ removals old next := by simp [removals, additions, h]

-- selection.rs and record.rs. Cropping reads only the selected rectangle.
def crop (source : Nat → Nat → Pixel) (left top w h : Nat) :=
  (List.range h).map fun y =>
    (List.range w).map fun x => source (left + x) (top + y)

def framePixel (source : Nat → Nat → Pixel) (w h dstH x y : Nat) : Pixel :=
  let row := bottomRow dstH y
  if x < w ∧ row < h then swapRB (source x row) else ⟨0, 0, 0, 255⟩

theorem tightStride (srcH dstH : Nat) :
    min srcH dstH = dstH ↔ dstH ≤ srcH := by omega

def packed (p : Pixel) := 65536 * p.r.toNat + 256 * p.g.toNat + p.b.toNat
theorem packIgnoresAlpha (p : Pixel) : packed (forceOpaque p) = packed p := rfl

def transferSize (w h : Nat) : Option Nat :=
  if w * h = 0 then none else bufferBytes w h (512 * 1024 * 1024)

def resize (current : Option (Nat × Nat)) (w h : Nat) :=
  let size := (max 1 w, max 1 h)
  if current == some size then none else some size

-- Count slot visits in direct propagation, rebuilding bounds, testing
-- eligibility, and successful nearest-neighbor scans. A stalled sweep ends
-- the loop. Each earlier sweep and each scan resolves a fresh coordinate.
def layoutBudget (m dequeues sweeps scans : Nat) :=
  (dequeues + 2 * sweeps + scans) * m

theorem layoutBound (m dequeues sweeps scans : Nat)
    (queued : dequeues ≤ m) (progress : sweeps ≤ 2 * m + 1)
    (resolved : scans ≤ 2 * m) :
    layoutBudget m dequeues sweeps scans ≤ (7 * m + 2) * m := by
  apply Nat.mul_le_mul_right
  omega

-- settings.rs, main.rs, child_process.rs. The predicates represent OS results.
def formatOrDefault (s : String) := if s == "jpg" || s == "bmp" then s else "png"
def terminateOK (killed alreadyExited reaped : Bool) :=
  if killed then reaped else alreadyExited
def commitBindings (old next : List Nat) (registered removed : Bool) :=
  if registered && removed then next else old

theorem registrationFailure (old next : List Nat) (removed : Bool) :
    commitBindings old next false removed = old := by simp [commitBindings]

-- latency.rs. Pause excludes human input time from the reported duration.
def activeTime (elapsed paused : Nat) := elapsed - paused
theorem pauseExcluded (elapsed paused wait : Nat) :
    activeTime (elapsed + wait) (paused + wait) = activeTime elapsed paused := by
  unfold activeTime
  omega

-- Ordered joins preserve the input order even if workers finish out of order.
def captureMany {α β : Type} (capture : α → β) (inputs : List α) := inputs.map capture
theorem captureOrder {α β : Type} (capture : α → β) (inputs : List α) (i : Nat) :
    (captureMany capture inputs)[i]? = inputs[i]?.map capture := by
  simp [captureMany]

-- One queue slot per accepted save. The worker consumes jobs in FIFO order.
def enqueue (capacity : Nat) (connected : Bool) (jobs : List Nat) (job : Nat) :=
  if connected ∧ jobs.length < capacity then jobs ++ [job] else jobs
theorem boundedQueue (cap job : Nat) (live : Bool) (jobs : List Nat)
    (h : jobs.length ≤ cap) : (enqueue cap live jobs job).length ≤ cap := by
  unfold enqueue
  split
  · simp only [List.length_append, List.length_cons]
    simp
    omega
  · exact h

-- Settings scanner after tokenization. A recognized top-level key is seen once.
def visitKey (depth key : Nat) (seen : List Nat) :=
  if depth = 1 ∧ key < 5 ∧ key ∉ seen then key :: seen else seen
theorem nestedIgnored (depth key : Nat) (seen : List Nat) (h : depth ≠ 1) :
    visitKey depth key seen = seen := by simp [visitKey, h]

def validRecording (windows : Bool) (fps : Nat) : Bool :=
  windows && decide (0 < fps ∧ fps ≤ 240)

-- Menu decoder domain in tray.rs. Unknown IDs are ignored.
def menuIds := ["capture", "capture_window", "open_folder", "settings",
                "start_record", "stop_record", "exit"]
def menuIndex (s : String) := menuIds.findIdx? (· == s)
example : menuIds.Nodup := by decide

#guard !validRecording true 241
#guard menuIndex "unknown" == none
#guard resize (some (1, 1)) 0 0 == none
#guard transferSize 16384 8192 == some 536870912
#guard transferSize 16384 8193 == none
#guard primary [false, true, true] == some 1
#guard screen 0 none == none
#guard drag 0 0 5 6 == none
#guard highIndex 20 == 18
#guard timestamp 30 30 == 10000000
end RustShot
