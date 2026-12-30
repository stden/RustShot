import Std

/-!
Executable specification of the geometry and redraw policies in src/selection.rs.
Coordinates use mathematical integers. Scale ratios are exact, so rounding near
floating-point limits can differ from Rust. We assume valid captured buffers
and machine-sized inputs. Bounds refer to the Rust algorithms with unit-cost
pixel and coordinate operations. Window creation and native capture are inputs.
-/
namespace RustShot.Selection

/-! ## Monitor preference and coordinate conversion -/

abbrev Point := Int × Int
abbrev Size := Nat × Nat

structure Rect where
  x : Int
  y : Int
  width : Nat
  height : Nat
  deriving DecidableEq, Repr

def Rect.right (r : Rect) := r.x + r.width
def Rect.bottom (r : Rect) := r.y + r.height

def Rect.hit (r : Rect) (p : Point) : Bool :=
  r.x ≤ p.1 && p.1 < r.right && r.y ≤ p.2 && p.2 < r.bottom

def Rect.encloses (outer inner : Rect) : Bool :=
  outer.x ≤ inner.x && outer.y ≤ inner.y &&
    inner.right ≤ outer.right && inner.bottom ≤ outer.bottom

/-- Single pass. The second result counts visited monitors, including the hit.
The first primary is remembered until a cursor match makes it irrelevant. -/
def scan (cursor : Option Point) (i : Nat) (primary : Option Nat) :
    List (Rect × Bool) → Option Nat × Nat
  | [] => (primary <|> (if i == 0 then none else some 0), i)
  | (r, main) :: rest =>
    if cursor.any r.hit || (cursor.isNone && main) then (some i, i+1)
    else scan cursor (i+1) (primary <|> (if main then some i else none)) rest

def preferred (screens : List (Rect × Bool)) (cursor : Option Point) :=
  (scan cursor 0 none screens).1

/-- At most one visit per remaining monitor. Rust needs constant auxiliary space. -/
theorem scan_bound (screens : List (Rect × Bool)) (cursor : Option Point)
    (i : Nat) (primary : Option Nat) :
    (scan cursor i primary screens).2 ≤ i + screens.length := by
  induction screens generalizing i primary with
  | nil => simp [scan]
  | cons head rest ih =>
    cases head with
    | mk r main =>
      rw [scan, List.length_cons]
      split
      · simp
      · exact Nat.le_trans (ih _ _) (by omega)

def firstWhere (matchesScreen : Rect × Bool → Bool) (i : Nat) :
    List (Rect × Bool) → Option Nat
  | [] => none
  | item :: rest =>
    if matchesScreen item then some i else firstWhere matchesScreen (i+1) rest

/-- With a cursor, the streaming result agrees with searching all monitors
for a hit before considering the remembered primary and the remaining primaries. -/
theorem cursor_priority (screens : List (Rect × Bool)) (p : Point)
    (i : Nat) (primary : Option Nat) :
    (scan (some p) i primary screens).1 =
      (firstWhere (fun s => s.1.hit p) i screens <|> primary <|>
        firstWhere Prod.snd i screens <|> (if i + screens.length == 0 then none else some 0)) := by
  induction screens generalizing i primary with
  | nil => simp [scan, firstWhere]
  | cons head rest ih =>
    obtain ⟨r, main⟩ := head
    cases hit : r.hit p <;> cases main <;> simp [scan, firstWhere, hit, ih]

/-- Without a cursor, the first primary wins immediately. A nonempty
enumeration with no primary falls back to index zero. -/
theorem primary_priority (screens : List (Rect × Bool)) (i : Nat) :
    (scan none i none screens).1 =
      (firstWhere Prod.snd i screens <|> (if i + screens.length == 0 then none else some 0)) := by
  induction screens generalizing i with
  | nil => simp [scan, firstWhere]
  | cons head rest ih =>
    obtain ⟨r, main⟩ := head
    cases main <;> simp [scan, firstWhere, ih]

/-- Failed captures have been discarded before this point. Try actual pixel
bounds before falling back to the corresponding logical monitor list. -/
def preferredCapture (kept : List (Rect × Rect × Bool)) (cursor : Option Point) :=
  (cursor.bind fun p => firstWhere (fun s => s.1.hit p) 0
    (kept.map fun (physical, _, main) => (physical, main))) <|>
      preferred (kept.map Prod.snd) cursor

def drag (a b : Point) : Option Rect :=
  let w := (a.1 - b.1).natAbs
  let h := (a.2 - b.2).natAbs
  if w > 5 && h > 5 then some ⟨min a.1 b.1, min a.2 b.2, w, h⟩ else none

