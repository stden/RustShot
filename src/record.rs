//! Screen recording to MP4 (Windows only, H.264 via Media Foundation).
//!
//! # Key concepts
//!
//! - **HNS (hundred-nanosecond units):** Media Foundation timestamps are in
//!   100 ns ticks. 1 second = 10 000 000 HNS. See [`frame_duration_hns`].
//! - **`IMFSinkWriter`:** The MF object that muxes encoded H.264 frames into
//!   an MP4 container. Created by `MFCreateSinkWriterFromURL`.
//! - **RGB32 (BGRA bottom-up):** The input pixel format expected by the MF
//!   encoder. Frames are vertically flipped (bottom row first) with
//!   Blue-Green-Red-Alpha channel order. See [`rgba_to_bgra_bottom_up`].
//!
//! # Architecture
//!
//! - [`RecordingSession::start`] validates parameters, spawns a background
//!   thread, and returns immediately.
//! - The background thread runs `record_loop` → `wmf_record`, which:
//!   1. Initialises COM + Media Foundation.
//!   2. Creates an `IMFSinkWriter` pointed at an MP4 file.
//!   3. Captures frames via the `screenshots` crate, converts RGBA→BGRA
//!      bottom-up ([`rgba_to_bgra_bottom_up`]), and writes them as samples.
//!   4. Stops when a message arrives on `stop_rx`.
//! - [`RecordingSession::stop`] sends the stop signal and joins the thread.
//!
//! Helper functions extracted for testability:
//! - [`frame_duration_hns`] — frame duration in 100ns units.
//! - [`round_to_even`] — H.264 requires even dimensions.
//! - [`get_recording_dir`] / [`get_recording_path`] — output path logic.

use crate::selection::Region;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

/// An active screen recording session.
///
/// Created with [`RecordingSession::start`] and stopped with [`RecordingSession::stop`].
/// Recording runs on a background thread using Windows Media Foundation (H.264 MP4).
pub struct RecordingSession {
    stop_tx: mpsc::SyncSender<()>,
    join: Option<thread::JoinHandle<Result<PathBuf, String>>>,
    output_path: PathBuf,
}

impl RecordingSession {
    /// Start recording the given screen region at the specified frame rate.
    ///
    /// `screen_x`/`screen_y` identify the monitor by its display origin.
    /// `region` is the capture area within that monitor (screen-local coords).
    /// Returns immediately; encoding runs on a background thread.
    #[allow(dead_code)]
    pub fn start(screen_x: i32, screen_y: i32, region: Region, fps: u32) -> Result<Self, String> {
        Self::start_in_dir(screen_x, screen_y, region, fps, get_recording_dir())
    }

    /// Start recording and save the MP4 under the provided recordings directory.
    pub fn start_in_dir(
        screen_x: i32,
        screen_y: i32,
        region: Region,
        fps: u32,
        recordings_dir: PathBuf,
    ) -> Result<Self, String> {
        Self::start_with(
            (screen_x, screen_y),
            region,
            fps,
            &recordings_dir,
            validate_recording_start,
            record_loop,
        )
    }

    /// Validate before launching a worker so an unsupported backend never
    /// advertises a recording path or starts a thread.
    fn start_with(
        (screen_x, screen_y): (i32, i32),
        region: Region,
        fps: u32,
        recordings_dir: &Path,
        validate: impl FnOnce(u32) -> Result<(), String>,
        record: impl FnOnce(PathBuf, i32, i32, Region, u32, mpsc::Receiver<()>) -> Result<PathBuf, String>
            + Send
            + 'static,
    ) -> Result<Self, String> {
        validate(fps)?;
        let output_path = get_recording_path_in_dir(recordings_dir);
        let path_clone = output_path.clone();
        let (stop_tx, stop_rx) = mpsc::sync_channel(1);
        let join =
            thread::spawn(move || record(path_clone, screen_x, screen_y, region, fps, stop_rx));
        Ok(Self {
            stop_tx,
            join: Some(join),
            output_path,
        })
    }

    /// Signal the recording thread to stop and wait for the MP4 to be finalized.
    ///
    /// Blocks until the background thread exits. Returns the path to the saved file.
    pub fn stop(mut self) -> Result<PathBuf, String> {
        let _ = self.stop_tx.send(());
        self.join
            .take()
            .map(|j| {
                j.join()
                    .map_err(|_| "Recording thread panicked".to_string())?
            })
            .unwrap_or(Ok(self.output_path.clone()))
    }

    /// Returns a reference to the output MP4 file path.
    #[allow(dead_code)]
    pub fn output_path(&self) -> &PathBuf {
        &self.output_path
    }

    /// Returns `true` if the background recording worker thread has already exited
    /// (for example due to an encoder initialization failure).
    pub fn is_finished(&self) -> bool {
        self.join.as_ref().is_none_or(|j| j.is_finished())
    }
}

/// Returns the directory where recordings are saved: `Pictures/RustShot/recordings`.
#[allow(dead_code)]
pub fn get_recording_dir() -> PathBuf {
    crate::settings::dir_or_current(dirs::picture_dir())
        .join("RustShot")
        .join("recordings")
}

/// Returns a timestamped MP4 path inside [`get_recording_dir`].
#[allow(dead_code)]
pub fn get_recording_path() -> PathBuf {
    let recordings_dir = get_recording_dir();
    get_recording_path_in_dir(&recordings_dir)
}

/// Returns a timestamped MP4 path inside the provided recordings directory.
pub fn get_recording_path_in_dir(recordings_dir: &Path) -> PathBuf {
    let timestamp = crate::settings::generate_timestamp();
    recordings_dir.join(format!("recording_{}.mp4", timestamp))
}

/// Check that the requested FPS is valid.
///
/// Algorithm:
/// 1. Reject zero immediately because the encoder loop cannot schedule frames
///    at 0 FPS.
/// 2. Reject values above [`crate::settings::MAX_RECORDING_FPS`] before any
///    platform-specific work begins.
/// 3. On non-Windows builds, return the platform capability error.
/// 4. On Windows, accept the value and let recording start continue.
///
/// This ordering keeps error reporting deterministic: invalid input is
/// reported as invalid input even on unsupported platforms.
///
/// Possible improvements:
/// - Move the platform branch behind a trait or capability object so the same
///   validation path can be reused by UI and CLI flows without `cfg` splits.
/// - Return a structured error enum if callers ever need localized or
///   user-facing remediation text.
///
/// On non-Windows platforms this always returns an error, since recording
/// requires the Windows Media Foundation.
pub fn validate_recording_start(fps: u32) -> Result<(), String> {
    if fps == 0 {
        return Err("Recording FPS must be greater than 0".to_string());
    }

    if fps > crate::settings::MAX_RECORDING_FPS {
        return Err(format!(
            "Recording FPS must be {} or less",
            crate::settings::MAX_RECORDING_FPS
        ));
    }

    #[cfg(not(windows))]
    {
        Err("Recording is only supported on Windows".to_string())
    }

    #[cfg(windows)]
    {
        Ok(())
    }
}

/// Compute the frame duration in 100-nanosecond units (HNS) for a given FPS.
///
/// WMF timestamps use 100ns ticks. A 30 fps video has 333 333 HNS per frame.
/// Returns 0 if `fps` is 0 to avoid division by zero.
///
/// Algorithm:
/// 1. Treat one second as `10_000_000` HNS.
/// 2. Divide that constant by the requested FPS.
/// 3. Use integer division because WMF timestamps are integer-based anyway.
///
/// The result is intentionally truncated rather than rounded. That keeps the
/// math fast and deterministic, and the small remainder is acceptable for the
/// current fixed-rate recording loop.
///
/// Possible improvements:
/// - Carry the remainder between frames to reduce long-recording drift.
/// - Represent frame timing as a rational pair if variable-rate timing or
///   exact NTSC-style fractions are ever required.
///
/// # Examples
///
/// ```
/// use rustshot::record::frame_duration_hns;
///
/// assert_eq!(frame_duration_hns(30), 333_333);
/// assert_eq!(frame_duration_hns(60), 166_666);
/// assert_eq!(frame_duration_hns(0), 0);
/// ```
#[allow(dead_code)]
pub fn frame_duration_hns(fps: u32) -> i64 {
    if fps == 0 {
        return 0;
    }
    10_000_000i64 / fps as i64
}

/// Compute the exact presentation timestamp in 100-nanosecond units (HNS) for
/// `frame_index` without accumulating integer-division remainder drift.
pub fn frame_timestamp_hns(frame_index: i64, fps: u32) -> i64 {
    if fps == 0 || frame_index <= 0 {
        return 0;
    }
    ((i128::from(frame_index) * 10_000_000) / i128::from(fps)) as i64
}

/// Monotonic frame pacer that anchors sample timestamps to wall-clock recording
/// elapsed time and advances past missed slots under overload without drift.
#[cfg_attr(not(windows), allow(dead_code))]
struct FramePacer {
    fps: u32,
    started_at: Instant,
    last_slot: Option<i64>,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl FramePacer {
    fn new(fps: u32, started_at: Instant) -> Self {
        Self {
            fps,
            started_at,
            last_slot: None,
        }
    }

    fn next_frame(&mut self, now: Instant) -> (i64, i64, Instant) {
        let slot = match self.last_slot {
            None => 0,
            Some(prev) => {
                let elapsed_ns = now.saturating_duration_since(self.started_at).as_nanos();
                let elapsed_slot = ((elapsed_ns * u128::from(self.fps)) / 1_000_000_000) as i64;
                (prev + 1).max(elapsed_slot)
            }
        };
        self.last_slot = Some(slot);
        let timestamp_hns = frame_timestamp_hns(slot, self.fps);
        let next_ts = frame_timestamp_hns(slot + 1, self.fps);
        let duration_hns = (next_ts - timestamp_hns).max(1);
        let next_deadline_ns = if self.fps == 0 {
            0
        } else {
            (((slot + 1) as u128) * 1_000_000_000 / u128::from(self.fps)) as u64
        };
        (
            timestamp_hns,
            duration_hns,
            self.started_at + Duration::from_nanos(next_deadline_ns),
        )
    }
}

/// Round a dimension up to the nearest even number (H.264 requirement).
///
/// H.264 encoders require even width and height. This rounds odd values up by 1.
///
/// Algorithm:
/// 1. Add 1 to the input.
/// 2. Clear the least-significant bit.
/// 3. Even values remain unchanged; odd values round up to the next even.
///
/// This bit trick is branch-free and cheap, which is useful in sizing code
/// that may run repeatedly during capture setup.
///
/// Possible improvements:
/// - Switch to `saturating_add(1)` if release-mode overflow behavior on
///   extremely large dimensions ever becomes a concern.
/// - Return a checked error instead of wrapping semantics if invalid geometry
///   should be surfaced earlier in the pipeline.
///
/// # Examples
///
/// ```
/// use rustshot::record::round_to_even;
///
/// assert_eq!(round_to_even(1920), 1920); // already even
/// assert_eq!(round_to_even(1921), 1922); // rounded up
/// assert_eq!(round_to_even(0), 0);
/// ```
#[allow(dead_code)]
pub fn round_to_even(value: u32) -> u32 {
    (value + 1) & !1
}

#[cfg(any(test, windows))]
fn validate_capture_region(
    region: Region,
    frame_width: u32,
    frame_height: u32,
) -> Result<(), String> {
    // Validate in three stages: origin, non-zero size, then far edge. Splitting
    // the checks this way keeps the error messages simple and predictable.
    if region.physical_x < 0 || region.physical_y < 0 {
        return Err("Recording region must stay within the selected monitor".to_string());
    }

    if region.physical_width == 0 || region.physical_height == 0 {
        return Err("Recording region must have non-zero size".to_string());
    }

    let region_right = i64::from(region.physical_x) + i64::from(region.physical_width);
    let region_bottom = i64::from(region.physical_y) + i64::from(region.physical_height);

    if region_right > i64::from(frame_width) || region_bottom > i64::from(frame_height) {
        return Err("Recording region must stay within the selected monitor".to_string());
    }

    Ok(())
}

/// Convert RGBA (top-down) to BGRA bottom-up (WMF RGB32 format).
///
/// Write each row directly to its mirrored destination, swapping red and
/// blue while preserving green and alpha. The row converter uses SIMD when
/// available and handles the remaining pixels with a scalar loop.
///
/// # Examples
///
/// ```
/// use rustshot::record::rgba_to_bgra_bottom_up;
///
/// // 2x1 image: pixel₀ = (R=10, G=20, B=30, A=255)
/// let rgba = vec![10, 20, 30, 255, 40, 50, 60, 255];
/// let bgra = rgba_to_bgra_bottom_up(&rgba, 2, 1);
/// // Single row, so bottom-up is the same order; R↔B swapped:
/// assert_eq!(bgra, vec![30, 20, 10, 255, 60, 50, 40, 255]);
/// ```
#[allow(dead_code)]
pub fn rgba_to_bgra_bottom_up(rgba: &[u8], width: u32, height: u32) -> Vec<u8> {
    let byte_len = (width as usize)
        .saturating_mul(height as usize)
        .saturating_mul(4);
    let mut out = vec![0u8; byte_len];
    rgba_to_bgra_bottom_up_into(rgba, &mut out, width, height);
    out
}

/// Minimum width/height accepted by the Windows Media Foundation H.264 MFT encoder.
/// Regions smaller than 64 px in either dimension fail `SetInputMediaType` with
/// `0xC00D36B4` (`MF_E_INVALIDMEDIATYPE`) unless padded up to at least 64 px.
pub const MIN_H264_DIMENSION: u32 = 64;

/// Compute the H.264 encoded frame dimension for a captured region dimension:
/// rounds odd values up to the next even integer and clamps non-zero values to
/// at least [`MIN_H264_DIMENSION`].
pub fn encoded_dimension(value: u32) -> u32 {
    if value == 0 {
        0
    } else {
        round_to_even(value).max(MIN_H264_DIMENSION)
    }
}

/// Optimized RGBA to BGRA bottom-up conversion.
///
/// Writes the converted pixels into the provided `out` buffer.
/// The `out` buffer must have size at least `width * height * 4`.
pub fn rgba_to_bgra_bottom_up_into(rgba: &[u8], out: &mut [u8], width: u32, height: u32) {
    let row_bytes = (width * 4) as usize;
    let height_usize = height as usize;
    let required = row_bytes.saturating_mul(height_usize);
    if rgba.len() < required || out.len() < required {
        // The region copy stops at the first incomplete source row and pads the rest.
        let source_width = width.min((rgba.len() / 4) as u32);
        rgba_region_to_bgra_bottom_up_into(rgba, source_width, height, out, width, height);
        return;
    }

    for y in 0..height_usize {
        let src_start = y * row_bytes;
        let dst_start = (height_usize - 1 - y) * row_bytes;
        let src_row = &rgba[src_start..src_start + row_bytes];
        let dst_row = &mut out[dst_start..dst_start + row_bytes];

        rgba_row_to_bgra(src_row, dst_row);
    }
}

#[inline]
fn rgba_row_to_bgra(source: &[u8], destination: &mut [u8]) {
    crate::simd::rgba_row_to_bgra(source, destination);
}

#[inline]
fn frame_copy_dimensions(
    output_len: usize,
    (src_width, src_height): (u32, u32),
    (dst_width, dst_height): (u32, u32),
) -> Option<(usize, usize, usize, usize)> {
    let row_bytes = (dst_width as usize) * 4;
    let total_bytes = row_bytes.saturating_mul(dst_height as usize);
    if output_len < total_bytes {
        return None;
    }
    Some((
        row_bytes,
        total_bytes,
        src_width.min(dst_width) as usize,
        src_height.min(dst_height) as usize,
    ))
}

#[inline]
fn fill_opaque_black_pixels(slice: &mut [u8]) {
    for px in slice.as_chunks_mut::<4>().0 {
        *px = [0, 0, 0, 255];
    }
}

/// Convert a captured RGBA frame into a zero-padded, bottom-up encoder frame.
#[cfg(any(windows, test))]
#[allow(dead_code)]
fn rgba_to_bgra_bottom_up_padded_into(
    rgba: &[u8],
    out: &mut [u8],
    source_dimensions: (u32, u32),
    frame_dimensions: (u32, u32),
) -> Result<(), String> {
    let (source_width, source_height) = source_dimensions;
    let (width, height) = frame_dimensions;
    if source_width > width || source_height > height {
        return Err("Captured frame is larger than the encoder frame".to_string());
    }

    let source_stride = (source_width as usize) * 4;
    let frame_stride = (width as usize) * 4;
    let source_len = source_stride
        .checked_mul(source_height as usize)
        .ok_or("Captured frame size overflow")?;
    let frame_len = frame_stride
        .checked_mul(height as usize)
        .ok_or("Encoder frame size overflow")?;
    if rgba.len() < source_len || out.len() < frame_len {
        return Err("Frame buffer is smaller than its dimensions".to_string());
    }

    let src_h = source_height as usize;
    let dst_h = height as usize;
    out[..(dst_h - src_h) * frame_stride].fill(0);
    for y in 0..src_h {
        let src_start = y * source_stride;
        let dst_start = (dst_h - 1 - y) * frame_stride;
        let source_row = &rgba[src_start..src_start + source_stride];
        let (destination_row, right_pad) =
            out[dst_start..dst_start + frame_stride].split_at_mut(source_stride);
        right_pad.fill(0);
        rgba_row_to_bgra(source_row, destination_row);
    }
    Ok(())
}

// The full-frame converter advances both buffers by the destination stride.
fn can_convert_full_frame(
    (src_width, src_height): (u32, u32),
    (dst_width, dst_height): (u32, u32),
    available: usize,
    required: usize,
) -> bool {
    src_width == dst_width && src_height >= dst_height && available >= required
}

/// Convert a `src_width × src_height` top-down RGBA buffer into a
/// `dst_width × dst_height` bottom-up BGRA buffer, placing the source image at
/// the visual top-left and padding any extra right/bottom pixels with opaque black.
pub fn rgba_region_to_bgra_bottom_up_into(
    rgba: &[u8],
    src_width: u32,
    src_height: u32,
    out: &mut [u8],
    dst_width: u32,
    dst_height: u32,
) {
    let Some((dst_row_bytes, total_dst_bytes, copy_w, copy_h)) =
        frame_copy_dimensions(out.len(), (src_width, src_height), (dst_width, dst_height))
    else {
        return;
    };
    if can_convert_full_frame(
        (src_width, src_height),
        (dst_width, dst_height),
        rgba.len(),
        total_dst_bytes,
    ) {
        rgba_to_bgra_bottom_up_into(rgba, out, dst_width, dst_height);
        return;
    }

    let src_row_bytes = (src_width as usize) * 4;
    let copy_row_bytes = copy_w * 4;
    let dst_h = dst_height as usize;
    let mut rows_copied = 0usize;

    for y in 0..copy_h {
        let src_start = y * src_row_bytes;
        let Some(src_row) = rgba.get(src_start..src_start + copy_row_bytes) else {
            break;
        };
        let dst_start = (dst_h - 1 - y) * dst_row_bytes;
        let (dst_row, right_pad) =
            out[dst_start..dst_start + dst_row_bytes].split_at_mut(copy_row_bytes);
        fill_opaque_black_pixels(right_pad);

        rgba_row_to_bgra(src_row, dst_row);
        rows_copied += 1;
    }

    fill_opaque_black_pixels(&mut out[..(dst_h - rows_copied) * dst_row_bytes]);
}

/// Convert a `src_width × src_height` top-down BGRA buffer into a
/// `dst_width × dst_height` bottom-up BGRA buffer, placing the source image at
/// the visual top-left and padding any extra right/bottom pixels with opaque black.
pub fn bgra_top_down_region_to_bottom_up_into(
    bgra: &[u8],
    src_width: u32,
    src_height: u32,
    out: &mut [u8],
    dst_width: u32,
    dst_height: u32,
) {
    let Some((dst_row_bytes, _, copy_w, copy_h)) =
        frame_copy_dimensions(out.len(), (src_width, src_height), (dst_width, dst_height))
    else {
        return;
    };
    let src_row_bytes = (src_width as usize) * 4;
    let copy_row_bytes = copy_w * 4;
    let dst_h = dst_height as usize;
    let mut rows_copied = 0usize;

    for y in 0..copy_h {
        let src_start = y * src_row_bytes;
        let Some(src_row) = bgra.get(src_start..src_start + copy_row_bytes) else {
            break;
        };
        let dst_start = (dst_h - 1 - y) * dst_row_bytes;
        let (dst_row, right_pad) =
            out[dst_start..dst_start + dst_row_bytes].split_at_mut(copy_row_bytes);
        dst_row.copy_from_slice(src_row);
        fill_opaque_black_pixels(right_pad);
        rows_copied += 1;
    }

    fill_opaque_black_pixels(&mut out[..(dst_h - rows_copied) * dst_row_bytes]);
}

#[cfg(windows)]
use record_loop_win32 as record_loop;

#[cfg(windows)]
#[cfg_attr(coverage_nightly, coverage(off))]
fn record_loop_win32(
    output_path: PathBuf,
    screen_x: i32,
    screen_y: i32,
    region: Region,
    fps: u32,
    stop_rx: mpsc::Receiver<()>,
) -> Result<PathBuf, String> {
    use std::fs;
    if let Some(parent) = output_path.parent() {
        fs::create_dir_all(parent).map_err(recording_error("Failed to create recording dir"))?;
    }
    // SAFETY: `wmf_record` calls COM and Media Foundation APIs that require
    // the current thread to have COM initialised (done inside `wmf_record`
    // via `CoGuard`). The output path, region, and stop channel are valid.
    unsafe { wmf_record(&output_path, screen_x, screen_y, region, fps, stop_rx) }
}

#[cfg(not(windows))]
fn record_loop(
    _output_path: PathBuf,
    _screen_x: i32,
    _screen_y: i32,
    _region: Region,
    _fps: u32,
    _stop_rx: mpsc::Receiver<()>,
) -> Result<PathBuf, String> {
    Err("Recording is only supported on Windows".to_string())
}

/// Preserve the system's error details while identifying the recording operation.
#[cfg(windows)]
fn recording_error<E: std::fmt::Display>(operation: &'static str) -> impl FnOnce(E) -> String {
    move |error| format!("{operation}: {error}")
}

/// Persistent Win32 GDI region capturer that reuses a single monitor DC,
/// compatible memory DC, and `HBITMAP` across all frames of a recording session.
#[cfg(windows)]
struct GdiRegionCapturer {
    #[cfg(test)]
    release_results: Option<mpsc::Sender<[bool; 4]>>,
    hdc_monitor: windows::Win32::Graphics::Gdi::HDC,
    hdc_mem: windows::Win32::Graphics::Gdi::HDC,
    hbm: windows::Win32::Graphics::Gdi::HBITMAP,
    old_obj: windows::Win32::Graphics::Gdi::HGDIOBJ,
    src_x: i32,
    src_y: i32,
    capture_w: u32,
    capture_h: u32,
    bitmap_w: u32,
    bitmap_h: u32,
}

#[cfg(windows)]
impl GdiRegionCapturer {
    #[cfg_attr(coverage_nightly, coverage(off))]
    unsafe fn new(raw_hmonitor: isize, region: Region) -> Result<Self, String> {
        use windows::Win32::Graphics::Gdi::{PatBlt, BLACKNESS};

        let monitor_info = crate::gdi::monitor_info(raw_hmonitor)?;

        let hdc_monitor = crate::gdi::monitor_dc(&monitor_info)?;

        let bitmap_w = encoded_dimension(region.physical_width);
        let bitmap_h = encoded_dimension(region.physical_height);
        let (hdc_mem, hbm, old_obj) =
            crate::gdi::prepare_capture(hdc_monitor, bitmap_w as i32, bitmap_h as i32)?;
        if bitmap_w != region.physical_width || bitmap_h != region.physical_height {
            let _ = PatBlt(hdc_mem, 0, 0, bitmap_w as i32, bitmap_h as i32, BLACKNESS);
        }
        Ok(Self {
            #[cfg(test)]
            release_results: None,
            hdc_monitor,
            hdc_mem,
            hbm,
            old_obj,
            src_x: region.physical_x,
            src_y: region.physical_y,
            capture_w: region.physical_width,
            capture_h: region.physical_height,
            bitmap_w,
            bitmap_h,
        })
    }

