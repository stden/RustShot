//! Exercise the real binary against CI's isolated X11 display.
#![cfg(target_os = "linux")]

use std::path::PathBuf;
use std::process::{Command, Output};

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new() -> Self {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("rustshot-cli-{}-{nonce}", std::process::id()));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_RustShot"));
        command
            .current_dir(&self.0)
            .env("HOME", &self.0)
            .env("XDG_CONFIG_HOME", self.0.join("config"))
            .env("XDG_DATA_HOME", self.0.join("data"))
            .env("XDG_CACHE_HOME", self.0.join("cache"))
            .env("XDG_SESSION_TYPE", "x11")
            .env_remove("WAYLAND_DISPLAY");
        command
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn assert_success(result: &Output) {
    assert!(
        result.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
}

#[test]
fn invalid_output_extension_exits_without_creating_a_file() {
    let directory = TestDirectory::new();
    let target = directory.0.join("invalid.gif");
    let result = directory
        .command()
        .arg("--output")
        .arg(&target)
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&result.stderr).contains("Unsupported output extension '.gif'"));
    assert!(!target.exists());
}

#[test]
fn isolated_x11_lists_displays_and_captures_requested_image_formats() {
    if std::env::var_os("RUSTSHOT_TEST_ISOLATED_CLIPBOARD").as_deref()
        != Some(std::ffi::OsStr::new("1"))
    {
        return;
    }
    assert!(
        std::env::var_os("DISPLAY").is_some(),
        "X11 display required"
    );
    let directory = TestDirectory::new();
    let list = directory.command().arg("--list").output().unwrap();
    assert_success(&list);
    assert!(String::from_utf8_lossy(&list.stdout).starts_with("Available screens:\n  "));
    for (extension, expected) in [
        ("png", image::ImageFormat::Png),
        ("jpg", image::ImageFormat::Jpeg),
        ("bmp", image::ImageFormat::Bmp),
    ] {
        let path = directory.0.join(format!("capture.{extension}"));
        let result = directory
            .command()
            .args(["--screen", "0", "--output"])
            .arg(&path)
            .output()
            .unwrap();
        assert_success(&result);
        assert!(String::from_utf8_lossy(&result.stdout).contains("Screenshot saved to:"));
        let reader = image::ImageReader::open(&path)
            .unwrap()
            .with_guessed_format()
            .unwrap();
        assert_eq!(reader.format(), Some(expected));
        let captured = reader.decode().unwrap();
        assert!(captured.width() > 0 && captured.height() > 0);
    }
    let invalid = directory
        .command()
        .args(["--screen", "99999", "--output"])
        .arg(directory.0.join("missing.png"))
        .output()
        .unwrap();
    assert_eq!(invalid.status.code(), Some(1));
    assert!(!directory.0.join("missing.png").exists());
}