/-- Recording must fit wholly inside one monitor. Return the first match
and its local coordinates in O(n) time. -/
def recording (screens : List Rect) (r : Rect) : Option (Nat × Rect) := do
  let (s, i) ← screens.zipIdx.find? (fun pair => pair.1.encloses r)
  return (i, { r with x := r.x - s.x, y := r.y - s.y })

/-- Signed coordinates round half away from zero. A zero logical span has unit scale. -/
def scaled (delta : Int) (pixels logical : Nat) : Int :=
  if logical == 0 then delta else
    let size := (2 * delta.natAbs * pixels + logical) / (2 * logical)
    if delta < 0 then -(size : Int) else size

/-- Physical extents round up. Invalid scales and u32 overflow fail. -/
def dimension (size num den : Nat) : Option Nat := do
  guard (num > 0 && den > 0)
  let result := (size * num + den - 1) / den
  guard (result < 2 ^ 32)
  return result

/-! ## Mixed-DPI layout -/

/-- A monitor axis has a logical interval and a captured physical span. -/
structure Axis where
  start : Int
  span : Nat
  pixels : Nat
  deriving Inhabited

structure Monitor where
  x : Axis
  y : Axis
  primary : Bool := false
  deriving Inhabited

def Axis.stop (a : Axis) := a.start + a.span
def Axis.touches (a b : Axis) : Bool := a.stop == b.start || a.start + a.pixels == b.start

/-- Infer one coordinate, swapping axes for the other. First align equal
origins, then test direct neighbors, then project a perpendicular neighbor. -/
def inferAxis (a b crossA crossB : Axis) (origin : Int) : Option Int :=
  let overlap := crossA.start < crossB.stop && crossB.start < crossA.stop
  if a.start == b.start then some origin
  else if overlap && a.touches b then some (origin + a.pixels)
  else if overlap && b.touches a then some (origin - b.pixels)
  else if crossA.touches crossB || crossB.touches crossA then
    some (origin + scaled (b.start - a.start) b.pixels b.span)
  else none

structure Slot where
  monitor : Monitor
  x : Option Int := none
  y : Option Int := none
  deriving Inhabited

private def closer (old : Option (Int × Int)) (gap candidate : Int) :=
  if old.any (fun pair => pair.1 ≤ gap) then old else some (gap, candidate)

/-- Prefer the closest resolved left/above neighbor, then right/below.
Ties keep input order. Each fallback query takes O(n) time. -/
def fallback (slots : Array Slot) (axis : Slot → Axis × Option Int) (b : Axis) :
    Option Int := Id.run do
  let mut before := none
  let mut after := none
  for s in slots do
    let (a, some origin) := axis s | continue
    if a.stop ≤ b.start then
      let gap := b.start - a.stop
      before := closer before gap (origin + a.pixels + scaled gap b.pixels b.span)
    if b.stop ≤ a.start then
      let gap := a.start - b.stop
      after := closer after gap (origin - b.pixels - scaled gap b.pixels b.span)
  return (before <|> after).map Prod.snd

private def resolve (slots : Array Slot) (reference : Option Slot) (s : Slot) : Slot :=
  let b := s.monitor
  match reference with
  | some ref =>
    let a := ref.monitor
    { s with
      x := s.x <|> ref.x.bind (inferAxis a.x b.x a.y b.y)
      y := s.y <|> ref.y.bind (inferAxis a.y b.y a.x b.x) }
  | none =>
    { s with
      x := s.x <|> fallback slots (fun t => (t.monitor.x, t.x)) b.x
      y := s.y <|> fallback slots (fun t => (t.monitor.y, t.y)) b.y }

/-- Anchor the primary at zero, process resolved monitors in FIFO order,
and use a fallback sweep when the queue drains. At most n dequeues and
2n coordinate discoveries bound the loop. Direct propagation costs O(n²).
A conservative upper bound with repeated fallback is O(n³) time, O(n) space. -/
def layout (monitors : Array Monitor) : Option (List Rect) := do
  guard (!monitors.isEmpty)
  let anchor := (monitors.findIdx? (·.primary)).getD 0
  let mut slots := monitors.map (fun m => Slot.mk m none none)
  slots := slots.modify anchor (fun s => { s with x := some 0, y := some 0 })
  let mut queue := #[anchor]
  let mut head := 0
  for _ in [:3 * monitors.size] do
    if queue.size == slots.size then break
    let reference := queue[head]?.bind (fun i => slots[i]?)
    if reference.isSome then head := head + 1
    let mut progress := false
    for i in [:slots.size] do
      let s := slots[i]!
      if s.x.isSome && s.y.isSome then continue
      let t := resolve slots reference s
      if t.x != s.x || t.y != s.y then progress := true
      if t.x.isSome && t.y.isSome then queue := queue.push i
      slots := slots.set! i t
    if reference.isNone && !progress then break
  slots.toList.mapM fun s => do
    return ⟨← s.x, ← s.y, s.monitor.x.pixels, s.monitor.y.pixels⟩