    /// Capture the region directly into the bottom-up BGRA `out` buffer (`dst_w × dst_h`).
    #[cfg_attr(coverage_nightly, coverage(off))]
    unsafe fn capture_into(
        &self,
        out: &mut [u8],
        dst_w: u32,
        dst_h: u32,
        scratch_bgra: &mut Vec<u8>,
    ) -> Result<(), String> {
        self.capture_from(self.hdc_monitor, out, dst_w, dst_h, scratch_bgra)
    }

    /// The source DC must be valid and compatible with the capture bitmap.
    unsafe fn capture_from(
        &self,
        source: windows::Win32::Graphics::Gdi::HDC,
        out: &mut [u8],
        dst_w: u32,
        dst_h: u32,
        scratch_bgra: &mut Vec<u8>,
    ) -> Result<(), String> {
        use windows::Win32::Graphics::Gdi::{
            BitBlt, GetDIBits, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, SRCCOPY,
        };

        let required_out = (dst_w as usize)
            .saturating_mul(dst_h as usize)
            .saturating_mul(4);
        if out.len() < required_out {
            return Err("Output buffer is smaller than frame dimensions".to_string());
        }

        BitBlt(
            self.hdc_mem,
            0,
            0,
            self.capture_w as i32,
            self.capture_h as i32,
            Some(source),
            self.src_x,
            self.src_y,
            SRCCOPY,
        )
        .map_err(recording_error("BitBlt failed"))?;

        if self.bitmap_w == dst_w && self.bitmap_h == dst_h {
            let mut bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: dst_w as i32,
                    biHeight: dst_h as i32, // positive = bottom-up BGRA (RGB32)
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let scan_lines = GetDIBits(
                self.hdc_mem,
                self.hbm,
                0,
                dst_h,
                Some(out.as_mut_ptr() as *mut _),
                &mut bmi,
                DIB_RGB_COLORS,
            );
            return crate::gdi::check_scanlines(scan_lines, dst_h as i32);
        }

        let needed = (self.bitmap_w as usize) * (self.bitmap_h as usize) * 4;
        if scratch_bgra.len() < needed {
            scratch_bgra.resize(needed, 0);
        }
        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: self.bitmap_w as i32,
                biHeight: -(self.bitmap_h as i32), // negative = top-down BGRA
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let scan_lines = GetDIBits(
            self.hdc_mem,
            self.hbm,
            0,
            self.bitmap_h,
            Some(scratch_bgra.as_mut_ptr() as *mut _),
            &mut bmi,
            DIB_RGB_COLORS,
        );
        crate::gdi::check_scanlines(scan_lines, self.bitmap_h as i32)?;
        bgra_top_down_region_to_bottom_up_into(
            &scratch_bgra[..needed],
            self.bitmap_w,
            self.bitmap_h,
            out,
            dst_w,
            dst_h,
        );
        Ok(())
    }
}

#[cfg(windows)]
impl Drop for GdiRegionCapturer {
    fn drop(&mut self) {
        use windows::Win32::Graphics::Gdi::{DeleteDC, DeleteObject, SelectObject};
        unsafe {
            let _previous = SelectObject(self.hdc_mem, self.old_obj);
            let _bitmap = DeleteObject(self.hbm.into());
            let _memory = DeleteDC(self.hdc_mem);
            let _monitor = DeleteDC(self.hdc_monitor);

            // Report the native results without panicking in the destructor.
            #[cfg(test)]
            if let Some(results) = &self.release_results {
                let _ = results.send([
                    _previous == self.hbm.into(),
                    _bitmap.as_bool(),
                    _memory.as_bool(),
                    _monitor.as_bool(),
                ]);
            }
        }
    }
}

/// RAII guard for COM initialisation.  Calls `CoInitializeEx` on creation
/// and `CoUninitialize` on drop, ensuring COM is always properly shut down.
#[cfg(windows)]
struct CoGuard;

#[cfg(windows)]
impl CoGuard {
    // SAFETY: `CoInitializeEx` is safe to call once per thread. The guard
    // ensures `CoUninitialize` is called exactly once (in `Drop`).
    #[cfg_attr(coverage_nightly, coverage(off))]
    unsafe fn init() -> Result<Self, String> {
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

        CoInitializeEx(None, COINIT_MULTITHREADED)
            .ok()
            .map_err(recording_error("CoInitializeEx failed"))?;
        Ok(Self)
    }
}

#[cfg(windows)]
impl Drop for CoGuard {
    fn drop(&mut self) {
        // SAFETY: Paired with the `CoInitializeEx` in `init()`. Called
        // exactly once because `CoGuard` is not `Clone`.
        unsafe {
            windows::Win32::System::Com::CoUninitialize();
        }
    }
}

/// RAII guard for Media Foundation.  Calls `MFStartup` on creation and
/// `MFShutdown` on drop.
#[cfg(windows)]
struct MfGuard;

#[cfg(windows)]
impl MfGuard {
    // SAFETY: `MFStartup` must be called before any MF API. The guard
    // ensures `MFShutdown` is called exactly once (in `Drop`).
    #[cfg_attr(coverage_nightly, coverage(off))]
    unsafe fn startup() -> Result<Self, String> {
        use windows::Win32::Media::MediaFoundation::{MFStartup, MFSTARTUP_NOSOCKET, MF_VERSION};

        MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET).map_err(recording_error("MFStartup failed"))?;
        Ok(Self)
    }
}

#[cfg(windows)]
impl Drop for MfGuard {
    fn drop(&mut self) {
        // SAFETY: Paired with `MFStartup` in `startup()`. Called exactly
        // once because `MfGuard` is not `Clone`.
        unsafe {
            let _ = windows::Win32::Media::MediaFoundation::MFShutdown();
        }
    }
}

#[cfg(windows)]
#[cfg_attr(coverage_nightly, coverage(off))]
unsafe fn create_sink_writer_attributes(
    enable_hw_transforms: bool,
    low_latency: bool,
) -> Result<windows::Win32::Media::MediaFoundation::IMFAttributes, String> {
    use windows::Win32::Media::MediaFoundation::{
        IMFAttributes, MFCreateAttributes, MF_LOW_LATENCY, MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS,
    };

    let mut attrs: Option<IMFAttributes> = None;
    MFCreateAttributes(&mut attrs, 2).map_err(recording_error("MFCreateAttributes"))?;
    let attrs = attrs.ok_or("MFCreateAttributes returned None")?;
    attrs
        .SetUINT32(
            &MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS,
            u32::from(enable_hw_transforms),
        )
        .map_err(recording_error(
            "SetUINT32 MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS",
        ))?;
    attrs
        .SetUINT32(&MF_LOW_LATENCY, u32::from(low_latency))
        .map_err(recording_error("SetUINT32 MF_LOW_LATENCY"))?;
    Ok(attrs)
}

#[cfg(windows)]
#[cfg_attr(coverage_nightly, coverage(off))]
unsafe fn create_sink_writer_with_attrs(
    pcwstr: windows::core::PCWSTR,
    attrs: Option<&windows::Win32::Media::MediaFoundation::IMFAttributes>,
    width: u32,
    height: u32,
    fps: u32,
) -> Result<(windows::Win32::Media::MediaFoundation::IMFSinkWriter, u32), String> {
    use windows::Win32::Media::MediaFoundation::*;

    let sink_writer: IMFSinkWriter = MFCreateSinkWriterFromURL(pcwstr, None, attrs)
        .map_err(recording_error("MFCreateSinkWriterFromURL failed"))?;

    // Output type: H264
    let out_video: IMFMediaType =
        MFCreateMediaType().map_err(recording_error("MFCreateMediaType"))?;
    out_video
        .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
        .map_err(recording_error("out SetGUID major"))?;
    out_video
        .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)
        .map_err(recording_error("out SetGUID H264"))?;
    out_video
        .SetUINT32(&MF_MT_AVG_BITRATE, 1_500_000)
        .map_err(recording_error("out SetUINT32 bitrate"))?;
    out_video
        .SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(width, height))
        .map_err(recording_error("out SetUINT64 frame size"))?;
    out_video
        .SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(fps, 1))
        .map_err(recording_error("out SetUINT64 frame rate"))?;
    out_video
        .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
        .map_err(recording_error("out SetUINT32 interlace"))?;
    out_video
        .SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1))
        .map_err(recording_error("out SetUINT64 aspect ratio"))?;

    let video_idx = sink_writer
        .AddStream(&out_video)
        .map_err(recording_error("AddStream"))?;

    // Input type: RGB32 (BGRA bottom-up)
    let in_video: IMFMediaType =
        MFCreateMediaType().map_err(recording_error("MFCreateMediaType in"))?;
    in_video
        .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
        .map_err(recording_error("in SetGUID major"))?;
    in_video
        .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)
        .map_err(recording_error("in SetGUID RGB32"))?;
    in_video
        .SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(width, height))
        .map_err(recording_error("in SetUINT64 frame size"))?;
    in_video
        .SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(fps, 1))
        .map_err(recording_error("in SetUINT64 frame rate"))?;
    in_video
        .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
        .map_err(recording_error("in SetUINT32 interlace"))?;
    in_video
        .SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1))
        .map_err(recording_error("in SetUINT64 aspect ratio"))?;

    sink_writer
        .SetInputMediaType(video_idx, &in_video, None)
        .map_err(recording_error("SetInputMediaType"))?;

    sink_writer
        .BeginWriting()
        .map_err(recording_error("BeginWriting"))?;

    Ok((sink_writer, video_idx))
}

#[cfg(windows)]
#[cfg_attr(coverage_nightly, coverage(off))]
unsafe fn create_configured_sink_writer(
    pcwstr: windows::core::PCWSTR,
    width: u32,
    height: u32,
    fps: u32,
) -> Result<(windows::Win32::Media::MediaFoundation::IMFSinkWriter, u32), String> {
    choose_sink_writer(
        |hardware| create_sink_writer_attributes(hardware, true),
        |attrs| create_sink_writer_with_attrs(pcwstr, attrs, width, height, fps),
    )
}

/// Prefer hardware transforms, then software, then Media Foundation defaults.
#[cfg(windows)]
fn choose_sink_writer<A, T>(
    mut attributes: impl FnMut(bool) -> Result<A, String>,
    mut open: impl FnMut(Option<&A>) -> Result<T, String>,
) -> Result<T, String> {
    for hardware in [true, false] {
        if let Ok(attrs) = attributes(hardware) {
            if let Ok(writer) = open(Some(&attrs)) {
                return Ok(writer);
            }
        }
    }
    open(None)
}

/// The selected region is already in monitor-local physical pixels. The
/// ordinary capture_area API would multiply it by the display scale again.
#[cfg(windows)]
fn capture_recording_area(
    screen: &screenshots::Screen,
    region: Region,
) -> Result<screenshots::image::RgbaImage, String> {
    screen
        .capture_area_ignore_area_check(
            region.physical_x,
            region.physical_y,
            region.physical_width,
            region.physical_height,
        )
        .map_err(recording_error("Failed to capture area"))
}

#[cfg(windows)]
fn capture_recording_frame(
    gdi: Option<&GdiRegionCapturer>,
    screen: &screenshots::Screen,
    region: Region,
    dst: &mut [u8],
    (width, height): (u32, u32),
    scratch: &mut Vec<u8>,
) -> Result<(), String> {
    if let Some(capturer) = gdi {
        // SAFETY: The capturer owns the monitor and memory DCs during the copy.
        unsafe { capturer.capture_into(dst, width, height, scratch) }
    } else {
        capture_fallback_into(
            || capture_recording_area(screen, region),
            dst,
            width,
            height,
        )
    }
}

/// Convert a successful fallback capture to the encoder's bottom-up BGRA layout.
#[cfg(any(windows, test))]
fn capture_fallback_into(
    capture: impl FnOnce() -> Result<screenshots::image::RgbaImage, String>,
    dst: &mut [u8],
    width: u32,
    height: u32,
) -> Result<(), String> {
    let image = capture()?;
    rgba_region_to_bgra_bottom_up_into(
        image.as_raw(),
        image.width(),
        image.height(),
        dst,
        width,
        height,
    );
    Ok(())
}

/// RAII guard raising Windows multimedia timer resolution to `period_ms`
/// while a recording loop is active so `recv_timeout` sleeps stay accurate.
#[cfg(any(windows, test))]
struct TimerPeriodGuard<F: Fn(u32)> {
    period_ms: u32,
    release: F,
}

#[cfg(any(windows, test))]
impl<F: Fn(u32)> TimerPeriodGuard<F> {
    fn request(period_ms: u32, begin: impl FnOnce(u32) -> bool, release: F) -> Option<Self> {
        if begin(period_ms) {
            Some(Self { period_ms, release })
        } else {
            None
        }
    }
}

#[cfg(any(windows, test))]
impl<F: Fn(u32)> Drop for TimerPeriodGuard<F> {
    fn drop(&mut self) {
        (self.release)(self.period_ms);
    }
}

/// Inspect a COM object's live reference count via `AddRef`/`Release` without changing it.
#[cfg(windows)]
#[cfg_attr(coverage_nightly, coverage(off))]
unsafe fn com_ref_count<T: windows::core::Interface>(obj: &T) -> u32 {
    let vtbl = obj.assume_vtable::<windows::core::IUnknown>();
    let raw = obj.as_raw();
    let _ = (vtbl.AddRef)(raw);
    (vtbl.Release)(raw)
}

#[cfg(windows)]
const MAX_POOLED_SAMPLES: usize = 8;

/// Frames must fit both a Media Foundation DWORD and a Rust byte slice.
#[cfg(windows)]
fn media_buffer_len(bytes: usize) -> Result<u32, String> {
    u32::try_from(bytes)
        .ok()
        .filter(|_| bytes <= isize::MAX as usize)
        .ok_or_else(|| "Recording frame size exceeds Media Foundation buffer limits".to_string())
}

/// Reuses `IMFSample` + `IMFMediaBuffer` allocations across recording frames
/// once Media Foundation releases its external references to earlier samples.
#[cfg(windows)]
struct SamplePool {
    frame_bytes: usize,
    samples: Vec<windows::Win32::Media::MediaFoundation::IMFSample>,
}

#[cfg(windows)]
impl SamplePool {
    fn new(frame_bytes: usize) -> Self {
        Self {
            frame_bytes,
            samples: Vec::with_capacity(MAX_POOLED_SAMPLES),
        }
    }

    #[cfg_attr(coverage_nightly, coverage(off))]
    unsafe fn acquire(
        &mut self,
    ) -> Result<
        (
            windows::Win32::Media::MediaFoundation::IMFSample,
            windows::Win32::Media::MediaFoundation::IMFMediaBuffer,
        ),
        String,
    > {
        use windows::Win32::Media::MediaFoundation::{MFCreateMemoryBuffer, MFCreateSample};

        for sample in &self.samples {
            if com_ref_count(sample) == 1 {
                if let Ok(buffer) = sample.GetBufferByIndex(0) {
                    if com_ref_count(&buffer) == 2 {
                        return Ok((sample.clone(), buffer));
                    }
                }
            }
        }

        let buffer = MFCreateMemoryBuffer(media_buffer_len(self.frame_bytes)?)
            .map_err(recording_error("MFCreateMemoryBuffer"))?;
        let sample = MFCreateSample().map_err(recording_error("MFCreateSample"))?;
        sample
            .AddBuffer(&buffer)
            .map_err(recording_error("AddBuffer"))?;
        if self.samples.len() < MAX_POOLED_SAMPLES {
            self.samples.push(sample.clone());
        }
        Ok((sample, buffer))
    }

    /// Return the capture slot before encoding, even when sample preparation fails.
    unsafe fn prepare_frame(
        &mut self,
        pixels: Vec<u8>,
        recycle: &mpsc::SyncSender<Vec<u8>>,
    ) -> Result<windows::Win32::Media::MediaFoundation::IMFSample, String> {
        let prepared = self.acquire().and_then(|(sample, buffer)| {
            fill_locked_media_buffer_with(&buffer, self.frame_bytes, |dst| {
                dst.copy_from_slice(&pixels);
                Ok(())
            })?;
            Ok(sample)
        });
        let _ = recycle.try_send(pixels);
        prepared
    }

    /// Drain all queued frames, allowing the writer to recover after a dropped frame.
    unsafe fn encode_frames(
        &mut self,
        frames: mpsc::Receiver<(Vec<u8>, i64, i64)>,
        recycle: &mpsc::SyncSender<Vec<u8>>,
        mut submit: impl FnMut(
            &windows::Win32::Media::MediaFoundation::IMFSample,
            i64,
            i64,
        ) -> Result<(), String>,
    ) {
        for (frame_index, (buf, time, duration)) in frames.into_iter().enumerate() {
            let result = self
                .prepare_frame(buf, recycle)
                .and_then(|sample| submit(&sample, time, duration));
            if let Err(e) = result {
                log::warn!("Failed to write recording frame {frame_index}: {e}");
            }
        }
    }
}

#[cfg(windows)]
fn wait_for_encoder(ready: &mpsc::Receiver<Result<(), String>>) -> Result<(), String> {
    ready
        .recv()
        .map_err(|_| "Recording encoder thread terminated before ready".to_string())?
}

#[cfg(windows)]
fn join_encoder(handle: thread::JoinHandle<Result<(), String>>) -> Result<(), String> {
    handle
        .join()
        .map_err(|_| "Recording encoder thread panicked".to_string())?
}

#[cfg(windows)]
const FRAME_RING_SLOTS: usize = 3;

/// Skip a busy slot or recycle a failed capture. Stop when the encoder disconnects.
#[cfg(windows)]
fn queue_capture(
    free_rx: &mpsc::Receiver<Vec<u8>>,
    free_tx: &mpsc::SyncSender<Vec<u8>>,
    filled_tx: &mpsc::SyncSender<(Vec<u8>, i64, i64)>,
    timestamp_hns: i64,
    duration_hns: i64,
    capture: impl FnOnce(&mut [u8]) -> Result<(), String>,
) -> bool {
    // The free queue remains connected while we hold its sender.
    let Ok(mut buf) = free_rx.try_recv() else {
        return true;
    };
    if let Err(e) = capture(&mut buf) {
        log::warn!("Failed to capture frame at {timestamp_hns}: {e}");
        let _ = free_tx.send(buf);
        return true;
    }
    filled_tx.send((buf, timestamp_hns, duration_hns)).is_ok()
}

