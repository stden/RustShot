//! Screenshot capture and file saving.
//!
//! This module handles the core screenshot workflow:
//! 1. Resolve which screen to capture (`resolve_screen_index`, `default_screen_index`).
//! 2. Capture the screen pixels via the `screenshots` crate.
//! 3. Determine the output path (`resolve_output_path`) and ensure parent dirs exist.
//! 4. Save the image in the requested format (PNG / JPG / BMP).
//!
//! The public entry point is [`capture_screenshot`].  An internal
//! `capture_screenshot_with` variant accepts injected closures for unit testing
//! without real screen hardware.

use image::ImageFormat;
use screenshots::Screen;
use std::fs;
use std::path::{Path, PathBuf};
#[cfg(windows)]
use windows::Win32::Graphics::Gdi::{HBITMAP, HDC, HGDIOBJ};

/// Supported output image formats.
#[derive(Debug, Clone, Copy, Default)]
pub enum Format {
    #[default]
    Png,
    Jpg,
    Bmp,
}

impl Format {
    /// Map this format to the corresponding [`image::ImageFormat`] variant.
    pub fn to_image_format(self) -> ImageFormat {
        match self {
            Format::Png => ImageFormat::Png,
            Format::Jpg => ImageFormat::Jpeg,
            Format::Bmp => ImageFormat::Bmp,
        }
    }

    /// File extension string (without leading dot) for this format.
    pub fn extension(&self) -> &str {
        match self {
            Format::Png => "png",
            Format::Jpg => "jpg",
            Format::Bmp => "bmp",
        }
    }
}

/// Validate and resolve the screen index. Returns an error if out of range or no screens.
///
/// # Examples
///
/// ```
/// use rustshot::capture::resolve_screen_index;
///
/// // No explicit screen → defaults to primary (index 0)
/// assert_eq!(resolve_screen_index(3, None), Ok(0));
///
/// // Explicit valid index
/// assert_eq!(resolve_screen_index(3, Some(2)), Ok(2));
///
/// // Out of range
/// assert!(resolve_screen_index(2, Some(5)).is_err());
/// ```
///
/// Algorithm:
/// 1. Reject the call immediately if there are no screens.
/// 2. If the user requested an explicit index, bounds-check it.
/// 3. Otherwise fall back to index 0, which matches the project's current
///    default-screen policy for CLI capture.
///
/// Possible improvements:
/// - Delegate the implicit-screen choice to [`default_screen_index`] so CLI and
///   GUI behavior share the same primary-monitor logic.
/// - Return a dedicated error type if callers ever need to distinguish
///   "no screens" from "bad index" without parsing strings.
pub fn resolve_screen_index(
    screen_count: usize,
    requested: Option<usize>,
) -> Result<usize, String> {
    if screen_count == 0 {
        return Err("No screens detected".to_string());
    }

    match requested {
        Some(index) if index >= screen_count => Err(format!(
            "Screen index {} is out of range (0-{})",
            index,
            screen_count - 1
        )),
        Some(index) => Ok(index),
        None => Ok(0),
    }
}

/// Find the primary screen index, falling back to the first screen.
///
/// Algorithm:
/// 1. Walk the iterator once from left to right.
/// 2. Remember the first index as a fallback candidate.
/// 3. Return immediately when a primary screen is encountered.
/// 4. If no primary flag is present, return the fallback index.
///
/// This keeps the function single-pass and allocation-free, which matters more
/// here than asymptotic cleverness because monitor counts are tiny in practice.
///
/// Possible improvements:
/// - Return richer metadata when multiple primary flags are present so callers
///   can detect inconsistent platform data instead of silently using the first.
/// - Accept screen objects directly if the monitor-selection logic is ever
///   consolidated into one shared screen abstraction.
#[allow(dead_code)]
pub fn default_screen_index<I>(is_primary_flags: I) -> Option<usize>
where
    I: IntoIterator<Item = bool>,
{
    let mut fallback = None;

    for (index, is_primary) in is_primary_flags.into_iter().enumerate() {
        fallback.get_or_insert(index);
        if is_primary {
            return Some(index);
        }
    }

    fallback
}

/// Resolve the output file path: use explicit path if given, otherwise generate a timestamped default.
///
/// # Examples
///
/// ```
/// use rustshot::capture::{resolve_output_path, Format};
/// use std::path::PathBuf;
///
/// // Explicit path is returned as-is
/// let p = resolve_output_path(Some(PathBuf::from("/tmp/shot.png")), Format::Png);
/// assert_eq!(p, PathBuf::from("/tmp/shot.png"));
/// ```
#[allow(dead_code)]
pub fn resolve_output_path(output: Option<PathBuf>, format: Format) -> PathBuf {
    let screenshots_dir = get_screenshots_dir();
    resolve_output_path_in_dir(output, format, &screenshots_dir)
}

/// Resolve the output file path using an explicit screenshots directory.
///
/// Algorithm:
/// 1. If the caller provided an explicit output path, return it unchanged.
/// 2. Otherwise generate a timestamp string.
/// 3. Build `screenshot_<timestamp>.<ext>` inside `screenshots_dir`.
///
/// The function intentionally does not try to rewrite or "fix" explicit paths.
/// That keeps CLI behavior predictable and avoids surprising users who pass a
/// custom filename without an extension on purpose.
///
/// Possible improvements:
/// - Detect collisions and append a suffix when two captures happen inside the
///   same timestamp granularity window.
/// - Allow a configurable filename template if the settings format grows.
pub fn resolve_output_path_in_dir(
    output: Option<PathBuf>,
    format: Format,
    screenshots_dir: &Path,
) -> PathBuf {
    output.unwrap_or_else(|| {
        let timestamp = crate::settings::generate_timestamp();
        screenshots_dir.join(format!("screenshot_{}.{}", timestamp, format.extension()))
    })
}

/// Create parent directories for the given path if they don't exist.
pub(crate) fn ensure_parent_directory(path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| format!("Failed to create directory: {}", e))?;
        }
    }

    Ok(())
}

/// Save an image using optimized encoder settings per format.
///
/// - **PNG:** `CompressionType::Fast` + `FilterType::Sub` (faster than default with minimal size cost)
/// - **JPG:** Quality 90 via explicit `JpegEncoder`
/// - **BMP:** Standard `BmpEncoder`
///
/// All formats use `BufWriter` for efficient I/O.
/// Convert an RGBA byte slice into a tightly packed RGB `Vec<u8>` with a single
/// exact-capacity allocation (`(rgba.len() / 4) * 3` bytes).
pub fn rgba_to_rgb_bytes(rgba: &[u8]) -> Vec<u8> {
    crate::simd::rgba_to_rgb_bytes(rgba)
}

#[cfg_attr(coverage_nightly, coverage(off))]
pub fn save_image_optimized(
    image: &image::RgbaImage,
    path: &Path,
    format: Format,
) -> Result<(), String> {
    let file = std::fs::File::create(path).map_err(|e| format!("Failed to create file: {e}"))?;
    write_image_optimized_to(image, file, format)
}

fn write_image_optimized_to<W: std::io::Write>(
    image: &image::RgbaImage,
    writer: W,
    format: Format,
) -> Result<(), String> {
    use std::io::{BufWriter, Write};
    let mut writer = BufWriter::new(writer);
    match format {
        Format::Png => {
            use image::codecs::png::{CompressionType, FilterType, PngEncoder};
            let encoder =
                PngEncoder::new_with_quality(&mut writer, CompressionType::Fast, FilterType::Sub);
            image.write_with_encoder(encoder)
        }
        Format::Jpg => {
            use image::codecs::jpeg::JpegEncoder;
            // JPEG doesn't support RGBA; convert to RGB by dropping the alpha channel.
            let raw = rgba_to_rgb_bytes(image.as_raw());
            let rgb = image::RgbImage::from_raw(image.width(), image.height(), raw)
                .ok_or("Failed to convert RGBA to RGB")?;
            let encoder = JpegEncoder::new_with_quality(&mut writer, 90);
            rgb.write_with_encoder(encoder)
        }
        Format::Bmp => {
            use image::codecs::bmp::BmpEncoder;
            let encoder = BmpEncoder::new(&mut writer);
            image.write_with_encoder(encoder)
        }
    }
    .map_err(|e| format!("Failed to save screenshot: {e}"))?;
    writer
        .flush()
        .map_err(|e| format!("Failed to save screenshot: {e}"))
}

/// Capture a screenshot and save it to the specified path or default location
#[allow(dead_code)]
pub fn capture_screenshot(
    output: Option<PathBuf>,
    format: Format,
    screen_index: Option<usize>,
) -> Result<PathBuf, String> {
    let screenshots_dir = get_screenshots_dir();
    capture_screenshot_in_dir(output, format, screen_index, &screenshots_dir)
}

/// Capture a screenshot and save it using the provided screenshots directory
#[cfg_attr(coverage_nightly, coverage(off))]
pub fn capture_screenshot_in_dir(
    output: Option<PathBuf>,
    format: Format,
    screen_index: Option<usize>,
    screenshots_dir: &Path,
) -> Result<PathBuf, String> {
    log::debug!(
        "capture_screenshot: format={:?}, screen={:?}",
        format,
        screen_index
    );
    #[cfg(target_os = "linux")]
    {
        if crate::portal::current_backend() == crate::portal::CaptureBackend::WaylandPortal {
            return capture_screenshot_via_portal_in_dir(
                output,
                format,
                screen_index,
                screenshots_dir,
            );
        }
    }
    let screens = all_screens()?;
    let idx = match screen_index {
        Some(requested) => resolve_screen_index(screens.len(), Some(requested))?,
        None => screen_at_cursor(&screens, crate::selection::get_cursor_position().ok())?,
    };

    capture_screenshot_with(
        screens.len(),
        Some(idx),
        || {
            let captured = screen_image(&screens[idx])?;
            captured_rgba(captured.width(), captured.height(), captured.into_raw())
        },
        output,
        format,
        screenshots_dir,
        ensure_parent_directory,
        |image, path, _image_format| save_image_optimized(image, path, format),
    )
}

fn screen_at_cursor(screens: &[Screen], cursor: Option<(i32, i32)>) -> Result<usize, String> {
    let rectangles = screens.iter().map(|screen| {
        let info = &screen.display_info;
        (info.x, info.y, info.width, info.height, info.is_primary)
    });
    crate::selection::preferred_screen_index(rectangles, cursor)
        .ok_or_else(|| "No screens detected".to_string())
}

/// Transfer the captured pixels between the two versions of the image crate.
fn captured_rgba(width: u32, height: u32, pixels: Vec<u8>) -> Result<image::RgbaImage, String> {
    image::RgbaImage::from_raw(width, height, pixels)
        .ok_or_else(|| "Failed to convert captured image".to_string())
}

/// Capture a full-desktop screenshot through the desktop portal (Wayland sessions).
#[cfg(target_os = "linux")]
fn capture_screenshot_via_portal_in_dir(
    output: Option<PathBuf>,
    format: Format,
    screen_index: Option<usize>,
    screenshots_dir: &Path,
) -> Result<PathBuf, String> {
    crate::portal::ensure_full_desktop(screen_index)?;
    capture_screenshot_via_portal_with(
        crate::portal::request_screenshot,
        output,
        format,
        screenshots_dir,
    )
}

/// Save the image the desktop portal wrote for a Wayland screenshot request.
///
/// `request` asks the portal and returns the file it wrote. The portal's copy
/// is removed once the image has been saved, or when it cannot be read as an
/// image. If saving fails, the copy is kept and the error names its path, so
/// the approved screenshot is not lost.
#[cfg(target_os = "linux")]
fn capture_screenshot_via_portal_with<Request>(
    request: Request,
    output: Option<PathBuf>,
    format: Format,
    screenshots_dir: &Path,
) -> Result<PathBuf, String>
where
    Request: FnOnce() -> Result<PathBuf, String>,
{
    let output_path = resolve_output_path_in_dir(output, format, screenshots_dir);
    let portal_file = request()?;
    let image = match load_portal_image(&portal_file) {
        Ok(image) => image,
        Err(e) => {
            discard_portal_file(&portal_file, &output_path);
            return Err(e);
        }
    };
    let saved = ensure_parent_directory(&output_path)
        .and_then(|()| save_image_optimized(&image, &output_path, format));
    if let Err(e) = saved {
        return Err(format!(
            "Could not save the screenshot to {}: {e}. The desktop portal's copy is kept at {}",
            output_path.display(),
            portal_file.display()
        ));
    }
    discard_portal_file(&portal_file, &output_path);
    Ok(output_path)
}

#[cfg(target_os = "linux")]
fn load_portal_image(path: &Path) -> Result<image::RgbaImage, String> {
    image::open(path)
        .map(image::DynamicImage::into_rgba8)
        .map_err(|e| {
            format!(
                "Failed to read the screenshot from the desktop portal ({}): {e}",
                path.display()
            )
        })
}

/// Remove the portal's copy of the screenshot. Never removes the requested output.
#[cfg(target_os = "linux")]
fn discard_portal_file(portal_file: &Path, output_path: &Path) {
    if portal_file == output_path
        || fs::canonicalize(portal_file)
            .ok()
            .zip(fs::canonicalize(output_path).ok())
            .is_some_and(|(portal, output)| portal == output)
    {
        return;
    }
    if let Err(e) = fs::remove_file(portal_file) {
        log::warn!(
            "Failed to remove portal screenshot {}: {e}",
            portal_file.display()
        );
    }
}

/// Get the default screenshots directory
#[allow(dead_code)]
pub fn get_screenshots_dir() -> PathBuf {
    crate::settings::dir_or_current(dirs::picture_dir()).join("RustShot")
}

/// Internal capture pipeline with dependency injection for unit testing.
#[allow(clippy::too_many_arguments)]
fn capture_screenshot_with<CaptureImage, EnsureDir, SaveImage, Img>(
    screen_count: usize,
    screen_index: Option<usize>,
    capture_image: CaptureImage,
    output: Option<PathBuf>,
    format: Format,
    screenshots_dir: &Path,
    ensure_dir: EnsureDir,
    save_image: SaveImage,
) -> Result<PathBuf, String>
where
    CaptureImage: FnOnce() -> Result<Img, String>,
    EnsureDir: Fn(&Path) -> Result<(), String>,
    SaveImage: FnOnce(&Img, &Path, ImageFormat) -> Result<(), String>,
{
    resolve_screen_index(screen_count, screen_index)?;

    let image = capture_image()?;
    let output_path = resolve_output_path_in_dir(output, format, screenshots_dir);
    ensure_dir(&output_path)?;
    save_image(&image, &output_path, format.to_image_format())?;

    Ok(output_path)
}

/// Capture the currently active (foreground) window and save it to the specified path.
/// Uses WinAPI BitBlt on Windows. Returns an error on other platforms.
#[allow(dead_code)]
pub fn capture_active_window(output: Option<PathBuf>, format: Format) -> Result<PathBuf, String> {
    let screenshots_dir = get_screenshots_dir();
    capture_active_window_in_dir(output, format, &screenshots_dir)
}

/// Encode and save an already-captured `RgbaImage` under `screenshots_dir`.
pub fn save_captured_image_in_dir(
    rgba_image: &image::RgbaImage,
    output: Option<PathBuf>,
    format: Format,
    screenshots_dir: &Path,
) -> Result<PathBuf, String> {
    let output_path = resolve_output_path_in_dir(output, format, screenshots_dir);
    ensure_parent_directory(&output_path)?;
    save_image_optimized(rgba_image, &output_path, format)?;
    Ok(output_path)
}

fn capture_active_window_in_dir_with(
    capture_fn: fn() -> Result<image::RgbaImage, String>,
    output: Option<PathBuf>,
    format: Format,
    screenshots_dir: &Path,
) -> Result<PathBuf, String> {
    let rgba_image = capture_fn()?;
    save_captured_image_in_dir(&rgba_image, output, format, screenshots_dir)
}

/// Capture the active window and save it using the provided screenshots directory.
pub fn capture_active_window_in_dir(
    output: Option<PathBuf>,
    format: Format,
    screenshots_dir: &Path,
) -> Result<PathBuf, String> {
    capture_active_window_in_dir_with(capture_active_window_image, output, format, screenshots_dir)
}

/// Capture the active window as an RgbaImage (for clipboard use).
pub fn capture_active_window_image() -> Result<image::RgbaImage, String> {
    capture_active_window_platform()
}

#[cfg(windows)]
use capture_active_window_win32 as capture_active_window_platform;

#[cfg(windows)]
fn capture_active_window_win32() -> Result<image::RgbaImage, String> {
    use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
    // SAFETY: GetForegroundWindow has no preconditions.
    let hwnd = unsafe { GetForegroundWindow() };
    capture_window_hwnd(hwnd)
}

#[cfg(any(windows, test))]
fn validate_window_capture_rect(
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
) -> Result<(u32, u32, i32, i32, usize), String> {
    if right <= left || bottom <= top {
        return Err("Window has zero or negative size".to_string());
    }
    let width = left.abs_diff(right);
    let height = top.abs_diff(bottom);
    let Ok(width_i32) = i32::try_from(width) else {
        return Err("Window dimensions exceed GDI limits".to_string());
    };
    let Ok(height_i32) = i32::try_from(height) else {
        return Err("Window dimensions exceed GDI limits".to_string());
    };
    let byte_len = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .filter(|&bytes| bytes <= isize::MAX as usize)
        .ok_or_else(|| "Window frame size overflow".to_string())?;
    Ok((width, height, width_i32, height_i32, byte_len))
}

