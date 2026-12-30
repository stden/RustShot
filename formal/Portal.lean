import Std

/-! Wayland screenshot policy and the response protocol (src/portal.rs).
    D-Bus events are supplied in delivery order. Local URI decoding takes
    linear time in the number of input bytes, including UTF-8 validation. -/
namespace RustShot.Portal

inductive Backend where
  | x11 | wayland
  deriving BEq

def backend (session display : Option String) : Backend :=
  match session with
  | some "wayland" => .wayland
  | some "x11" => .x11
  | _ => if display.any (· != "") then .wayland else .x11

def canCapture (b : Backend) (window : Bool) (monitor : Option Nat) : Bool :=
  b == .x11 || (!window && monitor.isNone)

theorem portal_requires_desktop (w : Bool) (m : Option Nat) :
    canCapture .wayland w m = true ↔ w = false ∧ m = none := by
  have distinct : (Backend.wayland == Backend.x11) = false := rfl
  simp [canCapture, distinct]

def handle (uniqueName : String) : String :=
  let sender := (uniqueName.dropWhile (· == ':')).toString.replace "." "_"
  "/org/freedesktop/portal/desktop/request/" ++ sender ++ "/rustshot"

private def hex (b : UInt8) : Option UInt8 :=
  if 48 ≤ b && b ≤ 57 then some (b - 48)
  else if 65 ≤ b && b ≤ 70 then some (b - 55)
  else if 97 ≤ b && b ≤ 102 then some (b - 87)
  else none

/-- Invalid escapes retain the percent sign and resume at the next byte. -/
def decode : List UInt8 → List UInt8
  | x :: y :: z :: rest =>
    match x == 37, hex y, hex z with
    | true, some hi, some lo => (hi * 16 + lo) :: decode rest
    | _, _, _ => x :: decode (y :: z :: rest)
  | rest => rest

theorem decoded_length (bytes : List UInt8) : (decode bytes).length ≤ bytes.length := by
  induction bytes using decode.induct <;> rw [decode] <;> (try split) <;> simp_all <;> omega

inductive Failure where
  | nonlocal | invalidUtf8 | missingPath | cancelled | denied | unexpected (code : Nat)
  | wrongHandle | disconnected | timeout | unavailable | unsupported | other
  deriving BEq

def fileUri (uri : String) : Except Failure String := do
  unless uri.startsWith "file:///" do throw .nonlocal
  let bytes := (uri.drop 7).toString.toUTF8.data.toList
  match String.fromUTF8? ⟨(decode bytes).toArray⟩ with
  | some p => return p
  | none => throw .invalidUtf8

def response (code : Nat) (uri : Option String) : Except Failure String :=
  match code with
  | 0 => match uri with
    | some path => fileUri path
    | none => .error .missingPath
  | 1 => .error .cancelled
  | 2 => .error .denied
  | n => .error (.unexpected n)

/-- Names from the two D-Bus error domains, after stripping the domain prefix. -/
def callError : String → Failure
  | "NotAllowed" => .denied
  | "Cancelled" => .cancelled
  | "ServiceUnknown" | "NameHasNoOwner" => .unavailable
  | "UnknownMethod" | "UnknownInterface" | "UnknownObject" => .unsupported
  | _ => .other

structure Signal where
  sender : String
  path : String
  code : Nat
  uri : Option String

/-- Subscribe before sending the request. The listener accepts one matching signal. -/
def receive (expected : String) (slot : Option Signal) (s : Signal) : Option Signal :=
  if slot.isNone && s.sender == "org.freedesktop.portal.Desktop" && s.path == expected
  then some s else slot

theorem first_response_wins (path : String) (a b : Signal) :
    receive path (some a) b = some a := by simp [receive]

/-- Check the returned handle before reading the buffered answer. A queued
    answer wins even on the last poll. None requests another 200 ms poll. -/
def poll (expected actual : String) (slot : Option Signal) (elapsedMs : Nat)
    (connected : Bool) : Option (Except Failure String) :=
  if expected != actual then some (.error .wrongHandle)
  else match slot with
    | some s => some (response s.code s.uri)
    | none =>
      if elapsedMs ≥ 60000 then some (.error .timeout)
      else if !connected then some (.error .disconnected)
      else none

#guard backend (some "x11") (some "wayland-0") == .x11
#guard handle ":1.31" == "/org/freedesktop/portal/desktop/request/1_31/rustshot"
#guard (fileUri "file:///tmp/%C3%A9%20x%zz.png").toOption == some "/tmp/é x%zz.png"
#guard (fileUri "file://remote/shot.png").toOption == none
#guard (fileUri "file:///%FF").toOption == none
#guard (receive "p" none ⟨"untrusted", "p", 0, none⟩).isNone
#guard (poll "p" "p" none 59999 true).isNone
#guard (poll "p" "p" none 60000 true).isSome
#guard (poll "p" "p" (some ⟨"portal", "p", 0, some "file:///ok"⟩) 60000 true).bind
  Except.toOption == some "/ok"

end RustShot.Portal