#[cfg(windows)]
fn capture_frames(
    fps: u32,
    stop_rx: &mpsc::Receiver<()>,
    free_rx: mpsc::Receiver<Vec<u8>>,
    free_tx: mpsc::SyncSender<Vec<u8>>,
    filled_tx: mpsc::SyncSender<(Vec<u8>, i64, i64)>,
    mut capture: impl FnMut(&mut [u8]) -> Result<(), String>,
) {
    let mut pacer = FramePacer::new(fps, Instant::now());
    loop {
        let (timestamp_hns, duration_hns, next_deadline) = pacer.next_frame(Instant::now());
        if !queue_capture(
            &free_rx,
            &free_tx,
            &filled_tx,
            timestamp_hns,
            duration_hns,
            &mut capture,
        ) {
            break;
        }
        let wait = next_deadline.saturating_duration_since(Instant::now());
        match stop_rx.recv_timeout(wait) {
            Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

/// Perform the actual Media Foundation recording with pipelined capture and encode threads.
///
/// # Safety
///
/// Caller must be free to spawn the encoder thread (which owns COM and Media
/// Foundation initialization via [`CoGuard`]/[`MfGuard`]).
#[cfg(windows)]
#[cfg_attr(coverage_nightly, coverage(off))]
unsafe fn wmf_record(
    output_path: &Path,
    screen_x: i32,
    screen_y: i32,
    region: Region,
    fps: u32,
    stop_rx: mpsc::Receiver<()>,
) -> Result<PathBuf, String> {
    use windows::core::PCWSTR;

    // Find the screen by its origin before creating the output MP4 file.
    let screens = crate::capture::all_screens()?;
    let screen = screens
        .into_iter()
        .find(|s| s.display_info.x == screen_x && s.display_info.y == screen_y)
        .ok_or_else(|| format!("Screen at ({screen_x},{screen_y}) not found"))?;
    // Windows reports display mode dimensions in physical pixels.
    validate_capture_region(
        region,
        screen.display_info.width,
        screen.display_info.height,
    )?;

    // Ensure even dimensions and >= MIN_H264_DIMENSION (H.264 MFT requirement).
    let width = encoded_dimension(region.physical_width);
    let height = encoded_dimension(region.physical_height);
    let frame_bytes = (width as usize)
        .saturating_mul(height as usize)
        .saturating_mul(4);
    media_buffer_len(frame_bytes)?;

    let (free_tx, free_rx) = mpsc::sync_channel::<Vec<u8>>(FRAME_RING_SLOTS);
    let (filled_tx, filled_rx) = mpsc::sync_channel::<(Vec<u8>, i64, i64)>(FRAME_RING_SLOTS);
    let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);

    for _ in 0..FRAME_RING_SLOTS {
        let _ = free_tx.send(vec![0u8; frame_bytes]);
    }

    let path_wide = crate::settings::wide(&output_path.to_string_lossy());
    let encoder_free_tx = free_tx.clone();
    let encoder_handle = thread::Builder::new()
        .name("wmf-encoder".into())
        .spawn(move || -> Result<(), String> {
            let report_failure = |e: &String| {
                let _ = ready_tx.send(Err(e.clone()));
            };
            let _co = CoGuard::init().inspect_err(report_failure)?;
            let _mf = MfGuard::startup().inspect_err(report_failure)?;

            // Release all Media Foundation COM objects before `_mf`/`_co` drop.
            let pcwstr = PCWSTR(path_wide.as_ptr());
            let (sink_writer, video_idx) =
                create_configured_sink_writer(pcwstr, width, height, fps)
                    .inspect_err(report_failure)?;
            let _ = ready_tx.send(Ok(()));

            let mut pool = SamplePool::new(frame_bytes);
            pool.encode_frames(filled_rx, &encoder_free_tx, |sample, time, duration| {
                submit_prepared_sample(&sink_writer, video_idx, sample, time, duration)?;
                #[cfg(test)]
                tests::LIVE_RECORDING_SAMPLES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Ok(())
            });

            sink_writer
                .Finalize()
                .map_err(recording_error("Finalize"))?;
            Ok(())
        })
        .map_err(recording_error("Failed to start recording encoder thread"))?;

    if let Err(e) = wait_for_encoder(&ready_rx) {
        drop(filled_tx);
        let _ = join_encoder(encoder_handle);
        return Err(e);
    }

    use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod, TIMERR_NOERROR};
    let _timer_period = TimerPeriodGuard::request(
        1,
        |ms| timeBeginPeriod(ms) == TIMERR_NOERROR,
        |ms| {
            let _ = timeEndPeriod(ms);
        },
    );
    let gdi_capturer =
        GdiRegionCapturer::new(screen.display_info.raw_handle.0 as isize, region).ok();
    let mut scratch_bgra = Vec::new();
    capture_frames(fps, &stop_rx, free_rx, free_tx, filled_tx, |buf| {
        capture_recording_frame(
            gdi_capturer.as_ref(),
            &screen,
            region,
            buf,
            (width, height),
            &mut scratch_bgra,
        )
    });
    join_encoder(encoder_handle)?;
    Ok(output_path.to_owned())
}

/// Pack two u32 values into a single u64 (hi in upper 32 bits, lo in lower 32).
///
/// Used to encode frame size (`width | height`) and frame rate (`fps | 1`)
/// for Media Foundation attribute APIs that take a single u64.
///
/// # Examples
///
/// ```
/// use rustshot::record::pack_u32_pair;
///
/// assert_eq!(pack_u32_pair(1920, 1080), (1920u64 << 32) | 1080);
/// assert_eq!(pack_u32_pair(30, 1), (30u64 << 32) | 1);
/// ```
#[allow(dead_code)]
pub fn pack_u32_pair(hi: u32, lo: u32) -> u64 {
    // `+` equals `|` here because the halves never overlap; unlike `|`, whose
    // `^` mutant is equivalent, every mutant of `+` changes the result.
    ((hi as u64) << 32) + (lo as u64)
}

#[cfg(windows)]
#[cfg_attr(coverage_nightly, coverage(off))]
unsafe fn fill_locked_media_buffer_with<F>(
    buffer: &windows::Win32::Media::MediaFoundation::IMFMediaBuffer,
    frame_bytes: usize,
    fill_frame: F,
) -> Result<(), String>
where
    F: FnOnce(&mut [u8]) -> Result<(), String>,
{
    let length = media_buffer_len(frame_bytes)?;
    let mut ptr: *mut u8 = std::ptr::null_mut();
    let mut capacity = 0;
    buffer
        .Lock(&mut ptr, Some(&mut capacity), None)
        .map_err(recording_error("Lock"))?;
    let fill_res = if ptr.is_null() || frame_bytes > capacity as usize {
        Err("Media buffer cannot hold the recording frame".to_string())
    } else {
        // SAFETY: Check the slice length directly, independent of the DWORD conversion.
        fill_frame(std::slice::from_raw_parts_mut(ptr, frame_bytes))
    };
    let unlock_res = buffer.Unlock().map_err(recording_error("Unlock"));
    fill_res?;
    unlock_res?;
    buffer
        .SetCurrentLength(length)
        .map_err(recording_error("SetCurrentLength"))?;
    Ok(())
}

#[cfg(windows)]
#[cfg_attr(coverage_nightly, coverage(off))]
unsafe fn submit_prepared_sample(
    sink_writer: &windows::Win32::Media::MediaFoundation::IMFSinkWriter,
    stream_index: u32,
    sample: &windows::Win32::Media::MediaFoundation::IMFSample,
    timestamp_hns: i64,
    duration_hns: i64,
) -> Result<(), String> {
    sample
        .SetSampleTime(timestamp_hns)
        .map_err(recording_error("SetSampleTime"))?;
    sample
        .SetSampleDuration(duration_hns)
        .map_err(recording_error("SetSampleDuration"))?;
    sink_writer
        .WriteSample(stream_index, sample)
        .map_err(recording_error("WriteSample"))?;
    Ok(())
}

/// Write one video frame to the sink writer by filling the locked `IMFMediaBuffer`
/// directly in-place (avoiding an intermediate full-frame `Vec<u8>` allocation and `memcpy`).
///
/// # Safety
///
/// Requires a valid, initialised `IMFSinkWriter` obtained from an active
/// Media Foundation session.
#[cfg(all(windows, test))]
#[cfg_attr(coverage_nightly, coverage(off))]
unsafe fn write_video_sample_with<F>(
    sink_writer: &windows::Win32::Media::MediaFoundation::IMFSinkWriter,
    stream_index: u32,
    frame_bytes: usize,
    timestamp_hns: i64,
    duration_hns: i64,
    fill_frame: F,
) -> Result<(), String>
where
    F: FnOnce(&mut [u8]) -> Result<(), String>,
{
    use windows::Win32::Media::MediaFoundation::*;

    let buffer = MFCreateMemoryBuffer(media_buffer_len(frame_bytes)?)
        .map_err(recording_error("MFCreateMemoryBuffer"))?;

    fill_locked_media_buffer_with(&buffer, frame_bytes, fill_frame)?;

    let sample: IMFSample = MFCreateSample().map_err(recording_error("MFCreateSample"))?;
    sample
        .AddBuffer(&buffer)
        .map_err(recording_error("AddBuffer"))?;
    submit_prepared_sample(
        sink_writer,
        stream_index,
        &sample,
        timestamp_hns,
        duration_hns,
    )
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use crate::selection::test_region;

    // Only the live recording test starts a working encoder in this process.
    #[cfg(windows)]
    pub(super) static LIVE_RECORDING_SAMPLES: std::sync::atomic::AtomicUsize =
        std::sync::atomic::AtomicUsize::new(0);

    #[test]
    fn timer_period_is_released_once_only_when_acquired() {
        let releases = std::cell::Cell::new(0);
        for granted in [false, true] {
            let guard = TimerPeriodGuard::request(
                2,
                |period| {
                    assert_eq!(period, 2);
                    granted
                },
                |period| {
                    assert_eq!(period, 2);
                    releases.set(releases.get() + 1);
                },
            );
            assert_eq!(releases.get(), 0);
            assert_eq!(guard.is_some(), granted);
            drop(guard);
            assert_eq!(releases.get(), i32::from(granted));
        }
    }

    #[test]
    fn rgba_fast_path_requires_matching_stride_and_enough_complete_rows() {
        let fits = |src, len| can_convert_full_frame(src, (3, 2), len, 24);
        assert!(fits((3, 2), 24));
        assert!(fits((3, 3), 36));
        assert!(!fits((4, 2), 32));
        assert!(!fits((3, 1), 24));
        assert!(!fits((3, 2), 23));
    }

    #[test]
    fn recording_frame_padding_preserves_odd_capture_pixels() {
        for (source_width, source_height) in [(101, 100), (100, 101), (101, 101)] {
            let width = round_to_even(source_width);
            let height = round_to_even(source_height);
            let rgba: Vec<u8> = (0..source_height)
                .flat_map(|y| (0..source_width).flat_map(move |x| [x as u8, y as u8, 77, 255]))
                .collect();
            let mut bgra = vec![123; (width * height * 4) as usize];

            rgba_to_bgra_bottom_up_padded_into(
                &rgba,
                &mut bgra,
                (source_width, source_height),
                (width, height),
            )
            .unwrap();

            for y in 0..height {
                for x in 0..width {
                    let offset = (((height - 1 - y) * width + x) * 4) as usize;
                    let expected = if x < source_width && y < source_height {
                        [77, y as u8, x as u8, 255]
                    } else {
                        [0; 4]
                    };
                    assert_eq!(
                        &bgra[offset..offset + 4],
                        &expected,
                        "{source_width}x{source_height} at ({x},{y})"
                    );
                }
            }
        }
    }

    #[test]
    fn recording_frame_padding_matches_even_frame_conversion() {
        let rgba: Vec<u8> = (0..4 * 6 * 4).collect();
        let mut bgra = vec![0; rgba.len()];
        rgba_to_bgra_bottom_up_padded_into(&rgba, &mut bgra, (4, 6), (4, 6)).unwrap();
        assert_eq!(bgra, rgba_to_bgra_bottom_up(&rgba, 4, 6));
    }

    #[test]
    fn recording_frame_padding_handles_smaller_capture() {
        let rgba = [10, 20, 30, 255, 40, 50, 60, 128];
        let mut bgra = [123; 64];
        rgba_to_bgra_bottom_up_padded_into(&rgba, &mut bgra, (2, 1), (4, 4)).unwrap();
        let mut expected = [0; 64];
        expected[48..56].copy_from_slice(&[30, 20, 10, 255, 60, 50, 40, 128]);
        assert_eq!(bgra, expected);
    }

    #[test]
    fn recording_frame_padding_clears_all_unused_rows_in_reused_buffer() {
        let mut bgra = [123; 48];
        rgba_to_bgra_bottom_up_padded_into(&[255; 16], &mut bgra, (2, 2), (2, 6)).unwrap();
        assert_eq!(&bgra[..32], &[0; 32]);
        assert_eq!(&bgra[32..], &[255; 16]);
    }

    #[test]
    fn recording_frame_padding_rejects_incompatible_dimensions() {
        for dimensions in [(5, 4), (4, 5)] {
            let rgba = [0; 80];
            let mut bgra = [123; 64];
            assert!(
                rgba_to_bgra_bottom_up_padded_into(&rgba, &mut bgra, dimensions, (4, 4)).is_err()
            );
            assert_eq!(bgra, [123; 64]);
        }
    }

    #[test]
    fn recording_frame_padding_rejects_incomplete_buffers() {
        for (source_len, frame_len) in [(15, 16), (16, 15)] {
            let rgba = vec![0; source_len];
            let mut bgra = vec![123; frame_len];
            assert!(rgba_to_bgra_bottom_up_padded_into(&rgba, &mut bgra, (2, 2), (2, 2)).is_err());
            assert_eq!(bgra, vec![123; frame_len]);
        }
    }

    // -------------------------------------------------------------------------
    // get_recording_dir tests
    // -------------------------------------------------------------------------

    #[test]
    fn get_recording_dir_is_named_recordings_under_rustshot() {
        let dir = get_recording_dir();
        assert_eq!(dir.file_name().and_then(|n| n.to_str()), Some("recordings"));
        let parent = dir.parent().unwrap();
        assert_eq!(
            parent.file_name().and_then(|n| n.to_str()),
            Some("RustShot")
        );
    }

    #[test]
    fn get_recording_dir_parent_is_rustshot() {
        let dir = get_recording_dir();
        let parent = dir.parent().expect("recordings dir must have a parent");
        assert_eq!(
            parent.file_name().and_then(|n| n.to_str()),
            Some("RustShot"),
            "parent of recordings dir should be named RustShot"
        );
    }

    #[test]
    fn get_recording_dir_grandparent_is_pictures_or_dot() {
        let dir = get_recording_dir();
        let rustshot = dir.parent().expect("recordings must have parent");
        let grandparent = rustshot.parent().expect("RustShot must have parent");
        assert_eq!(
            grandparent,
            crate::settings::dir_or_current(dirs::picture_dir())
        );
    }

    #[test]
    fn get_recording_dir_is_absolute_or_dot_relative() {
        let dir = get_recording_dir();
        let is_absolute = dir.is_absolute();
        let starts_with_dot = dir.to_string_lossy().starts_with('.');
        assert!(
            is_absolute || starts_with_dot,
            "path should be absolute or start with '.', got: {}",
            dir.display()
        );
    }

    #[test]
    fn get_recording_dir_consistent_across_calls() {
        let dir1 = get_recording_dir();
        let dir2 = get_recording_dir();
        assert_eq!(
            dir1, dir2,
            "get_recording_dir must return the same path on repeated calls"
        );
    }

    #[test]
    fn get_recording_dir_has_at_least_three_components() {
        let dir = get_recording_dir();
        let component_count = dir.components().count();
        assert!(
            component_count >= 3,
            "path should have at least 3 components (root/pictures/RustShot/recordings), got: {}",
            component_count
        );
    }

    #[test]
    fn get_recording_dir_ends_with_recordings() {
        let dir = get_recording_dir();
        assert_eq!(
            dir.file_name().and_then(|n| n.to_str()),
            Some("recordings"),
            "last component of dir must be 'recordings'"
        );
    }

    // -------------------------------------------------------------------------
    // get_recording_path tests
    // -------------------------------------------------------------------------

    #[test]
    fn recording_output_path_has_mp4_extension() {
        let path = get_recording_path();
        assert_eq!(path.extension().and_then(|e| e.to_str()), Some("mp4"));
    }

    #[test]
    fn recording_path_filename_starts_with_recording() {
        let path = get_recording_path();
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        assert!(name.starts_with("recording_"), "got: {name}");
    }

    #[test]
    fn recording_path_is_under_recording_dir() {
        let path = get_recording_path();
        let parent = path.parent().expect("recording path must have a parent");
        let expected_dir = get_recording_dir();
        assert_eq!(
            parent, expected_dir,
            "parent of recording path should equal get_recording_dir()"
        );
    }

    #[test]
    fn get_recording_path_in_dir_uses_provided_directory() {
        let dir = PathBuf::from("/tmp/custom-recordings");
        let path = get_recording_path_in_dir(&dir);
        assert_eq!(path.parent(), Some(dir.as_path()));
        assert_eq!(path.extension().and_then(|ext| ext.to_str()), Some("mp4"));
    }

    #[test]
    fn get_recording_path_in_dir_filename_starts_with_recording() {
        let dir = PathBuf::from("/tmp/custom-recordings");
        let path = get_recording_path_in_dir(&dir);
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        assert!(name.starts_with("recording_"));
        assert!(name.ends_with(".mp4"));
    }

    #[test]
    fn recording_path_filename_contains_digits() {
        let path = get_recording_path();
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let has_digits = name.chars().any(|c| c.is_ascii_digit());
        assert!(
            has_digits,
            "filename should contain timestamp digits, got: {name}"
        );
    }

    #[test]
    fn recording_path_two_calls_same_prefix_and_suffix() {
        let p1 = get_recording_path();
        let p2 = get_recording_path();
        let n1 = p1.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let n2 = p2.file_name().and_then(|n| n.to_str()).unwrap_or("");
        assert!(
            n1.starts_with("recording_") && n1.ends_with(".mp4"),
            "first path should start with 'recording_' and end with '.mp4', got: {n1}"
        );
        assert!(
            n2.starts_with("recording_") && n2.ends_with(".mp4"),
            "second path should start with 'recording_' and end with '.mp4', got: {n2}"
        );
    }

    #[test]
    fn recording_path_filename_only_valid_chars() {
        let path = get_recording_path();
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        for ch in name.chars() {
            assert!(
                ch.is_alphanumeric() || ch == '_' || ch == '.',
                "filename contains unexpected character '{ch}' in: {name}"
            );
        }
    }

    #[test]
    fn validate_recording_start_rejects_zero_fps() {
        assert_eq!(
            validate_recording_start(0),
            Err("Recording FPS must be greater than 0".to_string())
        );
    }

    #[cfg(windows)]
    #[test]
    fn validate_recording_start_accepts_positive_fps_on_windows() {
        assert!(validate_recording_start(30).is_ok());
    }

    #[cfg(not(windows))]
    #[test]
    fn validate_recording_start_rejects_recording_on_non_windows() {
        assert_eq!(
            validate_recording_start(30),
            Err("Recording is only supported on Windows".to_string())
        );
    }

    #[test]
    fn recording_bounds_on_a_scaled_desktop_are_physical_pixels() {
        let selected = test_region(2500, 10, 100, 100);
        assert!(validate_capture_region(selected, 3840, 2160).is_ok());
        assert!(validate_capture_region(selected, 1920, 1080).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn recording_fallback_reports_lost_monitor_without_publishing_a_frame() {
        let mut screen = screenshots::Screen::all().unwrap().remove(0);
        screen.display_info.raw_handle = Default::default();
        let mut dst = [0xA5; 16];
        let error = capture_recording_frame(
            None,
            &screen,
            test_region(0, 0, 2, 2),
            &mut dst,
            (2, 2),
            &mut Vec::new(),
        )
        .unwrap_err();
        assert!(error.starts_with("Failed to capture area:"), "{error}");
        assert_eq!(dst, [0xA5; 16]);
    }

    #[cfg(windows)]
    #[test]
    fn recording_fallback_does_not_apply_the_display_scale_twice() {
        let mut screen = screenshots::Screen::all().unwrap().remove(0);
        screen.display_info.scale_factor = 2.0;
        let pixels = capture_recording_area(&screen, test_region(2, 4, 16, 8)).unwrap();
        assert_eq!(pixels.dimensions(), (16, 8));
    }

    #[test]
    fn recording_fallback_pads_and_flips_only_successful_captures() {
        let mut frame = [99; 2 * 3 * 4];
        let failed = || Err("monitor lost".to_owned());
        assert_eq!(
            capture_fallback_into(failed, &mut frame, 2, 3).unwrap_err(),
            "monitor lost"
        );
        assert_eq!(frame, [99; 24]);

        let image = screenshots::image::RgbaImage::from_raw(1, 2, vec![1, 2, 3, 255, 4, 5, 6, 255])
            .unwrap();
        capture_fallback_into(|| Ok(image), &mut frame, 2, 3).unwrap();
        assert_eq!(&frame[..8], &[0, 0, 0, 255, 0, 0, 0, 255]);
        assert_eq!(&frame[8..16], &[6, 5, 4, 255, 0, 0, 0, 255]);
        assert_eq!(&frame[16..], &[3, 2, 1, 255, 0, 0, 0, 255]);
    }

    #[test]
    fn validate_capture_region_accepts_exact_screen_bounds() {
        let region = test_region(0, 0, 1920, 1080);
        assert!(validate_capture_region(region, 1920, 1080).is_ok());
    }

    #[test]
    fn validate_capture_region_rejects_negative_origin() {
        let region = test_region(-1, 0, 100, 100);
        assert!(validate_capture_region(region, 1920, 1080).is_err());
    }

    #[test]
    fn validate_capture_region_rejects_region_outside_frame() {
        let region = test_region(1800, 900, 200, 200);
        assert!(validate_capture_region(region, 1920, 1080).is_err());
    }

    #[test]
    fn validate_capture_region_rejects_zero_width() {
        let region = test_region(10, 10, 0, 100);
        assert_eq!(
            validate_capture_region(region, 1920, 1080),
            Err("Recording region must have non-zero size".to_string())
        );
    }

    #[test]
    fn validate_capture_region_rejects_zero_height() {
        let region = test_region(10, 10, 100, 0);
        assert_eq!(
            validate_capture_region(region, 1920, 1080),
            Err("Recording region must have non-zero size".to_string())
        );
    }

    #[test]
    fn validate_capture_region_accepts_offset_region_touching_frame_edge() {
        let region = test_region(1820, 980, 100, 100);
        assert!(validate_capture_region(region, 1920, 1080).is_ok());
    }

    #[test]
    fn recording_session_start_rejects_zero_fps() {
        let result = RecordingSession::start(0, 0, test_region(0, 0, 100, 100), 0);

        assert!(matches!(
            result,
            Err(ref error) if error == "Recording FPS must be greater than 0"
        ));
    }

    #[test]
    fn recording_session_start_in_dir_rejects_zero_fps() {
        let result = RecordingSession::start_in_dir(
            0,
            0,
            test_region(0, 0, 100, 100),
            0,
            PathBuf::from("/tmp/custom-recordings"),
        );

        assert!(matches!(
            result,
            Err(ref error) if error == "Recording FPS must be greater than 0"
        ));
    }

    // -------------------------------------------------------------------------
    // rgba_to_bgra_bottom_up tests (original 3 kept + new tests)
    // -------------------------------------------------------------------------

    #[test]
    fn rgba_to_bgra_bottom_up_swaps_rb_and_flips() {
        // 1x2 image: top row = [R=255,G=0,B=0,A=255], bottom row = [R=0,G=0,B=255,A=255]
        let rgba = vec![
            255, 0, 0, 255, // top row: red
            0, 0, 255, 255, // bottom row: blue
        ];
        let out = rgba_to_bgra_bottom_up(&rgba, 1, 2);
        // Bottom-up: output row 0 = src row 1 (blue), output row 1 = src row 0 (red)
        // Blue pixel in BGRA = [B=255, G=0, R=0, A=255]
        assert_eq!(
            &out[0..4],
            &[255, 0, 0, 255],
            "bottom row (blue) should be first in output"
        );
        // Red pixel in BGRA = [B=0, G=0, R=255, A=255]
        assert_eq!(
            &out[4..8],
            &[0, 0, 255, 255],
            "top row (red) should be second in output"
        );
    }

    #[test]
    fn rgba_to_bgra_bottom_up_single_black_pixel() {
        let rgba = vec![0u8, 0, 0, 255];
        let out = rgba_to_bgra_bottom_up(&rgba, 1, 1);
        assert_eq!(out, vec![0, 0, 0, 255]);
    }

    #[test]
    fn rgba_to_bgra_bottom_up_output_length_matches_input() {
        let rgba = vec![1u8; 4 * 10 * 10];
        let out = rgba_to_bgra_bottom_up(&rgba, 10, 10);
        assert_eq!(out.len(), rgba.len());
    }

    #[test]
    fn rgba_to_bgra_bottom_up_single_white_pixel() {
        // White pixel: R=255, G=255, B=255, A=255 — R/B swap is symmetric for white
        let rgba = vec![255u8, 255, 255, 255];
        let out = rgba_to_bgra_bottom_up(&rgba, 1, 1);
        assert_eq!(out, vec![255, 255, 255, 255]);
    }

    #[test]
    fn rgba_to_bgra_bottom_up_green_pixel() {
        // Green pixel: R=0, G=255, B=0, A=255 — G channel stays at position 1
        // RGBA [0,255,0,255] → BGRA [B=0,G=255,R=0,A=255]
        let rgba = vec![0u8, 255, 0, 255];
        let out = rgba_to_bgra_bottom_up(&rgba, 1, 1);
        assert_eq!(
            out,
            vec![0, 255, 0, 255],
            "green pixel BGRA should be [0,255,0,255]"
        );
    }

    #[test]
    fn rgba_to_bgra_bottom_up_red_pixel_becomes_blue_channel() {
        // Pure red RGBA [255,0,0,255] → BGRA: out[0]=B=0, out[2]=R=255
        let rgba = vec![255u8, 0, 0, 255];
        let out = rgba_to_bgra_bottom_up(&rgba, 1, 1);
        assert_eq!(
            out[0], 0,
            "blue channel (index 0) should be 0 for pure red input"
        );
        assert_eq!(
            out[2], 255,
            "red channel (index 2) should be 255 for pure red input"
        );
    }

    #[test]
    fn rgba_to_bgra_bottom_up_alpha_preserved() {
        // Arbitrary alpha value — must survive conversion unchanged
        let rgba = vec![10u8, 20, 30, 128];
        let out = rgba_to_bgra_bottom_up(&rgba, 1, 1);
        assert_eq!(
            out[3], 128,
            "alpha channel must be unchanged after conversion"
        );
    }

    #[test]
    fn rgba_to_bgra_bottom_up_1x1_arbitrary_color() {
        // RGBA [100, 150, 200, 128] → BGRA [200, 150, 100, 128]
        let rgba = vec![100u8, 150, 200, 128];
        let out = rgba_to_bgra_bottom_up(&rgba, 1, 1);
        assert_eq!(
            out,
            vec![200, 150, 100, 128],
            "expected BGRA [200,150,100,128] for RGBA [100,150,200,128]"
        );
    }

    #[test]
    fn rgba_to_bgra_bottom_up_2x2_row_order_reversed() {
        // 2x2 image with two distinct rows
        // Row 0 (top):    [R=255, G=0,   B=0,   A=255] [R=255, G=0,   B=0,   A=255]  (red)
        // Row 1 (bottom): [R=0,   G=0,   B=255, A=255] [R=0,   G=0,   B=255, A=255]  (blue)
        let rgba = vec![
            255, 0, 0, 255, 255, 0, 0, 255, // row 0: red, red
            0, 0, 255, 255, 0, 0, 255, 255, // row 1: blue, blue
        ];
        let out = rgba_to_bgra_bottom_up(&rgba, 2, 2);
        // Bottom-up output: row 0 of output = row 1 of input (blue → BGRA [255,0,0,255])
        assert_eq!(
            &out[0..4],
            &[255, 0, 0, 255],
            "output row 0 pixel 0 should be blue→BGRA"
        );
        assert_eq!(
            &out[4..8],
            &[255, 0, 0, 255],
            "output row 0 pixel 1 should be blue→BGRA"
        );
        // Row 1 of output = row 0 of input (red → BGRA [0,0,255,255])
        assert_eq!(
            &out[8..12],
            &[0, 0, 255, 255],
            "output row 1 pixel 0 should be red→BGRA"
        );
        assert_eq!(
            &out[12..16],
            &[0, 0, 255, 255],
            "output row 1 pixel 1 should be red→BGRA"
        );
    }

    #[test]
    fn rgba_to_bgra_bottom_up_1x1_is_identity_for_bgra_symmetric() {
        // Black pixel [0,0,0,255]: after R/B swap it remains the same (both are 0)
        let rgba = vec![0u8, 0, 0, 255];
        let out = rgba_to_bgra_bottom_up(&rgba, 1, 1);
        assert_eq!(out, vec![0, 0, 0, 255]);
    }

    #[test]
    fn rgba_to_bgra_bottom_up_output_is_all_zero_for_zero_input() {
        // All-zero input (transparent black) must produce all-zero output
        let rgba = vec![0u8; 4 * 5 * 5];
        let out = rgba_to_bgra_bottom_up(&rgba, 5, 5);
        assert!(
            out.iter().all(|&b| b == 0),
            "all-zero input should produce all-zero output"
        );
    }

    #[test]
    fn rgba_to_bgra_bottom_up_large_image_correct_length() {
        // 1920x1080 input — output must be exactly 1920*1080*4 bytes
        let width: u32 = 1920;
        let height: u32 = 1080;
        let rgba = vec![0u8; (width * height * 4) as usize];
        let out = rgba_to_bgra_bottom_up(&rgba, width, height);
        assert_eq!(
            out.len(),
            (width * height * 4) as usize,
            "output length must equal width*height*4 for 1920x1080"
        );
    }

    #[test]
    fn rgba_to_bgra_bottom_up_3_row_image_middle_row_is_in_middle_output() {
        // 1x3 image: rows 0,1,2 — after bottom-up flip: output row 0 = src row 2, output row 2 = src row 0
        // Middle row (src row 1) must appear as output row 1 (middle stays middle in odd-height image)
        let red = [255u8, 0, 0, 255]; // row 0
        let green = [0u8, 255, 0, 255]; // row 1 (middle)
        let blue = [0u8, 0, 255, 255]; // row 2
        let rgba: Vec<u8> = [red, green, blue].concat();
        let out = rgba_to_bgra_bottom_up(&rgba, 1, 3);

        // output row 0 = src row 2 (blue) → BGRA [255, 0, 0, 255]
        assert_eq!(
            &out[0..4],
            &[255, 0, 0, 255],
            "output row 0 should be blue (src row 2)"
        );
        // output row 1 = src row 1 (green) → BGRA [0, 255, 0, 255]
        assert_eq!(
            &out[4..8],
            &[0, 255, 0, 255],
            "output row 1 should be green (src row 1, middle)"
        );
        // output row 2 = src row 0 (red) → BGRA [0, 0, 255, 255]
        assert_eq!(
            &out[8..12],
            &[0, 0, 255, 255],
            "output row 2 should be red (src row 0)"
        );
    }

    // -------------------------------------------------------------------------
    // pack_u32_pair tests
    // -------------------------------------------------------------------------

    #[test]
    fn pack_u32_pair_30fps_encodes_correctly() {
        // pack_u32_pair(30, 1) should encode 30 fps as ((30 << 32) | 1)
        let result = pack_u32_pair(30, 1);
        let expected: u64 = ((30u64) << 32) | 1u64;
        assert_eq!(
            result, expected,
            "pack_u32_pair(30, 1) should equal 0x{:016X}",
            expected
        );
    }

    #[test]
    fn pack_u32_pair_zero_both() {
        assert_eq!(pack_u32_pair(0, 0), 0u64);
    }

    #[test]
    fn pack_u32_pair_max_hi() {
        let result = pack_u32_pair(u32::MAX, 0);
        let expected: u64 = (u32::MAX as u64) << 32;
        assert_eq!(result, expected);
    }

    #[test]
    fn pack_u32_pair_max_lo() {
        let result = pack_u32_pair(0, u32::MAX);
        let expected: u64 = u32::MAX as u64;
        assert_eq!(result, expected);
    }

    #[test]
    fn pack_u32_pair_hi_and_lo_independent() {
        // hi=1, lo=1: only bit 32 and bit 0 set
        let result = pack_u32_pair(1, 1);
        assert_eq!(result, (1u64 << 32) | 1u64);
    }

    // -------------------------------------------------------------------------
    // RecordingSession::output_path tests
    // (RecordingSession::start requires real hardware; test pure path logic only)
    // -------------------------------------------------------------------------

    #[test]
    fn recording_session_output_path_accessor_returns_internal_path() {
        let (stop_tx, _stop_rx) = mpsc::sync_channel(1);
        let expected = PathBuf::from("recordings/test_output.mp4");
        let session = RecordingSession {
            stop_tx,
            join: None,
            output_path: expected.clone(),
        };

        assert_eq!(session.output_path(), &expected);
    }

    #[test]
    fn recording_session_output_path_accessor_returns_mp4() {
        // We cannot call RecordingSession::start in unit tests (needs WMF/screen),
        // but we can verify that the path produced by get_recording_path()
        // — which is exactly what start() uses for output_path — has .mp4 extension.
        // This exercises the same code path as output_path() would return.
        let path = get_recording_path();
        assert_eq!(
            path.extension().and_then(|e| e.to_str()),
            Some("mp4"),
            "output_path() value must have .mp4 extension"
        );
    }

    #[test]
    fn recording_session_output_path_is_under_recording_dir() {
        // Mirrors what output_path() returns: it is set to get_recording_path() in start()
        let path = get_recording_path();
        let parent = path.parent().expect("output path must have a parent");
        assert_eq!(
            parent,
            get_recording_dir(),
            "output_path() must be a child of get_recording_dir()"
        );
    }

    #[test]
    fn recording_session_stop_without_join_returns_stored_output_path() {
        let (stop_tx, _stop_rx) = mpsc::sync_channel(1);
        let expected = PathBuf::from("recordings/fallback.mp4");
        let session = RecordingSession {
            stop_tx,
            join: None,
            output_path: expected.clone(),
        };

        assert_eq!(session.stop(), Ok(expected));
    }

    #[test]
    fn recording_session_stop_returns_path_from_recording_thread() {
        let (stop_tx, _stop_rx) = mpsc::sync_channel(1);
        let expected = PathBuf::from("recordings/thread_result.mp4");
        let join = thread::spawn({
            let expected = expected.clone();
            move || Ok(expected)
        });
        let session = RecordingSession {
            stop_tx,
            join: Some(join),
            output_path: PathBuf::from("recordings/original.mp4"),
        };

        assert_eq!(session.stop(), Ok(expected));
    }

    #[test]
    fn recording_session_stop_propagates_recording_thread_error() {
        let (stop_tx, _stop_rx) = mpsc::sync_channel(1);
        let join = thread::spawn(|| Err("encoder failed".to_string()));
        let session = RecordingSession {
            stop_tx,
            join: Some(join),
            output_path: PathBuf::from("recordings/original.mp4"),
        };

        assert_eq!(session.stop(), Err("encoder failed".to_string()));
    }

    #[test]
    fn recording_session_stop_reports_panicked_recording_thread() {
        let (stop_tx, _stop_rx) = mpsc::sync_channel(1);
        let join = thread::spawn(|| -> Result<PathBuf, String> {
            panic!("simulated recorder panic");
        });
        let session = RecordingSession {
            stop_tx,
            join: Some(join),
            output_path: PathBuf::from("recordings/original.mp4"),
        };

        assert_eq!(session.stop(), Err("Recording thread panicked".to_string()));
    }

    #[test]
    fn rgba_to_bgra_bottom_up_preserves_all_alpha_values() {
        // 2x1 image with different alpha values
        let rgba = vec![100, 150, 200, 0, 10, 20, 30, 128];
        let out = rgba_to_bgra_bottom_up(&rgba, 2, 1);
        assert_eq!(out[3], 0, "first pixel alpha should be 0");
        assert_eq!(out[7], 128, "second pixel alpha should be 128");
    }

    #[test]
    fn rgba_to_bgra_bottom_up_single_row_not_flipped() {
        // 3x1 image: only one row, so bottom-up flip is identity
        let rgba = vec![
            255, 0, 0, 255, // red
            0, 255, 0, 255, // green
            0, 0, 255, 255, // blue
        ];
        let out = rgba_to_bgra_bottom_up(&rgba, 3, 1);
        assert_eq!(out.len(), 12);
        // Red RGBA→BGRA: [0, 0, 255, 255]
        assert_eq!(&out[0..4], &[0, 0, 255, 255]);
        // Green stays same in BGRA
        assert_eq!(&out[4..8], &[0, 255, 0, 255]);
        // Blue RGBA→BGRA: [255, 0, 0, 255]
        assert_eq!(&out[8..12], &[255, 0, 0, 255]);
    }

    #[test]
    fn rgba_to_bgra_bottom_up_double_conversion_restores_original_row_order() {
        // Applying bottom-up flip twice should restore original row order
        // (R/B swap applied twice also restores channels)
        let rgba = vec![10, 20, 30, 255, 40, 50, 60, 128];
        let first = rgba_to_bgra_bottom_up(&rgba, 1, 2);
        let second = rgba_to_bgra_bottom_up(&first, 1, 2);
        assert_eq!(second, rgba);
    }

    #[test]
    fn pack_u32_pair_frame_size_1920x1080() {
        let result = pack_u32_pair(1920, 1080);
        let expected = ((1920u64) << 32) | 1080u64;
        assert_eq!(result, expected);
    }

    #[test]
    fn pack_u32_pair_is_reversible() {
        let packed = pack_u32_pair(1234, 5678);
        let hi = (packed >> 32) as u32;
        let lo = packed as u32;
        assert_eq!(hi, 1234);
        assert_eq!(lo, 5678);
    }

    // -------------------------------------------------------------------------
    // frame_duration_hns tests (TC-FPS-001 through TC-FPS-004)
    // -------------------------------------------------------------------------

    #[test]
    fn frame_duration_hns_30fps() {
        // 10_000_000 / 30 = 333333
        assert_eq!(frame_duration_hns(30), 333333);
    }

    #[test]
    fn frame_duration_hns_60fps() {
        // 10_000_000 / 60 = 166666
        assert_eq!(frame_duration_hns(60), 166666);
    }

    #[test]
    fn frame_duration_hns_1fps() {
        // 10_000_000 / 1 = 10_000_000 (one full second)
        assert_eq!(frame_duration_hns(1), 10_000_000);
    }

    #[test]
    fn frame_duration_hns_0fps_returns_zero() {
        // Edge case: 0 fps should not panic, returns 0
        assert_eq!(frame_duration_hns(0), 0);
    }

    #[test]
    fn frame_duration_hns_24fps() {
        // 10_000_000 / 24 = 416666
        assert_eq!(frame_duration_hns(24), 416666);
    }

    #[test]
    fn frame_duration_hns_is_positive_for_any_nonzero_fps() {
        for fps in [1, 2, 10, 15, 24, 25, 30, 50, 60, 120, 144, 240] {
            assert!(
                frame_duration_hns(fps) > 0,
                "frame_duration_hns({fps}) should be positive"
            );
        }
    }

    #[test]
    fn frame_duration_hns_decreases_with_higher_fps() {
        let d30 = frame_duration_hns(30);
        let d60 = frame_duration_hns(60);
        assert!(
            d30 > d60,
            "30fps duration ({d30}) should be greater than 60fps duration ({d60})"
        );
    }

    // -------------------------------------------------------------------------
    // round_to_even tests (TC-H264-001 through TC-H264-003)
    // -------------------------------------------------------------------------

    #[test]
    fn round_to_even_even_stays_even() {
        assert_eq!(round_to_even(1920), 1920);
        assert_eq!(round_to_even(1080), 1080);
        assert_eq!(round_to_even(100), 100);
    }

    #[test]
    fn round_to_even_odd_rounds_up() {
        assert_eq!(round_to_even(1921), 1922);
        assert_eq!(round_to_even(1079), 1080);
        assert_eq!(round_to_even(101), 102);
    }

    #[test]
    fn round_to_even_zero_stays_zero() {
        assert_eq!(round_to_even(0), 0);
    }

    #[test]
    fn round_to_even_one_becomes_two() {
        assert_eq!(round_to_even(1), 2);
    }

    #[test]
    fn round_to_even_two_stays_two() {
        assert_eq!(round_to_even(2), 2);
    }

    #[test]
    fn round_to_even_result_is_always_even() {
        for v in 0..200 {
            let result = round_to_even(v);
            assert_eq!(
                result % 2,
                0,
                "round_to_even({v}) = {result}, which is not even"
            );
        }
    }

    #[test]
    fn round_to_even_result_is_gte_input() {
        for v in 0..200 {
            assert!(round_to_even(v) >= v, "round_to_even({v}) should be >= {v}");
        }
    }

    #[test]
    fn round_to_even_result_differs_by_at_most_one() {
        for v in 0..200 {
            let diff = round_to_even(v) - v;
            assert!(
                diff <= 1,
                "round_to_even({v}) differs from input by {diff}, expected at most 1"
            );
        }
    }

    // -------------------------------------------------------------------------
    // Recording path naming convention tests (TC-RECERR-006 area)
    // -------------------------------------------------------------------------

    #[test]
    fn recording_path_filename_matches_pattern() {
        let path = get_recording_path();
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        // Pattern: recording_YYYYMMDD_HHMMSS.mp4
        let re_like = name.starts_with("recording_") && name.ends_with(".mp4");
        assert!(
            re_like,
            "filename should match recording_*.mp4, got: {name}"
        );
        // Strip prefix and suffix, check remaining is digits and underscore
        let inner = &name["recording_".len()..name.len() - ".mp4".len()];
        assert!(
            inner.chars().all(|c| c.is_ascii_digit() || c == '_'),
            "timestamp portion should be digits and underscores, got: {inner}"
        );
    }

    #[test]
    fn recording_path_timestamp_has_expected_length() {
        let path = get_recording_path();
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        // "recording_YYYYMMDD_HHMMSS_NNNNNNNNN.mp4" → inner is 25 chars
        let inner = &name["recording_".len()..name.len() - ".mp4".len()];
        assert_eq!(
            inner.len(),
            25,
            "timestamp should be 25 chars (YYYYMMDD_HHMMSS_NNNNNNNNN), got {} chars: {inner}",
            inner.len()
        );
    }

    // --- validate_recording_start edge cases ---

    #[test]
    fn validate_recording_start_rejects_zero_fps_error_message() {
        let err = validate_recording_start(0).unwrap_err();
        assert!(err.contains("FPS"), "error should mention FPS: {err}");
        assert!(
            err.contains("greater than 0"),
            "error should say > 0: {err}"
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn validate_recording_start_rejects_1_fps_on_non_windows() {
        assert!(validate_recording_start(1).is_err());
    }

    #[cfg(not(windows))]
    #[test]
    fn validate_recording_start_rejects_high_fps_on_non_windows() {
        assert!(validate_recording_start(120).is_err());
    }

    // --- frame_duration_hns additional tests ---

    #[test]
    fn frame_duration_hns_120fps() {
        assert_eq!(frame_duration_hns(120), 10_000_000 / 120);
    }

    #[test]
    fn frame_duration_hns_1_is_one_second() {
        assert_eq!(frame_duration_hns(1), 10_000_000);
    }

    #[test]
    fn frame_duration_hns_max_fps_no_panic() {
        // Should not panic even for very high fps
        let _ = frame_duration_hns(u32::MAX);
    }

    #[test]
    fn frame_duration_hns_10fps() {
        assert_eq!(frame_duration_hns(10), 1_000_000);
    }

    // --- round_to_even additional tests ---

    #[test]
    fn round_to_even_large_odd() {
        assert_eq!(round_to_even(99999), 100000);
    }

    #[test]
    fn round_to_even_large_even() {
        assert_eq!(round_to_even(100000), 100000);
    }

    #[test]
    fn round_to_even_3_becomes_4() {
        assert_eq!(round_to_even(3), 4);
    }

    // --- rgba_to_bgra_bottom_up additional tests ---

    #[test]
    fn rgba_to_bgra_bottom_up_wide_single_row() {
        // 4x1 image: single row, no flip needed
        let rgba = vec![
            255, 0, 0, 255, // red
            0, 255, 0, 255, // green
            0, 0, 255, 255, // blue
            128, 128, 128, 255, // gray
        ];
        let out = rgba_to_bgra_bottom_up(&rgba, 4, 1);
        // Red → BGRA: [0, 0, 255, 255]
        assert_eq!(&out[0..4], &[0, 0, 255, 255]);
        // Green stays
        assert_eq!(&out[4..8], &[0, 255, 0, 255]);
        // Blue → BGRA: [255, 0, 0, 255]
        assert_eq!(&out[8..12], &[255, 0, 0, 255]);
        // Gray → symmetric
        assert_eq!(&out[12..16], &[128, 128, 128, 255]);
    }

    // --- RecordingSession::start with region edge cases ---

    #[test]
    fn recording_session_start_zero_fps_with_large_region() {
        let result = RecordingSession::start(0, 0, test_region(0, 0, 1920, 1080), 0);
        assert!(result.is_err());
    }

    #[cfg(not(windows))]
    #[test]
    fn recording_session_start_nonzero_fps_fails_on_non_windows() {
        let result = RecordingSession::start(0, 0, test_region(0, 0, 100, 100), 30);
        assert_eq!(
            result.err().as_deref(),
            Some("Recording is only supported on Windows")
        );
    }

    // -------------------------------------------------------------------------
    // Additional pack_u32_pair mutation-killing tests
    // -------------------------------------------------------------------------

    #[test]
    fn pack_u32_pair_hi_only_uses_upper_bits() {
        // If << were replaced with >>, hi=1 would give 0 instead of 1<<32
        let result = pack_u32_pair(1, 0);
        assert_eq!(result, 1u64 << 32);
        assert!(result > u32::MAX as u64, "hi must be in upper 32 bits");
    }

    #[test]
    fn pack_u32_pair_lo_only_uses_lower_bits() {
        // Ensure lo doesn't bleed into upper bits
        let result = pack_u32_pair(0, 42);
        assert_eq!(result, 42u64);
    }

    #[test]
    fn pack_u32_pair_or_not_and() {
        // If | were replaced with &, pack(1, 2) would be 0 instead of (1<<32)|2
        let result = pack_u32_pair(1, 2);
        assert_ne!(result, 0, "| must not be replaced with &");
        assert_eq!(result, (1u64 << 32) | 2u64);
    }

    #[test]
    fn pack_u32_pair_or_not_xor() {
        // For non-overlapping bits, ^ gives same result as |, but test with overlapping
        // hi=0, lo=0 -> result should be 0 (both & and ^ give 0 too, so test non-zero)
        let result = pack_u32_pair(0xFF, 0xFF);
        assert_eq!(result, (0xFFu64 << 32) | 0xFFu64);
    }

    #[test]
    fn pack_u32_pair_both_max() {
        let result = pack_u32_pair(u32::MAX, u32::MAX);
        assert_eq!(result, u64::MAX);
    }

    #[test]
    fn pack_u32_pair_extracts_hi_correctly() {
        let packed = pack_u32_pair(0xDEAD, 0xBEEF);
        assert_eq!((packed >> 32) as u32, 0xDEAD);
    }

    #[test]
    fn pack_u32_pair_extracts_lo_correctly() {
        let packed = pack_u32_pair(0xDEAD, 0xBEEF);
        assert_eq!(packed as u32, 0xBEEF);
    }

    // -------------------------------------------------------------------------
    // record_loop non-windows tests
    // -------------------------------------------------------------------------

    #[cfg(not(windows))]
    #[test]
    fn record_loop_returns_error_on_non_windows() {
        let (_, rx) = mpsc::sync_channel(1);
        let result = record_loop(
            PathBuf::from("/tmp/test.mp4"),
            0,
            0,
            test_region(0, 0, 100, 100),
            30,
            rx,
        );
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("only supported on Windows"));
    }

    #[cfg(not(windows))]
    #[test]
    fn record_loop_error_message_is_not_empty() {
        let (_, rx) = mpsc::sync_channel(1);
        let result = record_loop(
            PathBuf::from("/tmp/test.mp4"),
            0,
            0,
            test_region(0, 0, 640, 480),
            60,
            rx,
        );
        assert!(!result.unwrap_err().is_empty());
    }

    #[test]
    fn recording_worker_receives_the_output_path_and_stops_on_request() {
        let directory = PathBuf::from("custom recordings");
        let selection = test_region(30, 40, 100, 50);
        let session = RecordingSession::start_with(
            (-1280, 10),
            selection,
            25,
            &directory,
            |fps| {
                assert_eq!(fps, 25);
                Ok(())
            },
            move |path, x, y, region, fps, stop| {
                assert_eq!((x, y, region, fps), (-1280, 10, selection, 25));
                stop.recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap();
                Ok(path)
            },
        )
        .unwrap();
        let path = session.output_path().clone();
        assert_eq!(path.parent(), Some(directory.as_path()));
        assert_eq!(path.extension().unwrap(), "mp4");
        assert!(!session.is_finished());
        assert_eq!(session.stop(), Ok(path));
    }

    #[test]
    fn recording_worker_can_finish_before_stop_is_requested() {
        let session = RecordingSession::start_with(
            (0, 0),
            test_region(0, 0, 100, 100),
            30,
            Path::new("recordings"),
            |_| Ok(()),
            |_, _, _, _, _, _| Err("encoder unavailable".into()),
        )
        .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !session.is_finished() {
            assert!(std::time::Instant::now() < deadline);
            thread::yield_now();
        }
        assert_eq!(session.stop(), Err("encoder unavailable".into()));
    }

    // --- frame_duration_hns high fps tests ---

    #[test]
    fn frame_duration_hns_240fps() {
        assert_eq!(frame_duration_hns(240), 10_000_000 / 240);
    }

    #[test]
    fn frame_duration_hns_144fps() {
        assert_eq!(frame_duration_hns(144), 10_000_000 / 144);
    }

    #[test]
    fn frame_duration_hns_25fps_pal() {
        assert_eq!(frame_duration_hns(25), 400_000);
    }

    #[test]
    fn frame_duration_hns_15fps() {
        assert_eq!(frame_duration_hns(15), 10_000_000 / 15);
    }

    #[test]
    fn frame_duration_hns_2fps() {
        assert_eq!(frame_duration_hns(2), 5_000_000);
    }

    // --- round_to_even edge cases ---

    #[test]
    fn round_to_even_u32_max_minus_1_stays() {
        // u32::MAX - 1 = 4294967294, which is even
        assert_eq!(round_to_even(u32::MAX - 1), u32::MAX - 1);
    }

    #[test]
    fn round_to_even_4_stays_4() {
        assert_eq!(round_to_even(4), 4);
    }

    #[test]
    fn round_to_even_5_becomes_6() {
        assert_eq!(round_to_even(5), 6);
    }

    #[test]
    fn round_to_even_common_resolutions() {
        assert_eq!(round_to_even(1920), 1920);
        assert_eq!(round_to_even(1080), 1080);
        assert_eq!(round_to_even(2560), 2560);
        assert_eq!(round_to_even(1440), 1440);
        assert_eq!(round_to_even(3840), 3840);
        assert_eq!(round_to_even(2160), 2160);
    }

    // --- rgba_to_bgra_bottom_up asymmetric dimensions ---

    #[test]
    fn rgba_to_bgra_bottom_up_1x3_tall_image_flips_rows() {
        let rgba = vec![
            10, 20, 30, 255, // row 0
            40, 50, 60, 255, // row 1
            70, 80, 90, 255, // row 2
        ];
        let out = rgba_to_bgra_bottom_up(&rgba, 1, 3);
        // Output row 0 = src row 2: RGBA[70,80,90,255] → BGRA[90,80,70,255]
        assert_eq!(&out[0..4], &[90, 80, 70, 255]);
        // Output row 2 = src row 0: RGBA[10,20,30,255] → BGRA[30,20,10,255]
        assert_eq!(&out[8..12], &[30, 20, 10, 255]);
    }

    #[test]
    fn rgba_to_bgra_bottom_up_asymmetric_5x2() {
        // 5 pixels wide, 2 rows tall
        let mut rgba = vec![0u8; 5 * 2 * 4];
        // Row 0: all red (255, 0, 0, 255)
        for x in 0..5 {
            rgba[x * 4] = 255;
            rgba[x * 4 + 3] = 255;
        }
        // Row 1: all blue (0, 0, 255, 255)
        for x in 0..5 {
            let offset = 5 * 4 + x * 4;
            rgba[offset + 2] = 255;
            rgba[offset + 3] = 255;
        }
        let out = rgba_to_bgra_bottom_up(&rgba, 5, 2);
        // Output row 0 = src row 1 (blue). Blue RGBA→BGRA: [255, 0, 0, 255]
        assert_eq!(&out[0..4], &[255, 0, 0, 255]);
        // Output row 1 = src row 0 (red). Red RGBA→BGRA: [0, 0, 255, 255]
        assert_eq!(&out[5 * 4..5 * 4 + 4], &[0, 0, 255, 255]);
    }

    // --- validate_recording_start boundary ---

    #[cfg(windows)]
    #[test]
    fn validate_recording_start_accepts_1_fps_on_windows() {
        assert!(validate_recording_start(1).is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn validate_recording_start_accepts_240_fps_on_windows() {
        assert!(validate_recording_start(240).is_ok());
    }

    // --- recording path consistency ---

    #[test]
    fn get_recording_path_parent_equals_get_recording_dir() {
        let path = get_recording_path();
        let parent = path.parent().unwrap();
        assert_eq!(parent, get_recording_dir().as_path());
    }

    #[test]
    fn get_recording_path_filename_timestamp_is_25_chars() {
        let path = get_recording_path();
        let name = path.file_stem().and_then(|n| n.to_str()).unwrap_or("");
        // "recording_YYYYMMDD_HHMMSS_NNNNNNNNN" → stem after "recording_" is 25 chars
        let ts = &name["recording_".len()..];
        assert_eq!(ts.len(), 25);
        assert!(ts.chars().all(|c| c.is_ascii_digit() || c == '_'));
    }

    // =========================================================================
    // pack_u32_pair — additional coverage
    // =========================================================================

    #[test]
    fn pack_u32_pair_both_zero() {
        assert_eq!(pack_u32_pair(0, 0), 0u64);
    }

    #[test]
    fn pack_u32_pair_hi_only() {
        assert_eq!(pack_u32_pair(1, 0), 1u64 << 32);
    }

    #[test]
    fn pack_u32_pair_lo_only() {
        assert_eq!(pack_u32_pair(0, 42), 42u64);
    }

    #[test]
    fn pack_u32_pair_max_hi_zero_lo() {
        assert_eq!(pack_u32_pair(u32::MAX, 0), (u32::MAX as u64) << 32);
    }

    #[test]
    fn pack_u32_pair_4k_frame_size() {
        let packed = pack_u32_pair(3840, 2160);
        assert_eq!((packed >> 32) as u32, 3840);
        assert_eq!(packed as u32, 2160);
    }

    #[test]
    fn pack_u32_pair_roundtrip_arbitrary() {
        let packed = pack_u32_pair(12345, 67890);
        assert_eq!((packed >> 32) as u32, 12345);
        assert_eq!(packed as u32, 67890);
    }

    // =========================================================================
    // frame_duration_hns — additional coverage
    // =========================================================================

    #[test]
    fn frame_duration_hns_1_fps() {
        assert_eq!(frame_duration_hns(1), 10_000_000);
    }

    #[test]
    fn frame_duration_hns_10_fps() {
        assert_eq!(frame_duration_hns(10), 1_000_000);
    }

    #[test]
    fn frame_duration_hns_24_fps() {
        // 10_000_000 / 24 = 416666
        assert_eq!(frame_duration_hns(24), 416666);
    }

    #[test]
    fn frame_duration_hns_25_fps() {
        assert_eq!(frame_duration_hns(25), 400000);
    }

    #[test]
    fn frame_duration_hns_120_fps() {
        // 10_000_000 / 120 = 83333
        assert_eq!(frame_duration_hns(120), 83333);
    }

    // =========================================================================
    // round_to_even — additional coverage
    // =========================================================================

    #[test]
    fn round_to_even_2_stays_2() {
        assert_eq!(round_to_even(2), 2);
    }

    #[test]
    fn round_to_even_1080_is_unchanged() {
        assert_eq!(round_to_even(1080), 1080);
    }

    #[test]
    fn round_to_even_1079_rounds_up_to_1080() {
        assert_eq!(round_to_even(1079), 1080);
    }

    #[test]
    #[should_panic(expected = "overflow")]
    fn round_to_even_u32_max_panics_in_debug() {
        round_to_even(u32::MAX);
    }

    #[test]
    fn round_to_even_u32_max_minus_1_unchanged() {
        assert_eq!(round_to_even(u32::MAX - 1), u32::MAX - 1);
    }

    // =========================================================================
    // rgba_to_bgra_bottom_up — additional coverage
    // =========================================================================

    #[test]
    fn rgba_to_bgra_bottom_up_2x2_correct_flip_and_swap() {
        // 2x2 image:
        // Row 0: (255, 0, 0, 255), (0, 255, 0, 255)
        // Row 1: (0, 0, 255, 255), (128, 128, 128, 255)
        let rgba = vec![
            255, 0, 0, 255, 0, 255, 0, 255, // row 0
            0, 0, 255, 255, 128, 128, 128, 255, // row 1
        ];
        let result = rgba_to_bgra_bottom_up(&rgba, 2, 2);
        // After bottom-up flip: row 1 becomes row 0, row 0 becomes row 1
        // After RGBA→BGRA swap (R↔B):
        // New row 0 (was row 1): (255, 0, 0, 255), (128, 128, 128, 255)
        // New row 1 (was row 0): (0, 0, 255, 255), (0, 255, 0, 255)
        assert_eq!(result[0], 255); // B channel of pixel (0,0,255) = 255
        assert_eq!(result[1], 0); // G
        assert_eq!(result[2], 0); // R→B swap: was R=0
        assert_eq!(result[3], 255); // A

        // Second pixel of new row 0: (128,128,128,255) → BGRA swap: still (128,128,128,255)
        assert_eq!(result[4], 128);
        assert_eq!(result[5], 128);
        assert_eq!(result[6], 128);
        assert_eq!(result[7], 255);
    }

    #[test]
    fn rgba_to_bgra_bottom_up_preserves_alpha() {
        let rgba = vec![100, 150, 200, 50]; // 1x1 with alpha=50
        let result = rgba_to_bgra_bottom_up(&rgba, 1, 1);
        assert_eq!(result[3], 50); // alpha preserved
    }

    #[test]
    fn rgba_to_bgra_bottom_up_3x1_no_flip_only_swap() {
        // Single row: no vertical flip needed
        let rgba = vec![10, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255];
        let result = rgba_to_bgra_bottom_up(&rgba, 3, 1);
        // Pixel 0: R=10, G=20, B=30 → BGRA: B=30, G=20, R=10
        assert_eq!(result[0], 30);
        assert_eq!(result[1], 20);
        assert_eq!(result[2], 10);
    }

    // =========================================================================
    // validate_capture_region — additional coverage
    // =========================================================================

    #[test]
    fn validate_capture_region_region_at_origin_full_frame() {
        let region = test_region(0, 0, 1920, 1080);
        assert!(validate_capture_region(region, 1920, 1080).is_ok());
    }

    #[test]
    fn validate_capture_region_one_pixel_past_right() {
        let region = test_region(0, 0, 1921, 1080);
        assert!(validate_capture_region(region, 1920, 1080).is_err());
    }

    #[test]
    fn validate_capture_region_one_pixel_past_bottom() {
        let region = test_region(0, 0, 1920, 1081);
        assert!(validate_capture_region(region, 1920, 1080).is_err());
    }

    #[test]
    fn validate_capture_region_offset_exactly_touching_edge() {
        let region = test_region(100, 200, 1820, 880);
        assert!(validate_capture_region(region, 1920, 1080).is_ok());
    }

    #[test]
    fn validate_capture_region_offset_one_past_edge() {
        let region = test_region(100, 200, 1821, 880);
        assert!(validate_capture_region(region, 1920, 1080).is_err());
    }

    #[test]
    fn validate_capture_region_1x1_at_last_pixel() {
        let region = test_region(1919, 1079, 1, 1);
        assert!(validate_capture_region(region, 1920, 1080).is_ok());
    }

    #[test]
    fn validate_capture_region_negative_x_rejected() {
        let region = test_region(-1, 0, 100, 100);
        assert!(validate_capture_region(region, 1920, 1080).is_err());
    }

    #[test]
    fn validate_capture_region_negative_y_rejected() {
        let region = test_region(0, -1, 100, 100);
        assert!(validate_capture_region(region, 1920, 1080).is_err());
    }

    #[test]
    fn validate_capture_region_zero_width_rejected() {
        let region = test_region(0, 0, 0, 100);
        assert!(validate_capture_region(region, 1920, 1080).is_err());
    }

    #[test]
    fn validate_capture_region_zero_height_rejected() {
        let region = test_region(0, 0, 100, 0);
        assert!(validate_capture_region(region, 1920, 1080).is_err());
    }

    // =========================================================================
    // get_recording_path_in_dir — additional coverage
    // =========================================================================

    #[test]
    fn get_recording_path_in_dir_respects_custom_dir() {
        let dir = PathBuf::from("/my/custom/dir");
        let path = get_recording_path_in_dir(&dir);
        assert_eq!(path.parent().unwrap(), dir.as_path());
    }

    #[test]
    fn get_recording_path_in_dir_always_mp4() {
        let dir = PathBuf::from("/tmp");
        let path = get_recording_path_in_dir(&dir);
        assert_eq!(path.extension().and_then(|e| e.to_str()), Some("mp4"));
    }

    #[test]
    fn get_recording_path_in_dir_stem_has_recording_prefix() {
        let dir = PathBuf::from("/tmp");
        let path = get_recording_path_in_dir(&dir);
        let stem = path.file_stem().and_then(|n| n.to_str()).unwrap();
        assert!(stem.starts_with("recording_"));
    }

    #[test]
    fn get_recording_path_in_dir_uses_subsecond_timestamp_precision() {
        let dir = PathBuf::from("/tmp");
        let path = get_recording_path_in_dir(&dir);
        let stem = path.file_stem().and_then(|n| n.to_str()).unwrap();
        let ts = &stem["recording_".len()..];
        assert_eq!(ts.len(), 25);
    }

    // =========================================================================
    // validate_recording_start — additional coverage
    // =========================================================================

    #[test]
    fn validate_recording_start_zero_fps_error_message() {
        let err = validate_recording_start(0).unwrap_err();
        assert!(err.contains("greater than 0"));
    }

    // --- validate_capture_region additional edge cases ---

    #[test]
    fn validate_capture_region_1x1_at_origin() {
        let region = test_region(0, 0, 1, 1);
        assert!(validate_capture_region(region, 1920, 1080).is_ok());
    }

    #[test]
    fn validate_capture_region_both_zero_dimensions() {
        let region = test_region(0, 0, 0, 0);
        assert!(validate_capture_region(region, 1920, 1080).is_err());
    }

    #[test]
    fn validate_capture_region_negative_x_and_y() {
        let region = test_region(-10, -20, 100, 100);
        assert!(validate_capture_region(region, 1920, 1080).is_err());
    }

    #[test]
    fn validate_capture_region_exact_frame_size() {
        let region = test_region(0, 0, 1920, 1080);
        assert!(validate_capture_region(region, 1920, 1080).is_ok());
    }

    #[test]
    fn validate_capture_region_one_pixel_wider_than_frame() {
        let region = test_region(0, 0, 1921, 1080);
        assert!(validate_capture_region(region, 1920, 1080).is_err());
    }

    #[test]
    fn validate_capture_region_one_pixel_taller_than_frame() {
        let region = test_region(0, 0, 1920, 1081);
        assert!(validate_capture_region(region, 1920, 1080).is_err());
    }

    #[test]
    fn validate_capture_region_error_message_for_negative_coords() {
        let region = test_region(-1, 0, 100, 100);
        let err = validate_capture_region(region, 1920, 1080).unwrap_err();
        assert!(err.contains("must stay within"), "error: {err}");
    }

    #[test]
    fn validate_capture_region_error_message_for_zero_size() {
        let region = test_region(0, 0, 0, 100);
        let err = validate_capture_region(region, 1920, 1080).unwrap_err();
        assert!(err.contains("non-zero"), "error: {err}");
    }

    // --- frame_duration_hns edge cases ---

    #[test]
    fn frame_duration_hns_50fps() {
        assert_eq!(frame_duration_hns(50), 200_000);
    }

    #[test]
    fn frame_duration_hns_higher_fps_yields_smaller_duration() {
        assert!(frame_duration_hns(60) < frame_duration_hns(30));
        assert!(frame_duration_hns(120) < frame_duration_hns(60));
    }

    // --- round_to_even edge cases ---

    #[test]
    fn round_to_even_7_becomes_8() {
        assert_eq!(round_to_even(7), 8);
    }

    #[test]
    fn round_to_even_10_stays_10() {
        assert_eq!(round_to_even(10), 10);
    }

    // --- get_recording_path_in_dir edge cases ---

    #[test]
    fn get_recording_path_in_dir_filename_contains_underscore_separator() {
        let dir = PathBuf::from("/tmp/recs");
        let path = get_recording_path_in_dir(&dir);
        let filename = path.file_stem().unwrap().to_str().unwrap();
        assert!(
            filename.contains('_'),
            "filename should contain underscore separators"
        );
    }

    #[test]
    fn get_recording_path_in_dir_two_calls_produce_different_paths() {
        let dir = PathBuf::from("/tmp/recs");
        let p1 = get_recording_path_in_dir(&dir);
        std::thread::sleep(std::time::Duration::from_millis(1));
        let p2 = get_recording_path_in_dir(&dir);
        // Timestamps include nanoseconds, so paths should differ
        assert_ne!(p1, p2);
    }

    // --- rgba_to_bgra_bottom_up edge cases ---

    #[test]
    fn rgba_to_bgra_bottom_up_1x1_pure_red() {
        let rgba = [255, 0, 0, 255];
        let out = rgba_to_bgra_bottom_up(&rgba, 1, 1);
        // BGRA: blue=0, green=0, red=255, alpha=255 but swapped R and B
        assert_eq!(out, [0, 0, 255, 255]);
    }

    #[test]
    fn rgba_to_bgra_bottom_up_1x1_pure_blue() {
        let rgba = [0, 0, 255, 255];
        let out = rgba_to_bgra_bottom_up(&rgba, 1, 1);
        assert_eq!(out, [255, 0, 0, 255]);
    }

    #[test]
    fn rgba_to_bgra_bottom_up_preserves_green_channel() {
        let rgba = [0, 128, 0, 255];
        let out = rgba_to_bgra_bottom_up(&rgba, 1, 1);
        assert_eq!(out[1], 128);
    }

    #[test]
    fn rgba_to_bgra_bottom_up_preserves_alpha_channel() {
        let rgba = [10, 20, 30, 200];
        let out = rgba_to_bgra_bottom_up(&rgba, 1, 1);
        assert_eq!(out[3], 200);
    }

    // -------------------------------------------------------------------------
    // frame_duration_hns additional edge cases
    // -------------------------------------------------------------------------

    #[test]
    fn frame_duration_hns_30fps_is_333333() {
        assert_eq!(frame_duration_hns(30), 333_333);
    }

    #[test]
    fn frame_duration_hns_60fps_is_166666() {
        assert_eq!(frame_duration_hns(60), 166_666);
    }

    #[test]
    fn frame_duration_hns_1fps_is_10_million() {
        assert_eq!(frame_duration_hns(1), 10_000_000);
    }

    #[test]
    fn frame_duration_hns_monotonically_decreasing() {
        let fps_values = [1, 10, 24, 30, 60, 120, 240];
        for pair in fps_values.windows(2) {
            assert!(
                frame_duration_hns(pair[0]) > frame_duration_hns(pair[1]),
                "Expected duration at {}fps > duration at {}fps",
                pair[0],
                pair[1]
            );
        }
    }

    #[test]
    fn frame_duration_hns_always_positive_for_nonzero() {
        for fps in 1..=300 {
            assert!(
                frame_duration_hns(fps) > 0,
                "fps={fps} should yield positive duration"
            );
        }
    }

    // -------------------------------------------------------------------------
    // round_to_even additional edge cases
    // -------------------------------------------------------------------------

    #[test]
    fn round_to_even_all_common_resolutions_unchanged() {
        let even_values = [720, 1080, 1440, 2160, 1920, 2560, 3840];
        for v in even_values {
            assert_eq!(round_to_even(v), v, "{v} should be unchanged");
        }
    }

    #[test]
    fn round_to_even_odd_resolutions_round_up() {
        assert_eq!(round_to_even(719), 720);
        assert_eq!(round_to_even(1079), 1080);
        assert_eq!(round_to_even(1439), 1440);
        assert_eq!(round_to_even(2159), 2160);
    }

    #[test]
    fn round_to_even_100_stays_100() {
        assert_eq!(round_to_even(100), 100);
    }

    #[test]
    fn round_to_even_101_becomes_102() {
        assert_eq!(round_to_even(101), 102);
    }

    // -------------------------------------------------------------------------
    // rgba_to_bgra_bottom_up additional edge cases
    // -------------------------------------------------------------------------

    #[test]
    fn rgba_to_bgra_bottom_up_empty_input() {
        let data: Vec<u8> = vec![];
        let out = rgba_to_bgra_bottom_up(&data, 0, 0);
        assert!(out.is_empty());
    }

    #[test]
    fn rgba_to_bgra_bottom_up_pure_white_pixel() {
        let rgba = [255, 255, 255, 255];
        let out = rgba_to_bgra_bottom_up(&rgba, 1, 1);
        // White: R=255,G=255,B=255 → B=255,G=255,R=255 — same
        assert_eq!(out, vec![255, 255, 255, 255]);
    }

    #[test]
    fn rgba_to_bgra_bottom_up_pure_red_becomes_blue_channel() {
        let rgba = [255, 0, 0, 255];
        let out = rgba_to_bgra_bottom_up(&rgba, 1, 1);
        // BGRA: B=255, G=0, R=0, A=255
        assert_eq!(out[0], 0); // B (was R=255 → now in position 2)
        assert_eq!(out[2], 255); // R (was B=0 → now has old R)
    }

    #[test]
    fn rgba_to_bgra_bottom_up_2x1_row_not_flipped() {
        // Single row: no vertical flip needed
        let rgba = [
            10, 20, 30, 40, // pixel 0
            50, 60, 70, 80, // pixel 1
        ];
        let out = rgba_to_bgra_bottom_up(&rgba, 2, 1);
        // Row order same (single row), but R↔B swapped
        assert_eq!(out[0], 30); // B=old_R
        assert_eq!(out[2], 10); // R=old_B
        assert_eq!(out[4], 70);
        assert_eq!(out[6], 50);
    }

    // -------------------------------------------------------------------------
    // validate_recording_start additional tests
    // -------------------------------------------------------------------------

    #[cfg(windows)]
    #[test]
    fn validate_recording_start_1fps_is_ok() {
        assert!(validate_recording_start(1).is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn validate_recording_start_240fps_is_ok() {
        assert!(validate_recording_start(240).is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn validate_recording_start_rejects_fps_above_max() {
        let err = validate_recording_start(crate::settings::MAX_RECORDING_FPS + 1).unwrap_err();
        assert!(
            err.contains("240"),
            "error should mention the max FPS: {err}"
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn validate_recording_start_nonzero_fps_returns_unsupported_on_linux() {
        let result = validate_recording_start(30);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("only supported on Windows"));
    }

    #[cfg(not(windows))]
    #[test]
    fn validate_recording_start_accepts_max_fps_before_the_platform_check() {
        assert_eq!(
            validate_recording_start(crate::settings::MAX_RECORDING_FPS),
            Err("Recording is only supported on Windows".to_string())
        );
    }

    #[test]
    fn validate_recording_start_zero_error_mentions_fps() {
        let err = validate_recording_start(0).unwrap_err();
        assert!(err.to_lowercase().contains("fps") || err.contains("0"));
    }

    #[test]
    fn validate_recording_start_above_max_error_mentions_limit() {
        let err = validate_recording_start(241).unwrap_err();
        assert!(
            err.contains("240"),
            "error should mention the max FPS: {err}"
        );
    }

    // -------------------------------------------------------------------------
    // pack_u32_pair additional tests
    // -------------------------------------------------------------------------

    #[test]
    fn pack_u32_pair_roundtrip_1920_1080() {
        let packed = pack_u32_pair(1920, 1080);
        let hi = (packed >> 32) as u32;
        let lo = packed as u32;
        assert_eq!(hi, 1920);
        assert_eq!(lo, 1080);
    }

    #[test]
    fn pack_u32_pair_roundtrip_zero_max() {
        let packed = pack_u32_pair(0, u32::MAX);
        let hi = (packed >> 32) as u32;
        let lo = packed as u32;
        assert_eq!(hi, 0);
        assert_eq!(lo, u32::MAX);
    }

    #[test]
    fn pack_u32_pair_roundtrip_max_zero() {
        let packed = pack_u32_pair(u32::MAX, 0);
        let hi = (packed >> 32) as u32;
        let lo = packed as u32;
        assert_eq!(hi, u32::MAX);
        assert_eq!(lo, 0);
    }

    // -------------------------------------------------------------------------
    // get_recording_path / get_recording_dir additional tests
    // -------------------------------------------------------------------------

    #[test]
    fn get_recording_path_has_mp4_extension() {
        let path = get_recording_path();
        assert_eq!(path.extension().unwrap(), "mp4");
    }

    #[test]
    fn get_recording_path_parent_is_recording_dir() {
        let path = get_recording_path();
        let dir = get_recording_dir();
        assert_eq!(path.parent().unwrap(), dir);
    }

    #[test]
    fn get_recording_path_in_dir_custom_dir() {
        let dir = std::path::Path::new("/tmp/my_recordings");
        let path = get_recording_path_in_dir(dir);
        assert_eq!(path.parent().unwrap(), dir);
        assert_eq!(path.extension().unwrap(), "mp4");
    }

    #[test]
    fn get_recording_path_in_dir_stem_starts_with_recording() {
        let dir = std::path::Path::new("/tmp");
        let path = get_recording_path_in_dir(dir);
        let stem = path.file_stem().unwrap().to_str().unwrap();
        assert!(
            stem.starts_with("recording_"),
            "Expected stem starting with 'recording_', got '{stem}'"
        );
    }

    #[test]
    fn get_recording_dir_last_component_is_recordings() {
        let dir = get_recording_dir();
        let last = dir.file_name().unwrap().to_str().unwrap();
        assert_eq!(last, "recordings");
    }

    // -------------------------------------------------------------------------
    // validate_capture_region additional tests
    // -------------------------------------------------------------------------

    #[test]
    fn validate_capture_region_valid_full_frame() {
        let region = test_region(0, 0, 1920, 1080);
        assert!(validate_capture_region(region, 1920, 1080).is_ok());
    }

    #[test]
    fn validate_capture_region_valid_small_region() {
        let region = test_region(100, 100, 200, 200);
        assert!(validate_capture_region(region, 1920, 1080).is_ok());
    }

    #[test]
    fn validate_capture_region_region_exceeds_width() {
        let region = test_region(1800, 0, 200, 100);
        assert!(validate_capture_region(region, 1920, 1080).is_err());
    }

    #[test]
    fn validate_capture_region_region_exceeds_height() {
        let region = test_region(0, 1000, 100, 200);
        assert!(validate_capture_region(region, 1920, 1080).is_err());
    }

    #[test]
    fn validate_capture_region_zero_dimensions_rejected() {
        let region = test_region(0, 0, 0, 100);
        assert!(validate_capture_region(region, 1920, 1080).is_err());

        let region2 = test_region(0, 0, 100, 0);
        assert!(validate_capture_region(region2, 1920, 1080).is_err());
    }

    #[test]
    fn validate_capture_region_negative_origin_rejected() {
        let region = test_region(-10, 0, 100, 100);
        assert!(validate_capture_region(region, 1920, 1080).is_err());
    }

    // -------------------------------------------------------------------------
    // pack_u32_pair tests
    // -------------------------------------------------------------------------

    #[test]
    fn pack_u32_pair_zero_zero() {
        assert_eq!(pack_u32_pair(0, 0), 0u64);
    }

    #[test]
    fn pack_u32_pair_one_zero() {
        // hi=1 in upper 32 bits: 1 << 32 = 4294967296
        assert_eq!(pack_u32_pair(1, 0), 1u64 << 32);
    }

    #[test]
    fn pack_u32_pair_zero_one() {
        assert_eq!(pack_u32_pair(0, 1), 1u64);
    }

    #[test]
    fn pack_u32_pair_max_values() {
        let packed = pack_u32_pair(u32::MAX, u32::MAX);
        assert_eq!(packed, u64::MAX);
    }

    // -------------------------------------------------------------------------
    // frame_duration_hns edge cases
    // -------------------------------------------------------------------------

    #[test]
    fn frame_duration_hns_zero_fps_returns_zero() {
        assert_eq!(frame_duration_hns(0), 0);
    }

    #[test]
    fn frame_duration_hns_30_fps() {
        assert_eq!(frame_duration_hns(30), 333333);
    }

    #[test]
    fn frame_duration_hns_60_fps() {
        assert_eq!(frame_duration_hns(60), 166666);
    }

    #[test]
    fn frame_duration_hns_1_fps_equals_10_million() {
        assert_eq!(frame_duration_hns(1), 10_000_000);
    }

    #[test]
    fn frame_duration_hns_is_positive_for_nonzero_fps() {
        for fps in [1, 10, 24, 30, 60, 120, 240] {
            assert!(
                frame_duration_hns(fps) > 0,
                "fps={fps} should give positive duration"
            );
        }
    }

    // -------------------------------------------------------------------------
    // round_to_even tests
    // -------------------------------------------------------------------------

    #[test]
    fn round_to_even_zero() {
        assert_eq!(round_to_even(0), 0);
    }

    #[test]
    fn round_to_even_1_rounds_up_to_2() {
        assert_eq!(round_to_even(1), 2);
    }

    #[test]
    fn round_to_even_2_unchanged() {
        assert_eq!(round_to_even(2), 2);
    }

    #[test]
    fn round_to_even_1079_rounds_to_1080() {
        assert_eq!(round_to_even(1079), 1080);
    }

    #[test]
    fn round_to_even_1920_stays_even() {
        assert_eq!(round_to_even(1920), 1920);
    }

    #[test]
    fn round_to_even_4095_rounds_to_4096() {
        assert_eq!(round_to_even(4095), 4096);
    }

    // -------------------------------------------------------------------------
    // validate_capture_region more edge cases
    // -------------------------------------------------------------------------

    #[test]
    fn validate_capture_region_negative_y_only_is_rejected() {
        let region = test_region(0, -1, 100, 100);
        assert!(validate_capture_region(region, 1920, 1080).is_err());
    }

    #[test]
    fn validate_capture_region_1x1_at_origin_ok() {
        let region = test_region(0, 0, 1, 1);
        assert!(validate_capture_region(region, 1920, 1080).is_ok());
    }

    #[test]
    fn validate_capture_region_right_edge_overflow() {
        let region = test_region(1920, 0, 1, 1);
        assert!(validate_capture_region(region, 1920, 1080).is_err());
    }

    #[test]
    fn validate_capture_region_bottom_edge_overflow() {
        let region = test_region(0, 1080, 1, 1);
        assert!(validate_capture_region(region, 1920, 1080).is_err());
    }

    // -------------------------------------------------------------------------
    // validate_capture_region: both negative coordinates
    // -------------------------------------------------------------------------

    #[test]
    fn validate_capture_region_both_coords_negative() {
        let region = test_region(-10, -20, 100, 100);
        let err = validate_capture_region(region, 1920, 1080).unwrap_err();
        assert!(err.contains("within the selected monitor"));
    }

    // -------------------------------------------------------------------------
    // frame_duration_hns: boundary fps values
    // -------------------------------------------------------------------------

    #[test]
    fn frame_duration_hns_3fps() {
        assert_eq!(frame_duration_hns(3), 3_333_333);
    }

    #[test]
    fn frame_duration_hns_5fps() {
        assert_eq!(frame_duration_hns(5), 2_000_000);
    }

    // -------------------------------------------------------------------------
    // round_to_even: additional edge cases
    // -------------------------------------------------------------------------

    #[test]
    fn round_to_even_999_becomes_1000() {
        assert_eq!(round_to_even(999), 1000);
    }

    #[test]
    fn round_to_even_1000_stays_1000() {
        assert_eq!(round_to_even(1000), 1000);
    }

    // -------------------------------------------------------------------------
    // rgba_to_bgra_bottom_up: 1x4 tall image row reversal
    // -------------------------------------------------------------------------

    #[test]
    fn rgba_to_bgra_bottom_up_1x4_rows_fully_reversed() {
        // 1x4 image: 4 rows of distinct colors (1 pixel each)
        let rgba = vec![
            10, 20, 30, 255, // row 0
            40, 50, 60, 255, // row 1
            70, 80, 90, 255, // row 2
            100, 110, 120, 255, // row 3
        ];
        let out = rgba_to_bgra_bottom_up(&rgba, 1, 4);
        // Row 3 becomes row 0 (bottom-up), with R↔B swap
        assert_eq!(&out[0..4], &[120, 110, 100, 255]); // was [100,110,120,255]
        assert_eq!(&out[4..8], &[90, 80, 70, 255]); // was [70,80,90,255]
        assert_eq!(&out[8..12], &[60, 50, 40, 255]); // was [40,50,60,255]
        assert_eq!(&out[12..16], &[30, 20, 10, 255]); // was [10,20,30,255]
    }

    // -------------------------------------------------------------------------
    // pack_u32_pair: asymmetric values
    // -------------------------------------------------------------------------

    #[test]
    fn pack_u32_pair_asymmetric_3840x2160() {
        let packed = pack_u32_pair(3840, 2160);
        assert_eq!((packed >> 32) as u32, 3840);
        assert_eq!(packed as u32, 2160);
    }

    // -------------------------------------------------------------------------
    // RecordingSession::output_path() accessor
    // -------------------------------------------------------------------------

    #[test]
    fn recording_session_start_in_dir_zero_fps_error_message() {
        let dir = PathBuf::from("/tmp/test-recordings");
        let result = RecordingSession::start_in_dir(0, 0, test_region(0, 0, 100, 100), 0, dir);
        assert!(matches!(
            result,
            Err(ref e) if e == "Recording FPS must be greater than 0"
        ));
    }

    // -------------------------------------------------------------------------
    // Region derive traits
    // -------------------------------------------------------------------------

    #[test]
    fn region_clone_produces_equal_value() {
        let r = test_region(10, 20, 100, 200);
        let cloned = r;
        assert_eq!(cloned.physical_x, r.physical_x);
        assert_eq!(cloned.physical_y, r.physical_y);
        assert_eq!(cloned.physical_width, r.physical_width);
        assert_eq!(cloned.physical_height, r.physical_height);
    }

    #[test]
    fn region_debug_repr_is_non_empty() {
        let r = test_region(0, 0, 1, 1);
        let debug = format!("{:?}", r);
        assert!(!debug.is_empty());
        assert!(debug.contains("Region"));
    }

    // -------------------------------------------------------------------------
    // get_recording_path / get_recording_path_in_dir consistency
    // -------------------------------------------------------------------------

    #[test]
    fn get_recording_path_uses_get_recording_dir() {
        let path = get_recording_path();
        let dir = get_recording_dir();
        assert_eq!(
            path.parent().unwrap(),
            dir.as_path(),
            "get_recording_path should use get_recording_dir"
        );
    }

    #[test]
    fn get_recording_path_in_dir_extension_is_mp4() {
        let path = get_recording_path_in_dir(Path::new("/tmp"));
        assert_eq!(path.extension().and_then(|e| e.to_str()), Some("mp4"));
    }

    // -------------------------------------------------------------------------
    // frame_duration_hns — 2 fps
    // -------------------------------------------------------------------------

    #[test]
    fn frame_duration_hns_2fps_is_5_million() {
        assert_eq!(frame_duration_hns(2), 5_000_000);
    }

    // -------------------------------------------------------------------------
    // round_to_even — additional values
    // -------------------------------------------------------------------------

    #[test]
    fn round_to_even_three_becomes_four() {
        assert_eq!(round_to_even(3), 4);
    }

    #[test]
    fn round_to_even_four_stays_four() {
        assert_eq!(round_to_even(4), 4);
    }

    #[test]
    fn round_to_even_large_even_value_unchanged() {
        // 4294967294 is even
        assert_eq!(round_to_even(4_294_967_294), 4_294_967_294);
    }

    // -------------------------------------------------------------------------
    // rgba_to_bgra_bottom_up — identity for 0-height
    // -------------------------------------------------------------------------

    #[test]
    fn rgba_to_bgra_bottom_up_zero_height_returns_empty() {
        let result = rgba_to_bgra_bottom_up(&[], 100, 0);
        assert!(result.is_empty());
    }

    #[test]
    fn rgba_to_bgra_bottom_up_zero_width_returns_empty() {
        let result = rgba_to_bgra_bottom_up(&[], 0, 100);
        assert!(result.is_empty());
    }

    // -------------------------------------------------------------------------
    // rgba_to_bgra_bottom_up — 2x2 image row reversal
    // -------------------------------------------------------------------------

    #[test]
    fn rgba_to_bgra_bottom_up_2x2_reverses_rows_and_swaps_channels() {
        // Row 0: pixel(R=1,G=2,B=3,A=4), pixel(R=5,G=6,B=7,A=8)
        // Row 1: pixel(R=9,G=10,B=11,A=12), pixel(R=13,G=14,B=15,A=16)
        let rgba = vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
        let bgra = rgba_to_bgra_bottom_up(&rgba, 2, 2);
        // After bottom-up: row 1 becomes row 0, row 0 becomes row 1
        // After R↔B swap:
        // New row 0 (originally row 1): (B=9,G=10,R=11,A=12), (B=13,G=14,R=15,A=16)
        //   → (11,10,9,12), (15,14,13,16)
        // New row 1 (originally row 0): (B=1,G=2,R=3,A=4), (B=5,G=6,R=7,A=8)
        //   → (3,2,1,4), (7,6,5,8)
        assert_eq!(
            bgra,
            vec![11, 10, 9, 12, 15, 14, 13, 16, 3, 2, 1, 4, 7, 6, 5, 8]
        );
    }

    // -------------------------------------------------------------------------
    // validate_capture_region — boundary touching
    // -------------------------------------------------------------------------

    #[test]
    fn validate_capture_region_full_frame_exact_match() {
        let region = test_region(0, 0, 1920, 1080);
        assert!(validate_capture_region(region, 1920, 1080).is_ok());
    }

    #[test]
    fn validate_capture_region_1x1_at_last_valid_position() {
        let region = test_region(1919, 1079, 1, 1);
        assert!(validate_capture_region(region, 1920, 1080).is_ok());
    }

    #[test]
    fn validate_capture_region_1x1_past_right_edge() {
        let region = test_region(1920, 0, 1, 1);
        assert!(validate_capture_region(region, 1920, 1080).is_err());
    }

    #[test]
    fn validate_capture_region_error_message_for_negative_origin() {
        let region = test_region(-1, -1, 10, 10);
        let err = validate_capture_region(region, 1920, 1080).unwrap_err();
        assert!(err.contains("within the selected monitor"));
    }

    #[test]
    fn validate_capture_region_error_message_for_zero_dimensions() {
        let region = test_region(0, 0, 0, 0);
        let err = validate_capture_region(region, 1920, 1080).unwrap_err();
        assert!(err.contains("non-zero size"));
    }

    // -------------------------------------------------------------------------
    // Task 5.3: rgba_to_bgra_bottom_up and pack_u32_pair — requirement coverage
    // Requirements: 9.1, 9.2, 9.4, 9.5, 9.6, 9.7, 9.8
    // -------------------------------------------------------------------------

    /// Req 9.5: alpha channel preserved for every pixel in a multi-row buffer
    /// with varied alpha values (0, 128, 200, 255).
    #[test]
    fn rgba_to_bgra_bottom_up_alpha_preserved_for_every_pixel() {
        // 3x2 image with distinct alpha per pixel
        let rgba = vec![
            10, 20, 30, 0, 40, 50, 60, 128, 70, 80, 90, 200, // row 0
            100, 110, 120, 255, 130, 140, 150, 1, 160, 170, 180, 77, // row 1
        ];
        let out = rgba_to_bgra_bottom_up(&rgba, 3, 2);

        // Collect original alpha values per pixel (row-major order)
        let original_alphas: Vec<u8> = rgba.chunks(4).map(|px| px[3]).collect();
        // After bottom-up flip, row 1 becomes row 0 and vice versa
        // So output pixel order is: row1_px0, row1_px1, row1_px2, row0_px0, row0_px1, row0_px2
        let expected_alphas = vec![
            original_alphas[3],
            original_alphas[4],
            original_alphas[5], // row 1 pixels
            original_alphas[0],
            original_alphas[1],
            original_alphas[2], // row 0 pixels
        ];

        let output_alphas: Vec<u8> = out.chunks(4).map(|px| px[3]).collect();
        assert_eq!(
            output_alphas, expected_alphas,
            "alpha channel must be preserved for every pixel after conversion"
        );
    }

    // -------------------------------------------------------------------------
    // Property-based tests
    // -------------------------------------------------------------------------

    use proptest::prelude::*;

    proptest! {
        /// **Validates: Requirements 17.3, 7.8, 7.9, 7.11**
        ///
        /// For all even u32 values, round_to_even returns the value unchanged.
        /// For all odd u32 values (excluding u32::MAX which overflows), round_to_even
        /// returns value + 1.
        #[test]
        fn prop_round_to_even_correctness(value in any::<u32>()) {
            if value % 2 == 0 {
                // Even values are returned unchanged
                prop_assert_eq!(
                    round_to_even(value), value,
                    "round_to_even({}) should return {} unchanged (even input)",
                    value, value
                );
            } else if value < u32::MAX {
                // Odd values (excluding u32::MAX to avoid overflow) round up by 1
                prop_assert_eq!(
                    round_to_even(value), value + 1,
                    "round_to_even({}) should return {} (odd input rounds up)",
                    value, value + 1
                );
            }
            // u32::MAX is odd and would overflow on +1, so we skip it
        }

        /// **Validates: Requirements 17.4, 9.3**
        ///
        /// For all valid RGBA buffers of dimensions (w, h), applying
        /// `rgba_to_bgra_bottom_up` twice produces the original buffer.
        #[test]
        fn prop_rgba_to_bgra_bottom_up_roundtrip(
            w in 1u32..=16,
            h in 1u32..=16,
            pixel_data in proptest::collection::vec(any::<u8>(), 0..=1024),
        ) {
            let buf_len = (w as usize) * (h as usize) * 4;
            // Build a buffer of exactly w*h*4 bytes, padding or truncating as needed
            let mut buf = pixel_data;
            buf.resize(buf_len, 0u8);

            let once = rgba_to_bgra_bottom_up(&buf, w, h);
            let twice = rgba_to_bgra_bottom_up(&once, w, h);

            prop_assert_eq!(
                twice, buf,
                "applying rgba_to_bgra_bottom_up twice should produce the original buffer \
                 (w={}, h={}, buf_len={})",
                w, h, buf_len
            );
        }

        /// For every non-zero input, `encoded_dimension` returns an even value
        /// that is at least 64 and at least as large as the input (rounded up).
        /// Zero is the only fixed point: `encoded_dimension(0) == 0`.
        #[test]
        fn prop_encoded_dimension_h264_constraints(value in any::<u32>()) {
            let result = encoded_dimension(value);
            if value == 0 {
                prop_assert_eq!(result, 0);
            } else {
                prop_assert!(result.is_multiple_of(2), "result {} must be even for input {}", result, value);
                prop_assert!(result >= 64, "result {} must be >= 64 for input {}", result, value);
                prop_assert!(result >= value, "result {} must be >= input {}", result, value);
            }
        }
    }

    #[test]
    fn test_record_perf_encoded_dimension_enforces_min_h264_and_even() {
        assert_eq!(encoded_dimension(0), 0);
        assert_eq!(encoded_dimension(1), MIN_H264_DIMENSION);
        assert_eq!(encoded_dimension(18), MIN_H264_DIMENSION);
        assert_eq!(encoded_dimension(63), MIN_H264_DIMENSION);
        assert_eq!(encoded_dimension(64), 64);
        assert_eq!(encoded_dimension(65), 66);
        assert_eq!(encoded_dimension(145), 146);
        assert_eq!(encoded_dimension(1920), 1920);
    }

    #[test]
    fn test_record_perf_rgba_region_to_bgra_bottom_up_into_pads_odd_and_small_regions() {
        // 1x1 red pixel [255, 0, 0, 255] placed into a 2x2 bottom-up BGRA frame:
        // Top-left (src row 0, col 0) maps to dst row 1 (bottom-up top row), col 0: [0, 0, 255, 255]
        // All padded pixels should be [0, 0, 0, 255] (opaque black).
        let src = vec![255u8, 0, 0, 255];
        let mut out = vec![99u8; 2 * 2 * 4];
        rgba_region_to_bgra_bottom_up_into(&src, 1, 1, &mut out, 2, 2);
        // Bottom row of output (dst_row = 0, visual bottom, padded row):
        assert_eq!(&out[0..4], &[0, 0, 0, 255]);
        assert_eq!(&out[4..8], &[0, 0, 0, 255]);
        // Top row of output (dst_row = 1, visual top): col 0 is red in BGRA, col 1 is padded black
        assert_eq!(&out[8..12], &[0, 0, 255, 255]);
        assert_eq!(&out[12..16], &[0, 0, 0, 255]);
    }

    #[test]
    fn test_record_perf_bgra_top_down_region_to_bottom_up_into_flips_and_pads() {
        // 1x2 top-down BGRA: row 0 = blue [255, 0, 0, 255], row 1 = green [0, 255, 0, 255]
        // Into 2x2 bottom-up BGRA:
        // dst row 0 (bottom) = green at col 0, black at col 1
        // dst row 1 (top)    = blue at col 0, black at col 1
        let src = vec![255u8, 0, 0, 255, 0, 255, 0, 255];
        let mut out = vec![77u8; 2 * 2 * 4];
        bgra_top_down_region_to_bottom_up_into(&src, 1, 2, &mut out, 2, 2);
        assert_eq!(&out[0..4], &[0, 255, 0, 255]);
        assert_eq!(&out[4..8], &[0, 0, 0, 255]);
        assert_eq!(&out[8..12], &[255, 0, 0, 255]);
        assert_eq!(&out[12..16], &[0, 0, 0, 255]);

        // A shorter frame must clear the green pixel left in the bottom row.
        bgra_top_down_region_to_bottom_up_into(&src[..4], 1, 1, &mut out, 2, 2);
        assert_eq!(&out[..8], &[0, 0, 0, 255, 0, 0, 0, 255]);
        assert_eq!(&out[8..], &[255, 0, 0, 255, 0, 0, 0, 255]);
    }

    #[test]
    fn test_record_perf_rgba_to_bgra_bottom_up_into_short_slice_does_not_panic() {
        // Odd capture buffer (1x1) passed to 2x2 dst should not panic.
        let src = vec![10u8, 20, 30, 255];
        let mut out = vec![0u8; 2 * 2 * 4];
        rgba_to_bgra_bottom_up_into(&src, &mut out, 2, 2);
        assert_eq!(
            out,
            [0, 0, 0, 255, 0, 0, 0, 255, 30, 20, 10, 255, 0, 0, 0, 255]
        );
    }

    #[test]
    fn rgba_to_bgra_bottom_up_into_keeps_a_partial_source_row() {
        let src = [1u8, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255];
        let mut out = [9u8; 4 * 2 * 4];
        rgba_to_bgra_bottom_up_into(&src, &mut out, 4, 2);

        let black = [0u8, 0, 0, 255];
        let bottom_row = [black, black, black, black];
        let top_row = [[3, 2, 1, 255], [6, 5, 4, 255], [9, 8, 7, 255], black];
        assert_eq!(out.as_slice(), [bottom_row, top_row].concat().concat());
    }

    #[test]
    fn rgba_to_bgra_bottom_up_into_leaves_a_short_output_untouched() {
        let src = [1u8, 2, 3, 255, 4, 5, 6, 255];
        let mut out = [9u8; 4];
        rgba_to_bgra_bottom_up_into(&src, &mut out, 2, 1);
        assert_eq!(out, [9; 4]);
    }

    #[cfg(windows)]
    #[test]
    fn test_record_perf_sink_writer_attributes_enable_low_latency_and_hw_transforms() {
        use windows::Win32::Media::MediaFoundation::{
            MF_LOW_LATENCY, MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS,
        };
        unsafe {
            let _co = CoGuard::init().unwrap();
            let _mf = MfGuard::startup().unwrap();
            let attrs = create_sink_writer_attributes(true, true).unwrap();
            assert_eq!(
                attrs
                    .GetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS)
                    .unwrap(),
                1
            );
            assert_eq!(attrs.GetUINT32(&MF_LOW_LATENCY).unwrap(), 1);
        }
    }

    #[cfg(windows)]
    #[test]
    fn test_record_perf_fill_locked_media_buffer_with_writes_in_place() {
        use windows::Win32::Media::MediaFoundation::MFCreateMemoryBuffer;
        unsafe {
            let _co = CoGuard::init().unwrap();
            let _mf = MfGuard::startup().unwrap();
            let buffer = MFCreateMemoryBuffer(16).unwrap();
            fill_locked_media_buffer_with(&buffer, 16, |dst| {
                for (i, b) in dst.iter_mut().enumerate() {
                    *b = (i as u8) + 1;
                }
                Ok(())
            })
            .unwrap();
            assert_eq!(buffer.GetCurrentLength().unwrap(), 16);
            let mut ptr: *mut u8 = std::ptr::null_mut();
            let mut cur_len = 0u32;
            buffer.Lock(&mut ptr, None, Some(&mut cur_len)).unwrap();
            let slice = std::slice::from_raw_parts(ptr, cur_len as usize);
            assert_eq!(
                slice,
                &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]
            );
            buffer.Unlock().unwrap();
        }
    }

    #[cfg(windows)]
    #[test]
    fn test_record_perf_sink_writer_attributes_all_combinations() {
        use windows::Win32::Media::MediaFoundation::{
            MF_LOW_LATENCY, MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS,
        };
        unsafe {
            let _co = CoGuard::init().unwrap();
            let _mf = MfGuard::startup().unwrap();
            for (hw, low_lat) in [(false, false), (true, false), (false, true), (true, true)] {
                let attrs = create_sink_writer_attributes(hw, low_lat).unwrap();
                assert_eq!(
                    attrs
                        .GetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS)
                        .unwrap(),
                    u32::from(hw)
                );
                assert_eq!(
                    attrs.GetUINT32(&MF_LOW_LATENCY).unwrap(),
                    u32::from(low_lat)
                );
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn test_record_perf_fill_locked_media_buffer_with_unlocks_on_error() {
        use windows::Win32::Media::MediaFoundation::MFCreateMemoryBuffer;
        unsafe {
            let _co = CoGuard::init().unwrap();
            let _mf = MfGuard::startup().unwrap();
            let buffer = MFCreateMemoryBuffer(16).unwrap();

            let writes = std::cell::Cell::new(0);
            let fill = |dst: &mut [u8]| {
                writes.set(writes.get() + 1);
                dst.fill(0xAB);
                Ok(())
            };
            let too_large = buffer.GetMaxLength().unwrap() as usize + 1;
            let err = fill_locked_media_buffer_with(&buffer, too_large, fill).unwrap_err();
            assert!(err.contains("cannot hold"));
            assert_eq!(writes.get(), 0);
            assert_eq!(buffer.GetCurrentLength().unwrap(), 0);

            let err = fill_locked_media_buffer_with(&buffer, 16, |_dst| {
                Err("simulated capture failure".to_string())
            })
            .unwrap_err();
            assert_eq!(err, "simulated capture failure");
            assert_eq!(buffer.GetCurrentLength().unwrap(), 0);

            // Buffer must have been unlocked so a subsequent fill succeeds
            fill_locked_media_buffer_with(&buffer, 16, fill).unwrap();
            assert_eq!(writes.get(), 1);
            assert_eq!(buffer.GetCurrentLength().unwrap(), 16);
        }
    }

    #[cfg(windows)]
    #[test]
    fn encoder_exit_before_and_after_readiness_are_distinct() {
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let early = thread::spawn(move || {
            drop(ready_tx);
            Ok(())
        });
        assert_eq!(
            wait_for_encoder(&ready_rx).unwrap_err(),
            "Recording encoder thread terminated before ready"
        );
        join_encoder(early).unwrap();

        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let late = thread::spawn(move || {
            ready_tx.send(Ok(())).unwrap();
            panic!("simulated encoder panic");
        });
        wait_for_encoder(&ready_rx).unwrap();
        assert_eq!(
            join_encoder(late).unwrap_err(),
            "Recording encoder thread panicked"
        );

        let failed = thread::spawn(|| Err("Finalize failed".to_owned()));
        assert_eq!(join_encoder(failed).unwrap_err(), "Finalize failed");
    }

    #[cfg(windows)]
    #[test]
    fn encoder_recycles_failed_frames_and_submits_the_next_timestamp() {
        let (filled_tx, filled_rx) = mpsc::sync_channel(2);
        let (free_tx, free_rx) = mpsc::sync_channel(2);
        filled_tx.send((vec![1; 4], 0, 11)).unwrap();
        filled_tx.send((vec![2; 4], 11, 10)).unwrap();
        drop(filled_tx);

        let mut submitted = Vec::new();
        // SAFETY: All native samples are dropped before the MF and COM guards.
        unsafe {
            let _co = CoGuard::init().unwrap();
            let _mf = MfGuard::startup().unwrap();
            SamplePool::new(4).encode_frames(filled_rx, &free_tx, |sample, time, duration| {
                assert_eq!(sample.GetTotalLength().unwrap(), 4);
                submitted.push((time, duration));
                if time == 0 {
                    return Err("writer temporarily busy".into());
                }
                Ok(())
            });
        }
        assert_eq!(submitted, [(0, 11), (11, 10)]);
        assert_eq!(free_rx.try_recv().unwrap(), vec![1; 4]);
        assert_eq!(free_rx.try_recv().unwrap(), vec![2; 4]);
    }

    #[cfg(windows)]
    #[test]
    fn capture_loop_delivers_the_final_frame_unless_the_encoder_disconnects() {
        for disconnect_encoder in [false, true] {
            let (free_tx, free_rx) = mpsc::sync_channel(FRAME_RING_SLOTS);
            let (filled_tx, filled_rx) = mpsc::sync_channel(1);
            let (stop_tx, stop_rx) = mpsc::channel();
            for _ in 0..FRAME_RING_SLOTS {
                free_tx.send(vec![0; 4]).unwrap();
            }
            let mut encoder = Some(filled_rx);
            let mut captured = 0;
            // If capture never calls back, it cannot send its own stop signal.
            let (done_tx, done_rx) = mpsc::channel::<()>();
            let timeout_stop = stop_tx.clone();
            let watchdog = thread::spawn(move || {
                if done_rx.recv_timeout(Duration::from_secs(5))
                    == Err(mpsc::RecvTimeoutError::Timeout)
                {
                    let _ = timeout_stop.send(());
                    panic!("capture did not finish within five seconds");
                }
            });
            capture_frames(120, &stop_rx, free_rx, free_tx, filled_tx, |buf| {
                captured += 1;
                assert!(captured <= 2, "capture continued after stop");
                buf.fill(captured);
                if captured == 2 {
                    let (first, _, _) = encoder.as_ref().unwrap().try_recv().unwrap();
                    assert_eq!(first, [1; 4]);
                    if disconnect_encoder {
                        drop(encoder.take());
                    }
                    stop_tx.send(()).unwrap();
                }
                Ok(())
            });
            drop(done_tx);
            watchdog.join().unwrap();
            assert_eq!(captured, 2);
            if let Some(encoder) = encoder {
                assert_eq!(encoder.try_recv().unwrap().0, [2; 4]);
                assert_eq!(stop_rx.try_recv(), Err(mpsc::TryRecvError::Empty));
            } else {
                // A failed send terminates the loop before it waits for stop.
                assert_eq!(stop_rx.try_recv(), Ok(()));
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn recording_skips_busy_slots_and_recycles_buffers_after_failure() {
        let (free_tx, free_rx) = mpsc::sync_channel(1);
        let (filled_tx, filled_rx) = mpsc::sync_channel(1);
        let attempts = std::cell::Cell::new(0);
        let capture = |buf: &mut [u8]| {
            attempts.set(attempts.get() + 1);
            if attempts.get() == 1 {
                buf[0] = 7;
                return Err("capture failed".into());
            }
            assert_eq!(buf[0], 7);
            buf.copy_from_slice(&[1, 2, 3, 4]);
            Ok(())
        };
        assert!(queue_capture(
            &free_rx, &free_tx, &filled_tx, 0, 10, capture
        ));
        assert_eq!(attempts.get(), 0);

        free_tx.send(vec![0; 4]).unwrap();
        assert!(queue_capture(
            &free_rx, &free_tx, &filled_tx, 10, 10, capture
        ));
        assert_eq!(attempts.get(), 1);
        assert_eq!(filled_rx.try_recv(), Err(mpsc::TryRecvError::Empty));

        assert!(queue_capture(
            &free_rx, &free_tx, &filled_tx, 20, 11, capture
        ));
        assert_eq!(attempts.get(), 2);
        let (pixels, time, duration) = filled_rx.try_recv().unwrap();
        assert_eq!(
            (pixels.as_slice(), time, duration),
            (&[1, 2, 3, 4][..], 20, 11)
        );
        assert_eq!(free_rx.try_recv(), Err(mpsc::TryRecvError::Empty));

        drop(filled_rx);
        free_tx.send(pixels).unwrap();
        assert!(!queue_capture(
            &free_rx,
            &free_tx,
            &filled_tx,
            31,
            10,
            |_| Ok(())
        ));
    }

    #[cfg(windows)]
    #[test]
    fn recording_validates_the_screen_before_opening_a_parentless_output() {
        let (_, stop_rx) = mpsc::channel();
        let err = record_loop(
            PathBuf::new(),
            999_999,
            999_999,
            test_region(0, 0, 64, 64),
            30,
            stop_rx,
        )
        .unwrap_err();
        assert_eq!(err, "Screen at (999999,999999) not found");
    }

    #[cfg(windows)]
    #[test]
    fn recording_rejects_output_under_an_existing_file() {
        let output = std::env::current_exe().unwrap().join("capture.mp4");
        let (_, stop_rx) = mpsc::channel();
        let err = record_loop(output, 0, 0, test_region(0, 0, 64, 64), 30, stop_rx).unwrap_err();
        assert!(err.starts_with("Failed to create recording dir: "), "{err}");
    }

    #[cfg(windows)]
    #[test]
    fn recording_reports_encoder_startup_failure_to_capture_thread() {
        let output = std::env::current_exe().unwrap().join("capture.mp4");
        let display = screenshots::Screen::all().unwrap().remove(0).display_info;
        let (_, stop_rx) = mpsc::channel();
        // SAFETY: The worker owns its COM and MF guards. The invalid output
        // path forces writer initialization to fail before the first capture.
        let err = unsafe {
            wmf_record(
                &output,
                display.x,
                display.y,
                test_region(0, 0, 64, 64),
                30,
                stop_rx,
            )
        }
        .unwrap_err();
        assert!(
            err.starts_with("MFCreateSinkWriterFromURL failed: "),
            "{err}"
        );
        assert!(!output.exists());
    }

    #[cfg(windows)]
    #[test]
    fn recording_reports_incompatible_com_apartment() {
        use windows::Win32::System::Com::{
            CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED,
        };

        // SAFETY: Use a dedicated thread and balance its successful initialization.
        thread::spawn(|| unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().unwrap();
            let result = CoGuard::init();
            CoUninitialize();
            assert!(matches!(result, Err(e) if e.starts_with("CoInitializeEx failed: ")));
        })
        .join()
        .unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn sink_writer_tries_software_before_defaults_when_hardware_is_unavailable() {
        for software_supported in [true, false] {
            let mut settings = Vec::new();
            let mut attempts = Vec::new();
            let selected = choose_sink_writer(
                |hardware| {
                    settings.push(hardware);
                    if hardware {
                        return Err("hardware settings unavailable".into());
                    }
                    Ok(hardware)
                },
                |attrs| {
                    attempts.push(attrs.copied());
                    if attrs.is_some() && !software_supported {
                        return Err("low latency unavailable".into());
                    }
                    Ok(attrs.copied())
                },
            )
            .unwrap();
            assert_eq!(settings, [true, false]);
            if software_supported {
                assert_eq!(attempts, [Some(false)]);
                assert_eq!(selected, Some(false));
            } else {
                assert_eq!(attempts, [Some(false), None]);
                assert_eq!(selected, None);
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn test_record_perf_configured_sink_writer_and_write_video_sample_with_end_to_end() {
        use windows::core::PCWSTR;
        let temp_dir = std::env::temp_dir();
        let mp4_path = temp_dir.join(format!(
            "rustshot_test_sink_writer_{}.mp4",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&mp4_path);

        unsafe {
            let _co = CoGuard::init().unwrap();
            let _mf = MfGuard::startup().unwrap();
            let path_wide = crate::settings::wide(&mp4_path.to_string_lossy());
            let (sink_writer, video_idx) =
                create_configured_sink_writer(PCWSTR(path_wide.as_ptr()), 64, 64, 30).unwrap();
            let frame_bytes = 64 * 64 * 4;
            let duration_hns = frame_duration_hns(30);

            // Write 3 valid frames and 1 failed callback in between
            for i in 0..3i64 {
                write_video_sample_with(
                    &sink_writer,
                    video_idx,
                    frame_bytes,
                    i * duration_hns,
                    duration_hns,
                    |dst| {
                        dst.fill((i as u8).wrapping_mul(40));
                        Ok(())
                    },
                )
                .unwrap();
            }

            let err = write_video_sample_with(
                &sink_writer,
                video_idx,
                frame_bytes,
                3 * duration_hns,
                duration_hns,
                |_dst| Err("transient frame failure".to_string()),
            )
            .unwrap_err();
            assert_eq!(err, "transient frame failure");

            let err = write_video_sample_with(
                &sink_writer,
                video_idx + 1,
                frame_bytes,
                3 * duration_hns,
                duration_hns,
                |dst| {
                    dst.fill(0);
                    Ok(())
                },
            )
            .unwrap_err();
            assert!(err.starts_with("WriteSample: "), "{err}");

            sink_writer.Finalize().unwrap();
        }

        let meta = std::fs::metadata(&mp4_path).expect("MP4 file should exist after Finalize");
        assert!(meta.len() > 0, "finalized MP4 file should be non-empty");
        let _ = std::fs::remove_file(&mp4_path);
    }

    #[cfg(windows)]
    #[test]
    fn test_record_perf_gdi_region_capturer_rejects_invalid_hmonitor() {
        let res = unsafe { GdiRegionCapturer::new(0, test_region(0, 0, 64, 64)) };
        assert!(res.is_err());
        assert!(res.err().unwrap().contains("GetMonitorInfoW failed"));
    }

    #[test]
    fn region_conversion_uses_only_complete_rows_within_the_declared_height() {
        let rgba = [1, 2, 3, 255, 4, 5, 6, 255];
        let mut output = [0; 8];
        // A reused buffer may still hold a row from the previous frame.
        rgba_region_to_bgra_bottom_up_into(&rgba, 1, 1, &mut output, 1, 2);
        assert_eq!(output, [0, 0, 0, 255, 3, 2, 1, 255]);
        // A partial row must not be reinterpreted as a narrower image.
        rgba_region_to_bgra_bottom_up_into(&rgba[..4], 2, 1, &mut output, 2, 1);
        assert_eq!(output, [0, 0, 0, 255, 0, 0, 0, 255]);
    }

    #[test]
    fn cropping_a_wide_frame_uses_the_source_stride_for_each_row() {
        // The middle two pixels sit on opposite sides of a row boundary.
        let rgba = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
        let mut output = [0; 8];
        rgba_region_to_bgra_bottom_up_into(&rgba, 2, 2, &mut output, 1, 2);
        assert_eq!(output, [11, 10, 9, 12, 3, 2, 1, 4]);
        bgra_top_down_region_to_bottom_up_into(&rgba, 2, 2, &mut output, 1, 2);
        assert_eq!(output, [9, 10, 11, 12, 1, 2, 3, 4]);
    }

    #[test]
    fn test_record_perf_region_converters_handle_undersized_dst_and_truncated_src() {
        // Undersized destination buffer returns early without modifying `out`
        let src = vec![10u8, 20, 30, 255];
        let mut short_out = vec![55u8; 4];
        rgba_region_to_bgra_bottom_up_into(&src, 1, 1, &mut short_out, 2, 2);
        assert_eq!(short_out, vec![55u8; 4]);

        bgra_top_down_region_to_bottom_up_into(&src, 1, 1, &mut short_out, 2, 2);
        assert_eq!(short_out, vec![55u8; 4]);

        // Truncated source buffer (claims 2x2 but only 1 row provided) breaks cleanly
        let truncated_src = vec![1u8, 2, 3, 255, 4, 5, 6, 255];
        let mut out = vec![0u8; 4 * 4 * 4];
        rgba_region_to_bgra_bottom_up_into(&truncated_src, 2, 2, &mut out, 4, 4);
        bgra_top_down_region_to_bottom_up_into(&truncated_src, 2, 2, &mut out, 4, 4);

        // Exact-size fast path in rgba_region_to_bgra_bottom_up_into matches rgba_to_bgra_bottom_up
        let full_rgba = vec![
            10, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255, 100, 110, 120, 255,
        ];
        let mut fast_out = vec![0u8; 16];
        rgba_region_to_bgra_bottom_up_into(&full_rgba, 2, 2, &mut fast_out, 2, 2);
        assert_eq!(fast_out, rgba_to_bgra_bottom_up(&full_rgba, 2, 2));
    }

    /// Re-run the current test alone in a child process and assert it passed.
    /// Returns `true` in the parent, `false` in the child that does the work.
    #[cfg(windows)]
    fn rerun_in_child_process(marker: &str) -> bool {
        if std::env::var_os(marker).is_some() {
            return false;
        }
        let name = std::thread::current().name().unwrap().to_owned();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name])
            .env(marker, "1")
            .status()
            .unwrap();
        assert!(status.success());
        true
    }

    #[cfg(windows)]
    #[test]
    fn recording_guards_release_com_and_media_foundation() {
        use windows::Win32::Media::MediaFoundation::{MFAllocateWorkQueue, MFUnlockWorkQueue};
        use windows::Win32::System::Com::CoGetContextToken;

        // MFStartup is process-wide. Other recording tests may hold it open.
        if rerun_in_child_process("RUSTSHOT_GUARD_TEST_CHILD") {
            return;
        }

        // SAFETY: Both guards live on this fresh thread. Release the work queue
        // before shutting down Media Foundation, then uninitialize COM last.
        unsafe {
            let co = CoGuard::init().unwrap();
            assert!(CoGetContextToken().is_ok());
            let mf = MfGuard::startup().unwrap();
            let queue = MFAllocateWorkQueue().unwrap();
            MFUnlockWorkQueue(queue).unwrap();
            drop(mf);
            assert!(MFAllocateWorkQueue().is_err());
            drop(co);
            assert!(CoGetContextToken().is_err());
        }
    }

    #[cfg(windows)]
    #[test]
    fn gdi_region_capturer_drop_releases_gdi_handles() {
        use windows::Win32::Graphics::Gdi::{GetObjectType, HGDIOBJ};

        // A Windows test host always has a display. Fail rather than skip the check.
        let screens = screenshots::Screen::all().unwrap();
        let screen = screens
            .first()
            .expect("Windows reports at least one screen");

        // SAFETY: The capturer owns the bitmap and both DCs while queried.
        unsafe {
            let mut capturer = GdiRegionCapturer::new(
                screen.display_info.raw_handle.0 as isize,
                test_region(0, 0, 64, 64),
            )
            .unwrap();
            // A rejected output buffer must leave the capturer's handles intact.
            let mut dst = vec![0u8; 64 * 64 * 4];
            let err = capturer
                .capture_into(&mut dst[1..], 64, 64, &mut Vec::new())
                .unwrap_err();
            assert_eq!(err, "Output buffer is smaller than frame dimensions");
            assert!(dst.iter().all(|&byte| byte == 0));
            let handles = [capturer.hbm.0, capturer.hdc_mem.0, capturer.hdc_monitor.0];
            for handle in handles {
                assert_ne!(GetObjectType(HGDIOBJ(handle)), 0);
            }
            // Check the release calls themselves. Querying stale handle values
            // after drop cannot tell us whether each deletion succeeded.
            let (tx, rx) = mpsc::channel();
            capturer.release_results = Some(tx);
            drop(capturer);
            let [restored, bitmap, memory, monitor] =
                rx.try_recv().expect("Drop must report GDI cleanup");
            assert!(restored, "SelectObject did not deselect the capture bitmap");
            assert!(bitmap, "DeleteObject failed for the capture bitmap");
            assert!(memory, "DeleteDC failed for the memory DC");
            assert!(monitor, "DeleteDC failed for the monitor DC");
        }
    }

    #[cfg(windows)]
    #[test]
    fn test_record_gdi_region_capturer_and_recording_session_lifecycle() {
        use std::sync::atomic::Ordering;

        let screens = screenshots::Screen::all().unwrap();
        let screen = screens
            .first()
            .expect("Windows reports at least one screen");

        // Use a white memory bitmap so the copy and padding checks are
        // deterministic even on a desktop where screen reads are restricted.
        let can_read_display = unsafe {
            use windows::Win32::Graphics::Gdi::{PatBlt, WHITENESS};
            let source = GdiRegionCapturer::new(
                screen.display_info.raw_handle.0 as isize,
                test_region(0, 0, 64, 64),
            )
            .unwrap();
            PatBlt(source.hdc_mem, 0, 0, 64, 64, WHITENESS).unwrap();
            let exact_capturer = GdiRegionCapturer::new(
                screen.display_info.raw_handle.0 as isize,
                test_region(0, 0, 64, 64),
            )
            .unwrap();
            let mut dst = vec![0u8; 64 * 64 * 4];
            let mut scratch = Vec::new();
            exact_capturer
                .capture_from(source.hdc_mem, &mut dst, 64, 64, &mut scratch)
                .unwrap();
            assert!(scratch.is_empty());
            assert_eq!(&dst[..3], &[255; 3]);

            let padded_capturer = GdiRegionCapturer::new(
                screen.display_info.raw_handle.0 as isize,
                test_region(0, 0, 60, 60),
            )
            .unwrap();
            padded_capturer
                .capture_from(source.hdc_mem, &mut dst, 64, 64, &mut scratch)
                .unwrap();
            assert!(scratch.is_empty());
            assert_eq!(&dst[..3], &[0; 3]);
            assert_eq!(&dst[4 * 64 * 4..][..3], &[255; 3]);

            let mut dst_80 = vec![0u8; 80 * 80 * 4];
            padded_capturer
                .capture_from(source.hdc_mem, &mut dst_80, 80, 80, &mut scratch)
                .unwrap();
            assert_eq!(scratch.len(), 64 * 64 * 4);
            let allocation = scratch.as_ptr();
            padded_capturer
                .capture_from(source.hdc_mem, &mut dst_80, 80, 80, &mut scratch)
                .unwrap();
            assert_eq!(scratch.as_ptr(), allocation);
            assert_eq!(&dst_80[..4], &[0, 0, 0, 255]);

            exact_capturer
                .capture_into(&mut dst, 64, 64, &mut scratch)
                .is_ok()
        };

        // 2. RecordingSession::start_in_dir short live capture & stop
        let temp_dir = std::env::temp_dir().join(format!(
            "rustshot_record_session_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&temp_dir);

        let target = LIVE_RECORDING_SAMPLES.load(Ordering::Relaxed) + 3;
        let session = RecordingSession::start_in_dir(
            screen.display_info.x,
            screen.display_info.y,
            test_region(0, 0, 64, 64),
            30,
            temp_dir.clone(),
        )
        .unwrap();
        let output = session.output_path().clone();
        assert!(output.starts_with(&temp_dir));
        // The worker still needs to initialize Media Foundation after start_in_dir
        // returns. Wait for the sink to accept frames, even on a busy runner.
        let deadline = Instant::now() + Duration::from_secs(5);
        while can_read_display
            && LIVE_RECORDING_SAMPLES.load(Ordering::Relaxed) < target
            && !session.is_finished()
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(10));
        }
        let submitted = LIVE_RECORDING_SAMPLES.load(Ordering::Relaxed);
        let saved = session.stop();
        // A sandbox may enumerate a display but deny BitBlt. In that case the
        // writer must report MF_E_SINK_NO_SAMPLES_PROCESSED at finalization.
        assert_eq!(saved.is_ok(), can_read_display, "{saved:?}");
        assert!(
            !can_read_display || submitted >= target,
            "stopped before three frames were submitted"
        );
        assert!(saved.is_ok() || matches!(saved, Err(ref e) if e.contains("0xC00D4A44")));
        assert!(!can_read_display || output.metadata().unwrap().len() > 0);

        // 3. RecordingSession::start_in_dir with nonexistent screen origin
        let bad_session = RecordingSession::start_in_dir(
            999_999,
            999_999,
            test_region(0, 0, 64, 64),
            30,
            temp_dir.clone(),
        )
        .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !bad_session.is_finished() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let err = bad_session.stop().unwrap_err();
        assert!(err.contains("not found"));

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn rgba_to_bgra_bottom_up_empty_and_padded_overflow_branches_are_covered() {
        let mut out = [9u8; 16];
        rgba_to_bgra_bottom_up_into(&[], &mut out, 2, 2);
        assert_eq!(
            out,
            [0, 0, 0, 255, 0, 0, 0, 255, 0, 0, 0, 255, 0, 0, 0, 255]
        );

        assert_eq!(
            rgba_to_bgra_bottom_up_padded_into(
                &[],
                &mut [],
                (u32::MAX, u32::MAX),
                (u32::MAX, u32::MAX)
            ),
            Err("Captured frame size overflow".to_string())
        );
        assert_eq!(
            rgba_to_bgra_bottom_up_padded_into(&[], &mut [], (2, 2), (u32::MAX, u32::MAX)),
            Err("Encoder frame size overflow".to_string())
        );
    }

    #[test]
    fn frame_pacer_distributes_fractional_ticks_across_early_calls() {
        let start = Instant::now();
        let mut pacer = FramePacer::new(3, start);
        for (timestamp, duration, deadline_ns) in [
            (0, 3_333_333, 333_333_333),
            (3_333_333, 3_333_333, 666_666_666),
            (6_666_666, 3_333_334, 1_000_000_000),
        ] {
            assert_eq!(
                pacer.next_frame(start),
                (
                    timestamp,
                    duration,
                    start + Duration::from_nanos(deadline_ns)
                )
            );
        }
    }

    #[test]
    fn frame_pacer_zero_fps_returns_minimum_duration_without_waiting() {
        let start = Instant::now();
        let mut pacer = FramePacer::new(0, start);
        assert_eq!(pacer.next_frame(start), (0, 1, start));
    }

    #[test]
    fn frame_timestamp_and_pacer_prevent_cumulative_and_overload_drift() {
        assert_eq!(frame_timestamp_hns(0, 30), 0);
        assert_eq!(frame_timestamp_hns(-1, 30), 0);
        assert_eq!(frame_timestamp_hns(10, 0), 0);
        assert_eq!(frame_timestamp_hns(30, 30), 10_000_000);
        assert_eq!(frame_timestamp_hns(1, 30), 333_333);
        assert_eq!(frame_timestamp_hns(3, 30), 1_000_000);

        let start = Instant::now();
        let mut pacer = FramePacer::new(30, start);
        let (t0, d0, dl0) = pacer.next_frame(start);
        assert_eq!((t0, d0), (0, 333_333));
        assert_eq!(dl0, start + Duration::from_nanos(33_333_333));

        // Overload: jump cleanly to the elapsed wall-clock slot without duplicating timestamps.
        let (t_jump, d_jump, dl_jump) = pacer.next_frame(start + Duration::from_millis(105));
        assert_eq!((t_jump, d_jump), (1_000_000, 333_333));
        assert_eq!(dl_jump, start + Duration::from_nanos(133_333_333));
    }

    #[cfg(windows)]
    #[test]
    fn sample_pool_recycles_capture_slot_while_sample_is_in_flight() {
        // SAFETY: The sample and pool are dropped before the MF and COM guards.
        unsafe {
            let _co = CoGuard::init().unwrap();
            let _mf = MfGuard::startup().unwrap();
            let mut pool = SamplePool::new(4);
            let (recycle_tx, recycle_rx) = mpsc::sync_channel(1);
            let sample = pool.prepare_frame(vec![1, 2, 3, 4], &recycle_tx).unwrap();
            let mut slot = recycle_rx.try_recv().unwrap();
            slot.fill(0);
            let buffer = sample.GetBufferByIndex(0).unwrap();
            assert_eq!(buffer.GetCurrentLength().unwrap(), 4);
            let mut stored = [0; 4];
            fill_locked_media_buffer_with(&buffer, 4, |bytes| {
                stored.copy_from_slice(bytes);
                Ok(())
            })
            .unwrap();
            assert_eq!(stored, [1, 2, 3, 4]);
        }
    }

    #[cfg(windows)]
    #[test]
    fn media_buffer_len_obeys_both_dword_and_slice_limits() {
        let max = (u32::MAX as usize).min(isize::MAX as usize);
        assert_eq!(media_buffer_len(max), Ok(max as u32));
        assert!(media_buffer_len(max + 1).is_err());
    }

    #[cfg(windows)]
    #[test]
    #[cfg(target_pointer_width = "64")]
    fn sample_pool_rejects_sizes_that_truncate_to_a_small_buffer() {
        // SAFETY: The pool and any allocated samples are dropped before MF and COM.
        // Never attempt to write into a buffer whose size may have been truncated.
        unsafe {
            let _co = CoGuard::init().unwrap();
            let _mf = MfGuard::startup().unwrap();
            let mut pool = SamplePool::new(u32::MAX as usize + 17);
            let (recycle_tx, recycle_rx) = mpsc::sync_channel(1);
            let result = pool.prepare_frame(vec![9; 16], &recycle_tx);
            assert!(matches!(result, Err(ref e) if e.contains("frame size")));
            assert!(pool.samples.is_empty());
            assert_eq!(recycle_rx.try_recv().unwrap(), vec![9; 16]);
        }
    }

    #[cfg(windows)]
    #[test]
    fn sample_pool_recycles_capture_slot_when_replaced_buffer_is_too_small() {
        use windows::Win32::Media::MediaFoundation::MFCreateMemoryBuffer;

        // SAFETY: Release all external references before the pool reacquires the sample.
        unsafe {
            let _co = CoGuard::init().unwrap();
            let _mf = MfGuard::startup().unwrap();
            let mut pool = SamplePool::new(64);
            let (sample, original) = pool.acquire().unwrap();
            sample.RemoveAllBuffers().unwrap();
            sample.AddBuffer(&MFCreateMemoryBuffer(4).unwrap()).unwrap();
            drop((sample, original));

            let (recycle_tx, recycle_rx) = mpsc::sync_channel(1);
            let err = pool.prepare_frame(vec![9; 64], &recycle_tx).unwrap_err();
            assert_eq!(err, "Media buffer cannot hold the recording frame");
            assert_eq!(recycle_rx.try_recv().unwrap(), vec![9; 64]);
            assert_eq!(pool.samples[0].GetTotalLength().unwrap(), 0);
        }
    }

    #[cfg(windows)]
    #[test]
    fn sample_pool_skips_a_sample_whose_buffer_was_detached() {
        // SAFETY: Release the buffer and sample before reusing the pool.
        unsafe {
            let _co = CoGuard::init().unwrap();
            let _mf = MfGuard::startup().unwrap();
            let mut pool = SamplePool::new(16);
            let (sample, buffer) = pool.acquire().unwrap();
            sample.RemoveAllBuffers().unwrap();
            drop((sample, buffer));

            let (replacement, buffer) = pool.acquire().unwrap();
            assert_eq!(replacement.GetBufferCount().unwrap(), 1);
            assert_eq!(buffer.GetMaxLength().unwrap(), 16);
            assert_eq!(pool.samples[0].GetBufferCount().unwrap(), 0);
        }
    }

    #[cfg(windows)]
    #[test]
    fn sample_pool_skips_buffers_still_held_by_the_encoder() {
        use windows::core::Interface;
        // SAFETY: COM and Media Foundation outlive the pool and all frame references.
        unsafe {
            let _co = CoGuard::init().unwrap();
            let _mf = MfGuard::startup().unwrap();
            let mut pool = SamplePool::new(64);
            let (sample, held_buffer) = pool.acquire().unwrap();
            let original = held_buffer.as_raw();
            drop(sample);

            let in_flight: Vec<_> = (0..MAX_POOLED_SAMPLES)
                .map(|_| pool.acquire().unwrap())
                .collect();
            assert!(in_flight.iter().all(|(_, buf)| buf.as_raw() != original));
            assert_eq!(pool.samples.len(), MAX_POOLED_SAMPLES);

            drop(held_buffer);
            let (_, reused) = pool.acquire().unwrap();
            assert_eq!(reused.as_raw(), original);
        }
    }

    #[cfg(windows)]
    #[test]
    fn sample_pool_reuses_released_sample_and_buffer_across_frames() {
        use windows::core::Interface;
        unsafe {
            let _co = CoGuard::init().unwrap();
            let _mf = MfGuard::startup().unwrap();
            let mut pool = SamplePool::new(64);
            let (s1, b1) = pool.acquire().unwrap();
            let raw_sample_1 = s1.as_raw();
            let raw_buf_1 = b1.as_raw();
            drop((s1, b1));

            let (s2, b2) = pool.acquire().unwrap();
            assert_eq!(s2.as_raw(), raw_sample_1);
            assert_eq!(b2.as_raw(), raw_buf_1);
        }
    }
}
