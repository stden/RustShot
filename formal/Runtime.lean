import Std

/-! Executable models of the dispatch and ownership decisions in RustShot.
The SIMD model assumes the documented byte shuffle semantics on each 128-bit
lane. It describes the indices used, leaving pointer validity and hardware
feature detection to the Rust implementation and its tests. -/
namespace RustShot.Runtime

/-! ## SIMD blocks and scalar tails (src/simd.rs) -/

structure Plan where
  avxBlocks : Nat
  ssseBlocks : Nat
  scalarPixels : Nat
  deriving DecidableEq, Repr

/-- AVX2 handles eight pixels at once, followed by SSSE3 groups of four
when available. The final scalar loop handles every remaining pixel. -/
def plan (avx2 ssse3 : Bool) (pixels : Nat) : Plan :=
  let a := if avx2 then pixels / 8 else 0
  let rest := pixels - 8 * a
  let s := if ssse3 then rest / 4 else 0
  ⟨a, s, rest - 4 * s⟩

theorem exactCover (avx2 ssse3 : Bool) (n : Nat) :
    let p := plan avx2 ssse3 n
    8 * p.avxBlocks + 4 * p.ssseBlocks + p.scalarPixels = n ∧
    (ssse3 = true → p.scalarPixels < 4) ∧ (avx2 = true → p.scalarPixels < 8) := by
  cases avx2 <;> cases ssse3 <;> simp [plan] <;> omega

/-- Count loop iterations for a row of bytes. The two bounds give Θ(n)
work with fixed vector widths. An incomplete trailing pixel remains intact. -/
theorem rowWork (avx2 ssse3 : Bool) (bytes : Nat) :
    let p := plan avx2 ssse3 (bytes / 4)
    let steps := p.avxBlocks + p.ssseBlocks + p.scalarPixels
    4 * steps ≤ bytes ∧ bytes ≤ 32 * steps + 3 ∧
    32 * p.avxBlocks + 16 * p.ssseBlocks + 4 * p.scalarPixels + bytes % 4 = bytes := by
  have h := (exactCover avx2 ssse3 (bytes / 4)).1
  dsimp
  omega

/-- One 16-byte shuffle mask, repeated in each AVX2 lane. A top bit
selects zero in the alpha slot for packed pixels. -/
def mask (zeroAlpha : Bool) (slot : Fin 16) : Nat :=
  if zeroAlpha then
    #[2,1,0,128,6,5,4,128,10,9,8,128,14,13,12,128][slot.val]
  else
    #[2,1,0,3,6,5,4,7,10,9,8,11,14,13,12,15][slot.val]

theorem maskMatchesScalar : ∀ (zeroAlpha : Bool) (slot : Fin 16),
    let channel := slot.val % 4
    mask zeroAlpha slot =
      if zeroAlpha && channel == 3 then 128
      else 4 * (slot.val / 4) + (if channel == 3 then 3 else 2 - channel) := by decide

/-- In the GDI and unpack kernels the final bitwise OR forces alpha to 255,
regardless of the shuffled alpha value. -/
def laneByte (src : Nat → UInt8) (slot : Fin 16) (zeroAlpha forceAlpha : Bool) : UInt8 :=
  let srcIndex := mask zeroAlpha slot
  let value := if srcIndex = 128 then 0 else src srcIndex
  if forceAlpha && slot.val % 4 == 3 then 255 else value

theorem alphaModes (src : Nat → UInt8) (slot : Fin 16) (zeroAlpha forceAlpha : Bool)
    (alpha : slot.val % 4 = 3) :
    laneByte src slot zeroAlpha forceAlpha =
      if forceAlpha then 255 else if zeroAlpha then 0 else src slot.val := by
  have h : 4 * (slot.val / 4) + 3 = slot.val := by omega
  have small : slot.val ≠ 128 := by omega
  cases zeroAlpha <;> cases forceAlpha <;>
    simp [laneByte, maskMatchesScalar, alpha, h, small]

/-- Once each lane implements the scalar pixel operation, splitting the
row at either vector boundary preserves both pixel order and count. -/
def convertRow {α β : Type} (avx2 ssse3 : Bool) (f : α → β) (xs : List α) :=
  let p := plan avx2 ssse3 xs.length
  let rest := xs.drop (8 * p.avxBlocks)
  (xs.take (8 * p.avxBlocks)).map f ++
    ((rest.take (4 * p.ssseBlocks)).map f ++ (rest.drop (4 * p.ssseBlocks)).map f)

