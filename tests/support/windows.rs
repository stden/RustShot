//! Native dialog tests run on a separate desktop in a time-bounded test process.
pub(crate) mod desktop;
pub use desktop::wait_for_exit;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::*;

pub fn run_in_child() -> bool {
    if crate::tests::child_mode().as_deref() == Some("--native-dialog") {
        return true;
    }
    crate::tests::run_startup_child("--native-dialog");
    false
}

pub fn on_hidden_desktop(action: impl FnOnce() + Send) {
    if !run_in_child() {
        return;
    }
    desktop::on_hidden_desktop(action);
}

thread_local! {
    static DISMISSED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

unsafe extern "system" fn close_test_dialog(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    if code == HCBT_ACTIVATE as i32 {
        let window = HWND(w.0 as *mut _);
        let mut class = [0; 32];
        let len = GetClassNameW(window, &mut class) as usize;
        if class[..len].iter().copied().eq("#32770".encode_utf16()) {
            DISMISSED.set(PostMessageW(Some(window), WM_CLOSE, WPARAM(0), LPARAM(0)).is_ok());
        }
    }
    CallNextHookEx(None, code, w, l)
}

/// Close the native dialog activated on this test thread only.
pub fn cancel_modal(action: impl FnOnce()) {
    DISMISSED.set(false);
    // SAFETY: The callback is static and scoped to the current thread.
    let hook =
        unsafe { SetWindowsHookExW(WH_CBT, Some(close_test_dialog), None, GetCurrentThreadId()) }
            .unwrap();
    action();
    unsafe { UnhookWindowsHookEx(hook) }.unwrap();
    assert!(DISMISSED.get(), "expected a native dialog");
}
