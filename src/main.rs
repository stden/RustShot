//! RustShot — screenshot and screen recording utility.
//!
//! # Application modes
//!
//! The binary runs in one of three modes depending on command-line flags:
//!
//! | Mode | Trigger | Description |
//! |------|---------|-------------|
//! | **Tray** | no flags | System tray icon with hotkeys (PrintScreen, Ctrl+Shift+R). |
//! | **CLI** | `--cli`, `--list`, `--output`, `--screen`, or `--format` | Single capture, then exit. |
//! | **Selection** | `--select` / `--select-record` (internal) | Child process spawned by tray mode for the overlay UI. |
//!
//! # Architecture overview
//!
//! ```text
//! main.rs          ──  CLI parsing, startup routing, tray event loop
//!   ├─ cli.rs      ──  pure CLI helpers and app-mode decision policy
//!   ├─ capture.rs  ──  screenshot capture & file saving
//!   ├─ selection.rs ── interactive region selection overlay (winit + softbuffer)
//!   ├─ tray.rs     ──  tray icon & context menu construction
//!   └─ record.rs   ──  screen recording via Windows Media Foundation
//! ```
//!
//! On Windows the binary is built as a GUI subsystem app (no console window).
//! The `--select` child process performs the overlay selection. On Linux it
//! sends the cropped image to the tray, which retains clipboard ownership.

#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]

// The library owns the shared modules, so their unit tests compile and run once.
use rustshot::{capture, cli, hotkeys, record, selection, settings, tray};

mod child_process;
mod clipboard;
// A separate `cfg(test)` marks this harness as test code for cargo-mutants.
#[cfg(test)]
#[cfg(target_os = "linux")]
#[path = "../tests/support/mod.rs"]
mod desktop_test;
#[cfg(any(windows, test))]
mod folder;
#[cfg(target_os = "linux")]
mod linux_desktop;
#[cfg(any(target_os = "linux", test))]
mod selection_clipboard;
#[cfg(windows)]
mod settings_dialog;
#[cfg(test)]
#[cfg(windows)]
#[path = "../tests/support/windows.rs"]
mod windows_test;

/// Windows registry subkey for auto-start entries.
#[cfg(windows)]
const AUTORUN_SUBKEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";

// Keep unit tests away from the real startup key, including calls through sync_autorun.
#[cfg(windows)]
static AUTORUN_KEY: std::sync::LazyLock<String> =
    std::sync::LazyLock::new(|| autorun_key(cfg!(test).then(std::process::id)));

#[cfg(windows)]
fn autorun_key(test_pid: Option<u32>) -> String {
    match test_pid {
        Some(pid) => format!("Software\\RustShotTestAutorun_{pid}"),
        None => AUTORUN_SUBKEY.to_owned(),
    }
}

/// Registry value name used by RustShot.
#[cfg(windows)]
const AUTORUN_VALUE: &str = "RustShot";

/// Wrap an exe path in quotes for the Windows Run registry value.
#[cfg(windows)]
fn quoted_autorun_command(path: &std::path::Path) -> String {
    format!("\"{}\"", path.to_string_lossy())
}

/// Register RustShot in Windows startup (HKCU\...\Run) using the native Registry API.
/// Uses RegSetKeyValueW which creates the key and sets the value in one call.
#[cfg(windows)]
#[cfg_attr(coverage_nightly, coverage(off))]
fn setup_autorun() {
    setup_autorun_in_key(&AUTORUN_KEY, AUTORUN_VALUE, std::env::current_exe());
}

#[cfg(windows)]
fn setup_autorun_in_key(
    subkey_str: &str,
    value_str: &str,
    exe_result: std::io::Result<std::path::PathBuf>,
) {
    use windows::core::PCWSTR;
    use windows::Win32::System::Registry::*;

    let exe_path = match exe_result {
        Ok(path) => quoted_autorun_command(&path),
        Err(_) => return,
    };

    let subkey = settings::wide(subkey_str);
    let value_name = settings::wide(value_str);
    let exe_wide = settings::wide(&exe_path);

    // SAFETY: RegSetKeyValueW is a stable Win32 API. The `subkey`, `value_name`,
    // and `exe_wide` buffers are null-terminated UTF-16 vectors that remain valid
    // for the duration of the call. `byte_len` is computed from the Vec length.
    unsafe {
        let byte_len = (exe_wide.len() * 2) as u32;
        let _ = RegSetKeyValueW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            PCWSTR(value_name.as_ptr()),
            REG_SZ.0,
            Some(exe_wide.as_ptr() as *const core::ffi::c_void),
            byte_len,
        );
    }
}

#[cfg(windows)]
#[cfg_attr(coverage_nightly, coverage(off))]
fn remove_autorun() {
    remove_autorun_in_key(&AUTORUN_KEY, AUTORUN_VALUE);
}

#[cfg(windows)]
fn remove_autorun_in_key(subkey_str: &str, value_str: &str) {
    use windows::core::PCWSTR;
    use windows::Win32::System::Registry::{RegDeleteKeyValueW, HKEY_CURRENT_USER};

    let subkey = settings::wide(subkey_str);
    let value_name = settings::wide(value_str);

    // SAFETY: RegDeleteKeyValueW is a stable Win32 API. The `subkey` and
    // `value_name` buffers are null-terminated UTF-16 vectors that outlive the call.
    unsafe {
        let _ = RegDeleteKeyValueW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            PCWSTR(value_name.as_ptr()),
        );
    }
}

use arboard::Clipboard;
use clap::{Parser, ValueEnum};
#[cfg(test)]
use global_hotkey::hotkey::HotKey;
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use log::{debug, error, info};
use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use winit::application::ApplicationHandler;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::window::WindowId;

#[derive(Parser, Debug)]
#[command(name = "rustshot")]
#[command(author = "RustShot Contributors")]
#[command(version = "0.1.0")]
#[command(about = "A screenshot and screen recording utility written in Rust", long_about = None)]
struct Args {
    /// Run in CLI mode (single capture, no tray)
    #[arg(long)]
    cli: bool,

    /// Interactive selection mode (internal use)
    #[arg(long, hide = true)]
    select: bool,

    /// Capture the active window
    #[arg(short, long)]
    window: bool,

    /// Start recording mode (internal use)
    #[arg(long, hide = true)]
    select_record: bool,

    /// Output file path (CLI mode only)
    #[arg(short, long)]
    output: Option<PathBuf>,

    /// Image format to save
    #[arg(short, long, value_enum, default_value_t = CliFormat::Png)]
    format: CliFormat,

    /// Screen index to capture (0-based, default: primary screen)
    #[arg(short, long)]
    screen: Option<usize>,

    /// List available screens
    #[arg(short, long)]
    list: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, ValueEnum)]
enum CliFormat {
    Png,
    Jpg,
    Bmp,
}

impl From<CliFormat> for capture::Format {
    fn from(f: CliFormat) -> Self {
        match f {
            CliFormat::Png => capture::Format::Png,
            CliFormat::Jpg => capture::Format::Jpg,
            CliFormat::Bmp => capture::Format::Bmp,
        }
    }
}

/// Main application state for the tray/event-loop mode.
///
/// Owns the tray icon, global hotkey registrations, and handles to any
/// spawned child processes (selection overlay, recording session).
struct RustShotApp<M = GlobalHotKeyManager> {
    _tray: Option<tray_icon::TrayIcon>,
    hotkey_manager: M,
    hotkeys: hotkeys::HotkeyController,
    next_settings_check: std::time::Instant,
    settings_file: PathBuf,
    settings_stamp: Option<FileStamp>,
    children: child_process::ChildProcesses,
    save_worker: SaveWorker,
    #[cfg(target_os = "linux")]
    selection_images: std::sync::mpsc::Receiver<selection_clipboard::ImageResult>,
    #[cfg(target_os = "linux")]
    selection_image_sender: std::sync::mpsc::Sender<selection_clipboard::ImageResult>,
    clipboard: Option<Clipboard>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    modified: Option<std::time::SystemTime>,
    len: u64,
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let meta = std::fs::metadata(path).ok()?;
    Some(FileStamp {
        modified: meta.modified().ok(),
        len: meta.len(),
    })
}

type SaveJob = Box<dyn FnOnce() + Send>;
const SAVE_WORKER_QUEUE_CAPACITY: usize = 8;

/// Bounded persistent worker for background disk screenshot encoding, preventing
/// unbounded concurrent thread/image accumulation on repeated Alt+PrintScreen presses.
#[derive(Default)]
struct SaveWorker {
    sender: Option<std::sync::mpsc::SyncSender<SaveJob>>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl SaveWorker {
    fn spawn(rx: std::sync::mpsc::Receiver<SaveJob>) -> io::Result<std::thread::JoinHandle<()>> {
        std::thread::Builder::new()
            .name("window-save".into())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    job();
                }
            })
    }

    fn enqueue(&mut self, job: impl FnOnce() + Send + 'static) -> bool {
        self.enqueue_with(job, Self::spawn)
    }

    fn enqueue_with(
        &mut self,
        job: impl FnOnce() + Send + 'static,
        spawn: impl FnOnce(
            std::sync::mpsc::Receiver<SaveJob>,
        ) -> io::Result<std::thread::JoinHandle<()>>,
    ) -> bool {
        if self.sender.is_none() {
            let (tx, rx) = std::sync::mpsc::sync_channel(SAVE_WORKER_QUEUE_CAPACITY);
            match spawn(rx) {
                Ok(join) => {
                    self.sender = Some(tx);
                    self.join = Some(join);
                }
                Err(e) => {
                    error!("Failed to start window save worker: {e}");
                    return false;
                }
            }
        }
        let sender = self.sender.as_ref().expect("worker sender initialized");
        match sender.try_send(Box::new(job)) {
            Ok(()) => true,
            Err(std::sync::mpsc::TrySendError::Full(_)) => {
                error!("Window save queue is full; dropping excess save task");
                false
            }
            Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                error!("Window save worker disconnected unexpectedly");
                false
            }
        }
    }

    fn shutdown(&mut self) {
        drop(self.sender.take());
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for SaveWorker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
fn register_hotkey_with<F, E>(register: F, hotkey: HotKey, description: &str) -> Result<u32, String>
where
    F: FnOnce(HotKey) -> Result<(), E>,
    E: std::fmt::Display,
{
    let hotkey_id = hotkey.id();
    register(hotkey).map_err(|e| format!("Failed to register {description} hotkey: {e}"))?;
    Ok(hotkey_id)
}

fn report_hotkey_error(message: &str) {
    error!("{message}");
    #[cfg(windows)]
    {
        use windows::core::PCWSTR;
        use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONWARNING};
        let message = settings::wide(message);
        let title = settings::wide("RustShot shortcuts");
        // SAFETY: The UTF-16 buffers remain alive until the modal call returns.
        unsafe {
            MessageBoxW(
                None,
                PCWSTR(message.as_ptr()),
                PCWSTR(title.as_ptr()),
                MB_ICONWARNING, // The default button is OK.
            );
        }
    }
    #[cfg(not(windows))]
    eprintln!("RustShot shortcuts: {message}");
}

#[cfg_attr(coverage_nightly, coverage(off))]
impl RustShotApp {
    fn new(load: impl FnOnce() -> settings::Settings) -> Result<Self, String> {
        Self::with_hotkeys(GlobalHotKeyManager::new(), settings::settings_path(), load)
    }
}

impl<M: hotkeys::HotkeyRegistrar> RustShotApp<M> {
    fn with_hotkeys(
        manager: Result<M, global_hotkey::Error>,
        settings_file: PathBuf,
        load: impl FnOnce() -> settings::Settings,
    ) -> Result<Self, String> {
        let manager = manager.map_err(|e| format!("Failed to create hotkey manager: {e}"))?;
        // A concurrent edit after this stamp must be visible to the next poll.
        let settings_stamp = file_stamp(&settings_file);
        let hotkeys = hotkeys::HotkeyController::new(load().hotkeys, &manager)?;

        info!("Hotkeys registered");

        #[cfg(target_os = "linux")]
        let (selection_image_sender, selection_images) = std::sync::mpsc::channel();

        Ok(Self {
            _tray: None,
            hotkey_manager: manager,
            hotkeys,
            next_settings_check: std::time::Instant::now() + std::time::Duration::from_millis(500),
            settings_file,
            settings_stamp,
            children: child_process::ChildProcesses::default(),
            save_worker: SaveWorker::default(),
            #[cfg(target_os = "linux")]
            selection_images,
            #[cfg(target_os = "linux")]
            selection_image_sender,
            clipboard: None,
        })
    }

    fn refresh_hotkeys(&mut self) {
        if let Some(message) = self.poll_hotkeys(
            std::time::Instant::now(),
            file_stamp,
            settings::load_settings_from,
            settings::save_settings_to,
        ) {
            report_hotkey_error(&message);
        }
    }

    fn poll_hotkeys(
        &mut self,
        now: std::time::Instant,
        stamp: impl Fn(&Path) -> Option<FileStamp>,
        load: impl FnOnce(&Path) -> settings::Settings,
        save: impl FnOnce(&Path, &settings::Settings) -> Result<(), String>,
    ) -> Option<String> {
        if now < self.next_settings_check {
            return None;
        }
        self.next_settings_check = now + std::time::Duration::from_millis(500);
        let current_stamp = stamp(&self.settings_file);
        if current_stamp == self.settings_stamp {
            return None;
        }
        self.settings_stamp = current_stamp;
        let mut saved = load(&self.settings_file);
        match self
            .hotkeys
            .update(saved.hotkeys.clone(), &self.hotkey_manager)
        {
            Ok(true) => info!("Saved shortcuts applied"),
            Ok(false) => {}
            Err(error) => {
                saved.hotkeys = self.hotkeys.bindings().clone();
                let message = match save(&self.settings_file, &saved) {
                    Ok(()) => {
                        self.hotkeys.acknowledge_restored_bindings();
                        self.settings_stamp = stamp(&self.settings_file);
                        format!("{error}\n\nThe previous shortcuts were restored in Settings.")
                    }
                    Err(save_error) => format!("{error}\n\nCould not restore Settings: {save_error}. Edit the shortcuts in Settings and save again."),
                };
                return Some(message);
            }
        }
        None
    }

    /// Return false on Exit so no commands queued after it can run.
    fn dispatch_command(
        &mut self,
        command: tray::MenuCommand,
        command_for: impl FnOnce(PathBuf) -> Command,
        load: impl FnOnce() -> settings::Settings,
        capture_window: impl FnOnce() -> Result<image::RgbaImage, String>,
    ) -> bool {
        match command {
            tray::MenuCommand::Capture => self.handle_capture(command_for),
            tray::MenuCommand::CaptureWindow => self.handle_window_capture(load(), capture_window),
            tray::MenuCommand::OpenFolder => open_screenshots_folder_at_with_handlers(
                &load().screenshots_dir,
                |dir| std::fs::create_dir_all(dir).map_err(|e| e.to_string()),
                open_screenshot_directory,
            ),
            tray::MenuCommand::ToggleRecording => self.handle_recording_toggle(command_for),
            tray::MenuCommand::Settings => {
                #[cfg(windows)]
                settings_dialog::show_settings_dialog();
                #[cfg(not(windows))]
                settings::open_settings_dialog();
            }
            tray::MenuCommand::Exit => return false,
        }
        true
    }

    fn handle_window_capture(
        &mut self,
        settings: settings::Settings,
        capture_window: impl FnOnce() -> Result<image::RgbaImage, String>,
    ) {
        handle_window_capture_with(
            &mut self.save_worker,
            settings,
            capture_window,
            |image| clipboard::copy_image(&mut self.clipboard, image),
            |image, format, dir| capture::save_captured_image_in_dir(image, None, format, dir),
        );
    }

    fn handle_capture(&mut self, command_for: impl FnOnce(PathBuf) -> Command) {
        #[cfg(target_os = "linux")]
        let sender = self.selection_image_sender.clone();
        spawn_selection_if_idle_with(
            &mut self.children.selection,
            |child| child.try_wait(),
            std::env::current_exe,
            |exe| {
                let mut command = command_for(exe);
                command.arg("--select");
                #[cfg(target_os = "linux")]
                command
                    .env(selection_clipboard::OUTPUT_ENV, "1")
                    .stdout(std::process::Stdio::piped());

                let child = command.spawn().ok()?;
                #[cfg(target_os = "linux")]
                {
                    let mut child = child;
                    let Some(output) = child.stdout.take() else {
                        let _ = child.kill();
                        let _ = child.wait();
                        error!("Selection child has no image pipe");
                        return None;
                    };
                    if let Err(e) = std::thread::Builder::new()
                        .name("selection-image".into())
                        .spawn(move || {
                            let _ = sender.send(selection_clipboard::read_image(output));
                        })
                    {
                        let _ = child.kill();
                        let _ = child.wait();
                        error!("Failed to receive selected image: {e}");
                        return None;
                    }
                    Some(child)
                }
                #[cfg(not(target_os = "linux"))]
                {
                    Some(child)
                }
            },
        );
    }

    #[cfg(target_os = "linux")]
    fn receive_selection_result(&mut self) {
        while let Ok(result) = self.selection_images.try_recv() {
            match result {
                Ok(Some(image)) => {
                    if let Err(e) = clipboard::copy_image(&mut self.clipboard, &image) {
                        error!("{e}");
                    } else {
                        info!("Screenshot copied to clipboard!");
                    }
                }
                Ok(None) => {}
                Err(e) => error!("{e}"),
            }
        }
    }

    fn handle_recording_toggle(&mut self, command_for: impl FnOnce(PathBuf) -> Command) {
        let _ = toggle_recording_child_with(
            &mut self.children.recording,
            |child| child.try_wait(),
            |running| {
                let mut stopper = child_process::ChildProcesses::default();
                stopper.recording = Some(running);
                stopper.stop_recording()
            },
            std::env::current_exe,
            |exe| {
                command_for(exe)
                    .arg("--select-record")
                    .stdin(std::process::Stdio::piped())
                    .spawn()
            },
        );
    }
}

fn capture_and_copy_window<CaptureImg, CopyImg>(
    capture_image: CaptureImg,
    copy_image: CopyImg,
) -> Option<image::RgbaImage>
where
    CaptureImg: FnOnce() -> Result<image::RgbaImage, String>,
    CopyImg: FnOnce(&image::RgbaImage) -> Result<(), String>,
{
    match capture_image() {
        Ok(rgba_image) => {
            // Capture and copy on the hotkey thread, before foreground focus or
            // slow disk encoding can change what Alt+PrintScreen delivers.
            match copy_image(&rgba_image) {
                Ok(()) => info!("Active window copied to clipboard!"),
                Err(e) => error!("Window clipboard error: {e}"),
            }
            Some(rgba_image)
        }
        Err(e) => {
            error!("Window capture error: {}", e);
            None
        }
    }
}

/// The return value indicates admission to the save queue. Copying is independent.
fn handle_window_capture_with<CaptureImg, CopyImg, SaveImg>(
    worker: &mut SaveWorker,
    settings: settings::Settings,
    capture_image: CaptureImg,
    copy_image: CopyImg,
    save_image: SaveImg,
) -> bool
where
    CaptureImg: FnOnce() -> Result<image::RgbaImage, String>,
    CopyImg: FnOnce(&image::RgbaImage) -> Result<(), String>,
    SaveImg: FnOnce(&image::RgbaImage, capture::Format, &Path) -> Result<PathBuf, String>
        + Send
        + 'static,
{
    let format = settings_capture_format(&settings);
    let screenshots_dir = settings.screenshots_dir;
    let Some(rgba_image) = capture_and_copy_window(capture_image, copy_image) else {
        return false;
    };
    worker.enqueue(
        move || match save_image(&rgba_image, format, &screenshots_dir) {
            Ok(path) => info!("Window screenshot saved to: {}", path.display()),
            Err(e) => error!("Window capture error: {}", e),
        },
    )
}

fn spawn_selection_if_idle_with<Child, Status, GetExe, SpawnChild>(
    selection_slot: &mut Option<Child>,
    try_wait: impl FnOnce(&mut Child) -> io::Result<Option<Status>>,
    get_exe: GetExe,
    spawn_child: SpawnChild,
) where
    GetExe: FnOnce() -> io::Result<PathBuf>,
    SpawnChild: FnOnce(PathBuf) -> Option<Child>,
{
    match owned_child_is_running_with(selection_slot, try_wait) {
        Ok(true) => return,
        Ok(false) => {}
        Err(e) => {
            error!("Failed to check selection child process: {e}");
            return;
        }
    }

    let exe = match get_exe() {
        Ok(p) => p,
        Err(e) => {
            error!("Failed to get current exe: {e}");
            return;
        }
    };

    if let Some(child) = spawn_child(exe) {
        *selection_slot = Some(child);
    }
}

fn toggle_recording_child_with<Child, Status, StopChild, GetExe, SpawnChild>(
    recording_slot: &mut Option<Child>,
    try_wait: impl FnOnce(&mut Child) -> io::Result<Option<Status>>,
    stop_child: StopChild,
    get_exe: GetExe,
    spawn_child: SpawnChild,
) -> Option<std::thread::JoinHandle<()>>
where
    Child: Send + 'static,
    StopChild: FnOnce(Child) -> Result<(), String> + Send + 'static,
    GetExe: FnOnce() -> io::Result<PathBuf>,
    SpawnChild: FnOnce(PathBuf) -> io::Result<Child>,
{
    match owned_child_is_running_with(recording_slot, try_wait) {
        Ok(true) => {
            return recording_slot.take().map(|running| {
                std::thread::spawn(move || {
                    if let Err(e) = stop_child(running) {
                        error!("Failed to stop recording: {e}");
                    }
                })
            });
        }
        Ok(false) => {}
        Err(e) => {
            error!("Failed to check recording child process: {e}");
            return None;
        }
    }

    let exe = match get_exe() {
        Ok(p) => p,
        Err(e) => {
            error!("Failed to get current exe: {e}");
            return None;
        }
    };
    if let Ok(child) = spawn_child(exe) {
        *recording_slot = Some(child);
    }
    None
}

fn owned_child_is_running_with<Child, Status>(
    child: &mut Option<Child>,
    try_wait: impl FnOnce(&mut Child) -> io::Result<Option<Status>>,
) -> Result<bool, String> {
    let Some(child) = child.as_mut() else {
        return Ok(false);
    };
    let status = try_wait(child).map_err(|e| e.to_string())?;
    Ok(child_process_is_running::<Status, io::Error>(Ok(status)))
}

fn child_process_is_running<T, E>(try_wait_result: Result<Option<T>, E>) -> bool {
    cli::child_process_is_running(try_wait_result)
}

fn settings_capture_format(settings: &settings::Settings) -> capture::Format {
    cli::settings_capture_format(&settings.default_format)
}

/// Detect whether the raw CLI arguments contain an explicit format flag.
///
/// Algorithm:
/// 1. Skip `argv[0]`.
/// 2. Track whether the previous token was an option that consumes the next
///    token as its value.
/// 3. Recognize explicit format forms:
///    `--format`, `-f`, `--format=value`, and attached short forms such as
///    `-fpng`.
/// 4. Ignore hyphen-prefixed values that belong to `--output/-o` or
///    `--screen/-s`.
///
/// Possible improvements:
/// - Replace the manual scan with a dedicated clap signal if the library later
///   exposes "was this argument explicitly present?" directly.
/// - Model options as tokens instead of raw strings if more attached-value
///   short flags are introduced.
fn cli_format_flag_present_in<I, S>(args: I) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    cli::cli_format_flag_present_in(args)
}