/-- On X11 the shared scale recovers native origins in O(n), even with gaps.
Other backends without native coordinates need adjacency reconstruction. -/
def overlayOrigins (monitors : Array Monitor) (x11Scale : Option (Nat × Nat)) :
    Option (List Point) := do
  guard (!monitors.isEmpty)
  match x11Scale with
  | some (num, den) =>
    return monitors.toList.map fun m => (scaled m.x.start num den, scaled m.y.start num den)
  | none => return (← layout monitors).map fun r => (r.x, r.y)

/-- Translate all origins into a common zero-based image in O(n) time.
The outer rectangle retains the original origin and checked dimensions. -/
def normalize (screens : List Rect) : Option (Rect × List Rect) := do
  let first ← screens.head?
  let (x, y, right, bottom) := screens.foldl (fun (x, y, r, b) s =>
    (min x s.x, min y s.y, max r s.right, max b s.bottom))
    (first.x, first.y, first.right, first.bottom)
  let w := (right - x).toNat
  let h := (bottom - y).toNat
  guard (w < 2 ^ 31 && h < 2 ^ 31)
  return (⟨x, y, w, h⟩, screens.map (fun s => { s with x := s.x - x, y := s.y - y }))

private def pair : List (Rect × Bool) :=
  [(⟨-10, 0, 10, 10⟩, true), (⟨0, 0, 10, 10⟩, false)]

private def noPrimary := pair.map (fun s => (s.1, false))

#guard preferred [] none == none
#guard preferred noPrimary none == some 0
#guard preferred noPrimary (some (11, 0)) == some 0
#guard scan (some (0, 1)) 0 none pair == (some 1, 2)
#guard scan none 0 none pair == (some 0, 1)
#guard preferred pair (some (10, 0)) == some 0
#guard drag (6, 6) (0, 0) == some ⟨0, 0, 6, 6⟩
#guard drag (0, 0) (5, 6) == none
#guard recording (pair.map Prod.fst) ⟨-9, 0, 9, 8⟩ == some (0, ⟨1, 0, 9, 8⟩)
#guard recording (pair.map Prod.fst) ⟨-9, 0, 10, 8⟩ == none
#guard scaled (-1) 3 2 == -2
#guard dimension 3 3 2 == some 5
#guard preferredCapture [(⟨0,0,20,20⟩, ⟨0,0,10,10⟩, false),
                         (⟨20,0,10,10⟩, ⟨10,0,10,10⟩, true)] (some (10, 0)) == some 0

private def mainScreen : Monitor := ⟨⟨0, 100, 100⟩, ⟨0, 100, 100⟩, true⟩
private def leftScreen : Monitor := ⟨⟨-100, 100, 200⟩, ⟨0, 100, 200⟩, false⟩

#guard (layout #[leftScreen, mainScreen] >>= normalize) ==
  some (⟨-200, 0, 300, 200⟩, [⟨0, 0, 200, 200⟩, ⟨200, 0, 100, 100⟩])
#guard layout #[mainScreen, ⟨⟨200, 100, 200⟩, ⟨200, 100, 200⟩, false⟩] ==
  some [⟨0, 0, 100, 100⟩, ⟨300, 300, 200, 200⟩]
#guard layout #[mainScreen, ⟨⟨10, 50, 50⟩, ⟨10, 50, 50⟩, false⟩] == none
#guard normalize [⟨0, 0, 2^31, 1⟩] == none
private def gapped : Array Monitor :=
  #[⟨⟨0, 1920, 1920⟩, ⟨0, 1080, 1080⟩, true⟩, ⟨⟨1921, 1280, 1280⟩, ⟨43, 1024, 1024⟩, false⟩]
#guard overlayOrigins gapped none == none
#guard overlayOrigins gapped (some (1, 1)) == some [(0, 0), (1921, 43)]

/-! ## Pointer state
Each input event accesses at most two monitors and issues at most two redraws.
The first drag motion sets the anchor if the press arrived before a position.
-/

/-- Convert global cursor coordinates to the original monitor during a drag. -/
def localCursor (screen : Rect) (p : Point) : Point :=
  let bound := fun (n : Nat) => min (n - 1) (2^31 - 1)
  (min (bound screen.width) (p.1 - screen.x).toNat,
   min (bound screen.height) (p.2 - screen.y).toNat)

