import Std

/-!
Executable models of RustShot's capture, recording, tray and clipboard algorithms.

Dimensions, offsets and timestamps use natural numbers in the range where the
Rust arithmetic fits. Coordinates are signed. Costs describe the Rust kernels
with fixed-width words and constant-time indexed reads. Allocation failures,
OS calls, codec internals and elapsed time are external inputs. These theorems
concern the models. They do not establish equivalence to compiled Rust.
-/
namespace RustShot.Media

/-! ## Pixel formats (capture.rs and selection.rs) -/

@[ext] structure Pixel where
  r : UInt8
  g : UInt8
  b : UInt8
  a : UInt8
  deriving Repr, DecidableEq

def black : Pixel := ⟨0, 0, 0, 255⟩
def clear : Pixel := ⟨0, 0, 0, 0⟩

/-- Only complete four-byte groups are pixels. The two reductions below take
linear time and allocate respectively three bytes or one word per pixel. -/
def pixels (bytes : Array UInt8) : Array Pixel :=
  Array.ofFn fun i : Fin (bytes.size / 4) =>
    let j := i.val * 4
    ⟨bytes[j], bytes[j+1], bytes[j+2], bytes[j+3]⟩

def rgb (bytes : Array UInt8) : Array UInt8 :=
  (pixels bytes).flatMap fun p => #[p.r, p.g, p.b]

def pack (p : Pixel) : Nat := p.r.toNat * 65536 + p.g.toNat * 256 + p.b.toNat

def unpack (n : Nat) : Pixel :=
  ⟨UInt8.ofNat (n / 65536), UInt8.ofNat (n / 256), UInt8.ofNat n, 255⟩

def softbuffer (bytes : Array UInt8) := (pixels bytes).map pack