/// Resolve the capture format for CLI mode using the project's precedence rules.
///
/// Algorithm:
/// 1. If the user passed an explicit format flag, use it.
/// 2. Otherwise, inspect the output filename extension and use it when it maps
///    to a supported format.
/// 3. If neither source is explicit enough, fall back to the saved setting.
///
/// Possible improvements:
/// - Return the winning source alongside the format for better diagnostics and
///   user messaging.
/// - Consolidate CLI and settings precedence into a shared policy type if more
///   output-related options are added.
fn effective_cli_format(
    cli_format: CliFormat,
    format_explicit: bool,
    output: Option<&Path>,
    settings: &settings::Settings,
) -> capture::Format {
    cli::effective_cli_format(
        cli_format.into(),
        format_explicit,
        output,
        settings_capture_format(settings),
    )
}

#[cfg(test)]
fn output_extension(output: Option<&Path>) -> Option<&str> {
    cli::output_extension(output)
}

#[cfg(test)]
fn format_from_extension(extension: &str) -> Option<capture::Format> {
    cli::format_from_extension(extension)
}

#[cfg(test)]
fn format_from_output_extension(output: Option<&Path>) -> Option<capture::Format> {
    cli::format_from_output_extension(output)
}

fn unsupported_output_extension(output: Option<&Path>) -> Option<String> {
    cli::unsupported_output_extension(output)
}

#[cfg(any(test, windows))]
fn sync_autorun_with_handlers<Enable, Disable>(
    enabled: bool,
    enable_autorun: Enable,
    disable_autorun: Disable,
) where
    Enable: FnOnce(),
    Disable: FnOnce(),
{
    if enabled {
        enable_autorun();
    } else {
        disable_autorun();
    }
}

/// Synchronise the Windows auto-start registry entry with the current setting.
///
/// When `enabled` is `true`, registers the current exe path under
/// `HKCU\...\Run`; when `false`, removes it.
#[cfg(windows)]
#[cfg_attr(coverage_nightly, coverage(off))]
pub(crate) fn sync_autorun(enabled: bool) {
    sync_autorun_with_handlers(enabled, setup_autorun, remove_autorun);
}

#[cfg(test)]
fn should_run_cli_mode_with_format_explicit(args: &Args, format_explicit: bool) -> bool {
    cli::should_run_cli_mode(
        args.cli,
        args.list,
        args.window,
        args.output.is_some(),
        args.screen.is_some(),
        format_explicit,
    )
}

fn app_mode_request(args: &Args, format_explicit: bool) -> cli::AppModeRequest {
    cli::AppModeRequest {
        select_record: args.select_record,
        select: args.select,
        cli: args.cli,
        list: args.list,
        window: args.window,
        has_output: args.output.is_some(),
        has_screen: args.screen.is_some(),
        format_explicit,
    }
}

fn decide_app_mode_with_format_explicit(args: &Args, format_explicit: bool) -> cli::AppMode {
    cli::decide_app_mode(app_mode_request(args, format_explicit))
}

/// Execute one CLI capture flow using persisted settings and injected backends.
///
/// Algorithm:
/// 1. Handle `--list` before any capture-specific validation.
/// 2. If the format was not explicit, reject unsupported output extensions so
///    the filename cannot disagree with the actual encoder.
/// 3. Resolve the effective format from CLI input, output path, and settings.
/// 4. Dispatch to either the active-window backend or the normal screenshot
///    backend.
/// 5. Wrap the returned path in the stable human-readable CLI success message.
///
/// Possible improvements:
/// - Return a structured CLI result type and render the final message in one
///   place to reduce formatting duplication.
/// - Split validation from execution if future commands need dry-run or preview
///   support.
fn run_cli_with_capture_using_settings<F, W>(
    args: Args,
    settings: &settings::Settings,
    format_explicit: bool,
    capture_fn: F,
    window_fn: W,
) -> Result<String, String>
where
    F: Fn(Option<PathBuf>, capture::Format, Option<usize>) -> Result<PathBuf, String>,
    W: Fn(Option<PathBuf>, capture::Format) -> Result<PathBuf, String>,
{
    // Resolve CLI intent in phases:
    // 1. short-circuit the `--list` path
    // 2. reject unsupported output extensions when format was not explicit
    // 3. compute the effective capture format
    // 4. dispatch to the requested capture backend
    if args.list {
        return capture::list_screens_checked().map(format_screen_list_output);
    }

    if !format_explicit {
        if let Some(extension) = unsupported_output_extension(args.output.as_deref()) {
            return Err(format!(
                "Unsupported output extension '.{extension}'. Use png, jpg, or bmp, or pass --format explicitly."
            ));
        }
    }

    let format = effective_cli_format(
        args.format,
        format_explicit,
        args.output.as_deref(),
        settings,
    );

    if args.window {
        return window_fn(args.output, format)
            .map(|path| format!("Screenshot saved to: {}", path.display()));
    }

    capture_fn(args.output, format, args.screen)
        .map(|path| format!("Screenshot saved to: {}", path.display()))
}

fn open_screenshots_folder_at_with_handlers<CreateDir, OpenDir>(
    dir: &Path,
    create_dir: CreateDir,
    open_dir: OpenDir,
) where
    CreateDir: Fn(&Path) -> Result<(), String>,
    OpenDir: Fn(&Path),
{
    if let Err(e) = create_dir(dir) {
        error!("Failed to create screenshots directory: {}", e);
        return;
    }
    open_dir(dir);
}

/// Poll shortcuts before menu clicks, dispatching both through the same command path.
fn tray_commands(
    keys: hotkeys::ParsedHotkeys,
    shortcuts: impl IntoIterator<Item = GlobalHotKeyEvent>,
    clicks: impl IntoIterator<Item = tray_icon::menu::MenuEvent>,
) -> impl Iterator<Item = tray::MenuCommand> {
    let [capture, window, record] = keys.0;
    let pressed = shortcuts.into_iter().filter_map(move |event| {
        if event.state != HotKeyState::Pressed {
            return None;
        }
        match event.id {
            id if id == capture.id() => Some(tray::MenuCommand::Capture),
            id if id == window.id() => Some(tray::MenuCommand::CaptureWindow),
            id if id == record.id() => Some(tray::MenuCommand::ToggleRecording),
            _ => None,
        }
    });
    pressed.chain(
        clicks
            .into_iter()
            .filter_map(|event| tray::MenuCommand::from_id(&event.id.0)),
    )
}

#[cfg_attr(coverage_nightly, coverage(off))]
impl<M: hotkeys::HotkeyRegistrar> ApplicationHandler for RustShotApp<M> {
    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        self.shutdown(child_process::ChildProcesses::shutdown);
    }

    fn resumed(&mut self, _event_loop: &ActiveEventLoop) {
        // Create tray icon when the event loop is ready
        if self._tray.is_none() {
            self.install_tray(tray::create_tray());
        }
    }

    fn window_event(&mut self, _event_loop: &ActiveEventLoop, _id: WindowId, _event: WindowEvent) {}

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.refresh_hotkeys();
        #[cfg(target_os = "linux")]
        {
            linux_desktop::service_events();
            self.receive_selection_result();
        }
        let mut commands = tray_commands(
            self.hotkeys.keys(),
            GlobalHotKeyEvent::receiver().try_iter(),
            tray::menu_receiver().try_iter(),
        );
        self.process_commands(event_loop, &mut commands);
    }
}

impl<M: hotkeys::HotkeyRegistrar> RustShotApp<M> {
    fn shutdown(&mut self, stop: fn(&mut child_process::ChildProcesses) -> Result<(), String>) {
        if let Err(e) = stop(&mut self.children) {
            error!("Failed to stop child processes: {e}");
        }
        self.save_worker.shutdown();
    }

    fn install_tray(&mut self, created: Result<tray_icon::TrayIcon, Box<dyn std::error::Error>>) {
        match created {
            Ok(tray) => {
                info!("Tray icon created");
                self._tray = Some(tray);
            }
            Err(e) => error!("Failed to create tray icon: {}", e),
        }
    }

    fn process_commands(
        &mut self,
        event_loop: &ActiveEventLoop,
        commands: &mut dyn Iterator<Item = tray::MenuCommand>,
    ) {
        for command in commands {
            if !self.dispatch_command(
                command,
                Command::new,
                settings::load_settings,
                capture::capture_active_window_image,
            ) {
                event_loop.exit();
                return;
            }
        }
        #[cfg(target_os = "linux")]
        let next_wake = std::time::Instant::now() + std::time::Duration::from_millis(40);
        #[cfg(not(target_os = "linux"))]
        let next_wake = self.next_settings_check;
        event_loop.set_control_flow(ControlFlow::WaitUntil(next_wake));
    }
}

/// Keep the display origin separate from the monitor-local physical crop.
fn recording_target(
    (screen, region): (screenshots::Screen, selection::Region),
) -> ((i32, i32), selection::Region) {
    ((screen.display_info.x, screen.display_info.y), region)
}

/// Show the recording selection overlay, then record while the tray owns the control pipe.
#[cfg_attr(coverage_nightly, coverage(off))]
fn run_select_record() {
    use crate::record::RecordingSession;
    use crate::selection::select_region_for_recording;

    let settings = settings::load_settings();
    if let Err(e) = run_select_record_with(
        || child_process::RecordingStop::listen(std::io::stdin()),
        &settings,
        record::validate_recording_start,
        || select_region_for_recording().map(recording_target),
        RecordingSession::start_in_dir,
        RecordingSession::is_finished,
        RecordingSession::stop,
    ) {
        report_child_process_error(&e);
    }
}

/// Return the diagnostic for the child process to report.
/// Cancellation and a stop request before recording starts are silent.
fn run_select_record_with<ListenFn, SelectFn, Session, StartFn, IsFinishedFn, StopSessionFn>(
    listen_fn: ListenFn,
    settings: &settings::Settings,
    validate_start: impl FnOnce(u32) -> Result<(), String>,
    select_fn: SelectFn,
    start_fn: StartFn,
    mut is_finished_fn: IsFinishedFn,
    stop_session_fn: StopSessionFn,
) -> Result<(), String>
where
    ListenFn: FnOnce() -> Result<child_process::RecordingStop, String>,
    SelectFn: FnOnce() -> Result<((i32, i32), selection::Region), String>,
    StartFn: FnOnce(i32, i32, selection::Region, u32, PathBuf) -> Result<Session, String>,
    IsFinishedFn: FnMut(&Session) -> bool,
    StopSessionFn: FnOnce(Session) -> Result<PathBuf, String>,
{
    let stop = listen_fn()?;
    validate_start(settings.recording_fps)
        .map_err(|e| format!("Failed to start recording: {}", e))?;

    let ((screen_x, screen_y), region) = match select_fn() {
        Ok(r) => r,
        Err(e) if e == "Selection cancelled" => return Ok(()),
        Err(e) => return Err(format!("Selection error: {}", e)),
    };

    if stop.is_stopped() {
        return Ok(());
    }

    info!(
        "Starting recording at ({}, {}), region: {:?}",
        screen_x, screen_y, region
    );
    let session = start_fn(
        screen_x,
        screen_y,
        region,
        settings.recording_fps,
        settings.recordings_dir.clone(),
    )
    .map_err(|e| format!("Failed to start recording: {}", e))?;

    stop.wait_until_stopped_or(|| is_finished_fn(&session));

    let path = stop_session_fn(session).map_err(|e| format!("Recording error: {}", e))?;
    info!("Recording saved to: {}", path.display());
    Ok(())
}

/// Execute a single CLI capture and print the result path.
#[cfg_attr(coverage_nightly, coverage(off))]
fn run_cli(args: Args, settings: &settings::Settings, format_explicit: bool) -> ExitCode {
    match run_cli_with_capture_using_settings(
        args,
        settings,
        format_explicit,
        |output, format, screen| {
            capture::capture_screenshot_in_dir(output, format, screen, &settings.screenshots_dir)
        },
        |output, format| {
            capture::capture_active_window_in_dir(output, format, &settings.screenshots_dir)
        },
    ) {
        Ok(output) => {
            info!("{}", output);
            println!("{}", output);
            ExitCode::SUCCESS
        }
        Err(e) => {
            error!("CLI error: {}", e);
            eprintln!("Error: {}", e);
            ExitCode::FAILURE
        }
    }
}

/// Core CLI logic with injected capture/window functions (for testing without real screen).
#[cfg(test)]
fn run_cli_with_capture<F, W>(args: Args, capture_fn: F, window_fn: W) -> Result<String, String>
where
    F: Fn(Option<PathBuf>, capture::Format, Option<usize>) -> Result<PathBuf, String>,
    W: Fn(Option<PathBuf>, capture::Format) -> Result<PathBuf, String>,
{
    run_cli_with_capture_using_settings(
        args,
        &settings::Settings::default(),
        true,
        capture_fn,
        window_fn,
    )
}

/// Run the selection overlay and deliver the cropped image to its clipboard owner.
#[cfg_attr(coverage_nightly, coverage(off))]
fn run_selection() {
    report_selection_result(run_selection_with_clipboard(
        selection::select_region,
        deliver_selection,
    ));
}

fn report_selection_result(result: Result<(), String>) {
    if let Err(error) = result {
        if let Some(message) = selection_stderr_message(&error) {
            report_child_process_error(&message);
        }
    }
}

fn deliver_selection(cropped: image::RgbaImage) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    if std::env::var_os(selection_clipboard::OUTPUT_ENV).is_some() {
        return selection_clipboard::write_image(std::io::stdout().lock(), &cropped);
    }

    let mut clipboard = Clipboard::new().map_err(clipboard::access_error)?;
    #[cfg(target_os = "linux")]
    {
        use arboard::SetExtLinux;
        let img_data = arboard::ImageData {
            width: cropped.width() as usize,
            height: cropped.height() as usize,
            bytes: std::borrow::Cow::Owned(cropped.into_raw()),
        };
        clipboard
            .set()
            .wait()
            .image(img_data)
            .map_err(|e| format!("Failed to copy to clipboard: {e}"))
    }
    #[cfg(not(target_os = "linux"))]
    {
        rustshot::latency::copy_image_to_clipboard(&mut clipboard, cropped)
    }
}

/// Selection + clipboard logic with injected functions (for testing).
fn run_selection_with_clipboard<FSelect, FClipboard>(
    select_region_fn: FSelect,
    copy_to_clipboard_fn: FClipboard,
) -> Result<(), String>
where
    FSelect: Fn() -> Result<image::RgbaImage, String>,
    FClipboard: Fn(image::RgbaImage) -> Result<(), String>,
{
    let cropped = match select_region_fn() {
        Ok(cropped) => cropped,
        Err(e) if e == "Selection cancelled" => return Err(e),
        Err(e) => return Err(format!("Selection error: {}", e)),
    };

    copy_to_clipboard_fn(cropped)?;
    info!("Selection completed");
    Ok(())
}

/// Format screen list for CLI `--list` output.
///
/// Algorithm:
/// 1. Start with a stable header.
/// 2. Append each screen on its own indented line in input order.
/// 3. Return the assembled string as a single printable block.
///
/// Possible improvements:
/// - Stream directly into a writer if screen lists ever become large enough
///   that repeated string growth matters.
/// - Add machine-readable output modes such as JSON if automation becomes a
///   first-class use case.
fn format_screen_list_output<I>(screens: I) -> String
where
    I: IntoIterator<Item = String>,
{
    cli::format_screen_list_output(screens)
}

/// Convert a selection error into an optional stderr message (suppresses "Selection cancelled").
fn selection_stderr_message(error: &str) -> Option<String> {
    cli::selection_stderr_message(error)
}

fn write_error_line<W: Write>(mut writer: W, message: &str) -> io::Result<()> {
    cli::write_error_line(&mut writer, message)
}

fn report_child_process_error(message: &str) {
    error!("{message}");
    let _ = write_error_line(io::stderr(), message);
}

/// Determine whether CLI mode should be used based on the provided arguments.
#[cfg(test)]
fn should_run_cli_mode(args: &Args) -> bool {
    should_run_cli_mode_with_format_explicit(args, args.format != CliFormat::Png)
}

/// Open the screenshots folder with injected create/open handlers (for testing).
#[cfg(test)]
fn open_screenshots_folder_with_handlers<CreateDir, OpenDir>(
    create_dir: CreateDir,
    open_dir: OpenDir,
) where
    CreateDir: Fn(&Path) -> Result<(), String>,
    OpenDir: Fn(&Path),
{
    let dir = capture::get_screenshots_dir();
    open_screenshots_folder_at_with_handlers(&dir, create_dir, open_dir);
}

#[cfg(windows)]
use open_screenshot_directory_win32 as open_screenshot_directory;

#[cfg(windows)]
#[cfg_attr(coverage_nightly, coverage(off))]
fn open_screenshot_directory_win32(path: &Path) {
    folder::open_directory(path)
        .unwrap_or_else(|e| error!("Failed to open screenshots directory: {e}"));
}

/// Program that shows a folder in the desktop file manager.
#[cfg(target_os = "macos")]
const FILE_MANAGER: &str = "open";
#[cfg(target_os = "linux")]
const FILE_MANAGER: &str = "xdg-open";

/// Build the command that opens `path`. It is separate from spawning so tests can inspect it.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn file_manager_command(path: &Path) -> std::process::Command {
    let mut command = std::process::Command::new(FILE_MANAGER);
    command.arg(path);
    command
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn open_screenshot_directory(path: &Path) {
    let _ = file_manager_command(path).spawn();
}

const fn default_log_level() -> log::LevelFilter {
    log_level_for(cfg!(debug_assertions))
}

const fn log_level_for(debug: bool) -> log::LevelFilter {
    if debug {
        log::LevelFilter::Debug
    } else {
        log::LevelFilter::Info
    }
}

/// Initialise file-based logging to `%APPDATA%/RustShot/rustshot.log`.
/// Silently falls back to no logging on any failure.
#[cfg_attr(coverage_nightly, coverage(off))]
fn init_logging(path: &Path) {
    use simplelog::{Config, WriteLogger};
    // A configured logger cannot be replaced. Avoid opening a second log file.
    if log::max_level() != log::LevelFilter::Off {
        return;
    }
    if let Ok(file) = open_log_file(path) {
        let _ = WriteLogger::init(default_log_level(), Config::default(), file);
    }
}

fn open_log_file(path: &Path) -> io::Result<File> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    OpenOptions::new().create(true).append(true).open(path)
}

#[cfg_attr(coverage_nightly, coverage(off))]
fn main() -> ExitCode {
    start_app(
        &settings::log_file_path(),
        std::env::args_os().collect(),
        EventLoop::new,
        settings::load_settings,
        run_tray,
    )
}

fn start_app(
    log_path: &Path,
    arguments: Vec<std::ffi::OsString>,
    build_loop: fn() -> Result<EventLoop<()>, winit::error::EventLoopError>,
    load: fn() -> settings::Settings,
    launch: fn(EventLoop<()>, RustShotApp) -> ExitCode,
) -> ExitCode {
    init_logging(log_path);
    info!("RustShot v{} starting", env!("CARGO_PKG_VERSION"));

    // Ensure per-monitor DPI awareness on Windows so coordinates and captures match.
    #[cfg(windows)]
    {
        use windows::Win32::UI::HiDpi::{
            SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        };
        // SAFETY: SetProcessDpiAwarenessContext is safe to call once before any
        // window creation. The constant is a well-known sentinel, not a pointer.
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }

        if settings_dialog::is_settings_dialog_child_env(
            std::env::var_os(settings_dialog::SETTINGS_DIALOG_ENV_VAR).as_deref(),
        ) {
            settings_dialog::show_settings_dialog_blocking();
            return ExitCode::SUCCESS;
        }
    }

    let format_explicit = cli_format_flag_present_in(&arguments);
    let args = Args::parse_from(arguments);
    debug!("CLI args: {:?}", args);

    match decide_app_mode_with_format_explicit(&args, format_explicit) {
        cli::AppMode::SelectRecord => run_select_record(),
        cli::AppMode::Selection => run_selection(),
        cli::AppMode::Cli => return run_cli(args, &load(), format_explicit),
        cli::AppMode::Tray => {
            #[cfg(target_os = "linux")]
            if let Err(e) = linux_desktop::initialize() {
                error!("Tray startup error: {e}");
                eprintln!("Error: {e}");
                return ExitCode::FAILURE;
            }
            let event_loop = build_loop().expect("Failed to create event loop");
            let app = RustShotApp::new(|| {
                let settings = load();
                #[cfg(windows)]
                sync_autorun(settings.auto_start);
                settings
            });
            return match app {
                Ok(app) => launch(event_loop, app),
                Err(e) => {
                    error!("Tray startup error: {e}");
                    eprintln!("Error: {e}");
                    ExitCode::FAILURE
                }
            };
        }
    }
    ExitCode::SUCCESS
}