structure Pointer where
  active : Nat
  dragging : Bool := false
  start : Option Point := none
  cursor : Option Point := none

def Pointer.press (s : Pointer) (index count : Nat) : Pointer × List Nat :=
  if index ≥ count then (s, [])
  else if index == s.active then ({s with dragging := true, start := s.cursor}, [])
  else ({active := index, dragging := true}, [s.active, index])

def Pointer.move (s : Pointer) (screens : Array Rect) (index : Nat) (p : Point) :
    Pointer × List Nat := Id.run do
  let some source := screens[index]? | return (s, [])
  let globalPos := (source.x + p.1, source.y + p.2)
  if !s.dragging && index != s.active then
    let cursor := some (localCursor source globalPos)
    return ({active := index, cursor}, [s.active, index])
  let some active := screens[s.active]? | return (s, [])
  let cursor := some (localCursor active globalPos)
  let start := if s.dragging then s.start <|> cursor else s.start
  return ({s with cursor, start}, if s.cursor == cursor then [] else [s.active])

def Pointer.release (s : Pointer) : Pointer × Option Rect :=
  if !s.dragging then (s, none) else
    let region := do drag (← s.start) (← s.cursor)
    ({s with dragging := false, start := if region.isSome then s.start else none}, region)

private def monitors := (pair.map Prod.fst).toArray
private def pressed := (({active := 0} : Pointer).press 0 2).1
private def moved := ((pressed.move monitors 0 (1, 1)).1.move monitors 1 (3, 9)).1
#guard moved.active == 0 && moved.release.2 == some ⟨1, 1, 8, 8⟩
#guard (({active := 0} : Pointer).move monitors 1 (3, 9)).2 == [0, 1]

/-! ## Overlay pixels
A function models pixels inside the capture. A wider or taller surface has
black padding. The first frame costs O(w h) including packing. Media.lean
models the storage and crop operations.
-/

abbrev Image := Point → Nat

def nextSurface (current actual : Option Size) (event : Size) : Option Size :=
  let (w,h) := actual.getD event
  let next := (max 1 w, max 1 h)
  if current == some next then none else some next

structure Frame where
  size : Size
  start : Option Point
  cursor : Option Point
  deriving DecidableEq

private def clip (size : Size) (x y r b : Int) : Option Rect := do
  let left := max 0 x
  let top := max 0 y
  let w := (min r size.1 - left).toNat
  let h := (min b size.2 - top).toNat
  guard (w > 0 && h > 0)
  return ⟨left, top, w, h⟩

/-- Half-open, clipped, one-pixel crosshair or three-pixel drag border. -/
def Frame.bands (f : Frame) : List Rect :=
  let (w,h) := f.size
  let band := clip f.size
  match f.cursor, f.start with
  | none, _ => []
  | some (x,y), none =>
    [band 0 y w (y+1), band x 0 (x+1) h].filterMap id
  | some (x,y), some (a,b) =>
    let l := max 0 (min a x)
    let t := max 0 (min b y)
    let r := min (max 0 (max a x)) (w-1 : Nat)
    let d := min (max 0 (max b y)) (h-1 : Nat)
    [band (l-1) (t-1) (r+2) (t+2), band (l-1) (d-1) (r+2) (d+2),
     band (l-1) (t-1) (l+2) (d+2), band (r-1) (t-1) (r+2) (d+2)].filterMap id

/-- Incremental presentation covers both erasure and drawing. The Windows
backend uses one full blit to avoid exposing partially erased crosshairs. -/
def damage (windows : Bool) (old next : Frame) (age : Nat := 1) : List Rect :=
  let (w,h) := next.size
  if w == 0 || h == 0 then []
  else if windows || age != 1 || old.size != next.size then [⟨0, 0, w, h⟩]
  else if old == next then []
  else old.bands ++ next.bands

def Frame.draws (f : Frame) (p : Point) : Bool := f.bands.any (·.hit p)
def Frame.color (f : Frame) : Nat := if f.start.isSome then 0x00C8FF else 0xFF0000

def render (background : Image) (f : Frame) : Image :=
  fun p => if f.draws p then f.color else background p

/-- Pixel semantics of restoring the old bands and drawing the new ones.
Rust visits O(w + h) pixels on movement and none for an unchanged frame.
Resizing rebuilds the background in O(w h). Presentation cost is separate. -/
def update (background previous : Image) (old next : Frame) : Image :=
  if old.size ≠ next.size then render background next
  else if old = next then previous
  else fun p =>
    let restored := if old.draws p then background p else previous p
    if next.draws p then next.color else restored