theorem unpack_pack (p : Pixel) : unpack (pack p) = {p with a := 255} := by
  have hr := p.r.toNat_lt
  have hg := p.g.toNat_lt
  have hb := p.b.toNat_lt
  apply Pixel.ext <;> first | rfl | apply UInt8.toNat_inj.mp <;>
    simp only [unpack, pack, UInt8.toNat_ofNat'] <;> omega

/-- Swap the first and third bytes. The Win32 window path forces opaque alpha.
Rust changes complete groups in place and leaves any trailing bytes alone. -/
def swapRB (p : Pixel) : Pixel := ⟨p.b, p.g, p.r, p.a⟩
def windowPixel (p : Pixel) : Pixel := {swapRB p with a := 255}

theorem swap_twice (p : Pixel) : swapRB (swapRB p) = p := rfl
example : rgb #[1, 2, 3, 0, 9] = #[1, 2, 3] := by decide
example : softbuffer #[1, 2, 3, 0] = #[0x010203] := by
  simp only [softbuffer, pixels, Array.map_ofFn]
  decide

/-! ## Row strides and cropping -/

structure Size where
  w : Nat
  h : Nat
  deriving Repr, DecidableEq

def Size.area (s : Size) := s.w * s.h
def Size.stride (s : Size) := s.w * 4
def Size.bytes (s : Size) := s.stride * s.h

/-- Window extents must fit positive GDI dimensions. Compute the exact length
before comparing with the target's isize::MAX (the Rust allocation limit). -/
def windowBytes (s : Size) (maxSlice : Nat) : Option Nat :=
  if 0 < s.w ∧ s.w < 2^31 ∧ 0 < s.h ∧ s.h < 2^31 ∧ s.bytes ≤ maxSlice then
    some s.bytes
  else none

/-- Media Foundation accepts a DWORD length even on a 64-bit target. -/
def mediaBytes (s : Size) (maxSlice : Nat) : Option Nat :=
  if s.bytes ≤ maxSlice ∧ s.bytes < 2^32 then some s.bytes else none

/-- A successful Lock with a non-null pointer provides its actual capacity.
No mutable frame slice is created for a null pointer or a short buffer. -/
def writableFrame (s : Size) (maxSlice : Nat) (locked : Option Nat) : Option Nat := do
  let bytes ← mediaBytes s maxSlice
  let capacity ← locked
  if bytes ≤ capacity then some bytes else none

theorem writableFrame_iff (s : Size) (maxSlice capacity n : Nat) :
    writableFrame s maxSlice (some capacity) = some n ↔
      n = s.bytes ∧ n ≤ maxSlice ∧ n < 2^32 ∧ n ≤ capacity := by
  unfold writableFrame mediaBytes
  by_cases room : s.bytes ≤ capacity <;> split <;> simp [room] <;> omega

example : windowBytes ⟨2147483647, 2147483647⟩ (2^63 - 1) = none := by decide
example : mediaBytes ⟨32768, 32768⟩ (2^63 - 1) = none := by decide
example : mediaBytes ⟨32768, 16384⟩ (2^31 - 1) = none := by decide
example : mediaBytes ⟨1920, 1080⟩ (2^31 - 1) = some 8294400 := by decide
example : writableFrame ⟨64, 64⟩ (2^63 - 1) (some 16383) = none := by decide
example : writableFrame ⟨64, 64⟩ (2^63 - 1) none = none := by decide
example : writableFrame ⟨64, 64⟩ (2^63 - 1) (some 16384) = some 16384 := by decide

structure Region where
  x : Int
  y : Int
  size : Size
  deriving Repr, DecidableEq

/-- Strict bounds used by packed selection and the recording region check. -/
def fits (s : Size) (r : Region) : Bool :=
  r.x ≥ 0 && r.y ≥ 0 && r.size.w > 0 && r.size.h > 0 &&
  r.x.toNat + r.size.w ≤ s.w && r.y.toNat + r.size.h ≤ s.h

def raster (s : Size) (atXY : Nat → Nat → Pixel) : Array Pixel :=
  Array.ofFn fun i : Fin s.area => atXY (i.val % s.w) (i.val / s.w)

/-- Strip end-of-row padding on macOS (patches/screenshots/src/image_utils.rs).
The input has one pitch per row. Only complete rows are copied. -/
def tightRows (width pitch : Nat) (bytes : Array UInt8) : Option (Array UInt8) :=
  let stride := width * 4
  if pitch = 0 ∨ pitch < stride then none else
    some (Array.ofFn fun i : Fin (bytes.size / pitch * stride) =>
      bytes[i.val / stride * pitch + i.val % stride]!)

example : tightRows 1 5 #[1, 2, 3, 4, 0, 5, 6, 7, 8, 0] =
    some #[1, 2, 3, 4, 5, 6, 7, 8] := by decide

/-- X11 ZPixmap rounds each row up to the format's scanline alignment.
The decoder in patches/screenshots/src/linux/xorg.rs converts both fields to
bytes and skips the padding in O(1) per row. -/
def zPixmapStride (width pixelBytes alignment : Nat) : Nat :=
  (width * pixelBytes + alignment - 1) / alignment * alignment

def zPixmapOffset (width pixelBytes alignment x y : Nat) : Nat :=
  y * zPixmapStride width pixelBytes alignment + x * pixelBytes

theorem zPixmap_row_fits (width pixelBytes alignment : Nat)
    (valid : alignment = 1 ∨ alignment = 2 ∨ alignment = 4) :
    width * pixelBytes ≤ zPixmapStride width pixelBytes alignment := by
  unfold zPixmapStride
  rcases valid with rfl | rfl | rfl <;> omega

-- A three-pixel RGB565 row occupies six bytes plus two padding bytes.
-- The old packed index reads black padding instead of red at (0, 1).
example :
    let bytes : Array UInt8 := #[0,0,0,0,0,0,0,0, 0,248,224,7,31,0,0,0]
    let rgb565 := fun i : Nat => bytes[i]!.toNat + 256 * bytes[i+1]!.toNat
    rgb565 ((1 * 3 + 0) * 2) = 0 ∧ rgb565 (zPixmapOffset 3 2 4 0 1) = 0xf800 := by decide

/-- Packed crops validate the entire source but unpack only the selected pixels.
Both crop paths take O(output area) time and space for nonempty crops. -/
def cropPacked (s : Size) (data : Array Nat) (r : Region) : Option (Array Pixel) :=
  if fits s r && data.size ≥ s.area then
    some (raster r.size fun x y => unpack data[(r.y.toNat + y) * s.w + r.x.toNat + x]!)
  else none

/-- Raw RGBA preserves alpha. A full-screen crop returns the owned image in O(1).
Other requests use imageops::crop_imm, which clips at the far edges. -/
def cropRaw (s : Size) (data : Array Pixel) (r : Region) : Option (Size × Array Pixel) :=
  if r.x < 0 ∨ r.y < 0 ∨ data.size < s.area then none
  else if r = ⟨0, 0, s⟩ then some (s, data)
  else
    let size := Size.mk (min r.size.w (s.w - r.x.toNat)) (min r.size.h (s.h - r.y.toNat))
    some (size, raster size fun x y =>
      data.getD ((r.y.toNat + y) * s.w + r.x.toNat + x) clear)

example : cropPacked ⟨2, 1⟩ #[0, 0x010203] ⟨1, 0, ⟨1, 1⟩⟩ =
    some #[⟨1, 2, 3, 255⟩] := by decide
example : cropPacked ⟨2, 1⟩ #[0, 1] ⟨1, 0, ⟨2, 1⟩⟩ = none := by decide
example : cropRaw ⟨2, 1⟩ #[black, clear] ⟨1, 0, ⟨2, 1⟩⟩ =
    some (⟨1, 1⟩, #[clear]) := by decide

/-! ## Bottom-up RGB32 frames (record.rs) -/

/-- The destination row number counts up from the bottom. Source rows keep
their own stride even when cropped. A short row and all later rows are padding.
A preallocated Rust destination costs O(width × height) time and O(1) scratch
for positive dimensions. The model returns the written pixels as a new array. -/
def bottomUp (src dst : Size) (data : Array Pixel) (convert : Pixel → Pixel)
    (pad : Pixel := black) : Array Pixel :=
  let copyWidth := min src.w dst.w
  raster dst fun x row =>
    let y := dst.h - 1 - row
    let start := y * src.w
    if y < src.h ∧ x < copyWidth ∧ start + copyWidth ≤ data.size then
      convert (data.getD (start + x) pad)
    else pad

/-- If the output is too short the region converters leave it untouched.
RGBA input needs a swap. Top-down BGRA input from GDI needs only the row flip. -/
def regionFrame (src dst : Size) (data : Array Pixel) (capacity : Nat) (rgba : Bool) :=
  if capacity < dst.bytes then none
  else some (bottomUp src dst data (if rgba then swapRB else id))

/-- The tight RGBA converter infers complete source rows on short input.
A partial first row can still supply a narrower one-row image. -/
def tightFrame (dst : Size) (data : Array Pixel) (capacity : Nat) :=
  let w := min dst.w data.size
  let h := if w = 0 then 0 else min dst.h (data.size / w)
  regionFrame ⟨w, h⟩ dst data capacity true

/-- The strict padded helper rejects undersized buffers and zero-fills margins. -/
def checkedFrame (src dst : Size) (data : Array Pixel) (capacity : Nat) :=
  if src.w > dst.w ∨ src.h > dst.h ∨ data.size < src.area ∨ capacity < dst.bytes then none
  else some (bottomUp src dst data swapRB clear)

theorem frame_bytes (src dst : Size) (data : Array Pixel) (f : Pixel → Pixel) (pad : Pixel) :
    (bottomUp src dst data f pad).size * 4 = dst.bytes := by
  simp only [bottomUp, raster, Array.size_ofFn, Size.area, Size.bytes, Size.stride]
  exact Nat.mul_right_comm _ _ _

/-- Even when the strides differ, every pixel of a complete copied row lands
in the mirrored destination row at exactly the same column. -/
theorem copied_pixel (src dst : Size) (data : Array Pixel) (f : Pixel → Pixel) (pad : Pixel)
    (x y : Nat) (hx : x < min src.w dst.w) (hy : y < min src.h dst.h)
    (row : y * src.w + min src.w dst.w ≤ data.size) :
    (bottomUp src dst data f pad)[(dst.h - 1 - y) * dst.w + x]? =
      some (f (data.getD (y * src.w + x) pad)) := by
  let rev := dst.h - 1 - y
  have fitsRow : (rev + 1) * dst.w ≤ dst.h * dst.w :=
    Nat.mul_le_mul_right _ (by unfold rev; omega)
  rw [Nat.succ_mul] at fitsRow
  have bound : rev * dst.w + x < dst.area := by
    rw [Size.area, Nat.mul_comm dst.w dst.h]
    omega
  have col : x < dst.w := by omega
  have mirror : dst.h - 1 - rev = y := by unfold rev; omega
  simp only [bottomUp, raster, Array.getElem?_ofFn]
  split
  · rw [Nat.add_comm (rev * dst.w) x, Nat.add_mul_mod_self_right, Nat.mod_eq_of_lt col,
        Nat.add_mul_div_right _ _ (by omega), Nat.div_eq_of_lt col, Nat.zero_add, mirror]
    simp [show y < src.h by omega, hx, row]
  · contradiction

example : bottomUp ⟨2, 2⟩ ⟨1, 3⟩ #[⟨1,2,3,4⟩, clear, ⟨5,6,7,8⟩] swapRB =
    #[black, ⟨7,6,5,8⟩, ⟨3,2,1,4⟩] := by decide
example : regionFrame ⟨1, 1⟩ ⟨1, 1⟩ #[black] 3 false = none := by decide
example : tightFrame ⟨2, 1⟩ #[clear] 8 = some #[clear, black] := by decide

/-! ## Recording setup and timing -/

inductive StartError where
  | zeroFps | excessiveFps | unsupported
  deriving Repr, DecidableEq

def validateStart (fps : Nat) (windows : Bool) : Option StartError :=
  if fps = 0 then some .zeroFps
  else if fps > 240 then some .excessiveFps
  else if windows then none else some .unsupported

/-- In the writer, valid geometry and a matching display origin are required
before the output file is created. The origin search costs O(displays). -/
def recordingMonitor (monitors : List ((Int × Int) × Size)) (origin : Int × Int) (r : Region) :
    Option (Nat × Region) := do
  let i ← monitors.findIdx? (fun m => m.1 == origin)
  let (_, bounds) ← monitors[i]?
  guard (fits bounds r)
  return (i, r)

-- A 200% desktop still uses physical pixels on both recording paths.
-- Scaling a second time would move x = 2500 off the right edge.
example : recordingMonitor [((0,0), ⟨3840,2160⟩)] (0,0) ⟨2500,10,⟨100,100⟩⟩ =
    some (0, ⟨2500,10,⟨100,100⟩⟩) := by decide
example : recordingMonitor [((0,0), ⟨3840,2160⟩)] (0,0) ⟨5000,20,⟨200,200⟩⟩ =
    none := by decide

def roundEven (n : Nat) := (n + 1) / 2 * 2
def encodedDimension (n : Nat) := if n = 0 then 0 else max 64 (roundEven n)

theorem encoder_valid (n : Nat) (h : 0 < n) :
    n ≤ encodedDimension n ∧ 64 ≤ encodedDimension n ∧ encodedDimension n % 2 = 0 := by
  unfold encodedDimension roundEven
  split <;> omega

def packPair (hi lo : UInt32) := hi.toNat * 2^32 + lo.toNat

/-- GDI writes directly into the media buffer when the bitmap already has the
encoded size. Otherwise it needs a top-down scratch bitmap of O(bitmap area).
Only initialization failure selects the screen capture fallback. -/
inductive FramePath where
  | directBgra | flipBgra | convertRgba
  deriving Repr, DecidableEq

def framePath (bitmap : Option Size) (dst : Size) : FramePath :=
  match bitmap with
  | none => .convertRgba
  | some size => if size = dst then .directBgra else .flipBgra

/-- First successful Media Foundation setup, in order of preference. -/
inductive Writer where
  | lowLatency (hardware : Bool) | defaults
  deriving Repr, DecidableEq

def configureWriter (works : Writer → Bool) : Option Writer :=
  [.lowLatency true, .lowLatency false, .defaults].find? works

def durationHns (fps : Nat) := 10000000 / fps
def sampleTime (fps slot : Nat) := slot * 10000000 / fps

/-- FramePacer advances on each attempt, even if capture drops the frame.
Skipping missed slots costs O(1) regardless of how late the caller is. -/
def nextSlot (fps : Nat) (last : Option Nat) (elapsedNs : Nat) :=
  match last with
  | none => 0
  | some prev => max (prev + 1) (elapsedNs * fps / 1000000000)

structure Timing where
  slot : Nat
  timestamp : Nat
  duration : Nat
  deadlineNs : Nat

def pace (fps : Nat) (last : Option Nat) (elapsedNs : Nat) : Timing :=
  let slot := nextSlot fps last elapsedNs
  let t := sampleTime fps slot
  ⟨slot, t, max 1 (sampleTime fps (slot + 1) - t), (slot + 1) * 1000000000 / fps⟩

theorem catches_up (fps prev elapsed : Nat) :
    prev < nextSlot fps (some prev) elapsed ∧
    elapsed * fps / 1000000000 ≤ nextSlot fps (some prev) elapsed := by
  simp only [nextSlot]
  omega

theorem whole_seconds (fps seconds : Nat) (positive : 0 < fps) :
    sampleTime fps (seconds * fps) = seconds * 10000000 := by
  unfold sampleTime
  rw [Nat.mul_right_comm, Nat.mul_div_cancel _ positive]

theorem timestamp_step (fps n : Nat) (valid : 0 < fps ∧ fps ≤ 240) :
    sampleTime fps n < sampleTime fps (n + 1) := by
  unfold sampleTime
  apply (Nat.le_div_iff_mul_le valid.1).mpr
  have h := Nat.div_mul_le_self (n * 10000000) fps
  rw [Nat.succ_mul, Nat.succ_mul]
  omega

/-- Three reusable capture buffers. A failed capture returns its slot.
The encoder returns a slot after copying, even if submission fails. -/
inductive RingEvent where | captured | captureFailed | recycled

def pendingAfter (pending : Nat) : RingEvent → Nat
  | .captured => min 3 (pending + 1)
  | .captureFailed => pending
  | .recycled => pending - 1

theorem bounded_ring (n : Nat) (h : n ≤ 3) (events : List RingEvent) :
    events.foldl pendingAfter n ≤ 3 := by
  induction events generalizing n with
  | nil => exact h
  | cons event rest ih =>
    apply ih
    cases event <;> simp only [pendingAfter] <;> omega

/-- Model successful pool allocation and externally observed reference counts.
The buffer count includes the temporary reference acquired for the check. -/
inductive Acquisition where | reuse (index : Nat) | cacheNew | temporary
  deriving DecidableEq

def acquire (references : List (Nat × Option Nat)) : Acquisition :=
  match references.findIdx? (· == (1, some 2)) with
  | some i => .reuse i
  | none => if references.length < 8 then .cacheNew else .temporary

#guard acquire [(1, none), (1, some 3), (1, some 2)] == .reuse 2
#guard acquire (List.replicate 8 (2, some 2)) == .temporary
#guard [RingEvent.captured, .captureFailed, .recycled].foldl pendingAfter 0 == 0

example : validateStart 241 false = some .excessiveFps := by decide
example : configureWriter (· != .lowLatency true) = some (.lowLatency false) := by decide
example : packPair 1920 1080 = 0x78000000438 := by decide
example : sampleTime 30 3 = 1000000 := by decide
#guard nextSlot 30 none 1000000000 == 0
#guard nextSlot 30 (some 2) 1000000000 == 30
#guard nextSlot 30 (some 2) 0 == 3
#guard (pace 30 (some 1) 0).duration == 333334

/-! ## Linux selection pipe (selection_clipboard.rs) -/

def le32 (n : Nat) : List UInt8 :=
  [UInt8.ofNat n, UInt8.ofNat (n / 256), UInt8.ofNat (n / 65536), UInt8.ofNat (n / 16777216)]

def read32 (a b c d : UInt8) :=
  a.toNat + b.toNat * 256 + c.toNat * 65536 + d.toNat * 16777216

def transferable (s : Size) : Bool := s.bytes > 0 && s.bytes ≤ 512 * 1024 * 1024

inductive Transfer where
  | cancelled | partialHeader | invalidSize | partialPixels
  | image (size : Size) (bytes : List UInt8)
  deriving Repr, DecidableEq

/-- Two little-endian u32 fields precede exactly one RGBA image. A first-byte
EOF means cancellation. The reader stops at the declared length even when more
data follows. Time and receiver storage are O(declared bytes) after validation. -/
def receive : List UInt8 → Transfer
  | [] => .cancelled
  | a::b::c::d::e::f::g::h::rest =>
    let s := Size.mk (read32 a b c d) (read32 e f g h)
    if transferable s then
      let payload := rest.take s.bytes
      if payload.length = s.bytes then .image s payload else .partialPixels
    else .invalidSize
  | _ => .partialHeader

def send (s : Size) (data : List UInt8) : Option (List UInt8) :=
  let payload := data.take s.bytes
  if transferable s && payload.length = s.bytes then some (le32 s.w ++ le32 s.h ++ payload)
  else none

private theorem read_word (n : Nat) (h : n < 2^32) :
    read32 (UInt8.ofNat n) (UInt8.ofNat (n / 256)) (UInt8.ofNat (n / 65536))
      (UInt8.ofNat (n / 16777216)) = n := by
  simp only [read32, UInt8.toNat_ofNat']
  omega

theorem pipe_roundtrip (s : Size) (data : List UInt8) (hw : s.w < 2^32) (hh : s.h < 2^32)
    (valid : transferable s) (len : data.length = s.bytes) :
    (send s data).map receive = some (.image s data) := by
  have takeAll : data.take s.bytes = data := by rw [← len, List.take_length]
  simp [send, takeAll, valid, len, le32, receive, read_word _ hw, read_word _ hh]

example : receive [] = .cancelled := by decide
example : receive (le32 1 ++ le32 1 ++ [1, 2]) = .partialPixels := by decide
example : receive (le32 16384 ++ le32 16384) = .invalidSize := by decide

/-! ## Capture and save policy (capture.rs), tray glyph (tray.rs) -/

def resolveScreen (count : Nat) (requested : Option Nat) : Option Nat :=
  let i := requested.getD 0
  if i < count then some i else none

inductive Format where
  | png | jpg | bmp
  deriving Repr, DecidableEq

/-- The clock supplies the local YYYYMMDD_HHMMSS_NNNNNNNNN stamp.
Generating a path costs O(directory bytes). Explicit output is used verbatim. -/
def screenshotPath (requested : Option System.FilePath) (dir : System.FilePath)
    (stamp : String) (format : Format) : System.FilePath :=
  match requested with
  | some path => path
  | none =>
    let ext := match format with | .png => "png" | .jpg => "jpg" | .bmp => "bmp"
    dir / s!"screenshot_{stamp}.{ext}"

def recordingPath (dir : System.FilePath) (stamp : String) : System.FilePath :=
  dir / s!"recording_{stamp}.mp4"

inductive Encoder where
  | pngFastSub | jpeg (quality : Nat) | bmp
  deriving Repr, DecidableEq

/-- The JPEG path allocates a linear RGB copy. PNG and BMP borrow RGBA. -/
def encoderInput (format : Format) (raw : Array UInt8) : Encoder × Array UInt8 :=
  match format with
  | .png => (.pngFastSub, raw)
  | .jpg => (.jpeg 90, rgb raw)
  | .bmp => (.bmp, raw)

inductive SaveFailure where
  | directory | create | encode | flush
  deriving Repr, DecidableEq

def save (fails : SaveFailure → Bool) : Option SaveFailure :=
  [.directory, .create, .encode, .flush].find? fails

/-- The predicate means attempt deletion. Equal paths and canonical aliases
are protected. A save error keeps the original, a decode failure discards it. -/
def discardPortalCopy (aliasesOutput decoded : Bool) (failure : Option SaveFailure) : Bool :=
  !aliasesOutput && (!decoded || failure.isNone)

theorem preserve_alias (decoded : Bool) (failure : Option SaveFailure) :
    discardPortalCopy true decoded failure = false := by simp [discardPortalCopy]

example : discardPortalCopy false true (some .flush) = false := by decide

/-- The icon is rasterized at compile time. Its fixed 32 × 32 size bounds
the cost of copying its 4096 RGBA bytes at startup. -/
def iconPixel (x y : Nat) : Pixel :=
  if 4 ≤ x ∧ x ≤ 28 ∧ 6 ≤ y ∧ y ≤ 26 then
    if (Int.ofNat x - 16)^2 + (Int.ofNat y - 16)^2 ≤ 36 then ⟨255,255,255,255⟩
    else ⟨41,128,185,255⟩
  else clear

def trayIcon := raster ⟨32, 32⟩ iconPixel
example : iconPixel 22 16 = ⟨255,255,255,255⟩ := by decide
example : iconPixel 23 16 = ⟨41,128,185,255⟩ := by decide
example : iconPixel 16 27 = clear := by decide

end RustShot.Media