fn run_tray(event_loop: EventLoop<()>, mut app: impl ApplicationHandler) -> ExitCode {
    event_loop.set_control_flow(ControlFlow::Wait);
    info!("Entering event loop");
    event_loop.run_app(&mut app).expect("Event loop error");
    ExitCode::SUCCESS
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    fn screen_spy(
        calls: &Cell<u32>,
    ) -> impl Fn(Option<PathBuf>, capture::Format, Option<usize>) -> Result<PathBuf, String> + '_
    {
        move |_, _, _| {
            calls.set(calls.get() + 1);
            Ok(PathBuf::from("screen.png"))
        }
    }

    fn window_spy(
        calls: &Cell<u32>,
    ) -> impl Fn(Option<PathBuf>, capture::Format) -> Result<PathBuf, String> + '_ {
        move |_, _| {
            calls.set(calls.get() + 1);
            Ok(PathBuf::from("window.png"))
        }
    }

    fn run_capture_spies(args: Args, format_explicit: bool) -> (Result<String, String>, u32, u32) {
        let screens = Cell::new(0);
        let windows = Cell::new(0);
        let result = run_cli_with_capture_using_settings(
            args,
            &settings::Settings::default(),
            format_explicit,
            screen_spy(&screens),
            window_spy(&windows),
        );
        (result, screens.get(), windows.get())
    }

    fn assert_listing_skips_capture(args: Args, format_explicit: bool) {
        let (result, screens, windows) = run_capture_spies(args, format_explicit);
        assert_eq!(
            result,
            capture::list_screens_checked().map(format_screen_list_output)
        );
        assert_eq!((screens, windows), (0, 0));
    }

    /// Default flags for pure CLI tests; individual cases override their trigger.
    fn test_args() -> Args {
        Args {
            cli: false,
            select: false,
            output: None,
            format: CliFormat::Png,
            screen: None,
            list: false,
            select_record: false,
            window: false,
        }
    }

    use super::cli::AppMode;
    use super::*;
    use std::cell::Cell;

    #[derive(Default)]
    struct TestRegistrar {
        registered: Cell<usize>,
    }

    impl hotkeys::HotkeyRegistrar for TestRegistrar {
        fn register(&self, _: HotKey) -> Result<(), String> {
            self.registered.set(self.registered.get() + 1);
            Ok(())
        }

        fn unregister(&self, _: HotKey) -> Result<(), String> {
            self.registered.set(self.registered.get() - 1);
            Ok(())
        }
    }

    fn test_tray() -> RustShotApp<TestRegistrar> {
        RustShotApp::with_hotkeys(
            Ok(TestRegistrar::default()),
            PathBuf::new(),
            settings::Settings::default,
        )
        .unwrap()
    }

    #[test]
    fn tray_manager_failure_skips_settings_and_registration() {
        let loads = Cell::new(0);
        for fail in [true, false] {
            let manager = if fail {
                Err(global_hotkey::Error::from(io::Error::other("no desktop")))
            } else {
                Ok(TestRegistrar::default())
            };
            let result = RustShotApp::with_hotkeys(manager, PathBuf::new(), || {
                loads.set(loads.get() + 1);
                settings::Settings::default()
            });
            if fail {
                assert_eq!(
                    result.err().unwrap(),
                    "Failed to create hotkey manager: no desktop"
                );
                assert_eq!(loads.get(), 0);
            } else {
                assert_eq!(result.unwrap().hotkey_manager.registered.get(), 3);
                assert_eq!(loads.get(), 1);
            }
        }
    }

    #[test]
    fn tray_polls_only_when_due_and_reloads_only_changed_files() {
        use std::time::{Duration, Instant};

        let before = Instant::now();
        let mut app = test_tray();
        let first = app.next_settings_check;
        let delay = Duration::from_millis(500);
        assert!((before + delay..=Instant::now() + delay).contains(&first));
        let now = first - Duration::from_millis(1);
        let reads = Cell::new(0);
        let loads = Cell::new(0);
        let saves = Cell::new(0);
        let invalid = Cell::new(false);
        let stamp = Cell::new(None);
        let poll = |app: &mut RustShotApp<TestRegistrar>, now| {
            app.poll_hotkeys(
                now,
                |_| {
                    reads.set(reads.get() + 1);
                    stamp.get()
                },
                |_| {
                    loads.set(loads.get() + 1);
                    let mut settings = settings::Settings::default();
                    settings.hotkeys.screenshot = if invalid.get() {
                        settings.hotkeys.record.clone()
                    } else {
                        "Ctrl+Shift+S".into()
                    };
                    settings
                },
                |_, restored| {
                    saves.set(saves.get() + 1);
                    assert_eq!(restored.hotkeys.screenshot, "Ctrl+Shift+S");
                    if saves.get() == 1 {
                        Ok(())
                    } else {
                        Err("read only".into())
                    }
                },
            )
        };
        assert_eq!(poll(&mut app, now), None);
        assert_eq!((reads.get(), loads.get()), (0, 0));
        assert_eq!(app.next_settings_check, first);
        assert_eq!(poll(&mut app, first), None);
        assert_eq!(app.next_settings_check, first + Duration::from_millis(500));
        assert_eq!((reads.get(), loads.get()), (1, 0));
        for len in [4, 4, 9] {
            stamp.set(Some(FileStamp {
                modified: None,
                len,
            }));
            let due = app.next_settings_check;
            assert_eq!(poll(&mut app, due), None);
            assert_eq!(app.settings_stamp, stamp.get());
        }
        assert_eq!((reads.get(), loads.get()), (4, 2));
        assert_eq!(saves.get(), 0);
        invalid.set(true);
        for (len, message) in [(12, "restored"), (13, "read only")] {
            stamp.set(Some(FileStamp {
                modified: None,
                len,
            }));
            let due = app.next_settings_check;
            assert!(poll(&mut app, due).unwrap().contains(message));
        }
        assert_eq!(saves.get(), 2);
        assert_eq!(app.hotkeys.bindings().screenshot, "Ctrl+Shift+S");
        assert_eq!(app.hotkey_manager.registered.get(), 3);
    }

    #[test]
    fn tray_rollback_keeps_unrelated_edits_and_reports_write_failure() {
        let mut app = test_tray();
        let original = app.hotkeys.bindings().clone();
        let stamp = Cell::new(None);
        let mut invalid = settings::Settings {
            recording_fps: 25,
            ..Default::default()
        };
        invalid.hotkeys.screenshot = invalid.hotkeys.record.clone();
        for can_write in [true, false] {
            stamp.set(Some(FileStamp {
                modified: None,
                len: 8,
            }));
            let message = app
                .poll_hotkeys(
                    app.next_settings_check,
                    |_| stamp.get(),
                    |_| invalid.clone(),
                    |_, restored| {
                        assert_eq!(restored.hotkeys, original);
                        assert_eq!(restored.recording_fps, 25);
                        if can_write {
                            stamp.set(Some(FileStamp {
                                modified: None,
                                len: 9,
                            }));
                            Ok(())
                        } else {
                            Err("access denied".into())
                        }
                    },
                )
                .unwrap();
            let expected = if can_write {
                "previous shortcuts were restored"
            } else {
                "Could not restore Settings: access denied"
            };
            assert!(message.contains(expected), "{message}");
            assert_eq!(app.settings_stamp, stamp.get());
            assert_eq!(app.hotkeys.bindings(), &original);
        }
    }

    #[cfg(windows)]
    pub(super) fn child_mode() -> Option<String> {
        std::env::var_os("RUSTSHOT_CHILD_TEST")?;
        std::env::args().skip_while(|a| a != "--").nth(1)
    }

    #[cfg(windows)]
    fn child_command(exe: PathBuf) -> Command {
        use std::os::windows::process::CommandExt;

        let current = std::thread::current();
        let name = current.name().expect("named test thread");
        let mut child = Command::new(exe);
        child
            .args(["--exact", name, "--nocapture", "--"])
            .env("RUSTSHOT_CHILD_TEST", "1")
            .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
            .stdout(std::process::Stdio::piped());
        child
    }

    #[cfg(windows)]
    #[test]
    fn shortcut_errors_log_and_dismiss_the_warning() {
        crate::windows_test::on_hidden_desktop(|| {
            let mut app = test_tray();
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("settings.json");
            app.settings_file.clone_from(&path);
            let mut saved = settings::Settings::default();
            saved.hotkeys.screenshot = saved.hotkeys.record.clone();
            settings::save_settings_to(&path, &saved).unwrap();
            let logged = collect_test_log(|| {
                crate::windows_test::cancel_modal(|| {
                    app.next_settings_check = std::time::Instant::now();
                    app.refresh_hotkeys();
                });
            });
            assert!(
                logged.contains("previous shortcuts were restored"),
                "{logged}"
            );
            assert_eq!(
                settings::load_settings_from(&path).hotkeys,
                *app.hotkeys.bindings()
            );
            assert_eq!(app.settings_stamp, file_stamp(&path));
            app.next_settings_check = std::time::Instant::now();
            app.refresh_hotkeys();
        });
    }

    #[cfg(windows)]
    #[test]
    fn settings_child_enters_main_before_parsing_arguments() {
        if child_mode().is_none() {
            run_startup_child("--settings-child");
            return;
        }
        crate::windows_test::desktop::on_hidden_desktop(|| {
            let log = collect_test_log(|| {
                // SAFETY: Quit only this hidden desktop thread's dialog loop.
                unsafe { windows::Win32::UI::WindowsAndMessaging::PostQuitMessage(0) };
                assert_eq!(main(), ExitCode::SUCCESS);
            });
            assert!(log.contains("starting"), "{log}");
        });
    }

    #[cfg(windows)]
    pub(super) fn run_startup_child(mode: &str) -> std::process::Output {
        use std::time::Duration;
        let mut command = child_command(std::env::current_exe().unwrap());
        if mode == "--settings-child" {
            command.env(settings_dialog::SETTINGS_DIALOG_ENV_VAR, "1");
        } else {
            command.env_remove(settings_dialog::SETTINGS_DIALOG_ENV_VAR);
        }
        let mut child = command
            .arg(mode)
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        crate::windows_test::wait_for_exit(&mut child, Duration::from_secs(30)).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{mode}: {output:?}");
        output
    }

    #[cfg(windows)]
    #[test]
    fn tray_startup_passes_the_registered_bindings_to_the_event_loop() {
        use winit::platform::windows::EventLoopBuilderExtWindows;

        fn load() -> settings::Settings {
            settings::Settings {
                auto_start: false,
                hotkeys: hotkeys::HotkeyBindings {
                    screenshot: "Ctrl+Alt+Shift+F7".into(),
                    window: "Ctrl+Alt+Shift+F8".into(),
                    record: "Ctrl+Alt+Shift+F9".into(),
                },
                ..Default::default()
            }
        }

        crate::windows_test::on_hidden_desktop(|| {
            let dir = tempfile::tempdir().unwrap();
            let status = start_app(
                &dir.path().join("startup.log"),
                vec!["RustShot".into()],
                || EventLoop::builder().with_any_thread(true).build(),
                load,
                |_, app| {
                    assert_eq!(app.hotkeys.keys(), load().hotkeys.parse().unwrap());
                    assert_eq!(app.settings_stamp, file_stamp(&app.settings_file));
                    ExitCode::SUCCESS
                },
            );
            assert_eq!(status, ExitCode::SUCCESS);
        });
    }

    #[cfg(windows)]
    fn assert_cli_output(output: &std::process::Output, expected: Result<String, String>) {
        let (stream, text) = match expected {
            Ok(message) => (&output.stdout, message),
            Err(error) => (&output.stderr, error),
        };
        assert!(
            String::from_utf8_lossy(stream).contains(&text),
            "{output:?}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn startup_routes_cli_commands_and_reports_overlay_errors() {
        if let Some(mode) = child_mode() {
            use winit::platform::windows::EventLoopBuilderExtWindows;

            let temp = tempfile::tempdir().unwrap();
            let log = temp.path().join("startup.log");
            let mut args = vec![std::ffi::OsString::from("RustShot"), mode.clone().into()];
            let mut load: fn() -> settings::Settings = settings::Settings::default;
            // Both overlay entry points must report a pre-existing event loop
            // without opening another window or waiting for user input.
            let _event_loop = matches!(mode.as_str(), "--select" | "--select-record")
                .then(|| EventLoop::builder().with_any_thread(true).build().unwrap());
            let expected = match mode.as_str() {
                "--invalid-shortcuts" => {
                    args.pop();
                    load = || {
                        let mut settings = settings::Settings {
                            auto_start: false,
                            ..Default::default()
                        };
                        settings.hotkeys.screenshot = "Ctrl+UnknownShortcut".into();
                        settings
                    };
                    ExitCode::FAILURE
                }
                "--screen" => {
                    args.push(usize::MAX.to_string().into());
                    ExitCode::FAILURE
                }
                "--window" => {
                    let directory = temp.path().join("existing.png");
                    std::fs::create_dir(&directory).unwrap();
                    args.push("--output".into());
                    args.push(directory.into_os_string());
                    ExitCode::FAILURE
                }
                "--list" if capture::list_screens_checked().is_err() => ExitCode::FAILURE,
                other => {
                    assert!(matches!(other, "--list" | "--select" | "--select-record"));
                    ExitCode::SUCCESS
                }
            };
            let build_loop = || EventLoop::builder().with_any_thread(true).build();
            assert_eq!(start_app(&log, args, build_loop, load, run_tray), expected);
            log::logger().flush();
            assert!(std::fs::read_to_string(log).unwrap().contains("starting"));
            return;
        }
        let tray = run_startup_child("--invalid-shortcuts");
        let error = String::from_utf8_lossy(&tray.stderr);
        assert!(
            error.contains("Error:") && error.contains("Screenshot"),
            "{error}"
        );
        let list = run_startup_child("--list");
        assert_cli_output(
            &list,
            capture::list_screens_checked().map(format_screen_list_output),
        );
        let invalid = run_startup_child("--screen");
        let error = String::from_utf8_lossy(&invalid.stderr);
        let out_of_range = format!("Error: Screen index {} is out of range", usize::MAX);
        let expected = [
            out_of_range.as_str(),
            "Error: No screens detected",
            "Error: Failed to get screens",
        ];
        assert!(
            expected.iter().any(|message| error.contains(message)),
            "{error}"
        );
        assert_cli_output(&run_startup_child("--window"), Err("Error:".into()));
        for mode in ["--select", "--select-record"] {
            let output = run_startup_child(mode);
            let error = String::from_utf8_lossy(&output.stderr);
            assert!(
                error.contains("Failed to create event loop:"),
                "{mode}: {error}"
            );
        }
    }

    #[cfg(windows)]
    fn run_test_command(
        app: &mut RustShotApp<TestRegistrar>,
        command: tray::MenuCommand,
        dir: &Path,
    ) -> bool {
        app.dispatch_command(
            command,
            child_command,
            || settings::Settings {
                screenshots_dir: dir.to_owned(),
                ..Default::default()
            },
            || {
                Ok(image::RgbaImage::from_pixel(
                    2,
                    1,
                    image::Rgba([4, 3, 2, 255]),
                ))
            },
        )
    }

    #[cfg(windows)]
    pub(super) fn dispatch_settings() {
        let mut app = test_tray();
        assert!(run_test_command(
            &mut app,
            tray::MenuCommand::Settings,
            Path::new("")
        ));
    }

    #[cfg(windows)]
    #[test]
    fn tray_dispatch_saves_the_window_after_clipboard_contention_and_stops_on_exit() {
        use tray::MenuCommand::*;

        clipboard::with_busy_clipboard(|| {
            let temp = tempfile::tempdir().unwrap();
            let shot = image::RgbaImage::from_pixel(2, 1, image::Rgba([4, 3, 2, 255]));
            let mut app = test_tray();
            assert!(run_test_command(&mut app, CaptureWindow, temp.path()));
            assert!(app.clipboard.is_some());
            app.save_worker.shutdown();
            let file = std::fs::read_dir(temp.path())
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path();
            assert_eq!(image::open(&file).unwrap().to_rgba8(), shot);
            // A regular file cannot be used as a directory or passed to the shell.
            assert!(run_test_command(&mut app, OpenFolder, &file.join("child")));
            assert!(!run_test_command(&mut app, Exit, temp.path()));
        });
    }

    #[cfg(windows)]
    #[test]
    fn tray_passes_child_modes_and_closes_the_recording_pipe() {
        use std::io::Read;

        if let Some(mode) = child_mode() {
            if mode == "--select-record" {
                let mut control = Vec::new();
                io::stdin().read_to_end(&mut control).unwrap();
                assert!(control.is_empty(), "the parent should send EOF");
            }
            println!("completed {mode}");
            return;
        }

        let mut app = test_tray();
        let dir = tempfile::tempdir().unwrap();
        let run = |app: &mut RustShotApp<TestRegistrar>, command| {
            run_test_command(app, command, dir.path())
        };
        assert!(run(&mut app, tray::MenuCommand::Capture));
        let first = app.children.selection.as_mut().unwrap();
        assert!(
            crate::windows_test::wait_for_exit(first, std::time::Duration::from_secs(5))
                .unwrap()
                .success()
        );
        assert!(run(&mut app, tray::MenuCommand::Capture));
        let selected = app
            .children
            .selection
            .take()
            .unwrap()
            .wait_with_output()
            .unwrap();
        assert!(selected.status.success());
        assert!(String::from_utf8_lossy(&selected.stdout).contains("completed --select\n"));

        assert!(run(&mut app, tray::MenuCommand::ToggleRecording));
        let child = app.children.recording.as_mut().unwrap();
        assert!(child.stdin.is_some());
        let mut output = child.stdout.take().unwrap();
        assert!(run(&mut app, tray::MenuCommand::ToggleRecording));
        assert!(app.children.recording.is_none());
        let mut result = String::new();
        output.read_to_string(&mut result).unwrap();
        assert!(result.contains("completed --select-record"), "{result}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn tray_receives_pixels_from_the_selection_child_pipe() {
        if !desktop_test::run_on_private_display() {
            return;
        }

        let mut app = RustShotApp::new(settings::load_settings).unwrap();
        app.handle_capture(|_| {
            // The final argument becomes $0 for sh -c. Emit one RGBA pixel.
            let mut child = Command::new("sh");
            child.args([
                "-c",
                r#"
                test "$0" = --select && test "$RUSTSHOT_SELECTION_OUTPUT" = 1 &&
                printf '\001\000\000\000\001\000\000\000\001\002\003\377'
            "#,
            ]);
            child
        });
        let mut child = app.children.selection.take().unwrap();
        assert!(child.wait().unwrap().success());
        let image = app
            .selection_images
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(image.dimensions(), (1, 1));
        assert_eq!(image.as_raw(), &[1, 2, 3, 255]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn tray_recording_toggle_closes_the_child_control_pipe() {
        use std::io::BufRead;

        if !desktop_test::run_on_private_display() {
            return;
        }

        let mut app = RustShotApp::new(settings::load_settings).unwrap();
        let recorder = |_| {
            let mut child = Command::new("sh");
            child
                .args(["-c", r#"echo "$0"; cat >/dev/null; echo stopped"#])
                .stdout(std::process::Stdio::piped());
            child
        };
        app.handle_recording_toggle(recorder);
        let child = app.children.recording.as_mut().unwrap();
        assert!(child.stdin.is_some());
        let mut output = io::BufReader::new(child.stdout.take().unwrap()).lines();
        assert_eq!(output.next().unwrap().unwrap(), "--select-record");

        app.handle_recording_toggle(recorder);
        assert!(app.children.recording.is_none());
        assert_eq!(output.next().unwrap().unwrap(), "stopped");
    }

    #[cfg(any(target_os = "linux", windows))]
    #[test]
    fn tray_polls_on_a_deadline_and_drains_window_saves_on_exit() {
        #[cfg(windows)]
        crate::windows_test::on_hidden_desktop(check_tray_deadline);
        #[cfg(target_os = "linux")]
        if desktop_test::run_on_private_display() {
            check_tray_deadline();
        }
    }

    #[cfg(any(target_os = "linux", windows))]
    fn check_tray_deadline() {
        use std::time::{Duration, Instant};

        // Drive one real tick and terminate the loop through the menu path.
        struct Tick<'a, M>(&'a mut RustShotApp<M>);
        impl<M: hotkeys::HotkeyRegistrar> ApplicationHandler for Tick<'_, M> {
            fn resumed(&mut self, active: &ActiveEventLoop) {
                #[cfg(windows)]
                {
                    self.0.resumed(active);
                    let id = self.0._tray.as_ref().map(|tray| tray.id().clone());
                    self.0.resumed(active);
                    assert_eq!(self.0._tray.as_ref().map(|tray| tray.id().clone()), id);
                }
                self.window_event(active, WindowId::dummy(), WindowEvent::Focused(false));
                assert!(!active.exiting());
                #[cfg(target_os = "linux")]
                let delay = Duration::from_millis(40);
                #[cfg(target_os = "linux")]
                let earliest = Instant::now() + delay;
                self.0.about_to_wait(active);
                #[cfg(target_os = "linux")]
                let latest = Instant::now() + delay;
                #[cfg(target_os = "linux")]
                assert!(
                    matches!(active.control_flow(), ControlFlow::WaitUntil(wake) if (earliest..=latest).contains(&wake))
                );
                #[cfg(windows)]
                assert_eq!(
                    active.control_flow(),
                    ControlFlow::WaitUntil(self.0.next_settings_check)
                );
                let mut commands = [
                    #[cfg(windows)]
                    tray::MenuCommand::Settings,
                    tray::MenuCommand::Exit,
                    // A broken exit path must not launch a file manager in the test session.
                    tray::MenuCommand::Exit,
                ]
                .into_iter();
                self.0.process_commands(active, &mut commands);
                assert!(active.exiting());
                assert_eq!(commands.as_slice(), &[tray::MenuCommand::Exit]);
            }

            fn exiting(&mut self, active: &ActiveEventLoop) {
                self.0.exiting(active);
            }

            fn window_event(&mut self, active: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
                self.0.window_event(active, id, event);
            }
        }

        #[cfg(target_os = "linux")]
        let (event_loop, mut app) = {
            init_logging(&settings::log_file_path());
            let event_loop = linux_desktop::test_event_loop();
            let mut app = RustShotApp::new(settings::load_settings).unwrap();
            // An unsupported capture must report the error and keep the tray alive.
            assert!(app.dispatch_command(
                tray::MenuCommand::CaptureWindow,
                |_| panic!("active-window capture should not spawn a child"),
                settings::load_settings,
                capture::capture_active_window_image,
            ));
            assert!(app.save_worker.sender.is_none());
            log::logger().flush();
            let log = std::fs::read_to_string(settings::log_file_path()).unwrap();
            assert!(
                log.contains(
                    "Window capture error: Active window capture is only supported on Windows"
                ),
                "{log}"
            );
            (event_loop, app)
        };
        #[cfg(windows)]
        let (event_loop, mut app) = {
            use winit::platform::windows::EventLoopBuilderExtWindows;
            let event_loop = EventLoop::builder().with_any_thread(true).build().unwrap();
            let mut app = test_tray();
            app.next_settings_check = Instant::now() + Duration::from_secs(60);
            (event_loop, app)
        };

        let (done, saved) = std::sync::mpsc::channel();
        assert!(app.save_worker.enqueue(move || done.send(()).unwrap()));
        #[cfg(windows)]
        let status =
            settings_dialog::tests::with_open_dialog(|| run_tray(event_loop, Tick(&mut app)));
        #[cfg(target_os = "linux")]
        let status = run_tray(event_loop, Tick(&mut app));
        assert_eq!(status, ExitCode::SUCCESS);
        assert!(app.save_worker.sender.is_none() && app.save_worker.join.is_none());
        assert_eq!(saved.try_recv(), Ok(()));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn tray_polls_settings_and_restores_only_invalid_shortcuts() {
        if !desktop_test::run_on_private_display() {
            return;
        }

        init_logging(&settings::log_file_path());
        let mut app = RustShotApp::new(settings::load_settings).unwrap();
        let mut saved = settings::load_settings();
        app.refresh_hotkeys();
        let previous_keys = app.hotkeys.keys();
        let previous_stamp = app.settings_stamp;

        saved.hotkeys.screenshot = "Ctrl+Shift+S".into();
        settings::save_settings(&saved).unwrap();
        app.next_settings_check = std::time::Instant::now() + std::time::Duration::from_secs(60);
        app.refresh_hotkeys();
        assert_eq!(app.hotkeys.keys(), previous_keys);
        assert_eq!(app.settings_stamp, previous_stamp);

        app.next_settings_check = std::time::Instant::now();
        app.refresh_hotkeys();
        assert_eq!(app.hotkeys.keys(), saved.hotkeys.parse().unwrap());
        assert_eq!(app.settings_stamp, file_stamp(&settings::settings_path()));

        saved.recording_fps = 25;
        let mut invalid = saved.clone();
        invalid
            .hotkeys
            .window
            .clone_from(&invalid.hotkeys.screenshot);
        // Save the same edit again before the tray can poll its own restoration.
        for _ in 0..2 {
            settings::save_settings(&invalid).unwrap();
            app.next_settings_check = std::time::Instant::now();
            app.refresh_hotkeys();
            assert_eq!(app.hotkeys.bindings(), &saved.hotkeys);
            assert_eq!(settings::load_settings(), saved);
            assert_eq!(app.settings_stamp, file_stamp(&settings::settings_path()));
        }
        log::logger().flush();
        let log = std::fs::read_to_string(settings::log_file_path()).unwrap();
        assert!(
            log.contains("The previous shortcuts were restored"),
            "{log}"
        );
    }

    #[test]
    fn tray_processes_pressed_shortcuts_before_menu_actions() {
        use tray::MenuCommand::*;

        let keys = hotkeys::HotkeyBindings {
            screenshot: "Ctrl+Shift+S".into(),
            ..Default::default()
        }
        .parse()
        .unwrap();
        let [capture, window, record] = keys.0;
        let pressed = |key: HotKey| GlobalHotKeyEvent {
            id: key.id(),
            state: HotKeyState::Pressed,
        };
        let old_shortcut = pressed("PrintScreen".parse().unwrap());
        assert!(tray_commands(keys, [old_shortcut], []).next().is_none());
        let shortcuts = [
            pressed(window),
            GlobalHotKeyEvent {
                state: HotKeyState::Released,
                ..pressed(window)
            },
            old_shortcut,
            pressed(capture),
            pressed(record),
        ];
        let menu = [tray::MENU_OPEN_FOLDER, "unknown", tray::MENU_EXIT]
            .map(|id| tray_icon::menu::MenuEvent { id: id.into() });

        assert_eq!(
            tray_commands(keys, shortcuts, menu).collect::<Vec<_>>(),
            [CaptureWindow, Capture, ToggleRecording, OpenFolder, Exit]
        );
    }

    #[test]
    fn clustered_format_overrides_output_extension() {
        for raw in [
            vec!["rustshot", "-wfjpg", "--output", "out.png"],
            vec!["rustshot", "-wf", "jpg", "--output", "out.png"],
        ] {
            let explicit = cli_format_flag_present_in(&raw);
            let args = Args::parse_from(&raw);
            let screens = Cell::new(0);
            let result = run_cli_with_capture_using_settings(
                args,
                &settings::Settings::default(),
                explicit,
                screen_spy(&screens),
                |output, format| {
                    assert!(matches!(format, capture::Format::Jpg));
                    Ok(output.unwrap())
                },
            );
            assert_eq!(screens.get(), 0);
            assert!(result.unwrap().contains("out.png"));
        }
    }

    #[test]
    fn owned_child_status_error_preserves_the_handle() {
        let mut child = Some("owned selection or recording process");

        let result = owned_child_is_running_with(&mut child, |_| {
            Err::<Option<()>, _>(io::Error::other("cannot inspect child"))
        });

        assert_eq!(result, Err("cannot inspect child".to_string()));
        assert_eq!(child, Some("owned selection or recording process"));
    }

    #[test]
    fn owned_child_status_distinguishes_running_and_exited_processes() {
        let mut child = Some("owned process");

        assert!(owned_child_is_running_with(&mut child, |_| Ok::<Option<()>, _>(None)).unwrap());
        assert!(!owned_child_is_running_with(&mut child, |_| Ok(Some(()))).unwrap());
        assert_eq!(child, Some("owned process"));
    }

    #[test]
    fn absent_owned_child_does_not_check_status() {
        let checked = Cell::new(0);
        let check = |_: &mut ()| -> io::Result<Option<()>> {
            checked.set(checked.get() + 1);
            Ok(None)
        };
        let mut child = None;
        assert!(!owned_child_is_running_with(&mut child, check).unwrap());
        assert_eq!(checked.get(), 0);
        child = Some(());
        assert!(owned_child_is_running_with(&mut child, check).unwrap());
        assert_eq!(checked.get(), 1);
    }

    /// Screen capture must never invoke the window backend.
    fn run_cli_with_capture_test<F>(args: Args, capture_fn: F) -> Result<String, String>
    where
        F: Fn(Option<PathBuf>, capture::Format, Option<usize>) -> Result<PathBuf, String>,
    {
        let windows = Cell::new(0);
        let result = run_cli_with_capture(args, capture_fn, window_spy(&windows));
        assert_eq!(windows.get(), 0);
        result
    }

    fn decide_app_mode(args: &Args) -> AppMode {
        decide_app_mode_with_format_explicit(args, args.format != CliFormat::Png)
    }

    #[test]
    fn run_cli_with_capture_lists_screens() {
        let args = Args {
            list: true,
            ..test_args()
        };
        assert_listing_skips_capture(args, true);
    }

    #[test]
    fn format_screen_list_output_formats_multiple_entries() {
        let output = format_screen_list_output(vec![
            "Screen 0: 1920x1080".to_string(),
            "Screen 1: 2560x1440".to_string(),
        ]);

        assert_eq!(
            output,
            "Available screens:\n  Screen 0: 1920x1080\n  Screen 1: 2560x1440"
        );
    }

    #[test]
    fn format_screen_list_output_handles_empty_list() {
        assert_eq!(
            format_screen_list_output(Vec::<String>::new()),
            "Available screens:"
        );
    }

    #[test]
    fn should_run_cli_mode_is_true_for_cli_flag() {
        let args = Args {
            cli: true,
            ..test_args()
        };
        assert!(should_run_cli_mode(&args));
    }

    #[test]
    fn should_run_cli_mode_is_true_for_list_flag() {
        let args = Args {
            list: true,
            ..test_args()
        };
        assert!(should_run_cli_mode(&args));
    }

    #[test]
    fn should_run_cli_mode_is_true_for_output_path() {
        let args = Args {
            output: Some(PathBuf::from("out.png")),
            ..test_args()
        };
        assert!(should_run_cli_mode(&args));
    }

    #[test]
    fn should_run_cli_mode_is_true_for_screen_selection() {
        let args = Args {
            screen: Some(1),
            ..test_args()
        };
        assert!(should_run_cli_mode(&args));
    }

    #[test]
    fn should_run_cli_mode_is_true_for_non_default_format() {
        let args = Args {
            format: CliFormat::Bmp,
            ..test_args()
        };
        assert!(should_run_cli_mode(&args));
    }

    #[test]
    fn should_run_cli_mode_is_false_for_select_only() {
        let args = Args {
            select: true,
            ..test_args()
        };
        assert!(!should_run_cli_mode(&args));
    }

    #[test]
    fn should_run_cli_mode_is_true_when_cli_and_select_are_both_set() {
        let args = Args {
            cli: true,
            select: true,
            ..test_args()
        };
        assert!(should_run_cli_mode(&args));
    }

    #[test]
    fn format_screen_list_output_handles_single_entry() {
        let output = format_screen_list_output(vec!["Screen 0: 800x600".to_string()]);
        assert_eq!(output, "Available screens:\n  Screen 0: 800x600");
    }

    #[test]
    fn run_cli_with_capture_uses_selected_output_and_format() {
        let output_path = PathBuf::from("custom.png");
        let args = Args {
            output: Some(output_path.clone()),
            format: CliFormat::Jpg,
            screen: Some(1),
            ..test_args()
        };
        let called = Cell::new(false);
        let path_for_assert = output_path.clone();

        let result =
            run_cli_with_capture_test(args, |actual_output, actual_format, _actual_screen| {
                called.set(true);
                assert_eq!(actual_output, Some(path_for_assert.clone()));
                assert!(matches!(actual_format, capture::Format::Jpg));
                Ok(output_path.clone())
            })
            .unwrap();

        assert_eq!(
            result,
            format!("Screenshot saved to: {}", output_path.display())
        );
        assert!(called.get());
    }

    #[test]
    fn run_cli_from_args_roundtrip_format() {
        assert!(matches!(
            capture::Format::from(CliFormat::Png),
            capture::Format::Png
        ));
        assert!(matches!(
            capture::Format::from(CliFormat::Bmp),
            capture::Format::Bmp
        ));
    }

    #[test]
    fn run_cli_with_capture_reports_capture_error() {
        let args = test_args();

        let result = run_cli_with_capture_test(args, |_, _, _| Err("capture failed".to_string()));
        assert_eq!(result, Err("capture failed".to_string()));
    }

    #[test]
    fn register_hotkey_with_returns_id_on_success() {
        use global_hotkey::hotkey::Code;

        let hotkey = HotKey::new(None, Code::PrintScreen);
        let expected_id = hotkey.id();
        let result = register_hotkey_with(|_| Ok::<(), io::Error>(()), hotkey, "PrintScreen");
        assert_eq!(result.unwrap(), expected_id);
    }

    #[test]
    fn register_hotkey_with_wraps_registration_error() {
        use global_hotkey::hotkey::Code;

        let hotkey = HotKey::new(None, Code::PrintScreen);
        let err = register_hotkey_with(
            |_| Err(io::Error::new(io::ErrorKind::AddrInUse, "already in use")),
            hotkey,
            "PrintScreen",
        )
        .unwrap_err();

        assert!(err.contains("PrintScreen"));
        assert!(err.contains("already in use"));
    }

    #[test]
    fn register_hotkey_with_wraps_custom_display_error() {
        use global_hotkey::hotkey::Code;

        struct FakeError;

        impl std::fmt::Display for FakeError {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "custom registration failure")
            }
        }

        let hotkey = HotKey::new(None, Code::PrintScreen);
        let err = register_hotkey_with(|_| Err(FakeError), hotkey, "PrintScreen").unwrap_err();

        assert!(err.contains("PrintScreen"));
        assert!(err.contains("custom registration failure"));
    }

    fn clipboard_spy(
        copied: &Cell<Option<(u32, u32)>>,
    ) -> impl Fn(image::RgbaImage) -> Result<(), String> + '_ {
        move |image| {
            assert!(copied.replace(Some(image.dimensions())).is_none());
            Ok(())
        }
    }

    fn selection_failure(error: &str) -> Result<(), String> {
        let copied = Cell::new(None);
        let result = run_selection_with_clipboard(|| Err(error.to_owned()), clipboard_spy(&copied));
        assert_eq!(copied.get(), None);
        result
    }

    #[test]
    fn run_selection_with_clipboard_copies_image() {
        let copied = Cell::new(None);
        run_selection_with_clipboard(|| Ok(image::RgbaImage::new(2, 3)), clipboard_spy(&copied))
            .unwrap();
        assert_eq!(copied.get(), Some((2, 3)));
    }

    #[test]
    fn run_selection_with_clipboard_returns_cancelled_error() {
        let result = selection_failure("Selection cancelled");
        assert_eq!(result, Err("Selection cancelled".to_string()));
    }

    #[test]
    fn run_selection_with_clipboard_wraps_non_cancelled_errors() {
        let result = selection_failure("boom");
        assert_eq!(result, Err("Selection error: boom".to_string()));
    }

    #[test]
    fn run_selection_with_clipboard_wraps_clipboard_errors() {
        let image = image::RgbaImage::new(2, 3);
        let result = run_selection_with_clipboard(
            || Ok(image.clone()),
            |_| Err("clipboard failed".to_string()),
        );
        assert_eq!(result, Err("clipboard failed".to_string()));
    }

    #[test]
    fn selection_stderr_message_omits_cancelled_errors() {
        assert_eq!(selection_stderr_message("Selection cancelled"), None);
    }

    #[test]
    fn selection_stderr_message_returns_non_cancelled_errors() {
        assert_eq!(
            selection_stderr_message("Selection error: boom"),
            Some("Selection error: boom".to_string())
        );
    }

    #[test]
    fn selection_stderr_message_preserves_plain_error_text() {
        assert_eq!(
            selection_stderr_message("clipboard failed"),
            Some("clipboard failed".to_string())
        );
    }

    #[test]
    fn selection_stderr_message_preserves_empty_error_text() {
        assert_eq!(selection_stderr_message(""), Some(String::new()));
    }

    #[test]
    fn write_error_line_appends_newline() {
        let mut buf = Vec::new();
        write_error_line(&mut buf, "Selection error: boom").unwrap();
        assert_eq!(String::from_utf8(buf).unwrap(), "Selection error: boom\n");
    }

    #[test]
    fn write_error_line_empty_message_writes_single_newline() {
        let mut buf = Vec::new();
        write_error_line(&mut buf, "").unwrap();
        assert_eq!(String::from_utf8(buf).unwrap(), "\n");
    }

    #[test]
    fn write_error_line_preserves_whitespace_message() {
        let mut buf = Vec::new();
        write_error_line(&mut buf, "  ").unwrap();
        assert_eq!(String::from_utf8(buf).unwrap(), "  \n");
    }

    #[test]
    fn open_log_file_appends_without_truncating_existing_content() {
        use std::io::Read;

        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir()
            .join(format!("rustshot_log_test_{unique}"))
            .join("rustshot.log");

        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"old\n").unwrap();

        {
            let mut file = open_log_file(&path).unwrap();
            file.write_all(b"new\n").unwrap();
        }

        let mut content = String::new();
        std::fs::File::open(&path)
            .unwrap()
            .read_to_string(&mut content)
            .unwrap();
        assert_eq!(content, "old\nnew\n");

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(path.parent().unwrap());
    }

    #[test]
    fn open_log_file_creates_missing_parent_directories() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!("rustshot_log_create_dir_{unique}"));
        let path = base.join("nested").join("rustshot.log");

        {
            let mut file = open_log_file(&path).unwrap();
            file.write_all(b"created\n").unwrap();
        }

        assert!(path.exists(), "log file should be created");
        assert!(path.parent().unwrap().is_dir(), "parent dir should exist");

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(path.parent().unwrap());
        let _ = std::fs::remove_dir(&base);
    }

    #[test]
    fn open_log_file_creates_new_empty_file() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!("rustshot_log_new_file_{unique}"));
        let path = base.join("rustshot.log");

        let file = open_log_file(&path).unwrap();
        drop(file);

        assert!(path.exists(), "new log file should exist");
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            0,
            "newly created log file should be empty"
        );

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&base);
    }

    #[test]
    fn open_log_file_returns_error_when_parent_path_is_blocked_by_file() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!("rustshot_log_blocked_parent_{unique}"));
        std::fs::write(&base, b"not a directory").unwrap();

        let path = base.join("nested").join("rustshot.log");
        let err = open_log_file(&path).unwrap_err();
        assert!(
            matches!(
                err.kind(),
                io::ErrorKind::AlreadyExists
                    | io::ErrorKind::NotADirectory
                    | io::ErrorKind::PermissionDenied
                    | io::ErrorKind::Other
            ),
            "unexpected error kind: {:?}",
            err.kind()
        );

        let _ = std::fs::remove_file(&base);
    }

    #[test]
    fn open_log_file_returns_error_when_target_path_is_directory() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("rustshot_log_dir_target_{unique}"));
        std::fs::create_dir_all(&path).unwrap();

        let err = open_log_file(&path).unwrap_err();
        assert!(
            matches!(
                err.kind(),
                io::ErrorKind::PermissionDenied
                    | io::ErrorKind::AlreadyExists
                    | io::ErrorKind::IsADirectory
                    | io::ErrorKind::Other
            ),
            "unexpected error kind: {:?}",
            err.kind()
        );

        let _ = std::fs::remove_dir(&path);
    }

    fn folder_spy(opened: &Cell<bool>) -> impl Fn(&Path) + '_ {
        move |_| assert!(!opened.replace(true), "folder was opened twice")
    }

    #[test]
    fn open_screenshots_folder_with_handlers_calls_open_on_create_success() {
        let created = Cell::new(false);
        let opened = Cell::new(false);

        open_screenshots_folder_with_handlers(
            |dir| {
                created.set(true);
                assert!(dir.ends_with("RustShot"));
                Ok(())
            },
            folder_spy(&opened),
        );

        assert!(created.get());
        assert!(opened.get());
    }

    #[test]
    fn open_screenshots_folder_with_handlers_skips_open_on_create_failure() {
        let created = Cell::new(false);
        let opened = Cell::new(false);

        open_screenshots_folder_with_handlers(
            |_| {
                created.set(true);
                Err("cannot create".to_string())
            },
            folder_spy(&opened),
        );

        assert!(created.get());
        assert!(!opened.get());
    }

    #[test]
    fn cli_parse_defaults_to_png_and_tray_mode() {
        let args = Args::parse_from(["rustshot"]);
        assert!(matches!(decide_app_mode(&args), AppMode::Tray));
        assert!(!should_run_cli_mode(&args));
        assert!(args.output.is_none());
        assert!(!args.list);
        assert!(matches!(args.format, CliFormat::Png));
    }

    #[test]
    fn cli_parse_flags_force_cli_mode() {
        let args = Args::parse_from(["rustshot", "--cli"]);
        assert!(matches!(decide_app_mode(&args), AppMode::Cli));
        assert!(should_run_cli_mode(&args));

        let args = Args::parse_from(["rustshot", "--list"]);
        assert!(matches!(decide_app_mode(&args), AppMode::Cli));
        assert!(should_run_cli_mode(&args));
    }

    #[test]
    fn cli_parse_select_mode() {
        let args = Args::parse_from(["rustshot", "--select"]);
        assert!(matches!(decide_app_mode(&args), AppMode::Selection));
    }

    #[test]
    fn cli_parse_output_and_screen_options() {
        let args = Args::parse_from(["rustshot", "--output", "shot.png", "--screen", "2"]);
        assert!(matches!(decide_app_mode(&args), AppMode::Cli));
        assert!(should_run_cli_mode(&args));
        assert_eq!(args.output, Some(PathBuf::from("shot.png")));
        assert_eq!(args.screen, Some(2));
    }

    #[test]
    fn cli_parse_screen_only_forces_cli_mode() {
        let args = Args::parse_from(["rustshot", "--screen", "1"]);
        assert!(matches!(decide_app_mode(&args), AppMode::Cli));
        assert!(should_run_cli_mode(&args));
    }

    #[test]
    fn cli_parse_non_default_format_forces_cli_mode() {
        let args = Args::parse_from(["rustshot", "--format", "bmp"]);
        assert!(matches!(decide_app_mode(&args), AppMode::Cli));
        assert!(should_run_cli_mode(&args));
    }

    // --- CliFormat conversion tests ---

    #[test]
    fn cli_format_from_png_gives_capture_png() {
        assert!(matches!(
            capture::Format::from(CliFormat::Png),
            capture::Format::Png
        ));
    }

    #[test]
    fn cli_format_from_jpg_gives_capture_jpg() {
        assert!(matches!(
            capture::Format::from(CliFormat::Jpg),
            capture::Format::Jpg
        ));
    }

    #[test]
    fn cli_format_from_bmp_gives_capture_bmp() {
        assert!(matches!(
            capture::Format::from(CliFormat::Bmp),
            capture::Format::Bmp
        ));
    }

    // --- autorun helper tests ---

    #[cfg(windows)]
    #[test]
    fn quoted_autorun_command_wraps_paths_in_quotes() {
        let command = quoted_autorun_command(Path::new(r"C:\Program Files\RustShot\rustshot.exe"));
        assert_eq!(command, r#""C:\Program Files\RustShot\rustshot.exe""#);
    }

    #[cfg(windows)]
    #[test]
    fn quoted_autorun_command_simple_path() {
        let command = quoted_autorun_command(Path::new(r"C:\rustshot.exe"));
        assert_eq!(command, r#""C:\rustshot.exe""#);
    }

    #[cfg(windows)]
    #[test]
    fn quoted_autorun_command_starts_and_ends_with_quote() {
        let command = quoted_autorun_command(Path::new(r"C:\app\test.exe"));
        assert!(command.starts_with('"'));
        assert!(command.ends_with('"'));
    }

    #[cfg(windows)]
    #[test]
    fn autorun_subkey_points_to_run_key() {
        assert_eq!(autorun_key(None), AUTORUN_SUBKEY);
        assert_eq!(autorun_key(Some(17)), "Software\\RustShotTestAutorun_17");
        assert!(AUTORUN_SUBKEY.contains("Run"));
        assert!(AUTORUN_SUBKEY.starts_with("Software\\"));
    }

    #[cfg(windows)]
    #[test]
    fn autorun_value_is_rustshot() {
        assert_eq!(AUTORUN_VALUE, "RustShot");
    }

    #[cfg(windows)]
    #[test]
    fn autorun_constants_produce_valid_wide_strings() {
        let subkey = settings::wide(AUTORUN_SUBKEY);
        let value = settings::wide(AUTORUN_VALUE);
        // Both should be null-terminated
        assert_eq!(*subkey.last().unwrap(), 0);
        assert_eq!(*value.last().unwrap(), 0);
        // Length should be string length + 1 (null)
        assert_eq!(subkey.len(), AUTORUN_SUBKEY.len() + 1);
        assert_eq!(value.len(), AUTORUN_VALUE.len() + 1);
    }

    #[test]
    fn cli_format_flag_present_detects_short_and_long_forms() {
        assert!(cli_format_flag_present_in(["rustshot", "--format", "png"]));
        assert!(cli_format_flag_present_in(["rustshot", "-f", "jpg"]));
        assert!(cli_format_flag_present_in(["rustshot", "--format=bmp"]));
        assert!(!cli_format_flag_present_in(["rustshot", "--cli"]));
    }

    #[test]
    fn cli_parse_attached_short_format_value() {
        let args = Args::try_parse_from(["rustshot", "-fjpg"]).unwrap();
        assert!(matches!(args.format, CliFormat::Jpg));
    }

    #[test]
    fn cli_format_flag_present_detects_attached_short_form() {
        assert!(cli_format_flag_present_in(["rustshot", "-fjpg"]));
        assert!(cli_format_flag_present_in(["rustshot", "-fpng"]));
    }

    #[test]
    fn cli_format_flag_present_ignores_hyphenated_output_values() {
        assert!(!cli_format_flag_present_in([
            "rustshot", "--output", "-foo.png",
        ]));
        assert!(!cli_format_flag_present_in([
            "rustshot",
            "-o",
            "-frames/shot.png",
        ]));
    }

    #[test]
    fn effective_cli_format_keeps_settings_format_for_hyphenated_output_values() {
        let settings = settings::Settings {
            default_format: "jpg".to_string(),
            ..settings::Settings::default()
        };
        let format_explicit = cli_format_flag_present_in(["rustshot", "--output", "-foo.png"]);

        assert!(matches!(
            effective_cli_format(CliFormat::Png, format_explicit, None, &settings),
            capture::Format::Jpg
        ));
    }

    #[test]
    fn should_run_cli_mode_with_attached_short_png_format() {
        let args = Args::try_parse_from(["rustshot", "-fpng"]).unwrap();
        let format_explicit = cli_format_flag_present_in(["rustshot", "-fpng"]);
        assert!(should_run_cli_mode_with_format_explicit(
            &args,
            format_explicit
        ));
    }

    #[test]
    fn settings_capture_format_defaults_to_png_for_unknown_value() {
        let settings = settings::Settings {
            default_format: "gif".to_string(),
            ..settings::Settings::default()
        };

        assert!(matches!(
            settings_capture_format(&settings),
            capture::Format::Png
        ));
    }

    #[test]
    fn settings_capture_format_maps_jpg_value() {
        let settings = settings::Settings {
            default_format: "jpg".to_string(),
            ..settings::Settings::default()
        };

        assert!(matches!(
            settings_capture_format(&settings),
            capture::Format::Jpg
        ));
    }

    #[test]
    fn settings_capture_format_maps_bmp_value() {
        let settings = settings::Settings {
            default_format: "bmp".to_string(),
            ..settings::Settings::default()
        };

        assert!(matches!(
            settings_capture_format(&settings),
            capture::Format::Bmp
        ));
    }

    #[test]
    fn effective_cli_format_uses_settings_when_flag_is_absent() {
        let settings = settings::Settings {
            default_format: "jpg".to_string(),
            ..settings::Settings::default()
        };

        assert!(matches!(
            effective_cli_format(CliFormat::Bmp, false, None, &settings),
            capture::Format::Jpg
        ));
    }

    #[test]
    fn effective_cli_format_prefers_explicit_cli_format_when_flag_is_present() {
        let settings = settings::Settings {
            default_format: "bmp".to_string(),
            ..settings::Settings::default()
        };

        assert!(matches!(
            effective_cli_format(CliFormat::Jpg, true, None, &settings),
            capture::Format::Jpg
        ));
    }

    #[test]
    fn should_run_cli_mode_with_format_explicit_true_for_explicit_png() {
        let args = test_args();
        assert!(should_run_cli_mode_with_format_explicit(&args, true));
    }

    #[test]
    fn cli_format_priority_is_explicit_flag_then_output_extension_then_settings() {
        for (explicit, output, saved, expected) in [
            (false, None, "bmp", "bmp"),
            (true, Some("shot.bmp"), "bmp", "jpg"),
            (false, Some("shot.bmp"), "jpg", "bmp"),
            (false, Some("shot"), "jpg", "jpg"),
        ] {
            let args = Args {
                cli: true,
                output: output.map(PathBuf::from),
                format: if explicit {
                    CliFormat::Jpg
                } else {
                    CliFormat::Png
                },
                ..test_args()
            };
            let settings = settings::Settings {
                default_format: saved.into(),
                ..settings::Settings::default()
            };
            let screens = Cell::new(0);
            let windows = Cell::new(0);
            run_cli_with_capture_using_settings(
                args,
                &settings,
                explicit,
                |actual_output, format, _screen| {
                    screens.set(screens.get() + 1);
                    assert_eq!(actual_output, output.map(PathBuf::from));
                    assert_eq!(format.extension(), expected);
                    Ok(actual_output.unwrap_or_else(|| PathBuf::from("shot.bmp")))
                },
                window_spy(&windows),
            )
            .unwrap();
            assert_eq!((screens.get(), windows.get()), (1, 0));
        }
    }

    #[test]
    fn run_cli_with_capture_using_settings_rejects_unsupported_output_extension_without_flag() {
        let args = Args {
            cli: true,
            output: Some(PathBuf::from("shot.gif")),
            ..test_args()
        };

        let (result, screens, windows) = run_capture_spies(args, false);
        assert_eq!((screens, windows), (0, 0));

        assert_eq!(
            result,
            Err("Unsupported output extension '.gif'. Use png, jpg, or bmp, or pass --format explicitly.".to_string())
        );
    }

    #[test]
    fn run_cli_with_capture_using_settings_explicit_format_allows_unsupported_extension() {
        let args = Args {
            cli: true,
            output: Some(PathBuf::from("shot.gif")),
            format: CliFormat::Bmp,
            ..test_args()
        };
        let called = Cell::new(false);

        let windows = Cell::new(0);
        run_cli_with_capture_using_settings(
            args,
            &settings::Settings::default(),
            true,
            |actual_output, actual_format, _screen| {
                called.set(true);
                assert_eq!(actual_output, Some(PathBuf::from("shot.gif")));
                assert!(matches!(actual_format, capture::Format::Bmp));
                Ok(PathBuf::from("shot.gif"))
            },
            window_spy(&windows),
        )
        .unwrap();
        assert_eq!(windows.get(), 0);

        assert!(called.get());
    }

    #[test]
    fn run_cli_with_capture_using_settings_propagates_capture_error() {
        let args = Args {
            cli: true,
            screen: Some(2),
            ..test_args()
        };

        let windows = Cell::new(0);
        let result = run_cli_with_capture_using_settings(
            args,
            &settings::Settings::default(),
            false,
            |_, _, actual_screen| {
                assert_eq!(actual_screen, Some(2));
                Err("capture boom".to_string())
            },
            window_spy(&windows),
        );
        assert_eq!(windows.get(), 0);

        assert_eq!(result, Err("capture boom".to_string()));
    }

    #[test]
    fn run_cli_with_capture_using_settings_list_skips_capture_and_window_handlers() {
        let args = Args {
            list: true,
            ..test_args()
        };

        assert_listing_skips_capture(args, false);
    }

    #[test]
    fn run_cli_with_capture_using_settings_list_skips_unsupported_output_extension_validation() {
        let args = Args {
            output: Some(PathBuf::from("listing.gif")),
            list: true,
            ..test_args()
        };

        assert_listing_skips_capture(args, false);
    }

    #[test]
    fn run_cli_with_capture_using_settings_list_takes_priority_over_window_mode() {
        let args = Args {
            output: Some(PathBuf::from("window.gif")),
            format: CliFormat::Bmp,
            screen: Some(3),
            list: true,
            window: true,
            ..test_args()
        };
        assert_listing_skips_capture(args, true);
    }

    #[test]
    fn run_cli_with_capture_using_settings_uses_window_handler_for_window_mode() {
        let args = Args {
            cli: true,
            output: Some(PathBuf::from("window-shot.bmp")),
            screen: Some(7),
            window: true,
            ..test_args()
        };
        let called = Cell::new(false);

        let screens = Cell::new(0);
        let result = run_cli_with_capture_using_settings(
            args,
            &settings::Settings {
                default_format: "bmp".to_string(),
                ..settings::Settings::default()
            },
            false,
            screen_spy(&screens),
            |actual_output, actual_format| {
                called.set(true);
                assert_eq!(actual_output, Some(PathBuf::from("window-shot.bmp")));
                assert!(matches!(actual_format, capture::Format::Bmp));
                Ok(PathBuf::from("window-shot.bmp"))
            },
        )
        .unwrap();
        assert_eq!(screens.get(), 0);

        assert!(called.get());
        assert_eq!(result, "Screenshot saved to: window-shot.bmp");
    }

    #[test]
    fn run_cli_with_capture_using_settings_propagates_window_error() {
        let args = Args {
            cli: true,
            output: Some(PathBuf::from("window-shot.png")),
            format: CliFormat::Jpg,
            screen: Some(5),
            window: true,
            ..test_args()
        };

        let screens = Cell::new(0);
        let result = run_cli_with_capture_using_settings(
            args,
            &settings::Settings::default(),
            true,
            screen_spy(&screens),
            |actual_output, actual_format| {
                assert_eq!(actual_output, Some(PathBuf::from("window-shot.png")));
                assert!(matches!(actual_format, capture::Format::Jpg));
                Err("window boom".to_string())
            },
        );
        assert_eq!(screens.get(), 0);

        assert_eq!(result, Err("window boom".to_string()));
    }

    #[test]
    fn open_screenshots_folder_at_with_handlers_uses_provided_dir() {
        let dir = PathBuf::from("/tmp/custom-shots");
        let create_called = Cell::new(false);
        let open_called = Cell::new(false);
        open_screenshots_folder_at_with_handlers(
            &dir,
            |actual_dir| {
                create_called.set(true);
                assert_eq!(actual_dir, dir.as_path());
                Ok(())
            },
            |actual_dir| {
                open_called.set(true);
                assert_eq!(actual_dir, dir.as_path());
            },
        );
        assert!(create_called.get());
        assert!(open_called.get());
    }

    #[test]
    fn open_screenshots_folder_at_with_handlers_skips_open_when_create_dir_fails() {
        let dir = PathBuf::from("/tmp/custom-shots");
        let open_called = Cell::new(false);

        open_screenshots_folder_at_with_handlers(
            &dir,
            |_| Err("mkdir failed".to_string()),
            folder_spy(&open_called),
        );

        assert!(!open_called.get());
    }

    #[test]
    fn cli_format_flag_present_ignores_similar_prefixes() {
        assert!(!cli_format_flag_present_in([
            "rustshot",
            "--formatting=png",
            "--formatter",
            "jpg"
        ]));
    }

    fn autorun_calls(enabled: bool) -> (bool, bool) {
        let set_called = Cell::new(false);
        let remove_called = Cell::new(false);
        sync_autorun_with_handlers(enabled, || set_called.set(true), || remove_called.set(true));
        (set_called.get(), remove_called.get())
    }

    #[test]
    fn sync_autorun_with_handlers_disables_when_auto_start_is_false() {
        assert_eq!(autorun_calls(false), (false, true));
    }

    #[test]
    fn sync_autorun_with_handlers_enables_when_auto_start_is_true() {
        assert_eq!(autorun_calls(true), (true, false));
    }

    // --- decide_app_mode additional tests ---

    #[test]
    fn decide_app_mode_output_some_gives_cli() {
        let args = Args {
            output: Some(PathBuf::from("x.png")),
            ..test_args()
        };
        assert!(matches!(decide_app_mode(&args), AppMode::Cli));
    }

    #[test]
    fn decide_app_mode_select_true_gives_selection() {
        let args = Args {
            select: true,
            ..test_args()
        };
        assert!(matches!(decide_app_mode(&args), AppMode::Selection));
    }

    #[test]
    fn decide_app_mode_cli_true_gives_cli() {
        let args = Args {
            cli: true,
            ..test_args()
        };
        assert!(matches!(decide_app_mode(&args), AppMode::Cli));
    }

    #[test]
    fn decide_app_mode_list_true_gives_cli() {
        let args = Args {
            list: true,
            ..test_args()
        };
        assert!(matches!(decide_app_mode(&args), AppMode::Cli));
    }

    #[test]
    fn decide_app_mode_all_false_gives_tray() {
        let args = test_args();
        assert!(matches!(decide_app_mode(&args), AppMode::Tray));
    }

    // --- run_cli_with_capture additional tests ---

    #[test]
    fn run_cli_with_capture_passes_screen_index_correctly() {
        let args = Args {
            output: Some(PathBuf::from("custom.png")),
            format: CliFormat::Jpg,
            screen: Some(1),
            ..test_args()
        };
        let called = Cell::new(false);
        run_cli_with_capture_test(args, |_output, _format, actual_screen| {
            called.set(true);
            assert_eq!(actual_screen, Some(1));
            Ok(PathBuf::from("custom.png"))
        })
        .unwrap();
        assert!(called.get());
    }

    #[test]
    fn run_cli_with_capture_screen_none_passes_none() {
        let args = test_args();
        let called = Cell::new(false);
        run_cli_with_capture_test(args, |_output, _format, actual_screen| {
            called.set(true);
            assert_eq!(actual_screen, None);
            Ok(PathBuf::from("shot.png"))
        })
        .unwrap();
        assert!(called.get());
    }

    #[test]
    fn run_cli_with_capture_bmp_format_is_forwarded() {
        let args = Args {
            format: CliFormat::Bmp,
            ..test_args()
        };
        let called = Cell::new(false);
        run_cli_with_capture_test(args, |_output, actual_format, _screen| {
            called.set(true);
            assert!(matches!(actual_format, capture::Format::Bmp));
            Ok(PathBuf::from("shot.bmp"))
        })
        .unwrap();
        assert!(called.get());
    }

    #[test]
    fn run_cli_with_capture_png_format_is_forwarded() {
        let args = test_args();
        let called = Cell::new(false);
        run_cli_with_capture_test(args, |_output, actual_format, _screen| {
            called.set(true);
            assert!(matches!(actual_format, capture::Format::Png));
            Ok(PathBuf::from("shot.png"))
        })
        .unwrap();
        assert!(called.get());
    }

    #[test]
    fn run_cli_with_capture_output_path_is_forwarded() {
        let output_path = PathBuf::from("my_screenshot.jpg");
        let args = Args {
            output: Some(output_path.clone()),
            format: CliFormat::Jpg,
            ..test_args()
        };
        let called = Cell::new(false);
        let expected = output_path.clone();
        run_cli_with_capture_test(args, |actual_output, _format, _screen| {
            called.set(true);
            assert_eq!(actual_output, Some(expected.clone()));
            Ok(output_path.clone())
        })
        .unwrap();
        assert!(called.get());
    }

    #[test]
    fn run_cli_with_capture_result_message_contains_path() {
        let args = test_args();
        let result =
            run_cli_with_capture_test(args, |_, _, _| Ok(PathBuf::from("my_output.png"))).unwrap();
        assert!(result.contains("my_output.png"));
        assert!(result.starts_with("Screenshot saved to:"));
    }

    #[test]
    fn listing_screens_skips_capture_even_for_an_out_of_range_screen() {
        let args = Args {
            list: true,
            screen: Some(usize::MAX),
            ..test_args()
        };
        assert_listing_skips_capture(args, true);
    }

    // --- run_selection_with_clipboard additional tests ---

    #[test]
    fn run_selection_with_clipboard_propagates_ok_from_clipboard() {
        let image = image::RgbaImage::new(10, 10);
        let result = run_selection_with_clipboard(|| Ok(image.clone()), |_img| Ok(()));
        assert!(result.is_ok());
    }

    #[test]
    fn run_selection_with_clipboard_forwards_image_dimensions() {
        let image = image::RgbaImage::new(640, 480);
        run_selection_with_clipboard(
            || Ok(image.clone()),
            |img| {
                assert_eq!(img.width(), 640);
                assert_eq!(img.height(), 480);
                Ok(())
            },
        )
        .unwrap();
    }

    #[test]
    fn run_selection_with_clipboard_selection_error_is_wrapped() {
        let result = selection_failure("network error");
        assert_eq!(result, Err("Selection error: network error".to_string()));
    }

    // --- open_screenshots_folder_with_handlers additional tests ---

    #[test]
    fn open_screenshots_folder_with_handlers_passes_correct_dir() {
        let opened = Cell::new(false);
        open_screenshots_folder_with_handlers(
            |_| Ok(()),
            |dir| {
                opened.set(true);
                assert_eq!(
                    dir.file_name().and_then(|n| n.to_str()),
                    Some("RustShot"),
                    "should open the RustShot folder"
                );
            },
        );
        assert!(opened.get());
    }

    #[test]
    fn open_screenshots_folder_with_handlers_create_dir_receives_rustshot_path() {
        let called = Cell::new(false);
        open_screenshots_folder_with_handlers(
            |dir| {
                called.set(true);
                assert!(dir.ends_with("RustShot"));
                Ok(())
            },
            |_| {},
        );
        assert!(called.get());
    }

    #[test]
    fn run_cli_with_capture_jpg_format_is_forwarded() {
        let args = Args {
            format: CliFormat::Jpg,
            ..test_args()
        };
        let called = Cell::new(false);
        run_cli_with_capture_test(args, |_output, actual_format, _screen| {
            called.set(true);
            assert!(matches!(actual_format, capture::Format::Jpg));
            Ok(PathBuf::from("shot.jpg"))
        })
        .unwrap();
        assert!(called.get());
    }

    #[test]
    fn run_cli_with_capture_result_starts_with_screenshot_saved() {
        let args = test_args();
        let result =
            run_cli_with_capture_test(args, |_, _, _| Ok(PathBuf::from("out.png"))).unwrap();
        assert!(result.starts_with("Screenshot saved to:"));
    }

    #[test]
    fn run_selection_with_clipboard_single_pixel_image() {
        let image = image::RgbaImage::new(1, 1);
        let result = run_selection_with_clipboard(|| Ok(image.clone()), |_| Ok(()));
        assert!(result.is_ok());
    }

    #[test]
    fn cli_parse_format_jpg_is_parsed() {
        let args = Args::parse_from(["rustshot", "--cli", "--format", "jpg"]);
        assert!(matches!(args.format, CliFormat::Jpg));
    }

    #[test]
    fn cli_parse_format_bmp_is_parsed() {
        let args = Args::parse_from(["rustshot", "--cli", "--format", "bmp"]);
        assert!(matches!(args.format, CliFormat::Bmp));
    }

    #[test]
    fn cli_parse_screen_zero_is_parsed() {
        let args = Args::parse_from(["rustshot", "--screen", "0"]);
        assert_eq!(args.screen, Some(0));
    }

    #[test]
    fn run_cli_with_capture_error_passthrough_preserves_message() {
        let args = test_args();
        let result = run_cli_with_capture_test(args, |_, _, _| Err("disk full".to_string()));
        assert_eq!(result.unwrap_err(), "disk full");
    }

    #[test]
    fn decide_app_mode_select_wins_over_cli() {
        // select=true takes priority even when cli=true
        let args = Args {
            cli: true,
            select: true,
            ..test_args()
        };
        assert!(matches!(decide_app_mode(&args), AppMode::Selection));
    }

    #[test]
    fn cli_short_flag_output() {
        let args = Args::parse_from(["rustshot", "-o", "snap.png"]);
        assert_eq!(args.output, Some(PathBuf::from("snap.png")));
    }

    #[test]
    fn cli_short_flag_format() {
        let args = Args::parse_from(["rustshot", "-f", "bmp"]);
        assert!(matches!(args.format, CliFormat::Bmp));
    }

    #[test]
    fn cli_short_flag_screen() {
        let args = Args::parse_from(["rustshot", "-s", "3"]);
        assert_eq!(args.screen, Some(3));
    }

    #[test]
    fn cli_short_flag_list() {
        let args = Args::parse_from(["rustshot", "-l"]);
        assert!(args.list);
    }

    #[test]
    fn run_cli_with_capture_result_message_display_format() {
        // Result should be "Screenshot saved to: <path>" with a space after the colon
        let args = test_args();
        let result =
            run_cli_with_capture_test(args, |_, _, _| Ok(PathBuf::from("test.png"))).unwrap();
        assert_eq!(result, "Screenshot saved to: test.png");
    }

    #[test]
    fn run_selection_with_clipboard_error_contains_selection_error_prefix() {
        let result = selection_failure("something bad");
        let err = result.unwrap_err();
        assert!(err.starts_with("Selection error:"));
        assert!(err.contains("something bad"));
    }

    #[test]
    fn run_selection_with_clipboard_clipboard_error_message_is_exact() {
        let image = image::RgbaImage::new(5, 5);
        let result =
            run_selection_with_clipboard(|| Ok(image.clone()), |_| Err("no clipboard".to_string()));
        assert_eq!(result.unwrap_err(), "no clipboard");
    }

    #[test]
    fn cli_format_clone_works() {
        let f = CliFormat::Jpg;
        let g = f.clone();
        assert!(matches!(g, CliFormat::Jpg));
    }

    #[test]
    fn cli_format_debug_repr_is_non_empty() {
        assert!(!format!("{:?}", CliFormat::Png).is_empty());
        assert!(!format!("{:?}", CliFormat::Jpg).is_empty());
        assert!(!format!("{:?}", CliFormat::Bmp).is_empty());
    }

    #[test]
    fn cli_parse_short_output_with_format() {
        let args = Args::parse_from(["rustshot", "-o", "out.jpg", "-f", "jpg"]);
        assert_eq!(args.output, Some(PathBuf::from("out.jpg")));
        assert!(matches!(args.format, CliFormat::Jpg));
    }

    #[test]
    fn run_cli_with_capture_capture_fn_called_exactly_once() {
        let call_count = Cell::new(0u32);
        let args = test_args();
        let _ = run_cli_with_capture_test(args, |_, _, _| {
            call_count.set(call_count.get() + 1);
            Ok(PathBuf::from("shot.png"))
        });
        assert_eq!(
            call_count.get(),
            1,
            "capture fn should be called exactly once"
        );
    }

    #[test]
    fn run_selection_with_clipboard_large_image() {
        let image = image::RgbaImage::new(1920, 1080);
        let result = run_selection_with_clipboard(
            || Ok(image.clone()),
            |img| {
                assert_eq!(img.width(), 1920);
                assert_eq!(img.height(), 1080);
                Ok(())
            },
        );
        assert!(result.is_ok());
    }

    #[test]
    fn cli_parse_screen_defaults_to_none() {
        let args = Args::parse_from(["rustshot"]);
        assert_eq!(args.screen, None);
    }

    #[test]
    fn decide_app_mode_select_overrides_output() {
        // select=true takes priority even when output is also set
        let args = Args {
            select: true,
            output: Some(PathBuf::from("x.png")),
            ..test_args()
        };
        assert!(matches!(decide_app_mode(&args), AppMode::Selection));
    }

    #[test]
    fn cli_parse_all_long_flags_combined() {
        let args = Args::parse_from([
            "rustshot", "--output", "out.bmp", "--format", "bmp", "--screen", "2", "--cli",
        ]);
        assert!(args.cli);
        assert_eq!(args.output, Some(PathBuf::from("out.bmp")));
        assert!(matches!(args.format, CliFormat::Bmp));
        assert_eq!(args.screen, Some(2));
    }

    #[test]
    fn listing_screens_takes_priority_over_an_explicit_cli_capture() {
        let args = Args {
            cli: true,
            list: true,
            output: Some(PathBuf::from("capture.png")),
            ..test_args()
        };
        assert_listing_skips_capture(args, true);
    }

    #[test]
    fn run_selection_with_clipboard_image_pixels_pass_through() {
        // Pixels in the image should arrive unchanged at the clipboard fn
        let mut img = image::RgbaImage::new(2, 2);
        img.put_pixel(0, 0, image::Rgba([1, 2, 3, 255]));
        let result = run_selection_with_clipboard(
            {
                let img = img.clone();
                move || Ok(img.clone())
            },
            |received| {
                assert_eq!(received.get_pixel(0, 0), &image::Rgba([1, 2, 3, 255]));
                Ok(())
            },
        );
        assert!(result.is_ok());
    }

    #[test]
    fn cli_parse_output_nested_path() {
        let args = Args::parse_from(["rustshot", "--output", "a/b/c.png"]);
        assert_eq!(args.output, Some(PathBuf::from("a/b/c.png")));
    }

    #[test]
    fn open_screenshots_folder_with_handlers_can_be_called_twice() {
        let open_count = Cell::new(0u32);
        open_screenshots_folder_with_handlers(
            |_| Ok(()),
            |_| {
                open_count.set(open_count.get() + 1);
            },
        );
        open_screenshots_folder_with_handlers(
            |_| Ok(()),
            |_| {
                open_count.set(open_count.get() + 1);
            },
        );
        assert_eq!(
            open_count.get(),
            2,
            "open_dir should be called once per invocation"
        );
    }

    // --- select_record flag tests ---

    #[test]
    fn decide_app_mode_select_record_true_gives_select_record() {
        let args = Args {
            select_record: true,
            ..test_args()
        };
        assert!(matches!(decide_app_mode(&args), AppMode::SelectRecord));
    }

    #[test]
    fn decide_app_mode_select_record_wins_over_cli() {
        let args = Args {
            cli: true,
            select_record: true,
            ..test_args()
        };
        assert!(matches!(decide_app_mode(&args), AppMode::SelectRecord));
    }

    #[test]
    fn decide_app_mode_select_record_wins_over_list() {
        let args = Args {
            list: true,
            select_record: true,
            ..test_args()
        };
        assert!(matches!(decide_app_mode(&args), AppMode::SelectRecord));
    }

    #[test]
    fn decide_app_mode_select_record_and_select_both_true_gives_select_record() {
        let args = Args {
            select: true,
            select_record: true,
            ..test_args()
        };
        assert!(matches!(decide_app_mode(&args), AppMode::SelectRecord));
    }

    #[test]
    fn should_run_cli_mode_is_false_for_select_record_only() {
        let args = Args {
            select_record: true,
            ..test_args()
        };
        assert!(!should_run_cli_mode(&args));
    }

    #[test]
    fn cli_parse_select_record_flag_is_parsed() {
        let args = Args::parse_from(["rustshot", "--select-record"]);
        assert!(args.select_record);
        assert!(!args.select);
        assert!(!args.cli);
    }

    #[test]
    fn cli_parse_select_record_and_format_combined() {
        let args = Args::parse_from(["rustshot", "--select-record", "--format", "jpg"]);
        assert!(args.select_record);
        assert!(matches!(args.format, CliFormat::Jpg));
    }

    #[test]
    fn decide_app_mode_select_record_with_output_gives_select_record() {
        // select_record takes priority even when output path is set
        let args = Args {
            output: Some(PathBuf::from("out.png")),
            select_record: true,
            ..test_args()
        };
        assert!(matches!(decide_app_mode(&args), AppMode::SelectRecord));
    }

    #[test]
    fn args_default_select_record_is_false() {
        let args = Args::parse_from(["rustshot"]);
        assert!(!args.select_record);
    }

    #[test]
    fn format_screen_list_output_three_entries() {
        let output = format_screen_list_output(vec![
            "Screen 0: 1920x1080".to_string(),
            "Screen 1: 2560x1440".to_string(),
            "Screen 2: 3840x2160".to_string(),
        ]);
        assert_eq!(output.lines().count(), 4); // header + 3 screens
        assert!(output.contains("Screen 2: 3840x2160"));
    }

    #[test]
    fn selection_stderr_message_whitespace_only_returns_some() {
        assert_eq!(selection_stderr_message("  "), Some("  ".to_string()));
    }

    #[test]
    fn should_run_cli_mode_false_when_no_flags() {
        let args = test_args();
        assert!(!should_run_cli_mode(&args));
    }

    #[test]
    fn should_run_cli_mode_true_when_all_cli_flags_set() {
        let args = Args {
            cli: true,
            output: Some(PathBuf::from("x.png")),
            list: true,
            ..test_args()
        };
        assert!(should_run_cli_mode(&args));
    }

    #[test]
    fn run_cli_with_capture_output_none_passes_none() {
        let args = Args {
            cli: true,
            ..test_args()
        };
        let called = Cell::new(false);
        run_cli_with_capture_test(args, |output, _, _| {
            called.set(true);
            assert!(output.is_none());
            Ok(PathBuf::from("shot.png"))
        })
        .unwrap();
        assert!(called.get());
    }

    #[test]
    fn run_selection_with_clipboard_cancelled_does_not_call_clipboard() {
        let copied = Cell::new(None);
        let result = run_selection_with_clipboard(
            || Err("Selection cancelled".into()),
            clipboard_spy(&copied),
        );
        assert_eq!(result, Err("Selection cancelled".to_string()));
        assert_eq!(copied.get(), None);
    }

    #[test]
    fn run_selection_with_clipboard_select_error_does_not_call_clipboard() {
        let copied = Cell::new(None);
        let result =
            run_selection_with_clipboard(|| Err("some error".into()), clipboard_spy(&copied));
        assert_eq!(result, Err("Selection error: some error".to_string()));
        assert_eq!(copied.get(), None);
    }

    #[test]
    fn cli_parse_version_flag_exists() {
        // --version should cause clap to exit with version info (we test it doesn't panic)
        let result = Args::try_parse_from(["rustshot", "--version"]);
        // clap returns an error (with kind DisplayVersion) for --version
        assert!(result.is_err());
    }

    #[test]
    fn cli_parse_help_flag_exists() {
        let result = Args::try_parse_from(["rustshot", "--help"]);
        assert!(result.is_err()); // clap exits with help
    }

    // --- window capture CLI tests ---

    #[test]
    fn cli_parse_window_flag_is_parsed() {
        let args = Args::parse_from(["rustshot", "--window"]);
        assert!(args.window);
    }

    #[test]
    fn cli_parse_window_short_flag() {
        let args = Args::parse_from(["rustshot", "-w"]);
        assert!(args.window);
    }

    #[test]
    fn args_default_window_is_false() {
        let args = Args::parse_from(["rustshot"]);
        assert!(!args.window);
    }

    #[test]
    fn should_run_cli_mode_is_true_for_window_flag() {
        let args = Args {
            window: true,
            ..test_args()
        };
        assert!(should_run_cli_mode(&args));
    }

    #[test]
    fn decide_app_mode_window_gives_cli() {
        let args = Args {
            window: true,
            ..test_args()
        };
        assert!(matches!(decide_app_mode(&args), AppMode::Cli));
    }

    #[test]
    fn run_cli_with_capture_window_flag_calls_window_fn() {
        let args = Args {
            window: true,
            ..test_args()
        };
        let (result, screens, windows) = run_capture_spies(args, true);
        assert_eq!((screens, windows), (0, 1));
        assert!(result.unwrap().contains("window.png"));
    }

    #[test]
    fn run_cli_with_capture_no_window_flag_calls_capture_fn() {
        let args = Args {
            cli: true,
            ..test_args()
        };
        let (result, screens, windows) = run_capture_spies(args, true);
        assert_eq!((screens, windows), (1, 0));
        assert!(result.unwrap().contains("screen.png"));
    }

    #[test]
    fn run_cli_with_capture_window_error_propagates() {
        let args = Args {
            window: true,
            ..test_args()
        };
        let screens = Cell::new(0);
        let result = run_cli_with_capture(args, screen_spy(&screens), |_, _| {
            Err("window not found".to_string())
        });
        assert_eq!(screens.get(), 0);
        assert_eq!(result.unwrap_err(), "window not found");
    }

    #[test]
    fn run_cli_with_capture_window_output_path_forwarded() {
        let args = Args {
            output: Some(PathBuf::from("custom_window.png")),
            format: CliFormat::Jpg,
            window: true,
            ..test_args()
        };
        let screens = Cell::new(0);
        let result = run_cli_with_capture(args, screen_spy(&screens), |output, format| {
            assert_eq!(output, Some(PathBuf::from("custom_window.png")));
            assert!(matches!(format, capture::Format::Jpg));
            Ok(PathBuf::from("custom_window.png"))
        })
        .unwrap();
        assert_eq!(screens.get(), 0);
        assert!(result.contains("custom_window.png"));
    }

    // --- should_run_cli_mode: window flag ---

    #[test]
    fn should_run_cli_mode_window_only_is_true() {
        let args = Args {
            window: true,
            ..test_args()
        };
        assert!(should_run_cli_mode(&args));
    }

    #[test]
    fn should_run_cli_mode_is_false_for_all_defaults() {
        let args = test_args();
        assert!(!should_run_cli_mode(&args));
    }

    #[test]
    fn should_run_cli_mode_is_false_for_select_record() {
        let args = Args {
            select_record: true,
            ..test_args()
        };
        assert!(!should_run_cli_mode(&args));
    }

    // --- decide_app_mode: select_record ---

    #[test]
    fn decide_app_mode_select_record_gives_select_record() {
        let args = Args {
            select_record: true,
            ..test_args()
        };
        assert!(matches!(decide_app_mode(&args), AppMode::SelectRecord));
    }

    #[test]
    fn decide_app_mode_window_flag_gives_cli() {
        let args = Args {
            window: true,
            ..test_args()
        };
        assert!(matches!(decide_app_mode(&args), AppMode::Cli));
    }

    // --- CliFormat trait tests ---

    #[test]
    fn cli_format_debug_repr_non_empty() {
        assert!(!format!("{:?}", CliFormat::Png).is_empty());
        assert!(!format!("{:?}", CliFormat::Jpg).is_empty());
        assert!(!format!("{:?}", CliFormat::Bmp).is_empty());
    }

    #[test]
    fn cli_format_clone_produces_equal_value() {
        let f = CliFormat::Jpg;
        assert_eq!(f.clone(), CliFormat::Jpg);
    }

    #[test]
    fn cli_format_partial_eq_works() {
        assert_eq!(CliFormat::Png, CliFormat::Png);
        assert_ne!(CliFormat::Png, CliFormat::Jpg);
        assert_ne!(CliFormat::Jpg, CliFormat::Bmp);
    }

    // --- run_cli_with_capture: window with different formats ---

    #[test]
    fn run_cli_with_capture_window_bmp_format() {
        let args = Args {
            format: CliFormat::Bmp,
            window: true,
            ..test_args()
        };
        let screens = Cell::new(0);
        let result = run_cli_with_capture(args, screen_spy(&screens), |_output, format| {
            assert!(matches!(format, capture::Format::Bmp));
            Ok(PathBuf::from("window.bmp"))
        })
        .unwrap();
        assert_eq!(screens.get(), 0);
        assert!(result.contains("window.bmp"));
    }

    #[test]
    fn run_cli_with_capture_window_none_output() {
        let args = Args {
            window: true,
            ..test_args()
        };
        let screens = Cell::new(0);
        let result = run_cli_with_capture(args, screen_spy(&screens), |output, _format| {
            assert!(output.is_none());
            Ok(PathBuf::from("auto_window.png"))
        })
        .unwrap();
        assert_eq!(screens.get(), 0);
        assert!(result.contains("auto_window.png"));
    }

    // --- run_cli_with_capture: list takes priority over window ---

    #[test]
    fn run_cli_with_capture_list_takes_priority_over_window() {
        let args = Args {
            list: true,
            window: true,
            ..test_args()
        };
        assert_listing_skips_capture(args, true);
    }

    // --- format_screen_list_output edge cases ---

    #[test]
    fn format_screen_list_output_three_short_entries() {
        let output =
            format_screen_list_output(vec!["A".to_string(), "B".to_string(), "C".to_string()]);
        assert_eq!(output, "Available screens:\n  A\n  B\n  C");
    }

    #[test]
    fn format_screen_list_output_entries_are_indented() {
        let output = format_screen_list_output(vec!["Screen 0: 800x600".to_string()]);
        assert!(output.contains("  Screen 0"));
    }

    // --- selection_stderr_message edge cases ---

    #[test]
    fn selection_stderr_message_exact_cancelled_string() {
        // Only exact match "Selection cancelled" should return None
        assert_eq!(selection_stderr_message("Selection cancelled"), None);
        assert!(selection_stderr_message("selection cancelled").is_some()); // case sensitive
        assert!(selection_stderr_message("Selection cancelled!").is_some()); // extra char
    }

    // --- open_screenshots_folder_with_handlers path ---

    #[test]
    fn open_screenshots_folder_with_handlers_passes_rustshot_dir() {
        let received_path = std::cell::RefCell::new(None::<PathBuf>);
        open_screenshots_folder_with_handlers(
            |_| Ok(()),
            |dir| {
                received_path.replace(Some(dir.to_path_buf()));
            },
        );
        let path = received_path.borrow();
        let path = path.as_ref().expect("open_dir should be called");
        assert_eq!(path.file_name().and_then(|n| n.to_str()), Some("RustShot"));
    }

    // --- CLI parse additional tests ---

    #[test]
    fn cli_parse_window_flag() {
        let args = Args::parse_from(["rustshot", "--window"]);
        assert!(args.window);
        assert!(should_run_cli_mode(&args));
    }

    #[test]
    fn cli_parse_short_window_flag() {
        let args = Args::parse_from(["rustshot", "-w"]);
        assert!(args.window);
    }

    #[test]
    fn cli_parse_format_jpg() {
        let args = Args::parse_from(["rustshot", "--format", "jpg"]);
        assert_eq!(args.format, CliFormat::Jpg);
    }

    #[test]
    fn cli_parse_short_output() {
        let args = Args::parse_from(["rustshot", "-o", "my_shot.png"]);
        assert_eq!(args.output, Some(PathBuf::from("my_shot.png")));
    }

    #[test]
    fn cli_parse_short_screen() {
        let args = Args::parse_from(["rustshot", "-s", "0"]);
        assert_eq!(args.screen, Some(0));
    }

    #[test]
    fn cli_parse_combined_flags() {
        let args = Args::parse_from([
            "rustshot", "--cli", "--format", "bmp", "--output", "out.bmp", "--screen", "1",
        ]);
        assert!(args.cli);
        assert_eq!(args.format, CliFormat::Bmp);
        assert_eq!(args.output, Some(PathBuf::from("out.bmp")));
        assert_eq!(args.screen, Some(1));
    }

    // --- run_selection_with_clipboard: clipboard error preserves message ---

    #[test]
    fn run_selection_with_clipboard_clipboard_error_message_preserved() {
        let img = image::RgbaImage::new(1, 1);
        let result =
            run_selection_with_clipboard(|| Ok(img.clone()), |_| Err("access denied".to_string()));
        assert_eq!(result.unwrap_err(), "access denied");
    }

    #[test]
    fn run_selection_with_clipboard_selection_error_wraps_message() {
        let result = selection_failure("X11 not available");
        assert_eq!(result.unwrap_err(), "Selection error: X11 not available");
    }

    // -------------------------------------------------------------------------
    // Opening the screenshots folder
    // -------------------------------------------------------------------------

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn opening_the_screenshot_folder_launches_the_file_manager() {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

        const FOLDER: &str = "/tmp/RustShot screenshots";
        const CHILD: &str = "RUSTSHOT_TEST_FILE_MANAGER";
        if std::env::var_os(CHILD).is_some() {
            open_screenshot_directory(Path::new(FOLDER));
            return;
        }

        // Give just the child a private PATH. Its file manager echoes the
        // directory back through the captured stdout pipe, without opening a GUI.
        let bin = std::env::temp_dir().join(format!("rustshot-manager-{}", std::process::id()));
        std::fs::DirBuilder::new().mode(0o700).create(&bin).unwrap();
        let manager = bin.join(FILE_MANAGER);
        std::fs::write(&manager, "#!/bin/sh\nprintf '%s\\n' \"$@\"\n").unwrap();
        std::fs::set_permissions(&manager, std::fs::Permissions::from_mode(0o700)).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tests::opening_the_screenshot_folder_launches_the_file_manager",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("PATH", &bin)
            .output();
        std::fs::remove_file(manager).unwrap();
        std::fs::remove_dir(bin).unwrap();
        let output = output.unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stdout).contains(FOLDER));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn screenshot_folder_opens_with_xdg_open() {
        let command = file_manager_command(std::path::Path::new("/tmp"));

        assert_eq!(command.get_program(), std::ffi::OsStr::new("xdg-open"));
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            vec![std::ffi::OsStr::new("/tmp")]
        );
    }

    // -------------------------------------------------------------------------
    // list_screens — smoke test
    // -------------------------------------------------------------------------

    #[test]
    fn list_screens_returns_vec() {
        let screens = capture::list_screens();
        // On CI (no display) this may be empty, but should not panic
        assert!(screens.len() <= 100, "unreasonable number of screens");
    }

    #[test]
    fn list_screens_entries_contain_screen_prefix() {
        let screens = capture::list_screens();
        for s in &screens {
            assert!(
                s.starts_with("Screen "),
                "each entry should start with 'Screen '"
            );
        }
    }

    // -------------------------------------------------------------------------
    // selection_stderr_message mutation killers
    // -------------------------------------------------------------------------

    #[test]
    fn selection_stderr_message_cancelled_is_exactly_none() {
        assert!(selection_stderr_message("Selection cancelled").is_none());
    }

    #[test]
    fn selection_stderr_message_similar_but_not_cancelled() {
        // "Selection cancelled" with extra space — should NOT be None
        assert!(selection_stderr_message("Selection cancelled ").is_some());
        assert!(selection_stderr_message("selection cancelled").is_some());
        assert!(selection_stderr_message("Cancelled").is_some());
    }

    // --- run_cli_with_capture: window with jpg and png formats ---

    #[test]
    fn run_cli_with_capture_window_jpg_format() {
        let args = Args {
            format: CliFormat::Jpg,
            window: true,
            ..test_args()
        };
        let screens = Cell::new(0);
        let result = run_cli_with_capture(args, screen_spy(&screens), |_output, format| {
            assert!(matches!(format, capture::Format::Jpg));
            Ok(PathBuf::from("window.jpg"))
        })
        .unwrap();
        assert_eq!(screens.get(), 0);
        assert!(result.contains("window.jpg"));
    }

    #[test]
    fn run_cli_with_capture_window_png_format() {
        let args = Args {
            window: true,
            ..test_args()
        };
        let screens = Cell::new(0);
        let result = run_cli_with_capture(args, screen_spy(&screens), |_output, format| {
            assert!(matches!(format, capture::Format::Png));
            Ok(PathBuf::from("window.png"))
        })
        .unwrap();
        assert_eq!(screens.get(), 0);
        assert!(result.contains("window.png"));
    }

    // --- decide_app_mode: window vs select_record precedence ---

    #[test]
    fn decide_app_mode_select_record_wins_over_window() {
        let args = Args {
            select_record: true,
            window: true,
            ..test_args()
        };
        assert!(matches!(decide_app_mode(&args), AppMode::SelectRecord));
    }

    #[test]
    fn decide_app_mode_select_wins_over_window() {
        let args = Args {
            select: true,
            window: true,
            ..test_args()
        };
        assert!(matches!(decide_app_mode(&args), AppMode::Selection));
    }

    // --- run_cli_with_capture: screen index forwarding ---

    #[test]
    fn run_cli_with_capture_screen_index_0_forwarded() {
        let args = Args {
            cli: true,
            screen: Some(0),
            ..test_args()
        };
        let called = Cell::new(false);
        run_cli_with_capture_test(args, |_, _, screen| {
            called.set(true);
            assert_eq!(screen, Some(0));
            Ok(PathBuf::from("shot.png"))
        })
        .unwrap();
        assert!(called.get());
    }

    #[test]
    fn run_cli_with_capture_screen_index_5_forwarded() {
        let args = Args {
            cli: true,
            screen: Some(5),
            ..test_args()
        };
        let called = Cell::new(false);
        run_cli_with_capture_test(args, |_, _, screen| {
            called.set(true);
            assert_eq!(screen, Some(5));
            Ok(PathBuf::from("shot.png"))
        })
        .unwrap();
        assert!(called.get());
    }

    // --- format_screen_list_output edge cases ---

    #[test]
    fn format_screen_list_output_special_characters() {
        let output = format_screen_list_output(vec!["Screen 0: 1920×1080 (Primary)".to_string()]);
        assert!(output.contains("1920×1080"));
        assert!(output.contains("(Primary)"));
    }

    #[test]
    fn format_screen_list_output_many_entries() {
        let entries: Vec<String> = (0..10)
            .map(|i| format!("Screen {}: 1920x1080", i))
            .collect();
        let output = format_screen_list_output(entries);
        assert_eq!(output.lines().count(), 11); // header + 10 screens
    }

    #[test]
    fn format_screen_list_output_preserves_entry_order() {
        let output = format_screen_list_output(vec![
            "first".to_string(),
            "second".to_string(),
            "third".to_string(),
        ]);
        let first_pos = output.find("first").unwrap();
        let second_pos = output.find("second").unwrap();
        let third_pos = output.find("third").unwrap();
        assert!(first_pos < second_pos);
        assert!(second_pos < third_pos);
    }

    // --- selection_stderr_message with long strings ---

    #[test]
    fn selection_stderr_message_long_error_returns_some() {
        let long_msg = "A".repeat(10000);
        let result = selection_stderr_message(&long_msg);
        assert_eq!(result, Some(long_msg));
    }

    #[test]
    fn selection_stderr_message_empty_string_returns_some() {
        assert_eq!(selection_stderr_message(""), Some("".to_string()));
    }

    // --- should_run_cli_mode: each flag in isolation ---

    #[test]
    fn should_run_cli_mode_only_screen_flag() {
        let args = Args {
            screen: Some(0),
            ..test_args()
        };
        assert!(should_run_cli_mode(&args));
    }

    #[test]
    fn should_run_cli_mode_only_output_flag() {
        let args = Args {
            output: Some(PathBuf::from("x.png")),
            ..test_args()
        };
        assert!(should_run_cli_mode(&args));
    }

    #[test]
    fn should_run_cli_mode_only_jpg_format() {
        let args = Args {
            format: CliFormat::Jpg,
            ..test_args()
        };
        assert!(should_run_cli_mode(&args));
    }

    #[test]
    fn should_run_cli_mode_only_bmp_format() {
        let args = Args {
            format: CliFormat::Bmp,
            ..test_args()
        };
        assert!(should_run_cli_mode(&args));
    }

    // --- CliFormat value_enum parsing ---

    #[test]
    fn cli_parse_invalid_format_is_error() {
        let result = Args::try_parse_from(["rustshot", "--format", "gif"]);
        assert!(result.is_err());
    }

    #[test]
    fn cli_parse_format_is_case_sensitive() {
        // clap value_enum is case-sensitive: "PNG" is invalid, only "png" works
        let result = Args::try_parse_from(["rustshot", "--format", "PNG"]);
        assert!(result.is_err());
    }

    // --- CliFormat conversion exhaustiveness ---

    #[test]
    fn cli_format_to_capture_format_all_variants() {
        let conversions: Vec<(CliFormat, &str)> = vec![
            (CliFormat::Png, "png"),
            (CliFormat::Jpg, "jpg"),
            (CliFormat::Bmp, "bmp"),
        ];
        for (cli_fmt, expected_ext) in conversions {
            let capture_fmt: capture::Format = cli_fmt.into();
            assert_eq!(capture_fmt.extension(), expected_ext);
        }
    }

    // --- run_selection_with_clipboard: image dimensions ---

    #[test]
    fn run_selection_with_clipboard_4k_image() {
        let image = image::RgbaImage::new(3840, 2160);
        let result = run_selection_with_clipboard(
            || Ok(image.clone()),
            |img| {
                assert_eq!(img.width(), 3840);
                assert_eq!(img.height(), 2160);
                Ok(())
            },
        );
        assert!(result.is_ok());
    }

    #[test]
    fn run_selection_with_clipboard_asymmetric_image() {
        let image = image::RgbaImage::new(100, 1);
        let result = run_selection_with_clipboard(
            || Ok(image.clone()),
            |img| {
                assert_eq!(img.width(), 100);
                assert_eq!(img.height(), 1);
                Ok(())
            },
        );
        assert!(result.is_ok());
    }

    // --- open_screenshots_folder_with_handlers: error message ---

    #[test]
    fn open_screenshots_folder_with_handlers_create_error_skips_open() {
        let open_called = Cell::new(false);
        open_screenshots_folder_with_handlers(
            |_| Err("permission denied".to_string()),
            folder_spy(&open_called),
        );
        assert!(
            !open_called.get(),
            "open_dir must not be called when create_dir fails"
        );
    }

    // --- run_cli_with_capture: error from window capture vs screen capture ---

    #[test]
    fn run_cli_with_capture_capture_error_preserves_exact_message() {
        let args = Args {
            cli: true,
            ..test_args()
        };
        let result = run_cli_with_capture_test(args, |_, _, _| {
            Err("Screen index 99 is out of range (0-1)".to_string())
        });
        assert_eq!(result.unwrap_err(), "Screen index 99 is out of range (0-1)");
    }

    #[test]
    fn run_cli_with_capture_window_error_preserves_exact_message() {
        let args = Args {
            window: true,
            ..test_args()
        };
        let screens = Cell::new(0);
        let result = run_cli_with_capture(args, screen_spy(&screens), |_, _| {
            Err("Active window capture is only supported on Windows".to_string())
        });
        assert_eq!(screens.get(), 0);
        assert_eq!(
            result.unwrap_err(),
            "Active window capture is only supported on Windows"
        );
    }

    // --- CLI arg defaults ---

    #[test]
    fn args_defaults_all_false_and_none() {
        let args = Args::parse_from(["rustshot"]);
        assert!(!args.cli);
        assert!(!args.select);
        assert!(!args.window);
        assert!(!args.list);
        assert!(!args.select_record);
        assert_eq!(args.output, None);
        assert_eq!(args.screen, None);
        assert_eq!(args.format, CliFormat::Png);
    }

    #[test]
    fn child_process_is_running_true_for_ok_none() {
        let running: Result<Option<()>, ()> = Ok(None);
        assert!(child_process_is_running(running));
    }

    #[test]
    fn child_process_is_running_false_for_finished_child() {
        let finished: Result<Option<()>, ()> = Ok(Some(()));
        assert!(!child_process_is_running(finished));
    }

    #[test]
    fn child_process_is_running_false_for_try_wait_error() {
        let errored: Result<Option<()>, ()> = Err(());
        assert!(!child_process_is_running(errored));
    }

    #[test]
    fn cli_parse_screen_large_value() {
        let args = Args::parse_from(["rustshot", "--screen", "999"]);
        assert_eq!(args.screen, Some(999));
    }

    // --- format_screen_list_output edge cases ---

    #[test]
    fn format_screen_list_output_single_entry() {
        let output = format_screen_list_output(vec!["Screen 0: 1920x1080".to_string()]);
        assert_eq!(output, "Available screens:\n  Screen 0: 1920x1080");
    }

    #[test]
    fn format_screen_list_output_three_entries_indented() {
        let output =
            format_screen_list_output(vec!["A".to_string(), "B".to_string(), "C".to_string()]);
        assert_eq!(output, "Available screens:\n  A\n  B\n  C");
    }

    // --- CliFormat conversion ---

    #[test]
    fn cli_format_into_capture_format_png() {
        let f: capture::Format = CliFormat::Png.into();
        assert!(matches!(f, capture::Format::Png));
    }

    #[test]
    fn cli_format_into_capture_format_jpg() {
        let f: capture::Format = CliFormat::Jpg.into();
        assert!(matches!(f, capture::Format::Jpg));
    }

    #[test]
    fn cli_format_into_capture_format_bmp() {
        let f: capture::Format = CliFormat::Bmp.into();
        assert!(matches!(f, capture::Format::Bmp));
    }

    // --- CliFormat Debug ---

    #[test]
    fn cli_format_debug_is_non_empty() {
        assert!(!format!("{:?}", CliFormat::Png).is_empty());
        assert!(!format!("{:?}", CliFormat::Jpg).is_empty());
        assert!(!format!("{:?}", CliFormat::Bmp).is_empty());
    }

    // --- CliFormat PartialEq ---

    #[test]
    fn cli_format_equality() {
        assert_eq!(CliFormat::Png, CliFormat::Png);
        assert_eq!(CliFormat::Jpg, CliFormat::Jpg);
        assert_eq!(CliFormat::Bmp, CliFormat::Bmp);
        assert_ne!(CliFormat::Png, CliFormat::Jpg);
        assert_ne!(CliFormat::Png, CliFormat::Bmp);
        assert_ne!(CliFormat::Jpg, CliFormat::Bmp);
    }

    // --- CliFormat Clone ---

    #[test]
    fn cli_format_clone() {
        let f = CliFormat::Jpg;
        let g = f.clone();
        assert_eq!(f, g);
    }

    // --- effective_cli_format edge cases ---

    #[test]
    fn effective_cli_format_explicit_png_overrides_jpg_settings() {
        let settings = settings::Settings {
            default_format: "jpg".to_string(),
            ..settings::Settings::default()
        };
        let result = effective_cli_format(CliFormat::Png, true, None, &settings);
        assert!(matches!(result, capture::Format::Png));
    }

    #[test]
    fn effective_cli_format_settings_bmp_used_when_not_explicit() {
        let settings = settings::Settings {
            default_format: "bmp".to_string(),
            ..settings::Settings::default()
        };
        let result = effective_cli_format(CliFormat::Png, false, None, &settings);
        assert!(matches!(result, capture::Format::Bmp));
    }

    // --- should_run_cli_mode_with_format_explicit ---

    #[test]
    fn should_run_cli_mode_with_format_explicit_false_and_no_flags() {
        let args = test_args();
        assert!(!should_run_cli_mode_with_format_explicit(&args, false));
    }

    #[test]
    fn should_run_cli_mode_with_format_explicit_true_triggers_cli() {
        let args = test_args();
        assert!(should_run_cli_mode_with_format_explicit(&args, true));
    }

    #[test]
    fn should_run_cli_mode_with_format_explicit_window_flag_triggers_cli() {
        let args = Args {
            window: true,
            ..test_args()
        };
        assert!(should_run_cli_mode_with_format_explicit(&args, false));
    }

    // --- cli_format_flag_present_in edge cases ---

    #[test]
    fn cli_format_flag_present_in_skips_first_arg() {
        // First argument is the program name, should be skipped
        assert!(!cli_format_flag_present_in(["--format"]));
    }

    #[test]
    fn cli_format_flag_present_in_format_equals_value() {
        assert!(cli_format_flag_present_in(["rustshot", "--format=png"]));
    }

    #[test]
    fn cli_format_flag_present_in_empty_args() {
        assert!(!cli_format_flag_present_in(Vec::<String>::new()));
    }

    // --- write_error_line edge cases ---

    #[test]
    fn write_error_line_with_special_chars() {
        let mut buf = Vec::new();
        write_error_line(&mut buf, "error: \"bad\" path\\n").unwrap();
        assert_eq!(String::from_utf8(buf).unwrap(), "error: \"bad\" path\\n\n");
    }

    // --- sync_autorun_with_handlers ---

    #[test]
    fn sync_autorun_with_handlers_calls_enable_when_true() {
        assert!(autorun_calls(true).0);
    }

    #[test]
    fn sync_autorun_with_handlers_calls_disable_when_false() {
        assert!(autorun_calls(false).1);
    }

    #[test]
    fn sync_autorun_with_handlers_does_not_call_disable_when_true() {
        assert!(!autorun_calls(true).1);
    }

    #[test]
    fn sync_autorun_with_handlers_does_not_call_enable_when_false() {
        assert!(!autorun_calls(false).0);
    }

    // -------------------------------------------------------------------------
    // format_from_extension tests
    // -------------------------------------------------------------------------

    #[test]
    fn format_from_extension_png_lowercase() {
        assert!(matches!(
            format_from_extension("png"),
            Some(capture::Format::Png)
        ));
    }

    #[test]
    fn format_from_extension_png_uppercase() {
        assert!(matches!(
            format_from_extension("PNG"),
            Some(capture::Format::Png)
        ));
    }

    #[test]
    fn format_from_extension_png_mixed_case() {
        assert!(matches!(
            format_from_extension("Png"),
            Some(capture::Format::Png)
        ));
    }

    #[test]
    fn format_from_extension_jpg_lowercase() {
        assert!(matches!(
            format_from_extension("jpg"),
            Some(capture::Format::Jpg)
        ));
    }

    #[test]
    fn format_from_extension_jpeg_lowercase() {
        assert!(matches!(
            format_from_extension("jpeg"),
            Some(capture::Format::Jpg)
        ));
    }

    #[test]
    fn format_from_extension_jpeg_uppercase() {
        assert!(matches!(
            format_from_extension("JPEG"),
            Some(capture::Format::Jpg)
        ));
    }

    #[test]
    fn format_from_extension_bmp_lowercase() {
        assert!(matches!(
            format_from_extension("bmp"),
            Some(capture::Format::Bmp)
        ));
    }

    #[test]
    fn format_from_extension_bmp_uppercase() {
        assert!(matches!(
            format_from_extension("BMP"),
            Some(capture::Format::Bmp)
        ));
    }

    #[test]
    fn format_from_extension_unknown_returns_none() {
        assert!(format_from_extension("gif").is_none());
        assert!(format_from_extension("webp").is_none());
        assert!(format_from_extension("tiff").is_none());
        assert!(format_from_extension("").is_none());
    }

    // -------------------------------------------------------------------------
    // output_extension tests
    // -------------------------------------------------------------------------

    #[test]
    fn output_extension_none_path() {
        assert!(output_extension(None).is_none());
    }

    #[test]
    fn output_extension_no_extension() {
        assert!(output_extension(Some(Path::new("/tmp/screenshot"))).is_none());
    }

    #[test]
    fn output_extension_png() {
        assert_eq!(
            output_extension(Some(Path::new("/tmp/shot.png"))),
            Some("png")
        );
    }

    #[test]
    fn output_extension_jpg() {
        assert_eq!(output_extension(Some(Path::new("file.jpg"))), Some("jpg"));
    }

    #[test]
    fn output_extension_dotfile_no_extension() {
        assert!(output_extension(Some(Path::new(".hidden"))).is_none());
    }

    // -------------------------------------------------------------------------
    // format_from_output_extension tests
    // -------------------------------------------------------------------------

    #[test]
    fn format_from_output_extension_none() {
        assert!(format_from_output_extension(None).is_none());
    }

    #[test]
    fn format_from_output_extension_png_path() {
        assert!(matches!(
            format_from_output_extension(Some(Path::new("shot.png"))),
            Some(capture::Format::Png)
        ));
    }

    #[test]
    fn format_from_output_extension_jpg_path() {
        assert!(matches!(
            format_from_output_extension(Some(Path::new("shot.JPG"))),
            Some(capture::Format::Jpg)
        ));
    }

    #[test]
    fn format_from_output_extension_jpeg_path() {
        assert!(matches!(
            format_from_output_extension(Some(Path::new("shot.JPEG"))),
            Some(capture::Format::Jpg)
        ));
    }

    #[test]
    fn format_from_output_extension_no_extension() {
        assert!(format_from_output_extension(Some(Path::new("/tmp/file"))).is_none());
    }

    #[test]
    fn format_from_output_extension_unknown_ext() {
        assert!(format_from_output_extension(Some(Path::new("file.gif"))).is_none());
    }

    // -------------------------------------------------------------------------
    // unsupported_output_extension tests
    // -------------------------------------------------------------------------

    #[test]
    fn unsupported_output_extension_none_returns_none() {
        assert!(unsupported_output_extension(None).is_none());
    }

    #[test]
    fn unsupported_output_extension_png_returns_none() {
        assert!(unsupported_output_extension(Some(Path::new("shot.png"))).is_none());
    }

    #[test]
    fn unsupported_output_extension_jpg_returns_none() {
        assert!(unsupported_output_extension(Some(Path::new("shot.jpg"))).is_none());
    }

    #[test]
    fn unsupported_output_extension_bmp_returns_none() {
        assert!(unsupported_output_extension(Some(Path::new("shot.bmp"))).is_none());
    }

    #[test]
    fn unsupported_output_extension_gif_returns_extension() {
        assert_eq!(
            unsupported_output_extension(Some(Path::new("shot.gif"))),
            Some("gif".to_string())
        );
    }

    #[test]
    fn unsupported_output_extension_webp_returns_extension() {
        assert_eq!(
            unsupported_output_extension(Some(Path::new("shot.webp"))),
            Some("webp".to_string())
        );
    }

    #[test]
    fn unsupported_output_extension_no_ext_returns_none() {
        assert!(unsupported_output_extension(Some(Path::new("/tmp/file"))).is_none());
    }

    // -------------------------------------------------------------------------
    // CliFormat derive trait tests (non-duplicate)
    // -------------------------------------------------------------------------

    #[test]
    fn cli_format_partial_eq_all_pairs_differ() {
        assert_ne!(CliFormat::Png, CliFormat::Jpg);
        assert_ne!(CliFormat::Jpg, CliFormat::Bmp);
        assert_ne!(CliFormat::Png, CliFormat::Bmp);
    }

    #[test]
    fn cli_format_eq_same_variant() {
        assert_eq!(CliFormat::Png, CliFormat::Png);
        assert_eq!(CliFormat::Jpg, CliFormat::Jpg);
        assert_eq!(CliFormat::Bmp, CliFormat::Bmp);
    }

    // -------------------------------------------------------------------------
    // settings_capture_format edge cases
    // -------------------------------------------------------------------------

    #[test]
    fn settings_capture_format_png_fallback_for_empty_string() {
        let settings = settings::Settings {
            default_format: String::new(),
            ..settings::Settings::default()
        };
        assert!(matches!(
            settings_capture_format(&settings),
            capture::Format::Png
        ));
    }

    #[test]
    fn settings_capture_format_png_fallback_for_uppercase() {
        let settings = settings::Settings {
            default_format: "JPG".to_string(),
            ..settings::Settings::default()
        };
        assert!(matches!(
            settings_capture_format(&settings),
            capture::Format::Png
        ));
    }

    // -------------------------------------------------------------------------
    // effective_cli_format edge cases
    // -------------------------------------------------------------------------

    #[test]
    fn effective_cli_format_explicit_bmp_overrides_settings_jpg() {
        let settings = settings::Settings {
            default_format: "jpg".to_string(),
            ..settings::Settings::default()
        };
        let result = effective_cli_format(CliFormat::Bmp, true, None, &settings);
        assert!(matches!(result, capture::Format::Bmp));
    }

    #[test]
    fn effective_cli_format_not_explicit_uses_settings_bmp() {
        let settings = settings::Settings {
            default_format: "bmp".to_string(),
            ..settings::Settings::default()
        };
        let result = effective_cli_format(CliFormat::Jpg, false, None, &settings);
        assert!(matches!(result, capture::Format::Bmp));
    }

    // -------------------------------------------------------------------------
    // selection_stderr_message edge case
    // -------------------------------------------------------------------------

    #[test]
    fn selection_stderr_message_non_cancelled_returns_exact_error() {
        let msg = selection_stderr_message("Something went wrong").unwrap();
        assert_eq!(msg, "Something went wrong");
    }

    // -------------------------------------------------------------------------
    // open_screenshots_folder_at_with_handlers edge case
    // -------------------------------------------------------------------------

    #[test]
    fn open_screenshots_folder_at_with_handlers_calls_both_on_success() {
        let created = Cell::new(false);
        let opened = Cell::new(false);
        let dir = std::env::temp_dir();
        open_screenshots_folder_at_with_handlers(
            &dir,
            |_| {
                created.set(true);
                Ok(())
            },
            |_| opened.set(true),
        );
        assert!(created.get());
        assert!(opened.get());
    }

    // -------------------------------------------------------------------------
    // cli_format_flag_present_in edge cases
    // -------------------------------------------------------------------------

    #[test]
    fn cli_format_flag_present_in_only_program_name_returns_false() {
        assert!(!cli_format_flag_present_in(["rustshot"]));
    }

    #[test]
    fn cli_format_flag_present_in_f_shorthand_with_value() {
        assert!(cli_format_flag_present_in(["rustshot", "-fbmp"]));
    }

    #[test]
    fn cli_format_flag_present_in_skips_value_after_output_flag() {
        // "--output png" should NOT treat "png" as a format flag
        assert!(!cli_format_flag_present_in(
            ["rustshot", "--output", "png",]
        ));
    }

    #[test]
    fn cli_format_flag_present_in_skips_value_after_o_flag() {
        assert!(!cli_format_flag_present_in(["rustshot", "-o", "--format",]));
    }

    #[test]
    fn cli_format_flag_present_in_skips_value_after_screen_flag() {
        assert!(!cli_format_flag_present_in(["rustshot", "--screen", "-f",]));
    }

    #[test]
    fn cli_format_flag_present_in_skips_value_after_s_flag() {
        assert!(!cli_format_flag_present_in(["rustshot", "-s", "--format",]));
    }

    #[test]
    fn cli_format_flag_present_in_format_after_skipped_value() {
        // The value after --output is skipped, then --format is detected
        assert!(cli_format_flag_present_in([
            "rustshot", "--output", "file.png", "--format", "bmp",
        ]));
    }

    #[test]
    fn cli_format_flag_present_in_format_equals_bmp() {
        assert!(cli_format_flag_present_in(["rustshot", "--format=bmp"]));
    }

    // -------------------------------------------------------------------------
    // effective_cli_format — output extension path
    // -------------------------------------------------------------------------

    #[test]
    fn effective_cli_format_output_jpg_overrides_settings_png() {
        let settings = settings::Settings::default(); // default_format = "png"
        let path = Path::new("screenshot.jpg");
        let result = effective_cli_format(CliFormat::Png, false, Some(path), &settings);
        assert!(matches!(result, capture::Format::Jpg));
    }

    #[test]
    fn effective_cli_format_output_bmp_overrides_settings_png() {
        let settings = settings::Settings::default();
        let path = Path::new("output.bmp");
        let result = effective_cli_format(CliFormat::Png, false, Some(path), &settings);
        assert!(matches!(result, capture::Format::Bmp));
    }

    #[test]
    fn effective_cli_format_explicit_flag_beats_output_extension() {
        let settings = settings::Settings::default();
        let path = Path::new("screenshot.jpg");
        // Explicit --format bmp should win over output extension .jpg
        let result = effective_cli_format(CliFormat::Bmp, true, Some(path), &settings);
        assert!(matches!(result, capture::Format::Bmp));
    }

    #[test]
    fn effective_cli_format_unknown_output_ext_falls_back_to_settings() {
        let settings = settings::Settings {
            default_format: "jpg".to_string(),
            ..settings::Settings::default()
        };
        let path = Path::new("file.webp"); // unsupported extension
        let result = effective_cli_format(CliFormat::Png, false, Some(path), &settings);
        // webp is not recognized, so falls back to settings (jpg)
        assert!(matches!(result, capture::Format::Jpg));
    }

    #[test]
    fn effective_cli_format_output_no_ext_falls_back_to_settings() {
        let settings = settings::Settings {
            default_format: "bmp".to_string(),
            ..settings::Settings::default()
        };
        let path = Path::new("screenshot");
        let result = effective_cli_format(CliFormat::Png, false, Some(path), &settings);
        assert!(matches!(result, capture::Format::Bmp));
    }

    // -------------------------------------------------------------------------
    // run_cli_with_capture_using_settings — unsupported ext with explicit format
    // -------------------------------------------------------------------------

    #[test]
    fn run_cli_with_capture_using_settings_allows_unsupported_ext_when_format_explicit() {
        let args = Args {
            cli: true,
            output: Some(PathBuf::from("shot.gif")),
            format: CliFormat::Bmp,
            window: true,
            ..test_args()
        };
        let called = Cell::new(false);
        let screens = Cell::new(0);
        let result = run_cli_with_capture_using_settings(
            args,
            &settings::Settings::default(),
            true, // format_explicit = true, so unsupported ext check is bypassed
            screen_spy(&screens),
            |_, actual_format| {
                called.set(true);
                assert!(matches!(actual_format, capture::Format::Bmp));
                Ok(PathBuf::from("shot.gif"))
            },
        );
        assert_eq!(screens.get(), 0);
        assert!(called.get());
        assert!(result.is_ok());
    }

    #[test]
    fn run_cli_with_capture_using_settings_window_error_message_contains_path() {
        let args = Args {
            cli: true,
            window: true,
            ..test_args()
        };
        let screens = Cell::new(0);
        let result = run_cli_with_capture_using_settings(
            args,
            &settings::Settings::default(),
            false,
            screen_spy(&screens),
            |_, _| Err("no foreground window".to_string()),
        );
        assert_eq!(screens.get(), 0);
        assert_eq!(result, Err("no foreground window".to_string()));
    }

    // -------------------------------------------------------------------------
    // child_process_is_running — exhaustive pattern coverage
    // -------------------------------------------------------------------------

    #[test]
    fn child_process_is_running_ok_some_means_exited() {
        assert!(!child_process_is_running(Ok::<Option<i32>, String>(Some(
            42
        ))));
    }

    // -------------------------------------------------------------------------
    // write_error_line — unicode content
    // -------------------------------------------------------------------------

    #[test]
    fn write_error_line_handles_unicode() {
        let mut buf = Vec::new();
        write_error_line(&mut buf, "ошибка 日本語").unwrap();
        let output = String::from_utf8(buf).unwrap();
        assert!(output.contains("ошибка"));
        assert!(output.contains("日本語"));
        assert!(output.ends_with('\n'));
    }

    // -------------------------------------------------------------------------
    // format_screen_list_output — large count
    // -------------------------------------------------------------------------

    #[test]
    fn format_screen_list_output_ten_entries_all_indented() {
        let entries: Vec<String> = (0..10).map(|i| format!("Screen {i}: 1920x1080")).collect();
        let output = format_screen_list_output(entries);
        let lines: Vec<&str> = output.lines().collect();
        assert_eq!(lines.len(), 11); // header + 10 entries
        for line in &lines[1..] {
            assert!(line.starts_with("  "));
        }
    }

    // -------------------------------------------------------------------------
    // should_run_cli_mode_with_format_explicit — window flag
    // -------------------------------------------------------------------------

    #[test]
    fn should_run_cli_mode_with_format_explicit_false_and_window_triggers_cli() {
        let args = Args {
            window: true,
            ..test_args()
        };
        assert!(should_run_cli_mode_with_format_explicit(&args, false));
    }

    // -------------------------------------------------------------------------
    // decide_app_mode — select_record
    // -------------------------------------------------------------------------

    #[test]
    fn decide_app_mode_select_record_is_select_record() {
        let args = Args {
            select_record: true,
            ..test_args()
        };
        assert!(matches!(decide_app_mode(&args), AppMode::SelectRecord));
    }

    // -------------------------------------------------------------------------
    // run_cli_with_capture_using_settings — window mode uses output extension
    // -------------------------------------------------------------------------

    #[test]
    fn run_cli_with_capture_using_settings_window_mode_uses_output_extension() {
        let args = Args {
            cli: true,
            output: Some(PathBuf::from("capture.jpg")),
            window: true,
            ..test_args()
        };
        let called = Cell::new(false);
        let screens = Cell::new(0);
        let result = run_cli_with_capture_using_settings(
            args,
            &settings::Settings::default(),
            false, // not explicit — will use output extension
            screen_spy(&screens),
            |_, actual_format| {
                called.set(true);
                // output is "capture.jpg" → format_from_output_extension → Jpg
                assert!(matches!(actual_format, capture::Format::Jpg));
                Ok(PathBuf::from("capture.jpg"))
            },
        );
        assert_eq!(screens.get(), 0);
        assert!(called.get());
        assert!(result.is_ok());
    }

    // -------------------------------------------------------------------------
    // cli_format_flag_present_in — double flags
    // -------------------------------------------------------------------------

    #[test]
    fn cli_format_flag_present_in_format_after_output_with_value() {
        // --output takes a value, then --format appears
        assert!(cli_format_flag_present_in([
            "rustshot", "--output", "file.png", "--format", "bmp"
        ]));
    }

    #[test]
    fn cli_format_flag_present_in_no_format_with_multiple_flags() {
        assert!(!cli_format_flag_present_in([
            "rustshot", "--cli", "--list", "--window",
        ]));
    }

    // -------------------------------------------------------------------------
    // Args::parse_from — combined flags
    // -------------------------------------------------------------------------

    #[test]
    fn cli_parse_all_flags_at_once() {
        let args = Args::parse_from([
            "rustshot", "--cli", "--output", "out.bmp", "--format", "bmp", "--screen", "0",
        ]);
        assert!(args.cli);
        assert_eq!(args.output, Some(PathBuf::from("out.bmp")));
        assert!(matches!(args.format, CliFormat::Bmp));
        assert_eq!(args.screen, Some(0));
    }

    // -------------------------------------------------------------------------
    // selection_stderr_message — whitespace-only error
    // -------------------------------------------------------------------------

    #[test]
    fn selection_stderr_message_whitespace_returns_some() {
        assert_eq!(selection_stderr_message("   "), Some("   ".to_string()));
    }

    // -------------------------------------------------------------------------
    // sync_autorun_with_handlers — verify mutual exclusivity
    // -------------------------------------------------------------------------

    #[test]
    fn sync_autorun_with_handlers_enable_and_disable_are_mutually_exclusive() {
        let enable_count = Cell::new(0u32);
        let disable_count = Cell::new(0u32);
        let enable = || enable_count.set(enable_count.get() + 1);
        let disable = || disable_count.set(disable_count.get() + 1);

        sync_autorun_with_handlers(true, enable, disable);
        assert_eq!((enable_count.get(), disable_count.get()), (1, 0));
        sync_autorun_with_handlers(false, enable, disable);
        assert_eq!((enable_count.get(), disable_count.get()), (1, 1));
    }

    // The global logger can only be installed once, so each log assertion
    // runs in its own process with a private file.
    fn run_log_test() -> bool {
        #[cfg(target_os = "linux")]
        {
            desktop_test::run_in_session("tty")
        }
        #[cfg(windows)]
        if child_mode().is_none() {
            run_startup_child("--log");
            return false;
        }
        #[cfg(not(target_os = "linux"))]
        true
    }

    fn collect_test_log(action: impl FnOnce()) -> String {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rustshot.log");
        init_logging(dir.path()); // An invalid destination must not prevent a later retry.
        init_logging(&path);
        action();
        log::logger().flush();
        std::fs::read_to_string(path).unwrap()
    }

    #[test]
    fn test_logging_error_reporting_and_invalid_directory_open() {
        if !run_log_test() {
            return;
        }
        let logged = collect_test_log(|| {
            report_child_process_error("child failed to save");
            report_selection_result(Ok(()));
            report_selection_result(Err("Selection cancelled".into()));
            report_selection_result(Err("Selection error: missing screen".into()));
            open_screenshot_directory(Path::new("C:\\invalid\0directory"));
            let mut app = test_tray();
            app.install_tray(Err(io::Error::other("no tray service").into()));
            assert!(app._tray.is_none());
            let (done, saved) = std::sync::mpsc::channel();
            assert!(app.save_worker.enqueue(move || done.send(()).unwrap()));
            app.shutdown(|_| Err("access denied".into()));
            assert_eq!(saved.try_recv(), Ok(()));
        });
        assert!(logged.contains("child failed to save"), "{logged}");
        assert!(
            logged.contains("Selection error: missing screen"),
            "{logged}"
        );
        assert!(!logged.contains("Selection cancelled"), "{logged}");
        assert!(
            logged.contains("Failed to create tray icon: no tray service"),
            "{logged}"
        );
        assert!(
            logged.contains("Failed to stop child processes: access denied"),
            "{logged}"
        );
        #[cfg(windows)]
        assert!(
            logged.contains("Directory path contains a NUL character"),
            "{logged}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn test_autorun_in_temp_registry_key_roundtrip() {
        use windows::core::PCWSTR;
        use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
        use windows::Win32::System::Registry::{
            RegDeleteKeyW, RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_SZ,
        };

        let key = AUTORUN_KEY.as_str();
        assert_ne!(key, AUTORUN_SUBKEY);
        let subkey = settings::wide(key);
        let value = settings::wide(AUTORUN_VALUE);
        let read = || {
            let mut data = vec![0u16; 32768];
            let mut bytes = std::mem::size_of_val(data.as_slice()) as u32;
            // SAFETY: Names are NUL-terminated and the byte count matches the buffer.
            let status = unsafe {
                RegGetValueW(
                    HKEY_CURRENT_USER,
                    PCWSTR(subkey.as_ptr()),
                    PCWSTR(value.as_ptr()),
                    RRF_RT_REG_SZ,
                    None,
                    Some(data.as_mut_ptr().cast()),
                    Some(&mut bytes),
                )
            };
            data.truncate(bytes as usize / 2);
            (status, data)
        };
        setup_autorun_in_key(key, AUTORUN_VALUE, Err(io::ErrorKind::NotFound.into()));
        let missing = read().0;
        sync_autorun(true);
        let written = read();
        sync_autorun(false);
        let removed = read().0;
        // SAFETY: Only delete the process-specific test key.
        unsafe {
            let _ = RegDeleteKeyW(HKEY_CURRENT_USER, PCWSTR(subkey.as_ptr()));
        }
        assert_eq!(missing, ERROR_FILE_NOT_FOUND);
        let expected = format!("\"{}\"", std::env::current_exe().unwrap().display());
        assert_eq!(written, (ERROR_SUCCESS, settings::wide(&expected)));
        assert_eq!(removed, ERROR_FILE_NOT_FOUND);
    }

    fn disconnected_worker() -> SaveWorker {
        let (sender, receiver) = std::sync::mpsc::sync_channel::<SaveJob>(1);
        drop(receiver);
        SaveWorker {
            sender: Some(sender),
            join: None,
        }
    }

    #[test]
    fn active_window_capture_still_copies_when_worker_has_disconnected() {
        let mut worker = disconnected_worker();
        let mut copied = Vec::new();
        let (report, saved) = std::sync::mpsc::channel();
        for (width, expected) in [(1, false), (2, true)] {
            let report = report.clone();
            let accepted = handle_window_capture_with(
                &mut worker,
                settings::Settings::default(),
                || Ok(image::RgbaImage::new(width, 1)),
                |image| {
                    copied.push(image.width());
                    Ok(())
                },
                move |image, _, _| {
                    report.send(image.width()).unwrap();
                    Ok(PathBuf::from("window.png"))
                },
            );
            assert_eq!(accepted, expected);
            worker.shutdown();
        }
        assert_eq!(copied, [1, 2]);
        assert_eq!(saved.try_iter().collect::<Vec<_>>(), [2]);
    }

    #[test]
    fn active_window_capture_copies_pixels_before_background_save() {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };
        let copied = Arc::new(AtomicBool::new(false));
        let saved = Arc::new(AtomicBool::new(false));
        let saved_copy = saved.clone();
        let copied_for_save = copied.clone();
        let expected =
            image::RgbaImage::from_raw(2, 1, vec![10, 20, 30, 255, 40, 50, 60, 255]).unwrap();
        let expected_for_save = expected.clone();
        let caller = std::thread::current().id();
        let mut worker = SaveWorker::default();
        let accepted = handle_window_capture_with(
            &mut worker,
            settings::Settings {
                screenshots_dir: "my captures".into(),
                default_format: "jpg".into(),
                ..Default::default()
            },
            || Ok(expected.clone()),
            |image| {
                assert_eq!(std::thread::current().id(), caller);
                assert_eq!(image, &expected);
                copied.store(true, Ordering::SeqCst);
                Ok(())
            },
            move |image, format, directory| {
                assert_ne!(std::thread::current().id(), caller);
                assert!(matches!(format, capture::Format::Jpg));
                assert_eq!(directory, Path::new("my captures"));
                assert!(copied_for_save.load(Ordering::SeqCst));
                assert_eq!(image, &expected_for_save);
                saved_copy.store(true, Ordering::SeqCst);
                Ok(directory.join("window.jpg"))
            },
        );
        assert!(accepted);
        let copied_before_return = copied.load(Ordering::SeqCst);
        worker.shutdown();
        assert!(
            copied_before_return,
            "Alt+PrintScreen must copy without waiting for disk encoding"
        );
        assert!(saved.load(Ordering::SeqCst));
    }

    #[test]
    fn active_window_capture_keeps_clipboard_image_when_saving_fails() {
        let copied = Cell::new(false);
        let mut worker = SaveWorker::default();
        let accepted = handle_window_capture_with(
            &mut worker,
            settings::Settings::default(),
            || Ok(image::RgbaImage::new(1, 1)),
            |_| {
                copied.set(true);
                Ok(())
            },
            |_, _, _| Err("disk full".into()),
        );
        assert!(accepted);
        worker.shutdown();
        assert!(copied.get());
    }

    #[test]
    fn active_window_capture_still_saves_if_clipboard_is_unavailable() {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };
        let copied = Cell::new(false);
        let saved = Arc::new(AtomicBool::new(false));
        let saved_copy = saved.clone();
        let mut worker = SaveWorker::default();
        let accepted = handle_window_capture_with(
            &mut worker,
            settings::Settings::default(),
            || Ok(image::RgbaImage::new(1, 1)),
            |_| {
                copied.set(true);
                Err("clipboard is locked".into())
            },
            move |_, _, _| {
                saved_copy.store(true, Ordering::SeqCst);
                Ok(PathBuf::from("saved.png"))
            },
        );
        assert!(accepted);
        worker.shutdown();
        assert!(copied.get());
        assert!(saved.load(Ordering::SeqCst));
    }

    fn check_window_capture_outcomes() {
        for (capture_ok, copy_ok, save_ok) in [
            (false, false, false),
            (true, true, true),
            (true, true, false),
            (true, false, true),
        ] {
            let copied = Cell::new(false);
            let (sender, saved) = std::sync::mpsc::channel();
            let mut worker = SaveWorker::default();
            let accepted = handle_window_capture_with(
                &mut worker,
                settings::Settings::default(),
                || {
                    capture_ok
                        .then(|| image::RgbaImage::new(2, 2))
                        .ok_or_else(|| "no window".into())
                },
                |image| {
                    assert_eq!(image.dimensions(), (2, 2));
                    copied.set(true);
                    copy_ok
                        .then_some(())
                        .ok_or_else(|| "clipboard is locked".into())
                },
                move |image, _, _| {
                    sender.send(image.dimensions()).unwrap();
                    save_ok
                        .then(|| PathBuf::from("saved.png"))
                        .ok_or_else(|| "disk full".into())
                },
            );
            assert_eq!(copied.get(), capture_ok);
            assert_eq!(accepted, capture_ok);
            worker.shutdown();
            assert_eq!(saved.try_recv().ok(), capture_ok.then_some((2, 2)));
        }
    }

    #[test]
    fn window_capture_only_copies_and_saves_successful_captures() {
        check_window_capture_outcomes();
    }

    #[cfg(any(target_os = "linux", windows))]
    #[test]
    fn window_capture_logs_clipboard_errors_and_disk_failures_separately() {
        if !run_log_test() {
            return;
        }
        let log = collect_test_log(check_window_capture_outcomes);
        assert!(
            log.contains("Window clipboard error: clipboard is locked"),
            "{log}"
        );
        assert!(log.contains("Window capture error: disk full"), "{log}");
        assert!(log.contains("Window capture error: no window"), "{log}");
        assert_eq!(
            log.matches("Window screenshot saved to: saved.png").count(),
            2
        );
    }

    #[test]
    fn selection_only_spawns_when_the_slot_is_idle_and_the_executable_resolves() {
        for case in 0..6 {
            let mut slot = matches!(case, 0 | 1 | 5).then_some(10u32);
            let checked = Cell::new(false);
            let resolved = Cell::new(false);
            let spawned = Cell::new(false);
            spawn_selection_if_idle_with(
                &mut slot,
                |child| {
                    checked.set(true);
                    assert_eq!(*child, 10);
                    match case {
                        0 => Ok(None),
                        1 => Err(io::Error::other("wait failed")),
                        _ => Ok(Some(0u32)),
                    }
                },
                || {
                    resolved.set(true);
                    if case == 2 {
                        Err(io::Error::other("no exe"))
                    } else {
                        Ok(PathBuf::from("rustshot"))
                    }
                },
                |exe| {
                    spawned.set(true);
                    assert_eq!(exe, Path::new("rustshot"));
                    (case != 3).then_some(42)
                },
            );
            assert_eq!(checked.get(), matches!(case, 0 | 1 | 5));
            assert_eq!(resolved.get(), case >= 2);
            assert_eq!(spawned.get(), case >= 3);
            assert_eq!(
                slot,
                match case {
                    0 | 1 => Some(10),
                    2 | 3 => None,
                    _ => Some(42),
                }
            );
        }
    }

    #[test]
    fn recording_toggle_stops_the_running_child_or_launches_a_replacement() {
        for case in 0..7 {
            let mut slot = matches!(case, 0 | 1 | 2 | 6).then_some(9u32);
            let checked = Cell::new(false);
            let resolved = Cell::new(false);
            let spawned = Cell::new(false);
            let (sender, stopped) = std::sync::mpsc::channel();
            let handle = toggle_recording_child_with(
                &mut slot,
                |child| {
                    checked.set(true);
                    assert_eq!(*child, 9);
                    match case {
                        0 | 1 => Ok(None),
                        2 => Err(io::Error::other("wait failed")),
                        _ => Ok(Some(0u32)),
                    }
                },
                move |running| {
                    sender.send(running).unwrap();
                    if case == 0 {
                        Ok(())
                    } else {
                        Err("stop failed".into())
                    }
                },
                || {
                    resolved.set(true);
                    if case == 3 {
                        Err(io::Error::other("no exe"))
                    } else {
                        Ok(PathBuf::from("rustshot"))
                    }
                },
                |exe| {
                    spawned.set(true);
                    assert_eq!(exe, Path::new("rustshot"));
                    if case == 4 {
                        Err(io::Error::other("spawn failed"))
                    } else {
                        Ok(99)
                    }
                },
            );
            assert_eq!(checked.get(), matches!(case, 0 | 1 | 2 | 6));
            assert_eq!(resolved.get(), case >= 3);
            assert_eq!(spawned.get(), case >= 4);
            assert_eq!(handle.is_some(), case <= 1);
            if let Some(worker) = handle {
                worker.join().unwrap();
            }
            assert_eq!(stopped.try_recv().ok(), (case <= 1).then_some(9));
            assert_eq!(
                slot,
                match case {
                    2 => Some(9),
                    5 | 6 => Some(99),
                    _ => None,
                }
            );
        }
    }

    // The test monitor uses a null Windows handle. No device is opened.
    #[cfg(windows)]
    #[test]
    fn recording_target_preserves_monitor_origin_and_local_region() {
        let screen = screenshots::Screen::new(&screenshots::display_info::DisplayInfo {
            id: 2,
            name: "DISPLAY2".into(),
            friendly_name: "Left monitor".into(),
            raw_handle: Default::default(),
            x: -1920,
            y: 120,
            width: 1920,
            height: 1080,
            width_mm: 0,
            height_mm: 0,
            rotation: 0.0,
            scale_factor: 1.5,
            frequency: 60.0,
            is_primary: false,
            is_builtin: false,
        });
        let region = selection::Region {
            physical_x: 20,
            physical_y: 40,
            physical_width: 640,
            physical_height: 480,
        };
        assert_eq!(recording_target((screen, region)), ((-1920, 120), region));
    }

    #[cfg(any(target_os = "linux", windows))]
    #[test]
    fn recording_logs_monitor_coordinates_only_after_selection_succeeds() {
        if !run_log_test() {
            return;
        }
        let logged = collect_test_log(check_recording_paths);
        assert_eq!(
            logged.matches("Starting recording at (-1920, 10)").count(),
            3,
            "{logged}"
        );
        assert!(
            logged.contains("Failed to start recording: encoder init failed"),
            "{logged}"
        );
        assert!(logged.contains("Recording saved to: out.mp4"), "{logged}");
        assert!(
            logged.contains("Recording error: finalize failed"),
            "{logged}"
        );
        assert!(!logged.contains("Selection cancelled"), "{logged}");
    }

    #[test]
    fn test_run_select_record_with_all_branches() {
        check_recording_paths();
    }

    fn check_recording_paths() {
        let valid_settings = settings::Settings::default();
        let invalid_fps_settings = settings::Settings {
            recording_fps: 0,
            ..valid_settings.clone()
        };
        let sample_region = selection::Region {
            physical_x: 0,
            physical_y: 0,
            physical_width: 64,
            physical_height: 64,
        };

        for case in 0..8 {
            // Hold the writer until the session ends so the monitor cannot
            // accidentally observe EOF while the test is selecting a region.
            let (reader, _writer) = io::pipe().unwrap();
            let selected = Cell::new(false);
            let started = Cell::new(false);
            let finalized = Cell::new(false);
            let s = if case == 1 {
                &invalid_fps_settings
            } else {
                &valid_settings
            };
            let result = run_select_record_with(
                || {
                    if case == 0 {
                        Err("listen failed".to_string())
                    } else if case == 4 {
                        let stop = child_process::RecordingStop::listen(io::empty())?;
                        stop.wait_until_stopped_or(|| false);
                        Ok(stop)
                    } else {
                        child_process::RecordingStop::listen(reader)
                    }
                },
                s,
                |fps| {
                    if fps == 0 {
                        record::validate_recording_start(fps)
                    } else {
                        Ok(())
                    }
                },
                || {
                    selected.set(true);
                    match case {
                        2 => Err("Selection cancelled".to_string()),
                        3 => Err("display unavailable".to_string()),
                        _ => Ok(((-1920, 10), sample_region)),
                    }
                },
                |x, y, region, fps, dir| {
                    started.set(true);
                    assert_eq!((x, y, region), (-1920, 10, sample_region));
                    assert_eq!(fps, s.recording_fps);
                    assert_eq!(dir, s.recordings_dir);
                    if case == 5 {
                        Err("encoder init failed".to_string())
                    } else {
                        Ok(123u32)
                    }
                },
                |_| true,
                |session| {
                    finalized.set(true);
                    assert_eq!(session, 123);
                    if case == 6 {
                        Ok(PathBuf::from("out.mp4"))
                    } else {
                        Err("finalize failed".to_string())
                    }
                },
            );
            let expected = match case {
                0 => Err("listen failed".to_string()),
                1 => Err(format!(
                    "Failed to start recording: {}",
                    record::validate_recording_start(0).unwrap_err()
                )),
                3 => Err("Selection error: display unavailable".to_string()),
                5 => Err("Failed to start recording: encoder init failed".to_string()),
                7 => Err("Recording error: finalize failed".to_string()),
                // 2: cancelled selection, 4: stopped before start, 6: saved.
                _ => Ok(()),
            };
            assert_eq!(result, expected, "result in case {case}");
            // Mirror the child process now that the recording helper returns diagnostics.
            if let Err(message) = result {
                report_child_process_error(&message);
            }
            assert_eq!(selected.get(), case >= 2, "selection in case {case}");
            assert_eq!(started.get(), case >= 5, "recording in case {case}");
            assert_eq!(finalized.get(), case >= 6, "finalization in case {case}");
        }
    }

    #[test]
    fn hotkey_and_autorun_handlers_propagate_results() {
        let hk = HotKey::new(None, global_hotkey::hotkey::Code::PrintScreen);
        for ok in [true, false] {
            let res =
                register_hotkey_with(|_| if ok { Ok(()) } else { Err("dup") }, hk, "PrintScreen");
            assert_eq!(res.is_ok(), ok);
        }

        for enabled in [true, false] {
            assert_eq!(autorun_calls(enabled), (enabled, !enabled));
        }
    }

    #[test]
    fn cli_dispatch_reports_the_selected_backend_result() {
        let valid_settings = settings::Settings::default();
        for case in 0..6 {
            let args = Args {
                cli: true,
                output: match case {
                    1 => Some(PathBuf::from("out.gif")),
                    _ => Some(PathBuf::from("out.png")),
                },
                format: CliFormat::Png,
                screen: None,
                list: case == 0,
                select: false,
                select_record: false,
                window: matches!(case, 2 | 3),
            };
            let result = run_cli_with_capture_using_settings(
                args,
                &valid_settings,
                !matches!(case, 1 | 2),
                |_, _, _| {
                    if case == 4 {
                        Ok(PathBuf::from("cap.png"))
                    } else {
                        Err("cap err".to_string())
                    }
                },
                |_, _| {
                    if case == 2 {
                        Ok(PathBuf::from("win.png"))
                    } else {
                        Err("win err".to_string())
                    }
                },
            );
            match case {
                0 => assert_eq!(
                    result,
                    capture::list_screens_checked().map(format_screen_list_output)
                ),
                1 => assert!(result
                    .unwrap_err()
                    .contains("Unsupported output extension '.gif'")),
                2 => assert_eq!(result.unwrap(), "Screenshot saved to: win.png"),
                3 => assert_eq!(result.unwrap_err(), "win err"),
                4 => assert_eq!(result.unwrap(), "Screenshot saved to: cap.png"),
                _ => assert_eq!(result.unwrap_err(), "cap err"),
            }
        }
    }

    #[test]
    fn screenshot_folder_opens_only_after_creation() {
        for ok in [true, false] {
            let opened = Cell::new(false);
            open_screenshots_folder_at_with_handlers(
                Path::new("."),
                |_| {
                    if ok {
                        Ok(())
                    } else {
                        Err("mkdir err".to_string())
                    }
                },
                |_| opened.set(true),
            );
            assert_eq!(opened.get(), ok);
        }
    }

    #[test]
    fn selection_preserves_cancellation_and_distinguishes_clipboard_errors() {
        for case in 0..4 {
            let result = run_selection_with_clipboard(
                || match case {
                    0 => Err("Selection cancelled".to_string()),
                    1 => Err("Display error".to_string()),
                    _ => Ok(image::RgbaImage::new(2, 2)),
                },
                |_| {
                    if case == 2 {
                        Err("clipboard err".to_string())
                    } else {
                        Ok(())
                    }
                },
            );
            assert_eq!(
                result.as_ref().map_err(String::as_str),
                [
                    Err("Selection cancelled"),
                    Err("Selection error: Display error"),
                    Err("clipboard err"),
                    Ok(&()),
                ][case]
            );
        }
    }

    #[test]
    fn log_file_rejects_empty_and_blocked_paths() {
        assert!(open_log_file(Path::new("")).is_err());
        let temp_dir = tempfile::tempdir().unwrap();
        let blocker = temp_dir.path().join("blocker");
        std::fs::write(&blocker, b"x").unwrap();
        assert!(open_log_file(&blocker.join("sub").join("rustshot.log")).is_err());
    }

    #[test]
    fn file_stamp_detects_missing_unchanged_and_modified_files() {
        let dir =
            std::env::temp_dir().join(format!("rustshot_file_stamp_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("settings.json");

        assert_eq!(file_stamp(&file), None);
        std::fs::write(&file, b"{}").unwrap();
        let stamp_a = file_stamp(&file).expect("existing file must have stamp");
        assert_eq!(file_stamp(&file), Some(stamp_a));

        std::fs::write(&file, b"{\"recording_fps\":60}").unwrap();
        let stamp_b = file_stamp(&file).expect("updated file must have stamp");
        assert_ne!(stamp_a, stamp_b);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn enqueue_tracked_save(
        worker: &mut SaveWorker,
        report: &std::sync::mpsc::Sender<usize>,
        id: usize,
        startup: io::Result<()>,
    ) -> bool {
        let report = report.clone();
        worker.enqueue_with(
            move || report.send(id).unwrap(),
            |rx| {
                startup?;
                SaveWorker::spawn(rx)
            },
        )
    }

    #[test]
    fn save_worker_retries_after_thread_start_failed() {
        let mut worker = SaveWorker::default();
        let (report, saved) = std::sync::mpsc::channel();
        let failure = Err(io::Error::other("no threads available"));
        assert!(!enqueue_tracked_save(&mut worker, &report, 1, failure));
        assert!(worker.sender.is_none() && worker.join.is_none());
        assert!(enqueue_tracked_save(&mut worker, &report, 2, Ok(())));
        worker.shutdown();
        assert_eq!(saved.try_iter().collect::<Vec<_>>(), [2]);
    }

    #[test]
    fn save_worker_reuses_one_thread_and_shutdown_is_idempotent() {
        let mut worker = SaveWorker::default();
        let (report, threads) = std::sync::mpsc::channel();
        for _ in 0..2 {
            let report = report.clone();
            assert!(worker.enqueue(move || report.send(std::thread::current().id()).unwrap()));
        }
        let worker_id = worker.join.as_ref().unwrap().thread().id();
        assert_ne!(worker_id, std::thread::current().id());
        worker.shutdown();
        worker.shutdown();
        assert!(worker.sender.is_none() && worker.join.is_none());
        assert_eq!(threads.try_iter().collect::<Vec<_>>(), [worker_id; 2]);
    }

    #[test]
    fn save_worker_rejects_disconnected_queue_and_restarts_after_shutdown() {
        let mut worker = disconnected_worker();
        let (report, saved) = std::sync::mpsc::channel();
        assert!(!enqueue_tracked_save(&mut worker, &report, 1, Ok(())));
        worker.shutdown();

        assert!(enqueue_tracked_save(&mut worker, &report, 2, Ok(())));
        worker.shutdown();
        assert_eq!(saved.try_iter().collect::<Vec<_>>(), [2]);
    }

    #[test]
    fn save_worker_preserves_fifo_drains_on_drop_and_bounds_queue() {
        use std::time::Duration;

        let (report, saved) = std::sync::mpsc::channel();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();

        {
            let mut worker = SaveWorker::default();
            let first = report.clone();
            assert!(worker.enqueue(move || {
                entered_tx.send(()).unwrap();
                release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                first.send(0).unwrap();
            }));
            entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

            for id in 1..=SAVE_WORKER_QUEUE_CAPACITY + 1 {
                assert_eq!(
                    enqueue_tracked_save(&mut worker, &report, id, Ok(())),
                    id <= SAVE_WORKER_QUEUE_CAPACITY,
                    "unexpected admission for queue slot {id}"
                );
            }
            release_tx.send(()).unwrap();
        }

        let expected: Vec<usize> = (0..=SAVE_WORKER_QUEUE_CAPACITY).collect();
        assert_eq!(saved.try_iter().collect::<Vec<_>>(), expected);
    }

    #[test]
    fn default_log_level_matches_build_profile() {
        assert_eq!(log_level_for(true), log::LevelFilter::Debug);
        assert_eq!(log_level_for(false), log::LevelFilter::Info);
        assert_eq!(default_log_level(), log_level_for(cfg!(debug_assertions)));
    }
}
