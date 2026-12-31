import Std

/-! Settings persistence (src/settings.rs). Model a top-level object with complete fields.
    The scanner skips separators inside strings and nested values. Each character
    is visited a bounded number of times. The ordered map adds O(log k) comparisons
    per field for k distinct keys. Paths are supplied in the host's native spelling. -/
namespace RustShot.Settings

def normalizeFps (n : Nat) : Nat := if n == 0 || n > 4294967295 then 30 else n

theorem normalized_fps_positive (n : Nat) : 0 < normalizeFps n := by
  unfold normalizeFps
  split <;> simp_all <;> omega

def normalizeFormat (s : String) : String :=
  if ["png", "jpg", "bmp"].contains s then s else "png"

private def escapes : List (Char × Char) :=
  [('\\', '\\'), ('"', '"'), ('\x08', 'b'), ('\x0c', 'f'), ('\n', 'n'), ('\r', 'r'), ('\t', 't')]

def quote (s : String) : String :=
  let body := s.toList.flatMap fun c =>
    match escapes.lookup c with
    | some e => ['\\', e]
    | none =>
      if c.toNat < 32 then
        ['\\', 'u', '0', '0', Nat.digitChar (c.toNat / 16), Nat.digitChar (c.toNat % 16)]
      else [c]
  String.ofList ('"' :: body ++ ['"'])

private def unescape : List Char → List Char
  | '\\' :: 'u' :: '0' :: '0' :: h :: l :: cs =>
    let digit := "0123456789abcdef".toList.idxOf l.toLower
    if (h == '0' || h == '1') && digit < 16 then
      Char.ofNat ((h.toNat - 48) * 16 + digit) :: unescape cs
    else '\\' :: 'u' :: unescape ('0' :: '0' :: h :: l :: cs)
  | '\\' :: c :: cs =>
    match (('/','/') :: escapes.map Prod.swap).lookup c with
    | some d => d :: unescape cs
    | none => '\\' :: c :: unescape cs
  | c :: cs => c :: unescape cs
  | [] => []

def unquote (s : String) : Option String := do
  guard (s.length ≥ 2 && s.startsWith "\"" && s.endsWith "\"")
  return String.ofList (unescape ((s.drop 1).dropEnd 1).toString.toList)

abbrev Fields := Std.TreeMap String String

private structure Scanner where
  quoted : Bool := false
  escaped : Bool := false
  depth : Nat := 0
  key : Option String := none
  rev : List Char := []
  fields : Fields := {}

private def token (s : Scanner) := (String.ofList s.rev.reverse).trimAscii.toString

private def scan (s : Scanner) (c : Char) : Scanner :=
  let next := { s with rev := c :: s.rev }
  if s.escaped then { next with escaped := false }
  else if s.quoted && c == '\\' then { next with escaped := true }
  else if c == '"' then { next with quoted := !s.quoted }
  else if s.quoted then next
  else if c == '{' || c == '[' then { next with depth := s.depth + 1 }
  else if s.depth > 0 && (c == '}' || c == ']') then { next with depth := s.depth - 1 }
  else if s.depth != 0 then next
  else if c == ':' && s.key.isNone then { s with key := unquote (token s), rev := [] }
  else if c == ',' then
    match s.key with
    | some k => { fields := s.fields.insertIfNew k (token s) }
    | none => { fields := s.fields }
  else next

def fields (json : String) : Fields :=
  let raw := json.trimAscii
  if raw.startsWith "{" && raw.endsWith "}" then
    let body := ((raw.drop 1).dropEnd 1).toString
    (scan (body.toList.foldl scan {}) ',').fields
  else {}

structure Config where
  shots : String
  recordings : String
  format : String
  fps : Nat
  autoStart : Bool
  screenshotKey : String
  windowKey : String
  recordKey : String
  extra : Fields

/-- The Windows dialog supplies only the five visible fields. The latest
on-disk version supplies the shortcuts and unknown fields at save time. -/
def mergeDialogEdits (edited saved : Config) : Config :=
  { edited with
    screenshotKey := saved.screenshotKey
    windowKey := saved.windowKey
    recordKey := saved.recordKey
    extra := saved.extra }

theorem dialogPreservesHiddenFields (edited saved : Config) :
    let result := mergeDialogEdits edited saved
    result.screenshotKey = saved.screenshotKey ∧ result.windowKey = saved.windowKey ∧
      result.recordKey = saved.recordKey ∧ result.extra = saved.extra :=
  ⟨rfl, rfl, rfl, rfl⟩

theorem latestDialogEdits (latest prior saved : Config) :
    mergeDialogEdits latest (mergeDialogEdits prior saved) = mergeDialogEdits latest saved := rfl

def reserved : List String := ["screenshots_dir", "recordings_dir", "default_format",
  "recording_fps", "auto_start", "screenshot_hotkey", "window_hotkey", "record_hotkey"]

private def extras (f : Fields) : Fields :=
  f.filter fun k v => !reserved.contains k && !v.isEmpty

def parse (json defaultShots defaultRecordings : String) : Config :=
  let f := fields json
  let text := fun k d => ((f.get? k).bind unquote).getD d
  let path := fun k d => let p := text k d; if p.isEmpty then d else p
  { shots := path "screenshots_dir" defaultShots
    recordings := path "recordings_dir" defaultRecordings
    format := normalizeFormat (text "default_format" "png")
    fps := normalizeFps (((f.get? "recording_fps").bind String.toNat?).getD 30)
    autoStart := f.get? "auto_start" != some "false"
    screenshotKey := text "screenshot_hotkey" "PrintScreen"
    windowKey := text "window_hotkey" "Alt+PrintScreen"
    recordKey := text "record_hotkey" "Ctrl+Shift+R"
    extra := extras f }

def encode (s : Config) : String :=
  let values := [quote s.shots, quote s.recordings, quote s.format, toString s.fps,
    toString s.autoStart, quote s.screenshotKey, quote s.windowKey, quote s.recordKey]
  let pairs := reserved.zip values ++ (extras s.extra).toList
  "{\n  " ++ String.intercalate ",\n  " (pairs.map fun (k, v) => quote k ++ ": " ++ v) ++ "\n}"

#guard unquote (quote "C:\\a\n\"b\"") == some "C:\\a\n\"b\""
-- Check the complete JSON control range, including the 27 values without a short escape.
#guard (List.range 32).all fun n =>
  let c := String.singleton (Char.ofNat n)
  (quote c).toList.all (fun out => out.toNat ≥ 32) && unquote (quote c) == some c
#guard unquote "\"\\u001B\"" == some "\x1b"
#guard normalizeFps 0 == 30 && normalizeFormat "jpeg" == "png"
private def sample := parse
  "{\"future\":{\"a\":[\"x,}\",2]},\"recording_fps\":24,\"recording_fps\":8,\"auto_start\":false}"
  "pictures" "videos"
#guard sample.fps == 24 && !sample.autoStart
#guard (mergeDialogEdits { sample with fps := 60, extra := {} }
  { sample with screenshotKey := "Ctrl+F10" }).screenshotKey == "Ctrl+F10"
#guard (mergeDialogEdits { sample with fps := 60, extra := {} } sample).fps == 60
#guard (mergeDialogEdits { sample with extra := {} } sample).extra.toList == sample.extra.toList
#guard sample.extra.get? "future" == some "{\"a\":[\"x,}\",2]}"
#guard (parse (encode sample) "" "").extra.toList == sample.extra.toList
#guard (fields (encode { sample with extra := sample.extra.insert "recording_fps" "1" })).get?
  "recording_fps" == some "24"

end RustShot.Settings
