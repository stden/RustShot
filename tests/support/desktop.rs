//! Run UI tests on a desktop separate from the user's input desktop.
use windows::core::PCWSTR;
use windows::Win32::System::StationsAndDesktops::*;

#[path = "watchdog.rs"]
mod watchdog;
pub use watchdog::wait_for_exit;

/// Call inside a test process with a timeout. A desktop isolates windows
/// and messages only. The clipboard and filesystem are still shared.
pub fn on_hidden_desktop(action: impl FnOnce() + Send) {
    let name = crate::settings::wide(&format!("RustShotTest{}", std::process::id()));
    let rights = DESKTOP_CREATEWINDOW.0
        | DESKTOP_CREATEMENU.0
        | DESKTOP_READOBJECTS.0
        | DESKTOP_WRITEOBJECTS.0
        | DESKTOP_HOOKCONTROL.0
        | DESKTOP_ENUMERATE.0;
    // SAFETY: Create an isolated desktop without switching the input desktop.
    // The test thread exits before the handle is closed, including on panic.
    let desktop = unsafe {
        CreateDesktopW(
            PCWSTR(name.as_ptr()),
            None,
            None,
            DESKTOP_CONTROL_FLAGS::default(),
            rights,
            None,
        )
    }
    .unwrap();
    let handle = desktop.0 as usize;
    let result = std::thread::scope(|scope| {
        scope
            .spawn(move || {
                // SAFETY: This fresh thread has no hooks or windows. Never run
                // the action unless Windows confirmed the desktop assignment.
                unsafe { SetThreadDesktop(HDESK(handle as *mut _)) }.unwrap();
                action();
            })
            .join()
    });
    unsafe { CloseDesktop(desktop) }.unwrap();
    result.unwrap();
}