#[cfg(any(windows, test))]
fn validate_window_scanlines(read: i32, requested: i32) -> Result<(), String> {
    if read != requested {
        return Err("GetDIBits failed to read window pixels".to_string());
    }
    Ok(())
}

#[cfg(windows)]
#[derive(Default)]
struct WindowBitmap {
    screen: HDC,
    memory: HDC,
    bitmap: HBITMAP,
}

#[cfg(windows)]
impl WindowBitmap {
    /// # Safety
    /// Transfer the DC from GetDC(None) and freshly allocated GDI handles, or
    /// their invalid sentinels. Selection must return the previous object.
    unsafe fn capture(
        screen: HDC,
        create_dc: impl FnOnce(HDC) -> HDC,
        create_bitmap: impl FnOnce(HDC) -> HBITMAP,
        select: impl FnOnce(HDC, HBITMAP) -> HGDIOBJ,
        blit: impl FnOnce(HDC, HDC) -> windows::core::Result<()>,
    ) -> Result<Self, String> {
        if screen.is_invalid() {
            return Err("Failed to acquire screen DC".to_string());
        }
        let mut frame = Self {
            screen,
            ..Self::default()
        };
        frame.memory = create_dc(screen);
        if frame.memory.is_invalid() {
            return Err("Failed to create compatible DC".to_string());
        }
        frame.bitmap = create_bitmap(screen);
        if frame.bitmap.is_invalid() {
            return Err("Failed to create compatible bitmap".to_string());
        }
        let old = select(frame.memory, frame.bitmap);
        if old.is_invalid() {
            return Err("Failed to select bitmap into DC".to_string());
        }
        let copied = blit(frame.memory, screen);
        // GetDIBits requires the bitmap to be deselected before reading.
        crate::gdi::restore_bitmap(frame.memory, old)?;
        copied.map_err(|error| format!("BitBlt failed: {error}"))?;
        Ok(frame)
    }
}

#[cfg(windows)]
impl Drop for WindowBitmap {
    fn drop(&mut self) {
        use windows::Win32::Graphics::Gdi::{DeleteDC, DeleteObject, ReleaseDC};
        // SAFETY: Release only successfully acquired handles, including on early returns.
        unsafe {
            if !self.memory.is_invalid() {
                let _ = DeleteDC(self.memory);
            }
            if !self.bitmap.is_invalid() {
                let _ = DeleteObject(self.bitmap.into());
            }
            if !self.screen.is_invalid() {
                let _ = ReleaseDC(None, self.screen);
            }
        }
    }
}

#[cfg(windows)]
#[cfg_attr(coverage_nightly, coverage(off))]
fn capture_window_hwnd(hwnd: windows::Win32::Foundation::HWND) -> Result<image::RgbaImage, String> {
    // SAFETY: GetDC(None) supplies the screen DC or its null failure sentinel.
    unsafe { capture_window_with_dc(hwnd, || windows::Win32::Graphics::Gdi::GetDC(None)) }
}

/// # Safety
/// `get_dc` must transfer the result of GetDC(None) or a null handle.
#[cfg(windows)]
unsafe fn capture_window_with_dc(
    hwnd: windows::Win32::Foundation::HWND,
    get_dc: fn() -> HDC,
) -> Result<image::RgbaImage, String> {
    use windows::Win32::Foundation::{HWND, RECT};
    use windows::Win32::Graphics::Gdi::{
        BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, GetDIBits, SelectObject,
        DIB_RGB_COLORS, SRCCOPY,
    };

    // SAFETY: Win32 GDI calls (GetWindowRect, BitBlt, GetDIBits) require no special
    // preconditions beyond valid handles, which are checked immediately after each call.
    // All GDI objects are released before returning.
    unsafe {
        if hwnd == HWND::default() {
            return Err("No foreground window found".to_string());
        }

        let mut rect = RECT::default();
        // Use GetWindowRect for the full window including title bar
        let ok = windows::Win32::UI::WindowsAndMessaging::GetWindowRect(hwnd, &mut rect);
        if ok.is_err() {
            return Err("Failed to get window rect".to_string());
        }

        let (width, height, width_i32, height_i32, byte_len) =
            validate_window_capture_rect(rect.left, rect.top, rect.right, rect.bottom)?;
        let (left, top) = (rect.left, rect.top);

        let frame = WindowBitmap::capture(
            get_dc(),
            |screen| CreateCompatibleDC(Some(screen)),
            |screen| CreateCompatibleBitmap(screen, width_i32, height_i32),
            |memory, bitmap| SelectObject(memory, bitmap.into()),
            |memory, screen| {
                BitBlt(
                    memory,
                    0,
                    0,
                    width_i32,
                    height_i32,
                    Some(screen),
                    left,
                    top,
                    SRCCOPY,
                )
            },
        )?;

        // Read pixels via GetDIBits
        let mut bmi = crate::gdi::top_down_bitmap_info(width_i32, height_i32);

        let mut pixels = Vec::<u8>::with_capacity(byte_len);
        let scan_lines = GetDIBits(
            frame.memory,
            frame.bitmap,
            0,
            height,
            Some(pixels.as_mut_ptr() as *mut _),
            &mut bmi,
            DIB_RGB_COLORS,
        );

        drop(frame);

        validate_window_scanlines(scan_lines, height_i32)?;

        // SAFETY: `GetDIBits` confirmed all `height_i32` scanlines of 32-bpp BGRA
        // (`byte_len` bytes) were written into `pixels`.
        pixels.set_len(byte_len);

        opaque_window_image(width, height, pixels)
    }
}

/// GDI's 32-bpp BitBlt can leave the alpha byte at zero.
#[cfg(any(windows, test))]
fn opaque_window_image(
    width: u32,
    height: u32,
    pixels: Vec<u8>,
) -> Result<image::RgbaImage, String> {
    let mut image = image::RgbaImage::from_raw(width, height, pixels)
        .ok_or_else(|| "Failed to create image from captured pixels".to_string())?;
    bgra_to_opaque_rgba(&mut image);
    Ok(image)
}

#[cfg(not(windows))]
fn capture_active_window_platform() -> Result<image::RgbaImage, String> {
    #[cfg(target_os = "linux")]
    {
        if crate::portal::current_backend() == crate::portal::CaptureBackend::WaylandPortal {
            return Err(crate::portal::WINDOW_CAPTURE_UNSUPPORTED.to_string());
        }
    }
    Err("Active window capture is only supported on Windows".to_string())
}

/// Convert BGRA pixel data to RGBA in place.
///
/// Algorithm:
/// 1. Interpret the byte slice as a sequence of 4-byte pixels.
/// 2. For each complete pixel, swap byte 0 (blue) with byte 2 (red).
/// 3. Leave green and alpha unchanged.
/// 4. Ignore any trailing incomplete chunk to avoid out-of-bounds work.
///
/// The operation is in-place and allocation-free, which keeps the hot path
/// cheap for full-screen captures.
///
/// Possible improvements:
/// - Use SIMD or wider chunking if profiling ever shows this channel swap to be
///   a measurable bottleneck on large monitors.
/// - Validate producer pixel format up front if future capture backends can
///   return layouts other than BGRA.
///
/// # Examples
///
/// ```
/// use rustshot::capture::bgra_to_rgba;
///
/// let mut pixels = vec![0u8, 100, 200, 255]; // B=0, G=100, R=200, A=255
/// bgra_to_rgba(&mut pixels);
/// assert_eq!(pixels, vec![200, 100, 0, 255]); // R=200, G=100, B=0, A=255
/// ```
#[allow(dead_code)]
pub fn bgra_to_rgba(pixels: &mut [u8]) {
    crate::simd::bgra_to_rgba(pixels);
}

/// Convert GDI BGRA pixels to opaque RGBA, ignoring any incomplete trailing pixel.
pub fn bgra_to_opaque_rgba(pixels: &mut [u8]) {
    crate::simd::bgra_to_opaque_rgba(pixels);
}

/// Read a full monitor through the portable screenshots backend.
pub(crate) fn screen_image(screen: &Screen) -> Result<screenshots::image::RgbaImage, String> {
    screen
        .capture()
        .map_err(|e| format!("Failed to capture screen: {e}"))
}

/// List all available screens as human-readable strings (e.g. `"Screen 0: 1920x1080"`).
pub fn list_screens() -> Vec<String> {
    list_screens_checked().unwrap_or_default()
}

/// Preserve enumeration errors consistently across all capture modes.
pub(crate) fn all_screens() -> Result<Vec<Screen>, String> {
    checked_screens(Screen::all())
}

fn checked_screens(
    screens: Result<Vec<Screen>, impl std::fmt::Display>,
) -> Result<Vec<Screen>, String> {
    screens.map_err(|error| format!("Failed to get screens: {error}"))
}

/// List screens while preserving unsupported-backend and enumeration errors.
pub fn list_screens_checked() -> Result<Vec<String>, String> {
    #[cfg(target_os = "linux")]
    crate::portal::ensure_x11_operation(crate::portal::current_backend(), "Screen listing")?;
    all_screens().map(|screens| {
        screens
            .iter()
            .enumerate()
            .map(|(i, s)| {
                format!(
                    "Screen {}: {}x{}",
                    i, s.display_info.width, s.display_info.height
                )
            })
            .collect()
    })
}

/// Convert screen enumeration results into an explicit benchmark screen count.
#[doc(hidden)]
#[allow(dead_code)]
pub fn benchmark_screen_count_from_result<T>(
    screens: Result<Vec<T>, String>,
) -> Result<usize, String> {
    screens.and_then(|screens| {
        if screens.is_empty() {
            Err("No screens detected".to_string())
        } else {
            Ok(screens.len())
        }
    })
}

/// Extract the first screen for benchmarks or return an explicit error.
#[doc(hidden)]
#[allow(dead_code)]
pub fn benchmark_first_screen_from_result<T>(screens: Result<Vec<T>, String>) -> Result<T, String> {
    screens.and_then(|screens| {
        screens
            .into_iter()
            .next()
            .ok_or_else(|| "No screens detected".to_string())
    })
}

/// Convert RGBA benchmark images into JPEG-compatible RGB data.
#[doc(hidden)]
#[allow(dead_code)]
pub fn benchmark_rgb_image_from_rgba(image: &image::RgbaImage) -> image::RgbImage {
    image::DynamicImage::ImageRgba8(image.clone()).to_rgb8()
}

/// Expose `save_image_optimized` for benchmarks.
#[doc(hidden)]
#[allow(dead_code)]
pub fn benchmark_save_image_optimized(
    image: &image::RgbaImage,
    path: &Path,
    format: Format,
) -> Result<(), String> {
    save_image_optimized(image, path, format)
}

