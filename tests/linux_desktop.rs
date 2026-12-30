//! Linux desktop backends, isolated from the user's session.
#![cfg(target_os = "linux")]

mod support;

use rustshot::{hotkeys::HotkeyRegistrar, latency, selection, tray};

#[test]
fn wayland_rejects_recording_selection_before_enumerating_screens() {
    if !support::run_in_session("wayland") {
        return;
    }

    let error = selection::select_region_for_recording().unwrap_err();
    assert!(error.contains("Interactive region selection is not available on Wayland"));
}

#[test]
fn clipboard_round_trip_preserves_pixel_order_and_transparency() {
    if !support::run_on_private_display() {
        return;
    }

    let mut clipboard = arboard::Clipboard::new().unwrap();
    let pixels = vec![10, 20, 30, 255, 40, 50, 60, 128];
    let image = image::RgbaImage::from_raw(2, 1, pixels.clone()).unwrap();
    latency::copy_image_to_clipboard(&mut clipboard, image).unwrap();
    let error =
        latency::copy_image_to_clipboard(&mut clipboard, image::RgbaImage::new(0, 0)).unwrap_err();
    assert!(
        error.starts_with("Failed to copy to clipboard: "),
        "{error}"
    );
    let actual = clipboard.get_image().unwrap();
    assert_eq!((actual.width, actual.height), (2, 1));
    assert_eq!(actual.bytes.as_ref(), pixels);
}

#[test]
fn shortcut_is_exclusive_until_the_owner_releases_it() {
    if !support::run_on_private_display() {
        return;
    }

    let key = "Ctrl+Shift+S".parse().unwrap();
    let owner = global_hotkey::GlobalHotKeyManager::new().unwrap();
    let other = global_hotkey::GlobalHotKeyManager::new().unwrap();
    HotkeyRegistrar::register(&owner, key).unwrap();
    assert!(HotkeyRegistrar::register(&other, key).is_err());
    HotkeyRegistrar::unregister(&owner, key).unwrap();
    // X11 queues the release. A checked grab on the same connection ensures
    // the server has processed it before the other client claims the key.
    let replacement = "Ctrl+Shift+T".parse().unwrap();
    HotkeyRegistrar::register(&owner, replacement).unwrap();
    HotkeyRegistrar::register(&other, key).unwrap();
    HotkeyRegistrar::unregister(&other, key).unwrap();
    HotkeyRegistrar::unregister(&owner, replacement).unwrap();

    use global_hotkey::hotkey::{Code, HotKey};
    let unknown = HotKey::new(None, Code::Unidentified);
    assert!(HotkeyRegistrar::unregister(&owner, unknown).is_err());
}

#[test]
fn tray_initializes_on_a_private_session_bus_without_emitting_commands() {
    if !support::run_on_private_display() {
        return;
    }

    gtk::init().unwrap();
    let events = tray::menu_receiver();
    let icon = tray::create_tray().unwrap();
    assert!(!icon.id().as_ref().is_empty());
    assert!(events.is_empty());
}

#[test]
fn screenshot_area_clamps_to_private_display_and_rejects_empty_regions() {
    if !support::run_on_private_display() {
        return;
    }

    let screen = screenshots::Screen::from_point(1, 1).unwrap();
    let region = screen.capture_area(310, 230, 20, 20).unwrap();
    assert_eq!(region.dimensions(), (10, 10));
    assert!(region.pixels().all(|pixel| pixel.0[3] == 255));
    assert_eq!(
        screen.capture_area(0, 0, 0, 10).unwrap_err().to_string(),
        "Area size is invalid"
    );
    assert!(screen.capture_area(320, 240, 1, 1).is_err());
}

#[test]
fn screenshot_16_bit_x11_capture_produces_opaque_rgba() {
    if !support::run_on_private_display_with_depth(16) {
        return;
    }

    let screen = screenshots::Screen::from_point(1, 1).unwrap();
    let captured = screen.capture_area(5, 6, 11, 7).unwrap();
    assert_eq!(captured.dimensions(), (11, 7));
    assert!(captured.pixels().all(|pixel| pixel.0[3] == 255));
}

#[test]
fn screenshot_8_bit_x11_capture_produces_opaque_rgba() {
    if !support::run_on_private_display_with_depth(8) {
        return;
    }

    let screen = screenshots::Screen::from_point(1, 1).unwrap();
    let captured = screen.capture_area(2, 3, 5, 7).unwrap();
    assert_eq!(captured.dimensions(), (5, 7));
    assert!(captured.pixels().all(|pixel| pixel.0[3] == 255));
}
