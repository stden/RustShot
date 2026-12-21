//! Pure validation/watchdog tests run everywhere; live recording runs on Windows.

use std::process::{Command, Stdio};
use std::time::Duration;

fn validate_probe(output: &str, expected: (u32, u32)) -> Result<(), String> {
    let fields: std::collections::BTreeMap<_, _> = output
        .lines()
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| (key, value.trim_matches('"')))
        .collect();
    let field = |name| {
        fields
            .get(name)
            .copied()
            .ok_or_else(|| format!("ffprobe did not report {name}"))
    };
    if field("streams.stream.0.codec_name")? != "h264" {
        return Err("Recording does not contain H.264 video".into());
    }
    if field("streams.stream.0.width")? != expected.0.to_string()
        || field("streams.stream.0.height")? != expected.1.to_string()
    {
        return Err(format!(
            "Unexpected video dimensions; expected {expected:?}"
        ));
    }
    if !field("format.format_name")?
        .split(',')
        .any(|name| name == "mp4")
    {
        return Err("Recording is not an MP4 container".into());
    }
    let duration: f64 = field("format.duration")?
        .parse()
        .map_err(|error| format!("Invalid video duration: {error}"))?;
    if !duration.is_finite() || duration <= 0.0 {
        return Err("Recording must have a finite, non-zero duration".into());
    }
    Ok(())
}

fn wait_for_child(
    child: &mut std::process::Child,
    timeout: Duration,
) -> Result<std::process::ExitStatus, String> {
    let started = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => {}
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("Cannot wait for recording test: {error}"));
            }
        }
        if started.elapsed() >= timeout {
            let _ = child.kill();
            child.wait().map_err(|error| error.to_string())?;
            return Err(format!(
                "Timed out after {timeout:?}; child killed and reaped"
            ));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

struct RecordingTestDirectory {
    path: std::path::PathBuf,
}

impl RecordingTestDirectory {
    fn new() -> Result<Self, String> {
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|error| error.to_string())?
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "rustshot-recording-{}-{timestamp}",
            std::process::id()
        ));
        std::fs::create_dir(&path).map_err(|error| error.to_string())?;
        Ok(Self { path })
    }
}

impl Drop for RecordingTestDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

const VALID_PROBE: &str = "streams.stream.0.codec_name=\"h264\"\nstreams.stream.0.width=64\nstreams.stream.0.height=48\nformat.format_name=\"mov,mp4,m4a,3gp,3g2,mj2\"\nformat.duration=\"0.800000\"\n";

#[test]
fn accepts_h264_mp4_with_expected_dimensions_and_duration() {
    validate_probe(VALID_PROBE, (64, 48)).unwrap();
}

#[test]
fn rejects_wrong_codec_dimensions_container_or_duration() {
    for invalid in [
        VALID_PROBE.replace("h264", "mpeg4"),
        VALID_PROBE.replace("width=64", "width=63"),
        VALID_PROBE.replace("height=48", "height=47"),
        VALID_PROBE.replace("mov,mp4,m4a,3gp,3g2,mj2", "matroska"),
        VALID_PROBE.replace("0.800000", "0.000000"),
        VALID_PROBE.replace("0.800000", "NaN"),
        VALID_PROBE.replace("0.800000", "N/A"),
        String::new(),
    ] {
        assert!(validate_probe(&invalid, (64, 48)).is_err(), "{invalid}");
    }
}

#[test]
fn watchdog_kills_and_reaps_a_stalled_child() {
    const CHILD: &str = "RUSTSHOT_WATCHDOG_TEST_CHILD";
    if std::env::var_os(CHILD).is_some() {
        std::thread::sleep(Duration::from_secs(10));
        return;
    }
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "watchdog_kills_and_reaps_a_stalled_child"])
        .env(CHILD, "1")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let started = std::time::Instant::now();
    let error = wait_for_child(&mut child, Duration::from_millis(40)).unwrap_err();
    assert!(error.contains("Timed out"), "{error}");
    assert!(child.try_wait().unwrap().is_some());
    assert!(started.elapsed() < Duration::from_secs(3));
}