/// Expose `ensure_parent_directory` for benchmarks.
#[doc(hidden)]
#[allow(dead_code)]
pub fn benchmark_ensure_parent_directory(path: &Path) -> Result<(), String> {
    ensure_parent_directory(path)
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    fn save_test_image(
        dir: &std::path::Path,
        name: &str,
        color: [u8; 4],
        format: Format,
    ) -> PathBuf {
        let _ = std::fs::remove_dir_all(dir);
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join(name);
        let image = image::RgbaImage::from_pixel(4, 4, image::Rgba(color));
        save_image_optimized(&image, &path, format).unwrap();
        path
    }

    use super::*;
    use std::cell::{Cell, RefCell};

    #[cfg(unix)]
    #[test]
    fn save_image_optimized_reports_buffered_write_failures() {
        use std::os::unix::fs::FileTypeExt;
        if !fs::metadata("/dev/full").is_ok_and(|m| m.file_type().is_char_device()) {
            return;
        }

        let image = image::RgbaImage::from_pixel(32, 32, image::Rgba([10, 20, 30, 255]));
        let results: Vec<_> = [Format::Png, Format::Jpg, Format::Bmp]
            .into_iter()
            .map(|format| {
                (
                    format,
                    save_image_optimized(&image, Path::new("/dev/full"), format),
                )
            })
            .collect();

        for (format, result) in results {
            assert!(
                result.is_err(),
                "{format:?} discarded a buffered write failure"
            );
            assert!(result.unwrap_err().contains("Failed to save screenshot"));
        }

        // Exceed the writer buffer so the encoder itself encounters the error.
        let image = image::RgbaImage::new(256, 256);
        let error = save_image_optimized(&image, Path::new("/dev/full"), Format::Bmp).unwrap_err();
        assert!(error.starts_with("Failed to save screenshot: "), "{error}");
    }

    #[test]
    fn screen_enumeration_distinguishes_empty_desktops_from_backend_errors() {
        assert!(checked_screens(Ok::<_, &str>(Vec::new()))
            .unwrap()
            .is_empty());
        assert_eq!(
            checked_screens(Err("display unavailable")).unwrap_err(),
            "Failed to get screens: display unavailable"
        );
    }

    #[test]
    fn window_image_requires_complete_bgra_pixels_and_discards_gdi_alpha() {
        let short = opaque_window_image(2, 1, vec![1, 2, 3, 0]).unwrap_err();
        assert_eq!(short, "Failed to create image from captured pixels");
        let image = opaque_window_image(2, 1, vec![1, 2, 3, 0, 4, 5, 6, 8]).unwrap();
        assert_eq!(image.dimensions(), (2, 1));
        assert_eq!(image.as_raw(), &[3, 2, 1, 255, 6, 5, 4, 255]);
    }

    #[test]
    fn missing_displays_and_short_pixel_buffers_report_capture_errors() {
        assert_eq!(
            screen_at_cursor(&[], None).unwrap_err(),
            "No screens detected"
        );
        let error = captured_rgba(2, 1, vec![1, 2, 3, 4]).unwrap_err();
        assert_eq!(error, "Failed to convert captured image");
    }

    #[test]
    fn save_image_optimized_small_files_are_complete() {
        let dir = std::env::temp_dir().join(format!(
            "rustshot-buffered-save-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let image = image::RgbaImage::from_pixel(32, 32, image::Rgba([10, 20, 30, 255]));

        for format in [Format::Png, Format::Jpg, Format::Bmp] {
            let path = dir.join(format!("screenshot.{}", format.extension()));
            save_image_optimized(&image, &path, format).unwrap();
            let loaded = image::open(path).unwrap().to_rgba8();
            assert_eq!(loaded.dimensions(), image.dimensions());
            let pixel = loaded.get_pixel(0, 0);
            if matches!(format, Format::Jpg) {
                for (actual, expected) in pixel.0.into_iter().zip([10u8, 20, 30, 255]) {
                    assert!((i16::from(actual) - i16::from(expected)).abs() <= 3);
                }
            } else {
                assert_eq!(loaded, image);
            }
        }

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn format_extension_is_correct() {
        assert_eq!(Format::Png.extension(), "png");
        assert_eq!(Format::Jpg.extension(), "jpg");
        assert_eq!(Format::Bmp.extension(), "bmp");
    }

    #[test]
    fn format_to_image_format_is_correct() {
        assert_eq!(Format::Png.to_image_format(), ImageFormat::Png);
        assert_eq!(Format::Jpg.to_image_format(), ImageFormat::Jpeg);
        assert_eq!(Format::Bmp.to_image_format(), ImageFormat::Bmp);
    }

    #[test]
    fn format_default_is_png() {
        assert!(matches!(Format::default(), Format::Png));
    }

    #[test]
    fn format_clone_and_copy_work() {
        let f = Format::Jpg;
        let g = f; // Copy
        #[allow(clippy::clone_on_copy)]
        let h = f.clone(); // Clone
        assert!(matches!(g, Format::Jpg));
        assert!(matches!(h, Format::Jpg));
    }

    #[test]
    fn format_debug_repr_is_non_empty() {
        assert!(!format!("{:?}", Format::Png).is_empty());
        assert!(!format!("{:?}", Format::Jpg).is_empty());
        assert!(!format!("{:?}", Format::Bmp).is_empty());
    }

    #[test]
    fn screen_index_selection_handles_default_and_bounds() {
        assert_eq!(resolve_screen_index(2, None).unwrap(), 0);
        assert_eq!(resolve_screen_index(2, Some(1)).unwrap(), 1);
        assert!(resolve_screen_index(2, Some(3)).is_err());
        assert_eq!(
            resolve_screen_index(2, Some(3)).unwrap_err(),
            "Screen index 3 is out of range (0-1)"
        );
        assert!(resolve_screen_index(0, None).is_err());
        assert_eq!(
            resolve_screen_index(0, None).unwrap_err(),
            "No screens detected"
        );
    }

    #[test]
    fn resolve_screen_index_boundary_exactly_one_screen_index_zero_is_ok() {
        // screen_count=1, requested=Some(0): index 0 < 1, should succeed
        assert_eq!(resolve_screen_index(1, Some(0)).unwrap(), 0);
    }

    #[test]
    fn resolve_screen_index_last_valid_index_is_ok() {
        // screen_count=3, requested=Some(2): last valid index
        assert_eq!(resolve_screen_index(3, Some(2)).unwrap(), 2);
    }

    #[test]
    fn default_screen_index_prefers_primary_screen() {
        let index = default_screen_index([false, true, false]).unwrap();
        assert_eq!(index, 1);
    }

    #[test]
    fn default_screen_index_falls_back_to_first_screen() {
        let index = default_screen_index([false, false, false]).unwrap();
        assert_eq!(index, 0);
    }

    #[test]
    fn default_screen_index_returns_none_for_empty_input() {
        assert_eq!(default_screen_index(Vec::<bool>::new()), None);
    }

    #[test]
    fn resolve_screen_index_one_screen_index_one_is_err() {
        // screen_count=1, requested=Some(1): 1 >= 1, out of range
        assert!(resolve_screen_index(1, Some(1)).is_err());
        assert_eq!(
            resolve_screen_index(1, Some(1)).unwrap_err(),
            "Screen index 1 is out of range (0-0)"
        );
    }

    #[test]
    fn resolve_screen_index_none_always_returns_zero() {
        // With any positive screen count and None, always returns 0
        assert_eq!(resolve_screen_index(1, None).unwrap(), 0);
        assert_eq!(resolve_screen_index(10, None).unwrap(), 0);
        assert_eq!(resolve_screen_index(100, None).unwrap(), 0);
    }

    #[test]
    fn resolve_screen_index_error_message_contains_range() {
        let err = resolve_screen_index(3, Some(5)).unwrap_err();
        assert!(err.contains("5"));
        assert!(err.contains("0-2"));
    }

    #[test]
    fn output_path_uses_default_format_extension() {
        let default_path = resolve_output_path(None, Format::Bmp);
        assert_eq!(default_path.parent().unwrap(), &get_screenshots_dir());
        assert_eq!(
            default_path.extension().and_then(|ext| ext.to_str()),
            Some("bmp")
        );
        assert!(default_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .starts_with("screenshot_"));

        let explicit = resolve_output_path(Some(PathBuf::from("custom.png")), Format::Png);
        assert_eq!(explicit, PathBuf::from("custom.png"));
    }

    #[test]
    fn resolve_output_path_png_has_png_extension() {
        let path = resolve_output_path(None, Format::Png);
        assert_eq!(path.extension().and_then(|e| e.to_str()), Some("png"));
    }

    #[test]
    fn resolve_output_path_jpg_has_jpg_extension() {
        let path = resolve_output_path(None, Format::Jpg);
        assert_eq!(path.extension().and_then(|e| e.to_str()), Some("jpg"));
    }

    #[test]
    fn resolve_output_path_bmp_has_bmp_extension() {
        let path = resolve_output_path(None, Format::Bmp);
        assert_eq!(path.extension().and_then(|e| e.to_str()), Some("bmp"));
    }

    #[test]
    fn resolve_output_path_explicit_overrides_format() {
        // When an explicit path is given, it is returned verbatim regardless of format
        let explicit = PathBuf::from("my_shot.bmp");
        let result = resolve_output_path(Some(explicit.clone()), Format::Png);
        assert_eq!(result, explicit);
    }

    #[test]
    fn resolve_output_path_default_filename_starts_with_screenshot() {
        let path = resolve_output_path(None, Format::Png);
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        assert!(name.starts_with("screenshot_"));
    }

    #[test]
    fn resolve_output_path_default_parent_is_screenshots_dir() {
        let path = resolve_output_path(None, Format::Jpg);
        assert_eq!(path.parent().unwrap(), &get_screenshots_dir());
    }

    #[test]
    fn resolve_output_path_in_dir_uses_provided_directory() {
        let dir = PathBuf::from("/tmp/custom-shots");
        let path = resolve_output_path_in_dir(None, Format::Bmp, &dir);
        assert_eq!(path.parent(), Some(dir.as_path()));
        assert_eq!(path.extension().and_then(|ext| ext.to_str()), Some("bmp"));
    }

    #[test]
    fn resolve_output_path_in_dir_explicit_path_ignores_directory_and_format() {
        let dir = PathBuf::from("/tmp/custom-shots");
        let explicit = PathBuf::from("nested/final-name.jpg");
        let path = resolve_output_path_in_dir(Some(explicit.clone()), Format::Bmp, &dir);
        assert_eq!(path, explicit);
    }

    #[test]
    fn resolve_output_path_in_dir_default_filename_starts_with_screenshot() {
        let dir = PathBuf::from("custom-shots");
        let path = resolve_output_path_in_dir(None, Format::Png, &dir);
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        assert!(name.starts_with("screenshot_"));
    }

    #[test]
    fn ensure_parent_directory_creates_missing_parents() {
        let temp_dir = std::env::temp_dir().join(format!(
            "rustshot-capture-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let file_path = temp_dir.join("nested").join("screenshot.png");
        ensure_parent_directory(&file_path).expect("parent dir should be created");
        assert!(file_path.parent().unwrap().exists());
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn ensure_parent_directory_handles_empty_parent() {
        let path = PathBuf::from("screenshot.png");
        assert!(ensure_parent_directory(&path).is_ok());
    }

    #[test]
    fn ensure_parent_directory_creates_deeply_nested_path() {
        let temp_dir = std::env::temp_dir().join(format!(
            "rustshot-deep-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let deep_path = temp_dir
            .join("a")
            .join("b")
            .join("c")
            .join("d")
            .join("shot.png");
        ensure_parent_directory(&deep_path).expect("deep parent dirs should be created");
        assert!(deep_path.parent().unwrap().exists());
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn ensure_parent_directory_idempotent_on_existing_dir() {
        // Calling twice on the same path should succeed both times
        let temp_dir = std::env::temp_dir().join(format!(
            "rustshot-idem-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let file_path = temp_dir.join("shot.png");
        ensure_parent_directory(&file_path).expect("first call should succeed");
        ensure_parent_directory(&file_path).expect("second call should also succeed");
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn screenshots_dir_is_named_rustshot() {
        let dir = get_screenshots_dir();
        assert_eq!(
            dir.file_name().and_then(|name| name.to_str()),
            Some("RustShot")
        );
    }

    #[test]
    fn get_screenshots_dir_is_under_pictures_or_dot() {
        let dir = get_screenshots_dir();
        // The parent must be either the system pictures dir or "." (current dir)
        let parent = dir.parent().expect("screenshots dir should have a parent");
        let pictures = dirs::picture_dir();
        assert_eq!(parent, pictures.as_deref().unwrap_or(Path::new(".")));
    }

    #[test]
    fn get_screenshots_dir_is_absolute_or_relative_dot() {
        let dir = get_screenshots_dir();
        // Either absolute path (from pictures_dir) or starts with "." (fallback)
        let display = dir.display().to_string();
        let is_absolute = dir.is_absolute();
        let is_relative_dot = display.starts_with('.');
        assert!(
            is_absolute || is_relative_dot,
            "dir should be absolute or relative-to-dot: {}",
            display
        );
    }

    #[test]
    fn resolve_screen_index_zero_count_with_some_index_is_no_screens_error() {
        // Even when a specific index is requested, 0 screens always gives "No screens detected"
        let err = resolve_screen_index(0, Some(5)).unwrap_err();
        assert_eq!(err, "No screens detected");
    }

    #[test]
    fn resolve_screen_index_zero_count_with_none_is_no_screens_error() {
        let err = resolve_screen_index(0, None).unwrap_err();
        assert_eq!(err, "No screens detected");
    }

    #[test]
    fn resolve_screen_index_five_screens_last_valid_is_ok() {
        assert_eq!(resolve_screen_index(5, Some(4)).unwrap(), 4);
    }

    #[test]
    fn resolve_screen_index_five_screens_index_five_is_err() {
        // index == screen_count is out of range
        let err = resolve_screen_index(5, Some(5)).unwrap_err();
        assert!(err.contains("5"), "error should mention index: {err}");
        assert!(err.contains("0-4"), "error should show valid range: {err}");
    }

    #[test]
    fn resolve_output_path_default_filename_contains_only_valid_chars() {
        let path = resolve_output_path(None, Format::Png);
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        // Filename should only contain alphanumeric, underscores and the dot before extension
        assert!(name
            .chars()
            .all(|c| c.is_alphanumeric() || c == '_' || c == '.'));
    }

    #[test]
    fn resolve_output_path_explicit_path_ignores_format_extension() {
        // Passing a .txt path with Jpg format should return the .txt path unchanged
        let explicit = PathBuf::from("my_file.txt");
        let result = resolve_output_path(Some(explicit.clone()), Format::Jpg);
        assert_eq!(result.extension().and_then(|e| e.to_str()), Some("txt"));
    }

    #[test]
    fn ensure_parent_directory_with_root_relative_path_is_ok() {
        // A path with no directory component (just a filename at current dir)
        let path = PathBuf::from("just_a_file.png");
        assert!(ensure_parent_directory(&path).is_ok());
    }

    #[test]
    fn resolve_screen_index_usize_max_is_out_of_range() {
        let err = resolve_screen_index(5, Some(usize::MAX)).unwrap_err();
        assert!(err.contains("out of range"));
    }

    #[test]
    fn resolve_screen_index_called_twice_same_result() {
        assert_eq!(resolve_screen_index(3, Some(0)).unwrap(), 0);
        assert_eq!(resolve_screen_index(3, Some(0)).unwrap(), 0);
    }

    #[test]
    fn resolve_output_path_two_calls_same_format_same_prefix() {
        let p1 = resolve_output_path(None, Format::Png);
        let p2 = resolve_output_path(None, Format::Png);
        let name1 = p1.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let name2 = p2.file_name().and_then(|n| n.to_str()).unwrap_or("");
        assert!(name1.starts_with("screenshot_"));
        assert!(name2.starts_with("screenshot_"));
        assert!(name1.ends_with(".png"));
        assert!(name2.ends_with(".png"));
    }

    #[test]
    fn ensure_parent_directory_relative_nested_path() {
        // "a/b.png" has parent "a" which is relative — create_dir_all handles it
        let unique = format!(
            "rustshot-rel-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let path = std::env::temp_dir().join(&unique).join("b.png");
        assert!(ensure_parent_directory(&path).is_ok());
        let _ = std::fs::remove_dir_all(std::env::temp_dir().join(&unique));
    }

    #[test]
    fn format_extension_returns_static_str() {
        // Verify the returned &str is truly static / compiles as such
        let ext: &str = Format::Png.extension();
        assert_eq!(ext, "png");
        let ext: &str = Format::Jpg.extension();
        assert_eq!(ext, "jpg");
        let ext: &str = Format::Bmp.extension();
        assert_eq!(ext, "bmp");
    }

    #[test]
    fn format_to_image_format_distinct() {
        // Each Format variant must map to a different ImageFormat value
        assert_ne!(Format::Png.to_image_format(), Format::Jpg.to_image_format());
        assert_ne!(Format::Png.to_image_format(), Format::Bmp.to_image_format());
        assert_ne!(Format::Jpg.to_image_format(), Format::Bmp.to_image_format());
    }

    #[test]
    fn get_screenshots_dir_consistent_across_calls() {
        // Two successive calls must return the same path
        let first = get_screenshots_dir();
        let second = get_screenshots_dir();
        assert_eq!(first, second);
    }

    #[test]
    fn resolve_screen_index_returns_exact_requested_value() {
        // screen_count=10, requested=Some(7): 7 < 10, so Ok(7)
        assert_eq!(resolve_screen_index(10, Some(7)).unwrap(), 7);
    }

    #[test]
    fn resolve_output_path_explicit_path_no_parent_is_unchanged() {
        // An explicit path with no directory component is returned verbatim
        let result = resolve_output_path(Some(PathBuf::from("file.png")), Format::Bmp);
        assert_eq!(result, PathBuf::from("file.png"));
    }

    #[test]
    fn format_extension_is_all_lowercase() {
        for ext in [
            Format::Png.extension(),
            Format::Jpg.extension(),
            Format::Bmp.extension(),
        ] {
            assert_eq!(
                ext,
                ext.to_lowercase(),
                "extension '{ext}' should be all lowercase"
            );
        }
    }

    #[test]
    fn resolve_screen_index_large_count_last_index() {
        assert_eq!(resolve_screen_index(1000, Some(999)).unwrap(), 999);
    }

    #[test]
    fn resolve_output_path_filename_contains_digits() {
        // Default filename contains the timestamp, which consists of digits and underscores
        let path = resolve_output_path(None, Format::Png);
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        assert!(
            name.chars().any(|c| c.is_ascii_digit()),
            "filename should contain timestamp digits: {name}"
        );
    }

    #[test]
    fn get_screenshots_dir_path_has_multiple_components() {
        let dir = get_screenshots_dir();
        assert!(
            dir.components().count() >= 2,
            "path should have at least parent + 'RustShot'"
        );
    }

    #[test]
    fn list_screens_returns_vec_of_strings() {
        let screens = list_screens();
        // May be empty in CI/headless env, but each entry must follow the "Screen N: WxH" pattern
        for screen in &screens {
            assert!(
                screen.starts_with("Screen "),
                "expected 'Screen N: WxH', got: {screen}"
            );
            assert!(
                screen.contains('x'),
                "entry should contain dimensions: {screen}"
            );
        }
    }

    #[test]
    fn list_screens_does_not_panic() {
        // Calling list_screens() must never panic, even in a headless environment
        let _ = list_screens();
    }

    #[test]
    fn ensure_parent_directory_three_levels_deep() {
        // Create a 3-level-deep temp directory via ensure_parent_directory
        let unique = format!(
            "rustshot-3lvl-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let root = std::env::temp_dir().join(&unique);
        let file_path = root
            .join("level1")
            .join("level2")
            .join("level3")
            .join("shot.png");
        ensure_parent_directory(&file_path).expect("three-level parent dir should be created");
        assert!(
            file_path.parent().unwrap().exists(),
            "level3 directory should exist"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn capture_screenshot_with_saves_to_explicit_path() {
        let captured = Cell::new(false);
        let ensured = Cell::new(false);
        let saved = Cell::new(false);
        let output = PathBuf::from("custom.jpg");

        let result = capture_screenshot_with(
            2,
            Some(1),
            || {
                captured.set(true);
                Ok("fake-image")
            },
            Some(output.clone()),
            Format::Jpg,
            &PathBuf::from("."),
            |path| {
                ensured.set(true);
                assert_eq!(path, output.as_path());
                Ok(())
            },
            |image, path, image_format| {
                saved.set(true);
                assert_eq!(*image, "fake-image");
                assert_eq!(path, output.as_path());
                assert_eq!(image_format, ImageFormat::Jpeg);
                Ok(())
            },
        )
        .unwrap();

        assert!(captured.get());
        assert!(ensured.get());
        assert!(saved.get());
        assert_eq!(result, output);
    }

    // Fail at the last expected stage and check that later callbacks are skipped.
    // An empty trace means screen validation itself should reject the request.
    fn assert_capture_failure(
        count: usize,
        index: Option<usize>,
        output: Option<&str>,
        expected: &[&str],
        message: &str,
    ) {
        let calls = RefCell::new(Vec::new());
        let visit = |stage: &'static str| {
            calls.borrow_mut().push(stage);
            if Some(&stage) == expected.last() {
                Err(message.to_string())
            } else {
                Ok(())
            }
        };
        let result = capture_screenshot_with(
            count,
            index,
            || visit("capture"),
            output.map(PathBuf::from),
            Format::Png,
            Path::new("."),
            |_| visit("ensure_dir"),
            |_, _, _| visit("save"),
        );
        assert_eq!(result.unwrap_err(), message);
        assert_eq!(calls.into_inner(), expected);
    }

    #[test]
    fn capture_screenshot_with_reports_capture_error() {
        assert_capture_failure(1, None, None, &["capture"], "capture failed");
    }

    #[test]
    fn capture_screenshot_with_reports_save_error() {
        assert_capture_failure(
            1,
            None,
            Some("out.png"),
            &["capture", "ensure_dir", "save"],
            "save failed",
        );
    }

    #[test]
    fn capture_screenshot_with_reports_directory_error() {
        assert_capture_failure(
            1,
            None,
            Some("out.png"),
            &["capture", "ensure_dir"],
            "mkdir failed",
        );
    }

    #[test]
    fn capture_screenshot_with_reports_invalid_screen_index() {
        assert_capture_failure(
            1,
            Some(5),
            None,
            &[],
            "Screen index 5 is out of range (0-0)",
        );
    }

    #[test]
    fn capture_screenshot_with_reports_no_screens_detected() {
        assert_capture_failure(0, None, None, &[], "No screens detected");
    }

    #[test]
    fn capture_screenshot_with_uses_default_path_when_output_is_none() {
        let ensured_path = RefCell::new(None::<PathBuf>);
        let saved_path = RefCell::new(None::<PathBuf>);
        let screenshots_dir = PathBuf::from("custom-default-shots");

        let result = capture_screenshot_with(
            1,
            None,
            || Ok(()),
            None,
            Format::Bmp,
            &screenshots_dir,
            |path| {
                ensured_path.replace(Some(path.to_path_buf()));
                Ok(())
            },
            |_, path, image_format| {
                saved_path.replace(Some(path.to_path_buf()));
                assert_eq!(image_format, ImageFormat::Bmp);
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(ensured_path.borrow().as_ref(), Some(&result));
        assert_eq!(saved_path.borrow().as_ref(), Some(&result));
        assert_eq!(result.extension().and_then(|ext| ext.to_str()), Some("bmp"));
        assert_eq!(result.parent(), Some(screenshots_dir.as_path()));
        assert!(result
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .starts_with("screenshot_"));
    }

    #[test]
    fn capture_screenshot_with_passes_same_path_to_ensure_and_save() {
        let ensured_path = RefCell::new(None::<PathBuf>);
        let saved_path = RefCell::new(None::<PathBuf>);
        let output = PathBuf::from("nested\\shot.png");

        let result = capture_screenshot_with(
            1,
            Some(0),
            || Ok(()),
            Some(output.clone()),
            Format::Png,
            &PathBuf::from("."),
            |path| {
                ensured_path.replace(Some(path.to_path_buf()));
                Ok(())
            },
            |_, path, _| {
                saved_path.replace(Some(path.to_path_buf()));
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(result, output);
        assert_eq!(ensured_path.borrow().as_ref(), Some(&output));
        assert_eq!(saved_path.borrow().as_ref(), Some(&output));
    }

    #[test]
    fn capture_screenshot_with_uses_png_image_format_for_png() {
        let observed_format = RefCell::new(None::<ImageFormat>);

        let result = capture_screenshot_with(
            1,
            None,
            || Ok(()),
            Some(PathBuf::from("shot.png")),
            Format::Png,
            &PathBuf::from("."),
            |_| Ok(()),
            |_, _, image_format| {
                observed_format.replace(Some(image_format));
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(result, PathBuf::from("shot.png"));
        assert_eq!(*observed_format.borrow(), Some(ImageFormat::Png));
    }

    #[test]
    fn capture_screenshot_with_accepts_explicit_zero_screen_index() {
        let capture_called = Cell::new(false);

        let result = capture_screenshot_with(
            1,
            Some(0),
            || {
                capture_called.set(true);
                Ok(())
            },
            Some(PathBuf::from("shot.bmp")),
            Format::Bmp,
            &PathBuf::from("."),
            |_| Ok(()),
            |_, _, _| Ok(()),
        )
        .unwrap();

        assert!(capture_called.get());
        assert_eq!(result, PathBuf::from("shot.bmp"));
    }

    #[test]
    fn resolve_screen_index_count_two_index_two_is_err() {
        // index == count is out of range
        let err = resolve_screen_index(2, Some(2)).unwrap_err();
        assert!(err.contains("2"), "error should mention index: {err}");
        assert!(err.contains("0-1"), "error should show valid range: {err}");
    }

    #[test]
    fn capture_screenshot_with_image_format_for_bmp() {
        let observed_format = RefCell::new(None::<ImageFormat>);

        let _ = capture_screenshot_with(
            1,
            None,
            || Ok(()),
            Some(PathBuf::from("shot.bmp")),
            Format::Bmp,
            &PathBuf::from("."),
            |_| Ok(()),
            |_, _, image_format| {
                observed_format.replace(Some(image_format));
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(*observed_format.borrow(), Some(ImageFormat::Bmp));
    }

    #[test]
    fn capture_screenshot_with_image_format_for_jpg() {
        let observed_format = RefCell::new(None::<ImageFormat>);

        let _ = capture_screenshot_with(
            1,
            None,
            || Ok(()),
            Some(PathBuf::from("shot.jpg")),
            Format::Jpg,
            &PathBuf::from("."),
            |_| Ok(()),
            |_, _, image_format| {
                observed_format.replace(Some(image_format));
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(*observed_format.borrow(), Some(ImageFormat::Jpeg));
    }

    #[test]
    fn get_screenshots_dir_last_component_is_rustshot() {
        let dir = get_screenshots_dir();
        let last = dir.file_name().and_then(|n| n.to_str());
        assert_eq!(last, Some("RustShot"));
    }

    // --- bgra_to_rgba tests ---

    #[test]
    fn bgra_to_opaque_rgba_matches_channel_swap_and_alpha_fix_for_all_byte_values() {
        let mut pixels: Vec<u8> = (0..=255u8)
            .flat_map(|value| [value, value.wrapping_add(3), value.wrapping_add(7), value])
            .collect();
        pixels.extend_from_slice(&[42, 43, 44]);
        let mut expected = pixels.clone();
        bgra_to_rgba(&mut expected);
        for pixel in expected.as_chunks_mut::<4>().0 {
            pixel[3] = 255;
        }
        bgra_to_opaque_rgba(&mut pixels);
        assert_eq!(pixels, expected);
        bgra_to_opaque_rgba(&mut []);
    }

    #[test]
    fn bgra_to_rgba_swaps_red_and_blue() {
        let mut pixels = vec![255, 0, 0, 255]; // B=255, G=0, R=0, A=255
        bgra_to_rgba(&mut pixels);
        assert_eq!(pixels, vec![0, 0, 255, 255]); // R=0, G=0, B=255, A=255
    }

    #[test]
    fn bgra_to_rgba_preserves_green_and_alpha() {
        let mut pixels = vec![10, 128, 200, 50];
        bgra_to_rgba(&mut pixels);
        assert_eq!(pixels[1], 128); // green unchanged
        assert_eq!(pixels[3], 50); // alpha unchanged
    }

    #[test]
    fn bgra_to_rgba_identity_for_symmetric_values() {
        // When R == B, swapping is a no-op for those channels
        let mut pixels = vec![100, 50, 100, 255];
        bgra_to_rgba(&mut pixels);
        assert_eq!(pixels, vec![100, 50, 100, 255]);
    }

    #[test]
    fn bgra_to_rgba_handles_multiple_pixels() {
        let mut pixels = vec![
            255, 0, 0, 255, // pixel 0: B=255
            0, 255, 0, 128, // pixel 1: G=255
            0, 0, 255, 64, // pixel 2: R=255
        ];
        bgra_to_rgba(&mut pixels);
        // pixel 0: R and B swapped
        assert_eq!(pixels[0], 0);
        assert_eq!(pixels[2], 255);
        // pixel 1: no change (G only)
        assert_eq!(pixels[4], 0);
        assert_eq!(pixels[5], 255);
        assert_eq!(pixels[6], 0);
        // pixel 2: R and B swapped
        assert_eq!(pixels[8], 255);
        assert_eq!(pixels[10], 0);
    }

    #[test]
    fn bgra_to_rgba_empty_input_is_noop() {
        let mut pixels: Vec<u8> = vec![];
        bgra_to_rgba(&mut pixels);
        assert!(pixels.is_empty());
    }

    #[test]
    fn bgra_to_rgba_double_swap_is_identity() {
        let original = vec![10, 20, 30, 40, 50, 60, 70, 80];
        let mut pixels = original.clone();
        bgra_to_rgba(&mut pixels);
        bgra_to_rgba(&mut pixels);
        assert_eq!(pixels, original);
    }

    #[test]
    fn bgra_to_rgba_all_zeros() {
        let mut pixels = vec![0, 0, 0, 0];
        bgra_to_rgba(&mut pixels);
        assert_eq!(pixels, vec![0, 0, 0, 0]);
    }

    #[test]
    fn bgra_to_rgba_all_max() {
        let mut pixels = vec![255, 255, 255, 255];
        bgra_to_rgba(&mut pixels);
        assert_eq!(pixels, vec![255, 255, 255, 255]);
    }

    // --- capture_active_window_platform tests ---

    #[cfg(not(windows))]
    #[test]
    fn capture_active_window_returns_unsupported_on_non_windows() {
        let result = capture_active_window_image();
        assert!(result.is_err());
        assert_eq!(
            result.unwrap_err(),
            "Active window capture is only supported on Windows"
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn capture_active_window_save_returns_unsupported_on_non_windows() {
        let result = capture_active_window(None, Format::Png);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("only supported on Windows"));
    }

    // --- bgra_to_rgba edge cases ---

    #[test]
    fn bgra_to_rgba_trailing_bytes_ignored() {
        // chunks_exact_mut skips trailing bytes that don't form a full 4-byte chunk
        let mut pixels = vec![255, 0, 0, 255, 10, 20]; // 4 + 2 trailing
        bgra_to_rgba(&mut pixels);
        // First chunk swapped
        assert_eq!(pixels[0], 0);
        assert_eq!(pixels[2], 255);
        // Trailing bytes untouched
        assert_eq!(pixels[4], 10);
        assert_eq!(pixels[5], 20);
    }

    #[test]
    fn bgra_to_rgba_three_bytes_is_noop() {
        // Less than 4 bytes: no chunks to process
        let mut pixels = vec![1, 2, 3];
        bgra_to_rgba(&mut pixels);
        assert_eq!(pixels, vec![1, 2, 3]);
    }

    #[test]
    fn bgra_to_rgba_large_image_all_swapped() {
        // 100 pixels, all with B=10, G=20, R=30, A=40
        let mut pixels = [10, 20, 30, 40].repeat(100);
        bgra_to_rgba(&mut pixels);
        for chunk in pixels.chunks(4) {
            assert_eq!(chunk[0], 30); // was R, now in B position
            assert_eq!(chunk[1], 20); // G unchanged
            assert_eq!(chunk[2], 10); // was B, now in R position
            assert_eq!(chunk[3], 40); // A unchanged
        }
    }

    // --- capture_screenshot_with additional edge cases ---

    #[test]
    fn capture_screenshot_with_multiple_screens_last_index() {
        let result = capture_screenshot_with(
            5,
            Some(4),
            || Ok("img"),
            Some(PathBuf::from("shot.png")),
            Format::Png,
            &PathBuf::from("."),
            |_| Ok(()),
            |_, _, _| Ok(()),
        )
        .unwrap();
        assert_eq!(result, PathBuf::from("shot.png"));
    }

    #[test]
    fn capture_screenshot_with_capture_error_prevents_save() {
        assert_capture_failure(1, None, Some("out.png"), &["capture"], "capture boom");
    }

    // --- resolve_output_path with different formats ---

    #[test]
    fn resolve_output_path_two_different_formats_have_different_extensions() {
        let png = resolve_output_path(None, Format::Png);
        let jpg = resolve_output_path(None, Format::Jpg);
        assert_ne!(
            png.extension().and_then(|e| e.to_str()),
            jpg.extension().and_then(|e| e.to_str())
        );
    }

    // --- ensure_parent_directory error path ---

    #[test]
    fn ensure_parent_directory_with_only_filename_is_ok() {
        // "file.png" has parent "" which is empty, so no mkdir
        assert!(ensure_parent_directory(Path::new("file.png")).is_ok());
    }

    #[test]
    fn ensure_parent_directory_root_path_is_ok() {
        // "/file.png" parent is "/" which exists
        assert!(ensure_parent_directory(Path::new("/file.png")).is_ok());
    }

    // --- Format trait coverage ---

    #[test]
    fn format_debug_contains_variant_name() {
        assert!(format!("{:?}", Format::Png).contains("Png"));
        assert!(format!("{:?}", Format::Jpg).contains("Jpg"));
        assert!(format!("{:?}", Format::Bmp).contains("Bmp"));
    }

    // --- default_screen_index additional tests ---

    #[test]
    fn default_screen_index_single_primary_returns_zero() {
        assert_eq!(default_screen_index([true]), Some(0));
    }

    #[test]
    fn default_screen_index_single_non_primary_returns_zero() {
        assert_eq!(default_screen_index([false]), Some(0));
    }

    #[test]
    fn default_screen_index_multiple_primaries_returns_first() {
        // Rare but possible: two screens both marked primary
        assert_eq!(default_screen_index([true, true, false]), Some(0));
    }

    #[test]
    fn default_screen_index_primary_in_middle_of_five() {
        assert_eq!(
            default_screen_index([false, false, true, false, false]),
            Some(2)
        );
    }

    // --- bgra_to_rgba additional tests ---

    #[test]
    fn bgra_to_rgba_single_pixel_specific_values() {
        // BGRA [100, 150, 200, 128] → RGBA [200, 150, 100, 128]
        let mut pixels = vec![100, 150, 200, 128];
        bgra_to_rgba(&mut pixels);
        assert_eq!(pixels, vec![200, 150, 100, 128]);
    }

    #[test]
    fn bgra_to_rgba_two_pixels() {
        let mut pixels = vec![
            100, 200, 50, 255, // pixel 0: B=100, G=200, R=50, A=255
            10, 20, 30, 128, // pixel 1: B=10, G=20, R=30, A=128
        ];
        bgra_to_rgba(&mut pixels);
        // pixel 0: R=50, G=200, B=100, A=255
        assert_eq!(&pixels[0..4], &[50, 200, 100, 255]);
        // pixel 1: R=30, G=20, B=10, A=128
        assert_eq!(&pixels[4..8], &[30, 20, 10, 128]);
    }

    // --- capture_screenshot_with: ensure closure order ---

    #[test]
    fn capture_screenshot_with_calls_closures_in_order() {
        let order = RefCell::new(Vec::<&str>::new());

        let _ = capture_screenshot_with(
            1,
            None,
            || {
                order.borrow_mut().push("capture");
                Ok(())
            },
            Some(PathBuf::from("test.png")),
            Format::Png,
            &PathBuf::from("."),
            |_| {
                order.borrow_mut().push("ensure_dir");
                Ok(())
            },
            |_, _, _| {
                order.borrow_mut().push("save");
                Ok(())
            },
        );

        assert_eq!(*order.borrow(), vec!["capture", "ensure_dir", "save"]);
    }

    // --- resolve_output_path consistency ---

    #[test]
    fn resolve_output_path_default_filenames_all_start_with_screenshot() {
        for fmt in [Format::Png, Format::Jpg, Format::Bmp] {
            let path = resolve_output_path(None, fmt);
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            assert!(
                name.starts_with("screenshot_"),
                "expected 'screenshot_' prefix for {fmt:?}, got: {name}"
            );
        }
    }

    #[test]
    fn resolve_output_path_explicit_with_no_extension() {
        let explicit = PathBuf::from("no_ext");
        let result = resolve_output_path(Some(explicit.clone()), Format::Png);
        assert_eq!(result, explicit);
        assert_eq!(result.extension(), None);
    }

    // --- ensure_parent_directory with temp dir ---

    #[test]
    fn ensure_parent_directory_succeeds_for_existing_temp_dir() {
        let path = std::env::temp_dir().join("test_file.png");
        assert!(ensure_parent_directory(&path).is_ok());
    }

    // --- resolve_screen_index property tests ---

    #[test]
    fn resolve_screen_index_always_returns_requested_when_in_range() {
        for count in 1..=10usize {
            for idx in 0..count {
                assert_eq!(
                    resolve_screen_index(count, Some(idx)).unwrap(),
                    idx,
                    "count={count}, idx={idx}"
                );
            }
        }
    }

    #[test]
    fn resolve_screen_index_always_errors_when_out_of_range() {
        for count in 1..=5usize {
            for idx in count..count + 3 {
                assert!(
                    resolve_screen_index(count, Some(idx)).is_err(),
                    "count={count}, idx={idx} should be out of range"
                );
            }
        }
    }

    // =========================================================================
    // Format — additional coverage
    // =========================================================================

    #[test]
    fn format_default_variant_extension_is_png() {
        let f = Format::default();
        assert_eq!(f.extension(), "png");
    }

    #[test]
    fn format_to_image_format_png_roundtrip() {
        assert_eq!(Format::Png.to_image_format(), ImageFormat::Png);
    }

    #[test]
    fn format_to_image_format_jpg_is_jpeg() {
        assert_eq!(Format::Jpg.to_image_format(), ImageFormat::Jpeg);
    }

    #[test]
    fn format_to_image_format_bmp() {
        assert_eq!(Format::Bmp.to_image_format(), ImageFormat::Bmp);
    }

    #[test]
    fn format_clone_preserves_variant() {
        let f = Format::Jpg;
        let f2 = f;
        assert_eq!(f.extension(), f2.extension());
    }

    #[test]
    fn format_debug_is_non_empty() {
        assert!(!format!("{:?}", Format::Png).is_empty());
        assert!(!format!("{:?}", Format::Jpg).is_empty());
        assert!(!format!("{:?}", Format::Bmp).is_empty());
    }

    // =========================================================================
    // ensure_parent_directory — additional coverage
    // =========================================================================

    #[test]
    fn ensure_parent_directory_root_path_succeeds() {
        // Path with no parent (just filename) should succeed
        assert!(ensure_parent_directory(std::path::Path::new("file.png")).is_ok());
    }

    #[test]
    fn ensure_parent_directory_nested_tmp_path() {
        let dir = std::env::temp_dir().join(format!("rustshot-nested-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("nested/deep/file.png");
        ensure_parent_directory(&path).unwrap();
        assert!(path.parent().unwrap().is_dir());
        assert!(!path.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    // =========================================================================
    // resolve_output_path_in_dir — additional coverage
    // =========================================================================

    #[test]
    fn resolve_output_path_in_dir_explicit_path_ignores_dir() {
        let dir = PathBuf::from("/should/be/ignored");
        let explicit = PathBuf::from("/custom/shot.png");
        let result = resolve_output_path_in_dir(Some(explicit.clone()), Format::Png, &dir);
        assert_eq!(result, explicit);
    }

    #[test]
    fn resolve_output_path_in_dir_none_uses_dir() {
        let dir = PathBuf::from("/my/screenshots");
        let result = resolve_output_path_in_dir(None, Format::Png, &dir);
        assert_eq!(result.parent().unwrap(), dir.as_path());
    }

    #[test]
    fn resolve_output_path_in_dir_jpg_extension() {
        let dir = PathBuf::from("/tmp");
        let result = resolve_output_path_in_dir(None, Format::Jpg, &dir);
        assert_eq!(result.extension().and_then(|e| e.to_str()), Some("jpg"));
    }

    #[test]
    fn resolve_output_path_in_dir_bmp_extension() {
        let dir = PathBuf::from("/tmp");
        let result = resolve_output_path_in_dir(None, Format::Bmp, &dir);
        assert_eq!(result.extension().and_then(|e| e.to_str()), Some("bmp"));
    }

    #[test]
    fn resolve_output_path_in_dir_png_extension() {
        let dir = PathBuf::from("/tmp");
        let result = resolve_output_path_in_dir(None, Format::Png, &dir);
        assert_eq!(result.extension().and_then(|e| e.to_str()), Some("png"));
    }

    #[test]
    fn resolve_output_path_in_dir_filename_starts_with_screenshot() {
        let dir = PathBuf::from("/tmp");
        let result = resolve_output_path_in_dir(None, Format::Png, &dir);
        let stem = result.file_stem().and_then(|n| n.to_str()).unwrap();
        assert!(stem.starts_with("screenshot_"));
    }

    #[test]
    fn resolve_output_path_in_dir_timestamp_is_25_chars() {
        let dir = PathBuf::from("/tmp");
        let result = resolve_output_path_in_dir(None, Format::Png, &dir);
        let stem = result.file_stem().and_then(|n| n.to_str()).unwrap();
        let ts = &stem["screenshot_".len()..];
        assert_eq!(ts.len(), 25); // YYYYMMDD_HHMMSS_NNNNNNNNN
    }

    // =========================================================================
    // default_screen_index — additional coverage
    // =========================================================================

    #[test]
    fn default_screen_index_all_primary_returns_first() {
        assert_eq!(default_screen_index(vec![true, true, true]), Some(0));
    }

    #[test]
    fn default_screen_index_single_non_primary_returns_some_0() {
        assert_eq!(default_screen_index(vec![false]), Some(0));
    }

    #[test]
    fn default_screen_index_empty_returns_none() {
        assert_eq!(default_screen_index(Vec::<bool>::new()), None);
    }

    #[test]
    fn default_screen_index_primary_at_index_2() {
        assert_eq!(
            default_screen_index(vec![false, false, true, false]),
            Some(2)
        );
    }

    // =========================================================================
    // bgra_to_rgba — additional coverage
    // =========================================================================

    #[test]
    fn bgra_to_rgba_single_pixel() {
        let mut data = vec![30u8, 20, 10, 255]; // BGRA
        bgra_to_rgba(&mut data);
        assert_eq!(data, vec![10, 20, 30, 255]); // RGBA
    }

    #[test]
    fn bgra_to_rgba_two_swaps_restore_original() {
        let original = vec![100u8, 150, 200, 255, 10, 20, 30, 128];
        let mut data = original.clone();
        bgra_to_rgba(&mut data);
        bgra_to_rgba(&mut data);
        assert_eq!(data, original);
    }

    #[test]
    fn bgra_to_rgba_preserves_alpha() {
        let mut data = vec![0u8, 0, 0, 42];
        bgra_to_rgba(&mut data);
        assert_eq!(data[3], 42);
    }

    #[test]
    fn bgra_to_rgba_empty_buffer_is_noop() {
        let mut data: Vec<u8> = vec![];
        bgra_to_rgba(&mut data);
        assert!(data.is_empty());
    }

    #[test]
    fn bgra_to_rgba_preserves_green() {
        let mut data = vec![0u8, 128, 0, 255];
        bgra_to_rgba(&mut data);
        assert_eq!(data[1], 128); // green unchanged
    }

    // =========================================================================
    // capture_screenshot_with — DI tests
    // =========================================================================

    #[test]
    fn capture_screenshot_with_save_failure_propagates() {
        assert_capture_failure(
            1,
            Some(0),
            None,
            &["capture", "ensure_dir", "save"],
            "disk full",
        );
    }

    #[test]
    fn capture_screenshot_with_capture_failure_propagates() {
        assert_capture_failure(1, Some(0), None, &["capture"], "no screen");
    }

    #[test]
    fn capture_screenshot_with_ensure_dir_failure_propagates() {
        assert_capture_failure(
            1,
            Some(0),
            None,
            &["capture", "ensure_dir"],
            "permission denied",
        );
    }

    #[test]
    fn capture_screenshot_with_zero_screens_returns_error() {
        assert_capture_failure(0, Some(0), Some("out.png"), &[], "No screens detected");
    }

    // =========================================================================
    // get_screenshots_dir
    // =========================================================================

    #[test]
    fn get_screenshots_dir_ends_with_rustshot() {
        let dir = get_screenshots_dir();
        assert_eq!(dir.file_name().and_then(|n| n.to_str()), Some("RustShot"));
    }

    #[test]
    fn get_screenshots_dir_is_consistent() {
        let d1 = get_screenshots_dir();
        let d2 = get_screenshots_dir();
        assert_eq!(d1, d2);
    }

    // =========================================================================
    // list_screens
    // =========================================================================

    #[test]
    fn list_screens_returns_string() {
        let result = list_screens();
        // Should either succeed with screen info or fail gracefully
        // On CI/headless it might fail, but should not panic
        let _ = result;
    }

    // =========================================================================
    // save_image_optimized
    // =========================================================================

    #[test]
    fn save_image_optimized_png() {
        let img = image::RgbaImage::from_pixel(8, 8, image::Rgba([255, 0, 0, 255]));
        let dir = std::env::temp_dir().join("rustshot_test_save_opt_png");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test.png");

        save_image_optimized(&img, &path, Format::Png).unwrap();
        assert!(path.exists());
        // Verify it's a valid PNG by re-reading
        let loaded = image::open(&path).unwrap().to_rgba8();
        assert_eq!(loaded.dimensions(), (8, 8));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_image_optimized_jpg() {
        let img = image::RgbaImage::from_pixel(8, 8, image::Rgba([0, 255, 0, 255]));
        let dir = std::env::temp_dir().join("rustshot_test_save_opt_jpg");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test.jpg");

        save_image_optimized(&img, &path, Format::Jpg).unwrap();
        assert!(path.exists());
        let loaded = image::open(&path).unwrap().to_rgba8();
        assert_eq!(loaded.dimensions(), (8, 8));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_image_optimized_bmp() {
        let img = image::RgbaImage::from_pixel(8, 8, image::Rgba([0, 0, 255, 255]));
        let dir = std::env::temp_dir().join("rustshot_test_save_opt_bmp");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test.bmp");

        save_image_optimized(&img, &path, Format::Bmp).unwrap();
        assert!(path.exists());
        let loaded = image::open(&path).unwrap().to_rgba8();
        assert_eq!(loaded.dimensions(), (8, 8));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_image_optimized_invalid_path() {
        let img = image::RgbaImage::from_pixel(2, 2, image::Rgba([0, 0, 0, 255]));
        let path = std::path::Path::new("/nonexistent_dir_xyz/impossible/test.png");

        let result = save_image_optimized(&img, path, Format::Png);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Failed to create file"));
    }

    // -------------------------------------------------------------------------
    // capture_active_window platform tests
    // -------------------------------------------------------------------------

    #[cfg(not(windows))]
    #[test]
    fn capture_active_window_image_returns_unsupported_on_linux() {
        let result = capture_active_window_image();
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("only supported on Windows"));
    }

    #[cfg(not(windows))]
    #[test]
    fn capture_active_window_in_dir_returns_unsupported_on_linux() {
        let dir = std::env::temp_dir();
        let result = capture_active_window_in_dir(None, Format::Png, &dir);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("only supported on Windows"));
    }

    // -------------------------------------------------------------------------
    // save_image_optimized format tests
    // -------------------------------------------------------------------------

    #[test]
    fn save_image_optimized_png_creates_valid_file() {
        let dir = std::env::temp_dir().join("rustshot_test_save_png");
        let path = save_test_image(&dir, "test.png", [255, 0, 0, 255], Format::Png);

        let bytes = std::fs::read(&path).unwrap();
        assert!(bytes.len() > 8);
        // PNG magic bytes
        assert_eq!(&bytes[..4], &[0x89, b'P', b'N', b'G']);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_image_optimized_jpg_creates_valid_file() {
        let dir = std::env::temp_dir().join("rustshot_test_save_jpg");
        let path = save_test_image(&dir, "test.jpg", [0, 255, 0, 255], Format::Jpg);

        let bytes = std::fs::read(&path).unwrap();
        assert!(bytes.len() > 2);
        // JPEG magic bytes
        assert_eq!(&bytes[..2], &[0xFF, 0xD8]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_image_optimized_bmp_creates_valid_file() {
        let dir = std::env::temp_dir().join("rustshot_test_save_bmp");
        let path = save_test_image(&dir, "test.bmp", [0, 0, 255, 255], Format::Bmp);

        let bytes = std::fs::read(&path).unwrap();
        assert!(bytes.len() > 2);
        // BMP magic bytes
        assert_eq!(&bytes[..2], b"BM");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_image_optimized_1x1_pixel_png() {
        let dir = std::env::temp_dir().join("rustshot_test_save_1x1");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("1x1.png");

        let img = image::RgbaImage::from_pixel(1, 1, image::Rgba([128, 64, 32, 255]));
        save_image_optimized(&img, &path, Format::Png).unwrap();

        let loaded = image::open(&path).unwrap().to_rgba8();
        assert_eq!(loaded.get_pixel(0, 0), &image::Rgba([128, 64, 32, 255]));

        let _ = std::fs::remove_dir_all(&dir);
    }

    // -------------------------------------------------------------------------
    // capture_screenshot_in_dir / capture_screenshot delegation
    // -------------------------------------------------------------------------

    #[test]
    fn capture_screenshot_with_explicit_path_in_dir_returns_explicit_path() {
        let dir = std::env::temp_dir().join("rustshot_test_csid");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let explicit_path = dir.join("explicit.png");
        let result = capture_screenshot_with(
            2,
            Some(0),
            || {
                Ok(image::RgbaImage::from_pixel(
                    2,
                    2,
                    image::Rgba([0, 0, 0, 255]),
                ))
            },
            Some(explicit_path.clone()),
            Format::Png,
            &dir,
            |_| Ok(()),
            |_img, _path, _fmt| Ok(()),
        );
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), explicit_path);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn capture_screenshot_with_no_path_generates_path_in_dir() {
        let dir = std::env::temp_dir().join("rustshot_test_csid2");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let result = capture_screenshot_with(
            1,
            Some(0),
            || {
                Ok(image::RgbaImage::from_pixel(
                    2,
                    2,
                    image::Rgba([0, 0, 0, 255]),
                ))
            },
            None,
            Format::Jpg,
            &dir,
            |_| Ok(()),
            |_img, _path, _fmt| Ok(()),
        );
        assert!(result.is_ok());
        let path = result.unwrap();
        assert_eq!(path.extension().unwrap(), "jpg");
        assert_eq!(path.parent().unwrap(), dir);

        let _ = std::fs::remove_dir_all(&dir);
    }

    // -------------------------------------------------------------------------
    // bgra_to_rgba additional edge cases
    // -------------------------------------------------------------------------

    #[test]
    fn bgra_to_rgba_exact_8_pixels() {
        let mut buf: Vec<u8> = (0..32).collect();
        let original = buf.clone();
        bgra_to_rgba(&mut buf);
        // R and B swapped for each pixel
        for i in 0..8 {
            let base = i * 4;
            assert_eq!(buf[base], original[base + 2]); // R = old B
            assert_eq!(buf[base + 1], original[base + 1]); // G unchanged
            assert_eq!(buf[base + 2], original[base]); // B = old R
            assert_eq!(buf[base + 3], original[base + 3]); // A unchanged
        }
    }

    #[test]
    fn bgra_to_rgba_5_extra_bytes_ignored() {
        let mut buf = vec![10, 20, 30, 40, 50, 60, 70, 80, 99];
        bgra_to_rgba(&mut buf);
        // First pixel swapped
        assert_eq!(buf[0], 30);
        assert_eq!(buf[2], 10);
        // Second pixel swapped
        assert_eq!(buf[4], 70);
        assert_eq!(buf[6], 50);
        // Extra byte untouched
        assert_eq!(buf[8], 99);
    }

    // -------------------------------------------------------------------------
    // Format additional tests
    // -------------------------------------------------------------------------

    #[test]
    fn format_all_variants_have_distinct_extensions() {
        let exts: Vec<&str> = [Format::Png, Format::Jpg, Format::Bmp]
            .iter()
            .map(|f| f.extension())
            .collect();
        assert_eq!(exts.len(), 3);
        assert_ne!(exts[0], exts[1]);
        assert_ne!(exts[1], exts[2]);
        assert_ne!(exts[0], exts[2]);
    }

    #[test]
    fn format_all_variants_have_distinct_image_formats() {
        let fmts: Vec<image::ImageFormat> = [Format::Png, Format::Jpg, Format::Bmp]
            .iter()
            .map(|f| f.to_image_format())
            .collect();
        assert_ne!(fmts[0], fmts[1]);
        assert_ne!(fmts[1], fmts[2]);
    }

    // -------------------------------------------------------------------------
    // ensure_parent_directory additional tests
    // -------------------------------------------------------------------------

    #[test]
    fn ensure_parent_directory_unicode_path() {
        let dir = std::env::temp_dir().join("rustshot_тест_юникод");
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("file.png");
        assert!(ensure_parent_directory(&path).is_ok());
        assert!(dir.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ensure_parent_directory_already_exists_is_ok() {
        let dir = std::env::temp_dir().join("rustshot_existing_dir_test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("file.png");
        assert!(ensure_parent_directory(&path).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -------------------------------------------------------------------------
    // bgra_to_rgba edge cases
    // -------------------------------------------------------------------------

    #[test]
    fn bgra_to_rgba_single_pixel_swaps_r_and_b() {
        // BGRA [10, 20, 30, 255] -> RGBA [30, 20, 10, 255]
        let mut pixels = vec![10u8, 20, 30, 255];
        bgra_to_rgba(&mut pixels);
        assert_eq!(pixels, vec![30, 20, 10, 255]);
    }

    #[test]
    fn bgra_to_rgba_preserves_alpha_channel() {
        let mut pixels = vec![0u8, 0, 0, 128];
        bgra_to_rgba(&mut pixels);
        assert_eq!(pixels[3], 128);
    }

    #[test]
    fn bgra_to_rgba_white_pixel_unchanged() {
        // White: [255,255,255,255] - swapping R and B when both are 255 is identity
        let mut pixels = vec![255u8, 255, 255, 255];
        bgra_to_rgba(&mut pixels);
        assert_eq!(pixels, vec![255, 255, 255, 255]);
    }

    #[test]
    fn bgra_to_rgba_empty_slice_is_noop() {
        let mut pixels: Vec<u8> = vec![];
        bgra_to_rgba(&mut pixels);
        assert!(pixels.is_empty());
    }

    #[test]
    fn bgra_to_rgba_two_pixels_verify_both_swapped() {
        let mut pixels = vec![
            10, 20, 30, 255, // pixel 1: B=10, G=20, R=30, A=255
            40, 50, 60, 128, // pixel 2: B=40, G=50, R=60, A=128
        ];
        bgra_to_rgba(&mut pixels);
        assert_eq!(pixels[0], 30); // R was at index 2
        assert_eq!(pixels[2], 10); // B was at index 0
        assert_eq!(pixels[4], 60); // R was at index 6
        assert_eq!(pixels[6], 40); // B was at index 4
    }

    // -------------------------------------------------------------------------
    // benchmark_screen_count_from_result edge cases
    // -------------------------------------------------------------------------

    #[test]
    fn benchmark_screen_count_from_result_error_passthrough() {
        let result: Result<Vec<i32>, String> = Err("enumeration failed".to_string());
        let count = benchmark_screen_count_from_result(result);
        assert_eq!(count, Err("enumeration failed".to_string()));
    }

    #[test]
    fn benchmark_screen_count_from_result_empty_vec_is_error() {
        let result: Result<Vec<i32>, String> = Ok(vec![]);
        let count = benchmark_screen_count_from_result(result);
        assert_eq!(count, Err("No screens detected".to_string()));
    }

    #[test]
    fn benchmark_screen_count_from_result_three_screens() {
        let result: Result<Vec<i32>, String> = Ok(vec![1, 2, 3]);
        assert_eq!(benchmark_screen_count_from_result(result), Ok(3));
    }

    // -------------------------------------------------------------------------
    // benchmark_first_screen_from_result edge cases
    // -------------------------------------------------------------------------

    #[test]
    fn benchmark_first_screen_from_result_returns_first_element() {
        let result: Result<Vec<&str>, String> = Ok(vec!["primary", "secondary"]);
        assert_eq!(benchmark_first_screen_from_result(result), Ok("primary"));
    }

    #[test]
    fn benchmark_first_screen_from_result_empty_vec_is_error() {
        let result: Result<Vec<i32>, String> = Ok(vec![]);
        assert_eq!(
            benchmark_first_screen_from_result(result),
            Err("No screens detected".to_string())
        );
    }

    // -------------------------------------------------------------------------
    // save_image_optimized to real files
    // -------------------------------------------------------------------------

    #[test]
    fn save_image_optimized_png_creates_file() {
        let dir = std::env::temp_dir().join("rustshot_save_png_test");
        let path = save_test_image(&dir, "test.png", [255, 0, 0, 255], Format::Png);
        assert!(path.exists());
        assert!(std::fs::metadata(&path).unwrap().len() > 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_image_optimized_jpg_creates_file() {
        let dir = std::env::temp_dir().join("rustshot_save_jpg_test");
        let path = save_test_image(&dir, "test.jpg", [0, 255, 0, 255], Format::Jpg);
        assert!(path.exists());
        assert!(std::fs::metadata(&path).unwrap().len() > 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_image_optimized_bmp_creates_file() {
        let dir = std::env::temp_dir().join("rustshot_save_bmp_test");
        let path = save_test_image(&dir, "test.bmp", [0, 0, 255, 255], Format::Bmp);
        assert!(path.exists());
        assert!(std::fs::metadata(&path).unwrap().len() > 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -------------------------------------------------------------------------
    // benchmark_rgb_image_from_rgba
    // -------------------------------------------------------------------------

    #[test]
    fn benchmark_rgb_image_from_rgba_drops_alpha() {
        let rgba = image::RgbaImage::from_pixel(2, 2, image::Rgba([100, 150, 200, 128]));
        let rgb = benchmark_rgb_image_from_rgba(&rgba);
        assert_eq!(rgb.width(), 2);
        assert_eq!(rgb.height(), 2);
        // RGB image has 3 bytes per pixel
        assert_eq!(rgb.as_raw().len(), 2 * 2 * 3);
        // First pixel should be [100, 150, 200]
        assert_eq!(rgb.as_raw()[0], 100);
        assert_eq!(rgb.as_raw()[1], 150);
        assert_eq!(rgb.as_raw()[2], 200);
    }

    #[test]
    fn benchmark_rgb_image_from_rgba_preserves_dimensions() {
        let rgba = image::RgbaImage::new(10, 20);
        let rgb = benchmark_rgb_image_from_rgba(&rgba);
        assert_eq!(rgb.width(), 10);
        assert_eq!(rgb.height(), 20);
    }

    // -------------------------------------------------------------------------
    // default_screen_index edge cases
    // -------------------------------------------------------------------------

    #[test]
    fn default_screen_index_single_primary() {
        assert_eq!(default_screen_index([true]), Some(0));
    }

    #[test]
    fn default_screen_index_single_non_primary() {
        assert_eq!(default_screen_index([false]), Some(0));
    }

    #[test]
    fn default_screen_index_first_is_primary() {
        assert_eq!(default_screen_index([true, false, false]), Some(0));
    }

    // -------------------------------------------------------------------------
    // Format edge cases
    // -------------------------------------------------------------------------

    // -------------------------------------------------------------------------
    // resolve_screen_index additional edge cases
    // -------------------------------------------------------------------------

    #[test]
    fn resolve_screen_index_zero_screens_none_is_err() {
        assert!(resolve_screen_index(0, None).is_err());
    }

    #[test]
    fn resolve_screen_index_zero_screens_some_is_err() {
        assert!(resolve_screen_index(0, Some(0)).is_err());
    }

    #[test]
    fn resolve_screen_index_zero_screens_mentions_no_screens() {
        let err = resolve_screen_index(0, None).unwrap_err();
        assert!(err.contains("No screens"));
    }

    #[test]
    fn resolve_screen_index_last_valid() {
        assert_eq!(resolve_screen_index(3, Some(2)), Ok(2));
    }

    #[test]
    fn resolve_screen_index_first_invalid() {
        assert!(resolve_screen_index(3, Some(3)).is_err());
    }

    #[test]
    fn resolve_screen_index_error_shows_valid_range() {
        let err = resolve_screen_index(3, Some(5)).unwrap_err();
        assert!(
            err.contains("0-2"),
            "error should mention valid range: {err}"
        );
    }

    #[test]
    fn resolve_screen_index_one_screen_default_is_zero() {
        assert_eq!(resolve_screen_index(1, None), Ok(0));
    }

    #[test]
    fn resolve_screen_index_one_screen_explicit_zero_ok() {
        assert_eq!(resolve_screen_index(1, Some(0)), Ok(0));
    }

    #[test]
    fn resolve_screen_index_one_screen_explicit_one_fails() {
        assert!(resolve_screen_index(1, Some(1)).is_err());
    }

    // -------------------------------------------------------------------------
    // resolve_output_path_in_dir tests
    // -------------------------------------------------------------------------

    #[test]
    fn resolve_output_path_in_dir_explicit_path_returned() {
        let p = resolve_output_path_in_dir(
            Some(PathBuf::from("/tmp/my.png")),
            Format::Png,
            Path::new("/screenshots"),
        );
        assert_eq!(p, PathBuf::from("/tmp/my.png"));
    }

    #[test]
    fn resolve_output_path_in_dir_generated_has_correct_extension() {
        let p = resolve_output_path_in_dir(None, Format::Jpg, Path::new("/screenshots"));
        assert!(
            p.extension().and_then(|e| e.to_str()) == Some("jpg"),
            "expected .jpg extension, got: {p:?}"
        );
    }

    #[test]
    fn resolve_output_path_in_dir_generated_starts_with_dir() {
        let dir = Path::new("/my/screenshots");
        let p = resolve_output_path_in_dir(None, Format::Png, dir);
        assert!(
            p.starts_with(dir),
            "path should start with {dir:?}, got: {p:?}"
        );
    }

    #[test]
    fn resolve_output_path_in_dir_generated_contains_screenshot() {
        let p = resolve_output_path_in_dir(None, Format::Bmp, Path::new("/tmp"));
        let name = p.file_name().unwrap().to_str().unwrap();
        assert!(
            name.starts_with("screenshot_"),
            "name should start with screenshot_, got: {name}"
        );
    }

    #[test]
    fn resolve_output_path_in_dir_each_format_extension() {
        for (fmt, ext) in [
            (Format::Png, "png"),
            (Format::Jpg, "jpg"),
            (Format::Bmp, "bmp"),
        ] {
            let p = resolve_output_path_in_dir(None, fmt, Path::new("/tmp"));
            assert_eq!(p.extension().and_then(|e| e.to_str()), Some(ext));
        }
    }

    // -------------------------------------------------------------------------
    // ensure_parent_directory tests
    // -------------------------------------------------------------------------

    #[test]
    fn ensure_parent_directory_creates_missing_dir() {
        let dir = std::env::temp_dir().join("rustshot_test_ensure_parent");
        let _ = std::fs::remove_dir_all(&dir);
        let file = dir.join("subdir").join("file.txt");
        ensure_parent_directory(&file).unwrap();
        assert!(file.parent().unwrap().exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ensure_parent_directory_existing_dir_ok() {
        let dir = std::env::temp_dir();
        let file = dir.join("existing_file.txt");
        assert!(ensure_parent_directory(&file).is_ok());
    }

    #[test]
    fn ensure_parent_directory_root_path_ok() {
        // A path like "file.txt" with no parent should succeed
        assert!(ensure_parent_directory(Path::new("file.txt")).is_ok());
    }

    // -------------------------------------------------------------------------
    // default_screen_index additional tests
    // -------------------------------------------------------------------------

    #[test]
    fn default_screen_index_empty() {
        let empty: Vec<bool> = vec![];
        assert_eq!(default_screen_index(empty), None);
    }

    #[test]
    fn default_screen_index_primary_in_middle() {
        assert_eq!(default_screen_index([false, true, false]), Some(1));
    }

    #[test]
    fn default_screen_index_primary_last() {
        assert_eq!(default_screen_index([false, false, true]), Some(2));
    }

    #[test]
    fn default_screen_index_two_primaries_picks_earlier() {
        assert_eq!(default_screen_index([false, true, true]), Some(1));
    }

    #[test]
    fn default_screen_index_no_primary_returns_first() {
        assert_eq!(default_screen_index([false, false, false]), Some(0));
    }

    // -------------------------------------------------------------------------
    // save_image_optimized additional tests
    // -------------------------------------------------------------------------

    #[test]
    fn save_image_optimized_1x1_pixel_all_formats() {
        for (fmt, ext) in [
            (Format::Png, "png"),
            (Format::Jpg, "jpg"),
            (Format::Bmp, "bmp"),
        ] {
            let dir = std::env::temp_dir().join(format!("rustshot_test_1x1_{ext}"));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join(format!("pixel.{ext}"));

            let img = image::RgbaImage::from_pixel(1, 1, image::Rgba([128, 64, 32, 255]));
            save_image_optimized(&img, &path, fmt).unwrap();
            assert!(path.exists(), "file should exist for format {ext}");
            assert!(std::fs::metadata(&path).unwrap().len() > 0);

            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn save_image_optimized_transparent_pixel_png() {
        let dir = std::env::temp_dir().join("rustshot_test_transparent");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("transparent.png");

        let img = image::RgbaImage::from_pixel(2, 2, image::Rgba([0, 0, 0, 0]));
        save_image_optimized(&img, &path, Format::Png).unwrap();

        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(&bytes[..4], &[0x89, b'P', b'N', b'G']);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_image_optimized_invalid_path_returns_error() {
        let img = image::RgbaImage::from_pixel(1, 1, image::Rgba([0, 0, 0, 255]));
        let result =
            save_image_optimized(&img, Path::new("/nonexistent/dir/file.png"), Format::Png);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Failed to create file"));
    }

    // -------------------------------------------------------------------------
    // save_image_optimized — JPEG with transparent pixel (alpha channel drop)
    // -------------------------------------------------------------------------

    #[test]
    fn save_image_optimized_jpg_drops_alpha_channel() {
        let dir = std::env::temp_dir().join(format!(
            "rustshot-jpg-alpha-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("alpha.jpg");
        // Image with 50% transparent red pixel
        let img = image::RgbaImage::from_pixel(2, 2, image::Rgba([255, 0, 0, 128]));
        save_image_optimized(&img, &path, Format::Jpg).unwrap();
        // JPEG file should exist and be non-empty
        let size = std::fs::metadata(&path).unwrap().len();
        assert!(size > 0, "JPEG file should be non-empty");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -------------------------------------------------------------------------
    // default_screen_index — multiple primaries picks first primary
    // -------------------------------------------------------------------------

    #[test]
    fn default_screen_index_multiple_primaries_picks_first() {
        let index = default_screen_index([false, true, true, false]).unwrap();
        assert_eq!(index, 1, "should pick the first primary screen");
    }

    #[test]
    fn default_screen_index_single_screen_primary_returns_zero() {
        let index = default_screen_index([true]).unwrap();
        assert_eq!(index, 0);
    }

    #[test]
    fn default_screen_index_single_screen_not_primary_returns_zero() {
        // Fallback to first screen when no primary flag
        let index = default_screen_index([false]).unwrap();
        assert_eq!(index, 0);
    }

    // -------------------------------------------------------------------------
    // capture_screenshot_with — screen_index: None
    // -------------------------------------------------------------------------

    #[test]
    fn capture_screenshot_with_none_screen_index_uses_default() {
        let result = capture_screenshot_with(
            3,
            None, // None triggers resolve_screen_index(3, None) → Ok(0)
            || Ok("fake"),
            None,
            Format::Png,
            &PathBuf::from("/tmp/shots"),
            |_| Ok(()),
            |_, _, _| Ok(()),
        );
        assert!(result.is_ok());
    }

    // -------------------------------------------------------------------------
    // benchmark helpers — additional edge cases
    // -------------------------------------------------------------------------

    #[test]
    fn benchmark_screen_count_from_result_single_screen() {
        assert_eq!(benchmark_screen_count_from_result(Ok(vec![42])).unwrap(), 1);
    }

    #[test]
    fn benchmark_first_screen_from_result_error_passthrough() {
        let result: Result<i32, String> =
            benchmark_first_screen_from_result(Err("no screens".to_string()));
        assert_eq!(result.unwrap_err(), "no screens");
    }

    #[test]
    fn benchmark_rgb_image_from_rgba_preserves_pixel_colors() {
        let mut img = image::RgbaImage::new(1, 1);
        img.put_pixel(0, 0, image::Rgba([100, 150, 200, 255]));
        let rgb = benchmark_rgb_image_from_rgba(&img);
        let pixel = rgb.get_pixel(0, 0);
        assert_eq!(pixel[0], 100); // R
        assert_eq!(pixel[1], 150); // G
        assert_eq!(pixel[2], 200); // B
    }

    // -------------------------------------------------------------------------
    // bgra_to_rgba — 3-byte remainder is ignored
    // -------------------------------------------------------------------------

    #[test]
    fn bgra_to_rgba_three_trailing_bytes_untouched() {
        let mut pixels = vec![10, 20, 30, 255, 1, 2, 3]; // 1 full pixel + 3 remainder
        bgra_to_rgba(&mut pixels);
        // Full pixel: B=10, G=20, R=30, A=255 → R=30, G=20, B=10, A=255
        assert_eq!(pixels[0], 30);
        assert_eq!(pixels[2], 10);
        // Remainder bytes unchanged
        assert_eq!(pixels[4], 1);
        assert_eq!(pixels[5], 2);
        assert_eq!(pixels[6], 3);
    }

    // -------------------------------------------------------------------------
    // save_image_optimized — 2x2 image produces valid files
    // -------------------------------------------------------------------------

    #[test]
    fn save_image_optimized_2x2_all_formats() {
        let dir = std::env::temp_dir().join(format!(
            "rustshot-2x2-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let img = image::RgbaImage::from_fn(2, 2, |x, y| {
            image::Rgba([(x * 100) as u8, (y * 100) as u8, 128, 255])
        });

        for (fmt, ext) in [
            (Format::Png, "png"),
            (Format::Jpg, "jpg"),
            (Format::Bmp, "bmp"),
        ] {
            let path = dir.join(format!("test.{ext}"));
            save_image_optimized(&img, &path, fmt).unwrap();
            assert!(path.exists(), "{ext} file should exist");
            assert!(
                std::fs::metadata(&path).unwrap().len() > 0,
                "{ext} file should be non-empty"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    // -------------------------------------------------------------------------
    // capture_active_window_platform — error message on non-windows
    // -------------------------------------------------------------------------

    #[cfg(not(windows))]
    #[test]
    fn capture_active_window_error_message_mentions_windows() {
        let err = capture_active_window_image().unwrap_err();
        assert!(
            err.contains("Windows"),
            "error should mention Windows: {err}"
        );
    }

    // -------------------------------------------------------------------------
    // resolve_output_path_in_dir — two consecutive calls produce different names
    // -------------------------------------------------------------------------

    #[test]
    fn resolve_output_path_in_dir_two_calls_produce_different_names() {
        let dir = PathBuf::from("/tmp/test-shots");
        let p1 = resolve_output_path_in_dir(None, Format::Png, &dir);
        std::thread::sleep(std::time::Duration::from_millis(1));
        let p2 = resolve_output_path_in_dir(None, Format::Png, &dir);
        assert_ne!(p1, p2, "two default paths should differ due to timestamp");
    }

    // -------------------------------------------------------------------------
    // list_screens — does not panic and returns consistent results
    // -------------------------------------------------------------------------

    #[test]
    fn list_screens_returns_consistent_results() {
        let first = list_screens();
        let second = list_screens();
        assert_eq!(first, second);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn list_screens_reports_the_private_x11_display() {
        if crate::desktop_test::run_on_private_display() {
            assert_eq!(list_screens(), ["Screen 0: 320x240"]);
        }
    }

    // --- save_image_optimized (additional coverage) ---

    fn make_patterned_image(width: u32, height: u32) -> image::RgbaImage {
        let mut img = image::RgbaImage::new(width, height);
        for (x, y, pixel) in img.enumerate_pixels_mut() {
            *pixel = image::Rgba([(x % 256) as u8, (y % 256) as u8, ((x + y) % 256) as u8, 255]);
        }
        img
    }

    #[test]
    fn save_image_optimized_png_is_lossless_roundtrip() {
        let dir = std::env::temp_dir().join("rustshot_test_png_lossless");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("exact.png");
        let img = make_patterned_image(16, 16);
        save_image_optimized(&img, &path, Format::Png).unwrap();
        let loaded = image::open(&path).unwrap().to_rgba8();
        assert_eq!(img.as_raw(), loaded.as_raw());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_image_optimized_large_256x256() {
        let dir = std::env::temp_dir().join("rustshot_test_large256");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("large.png");
        let img = make_patterned_image(256, 256);
        save_image_optimized(&img, &path, Format::Png).unwrap();
        let loaded = image::open(&path).unwrap().to_rgba8();
        assert_eq!(loaded.dimensions(), (256, 256));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_image_optimized_bmp_non_square_dimensions() {
        let dir = std::env::temp_dir().join("rustshot_test_bmp_nonsquare");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("rect.bmp");
        let img = make_patterned_image(13, 7);
        save_image_optimized(&img, &path, Format::Bmp).unwrap();
        let loaded = image::open(&path).unwrap();
        assert_eq!(loaded.width(), 13);
        assert_eq!(loaded.height(), 7);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_image_optimized_jpg_file_is_smaller_than_raw() {
        let dir = std::env::temp_dir().join("rustshot_test_jpg_size");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("compressed.jpg");
        let img = make_patterned_image(64, 64);
        save_image_optimized(&img, &path, Format::Jpg).unwrap();
        let raw_size = 64 * 64 * 4; // RGBA raw bytes
        let file_size = std::fs::metadata(&path).unwrap().len();
        assert!(file_size < raw_size as u64);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_image_optimized_png_file_size_is_positive() {
        let dir = std::env::temp_dir().join("rustshot_test_png_size");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("size.png");
        let img = make_patterned_image(4, 4);
        save_image_optimized(&img, &path, Format::Png).unwrap();
        assert!(std::fs::metadata(&path).unwrap().len() > 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_image_optimized_all_formats_same_image() {
        let dir = std::env::temp_dir().join("rustshot_test_all_fmts");
        let _ = std::fs::create_dir_all(&dir);
        let img = make_patterned_image(8, 8);
        for (fmt, ext) in [
            (Format::Png, "png"),
            (Format::Jpg, "jpg"),
            (Format::Bmp, "bmp"),
        ] {
            let path = dir.join(format!("out.{ext}"));
            save_image_optimized(&img, &path, fmt).unwrap();
            let loaded = image::open(&path).unwrap();
            assert_eq!(loaded.width(), 8);
            assert_eq!(loaded.height(), 8);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- bgra_to_rgba: Requirement 14.5 — large buffer length preserved ---

    #[test]
    fn bgra_to_rgba_large_buffer_length_preserved() {
        // 1000 pixels = 4000 bytes, plus 3 trailing bytes
        let len = 1000 * 4 + 3;
        let mut buf: Vec<u8> = (0..len).map(|i| (i % 256) as u8).collect();
        let original_len = buf.len();
        bgra_to_rgba(&mut buf);
        assert_eq!(buf.len(), original_len);
    }

    // =========================================================================
    // Task 1.5 — Gap-filling tests for capture engine requirements
    // Requirements: 1.7, 1.8, 2.1, 2.2, 2.3, 2.4, 2.5, 2.6, 3.1, 3.2, 3.3,
    //              3.4, 3.5, 3.6
    // =========================================================================

    // --- Format: PartialEq not yet exercised (Req 3.1, 3.5, 3.6) ---

    #[test]
    fn format_each_variant_matches_itself() {
        // Verify each variant can be pattern-matched correctly
        assert!(matches!(Format::Png, Format::Png));
        assert!(matches!(Format::Jpg, Format::Jpg));
        assert!(matches!(Format::Bmp, Format::Bmp));
    }

    #[test]
    fn format_variants_are_distinct() {
        // Verify variants don't overlap — each maps to a unique extension and ImageFormat
        let variants = [Format::Png, Format::Jpg, Format::Bmp];
        for (i, a) in variants.iter().enumerate() {
            for (j, b) in variants.iter().enumerate() {
                if i != j {
                    assert_ne!(
                        a.extension(),
                        b.extension(),
                        "{:?} and {:?} should have different extensions",
                        a,
                        b
                    );
                    assert_ne!(
                        a.to_image_format(),
                        b.to_image_format(),
                        "{:?} and {:?} should have different ImageFormats",
                        a,
                        b
                    );
                }
            }
        }
    }

    // --- Format: extension has no leading dot (Req 3.4) ---

    #[test]
    fn format_extension_has_no_leading_dot() {
        // Requirement 3.4: extension() returns lowercase string WITHOUT leading dot
        for fmt in [Format::Png, Format::Jpg, Format::Bmp] {
            let ext = fmt.extension();
            assert!(
                !ext.starts_with('.'),
                "extension for {fmt:?} should not start with dot: {ext}"
            );
        }
    }

    // --- save_image_optimized: 1x1 pixel JPG roundtrip (Req 3.3) ---

    #[test]
    fn save_image_optimized_1x1_jpg_roundtrip_dimensions() {
        // Verify 1x1 pixel edge case for JPG specifically (RGBA→RGB conversion)
        let dir = std::env::temp_dir().join(format!(
            "rustshot-1x1-jpg-rt-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("1x1.jpg");

        let img = image::RgbaImage::from_pixel(1, 1, image::Rgba([200, 100, 50, 255]));
        save_image_optimized(&img, &path, Format::Jpg).unwrap();

        let loaded = image::open(&path).unwrap();
        assert_eq!(loaded.width(), 1);
        assert_eq!(loaded.height(), 1);
        // JPG is lossy, so we only check dimensions, not exact pixel values

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_image_optimized_1x1_bmp_roundtrip_pixel() {
        // Verify 1x1 pixel edge case for BMP (lossless, should preserve pixel)
        let dir = std::env::temp_dir().join(format!(
            "rustshot-1x1-bmp-rt-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("1x1.bmp");

        let img = image::RgbaImage::from_pixel(1, 1, image::Rgba([128, 64, 32, 255]));
        save_image_optimized(&img, &path, Format::Bmp).unwrap();

        let loaded = image::open(&path).unwrap().to_rgba8();
        assert_eq!(loaded.dimensions(), (1, 1));
        assert_eq!(loaded.get_pixel(0, 0), &image::Rgba([128, 64, 32, 255]));

        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- save_image_optimized: JPG drops alpha channel (Req 3.3) ---

    #[test]
    fn save_image_optimized_jpg_output_is_rgb_not_rgba() {
        // Requirement 3.3: JPG converts RGBA to RGB before encoding
        let dir = std::env::temp_dir().join(format!(
            "rustshot-jpg-rgb-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("rgb_check.jpg");

        let img = image::RgbaImage::from_pixel(4, 4, image::Rgba([255, 128, 64, 200]));
        save_image_optimized(&img, &path, Format::Jpg).unwrap();

        // Re-read as DynamicImage — JPEG files are always RGB (no alpha)
        let loaded = image::open(&path).unwrap();
        // The loaded image should be convertible to RGB without loss
        let rgb = loaded.to_rgb8();
        assert_eq!(rgb.dimensions(), (4, 4));
        // Verify the color channels are approximately correct (JPEG is lossy)
        let pixel = rgb.get_pixel(0, 0);
        assert!((pixel[0] as i16 - 255).unsigned_abs() < 10, "R channel");
        assert!((pixel[1] as i16 - 128).unsigned_abs() < 10, "G channel");
        assert!((pixel[2] as i16 - 64).unsigned_abs() < 10, "B channel");

        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- bgra_to_rgba: 1-byte and 2-byte inputs (Req 3.1) ---

    #[test]
    fn bgra_to_rgba_one_byte_is_noop() {
        // Less than 4 bytes: no complete pixel, nothing to swap
        let mut pixels = vec![42u8];
        bgra_to_rgba(&mut pixels);
        assert_eq!(pixels, vec![42]);
    }

    #[test]
    fn bgra_to_rgba_two_bytes_is_noop() {
        let mut pixels = vec![10u8, 20];
        bgra_to_rgba(&mut pixels);
        assert_eq!(pixels, vec![10, 20]);
    }

    // --- capture_screenshot_with: capture error prevents ensure_dir (Req 1.7) ---

    #[test]
    fn capture_screenshot_with_capture_error_prevents_ensure_dir() {
        assert_capture_failure(
            2,
            Some(1),
            Some("out.png"),
            &["capture"],
            "hardware failure",
        );
    }

    // --- capture_screenshot_with: directory error prevents save (Req 2.4) ---

    #[test]
    fn capture_screenshot_with_dir_error_prevents_save_and_returns_error() {
        assert_capture_failure(
            2,
            Some(0),
            Some("nested/shot.png"),
            &["capture", "ensure_dir"],
            "permission denied",
        );
    }

    // --- resolve_output_path: generated filename pattern (Req 2.2, 2.6) ---

    #[test]
    fn resolve_output_path_generated_filename_matches_pattern() {
        // Requirement 2.2: screenshot_YYYYMMDD_HHMMSS_NNNNNNNNN.<ext>
        // Requirement 2.6: only alphanumeric, underscores, and dots
        let path = resolve_output_path(None, Format::Png);
        let name = path.file_name().and_then(|n| n.to_str()).unwrap();

        // Must start with "screenshot_"
        assert!(name.starts_with("screenshot_"));

        // Strip prefix and extension to get the timestamp part
        let stem = path.file_stem().and_then(|n| n.to_str()).unwrap();
        let timestamp = &stem["screenshot_".len()..];

        // Timestamp format: YYYYMMDD_HHMMSS_NNNNNNNNN (25 chars)
        assert_eq!(
            timestamp.len(),
            25,
            "timestamp should be 25 chars: {timestamp}"
        );

        // Verify only digits and underscores in timestamp
        assert!(
            timestamp.chars().all(|c| c.is_ascii_digit() || c == '_'),
            "timestamp should contain only digits and underscores: {timestamp}"
        );

        // Verify underscore positions: index 8 and 15
        let chars: Vec<char> = timestamp.chars().collect();
        assert_eq!(chars[8], '_', "underscore at position 8");
        assert_eq!(chars[15], '_', "underscore at position 15");
    }

    // --- resolve_output_path: explicit path verbatim (Req 2.3) ---

    #[test]
    fn resolve_output_path_explicit_path_with_spaces_returned_verbatim() {
        // Requirement 2.3: explicit path returned verbatim
        let explicit = PathBuf::from("path with spaces/my screenshot.png");
        let result = resolve_output_path(Some(explicit.clone()), Format::Jpg);
        assert_eq!(result, explicit);
    }

    // --- ensure_parent_directory: idempotency with nested (Req 2.4, 2.5) ---

    #[test]
    fn ensure_parent_directory_idempotent_three_calls() {
        // Requirement 2.5: idempotent — calling multiple times always succeeds
        let dir = std::env::temp_dir().join(format!(
            "rustshot-idem3-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let file_path = dir.join("a").join("b").join("shot.png");

        ensure_parent_directory(&file_path).expect("first call");
        ensure_parent_directory(&file_path).expect("second call");
        ensure_parent_directory(&file_path).expect("third call");
        assert!(file_path.parent().unwrap().exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- resolve_screen_index: error message format (Req 1.7) ---

    #[test]
    fn resolve_screen_index_error_contains_requested_index_and_range() {
        // Requirement 1.7: error contains requested index and valid range
        let err = resolve_screen_index(4, Some(10)).unwrap_err();
        assert!(
            err.contains("10"),
            "error should contain requested index 10: {err}"
        );
        assert!(
            err.contains("0-3"),
            "error should contain valid range 0-3: {err}"
        );
    }

    // --- resolve_screen_index: "No screens detected" exact message (Req 1.8) ---

    #[test]
    fn resolve_screen_index_no_screens_exact_message() {
        // Requirement 1.8: exact error message
        assert_eq!(
            resolve_screen_index(0, None).unwrap_err(),
            "No screens detected"
        );
        assert_eq!(
            resolve_screen_index(0, Some(0)).unwrap_err(),
            "No screens detected"
        );
        assert_eq!(
            resolve_screen_index(0, Some(99)).unwrap_err(),
            "No screens detected"
        );
    }

    // --- capture_screenshot_with: all three formats pass correct ImageFormat ---

    #[test]
    fn capture_screenshot_with_all_formats_pass_correct_image_format() {
        // Verify each Format variant passes the correct ImageFormat to save closure
        for (fmt, expected_if) in [
            (Format::Png, ImageFormat::Png),
            (Format::Jpg, ImageFormat::Jpeg),
            (Format::Bmp, ImageFormat::Bmp),
        ] {
            let observed = RefCell::new(None::<ImageFormat>);
            let _ = capture_screenshot_with(
                1,
                None,
                || Ok(()),
                Some(PathBuf::from("test.out")),
                fmt,
                &PathBuf::from("."),
                |_| Ok(()),
                |_, _, image_format| {
                    observed.replace(Some(image_format));
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(
                *observed.borrow(),
                Some(expected_if),
                "Format::{fmt:?} should pass {expected_if:?}"
            );
        }
    }

    // --- resolve_output_path: default directory is Pictures/RustShot (Req 2.1) ---

    #[test]
    fn resolve_output_path_default_directory_ends_with_rustshot() {
        // Requirement 2.1: default directory is Pictures/RustShot/
        let path = resolve_output_path(None, Format::Png);
        let parent = path.parent().unwrap();
        assert_eq!(
            parent.file_name().and_then(|n| n.to_str()),
            Some("RustShot")
        );
    }

    #[test]
    fn test_capture_perf_rgba_to_rgb_bytes() {
        let rgba = vec![10u8, 20, 30, 255, 40, 50, 60, 128, 70, 80, 90, 0];
        let rgb = rgba_to_rgb_bytes(&rgba);
        assert_eq!(rgb, vec![10, 20, 30, 40, 50, 60, 70, 80, 90]);
        assert_eq!(rgb.capacity(), 9);
    }

    #[test]
    fn test_capture_perf_save_captured_image_in_dir() {
        let temp_dir = std::env::temp_dir().join(format!(
            "rustshot_save_captured_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&temp_dir);
        let img = image::RgbaImage::from_pixel(2, 2, image::Rgba([12, 34, 56, 255]));
        let saved = save_captured_image_in_dir(&img, None, Format::Png, &temp_dir).unwrap();
        assert!(saved.exists());
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_capture_screenshot_default_screen_and_wrappers() {
        let temp_dir = std::env::temp_dir().join(format!(
            "rustshot_capture_default_screen_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&temp_dir);

        // Out-of-range screen index via capture_screenshot wrapper
        let err = capture_screenshot(Some(temp_dir.join("never.png")), Format::Png, Some(999));
        assert!(err.is_err());

        // Active window wrappers (may succeed or return error depending on foreground window)
        let _ = capture_active_window(Some(temp_dir.join("active.png")), Format::Png);

        // Windows exercises the native capture directly. Other platforms may
        // run headless, in which case there is no display to capture.
        #[cfg(not(windows))]
        if Screen::all()
            .ok()
            .and_then(|s| s.first().and_then(|first| first.capture().ok()))
            .is_none()
        {
            let _ = std::fs::remove_dir_all(&temp_dir);
            return;
        }

        let out_path = temp_dir.join("default_screen.png");
        let saved = capture_screenshot_in_dir(Some(out_path.clone()), Format::Png, None, &temp_dir)
            .unwrap();
        assert_eq!(saved, out_path);
        let (width, height) = image::image_dimensions(&saved).unwrap();
        assert!(width > 0 && height > 0);

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[cfg(windows)]
    fn in_capture_test_process() -> bool {
        const CHILD: &str = "RUSTSHOT_WINDOW_CAPTURE_TEST";
        let thread = std::thread::current();
        let name = thread.name().unwrap();
        if std::env::var(CHILD).as_deref() == Ok(name) {
            return true;
        }
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name])
            .env(CHILD, name)
            .spawn()
            .unwrap();
        let status =
            crate::windows_test::wait_for_exit(&mut child, std::time::Duration::from_secs(30))
                .unwrap();
        assert!(status.success(), "{name} exited with {status}");
        false
    }

    #[cfg(windows)]
    #[test]
    fn window_bitmap_drop_releases_all_gdi_objects() {
        use windows::Win32::Graphics::Gdi::{
            CreateCompatibleBitmap, CreateCompatibleDC, GetDC, SelectObject,
        };
        use windows::Win32::System::Threading::{
            GetCurrentProcess, GetGuiResources, GR_GDIOBJECTS,
        };

        // GDI counts are process-wide. Other tests may capture frames concurrently.
        if !in_capture_test_process() {
            return;
        }
        // SAFETY: Each acquisition transfers ownership of real GDI handles to
        // the frame. The count queries use the current process pseudo-handle.
        unsafe {
            let acquire = || {
                WindowBitmap::capture(
                    GetDC(None),
                    |screen| CreateCompatibleDC(Some(screen)),
                    |screen| CreateCompatibleBitmap(screen, 16, 16),
                    |memory, bitmap| SelectObject(memory, bitmap.into()),
                    |_, _| Ok(()),
                )
                .unwrap()
            };
            let count = || GetGuiResources(GetCurrentProcess(), GR_GDIOBJECTS);
            drop(acquire()); // Warm up any lazily allocated GDI resources.
            let baseline = count();
            let frame = acquire();
            assert!(count() >= baseline + 3, "expected two DCs and one bitmap");
            drop(frame);
            assert_eq!(count(), baseline);
        }
    }

    #[cfg(windows)]
    #[test]
    fn window_capture_reports_no_foreground_on_an_empty_desktop() {
        if !in_capture_test_process() {
            return;
        }
        crate::windows_test::on_hidden_desktop(|| {
            assert_eq!(
                capture_active_window_image().unwrap_err(),
                "No foreground window found"
            );
        });
    }

    #[cfg(windows)]
    #[test]
    fn window_bitmap_stops_at_failures_and_restores_selection_on_success() {
        use windows::Win32::Foundation::E_FAIL;
        use windows::Win32::Graphics::Gdi::{
            CreateCompatibleBitmap, CreateCompatibleDC, GetCurrentObject, GetDC, PatBlt,
            SelectObject, OBJ_BITMAP, WHITENESS,
        };

        fn step<T: Default>(index: usize, failure: usize, acquire: impl FnOnce() -> T) -> T {
            assert!(index <= failure, "attempted acquisition after a failure");
            if index == failure {
                T::default()
            } else {
                acquire()
            }
        }

        for (failure, expected) in [
            Some("Failed to acquire screen DC"),
            Some("Failed to create compatible DC"),
            Some("Failed to create compatible bitmap"),
            Some("Failed to select bitmap into DC"),
            Some("BitBlt failed"),
            None,
        ]
        .into_iter()
        .enumerate()
        {
            // SAFETY: Each successful step transfers a real, owned handle. Failures
            // return the API sentinel without exhausting the system's GDI quota.
            unsafe {
                let mut previous = HGDIOBJ::default();
                let result = WindowBitmap::capture(
                    step(0, failure, || GetDC(None)),
                    |screen| step(1, failure, || CreateCompatibleDC(Some(screen))),
                    |screen| step(2, failure, || CreateCompatibleBitmap(screen, 1, 1)),
                    |dc, bmp| {
                        previous = step(3, failure, || SelectObject(dc, bmp.into()));
                        previous
                    },
                    |memory, _| {
                        assert!(failure >= 4);
                        if failure == 4 {
                            Err(windows::core::Error::from_hresult(E_FAIL))
                        } else {
                            PatBlt(memory, 0, 0, 1, 1, WHITENESS).ok()
                        }
                    },
                );
                if let Some(expected) = expected {
                    let error = result.err().expect("capture must fail");
                    assert!(error.starts_with(expected), "{error}");
                } else {
                    let frame = result.unwrap();
                    assert_eq!(GetCurrentObject(frame.memory, OBJ_BITMAP), previous);
                }
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn test_capture_window_hwnd_null_invalid_and_valid_window() {
        use windows::core::w;
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, WINDOW_EX_STYLE, WS_POPUP,
        };

        assert_eq!(
            capture_window_hwnd(HWND::default()).unwrap_err(),
            "No foreground window found"
        );
        assert_eq!(
            capture_window_hwnd(HWND(-1isize as *mut _)).unwrap_err(),
            "Failed to get window rect"
        );

        unsafe {
            let zero_hwnd = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("STATIC"),
                w!("ZeroWnd"),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                None,
                None,
            )
            .expect("Failed to create the zero-sized capture test window");
            let rejected = capture_window_hwnd(zero_hwnd);
            DestroyWindow(zero_hwnd).unwrap();
            assert_eq!(rejected.unwrap_err(), "Window has zero or negative size");

            let valid_hwnd = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("STATIC"),
                w!("ValidWnd"),
                WS_POPUP,
                10,
                10,
                32,
                24,
                None,
                None,
                None,
                None,
            )
            .expect("Failed to create the capture test window");
            assert_eq!(
                capture_window_with_dc(valid_hwnd, HDC::default).unwrap_err(),
                "Failed to acquire screen DC"
            );
            let img = capture_window_hwnd(valid_hwnd).unwrap();
            assert_eq!((img.width(), img.height()), (32, 24));
            let _ = DestroyWindow(valid_hwnd);
        }
    }

    #[test]
    fn ensure_parent_directory_and_benchmark_first_screen_cover_all_branches() {
        assert_eq!(ensure_parent_directory(Path::new("")), Ok(()));
        let temp_dir =
            std::env::temp_dir().join(format!("rustshot_ensure_parent_err_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).unwrap();
        let file_blocker = temp_dir.join("blocker");
        fs::write(&file_blocker, b"x").unwrap();
        assert!(ensure_parent_directory(&file_blocker.join("sub").join("out.png")).is_err());

        let img = image::RgbaImage::new(2, 2);
        assert!(save_captured_image_in_dir(
            &img,
            Some(file_blocker.join("sub").join("out.png")),
            Format::Png,
            &temp_dir,
        )
        .is_err());
        assert!(
            save_captured_image_in_dir(&img, Some(temp_dir.clone()), Format::Png, &temp_dir,)
                .is_err()
        );
        assert!(save_captured_image_in_dir(
            &img,
            Some(temp_dir.join("ok.png")),
            Format::Png,
            &temp_dir,
        )
        .is_ok());

        assert!(capture_active_window_in_dir_with(
            || Err("no window".to_string()),
            Some(temp_dir.join("win_err.png")),
            Format::Png,
            &temp_dir,
        )
        .is_err());
        assert!(capture_active_window_in_dir_with(
            || Ok(image::RgbaImage::new(2, 2)),
            Some(temp_dir.join("win_ok.png")),
            Format::Png,
            &temp_dir,
        )
        .is_ok());

        for case in 0..5 {
            let res = capture_screenshot_with(
                if case == 0 { 0 } else { 1 },
                None,
                || {
                    if case == 1 {
                        Err("capture err".to_string())
                    } else {
                        Ok(1u8)
                    }
                },
                Some(PathBuf::from("out.png")),
                Format::Png,
                &temp_dir,
                |_| {
                    if case == 2 {
                        Err("dir err".to_string())
                    } else {
                        Ok(())
                    }
                },
                |_, _, _| {
                    if case == 3 {
                        Err("save err".to_string())
                    } else {
                        Ok(())
                    }
                },
            );
            assert_eq!(res.is_ok(), case == 4);
        }

        let _ = fs::remove_dir_all(&temp_dir);

        assert_eq!(
            benchmark_first_screen_from_result::<&str>(Ok(vec![])),
            Err("No screens detected".to_string())
        );
        assert_eq!(
            benchmark_first_screen_from_result::<i32>(Ok(vec![])),
            Err("No screens detected".to_string())
        );
    }

    // -----------------------------------------------------------------------
    // Property-based tests
    // -----------------------------------------------------------------------

    use proptest::prelude::*;

    proptest! {
        /// Applying `bgra_to_rgba` twice is the identity: R↔B swaps cancel.
        #[test]
        fn prop_bgra_to_rgba_double_swap_is_identity(
            pixels in proptest::collection::vec(any::<u8>(), 0usize..=4096),
        ) {
            // Align to a multiple of 4 so every byte is part of a complete pixel.
            let aligned_len = (pixels.len() / 4) * 4;
            let mut buf = pixels[..aligned_len].to_vec();
            let original = buf.clone();

            bgra_to_rgba(&mut buf);
            bgra_to_rgba(&mut buf);

            prop_assert_eq!(buf, original, "double swap must be identity");
        }

        /// `rgba_to_rgb_bytes` always produces exactly `(input.len() / 4) * 3` bytes.
        #[test]
        fn prop_rgba_to_rgb_bytes_output_length(
            rgba in proptest::collection::vec(any::<u8>(), 0usize..=4096),
        ) {
            let rgb = rgba_to_rgb_bytes(&rgba);
            prop_assert_eq!(
                rgb.len(),
                (rgba.len() / 4) * 3,
                "output length should be (input/4)*3"
            );
        }

        /// `resolve_screen_index` succeeds iff the requested index is in `[0, screen_count)`.
        /// With `None`, it always picks index 0 for any non-zero screen count.
        #[test]
        fn prop_resolve_screen_index_valid_iff_in_range(
            screen_count in 1usize..=32,
            index in 0usize..=64,
        ) {
            let result = resolve_screen_index(screen_count, Some(index));
            if index < screen_count {
                prop_assert_eq!(result.unwrap(), index, "valid index should be returned as-is");
            } else {
                prop_assert!(result.is_err(), "out-of-range index must be an error");
            }
        }

        /// `resolve_screen_index` with `None` always returns `Ok(0)` for any positive count.
        #[test]
        fn prop_resolve_screen_index_none_always_zero(screen_count in 1usize..=32) {
            prop_assert_eq!(
                resolve_screen_index(screen_count, None).unwrap(),
                0,
                "None always picks screen 0"
            );
        }
    }

    // --- Wayland portal save path (Linux only) ---

    #[cfg(target_os = "linux")]
    fn portal_test_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("rustshot_portal_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(target_os = "linux")]
    fn write_test_png(path: &Path) {
        image::RgbaImage::new(4, 4).save(path).unwrap();
    }

    #[cfg(target_os = "linux")]
    fn portal_response(
        result: Result<PathBuf, String>,
    ) -> impl FnOnce() -> Result<PathBuf, String> {
        move || result
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn portal_cleanup_does_not_remove_directories_or_mask_decode_errors() {
        if !crate::desktop_test::run_in_session("tty") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("shot.png");
        let log = dir.path().join("warnings.log");
        simplelog::WriteLogger::init(
            log::LevelFilter::Warn,
            simplelog::Config::default(),
            fs::File::create(&log).unwrap(),
        )
        .unwrap();
        let error = capture_screenshot_via_portal_with(
            portal_response(Ok(dir.path().to_owned())),
            Some(output.clone()),
            Format::Png,
            dir.path(),
        )
        .unwrap_err();
        assert!(error.contains("Failed to read the screenshot"), "{error}");
        assert!(dir.path().exists());
        assert!(!output.exists());
        log::logger().flush();
        let warnings = fs::read_to_string(log).unwrap();
        assert!(warnings.contains("Failed to remove portal screenshot"));
        assert!(warnings.contains(&dir.path().display().to_string()));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn portal_capture_saves_requested_format_and_removes_portal_copy() {
        let root = portal_test_dir("save_format");
        let portal_file = root.join("portal.png");
        write_test_png(&portal_file);
        let output = root.join("shot.jpg");

        let saved = capture_screenshot_via_portal_with(
            portal_response(Ok(portal_file.clone())),
            Some(output.clone()),
            Format::Jpg,
            &root,
        )
        .unwrap();

        assert_eq!(saved, output);
        let bytes = std::fs::read(&output).unwrap();
        assert_eq!(&bytes[..2], &[0xFF, 0xD8], "output should be a JPEG");
        assert!(!portal_file.exists(), "portal copy should be removed");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn portal_capture_cancel_creates_no_files_or_directories() {
        let root = portal_test_dir("cancel");
        let screenshots_dir = root.join("Pictures").join("RustShot");

        let err = capture_screenshot_via_portal_with(
            portal_response(Err("Screenshot cancelled".to_string())),
            None,
            Format::Png,
            &screenshots_dir,
        )
        .unwrap_err();

        assert_eq!(err, "Screenshot cancelled");
        assert!(
            !screenshots_dir.exists(),
            "a cancelled request must not create the screenshots directory"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn portal_capture_unreadable_portal_file_is_error_and_is_removed() {
        let root = portal_test_dir("unreadable");
        let portal_file = root.join("portal.png");
        std::fs::write(&portal_file, b"not an image").unwrap();
        let output = root.join("shot.png");

        let err = capture_screenshot_via_portal_with(
            portal_response(Ok(portal_file.clone())),
            Some(output.clone()),
            Format::Png,
            &root,
        )
        .unwrap_err();

        assert!(err.contains("Failed to read"), "message was: {err}");
        assert!(!portal_file.exists(), "portal copy should be removed");
        assert!(!output.exists(), "no output should be written");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn portal_capture_keeps_file_when_it_is_the_requested_output() {
        let root = portal_test_dir("same_path");
        let shared = root.join("shot.png");
        write_test_png(&shared);

        let saved = capture_screenshot_via_portal_with(
            portal_response(Ok(shared.clone())),
            Some(shared.clone()),
            Format::Png,
            &root,
        )
        .unwrap();

        assert_eq!(saved, shared);
        assert!(shared.exists(), "the requested output must survive");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn portal_capture_keeps_outputs_that_alias_portal_file() {
        for (name, use_symlink) in [("canonical_alias", false), ("symlink_alias", true)] {
            let root = portal_test_dir(name);
            let portal_file = root.join("shot.png");
            write_test_png(&portal_file);
            let output = if use_symlink {
                let output = root.join("output.png");
                std::os::unix::fs::symlink(&portal_file, &output).unwrap();
                output
            } else {
                fs::create_dir(root.join("subdir")).unwrap();
                root.join("subdir/../shot.png")
            };

            capture_screenshot_via_portal_with(
                portal_response(Ok(portal_file.clone())),
                Some(output.clone()),
                Format::Png,
                &root,
            )
            .unwrap();

            assert!(output.exists(), "cleanup must preserve the {name} output");
            let _ = fs::remove_dir_all(root);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn portal_capture_save_failure_keeps_portal_copy_and_names_it() {
        let root = portal_test_dir("save_fails");
        let portal_file = root.join("portal.png");
        write_test_png(&portal_file);
        // A regular file where the output folder should be makes the save fail.
        let blocker = root.join("blocker");
        std::fs::write(&blocker, b"not a folder").unwrap();

        let err = capture_screenshot_via_portal_with(
            portal_response(Ok(portal_file.clone())),
            Some(blocker.join("shot.png")),
            Format::Png,
            &root,
        )
        .unwrap_err();

        assert!(
            portal_file.exists(),
            "the portal copy must survive a failed save"
        );
        assert!(
            err.contains(&portal_file.display().to_string()),
            "error should name the portal copy: {err}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    fn patterned_image(width: u32, height: u32) -> image::RgbaImage {
        image::RgbaImage::from_fn(width, height, |x, y| {
            image::Rgba([
                ((x * 17 + y * 31) % 256) as u8,
                ((x * 53 + y * 11) % 256) as u8,
                ((x * 97 + y * 7) % 256) as u8,
                255,
            ])
        })
    }

    #[test]
    fn write_image_optimized_to_encodes_all_formats_with_valid_headers() {
        let image = patterned_image(4, 4);
        for (format, prefix) in [
            (Format::Png, b"\x89PNG".as_slice()),
            (Format::Jpg, b"\xFF\xD8".as_slice()),
            (Format::Bmp, b"BM".as_slice()),
        ] {
            let mut out = Vec::new();
            write_image_optimized_to(&image, &mut out, format).unwrap();
            assert!(
                out.starts_with(prefix),
                "{format:?} output did not start with expected magic bytes"
            );
        }
    }

    enum FailingWriter {
        BrokenPipe,
        DiskFullOnFlush,
    }

    impl std::io::Write for FailingWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            match self {
                Self::BrokenPipe => Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "pipe broken",
                )),
                Self::DiskFullOnFlush => Ok(bytes.len()),
            }
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Err(std::io::Error::other("disk full"))
        }
    }

    #[test]
    fn write_image_optimized_to_propagates_write_errors_for_all_formats() {
        // Large enough (> 8 KiB) to exceed BufWriter capacity during encode and on flush.
        let image = patterned_image(128, 128);
        for format in [Format::Png, Format::Jpg, Format::Bmp] {
            let err =
                write_image_optimized_to(&image, FailingWriter::BrokenPipe, format).unwrap_err();
            assert!(err.starts_with("Failed to save screenshot:"), "{err}");
            assert!(err.contains("pipe broken"), "{err}");
        }
    }

    #[test]
    fn write_image_optimized_to_propagates_flush_errors() {
        let image = patterned_image(2, 2);
        for format in [Format::Png, Format::Jpg, Format::Bmp] {
            let err = write_image_optimized_to(&image, FailingWriter::DiskFullOnFlush, format)
                .unwrap_err();
            assert_eq!(err, "Failed to save screenshot: disk full");
        }
    }

    #[test]
    fn save_image_optimized_reports_file_creation_error_for_directory_path() {
        let dir = std::env::temp_dir().join(format!(
            "rustshot_dir_target_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let err = save_image_optimized(&patterned_image(2, 2), &dir, Format::Png).unwrap_err();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(err.starts_with("Failed to create file:"), "{err}");
    }

    #[test]
    fn ensure_parent_directory_fails_when_parent_is_a_file() {
        let dir = std::env::temp_dir().join(format!(
            "rustshot_parent_file_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let blocker = dir.join("blocker");
        std::fs::write(&blocker, b"not a directory").unwrap();

        let err = ensure_parent_directory(&blocker.join("shot.png")).unwrap_err();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(err.starts_with("Failed to create directory:"), "{err}");
    }

    #[test]
    fn window_capture_requires_all_requested_scanlines() {
        assert_eq!(validate_window_scanlines(2, 2), Ok(()));
        for read in [-1, 0, 1, 3] {
            assert_eq!(
                validate_window_scanlines(read, 2).unwrap_err(),
                "GetDIBits failed to read window pixels"
            );
        }
    }

    #[test]
    fn window_frame_must_fit_a_single_pixel_allocation() {
        // Both dimensions fit GDI, but Vec<u8> cannot exceed isize::MAX bytes.
        assert_eq!(
            validate_window_capture_rect(0, 0, i32::MAX, i32::MAX).unwrap_err(),
            "Window frame size overflow"
        );
    }

    #[test]
    fn validate_window_capture_rect_checks_bounds_and_gdi_limits() {
        assert_eq!(
            validate_window_capture_rect(10, 20, 110, 220),
            Ok((100, 200, 100, 200, 100 * 200 * 4))
        );
        for (l, t, r, b) in [
            (10, 0, 10, 10),
            (10, 0, 5, 10),
            (0, 10, 10, 10),
            (0, 10, 10, 5),
        ] {
            assert_eq!(
                validate_window_capture_rect(l, t, r, b).unwrap_err(),
                "Window has zero or negative size"
            );
        }
        assert_eq!(
            validate_window_capture_rect(i32::MIN, 0, 1, 10).unwrap_err(),
            "Window dimensions exceed GDI limits"
        );
        assert_eq!(
            validate_window_capture_rect(0, i32::MIN, 10, 1).unwrap_err(),
            "Window dimensions exceed GDI limits"
        );
    }
}
