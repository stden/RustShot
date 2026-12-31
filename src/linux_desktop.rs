//! GTK startup and event servicing for the Linux tray on the winit main thread.

/// Initialize GTK before constructing the tray menu or icon.
pub fn initialize() -> Result<(), String> {
    gtk::init().map_err(|error| format!("Failed to initialize GTK for the system tray: {error}"))
}

/// Process queued GTK events without blocking winit or its hotkey handling.
pub fn service_events() {
    while gtk::events_pending() {
        gtk::main_iteration_do(false);
    }
}

#[cfg(test)]
pub(crate) fn test_event_loop() -> winit::event_loop::EventLoop<()> {
    use winit::platform::x11::EventLoopBuilderExtX11;

    initialize().unwrap();
    winit::event_loop::EventLoop::builder()
        .with_x11()
        .with_any_thread(true)
        .build()
        .unwrap()
}

#[test]
fn tray_startup_services_pending_gtk_callbacks_without_blocking() {
    use winit::platform::pump_events::{EventLoopExtPumpEvents, PumpStatus};

    if !crate::desktop_test::run_on_private_display() {
        return;
    }

    let mut event_loop = test_event_loop();
    let mut app = crate::RustShotApp::new(crate::settings::load_settings).unwrap();
    let completed = std::rc::Rc::new(std::cell::Cell::new(0));
    for _ in 0..2 {
        let count = completed.clone();
        gtk::glib::idle_add_local_once(move || count.set(count.get() + 1));
    }
    let status = event_loop.pump_app_events(Some(std::time::Duration::ZERO), &mut app);
    assert!(matches!(status, PumpStatus::Continue));
    assert!(app._tray.is_some());
    assert_eq!(completed.get(), 2);
}
