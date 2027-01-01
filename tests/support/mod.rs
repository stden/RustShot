//! Re-run the calling test on a private session bus and (for X11) a fresh
//! display. Never change the environment shared by other tests.
use std::{env, os::unix::fs::PermissionsExt, process::Command};

pub fn run_on_private_display() -> bool {
    run_in_session("x11")
}

pub fn run_on_private_display_with_depth(depth: u8) -> bool {
    run_child("x11", depth)
}

pub fn run_in_session(session: &str) -> bool {
    if session == "x11" {
        run_on_private_display_with_depth(24)
    } else {
        run_child(session, 0)
    }
}

fn run_child(session: &str, depth: u8) -> bool {
    const CHILD: &str = "RUSTSHOT_DESKTOP_TEST";
    let thread = std::thread::current();
    let test = thread.name().unwrap();
    if env::var(CHILD).as_deref() == Ok(test) {
        return true;
    }

    let path = env::var_os("PATH").unwrap_or_default();
    let display_tools = if session == "x11" {
        &["xvfb-run", "Xvfb", "xauth"][..]
    } else {
        &[]
    };
    let session_tools = if session == "tty" {
        &["timeout"][..]
    } else {
        &["dbus-run-session", "dbus-daemon", "timeout"]
    };
    for tool in session_tools.iter().chain(display_tools) {
        if !env::split_paths(&path).any(|dir| dir.join(tool).is_file()) {
            eprintln!("Skipping {test} because {tool} is unavailable");
            return false;
        }
    }

    let home = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let mut command = if session == "tty" {
        let mut command = Command::new("timeout");
        command.env(
            "DBUS_SESSION_BUS_ADDRESS",
            "unix:path=/proc/self/missing-bus",
        );
        command
    } else {
        let mut command = Command::new("dbus-run-session");
        command.arg("--");
        if session == "x11" {
            command
                .args(["xvfb-run", "-a", "-s"])
                .arg(format!("-screen 0 320x240x{depth} -noreset"));
        }
        command.arg("timeout");
        command
    };
    let output = command
        .args(["-k", "2", "20"])
        .arg(env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env(CHILD, test)
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path().join("config"))
        .env("XDG_CACHE_HOME", home.path().join("cache"))
        .env("XDG_DATA_HOME", home.path().join("data"))
        .env("XDG_RUNTIME_DIR", home.path())
        .env("XDG_SESSION_TYPE", session)
        .env("GDK_BACKEND", "x11")
        .env("NO_AT_BRIDGE", "1")
        .env_remove("RUSTSHOT_SELECTION_OUTPUT")
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("WAYLAND_SOCKET")
        .output()
        .unwrap();
    assert!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "{test} failed on private display: {output:?}"
    );
    false
}