theorem convertRowMatchesScalar {α β : Type} (avx2 ssse3 : Bool) (f : α → β) (xs : List α) :
    convertRow avx2 ssse3 f xs = xs.map f := by
  simp only [convertRow, ← List.map_append, List.take_append_drop]

#guard plan true true 15 == ⟨1, 1, 3⟩
#guard plan false true 15 == ⟨0, 3, 3⟩
#guard plan true false 15 == ⟨1, 0, 7⟩
#guard plan false false 15 == ⟨0, 0, 15⟩

/-! ## JPEG input (src/capture.rs and src/simd.rs)
The lane shuffle drops alpha from four RGBA pixels. Only the first twelve
bytes of each shuffled lane contain RGB data. -/
def rgbMask (slot : Fin 16) : Nat :=
  #[0,1,2,4,5,6,8,9,10,12,13,14,128,128,128,128][slot.val]

/-- AVX2 permutes 32-bit words to move both padding words past the 24-byte store. -/
def rgbAvxSource (slot : Fin 24) : Nat :=
  let word := #[0,1,2,4,5,6,3,7][slot.val / 4]'(by simp; omega)
  16 * (word / 4) + rgbMask ⟨4 * (word % 4) + slot.val % 4, by omega⟩

/-- Every byte written by either vector kernel reads the same source
channel as scalar removal of the fourth byte of each pixel. -/
theorem rgbMatchesScalar :
    (∀ i : Fin 12, rgbMask ⟨i.val, by omega⟩ = 4 * (i.val / 3) + i.val % 3) ∧
    (∀ i : Fin 24, rgbAvxSource i = 4 * (i.val / 3) + i.val % 3) := by decide

/-- Exact stores per block plus the scalar tail cover the allocated RGB
buffer. Incomplete trailing RGBA pixels contribute no output bytes. -/
theorem rgbOutputBytes (avx2 ssse3 : Bool) (bytes : Nat) :
    let p := plan avx2 ssse3 (bytes / 4)
    (16 + 8) * p.avxBlocks + (8 + 4) * p.ssseBlocks + 3 * p.scalarPixels = 3 * (bytes / 4) := by
  have h := (exactCover avx2 ssse3 (bytes / 4)).1
  dsimp
  omega

/-! ## GDI capture setup (src/gdi.rs)
Preparation starts with an owned monitor device context. The cleanup list
records release attempts in order, even if a native cleanup call fails. -/
inductive Handle where
  | monitor | memory | bitmap
  deriving DecidableEq, Repr

def allocateBitmap (ok : Bool) : List Handle × List Handle :=
  if ok then ([.monitor, .memory, .bitmap], []) else ([], [.memory, .monitor])

theorem contextsAccountedFor (ok : Bool) :
    let (owned, released) := allocateBitmap ok
    (owned ++ released).Nodup ∧ .monitor ∈ owned ++ released ∧
      .memory ∈ owned ++ released ∧ (.bitmap ∈ owned ↔ ok = true) := by
  cases ok <;> decide

/-- The first failed operation stops setup. The return value separates
resources transferred to the caller from those released on failure. -/
def prepareCapture (memory bitmap selected : Bool) : List Handle × List Handle :=
  if !memory then ([], [.monitor])
  else if bitmap && !selected then ([], [.bitmap, .memory, .monitor])
  else allocateBitmap bitmap

theorem captureOwnership (memory bitmap selected : Bool) :
    let (owned, released) := prepareCapture memory bitmap selected
    (owned ++ released).Nodup ∧ .monitor ∈ owned ++ released ∧
      (.memory ∈ owned ++ released ↔ memory = true) ∧
      (.bitmap ∈ owned ++ released ↔ memory && bitmap) ∧
      (owned ≠ [] ↔ memory && bitmap && selected) := by
  cases memory <;> cases bitmap <;> cases selected <;> decide

example : prepareCapture false true true = ([], [.monitor]) := by decide
example : prepareCapture true false true = ([], [.memory, .monitor]) := by decide
example : prepareCapture true true false = ([], [.bitmap, .memory, .monitor]) := by decide
example : prepareCapture true true true = ([.monitor, .memory, .bitmap], []) := by decide