#[test]
fn recording_test_directory_removes_partial_outputs_on_error() {
    let mut path = None;
    let result: Result<(), String> = (|| {
        let directory = RecordingTestDirectory::new()?;
        path = Some(directory.path.clone());
        std::fs::write(directory.path.join("unfinished.mp4"), b"partial")
            .map_err(|error| error.to_string())?;
        Err("encoder failure".into())
    })();
    assert!(result.is_err());
    assert!(!path.unwrap().exists());
}

/// Re-execute this test in a child so a blocked driver/encoder can be terminated.
#[cfg(windows)]
#[test]
fn windows_recording_lifecycle() {
    const CHILD_DIRECTORY: &str = "RUSTSHOT_RECORDING_TEST_DIRECTORY";
    if let Some(directory) = std::env::var_os(CHILD_DIRECTORY) {
        record_and_validate(std::path::Path::new(&directory)).unwrap();
        return;
    }
    let directory = RecordingTestDirectory::new().unwrap();
    let path = directory.path.clone();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "windows_recording_lifecycle", "--nocapture"])
        .env(CHILD_DIRECTORY, &directory.path)
        .spawn()
        .expect("recording test child must start");
    let result = wait_for_child(&mut child, Duration::from_secs(30));
    drop(directory);
    assert!(
        !path.exists(),
        "recording outputs/handles were not released"
    );
    assert!(result
        .expect("recording test must finish within 30 seconds")
        .success());
}

#[cfg(windows)]
fn record_and_validate(directory: &std::path::Path) -> Result<(), String> {
    use rustshot::{record::RecordingSession, selection::Region};
    // The application makes the same call before capture/window creation.
    unsafe {
        let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
            windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        );
    }
    let screen = screenshots::Screen::all()
        .map_err(|error| error.to_string())?
        .into_iter()
        .find(|screen| screen.display_info.is_primary)
        .ok_or("Recording test requires an available primary Windows desktop")?;
    if screen.display_info.width < 64 || screen.display_info.height < 48 {
        return Err("Recording test requires a desktop of at least 64x48 pixels".into());
    }
    for (width, height) in [(64, 48), (63, 47)] {
        let region = Region {
            physical_x: 0,
            physical_y: 0,
            physical_width: width,
            physical_height: height,
        };
        let session = RecordingSession::start_in_dir(
            screen.display_info.x,
            screen.display_info.y,
            region,
            10,
            directory.to_path_buf(),
        )?;
        std::thread::sleep(Duration::from_millis(800));
        let saved = session.stop()?;
        let bytes = std::fs::read(&saved).map_err(|error| error.to_string())?;
        if bytes.len() < 32 || &bytes[4..8] != b"ftyp" {
            return Err("Recording output is empty or lacks the MP4 ftyp box".into());
        }
        let probe = Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_entries",
                "stream=codec_name,width,height:format=format_name,duration",
                "-of",
                "flat",
            ])
            .arg(&saved)
            .output()
            .map_err(|error| format!("ffprobe is required for recording verification: {error}"))?;
        if !probe.status.success() {
            return Err(format!(
                "ffprobe failed: {}",
                String::from_utf8_lossy(&probe.stderr)
            ));
        }
        validate_probe(
            &String::from_utf8_lossy(&probe.stdout),
            (
                rustshot::record::encoded_dimension(width),
                rustshot::record::encoded_dimension(height),
            ),
        )?;
        std::fs::remove_file(saved).map_err(|error| error.to_string())?;
    }
    // An asynchronous initialization error must also join the recording worker.
    let failed = RecordingSession::start_in_dir(
        screen.display_info.x,
        screen.display_info.y,
        Region {
            physical_x: 0,
            physical_y: 0,
            physical_width: 0,
            physical_height: 48,
        },
        10,
        directory.to_path_buf(),
    )?;
    let failed_path = failed.output_path().clone();
    if failed.stop().is_ok() || failed_path.exists() {
        return Err("Failed recording did not cleanly stop without an output file".into());
    }
    Ok(())
}