theorem update_matches_render (bg : Image) (old next : Frame) :
    update bg (render bg old) old next = render bg next := by
  unfold update
  split
  · rfl
  split
  · subst next
    rfl
  funext p
  cases h : old.draws p <;> simp [render, h]

/-- Only age one guarantees the last frame. Any other age costs O(w h). -/
def redraw (age : Nat) (bg previous : Image) (old next : Frame) : Image :=
  if age = 1 then update bg previous old next else render bg next

theorem redraw_matches_render (age : Nat) (bg previous : Image) (old next : Frame)
    (valid : age = 1 → previous = render bg old) :
    redraw age bg previous old next = render bg next := by
  unfold redraw
  split
  · rename_i h
    rw [valid h, update_matches_render]
  · rfl

/-- Reject padding before indexing, both for source pixels and overlay strokes. -/
def packedFrame (src : Array Nat) (width age : Nat) (previous : Image) (old next : Frame) : Image :=
  let background := fun p : Point => src[p.2.toNat * width + p.1.toNat]?.getD 0
  fun p =>
    if 0 ≤ p.1 && p.1 < width && 0 ≤ p.2 && p.2.toNat * width + p.1.toNat < src.size then
      redraw age background previous old next p
    else 0

private def pixels := #[11, 12, 21, 22]
private def wide : Frame := ⟨(3, 3), none, none⟩
private def plain := packedFrame pixels 2 0 (fun _ => 99) wide wide
#guard pixels[2]? == some 21
#guard plain (2, 0) == 0
#guard plain (0, 1) == 21
#guard packedFrame pixels 2 1 plain wide {wide with cursor := some (1, 0)} (2, 0) == 0

private def cursorAt (i : Int) : Frame := ⟨(8, 8), none, some (i, i)⟩
private def bg : Image := fun _ => 42
private def stale := render bg (cursorAt 1)
#guard update bg stale (cursorAt 2) (cursorAt 3) (1, 1) == 0xFF0000
#guard redraw 2 bg stale (cursorAt 2) (cursorAt 3) (1, 1) == 42
#guard redraw 0 bg (fun _ => 0) (cursorAt 2) (cursorAt 3) (7, 7) == 42
#guard damage false (cursorAt 2) (cursorAt 2) 2 == [⟨0, 0, 8, 8⟩]

/-! ## Redraw scheduling
The scheduler coalesces updates in first-seen order. With hash membership,
marking is amortized expected O(1). Draining k dirty monitors takes expected
O(k) plus drawing. Time values are nanoseconds.
-/

def frameInterval (millihertz : Nat) :=
  1000000000000 / (if millihertz == 0 then 60000 else millihertz)

structure Scheduler where
  due : Nat := 0
  pending : Array Nat := #[]
  seen : Std.HashSet Nat := {}

def Scheduler.mark (s : Scheduler) (i : Nat) : Scheduler :=
  if s.seen.contains i then s else
    { s with pending := s.pending.push i, seen := s.seen.insert i }

def Scheduler.takeDue (s : Scheduler) (now interval : Nat) : Array Nat × Scheduler :=
  if s.pending.isEmpty || now < s.due then (#[], s)
  else (s.pending, { due := now + interval })

def Scheduler.deadline (s : Scheduler) : Option Nat :=
  if s.pending.isEmpty || s.due == 0 then none else some s.due

#guard localCursor ⟨-10, 0, 10, 10⟩ (3, -1) == (9, 0)
#guard nextSurface (some (20, 10)) (some (20, 10)) (9, 5) == none
private def cross : Frame := ⟨(20, 10), none, some (2, 3)⟩
#guard damage false cross cross == []
#guard damage false cross {cross with cursor := some (8, 6)} ==
  [⟨0,3,20,1⟩, ⟨2,0,1,10⟩, ⟨0,6,20,1⟩, ⟨8,0,1,10⟩]
#guard damage true cross cross == [⟨0,0,20,10⟩]
#guard render (fun _ => 0) {cross with start := some (19, 9)} (19, 5) == 0x00C8FF
#guard frameInterval 0 == 16666666
private def burst := ((Scheduler.mk 10 #[] {}).mark 2 |>.mark 1 |>.mark 2)
#guard (burst.takeDue 9 10).1 == #[]
#guard (burst.takeDue 10 10).1 == #[2, 1]
#guard (burst.takeDue 10 10).2.due == 20
#guard (burst.takeDue 10 10).2.deadline == none
#guard ((burst.takeDue 10 10).2.mark 1).deadline == some 20

end RustShot.Selection