/-! ## Tray clipboard ownership (src/clipboard.rs)
Handles are opaque IDs. Acquisition and image publication outcomes are
inputs. Owner bookkeeping costs O(1) per copy, excluding the native call. -/

inductive CopyStatus where
  | noAccess | writeFailed | copied
  deriving DecidableEq, Repr

def copy (owner opened : Option Nat) (written : Bool) : Option Nat × CopyStatus :=
  match owner.orElse (fun _ => opened) with
  | none => (none, .noAccess)
  | some id => (some id, if written then .copied else .writeFailed)

theorem retainsOwner (id : Nat) (attempts : List (Option Nat × Bool)) :
    attempts.foldl (fun owner t => (copy owner t.1 t.2).1) (some id) = some id := by
  induction attempts with
  | nil => rfl
  | cons _ _ ih => exact ih

theorem retryAfterWriteFailure (id : Nat) :
    copy (copy none (some id) false).1 none true = (some id, .copied) := rfl

#guard copy none none true == (none, .noAccess)
#guard copy none (some 7) false == (some 7, .writeFailed)
#guard copy (some 7) (some 9) true == (some 7, .copied)

/-! ## Windows settings dialog (src/settings_dialog.rs)
The dialog validates the supplied text before writing settings. Rust's
unsigned decimal parser accepts one leading plus and rejects whitespace.
The 240 limit also excludes every value above the u32 range. -/

def validateFps (s : String) : Option Nat :=
  let digits := if s.startsWith "+" then (s.drop 1).toString else s
  digits.toNat?.filter fun n => 0 < n && n ≤ 240

def formatName (index : Int) : String :=
  if index == 1 then "jpg" else if index == 2 then "bmp" else "png"

structure Form where
  shots : String
  recordings : String
  formatIndex : Int
  fpsText : String
  autoStart : Bool

structure Values where
  shots : String
  recordings : String
  format : String
  fps : Nat
  autoStart : Bool
  deriving DecidableEq, Repr

def validateForm (form : Form) : Option Values := do
  guard (form.shots ≠ "" ∧ form.recordings ≠ "")
  let fps ← validateFps form.fpsText
  return ⟨form.shots, form.recordings, formatName form.formatIndex, fps, form.autoStart⟩

theorem acceptedValues (form : Form) (v : Values) (ok : validateForm form = some v) :
    v.shots ≠ "" ∧ v.recordings ≠ "" ∧ 0 < v.fps ∧ v.fps ≤ 240 := by
  simp [validateForm, validateFps, Option.bind_eq_some_iff, Option.filter_eq_some_iff] at ok
  rcases ok with ⟨⟨_, paths⟩, n, ⟨_, lo, hi⟩, rfl⟩
  unfold guard at paths
  split at paths
  · rename_i h
    exact ⟨h.1, h.2, lo, hi⟩
  · cases paths

/-- The saved shortcuts and extension fields are represented by α.
Synchronize autorun and close only after a successful write. -/
def save {α : Type} (form : Form) (hidden : α) (writeOK : Bool) :
    Option ((Values × α) × Bool) := do
  let v ← validateForm form
  guard writeOK
  return ((v, hidden), v.autoStart)

theorem savePreservesHidden {α : Type} (form : Form) (hidden : α) (writeOK : Bool)
    (v : Values) (after : α) (autorun : Bool)
    (ok : save form hidden writeOK = some ((v, after), autorun)) :
    writeOK = true ∧ after = hidden ∧ autorun = v.autoStart := by
  cases h : validateForm form <;> cases writeOK <;> simp [save, h] at ok
  · cases ok
  · rename_i result
    change some ((result, hidden), result.autoStart) = some ((v, after), autorun) at ok
    cases ok
    exact ⟨rfl, rfl, rfl⟩

#guard validateFps "+00030" == some 30
#guard validateFps "240" == some 240
#guard ["", "0", "241", " 30", "30 ", "-1", "++30", "4294967296"].all fun s =>
  validateFps s == none
#guard formatName (-1) == "png" && formatName 1 == "jpg" && formatName 2 == "bmp"
private def sample : Form := ⟨"shots", "videos", 2, "60", false⟩
#guard validateForm {sample with shots := ""} == none
#guard validateForm {sample with recordings := ""} == none
#guard save sample "PrintScreen" false == none
#guard save sample "PrintScreen" true ==
  some ((⟨"shots", "videos", "bmp", 60, false⟩, "PrintScreen"), false)

end RustShot.Runtime
