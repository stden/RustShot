//! Check the executable's exit status, output and files in isolated sessions.
#![cfg(target_os = "linux")]

mod support;

use std::process::{Command, Output};

fn headless_command(home: &std::path::Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_RustShot"));
    command
        .current_dir(home)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home)
        .env("XDG_SESSION_TYPE", "wayland")
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            "unix:path=/proc/self/missing-bus",
        )
        .env("GDK_BACKEND", "x11")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("WAYLAND_SOCKET")
        .env_remove("DISPLAY");
    command
}

fn assert_error(output: Output, expected: &str) {
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(expected),
        "{output:?}"
    );
}

#[test]
fn wayland_rejects_unsupported_modes_before_contacting_the_portal() {
    let home = tempfile::tempdir().unwrap();
    for (args, reason) in [
        (
            &["--list"][..],
            "Screen listing is not available on Wayland",
        ),
        (&["--screen", "1"], "Capturing one screen (--screen 1)"),
        (&["--window"], rustshot::portal::WINDOW_CAPTURE_UNSUPPORTED),
        (&["--cli"], "Cannot reach the desktop session bus"),
    ] {
        let output = headless_command(home.path())
            .args(args)
            .args(["--output", "shot.png"])
            .output()
            .unwrap();
        assert_error(output, reason);
        assert!(!home.path().join("shot.png").exists());
    }
}

#[test]
fn unsupported_child_modes_report_errors_without_writing_image_data() {
    let home = tempfile::tempdir().unwrap();
    for (mode, reason) in [
        (
            "--select",
            "Interactive region selection is not available on Wayland",
        ),
        ("--select-record", "Recording is only supported on Windows"),
    ] {
        let output = headless_command(home.path())
            .env("RUSTSHOT_SELECTION_OUTPUT", "1")
            .arg(mode)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(reason),
            "{output:?}"
        );
    }
}

#[test]
fn x11_enumeration_errors_reach_stderr_even_when_the_log_is_unwritable() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("RustShot"), b"occupied").unwrap();
    let output = headless_command(home.path())
        .env("XDG_SESSION_TYPE", "x11")
        .arg("--list")
        .output()
        .unwrap();
    assert_error(output, "Failed to get screens:");
}

#[test]
fn tray_startup_without_a_display_reports_the_gtk_failure() {
    let home = tempfile::tempdir().unwrap();
    let output = headless_command(home.path()).output().unwrap();
    assert_error(output, "Failed to initialize GTK for the system tray");
}

#[test]
fn invalid_saved_shortcuts_stop_tray_startup() {
    if !support::run_on_private_display() {
        return;
    }
    let path = rustshot::settings::settings_path();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, r#"{"window_hotkey":"PrintScreen"}"#).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_RustShot"))
        .output()
        .unwrap();
    assert_error(output, "Screenshot and Active window use the same shortcut");
}

#[test]
fn listed_screen_can_be_captured_in_the_requested_format() {
    if !support::run_on_private_display() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_RustShot"));
    let list = command.arg("--list").output().unwrap();
    assert!(list.status.success(), "{list:?}");
    assert_eq!(list.stdout, b"Available screens:\n  Screen 0: 320x240\n");

    let output = Command::new(env!("CARGO_BIN_EXE_RustShot"))
        .current_dir(dir.path())
        .args(["--screen", "0", "-fbmp", "-o", "shots/capture.png"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"Screenshot saved to: shots/capture.png\n");
    let data = std::fs::read(dir.path().join("shots/capture.png")).unwrap();
    assert_eq!(image::guess_format(&data).unwrap(), image::ImageFormat::Bmp);
    let image = image::load_from_memory(&data).unwrap();
    assert_eq!((image.width(), image.height()), (320, 240));
}

#[test]
fn invalid_output_extension_exits_without_creating_a_file() {
    let home = tempfile::tempdir().unwrap();
    let target = home.path().join("invalid.gif");
    let result = headless_command(home.path())
        .arg("--output")
        .arg(&target)
        .output()
        .unwrap();
    assert_error(result, "Unsupported output extension '.gif'");
    assert!(!target.exists());
}

#[test]
fn listed_screen_supports_inferred_formats_and_rejects_an_invalid_index() {
    if !support::run_on_private_display() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    for (extension, expected) in [
        ("png", image::ImageFormat::Png),
        ("jpg", image::ImageFormat::Jpeg),
        ("bmp", image::ImageFormat::Bmp),
    ] {
        let path = dir.path().join(format!("capture.{extension}"));
        let output = Command::new(env!("CARGO_BIN_EXE_RustShot"))
            .args(["--screen", "0", "--output"])
            .arg(&path)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let data = std::fs::read(path).unwrap();
        assert_eq!(image::guess_format(&data).unwrap(), expected);
        let captured = image::load_from_memory(&data).unwrap();
        assert_eq!((captured.width(), captured.height()), (320, 240));
    }
    let path = dir.path().join("missing.png");
    let output = Command::new(env!("CARGO_BIN_EXE_RustShot"))
        .args(["--screen", "99999", "--output"])
        .arg(&path)
        .output()
        .unwrap();
    assert_error(output, "Screen index 99999 is out of range");
    assert!(!path.exists());
}
